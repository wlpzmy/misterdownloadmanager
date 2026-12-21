//! Telegram downloads for Mister Download Manager: grammers 0.12 over MTProto, an independent
//! crate so upstream app changes stay small. One manifest describes the file (name, size,
//! SHA-256, document byte ranges); credentials never enter a manifest or the log.

pub mod credential;
pub mod download;
pub mod manifest;

pub use credential::{AuthKey, CredentialError, StoredCredential};
pub use download::{
    CHUNK_SIZE, Config, ConnState, ConnStat, Error, Event, Handle, MAX_CONNECTIONS, Phase, Stats,
};
pub use manifest::{Manifest, ManifestError, Part, MAX_MANIFEST_BYTES, VERSION};

