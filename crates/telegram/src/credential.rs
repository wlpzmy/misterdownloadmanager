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
}
