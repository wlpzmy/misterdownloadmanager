//! Resolving public and private Telegram message links (`t.me/...`) into download manifests.
//!
//! A link is resolved with the account's saved MTProto session: resolve the channel, fetch the
//! message, and turn its document locator into the same single-part manifest the downloader
//! already fetches over several connections. Credentials never enter the manifest or its source.

use std::fmt;
use std::time::Duration;

use grammers_client::media::{Document, Media};
use grammers_client::session::types::{PeerAuth, PeerId, PeerKind, PeerRef};
use grammers_client::tl;
use url::Url;

use crate::auth::{AuthError, classify, connect_stored};
use crate::credential::StoredCredential;
use crate::manifest::{Manifest, Part, VERSION};

const RESOLVE_TIMEOUT: Duration = Duration::from_secs(60);

/// A public `https://t.me/<username>/<message_id>` or private
/// `https://t.me/c/<channel_id>/<message_id>` message link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelegramLink {
    Public { username: String, message_id: i32 },
    Private { channel_id: i64, message_id: i32 },
}

impl TelegramLink {
    /// Parses a message link. Only single-message public/private channel links are accepted;
    /// invites (`t.me/+...`, `t.me/joinchat/...`), media albums, channel roots and usernames
    /// without a message id are refused rather than guessed.
    pub fn parse(input: &str) -> Result<Self, LinkError> {
        let raw = input.trim().trim_matches('"');
        let url = Url::parse(raw).map_err(|_| LinkError::Invalid("Not a valid Telegram link".into()))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(LinkError::Invalid("Telegram link must use http or https".into()));
        }
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if !matches!(host.as_str(), "t.me" | "www.t.me" | "telegram.me" | "www.telegram.me") {
            return Err(LinkError::Invalid("Not a t.me message link".into()));
        }
        let segments: Vec<&str> = url
            .path_segments()
            .map(|s| s.filter(|p| !p.is_empty()).collect())
            .unwrap_or_default();
        if segments.first() == Some(&"c") {
            if segments.len() != 3 {
                return Err(LinkError::Invalid(
                    "Private links must look like https://t.me/c/<channel_id>/<message_id>".into(),
                ));
            }
            let channel_id = parse_positive_i64(segments[1], "channel id")?;
            let message_id = parse_message_id(segments[2])?;
            return Ok(Self::Private { channel_id, message_id });
        }
        if segments.len() != 2 {
            return Err(LinkError::Invalid(
                "Public links must look like https://t.me/<username>/<message_id>".into(),
            ));
        }
        let username = segments[0];
        let lower = username.to_ascii_lowercase();
        if username.starts_with('+')
            || matches!(
                lower.as_str(),
                "c" | "s" | "joinchat" | "addstickers" | "addlist" | "addemoji" | "proxy"
                    | "socks" | "contact" | "share" | "iv" | "login"
            )
        {
            return Err(LinkError::Invalid("Unsupported or invite Telegram link".into()));
        }
        if !username
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || username.starts_with('_')
        {
            return Err(LinkError::Invalid("Invalid Telegram channel username".into()));
        }
        let message_id = parse_message_id(segments[1])?;
        Ok(Self::Public {
            username: username.to_owned(),
            message_id,
        })
    }

    /// Canonical public form, safe to store in a manifest or show in the download list.
    pub fn canonical_url(&self) -> String {
        match self {
            Self::Public { username, message_id } => {
                format!("https://t.me/{username}/{message_id}")
            }
            Self::Private { channel_id, message_id } => {
                format!("https://t.me/c/{channel_id}/{message_id}")
            }
        }
    }
}

impl fmt::Display for TelegramLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_url())
    }
}

/// True for a URL whose host is a Telegram message-link host, so a malformed message link is
/// refused by the Telegram path instead of being treated as an ordinary HTTP download.
pub fn looks_like_telegram_url(input: &str) -> bool {
    let raw = input.trim().trim_matches('"');
    Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|h| matches!(h.as_str(), "t.me" | "www.t.me" | "telegram.me" | "www.telegram.me"))
}

fn parse_positive_i64(text: &str, what: &str) -> Result<i64, LinkError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LinkError::Invalid(format!("Invalid {what}")));
    }
    let value: i64 = text
        .parse()
        .map_err(|_| LinkError::Invalid(format!("Invalid {what}")))?;
    if value <= 0 {
        return Err(LinkError::Invalid(format!("{what} must be positive")));
    }
    Ok(value)
}

fn parse_message_id(text: &str) -> Result<i32, LinkError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LinkError::Invalid("Invalid message id".into()));
    }
    let value: i32 = text
        .parse()
        .map_err(|_| LinkError::Invalid("Invalid message id".into()))?;
    if value <= 0 {
        return Err(LinkError::Invalid("Message id must be positive".into()));
    }
    Ok(value)
}

/// What a resolved message holds: the manifest to download plus display metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    pub link: TelegramLink,
    pub manifest: Manifest,
    pub mime_type: String,
    pub size: u64,
    pub dc_id: i32,
    pub channel_id: i64,
}

/// Why a message link could not be resolved. Messages never include credentials or file
/// references.
#[derive(Clone, Debug)]
pub enum LinkError {
    Invalid(String),
    Auth(AuthError),
    NotFound(String),
    NoDocument(String),
    Unsupported(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m) | Self::NotFound(m) | Self::NoDocument(m) | Self::Unsupported(m) => {
                f.write_str(m)
            }
            Self::Auth(e) => write!(f, "Telegram: {}", e.message),
        }
    }
}

impl std::error::Error for LinkError {}

impl From<AuthError> for LinkError {
    fn from(e: AuthError) -> Self {
        Self::Auth(e)
    }
}

/// Resolves a t.me message link with the saved account and returns a single-document manifest.
/// The document file reference is refreshed from Telegram on every call; no local state is kept.
pub async fn resolve_link(
    credential: &StoredCredential,
    proxy_url: Option<String>,
    input: &str,
) -> Result<ResolvedLink, LinkError> {
    let link = TelegramLink::parse(input)?;
    let (client, task, _prepared) = connect_stored(credential, proxy_url).await?;
    let outcome = tokio::time::timeout(RESOLVE_TIMEOUT, async {
        let (peer, channel_id) = match &link {
            TelegramLink::Public { username, .. } => {
                let found = client
                    .resolve_username(username)
                    .await
                    .map_err(|e| LinkError::Auth(classify(&e)))?;
                let peer = found.ok_or_else(|| {
                    LinkError::NotFound(format!("Telegram channel @{username} was not found"))
                })?;
                let kind = peer.id().kind();
                if kind == PeerKind::User {
                    return Err(LinkError::Unsupported(
                        "Only Telegram channel message links are supported".into(),
                    ));
                }
                let channel_id = peer.id().bare_id().unwrap_or(0);
                let peer_ref = peer
                    .to_ref()
                    .await
                    .map_err(|e| LinkError::Auth(AuthError {
                        kind: crate::AuthErrorKind::Network,
                        message: format!("Could not address the channel: {e}"),
                        wait_seconds: None,
                    }))?
                    .ok_or_else(|| {
                        LinkError::Unsupported(
                            "The Telegram account has no access to this channel".into(),
                        )
                    })?;
                (peer_ref, channel_id)
            }
            TelegramLink::Private { channel_id, .. } => {
                let peer_ref = match find_private_channel(&client, *channel_id).await {
                    Ok(peer_ref) => peer_ref,
                    Err(_) => {
                        // Bots have no dialog list (Telegram answers BOT_METHOD_INVALID), so
                        // resolve the channel with `channels.getChannels` by bare id. That call
                        // returns the channel's access_hash when the bot is a member, which is
                        // required to address the private peer in `messages.getHistory`.
                        let request = tl::functions::channels::GetChannels {
                            id: vec![tl::enums::InputChannel::Channel(tl::types::InputChannel {
                                channel_id: *channel_id,
                                access_hash: 0,
                            })],
                        };
                        let response = client.invoke(&request).await.map_err(|e| {
                            let err = classify(&e);
                            if err.message.contains("CHANNEL_PRIVATE")
                                || err.message.contains("CHANNEL_INVALID")
                                || err.message.contains("CHAT_ID_INVALID")
                            {
                                LinkError::Unsupported(
                                    "This Telegram account cannot read that private channel; join it with that account first"
                                        .into(),
                                )
                            } else {
                                LinkError::Auth(err)
                            }
                        })?;
                        let mut resolved = None;
                        for chat in response.chats() {
                            if let tl::enums::Chat::Channel(channel) = chat {
                                if channel.id == *channel_id {
                                    if let Some(hash) = channel.access_hash {
                                        resolved = Some(PeerRef {
                                            id: PeerId::channel_unchecked(*channel_id),
                                            auth: PeerAuth::from_hash(hash),
                                        });
                                    }
                                    break;
                                }
                            }
                        }
                        resolved.ok_or_else(|| {
                            LinkError::Unsupported(
                                "This Telegram account cannot read that private channel; join it with that account first"
                                    .into(),
                            )
                        })?
                    }
                };
                (peer_ref, *channel_id)
            }
        };
        let message_id = match link {
            TelegramLink::Public { message_id, .. } | TelegramLink::Private { message_id, .. } => {
                message_id
            }
        };
        let mut messages = client
            .get_messages_by_id(peer, &[message_id])
            .await
            .map_err(|e| {
                let err = classify(&e);
                if err.message.contains("CHANNEL_PRIVATE")
                    || err.message.contains("CHANNEL_INVALID")
                    || err.message.contains("CHAT_ID_INVALID")
                {
                    LinkError::Unsupported(
                        "This Telegram account cannot read that private channel; join it with that account first"
                            .into(),
                    )
                } else {
                    LinkError::Auth(err)
                }
            })?;
        let message = messages
            .pop()
            .flatten()
            .ok_or_else(|| LinkError::NotFound("Telegram message was not found (deleted or inaccessible)".into()))?;
        let media = message
            .media()
            .ok_or_else(|| LinkError::NoDocument("This Telegram message has no file attachment".into()))?;
        let Media::Document(doc) = media else {
            return Err(LinkError::Unsupported(
                "Only Telegram document/video/audio/file messages are supported".into(),
            ));
        };
        document_to_manifest(&link, &doc, channel_id, credential.dc_id)
    })
    .await;
    task.abort();
    match outcome {
        Ok(result) => result,
        Err(_) => Err(LinkError::Auth(AuthError {
            kind: crate::AuthErrorKind::Network,
            message: "Timed out resolving the Telegram message".into(),
            wait_seconds: None,
        })),
    }
}

async fn find_private_channel(
    client: &grammers_client::Client,
    channel_id: i64,
) -> Result<PeerRef, LinkError> {
    let mut dialogs = client.iter_dialogs();
    loop {
        let dialog = dialogs
            .next()
            .await
            .map_err(|e| LinkError::Auth(classify(&e)))?;
        let Some(dialog) = dialog else {
            break;
        };
        let id = dialog.peer.id();
        if id.kind() == PeerKind::Channel && id.bare_id() == Some(channel_id) {
            return dialog
                .peer
                .to_ref()
                .await
                .map_err(|e| LinkError::Auth(AuthError {
                    kind: crate::AuthErrorKind::Network,
                    message: format!("Could not address the channel: {e}"),
                    wait_seconds: None,
                }))?
                .ok_or_else(|| {
                    LinkError::Unsupported(
                        "The Telegram account has no access to this private channel".into(),
                    )
                });
        }
    }
    Err(LinkError::Unsupported(
        "Private channel is not in this Telegram account's chat list; join it with that account first"
            .into(),
    ))
}

fn document_to_manifest(
    link: &TelegramLink,
    doc: &Document,
    channel_id: i64,
    account_dc: i32,
) -> Result<ResolvedLink, LinkError> {
    let raw = match doc.raw.document.as_ref() {
        Some(tl::enums::Document::Document(d)) => d,
        _ => return Err(LinkError::NoDocument("Telegram message document is empty".into())),
    };
    if raw.size <= 0 {
        return Err(LinkError::Unsupported("Telegram document has an invalid size".into()));
    }
    if raw.file_reference.is_empty() {
        return Err(LinkError::Unsupported(
            "Telegram document has no file reference".into(),
        ));
    }
    if raw.dc_id != account_dc {
        return Err(LinkError::Unsupported(format!(
            "This document is on Telegram DC {} but the saved session is on DC {}; cross-DC download is not supported yet",
            raw.dc_id, account_dc
        )));
    }
    let size = raw.size as u64;
    let fallback = fallback_name(raw.id, &raw.mime_type);
    let name = safe_file_name(doc.name(), &fallback);
    let source = link.canonical_url();
    let part = Part {
        dc_id: raw.dc_id,
        document_id: raw.id,
        access_hash: raw.access_hash,
        file_reference_hex: hex::encode(&raw.file_reference),
        file_size: size,
        start: 0,
        length: size,
        source: Some(source),
    };
    let manifest = Manifest {
        version: VERSION,
        name,
        size,
        sha256: String::new(),
        parts: vec![part],
    };
    manifest.validate().map_err(|e| LinkError::Unsupported(e.to_string()))?;
    Ok(ResolvedLink {
        link: link.clone(),
        manifest,
        mime_type: raw.mime_type.clone(),
        size,
        dc_id: raw.dc_id,
        channel_id,
    })
}

fn fallback_name(document_id: i64, mime: &str) -> String {
    let ext = match mime {
        "video/mp4" => "mp4",
        "video/x-matroska" => "mkv",
        "video/webm" => "webm",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/ogg" => "ogg",
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        _ => "bin",
    };
    format!("telegram-{document_id}.{ext}")
}

/// Keeps a document's original name when it is already a safe plain file name; otherwise
/// replaces path separators/control characters and bounds the length.
pub fn safe_file_name(given: Option<&str>, fallback: &str) -> String {
    let Some(given) = given else {
        return fallback.to_owned();
    };
    let cleaned: String = given
        .chars()
        .map(|c| if c == '/' || c == '\\' || c.is_control() || c == '\0' { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim().to_owned();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return fallback.to_owned();
    }
    if cleaned.len() <= 200 {
        return cleaned;
    }
    // Preserve the extension when shortening a long name.
    let ext = std::path::Path::new(&cleaned)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let max_stem = 200usize.saturating_sub(ext.len());
    let stem_part = cleaned.strip_suffix(&ext).unwrap_or(&cleaned);
    let mut stem = stem_part.to_owned();
    while stem.len() > max_stem {
        stem.pop();
    }
    format!("{stem}{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_public_and_private_message_links() {
        assert_eq!(
            TelegramLink::parse("https://t.me/yfqh06/2227?single").unwrap(),
            TelegramLink::Public { username: "yfqh06".into(), message_id: 2227 }
        );
        assert_eq!(
            TelegramLink::parse(" http://www.t.me/c/1305510420/42 ").unwrap(),
            TelegramLink::Private { channel_id: 1305510420, message_id: 42 }
        );
        for bad in [
            "https://t.me/yfqh06",
            "https://t.me/+AbCdEf",
            "https://t.me/joinchat/AbCdEf",
            "https://t.me/c/abc/1",
            "https://t.me/c/123/0",
            "https://example.com/yfqh06/2227",
            "https://t.me/yfqh06/2227/extra",
        ] {
            assert!(TelegramLink::parse(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn safe_names_do_not_escape_directories() {
        assert_eq!(safe_file_name(Some("film.mp4"), "x.bin"), "film.mp4");
        assert_eq!(safe_file_name(Some("../a\\b"), "x.bin"), ".._a_b");
        assert_eq!(safe_file_name(Some(".."), "x.bin"), "x.bin");
        assert_eq!(safe_file_name(None, "x.bin"), "x.bin");
    }
}
