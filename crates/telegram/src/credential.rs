//! The Telegram credential kept in the app's setting (sealed / keychain). It only ever
//! lives in memory here; its Debug output is always redacted.

use std::fmt;
use std::net::Ipv4Addr;

use serde::{Deserialize, Serialize};

/// A 256-byte MTProto authorization key. Deliberately not `Clone`/`Debug`-printable.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthKey([u8; 256]);

impl AuthKey {
    /// Parses 512 hex digits (case-insensitive) into a key.
    pub fn from_hex(text: &str) -> Result<Self, CredentialError> {
        if text.len() != 512 {
            return Err(CredentialError::Invalid("auth key must be 256 bytes of hex"));
        }
        let bytes = hex::decode(text).map_err(|_| CredentialError::Invalid("auth key is not hex"))?;
        let mut key = [0u8; 256];
        key.copy_from_slice(&bytes);
        Ok(Self(key))
    }

    pub(crate) fn bytes(&self) -> &[u8; 256] {
        &self.0
    }
}

impl fmt::Debug for AuthKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthKey(<redacted>)")
    }
}

/// What a Telegram account setting holds: the bot's API id, authorization key and the DC
/// endpoint that key belongs to. Serialized as JSON inside the app's sealed secret field;
/// never logged.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredCredential {
    pub api_id: i32,
    /// 512 hex digits (256 bytes). Redacted from `Debug`.
    #[serde(alias = "auth_key_hex")]
    pub auth_key: String,
    pub dc_id: i32,
    pub ip: String,
    pub port: u16,
}

impl StoredCredential {
    /// Parses the JSON stored in the account setting.
    pub fn from_json(text: &str) -> Result<Self, CredentialError> {
        let c: Self = serde_json::from_str(text)
            .map_err(|_| CredentialError::Invalid("credential JSON is malformed"))?;
        c.validate()?;
        Ok(c)
    }

    pub fn validate(&self) -> Result<(), CredentialError> {
        if self.api_id <= 0 {
            return Err(CredentialError::Invalid("api_id must be positive"));
        }
        if self.dc_id <= 0 {
            return Err(CredentialError::Invalid("dc_id must be positive"));
        }
        if self.port == 0 {
            return Err(CredentialError::Invalid("port must not be zero"));
        }
        if self.ip.parse::<Ipv4Addr>().is_err() {
            return Err(CredentialError::Invalid("endpoint ip must be an IPv4 address"));
        }
        AuthKey::from_hex(&self.auth_key)?;
        Ok(())
    }

    pub(crate) fn auth_key(&self) -> Result<AuthKey, CredentialError> {
        AuthKey::from_hex(&self.auth_key)
    }
}

impl fmt::Debug for StoredCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredCredential")
            .field("api_id", &"<redacted>")
            .field("auth_key", &"<redacted>")
            .field("dc_id", &self.dc_id)
            .field("ip", &self.ip)
            .field("port", &self.port)
            .finish()
    }
}


/// One field of the bot credential form, for messages that name the field that is wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotField {
    ApiId,
    ApiHash,
    BotToken,
}

impl fmt::Display for BotField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl BotField {
    pub fn label(self) -> &'static str {
        match self {
            BotField::ApiId => "API ID",
            BotField::ApiHash => "API Hash",
            BotField::BotToken => "Bot token",
        }
    }
}

/// Why typed bot credentials were refused, naming the field.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{field}: {message}")]
pub struct BotFieldError {
    pub field: BotField,
    pub message: &'static str,
}

/// The three credentials a person types for a Telegram bot, plus the MTProto session derived
/// from them once a login succeeded. The session is cached so downloads reuse the same
/// authorization instead of logging in again. Debug output never prints any secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotCredential {
    pub api_id: i32,
    pub api_hash: String,
    pub bot_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<StoredCredential>,
}

impl BotCredential {
    pub fn new(api_id: i32, api_hash: impl Into<String>, bot_token: impl Into<String>) -> Self {
        Self {
            api_id,
            api_hash: api_hash.into(),
            bot_token: bot_token.into(),
            session: None,
        }
    }

    /// Trims and validates the three form fields. The error names the field at fault.
    pub fn parse_fields(
        api_id: &str,
        api_hash: &str,
        bot_token: &str,
    ) -> Result<Self, BotFieldError> {
        let api_id = api_id.trim();
        let api_hash = api_hash.trim();
        let bot_token = bot_token.trim();
        if api_id.is_empty() || !api_id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(BotFieldError {
                field: BotField::ApiId,
                message: "API ID must contain digits only.",
            });
        }
        let parsed = api_id.parse::<i32>().map_err(|_| BotFieldError {
            field: BotField::ApiId,
            message: "API ID is too large.",
        })?;
        if parsed <= 0 {
            return Err(BotFieldError {
                field: BotField::ApiId,
                message: "API ID must be a positive number.",
            });
        }
        let credential = Self::new(parsed, api_hash, bot_token);
        credential.validate_fields()?;
        Ok(credential)
    }

    pub fn validate_fields(&self) -> Result<(), BotFieldError> {
        if self.api_id <= 0 {
            return Err(BotFieldError {
                field: BotField::ApiId,
                message: "API ID must be a positive number.",
            });
        }
        if self.api_hash.len() != 32 || !self.api_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BotFieldError {
                field: BotField::ApiHash,
                message: "API Hash must be exactly 32 hexadecimal characters.",
            });
        }
        let token = self.bot_token.as_str();
        let valid = token.split_once(':').is_some_and(|(id, secret)| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && !secret.is_empty()
                && secret
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        });
        if !valid {
            return Err(BotFieldError {
                field: BotField::BotToken,
                message: "Bot token must be digits, a colon, then letters, digits, _ or -.",
            });
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), CredentialError> {
        self.validate_fields()
            .map_err(|e| CredentialError::Invalid(e.message))?;
        if let Some(session) = &self.session {
            session.validate()?;
            if session.api_id != self.api_id {
                return Err(CredentialError::Invalid(
                    "cached session does not match the API ID",
                ));
            }
        }
        Ok(())
    }

    pub fn from_json(text: &str) -> Result<Self, CredentialError> {
        let c: Self = serde_json::from_str(text)
            .map_err(|_| CredentialError::Invalid("bot credential JSON is malformed"))?;
        c.validate()?;
        Ok(c)
    }

    pub fn to_json(&self) -> Result<String, CredentialError> {
        self.validate()?;
        serde_json::to_string(self)
            .map_err(|_| CredentialError::Invalid("bot credential cannot be saved"))
    }

    pub fn with_session(mut self, session: StoredCredential) -> Self {
        self.session = Some(session);
        self
    }

    pub fn without_session(mut self) -> Self {
        self.session = None;
        self
    }
}

impl fmt::Debug for BotCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BotCredential")
            .field("api_id", &"<redacted>")
            .field("api_hash", &"<redacted>")
            .field("bot_token", &"<redacted>")
            .field(
                "session",
                &if self.session.is_some() {
                    "<redacted>"
                } else {
                    "none"
                },
            )
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    #[error("{0}")]
    Invalid(&'static str),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_parses_both_spellings_and_hides_the_key() {
        let key = "ab".repeat(256);
        for field in ["auth_key", "auth_key_hex"] {
            let text = format!(
                r#"{{"api_id":12345,"{field}":"{key}","dc_id":5,"ip":"91.108.56.181","port":443}}"#
            );
            let c = StoredCredential::from_json(&text).unwrap();
            assert_eq!(c.auth_key, key);
            assert_eq!(c.dc_id, 5);
            let shown = format!("{c:?}");
            assert!(!shown.contains(&key));
            assert!(!shown.contains("12345"));
            let key_debug = format!("{:?}", AuthKey::from_hex(&key).unwrap());
            assert_eq!(key_debug, "AuthKey(<redacted>)");
        }
    }

    #[test]
    fn credential_rejects_bad_fields_and_unknown_keys() {
        let key = "ab".repeat(256);
        let base = format!(
            r#"{{"api_id":1,"auth_key":"{key}","dc_id":5,"ip":"91.108.56.181","port":443}}"#
        );
        assert!(StoredCredential::from_json(&base).is_ok());
        let unknown = base.replace('}', r#","extra":"x"}"#);
        assert!(StoredCredential::from_json(&unknown).is_err());
        let short = base.replace(&key, "abcd");
        assert!(StoredCredential::from_json(&short).is_err());
        let bad_ip = base.replace("91.108.56.181", "not-an-ip");
        assert!(StoredCredential::from_json(&bad_ip).is_err());
        let zero_port = base.replace(r#""port":443"#, r#""port":0"#);
        assert!(StoredCredential::from_json(&zero_port).is_err());
    }

    #[test]
    fn bot_fields_are_validated_per_field_and_debug_is_redacted() {
        let hash = "0123456789abcdef0123456789abcdef";
        let token = "123456:Aa0_-z";
        let c = BotCredential::parse_fields(" 123456 ", hash, token).unwrap();
        assert_eq!(c.api_id, 123456);
        assert_eq!(c.api_hash, hash);
        assert_eq!(c.bot_token, token);
        let shown = format!("{c:?}");
        assert!(!shown.contains(hash));
        assert!(!shown.contains(token));
        assert!(!shown.contains("123456"));
        let json = c.to_json().unwrap();
        let back = BotCredential::from_json(&json).unwrap();
        assert_eq!(back, c);
        assert!(!json.contains("session"));

        let e = BotCredential::parse_fields("12a", hash, token).unwrap_err();
        assert_eq!(e.field, BotField::ApiId);
        let e = BotCredential::parse_fields("", hash, token).unwrap_err();
        assert_eq!(e.field, BotField::ApiId);
        let e = BotCredential::parse_fields("123", "0123", token).unwrap_err();
        assert_eq!(e.field, BotField::ApiHash);
        let e = BotCredential::parse_fields("123", &"g".repeat(32), token).unwrap_err();
        assert_eq!(e.field, BotField::ApiHash);
        for bad in ["12345abc:xyz", "123:abc def", "123:", ":abc", "123:abc:def", "123:a.b"] {
            let e = BotCredential::parse_fields("123", hash, bad).unwrap_err();
            assert_eq!(e.field, BotField::BotToken, "{bad}");
        }
        let key = "ab".repeat(256);
        let session = StoredCredential::from_json(&format!(
            r#"{{"api_id":123456,"auth_key":"{key}","dc_id":5,"ip":"91.108.56.181","port":443}}"#
        ))
        .unwrap();
        let with = c.clone().with_session(session);
        let json = with.to_json().unwrap();
        assert!(json.contains("\"session\""));
        let back = BotCredential::from_json(&json).unwrap();
        assert_eq!(back.session.as_ref().unwrap().dc_id, 5);
        let mut wrong = with.clone();
        wrong.api_id = 999;
        assert!(wrong.validate().is_err());
        let mut unknown = json.clone();
        unknown.pop();
        unknown.push_str(r#","extra":1}"#);
        assert!(BotCredential::from_json(&unknown).is_err());
    }

}
