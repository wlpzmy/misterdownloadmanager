//! Bot login and connection checks for the credential form. A real login only happens when
//! verifying typed credentials or when no cached session exists yet; saved sessions are
//! checked with `users.getUsers(self)` only. No messages are sent, and sessions live in memory
//! only until the returned `StoredCredential` is saved (sealed / keychain) by the app.

use std::fmt;
use std::net::{Ipv4Addr, SocketAddrV4, SocketAddrV6};
use std::sync::Arc;
use std::time::Duration;

use grammers_client::sender::{ConnectionParams, NoRetries, SenderPool};
use grammers_client::session::Session as _;
use grammers_client::session::storages::MemorySession;
use grammers_client::session::types::DcOption;
use grammers_client::{Client, InvocationError};

use crate::credential::{BotCredential, StoredCredential};
use crate::proxy::prepare_proxy;

const AUTH_TIMEOUT: Duration = Duration::from_secs(30);

/// What went wrong, in the three categories the form shows plus an unexpected fallback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthErrorKind {
    Network,
    InvalidCredentials,
    FloodWait,
    Other,
}

/// A safe failure summary: the message never contains a token, hash or proxy password.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
    pub kind: AuthErrorKind,
    pub message: String,
    pub wait_seconds: Option<u64>,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AuthError {}

impl AuthError {
    fn network(message: impl Into<String>) -> Self {
        Self {
            kind: AuthErrorKind::Network,
            message: message.into(),
            wait_seconds: None,
        }
    }

    fn invalid(message: impl Into<String>) -> Self {
        Self {
            kind: AuthErrorKind::InvalidCredentials,
            message: message.into(),
            wait_seconds: None,
        }
    }

    fn flood(seconds: u64) -> Self {
        Self {
            kind: AuthErrorKind::FloodWait,
            message: format!("Telegram asked to wait {seconds} s before trying again."),
            wait_seconds: Some(seconds),
        }
    }

    fn other(message: impl Into<String>) -> Self {
        Self {
            kind: AuthErrorKind::Other,
            message: message.into(),
            wait_seconds: None,
        }
    }

    pub fn category_label(&self) -> &'static str {
        match self.kind {
            AuthErrorKind::Network => "Network error",
            AuthErrorKind::InvalidCredentials => "Invalid credentials",
            AuthErrorKind::FloodWait => "Rate limited",
            AuthErrorKind::Other => "Telegram error",
        }
    }
}

/// A successful check: the bot's username and the MTProto session to reuse for downloads.
pub struct VerifiedBot {
    pub username: String,
    pub session: StoredCredential,
}

fn classify_rpc(code: i32, name: &str, value: Option<u32>) -> AuthError {
    if code == 420 || name.contains("FLOOD") {
        return AuthError::flood(value.unwrap_or(30).max(1) as u64);
    }
    let invalid = code == 401
        || matches!(name, "API_ID_INVALID" | "API_ID_PUBLISHED_FLOOD")
        || name.contains("TOKEN")
        || name.contains("AUTH_KEY")
        || name.contains("AUTH_TOKEN")
        || name.contains("SESSION")
        || name.contains("USER_DEACTIVATED")
        || name.contains("USER_BANNED")
        || name.contains("PASSWORD_HASH_INVALID")
        || name.contains("PHONE_NUMBER_INVALID")
        || name.contains("PHONE_CODE_INVALID")
        || name.contains("SIGN_UP_REQUIRED")
        || name == "AUTH_RESTART";
    if invalid {
        AuthError::invalid(format!("Telegram rejected the credentials ({name})."))
    } else {
        AuthError::other(format!("Telegram returned an error ({name})."))
    }
}

pub(crate) fn classify(err: &InvocationError) -> AuthError {
    match err {
        InvocationError::Rpc(r) => classify_rpc(r.code, &r.name, r.value),
        InvocationError::Io(_) => {
            AuthError::network("Could not reach Telegram or the proxy (network error).")
        }
        InvocationError::Transport(_) | InvocationError::Session(_) | InvocationError::Dropped(_) => {
            AuthError::network("Could not reach Telegram or the proxy (network error).")
        }
        InvocationError::Deserialize(_) => {
            AuthError::other("Telegram's response could not be read.")
        }
        InvocationError::Authentication(_) => {
            AuthError::network("Could not authenticate with Telegram (network or proxy error).")
        }
        InvocationError::InvalidDc => {
            AuthError::other("Telegram reported an invalid datacenter.")
        }
    }
}

pub(crate) async fn spawn_client(
    session: Arc<MemorySession>,
    api_id: i32,
    proxy_url: Option<String>,
) -> Result<(Client, tokio::task::JoinHandle<()>, crate::proxy::PreparedProxy), AuthError> {
    let prepared = prepare_proxy(proxy_url, &tokio::runtime::Handle::current())
        .map_err(|e| AuthError::network(e))?;
    #[cfg(not(feature = "proxy"))]
    if prepared.url.is_some() {
        return Err(AuthError::network(
            "A proxy was selected but this build has no proxy support.",
        ));
    }
    let mut params = ConnectionParams::default();
    params.retry_policy = Box::new(NoRetries);
    params.device_model = "Mister Download Manager".into();
    params.app_version = env!("CARGO_PKG_VERSION").into();
    #[cfg(feature = "proxy")]
    {
        params.proxy_url = prepared.url.clone();
    }
    let pool = SenderPool::with_configuration(session.clone(), api_id, params);
    let client = Client::new(pool.handle);
    let updates = pool.updates;
    let runner = pool.runner;
    let task = tokio::spawn(async move {
        let _keep = updates;
        let _ = runner.run().await;
    });
    Ok((client, task, prepared))
}

/// Builds a memory session from a saved credential and opens a grammers client.
/// The caller must abort the returned task when finished; the prepared proxy stays alive
/// only while held by the caller.
pub(crate) async fn connect_stored(
    credential: &StoredCredential,
    proxy_url: Option<String>,
) -> Result<(Client, tokio::task::JoinHandle<()>, crate::proxy::PreparedProxy), AuthError> {
    credential
        .validate()
        .map_err(|e| AuthError::invalid(e.to_string()))?;
    let auth_key = credential
        .auth_key()
        .map_err(|_| AuthError::invalid("Saved session key is invalid."))?;
    let ipv4: Ipv4Addr = credential
        .ip
        .parse()
        .map_err(|_| AuthError::invalid("Saved session endpoint is invalid."))?;
    let session = Arc::new(MemorySession::default());
    session
        .set_home_dc_id(credential.dc_id)
        .await
        .map_err(|_| AuthError::other("Could not prepare the session."))?;
    let dc = DcOption {
        id: credential.dc_id,
        ipv4: SocketAddrV4::new(ipv4, credential.port),
        ipv6: SocketAddrV6::new(ipv4.to_ipv6_mapped(), credential.port, 0, 0),
        auth_key: Some(*auth_key.bytes()),
    };
    session
        .set_dc_option(&dc)
        .await
        .map_err(|_| AuthError::other("Could not prepare the session."))?;
    spawn_client(session, credential.api_id, proxy_url).await
}

fn username_of(user: &grammers_client::peer::User) -> String {
    user.username()
        .map(str::to_owned)
        .or_else(|| user.first_name().map(str::to_owned))
        .unwrap_or_else(|| "bot".into())
}

fn session_from_memory(session: &MemorySession, api_id: i32) -> Result<StoredCredential, AuthError> {
    let dc_id = session
        .home_dc_id()
        .map_err(|_| AuthError::other("Telegram did not report a home datacenter."))?;
    let dc = session
        .dc_option(dc_id)
        .ok()
        .flatten()
        .ok_or_else(|| AuthError::other("Telegram did not report the datacenter endpoint."))?;
    let key = dc
        .auth_key
        .ok_or_else(|| AuthError::other("Telegram did not create an authorization key."))?;
    let stored = StoredCredential {
        api_id,
        auth_key: hex::encode(key),
        dc_id,
        ip: dc.ipv4.ip().to_string(),
        port: dc.ipv4.port(),
    };
    stored
        .validate()
        .map_err(|_| AuthError::other("Telegram returned an unusable session."))?;
    Ok(stored)
}

/// Verifies typed credentials by logging a bot in on an in-memory session, confirming
/// `getMe`, and returning the username plus the derived session. It sends no messages.
pub async fn verify_bot(
    credential: &BotCredential,
    proxy_url: Option<String>,
) -> Result<VerifiedBot, AuthError> {
    credential
        .validate_fields()
        .map_err(|e| AuthError::invalid(e.to_string()))?;
    let session = Arc::new(MemorySession::default());
    let (client, task, _prepared) = spawn_client(session.clone(), credential.api_id, proxy_url).await?;
    let result = tokio::time::timeout(AUTH_TIMEOUT, async {
        let signed = client
            .bot_sign_in(&credential.bot_token, &credential.api_hash)
            .await
            .map_err(|e| classify(&e))?;
        let me = client
            .get_me()
            .await
            .map_err(|e| classify(&e))?;
        let username = username_of(&me);
        let _ = signed;
        Ok::<String, AuthError>(username)
    })
    .await;
    let outcome = match result {
        Ok(Ok(username)) => session_from_memory(&session, credential.api_id).map(|s| VerifiedBot { username, session: s }),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AuthError::network("Timed out connecting to Telegram.")),
    };
    task.abort();
    outcome
}

/// Verifies a previously saved session with `getMe` only (no new login), returning the bot's
/// username. Used when the credential is already cached and for legacy session-only accounts.
pub async fn verify_session(
    credential: &StoredCredential,
    proxy_url: Option<String>,
) -> Result<String, AuthError> {
    let (client, task, _prepared) = connect_stored(credential, proxy_url).await?;
    let result = tokio::time::timeout(AUTH_TIMEOUT, async {
        let me = client.get_me().await.map_err(|e| classify(&e))?;
        Ok::<String, AuthError>(username_of(&me))
    })
    .await;
    let outcome = match result {
        Ok(Ok(username)) => Ok(username),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(AuthError::network("Timed out connecting to Telegram.")),
    };
    task.abort();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_errors_get_the_three_categories() {
        let e = classify_rpc(420, "FLOOD_WAIT", Some(42));
        assert_eq!(e.kind, AuthErrorKind::FloodWait);
        assert_eq!(e.wait_seconds, Some(42));
        assert_eq!(e.category_label(), "Rate limited");
        let e = classify_rpc(401, "AUTH_KEY_UNREGISTERED", None);
        assert_eq!(e.kind, AuthErrorKind::InvalidCredentials);
        assert_eq!(e.category_label(), "Invalid credentials");
        let e = classify_rpc(400, "API_ID_INVALID", None);
        assert_eq!(e.kind, AuthErrorKind::InvalidCredentials);
        let e = classify_rpc(400, "BOT_TOKEN_INVALID", None);
        assert_eq!(e.kind, AuthErrorKind::InvalidCredentials);
        let e = classify_rpc(420, "FLOOD_PREMIUM_WAIT_7", Some(7));
        assert_eq!(e.kind, AuthErrorKind::FloodWait);
        assert_eq!(e.wait_seconds, Some(7));
        let e = classify_rpc(400, "SOMETHING_ELSE", None);
        assert_eq!(e.kind, AuthErrorKind::Other);
        let e = AuthError::network("x");
        assert_eq!(e.category_label(), "Network error");
    }
}
