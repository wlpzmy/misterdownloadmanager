//! Telegram downloads in the app: a persisted manifest in `Item.telegram`, a running job
//! shaped like the torrent one, and the `tgdl://` / `*.tgmanifest.json` entry point.
//!
//! All protocol work is in the independent `mdm-telegram` crate; this module only adapts its
//! `Stats` to the app's `Snapshot`, supplies the credential from the settings (keychain), and
//! uses the engine's part/state paths so Pause, Resume, Delete and Move behave like a normal
//! download. Secrets never enter `TelegramSpec`, logs or snapshots.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use base64::Engine as _;
use mdm_engine::download::{ConnStatus, ConnView, Event, SegmentView, State};
use mdm_telegram::{
    AuthError, AuthErrorKind, BotCredential, ConnState, Config, Handle, Manifest,
    MAX_MANIFEST_BYTES, Phase as TgPhase, PreparedProxy, StoredCredential, VerifiedBot,
    prepare_proxy, verify_bot, verify_session,
};
use serde::{Deserialize, Serialize};
use url::Url;

/// The persistent half of a Telegram download: the manifest, without any credential. Saved in
/// `downloads.json` so a restart or resume never needs the original manifest file again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramSpec {
    pub manifest: Manifest,
}

/// One running Telegram download, mirroring `torrents::Run` for the app's `Job` enum.
pub struct Run {
    handle: Handle,
    url: Url,
    dest: PathBuf,
    limit: Mutex<Option<u64>>,
    /// Keeps a loopback HTTP-CONNECT bridge alive for the whole download (None for direct or
    /// native SOCKS5).
    _proxy: PreparedProxy,
}

impl Run {
    /// Builds the crate config from the account's keychain-backed credential and starts the
    /// eight-pool download on the app runtime. The credential is cloned into the crate's config
    /// in memory only; it is never written to the item or logged.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        rt: &tokio::runtime::Handle,
        url: Url,
        dest: PathBuf,
        manifest: Manifest,
        credential: StoredCredential,
        proxy_url: Option<String>,
        connections: usize,
        limit: Option<u64>,
    ) -> Result<Self, String> {
        let prepared = prepare_proxy(proxy_url, rt)?;
        let config = Config {
            credential,
            manifest,
            part_path: mdm_engine::naming::part_path(&dest),
            state_path: mdm_engine::state::state_path(&dest),
            output: dest.clone(),
            connections: connections.clamp(
                usize::from(crate::settings::TELEGRAM_CONNECTION_MIN),
                usize::from(crate::settings::TELEGRAM_CONNECTION_MAX),
            ),
            proxy_url: prepared.url.clone(),
            speed_limit: limit.filter(|v| *v > 0),
        };
        let handle = Handle::start(config, rt.clone()).map_err(|e| e.to_string())?;
        Ok(Self {
            handle,
            url,
            dest,
            limit: Mutex::new(limit.filter(|v| *v > 0)),
            _proxy: prepared,
        })
    }

    /// The app's uniform progress view, built from the crate's stats.
    pub fn snapshot(&self) -> mdm_engine::Snapshot {
        let stats = self.handle.stats();
        let state = match stats.phase {
            TgPhase::Connecting | TgPhase::Downloading => State::Downloading,
            TgPhase::Verifying => State::Verifying,
            TgPhase::Done => State::Done,
            TgPhase::Paused => State::Cancelled,
            TgPhase::Failed => State::Failed,
        };
        let downloaded = if stats.phase == TgPhase::Done {
            stats.total
        } else {
            stats.downloaded.min(stats.total)
        };
        let failure_text = stats
            .error
            .clone()
            .unwrap_or_else(|| "Telegram download failed".to_owned());
        let connections = stats
            .connections
            .iter()
            .map(|c| {
                let status = match c.state {
                    ConnState::Connecting => ConnStatus::Connecting,
                    ConnState::Receiving => ConnStatus::Receiving,
                    ConnState::Backoff => ConnStatus::Retrying(net_error("Telegram backoff/retry", false)),
                    ConnState::Finished => ConnStatus::Finished,
                    ConnState::Failed => ConnStatus::Failed(net_error(&failure_text, true)),
                };
                ConnView {
                    id: c.id,
                    downloaded: c.downloaded,
                    status,
                    speed: 0,
                    mirror: None,
                }
            })
            .collect();
        let events = stats
            .events
            .iter()
            .map(|e| Event {
                seq: e.seq,
                at: e.at,
                text: e.text.clone(),
            })
            .collect();
        mdm_engine::Snapshot {
            state,
            url: self.url.clone(),
            file: (stats.phase == TgPhase::Done).then(|| self.dest.clone()),
            size: Some(stats.total),
            downloaded,
            resumable: Some(true),
            segments: if stats.total > 0 {
                vec![SegmentView {
                    start: 0,
                    cursor: downloaded,
                    end: stats.total,
                }]
            } else {
                Vec::new()
            },
            connections,
            error: stats.error,
            failure: None,
            events,
            at_service: None,
            server: None,
            finishing: None,
            kept: None,
            checksum_warning: None,
            mirrors: Vec::new(),
        }
    }

    pub fn cancel(&self) {
        self.handle.cancel();
    }

    pub fn set_speed_limit(&self, rate: Option<u64>) {
        let rate = rate.filter(|v| *v > 0);
        *self.limit.lock().unwrap() = rate;
        self.handle.set_speed_limit(rate);
    }

    pub fn speed_limit(&self) -> Option<u64> {
        *self.limit.lock().unwrap()
    }
}

/// The result of a "Test connection" run, polled by the settings UI.
#[derive(Clone)]
pub enum BotCheckResult {
    Idle,
    Testing,
    Ok {
        username: String,
        /// The derived session when a bot login ran; None when a saved session was only
        /// checked with getMe.
        session: Option<StoredCredential>,
    },
    Failed {
        title: String,
        message: String,
    },
}

/// One in-flight "Test connection" check. It logs in on an in-memory session only when typed
/// credentials are tested; a cached or legacy session is checked with getMe only.
#[derive(Clone)]
pub struct BotCheck {
    state: Arc<Mutex<BotCheckResult>>,
}

impl Default for BotCheck {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(BotCheckResult::Idle)),
        }
    }
}

fn blocking_check<F>(fut: F) -> Result<(String, Option<StoredCredential>), AuthError>
where
    F: std::future::Future<Output = Result<VerifiedBot, AuthError>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| AuthError {
            kind: AuthErrorKind::Other,
            message: "Could not start a network check.".into(),
            wait_seconds: None,
        })?;
    let verified = rt.block_on(fut)?;
    Ok((verified.username, Some(verified.session)))
}

fn blocking_session<F>(fut: F) -> Result<(String, Option<StoredCredential>), AuthError>
where
    F: std::future::Future<Output = Result<String, AuthError>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| AuthError {
            kind: AuthErrorKind::Other,
            message: "Could not start a network check.".into(),
            wait_seconds: None,
        })?;
    let username = rt.block_on(fut)?;
    Ok((username, None))
}

impl BotCheck {
    pub fn state(&self) -> BotCheckResult {
        self.state.lock().unwrap().clone()
    }

    pub fn reset(&self) {
        *self.state.lock().unwrap() = BotCheckResult::Idle;
    }

    fn finish(&self, result: Result<(String, Option<StoredCredential>), AuthError>, ctx: &egui::Context) {
        let next = match result {
            Ok((username, session)) => BotCheckResult::Ok { username, session },
            Err(e) => BotCheckResult::Failed {
                title: e.category_label().to_owned(),
                message: e.message,
            },
        };
        *self.state.lock().unwrap() = next;
        ctx.request_repaint();
    }

    /// Tests typed credentials with one bot login on an in-memory session (no session file,
    /// no messages). On success the derived session is kept in the result until the dialog
    /// saves it into the keychain-backed settings.
    pub fn test_bot(&self, credential: BotCredential, proxy_url: Option<String>, ctx: &egui::Context) {
        *self.state.lock().unwrap() = BotCheckResult::Testing;
        let state = self.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = blocking_check(verify_bot(&credential, proxy_url));
            state.finish(result, &ctx);
        });
    }

    /// Tests a saved session with getMe only (no new login).
    pub fn test_session(&self, session: StoredCredential, proxy_url: Option<String>, ctx: &egui::Context) {
        *self.state.lock().unwrap() = BotCheckResult::Testing;
        let state = self.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = blocking_session(verify_session(&session, proxy_url));
            state.finish(result, &ctx);
        });
    }
}

/// One pending background bot login for starting a download. The result arrives on a channel
/// polled by the app loop; no session file is created.
pub struct PendingLogin {
    pub id: u64,
    pub account_id: u64,
    pub show: bool,
    pub credential: BotCredential,
    pub rx: std::sync::mpsc::Receiver<Result<VerifiedBot, String>>,
}

/// Logs in on a background thread using the same proxy selection as downloads, returning a
/// channel with the derived session (or a category-prefixed error).
pub fn login_async(credential: BotCredential, proxy_url: Option<String>) -> PendingLogin {
    let (tx, rx) = std::sync::mpsc::channel();
    let account_cred = credential.clone();
    std::thread::spawn(move || {
        let out = blocking_check(verify_bot(&credential, proxy_url));
        let mapped = match out {
            Ok((username, session)) => match session {
                Some(session) => Ok(VerifiedBot { username, session }),
                None => Err("Telegram login returned no session".to_owned()),
            },
            Err(e) => Err(format!("{}: {}", e.category_label(), e.message)),
        };
        let _ = tx.send(mapped);
    });
    PendingLogin {
        id: 0,
        account_id: 0,
        show: false,
        credential: account_cred,
        rx,
    }
}

fn net_error(cause: &str, connect: bool) -> mdm_engine::Error {
    mdm_engine::Error::Net {
        kind: if connect {
            mdm_engine::NetKind::Connect
        } else {
            mdm_engine::NetKind::Timeout
        },
        cause: cause.to_owned(),
    }
}

/// A path or link this app should hand to the Telegram manifest reader. `.torrent` and magnet
/// links have their own path in `handle_command`; these three forms are ours.
pub fn is_telegram_link(input: &str) -> bool {
    let lower = input.trim().trim_matches('"').to_ascii_lowercase();
    lower.starts_with("tgdl:") || is_manifest_path(&lower)
}

fn is_manifest_path(lower: &str) -> bool {
    lower.ends_with(".tgmanifest.json") || lower.ends_with(".tgmanifest") || lower.ends_with(".tgdl.json")
}

/// Reads a manifest from a `tgdl://` deep link or a local manifest path.
///
/// Supported deep links:
/// - `tgdl://download?manifest=<base64url or percent-encoded JSON>`
/// - `tgdl://download?path=<percent-encoded local manifest path>`
/// - `tgdl://manifest/<base64url JSON>`
///
/// Remote manifest URLs are deliberately not fetched: a deep link cannot make MDM make an
/// arbitrary HTTP request, and the manifest itself never needs credentials anyway.
pub fn manifest_from_input(input: &str) -> Result<Manifest, String> {
    let raw = input.trim();
    let unquoted = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    if unquoted
        .get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("tgdl:"))
    {
        let url = Url::parse(unquoted).map_err(|e| format!("Invalid tgdl link: {e}"))?;
        if !url.scheme().eq_ignore_ascii_case("tgdl") {
            return Err("Not a tgdl link".into());
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        let path = url.path().trim_matches('/');
        let action = if host.is_empty() {
            path.split('/').next().unwrap_or("").to_ascii_lowercase()
        } else {
            host
        };
        if !matches!(action.as_str(), "download" | "manifest" | "file") {
            return Err("Unsupported tgdl link action".into());
        }
        let query: std::collections::HashMap<String, String> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if let Some(manifest) = query.get("manifest") {
            let text = decode_manifest_text(manifest)?;
            return parse_manifest_text(&text);
        }
        if let Some(path) = query.get("path") {
            return read_manifest_file(Path::new(path));
        }
        if action == "manifest" && !path.is_empty() {
            let text = decode_manifest_text(path)?;
            return parse_manifest_text(&text);
        }
        return Err("tgdl link needs ?manifest=<base64url JSON> or ?path=<manifest file>".into());
    }
    read_manifest_file(Path::new(unquoted))
}

fn parse_manifest_text(text: &str) -> Result<Manifest, String> {
    if text.len() as u64 > MAX_MANIFEST_BYTES {
        return Err("Telegram manifest is too large".into());
    }
    Manifest::from_str(text).map_err(|e| e.to_string())
}

fn read_manifest_file(path: &Path) -> Result<Manifest, String> {
    Manifest::from_file(path).map_err(|e| format!("Cannot read Telegram manifest: {e}"))
}

fn decode_manifest_text(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.starts_with('{') {
        return Ok(raw.to_owned());
    }
    if raw.len() as u64 > MAX_MANIFEST_BYTES * 2 {
        return Err("Telegram manifest is too large".into());
    }
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    let bytes = URL_SAFE_NO_PAD
        .decode(raw)
        .or_else(|_| URL_SAFE.decode(raw))
        .or_else(|_| STANDARD_NO_PAD.decode(raw))
        .or_else(|_| STANDARD.decode(raw))
        .map_err(|_| "Telegram manifest in the link is not valid base64url".to_owned())?;
    String::from_utf8(bytes).map_err(|_| "Telegram manifest is not UTF-8".to_owned())
}

/// The synthetic URL stored on an `Item` for a Telegram task (stable, no secrets).
pub fn manifest_url(manifest: &Manifest) -> Result<Url, String> {
    Url::parse(&format!("tgdl://manifest/{}", manifest.sha256))
        .map_err(|e| format!("Cannot build Telegram task address: {e}"))
}

/// A short non-secret timestamp helper for tests and logs.
#[allow(dead_code)]
pub(crate) fn event_time() -> SystemTime {
    SystemTime::now()
}

#[cfg(test)]
mod tests {
    use super::*;
    use mdm_telegram::{Part, VERSION};

    fn sample_manifest() -> Manifest {
        let part = Part {
            dc_id: 5,
            document_id: 6141106585289631159,
            access_hash: -123,
            file_reference_hex: "00ff".into(),
            file_size: 4096 * 1024,
            start: 0,
            length: 4096 * 1024,
            source: Some("channel -1001 message 1".into()),
        };
        Manifest {
            version: VERSION,
            name: "sample.bin".into(),
            size: part.length,
            sha256: "0f".repeat(32),
            parts: vec![part],
        }
    }

    #[test]
    fn deep_link_roundtrip() {
        let m = sample_manifest();
        let json = m.to_json_pretty().unwrap();
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json.as_bytes());
        let link = format!("tgdl://download?manifest={encoded}");
        assert!(is_telegram_link(&link));
        assert_eq!(manifest_from_input(&link).unwrap(), m);
        let path_link = "tgdl://download?path=%2Ftmp%2Fdemo.tgmanifest.json";
        assert!(path_link.contains("path="));
        assert!(is_telegram_link(r"C:\Downloads\Demo.TGMANIFEST.JSON"));
        assert!(!is_telegram_link("https://example.com/a.zip"));
    }

    #[test]
    fn credential_debug_is_redacted() {
        let c = StoredCredential {
            api_id: 12345,
            auth_key: "ab".repeat(256),
            dc_id: 5,
            ip: "127.0.0.1".into(),
            port: 443,
        };
        let dbg = format!("{c:?}");
        assert!(!dbg.contains(&"ab".repeat(8)));
        assert!(dbg.contains("<redacted>"));
    }
}
