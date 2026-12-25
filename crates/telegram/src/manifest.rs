//! A Telegram download manifest: a file name, total size, SHA-256 and one or more byte
//! ranges of Telegram documents, concatenated in order. It never holds credentials.

use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const VERSION: u32 = 1;
pub const MAX_MANIFEST_BYTES: u64 = 1 << 20;
pub const MAX_PARTS: usize = 100_000;
pub const MAX_NAME_BYTES: usize = 1024;

const OFFSET_ALIGN: u64 = 4096;

/// A manifest file's contents (`*.tgmanifest.json`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    /// Destination file name (no directory separators).
    pub name: String,
    /// Total file size: the sum of every part's `length`.
    pub size: u64,
    /// Lowercase hex SHA-256 of the assembled file, or an empty string when the source does
    /// not provide one before download (for example a t.me message link). An empty hash skips
    /// the final checksum comparison; the downloader still checks the exact byte count.
    pub sha256: String,
    pub parts: Vec<Part>,
}

/// A byte range of one Telegram document. Parts are concatenated in manifest order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    /// Datacenter the document lives in (must match the account credential's DC).
    pub dc_id: i32,
    pub document_id: i64,
    pub access_hash: i64,
    /// Telegram `file_reference`, hex encoded. Not a credential, but short-lived upstream.
    pub file_reference_hex: String,
    /// Full size of the Telegram document.
    pub file_size: u64,
    /// First byte of this part within the document; must be 4096-byte aligned.
    pub start: u64,
    /// Number of bytes taken from `start`.
    pub length: u64,
    /// Optional human-readable origin (channel/message), never a credential.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl Manifest {
    /// Reads a manifest file, refusing files over [`MAX_MANIFEST_BYTES`].
    pub fn from_file(path: &Path) -> Result<Self, ManifestError> {
        let meta = std::fs::metadata(path).map_err(|e| ManifestError::Io(e.to_string()))?;
        if !meta.is_file() {
            return Err(ManifestError::Invalid("manifest path is not a file".into()));
        }
        if meta.len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        let mut bytes = Vec::with_capacity(meta.len() as usize);
        std::fs::File::open(path)
            .and_then(|mut f| f.by_ref().take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes))
            .map_err(|e| ManifestError::Io(e.to_string()))?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        Self::from_bytes(&bytes)
    }

    /// Parses and validates manifest JSON bytes.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        let mut m: Self = serde_json::from_slice(bytes)
            .map_err(|e| ManifestError::Invalid(format!("manifest JSON: {e}")))?;
        m.validate()?;
        m.sha256.make_ascii_lowercase();
        Ok(m)
    }

    pub fn from_str(text: &str) -> Result<Self, ManifestError> {
        Self::from_bytes(text.as_bytes())
    }

    pub fn to_json_pretty(&self) -> Result<String, ManifestError> {
        serde_json::to_string_pretty(self)
            .map_err(|e| ManifestError::Invalid(format!("manifest JSON: {e}")))
    }

    /// Checks every invariant the downloader and file system rely on.
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.version != VERSION {
            return Err(ManifestError::Invalid("unsupported manifest version".into()));
        }
        validate_name(&self.name)?;
        if !self.sha256.is_empty()
            && (self.sha256.len() != 64
                || !self.sha256.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(ManifestError::Invalid(
                "sha256 must be empty or 64 hex digits".into(),
            ));
        }
        if self.parts.is_empty() {
            return Err(ManifestError::Invalid("manifest has no parts".into()));
        }
        if self.parts.len() > MAX_PARTS {
            return Err(ManifestError::Invalid("manifest has too many parts".into()));
        }
        let mut total = 0u64;
        for (i, p) in self.parts.iter().enumerate() {
            if p.dc_id <= 0 {
                return Err(ManifestError::Invalid("part dc_id must be positive".into()));
            }
            if p.document_id == 0 {
                return Err(ManifestError::Invalid("part document_id must not be zero".into()));
            }
            if p.file_size == 0 || p.length == 0 {
                return Err(ManifestError::Invalid("part sizes must be positive".into()));
            }
            if p.start % OFFSET_ALIGN != 0 {
                return Err(ManifestError::Invalid("part start must be 4096-byte aligned".into()));
            }
            let end = p
                .start
                .checked_add(p.length)
                .ok_or(ManifestError::Invalid("part range overflows".into()))?;
            if end > p.file_size {
                return Err(ManifestError::Invalid("part range exceeds document size".into()));
            }
            if p.file_reference_hex.is_empty()
                || !p.file_reference_hex.len().is_multiple_of(2)
                || !p.file_reference_hex.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(ManifestError::Invalid("part file_reference_hex is not even-length hex".into()));
            }
            if p.file_reference_hex.len() / 2 > 4096 {
                return Err(ManifestError::Invalid("part file_reference_hex is too long".into()));
            }
            if let Some(src) = &p.source
                && (src.len() > 512 || src.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'))
            {
                return Err(ManifestError::Invalid("part source must be a short single line".into()));
            }
            let _ = i;
            total = total
                .checked_add(p.length)
                .ok_or(ManifestError::Invalid("manifest size overflows".into()))?;
        }
        if total != self.size {
            return Err(ManifestError::Invalid("manifest size does not equal the sum of its parts".into()));
        }
        if self.size == 0 {
            return Err(ManifestError::Invalid("manifest size must be positive".into()));
        }
        Ok(())
    }

    pub fn reference(&self, part: &Part) -> Result<Vec<u8>, ManifestError> {
        let _ = self;
        hex::decode(&part.file_reference_hex)
            .map_err(|_| ManifestError::Invalid("part file_reference_hex is not hex".into()))
    }

    /// Stable fingerprint of all parts, used to reject a stale resume state.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.size.to_le_bytes());
        h.update(self.sha256.as_bytes());
        for p in &self.parts {
            h.update(p.dc_id.to_le_bytes());
            h.update(p.document_id.to_le_bytes());
            h.update(p.access_hash.to_le_bytes());
            h.update(p.file_reference_hex.as_bytes());
            h.update(p.file_size.to_le_bytes());
            h.update(p.start.to_le_bytes());
            h.update(p.length.to_le_bytes());
            h.update([0xff]);
        }
        hex::encode(h.finalize())
    }
}

fn validate_name(name: &str) -> Result<(), ManifestError> {
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_NAME_BYTES {
        return Err(ManifestError::Invalid("manifest name is empty or too long".into()));
    }
    if name.trim() != name || name == "." || name == ".." {
        return Err(ManifestError::Invalid("manifest name is not a plain file name".into()));
    }
    if name
        .chars()
        .any(|c| c == '/' || c == '\\' || c.is_control() || c == '\0')
    {
        return Err(ManifestError::Invalid("manifest name contains a path separator or control character".into()));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("cannot read manifest: {0}")]
    Io(String),
    #[error("manifest is larger than {MAX_MANIFEST_BYTES} bytes")]
    TooLarge,
    #[error("invalid manifest: {0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_json() -> String {
        format!(
            r#"{{
              "version": 1,
              "name": "sample.bin",
              "size": 8192,
              "sha256": "{}",
              "parts": [
                {{"dc_id":5,"document_id":1,"access_hash":2,"file_reference_hex":"00ff",
                  "file_size":16384,"start":0,"length":4096,"source":"tg://x"}},
                {{"dc_id":5,"document_id":1,"access_hash":2,"file_reference_hex":"00ff",
                  "file_size":16384,"start":4096,"length":4096}}
              ]
            }}"#,
            "AB".repeat(32)
        )
    }

    #[test]
    fn manifest_accepts_a_valid_file_and_normalises_hash() {
        let m = Manifest::from_bytes(sample_json().as_bytes()).unwrap();
        assert_eq!(m.name, "sample.bin");
        assert_eq!(m.size, 8192);
        assert_eq!(m.parts.len(), 2);
        assert_eq!(m.sha256, "ab".repeat(32));
        assert_eq!(m.reference(&m.parts[0]).unwrap(), vec![0x00, 0xff]);
        let again = Manifest::from_bytes(sample_json().as_bytes()).unwrap();
        assert_eq!(m.fingerprint(), again.fingerprint());
        let mut changed = m.clone();
        changed.parts[1].start = 8192;
        assert_ne!(m.fingerprint(), changed.fingerprint());
    }

    #[test]
    fn manifest_accepts_an_unknown_hash_but_rejects_malformed_hashes() {
        let base = sample_json().replace(&"AB".repeat(32), "");
        let m = Manifest::from_bytes(base.as_bytes()).unwrap();
        assert!(m.sha256.is_empty());
        assert_eq!(m.fingerprint(), Manifest::from_bytes(base.as_bytes()).unwrap().fingerprint());
        let short = sample_json().replace(&"AB".repeat(32), "abcd");
        assert!(Manifest::from_bytes(short.as_bytes()).is_err());
        let spaced = sample_json().replace(&"AB".repeat(32), &format!(" {} ", "ab".repeat(32)));
        assert!(Manifest::from_bytes(spaced.as_bytes()).is_err());
    }

    #[test]
    fn manifest_rejects_unsafe_names_and_bad_ranges() {
        let base = sample_json();
        for name in ["../x", "a/b", "a\\b", "", " x", ".."] {
            let json = base.replace("sample.bin", name);
            assert!(Manifest::from_bytes(json.as_bytes()).is_err(), "name={name:?}");
        }
        // start not aligned to 4096
        let unaligned = base.replace(r#""start":4096"#, r#""start":2048"#);
        assert!(Manifest::from_bytes(unaligned.as_bytes()).is_err());
        // declared total size doesn't match the part lengths
        let wrong_size = base.replace(r#""size": 8192"#, r#""size": 8193"#);
        assert!(Manifest::from_bytes(wrong_size.as_bytes()).is_err());
        // part runs past the document
        let past_end = base.replace(r#""start":4096,"length":4096"#, r#""start":8192,"length":12288"#);
        assert!(Manifest::from_bytes(past_end.as_bytes()).is_err());
        // unknown field
        let extra = base.replace(r#""version": 1,"#, r#""version": 1,"extra": true,"#);
        assert!(Manifest::from_bytes(extra.as_bytes()).is_err());
    }
}
