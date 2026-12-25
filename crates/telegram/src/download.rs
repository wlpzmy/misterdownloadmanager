//! The downloader: N independent grammers sender pools sharing one authorization key,
//! 512 KiB `upload.getFile` chunks, a `.part` file with a JSON resume state, global
//! FloodWait backoff and a final SHA-256 check.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use grammers_client::InvocationError;
use grammers_client::sender::{ConnectionParams, NoRetries, SenderPool, SenderPoolHandle};
use grammers_client::session::Session as _;
use grammers_client::session::storages::MemorySession;
use grammers_client::session::types::DcOption;
use grammers_client::tl;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::credential::{CredentialError, StoredCredential};
use crate::manifest::{Manifest, ManifestError};

/// Telegram's maximum `upload.getFile` chunk used by these downloads (512 KiB).
pub const CHUNK_SIZE: u64 = 512 * 1024;
pub const MAX_CONNECTIONS: usize = 32;
/// `upload.getFile` requires `offset` and `limit` to be multiples of this.
const LIMIT_ALIGN: u64 = 4096;
const SAVE_INTERVAL: Duration = Duration::from_millis(500);
const MAX_STATE_BYTES: u64 = 64 * 1024 * 1024;
const STATE_VERSION: u32 = 1;

/// What a download is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Opening the pools and warming up the connections.
    Connecting,
    /// Fetching missing 512 KiB chunks.
    Downloading,
    /// Every chunk is on disk; checking SHA-256 and placing the finished file.
    Verifying,
    /// Finished and verified.
    Done,
    /// Stopped by the user; `.part` and state are kept for a later Resume.
    Paused,
    /// Stopped by an error; the error says why.
    Failed,
}

/// What a connection is doing now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Receiving,
    Backoff,
    Finished,
    Failed,
}

/// One pool's counters, for the progress window's Connections tab.
#[derive(Clone, Debug)]
pub struct ConnStat {
    pub id: u32,
    pub downloaded: u64,
    pub chunks: u64,
    pub state: ConnState,
}

/// One line for the download's event log.
#[derive(Clone, Debug)]
pub struct Event {
    pub seq: u64,
    pub at: SystemTime,
    pub text: String,
}

/// A consistent snapshot of a run, safe to call from the UI thread.
#[derive(Clone, Debug)]
pub struct Stats {
    pub phase: Phase,
    pub downloaded: u64,
    pub total: u64,
    pub chunks_total: usize,
    pub chunks_done: usize,
    /// Chunks already on disk when this run started (from the resume state).
    pub resumed_chunks: usize,
    pub connections: Vec<ConnStat>,
    pub flood_waits: u64,
    pub flood_seconds: u64,
    pub retries: u64,
    pub error: Option<String>,
    pub events: Vec<Event>,
}

/// Everything needed to download one manifest to one path.
#[derive(Clone)]
pub struct Config {
    pub credential: StoredCredential,
    pub manifest: Manifest,
    pub output: PathBuf,
    /// The working file; normally `naming::part_path(&output)`.
    pub part_path: PathBuf,
    /// The resume state; normally `state::state_path(&output)`.
    pub state_path: PathBuf,
    /// Number of independent TCP connections / sender pools (1..=32).
    pub connections: usize,
    /// Optional `socks5://host:port` proxy; requires the `proxy` feature.
    pub proxy_url: Option<String>,
    pub speed_limit: Option<u64>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("credential", &self.credential)
            .field("name", &self.manifest.name)
            .field("size", &self.manifest.size)
            .field("sha256", &"<redacted>")
            .field("parts", &self.manifest.parts.len())
            .field("output", &self.output)
            .field("part_path", &self.part_path)
            .field("state_path", &self.state_path)
            .field("connections", &self.connections)
            .field("proxy_url", &self.proxy_url.as_deref().map(redact_proxy))
            .field("speed_limit", &self.speed_limit)
            .finish()
    }
}

impl Config {
    /// Checks the credential, manifest, connection count and proxy feature before starting.
    pub fn validate(&self) -> Result<(), Error> {
        self.credential.validate()?;
        self.manifest.validate()?;
        if self.connections == 0 || self.connections > MAX_CONNECTIONS {
            return Err(Error::InvalidConfig(format!(
                "connections must be between 1 and {MAX_CONNECTIONS}"
            )));
        }
        if self.output.as_os_str().is_empty() {
            return Err(Error::InvalidConfig("output path is empty".into()));
        }
        if self.part_path == self.output
            || self.state_path == self.output
            || self.part_path == self.state_path
        {
            return Err(Error::InvalidConfig(
                "output, part and state paths must differ".into(),
            ));
        }
        if self
            .manifest
            .parts
            .iter()
            .any(|p| p.dc_id != self.credential.dc_id)
        {
            return Err(Error::InvalidConfig(
                "manifest part DC does not match the credential's DC".into(),
            ));
        }
        #[cfg(not(feature = "proxy"))]
        if self
            .proxy_url
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            return Err(Error::InvalidConfig(
                "a proxy was requested but this build has no proxy support".into(),
            ));
        }
        if let Some(limit) = self.speed_limit
            && limit == 0
        {
            return Err(Error::InvalidConfig("speed limit must be positive".into()));
        }
        Ok(())
    }
}

/// Errors from configuring or running a download. Never includes credentials.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("telegram credential: {0}")]
    Credential(#[from] CredentialError),
    #[error("telegram manifest: {0}")]
    Manifest(#[from] ManifestError),
    #[error("invalid telegram download: {0}")]
    InvalidConfig(String),
    #[error("{0}")]
    Run(String),
}

/// A running (or finished) Telegram download. Dropping the handle does not stop the task.
#[derive(Clone)]
pub struct Handle {
    shared: Arc<Shared>,
}

impl Handle {
    /// Validates `config` synchronously and starts the download on `rt`.
    pub fn start(config: Config, rt: tokio::runtime::Handle) -> Result<Self, Error> {
        config.validate()?;
        let shared = Arc::new(Shared::new(&config));
        let handle = Self {
            shared: shared.clone(),
        };
        let guard_inner = shared.inner.clone();
        let task = rt.spawn(drive(config, shared));
        // A panicked or aborted task must not leave the UI stuck at Downloading.
        rt.spawn(async move {
            if let Err(err) = task.await {
                let mut inner = guard_inner.lock().unwrap();
                if !matches!(inner.phase, Phase::Done | Phase::Paused | Phase::Failed) {
                    inner.phase = Phase::Failed;
                    inner.error = Some(format!("telegram download task stopped unexpectedly: {err}"));
                    push_event_locked(&mut inner, "Failed: background task stopped unexpectedly");
                }
            }
        });
        Ok(handle)
    }

    /// Current phase, bytes and connections.
    pub fn stats(&self) -> Stats {
        let inner = self.shared.inner.lock().unwrap();
        Stats {
            phase: inner.phase,
            downloaded: inner.downloaded,
            total: inner.total,
            chunks_total: inner.chunks_total,
            chunks_done: inner.chunks_done,
            resumed_chunks: inner.resumed_chunks,
            connections: inner.connections.clone(),
            flood_waits: inner.flood_waits,
            flood_seconds: inner.flood_seconds,
            retries: inner.retries,
            error: inner.error.clone(),
            events: inner.events.clone(),
        }
    }

    /// Stop after the current in-flight chunks; `.part` and state are saved as Paused.
    pub fn cancel(&self) {
        self.shared.cancel.cancel();
    }

    /// Change the aggregate byte rate limit while running (`None`: unlimited).
    pub fn set_speed_limit(&self, rate: Option<u64>) {
        *self.shared.limit.lock().unwrap() = rate;
    }

    pub fn speed_limit(&self) -> Option<u64> {
        *self.shared.limit.lock().unwrap()
    }
}

#[derive(Clone)]
struct Chunk {
    part: usize,
    /// Byte offset within the part's range (multiple of CHUNK_SIZE).
    offset: u64,
    len: u32,
    /// Byte offset in the assembled file.
    global: u64,
}

struct Inner {
    phase: Phase,
    downloaded: u64,
    total: u64,
    chunks_total: usize,
    chunks_done: usize,
    resumed_chunks: usize,
    connections: Vec<ConnStat>,
    flood_waits: u64,
    flood_seconds: u64,
    retries: u64,
    error: Option<String>,
    events: Vec<Event>,
    event_seq: u64,
}

struct Tracker {
    bits: Vec<bool>,
    done: usize,
    downloaded: u64,
}

struct Shared {
    cancel: CancellationToken,
    inner: Arc<Mutex<Inner>>,
    tracker: Mutex<Tracker>,
    limit: Mutex<Option<u64>>,
    next_slot: Mutex<Option<tokio::time::Instant>>,
    backoff_until: Mutex<Option<tokio::time::Instant>>,
    save_gate: Mutex<Instant>,
}

impl Shared {
    fn new(config: &Config) -> Self {
        Self {
            cancel: CancellationToken::new(),
            inner: Arc::new(Mutex::new(Inner {
                phase: Phase::Connecting,
                downloaded: 0,
                total: config.manifest.size,
                chunks_total: count_chunks(&config.manifest),
                chunks_done: 0,
                resumed_chunks: 0,
                connections: (0..config.connections)
                    .map(|i| ConnStat {
                        id: i as u32,
                        downloaded: 0,
                        chunks: 0,
                        state: ConnState::Connecting,
                    })
                    .collect(),
                flood_waits: 0,
                flood_seconds: 0,
                retries: 0,
                error: None,
                events: Vec::new(),
                event_seq: 0,
            })),
            tracker: Mutex::new(Tracker {
                bits: vec![false; count_chunks(&config.manifest)],
                done: 0,
                downloaded: 0,
            }),
            limit: Mutex::new(config.speed_limit),
            next_slot: Mutex::new(None),
            backoff_until: Mutex::new(None),
            save_gate: Mutex::new(Instant::now() - SAVE_INTERVAL),
        }
    }

    fn push_event(&self, text: impl Into<String>) {
        let text = text.into();
        let mut inner = self.inner.lock().unwrap();
        push_event_locked(&mut inner, &text);
    }

    fn set_phase(&self, phase: Phase) {
        self.inner.lock().unwrap().phase = phase;
    }

    fn mark_paused(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            if !matches!(inner.phase, Phase::Done | Phase::Failed) {
                inner.phase = Phase::Paused;
            }
        }
        self.push_event("Paused");
    }

    fn mark_failed(&self, reason: impl Into<String>) {
        let reason = reason.into();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.phase = Phase::Failed;
            inner.error = Some(reason.clone());
            push_event_locked(&mut inner, &format!("Failed: {reason}"));
            for c in &mut inner.connections {
                if c.state != ConnState::Finished {
                    c.state = ConnState::Failed;
                }
            }
        }
    }

    fn conn_state(&self, id: usize, state: ConnState) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(c) = inner.connections.get_mut(id) {
            c.state = state;
        }
    }

    fn conn_added(&self, id: usize, bytes: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(c) = inner.connections.get_mut(id) {
            c.downloaded = c.downloaded.saturating_add(bytes);
            c.chunks = c.chunks.saturating_add(1);
            c.state = ConnState::Receiving;
        }
    }

    fn record_retry(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.retries = inner.retries.saturating_add(1);
    }

    fn record_flood(&self, secs: u64) {
        let now = tokio::time::Instant::now();
        let until = now + Duration::from_secs(secs);
        let mut backoff = self.backoff_until.lock().unwrap();
        if backoff.is_none_or(|t| until > t) {
            *backoff = Some(until);
        }
        drop(backoff);
        let mut inner = self.inner.lock().unwrap();
        inner.flood_waits = inner.flood_waits.saturating_add(1);
        inner.flood_seconds = inner.flood_seconds.saturating_add(secs);
        push_event_locked(&mut inner, &format!("FloodWait {secs}s: all connections paused"));
    }

    /// Waits until the shared FloodWait deadline passes; false if cancelled meanwhile.
    async fn wait_backoff(&self) -> bool {
        loop {
            let until = *self.backoff_until.lock().unwrap();
            let now = tokio::time::Instant::now();
            match until {
                Some(t) if t > now => {
                    tokio::select! {
                        _ = self.cancel.cancelled() => return false,
                        _ = tokio::time::sleep_until(t) => {}
                    }
                }
                _ => return true,
            }
        }
    }

    async fn throttle(&self, bytes: u64) -> bool {
        let rate = *self.limit.lock().unwrap();
        let Some(rate) = rate.filter(|r| *r > 0) else {
            return true;
        };
        let now = tokio::time::Instant::now();
        let slot = {
            let mut next = self.next_slot.lock().unwrap();
            let base = next.map_or(now, |t| t.max(now));
            let slot = base + Duration::from_secs_f64(bytes as f64 / rate as f64);
            *next = Some(slot);
            slot
        };
        if slot > now {
            tokio::select! {
                _ = self.cancel.cancelled() => return false,
                _ = tokio::time::sleep_until(slot) => {}
            }
        }
        true
    }

    fn mark_chunk_done(&self, idx: usize, bytes: u64) {
        let newly = {
            let mut t = self.tracker.lock().unwrap();
            if t.bits.get(idx).copied().unwrap_or(false) {
                false
            } else {
                t.bits[idx] = true;
                t.done += 1;
                t.downloaded = t.downloaded.saturating_add(bytes);
                true
            }
        };
        if newly {
            let mut inner = self.inner.lock().unwrap();
            inner.downloaded = inner.downloaded.saturating_add(bytes);
            inner.chunks_done = inner.chunks_done.saturating_add(1);
        }
    }

    fn maybe_save(&self, config: &Config, force: bool) {
        {
            let mut gate = self.save_gate.lock().unwrap();
            if !force && gate.elapsed() < SAVE_INTERVAL {
                return;
            }
            *gate = Instant::now();
        }
        let completed: Vec<u32> = {
            let t = self.tracker.lock().unwrap();
            t.bits
                .iter()
                .enumerate()
                .filter_map(|(i, done)| done.then_some(i as u32))
                .collect()
        };
        let state = ResumeFile {
            version: STATE_VERSION,
            size: config.manifest.size,
            sha256: config.manifest.sha256.clone(),
            fingerprint: config.manifest.fingerprint(),
            completed,
        };
        let result = serde_json::to_vec(&state)
            .map_err(|e| e.to_string())
            .and_then(|bytes| write_state_atomic(&config.state_path, &bytes).map_err(|e| e.to_string()));
        if let Err(err) = result {
            tracing::warn!("telegram: resume state could not be saved: {err}");
        }
    }
}

fn push_event_locked(inner: &mut Inner, text: &str) {
    inner.event_seq = inner.event_seq.saturating_add(1);
    inner.events.push(Event {
        seq: inner.event_seq,
        at: SystemTime::now(),
        text: text.to_owned(),
    });
    if inner.events.len() > 100 {
        let drop = inner.events.len() - 100;
        inner.events.drain(0..drop);
    }
}

fn redact_proxy(url: &str) -> String {
    if let Some((scheme, rest)) = url.split_once("://") {
        if let Some((_, host)) = rest.rsplit_once('@') {
            format!("{scheme}://{host}")
        } else {
            format!("{scheme}://{rest}")
        }
    } else {
        "<proxy>".into()
    }
}

#[derive(Serialize, Deserialize)]
struct ResumeFile {
    version: u32,
    size: u64,
    sha256: String,
    fingerprint: String,
    /// Indices of complete 512 KiB chunks.
    completed: Vec<u32>,
}

enum Flow {
    Done,
    Paused,
}

async fn drive(config: Config, shared: Arc<Shared>) {
    match run_inner(&config, &shared).await {
        Ok(Flow::Done) => {}
        Ok(Flow::Paused) => shared.mark_paused(),
        Err(reason) => {
            shared.maybe_save(&config, true);
            shared.mark_failed(reason);
        }
    }
}

struct Prepared {
    chunks: Vec<Chunk>,
    bits: Vec<bool>,
    file: File,
}

fn count_chunks(manifest: &Manifest) -> usize {
    manifest
        .parts
        .iter()
        .map(|p| p.length.div_ceil(CHUNK_SIZE) as usize)
        .sum()
}

fn build_chunks(manifest: &Manifest) -> Result<Vec<Chunk>, String> {
    let mut chunks = Vec::with_capacity(count_chunks(manifest));
    let mut global = 0u64;
    for (pi, p) in manifest.parts.iter().enumerate() {
        let mut local = 0u64;
        while local < p.length {
            let len = (p.length - local).min(CHUNK_SIZE);
            let offset = p.start.saturating_add(local);
            if offset > i64::MAX as u64 {
                return Err("part offset exceeds Telegram's 64-bit offset".into());
            }
            chunks.push(Chunk {
                part: pi,
                offset: local,
                len: len as u32,
                global,
            });
            global = global.saturating_add(len);
            local += len;
        }
    }
    if global != manifest.size {
        return Err(format!(
            "manifest size {} does not match its chunks ({global})",
            manifest.size
        ));
    }
    if chunks.len() > u32::MAX as usize {
        return Err("too many chunks for the resume state".into());
    }
    Ok(chunks)
}

/// Round a tail chunk's `upload.getFile` limit up to Telegram's accepted step:
/// a power-of-two multiple of 4096, capped at `CHUNK_SIZE` (512 KiB). Telegram
/// rejects arbitrary 4096 multiples such as 123*4096 or 124*4096 with LIMIT_INVALID.
/// The server returns only bytes up to the document end, and the caller truncates
/// any extra returned bytes to the chunk length.
fn aligned_request_limit(chunk_len: u32, bytes_to_eof: u64) -> u32 {
    debug_assert!(bytes_to_eof >= u64::from(chunk_len));
    let need = u64::from(chunk_len.max(1));
    let mut limit = LIMIT_ALIGN;
    while limit < need && limit < CHUNK_SIZE {
        limit *= 2;
    }
    limit.min(CHUNK_SIZE) as u32
}

/// Accept a response of at least `chunk_len` bytes (up to the aligned request limit)
/// and write only the chunk's declared `length`; discard any padding beyond it.
fn response_payload<'a>(
    bytes: &'a [u8],
    chunk_len: usize,
    request_limit: u32,
) -> Result<&'a [u8], usize> {
    if bytes.len() < chunk_len || bytes.len() > request_limit as usize {
        Err(bytes.len())
    } else {
        Ok(&bytes[..chunk_len])
    }
}

fn prepare(config: &Config, shared: &Arc<Shared>) -> Result<Prepared, String> {
    let chunks = build_chunks(&config.manifest)?;
    let total = config.manifest.size;
    let fingerprint = config.manifest.fingerprint();

    let mut bits = vec![false; chunks.len()];
    let mut resuming = false;
    if let Ok(bytes) = std::fs::read(&config.state_path)
        && bytes.len() as u64 <= MAX_STATE_BYTES
        && let Ok(state) = serde_json::from_slice::<ResumeFile>(&bytes)
        && state.version == STATE_VERSION
        && state.size == total
        && state.sha256 == config.manifest.sha256
        && state.fingerprint == fingerprint
        && std::fs::metadata(&config.part_path)
            .map(|m| m.is_file() && m.len() == total)
            .unwrap_or(false)
    {
        let mut seen = std::collections::HashSet::new();
        let mut valid = true;
        for idx in &state.completed {
            let idx = *idx as usize;
            if idx >= chunks.len() || !seen.insert(idx) {
                valid = false;
                break;
            }
            bits[idx] = true;
        }
        resuming = valid;
    }

    let file = if resuming {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(&config.part_path)
            .map_err(|e| format!("cannot open part file for resume: {e}"))?
    } else {
        bits.fill(false);
        if let Some(parent) = config.part_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create download folder: {e}"))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&config.part_path)
            .map_err(|e| format!("cannot create part file: {e}"))?;
        file.set_len(total)
            .map_err(|e| format!("cannot size part file: {e}"))?;
        file
    };

    let done = bits.iter().filter(|done| **done).count();
    let downloaded: u64 = chunks
        .iter()
        .enumerate()
        .filter(|(i, _)| bits[*i])
        .map(|(_, c)| c.len as u64)
        .sum();
    {
        let mut t = shared.tracker.lock().unwrap();
        t.bits = bits.clone();
        t.done = done;
        t.downloaded = downloaded;
    }
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.chunks_done = done;
        inner.resumed_chunks = done;
        inner.downloaded = downloaded;
    }
    if done > 0 && done < chunks.len() {
        shared.push_event(format!(
            "Resumed {done} of {} chunks ({downloaded} bytes)",
            chunks.len()
        ));
    } else if done == 0 {
        shared.push_event("Started");
    }
    shared.maybe_save(config, true);
    Ok(Prepared { chunks, bits, file })
}

async fn run_inner(config: &Config, shared: &Arc<Shared>) -> Result<Flow, String> {
    if shared.cancel.is_cancelled() {
        return Ok(Flow::Paused);
    }
    let prepared = prepare(config, shared)?;
    let chunks = Arc::new(prepared.chunks);
    let pending_vec: Vec<usize> = (0..chunks.len())
        .filter(|i| !prepared.bits[*i])
        .collect();

    if !pending_vec.is_empty() {
        let workers = config.connections.min(pending_vec.len()).max(1);
        {
            let mut inner = shared.inner.lock().unwrap();
            inner.phase = Phase::Downloading;
            inner.connections.truncate(workers);
        }
        let file = Arc::new(prepared.file);
        let pending = Arc::new(pending_vec);
        let next = Arc::new(AtomicUsize::new(0));
        let config = Arc::new(config.clone());
        let mut set: JoinSet<Result<(), String>> = JoinSet::new();
        for id in 0..workers {
            set.spawn(worker(
                id,
                config.clone(),
                shared.clone(),
                chunks.clone(),
                pending.clone(),
                next.clone(),
                file.clone(),
            ));
        }
        let mut fatal: Option<String> = None;
        loop {
            tokio::select! {
                _ = shared.cancel.cancelled() => break,
                joined = set.join_next() => {
                    match joined {
                        Some(Ok(Ok(()))) => {
                            if set.is_empty() {
                                break;
                            }
                        }
                        Some(Ok(Err(err))) => {
                            fatal = Some(err);
                            shared.cancel.cancel();
                            break;
                        }
                        Some(Err(join_err)) => {
                            fatal = Some(format!("telegram worker stopped unexpectedly: {join_err}"));
                            shared.cancel.cancel();
                            break;
                        }
                        None => break,
                    }
                }
            }
        }
        set.abort_all();
        while set.join_next().await.is_some() {}
        drop(file);
        shared.maybe_save(config.as_ref(), true);
        if let Some(err) = fatal {
            return Err(err);
        }
        if shared.cancel.is_cancelled() {
            return Ok(Flow::Paused);
        }
    } else {
        drop(prepared.file);
        let mut inner = shared.inner.lock().unwrap();
        inner.connections.clear();
    }

    {
        let t = shared.tracker.lock().unwrap();
        if t.done != chunks.len() || t.downloaded != config.manifest.size {
            return Err(format!(
                "download ended with {} of {} chunks ({} of {} bytes)",
                t.done,
                chunks.len(),
                t.downloaded,
                config.manifest.size
            ));
        }
    }

    shared.set_phase(Phase::Verifying);
    if config.manifest.sha256.is_empty() {
        shared.push_event("Verifying size (source has no SHA-256)");
    } else {
        shared.push_event("Verifying SHA-256");
    }
    let part_path = config.part_path.clone();
    let expected = config.manifest.sha256.clone();
    let total = config.manifest.size;
    let verify = tokio::task::spawn_blocking(move || verify_file(&part_path, total, &expected))
        .await
        .map_err(|e| format!("checksum task failed: {e}"))?;
    if shared.cancel.is_cancelled() {
        return Ok(Flow::Paused);
    }
    if let Err(err) = verify {
        let _ = std::fs::remove_file(&config.part_path);
        let _ = std::fs::remove_file(&config.state_path);
        return Err(err);
    }
    if config.output.exists() {
        return Err(format!(
            "output file already exists: {}",
            config.output.display()
        ));
    }
    if let Some(parent) = config.output.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create output folder: {e}"))?;
    }
    std::fs::rename(&config.part_path, &config.output)
        .map_err(|e| format!("cannot place completed file: {e}"))?;
    let _ = std::fs::remove_file(&config.state_path);
    {
        let mut inner = shared.inner.lock().unwrap();
        inner.phase = Phase::Done;
        inner.downloaded = inner.total;
        inner.chunks_done = inner.chunks_total;
        inner.error = None;
        for c in &mut inner.connections {
            c.state = ConnState::Finished;
        }
    }
    if config.manifest.sha256.is_empty() {
        shared.push_event("Done (size verified; source has no SHA-256)");
    } else {
        shared.push_event("Done (SHA-256 verified)");
    }
    Ok(Flow::Done)
}

fn verify_file(part: &Path, total: u64, expected: &str) -> Result<(), String> {
    let mut file = File::open(part).map_err(|e| format!("cannot open part file for SHA-256: {e}"))?;
    let len = file
        .metadata()
        .map_err(|e| format!("cannot read part file size: {e}"))?
        .len();
    if len != total {
        return Err(format!("part file is {len} bytes instead of {total}"));
    }
    if expected.is_empty() {
        return Ok(());
    }
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot read part file for SHA-256: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = hex::encode(hasher.finalize());
    if actual != expected {
        return Err(format!(
            "SHA-256 mismatch: expected {expected}, got {actual}; incomplete download discarded"
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn worker(
    id: usize,
    config: Arc<Config>,
    shared: Arc<Shared>,
    chunks: Arc<Vec<Chunk>>,
    pending: Arc<Vec<usize>>,
    next: Arc<AtomicUsize>,
    file: Arc<File>,
) -> Result<(), String> {
    let auth_key = config.credential.auth_key().map_err(|e| e.to_string())?;
    let ipv4: Ipv4Addr = config
        .credential
        .ip
        .parse()
        .map_err(|_| "credential ip is not IPv4".to_owned())?;
    let dc_id = config.credential.dc_id;
    let api_id = config.credential.api_id;

    let session = Arc::new(MemorySession::default());
    session
        .set_home_dc_id(dc_id)
        .await
        .map_err(|e| format!("cannot set home DC: {e}"))?;
    let dc = DcOption {
        id: dc_id,
        ipv4: SocketAddrV4::new(ipv4, config.credential.port),
        ipv6: SocketAddrV6::new(
            ipv4.to_ipv6_mapped(),
            config.credential.port,
            0,
            0,
        ),
        auth_key: Some(*auth_key.bytes()),
    };
    session
        .set_dc_option(&dc)
        .await
        .map_err(|e| format!("cannot set DC option: {e}"))?;

    let mut params = ConnectionParams::default();
    params.retry_policy = Box::new(NoRetries);
    params.device_model = "Mister Download Manager".into();
    params.app_version = env!("CARGO_PKG_VERSION").into();
    #[cfg(feature = "proxy")]
    {
        params.proxy_url = config
            .proxy_url
            .clone()
            .filter(|p| !p.trim().is_empty());
    }
    let pool = SenderPool::with_configuration(session, api_id, params);
    let handle: SenderPoolHandle = pool.handle.thin.clone();
    let updates = pool.updates;
    let runner = pool.runner;
    let runner_task = tokio::spawn(async move {
        let _keep_updates = updates;
        runner.run().await;
    });

    let result = worker_main(id, &config, &shared, &chunks, &pending, &next, &file, &handle).await;
    runner_task.abort();
    match result {
        Ok(()) => {
            shared.conn_state(id, ConnState::Finished);
            Ok(())
        }
        Err(err) => {
            shared.conn_state(id, ConnState::Failed);
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn worker_main(
    id: usize,
    config: &Config,
    shared: &Arc<Shared>,
    chunks: &Arc<Vec<Chunk>>,
    pending: &Arc<Vec<usize>>,
    next: &Arc<AtomicUsize>,
    file: &Arc<File>,
    handle: &SenderPoolHandle,
) -> Result<(), String> {
    let dc_id = config.credential.dc_id;
    worker_warmup(id, config, shared, handle).await?;

    loop {
        if shared.cancel.is_cancelled() {
            return Ok(());
        }
        let pos = next.fetch_add(1, Ordering::SeqCst);
        let Some(chunk_idx) = pending.get(pos).copied() else {
            return Ok(());
        };
        let chunk = &chunks[chunk_idx];
        let part = &config.manifest.parts[chunk.part];
        let reference = config
            .manifest
            .reference(part)
            .map_err(|e| format!("chunk {chunk_idx}: {e}"))?;
        let offset = part.start.saturating_add(chunk.offset);
        let bytes_to_eof = part.file_size.saturating_sub(offset);
        let request_limit = aligned_request_limit(chunk.len, bytes_to_eof);
        let location = tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: part.document_id,
                access_hash: part.access_hash,
                file_reference: reference,
                thumb_size: String::new(),
            },
        );
        let req = tl::functions::upload::GetFile {
            precise: false,
            cdn_supported: false,
            location,
            offset: offset as i64,
            limit: request_limit as i32,
        };
        let mut attempts = 0u32;
        let mut errors = 0u32;
        loop {
            if !shared.wait_backoff().await {
                return Ok(());
            }
            attempts += 1;
            shared.conn_state(id, ConnState::Receiving);
            let res = tokio::select! {
                _ = shared.cancel.cancelled() => return Ok(()),
                res = handle.invoke_in_dc(dc_id, &req) => res,
            };
            match res {
                Ok(tl::enums::upload::File::File(f)) => {
                    let payload = match response_payload(&f.bytes, chunk.len as usize, request_limit) {
                        Ok(bytes) => bytes,
                        Err(got) => {
                            shared.record_retry();
                            errors += 1;
                            if errors >= 8 || attempts >= 50 {
                                return Err(format!(
                                    "chunk {chunk_idx} failed after {attempts} attempts: server returned {got} bytes (need {}, requested limit {request_limit})",
                                    chunk.len
                                ));
                            }
                            shared.conn_state(id, ConnState::Backoff);
                            if !sleep_or_cancel(shared, retry_delay(errors)).await {
                                return Ok(());
                            }
                            continue;
                        }
                    };
                    write_all_at(file, chunk.global, payload)
                        .map_err(|e| format!("chunk {chunk_idx}: cannot write part file: {e}"))?;
                    shared.mark_chunk_done(chunk_idx, chunk.len as u64);
                    shared.conn_added(id, chunk.len as u64);
                    shared.maybe_save(config, false);
                    if !shared.throttle(chunk.len as u64).await {
                        return Ok(());
                    }
                    break;
                }
                Ok(other) => {
                    let kind = match other {
                        tl::enums::upload::File::CdnRedirect(_) => "cdn redirect",
                        _ => "unknown response",
                    };
                    return Err(format!(
                        "chunk {chunk_idx}: unexpected Telegram file response ({kind})"
                    ));
                }
                Err(err) => {
                    if let Some(secs) = flood_seconds(&err) {
                        shared.record_flood(secs);
                        shared.conn_state(id, ConnState::Backoff);
                        if attempts >= 100 {
                            return Err(format!(
                                "chunk {chunk_idx}: still rate limited after {attempts} attempts ({}): {}",
                                secs,
                                describe_invocation(&err)
                            ));
                        }
                        continue;
                    }
                    shared.record_retry();
                    let desc = describe_invocation(&err);
                    if rpc_fatal(&err) {
                        return Err(format!("chunk {chunk_idx}: Telegram refused: {desc}"));
                    }
                    errors += 1;
                    if errors >= 8 || attempts >= 50 {
                        return Err(format!(
                            "chunk {chunk_idx} failed after {attempts} attempts: {desc}"
                        ));
                    }
                    shared.conn_state(id, ConnState::Backoff);
                    tracing::debug!("telegram conn {id} chunk {chunk_idx} attempt {attempts}: {desc}");
                    if !sleep_or_cancel(shared, retry_delay(errors)).await {
                        return Ok(());
                    }
                }
            }
        }
    }
}

async fn worker_warmup(
    id: usize,
    config: &Config,
    shared: &Arc<Shared>,
    handle: &SenderPoolHandle,
) -> Result<(), String> {
    let dc_id = config.credential.dc_id;
    let mut errors = 0u32;
    loop {
        if !shared.wait_backoff().await {
            return Ok(());
        }
        shared.conn_state(id, ConnState::Connecting);
        let res = tokio::select! {
            _ = shared.cancel.cancelled() => return Ok(()),
            res = handle.invoke_in_dc(dc_id, &tl::functions::help::GetConfig {}) => res,
        };
        match res {
            Ok(_) => return Ok(()),
            Err(err) => {
                if let Some(secs) = flood_seconds(&err) {
                    shared.record_flood(secs);
                    shared.conn_state(id, ConnState::Backoff);
                    continue;
                }
                errors += 1;
                let desc = describe_invocation(&err);
                if rpc_fatal(&err) || errors >= 5 {
                    return Err(format!(
                        "connection {id} could not connect after {errors} attempts: {desc}"
                    ));
                }
                shared.record_retry();
                shared.conn_state(id, ConnState::Backoff);
                if !sleep_or_cancel(shared, retry_delay(errors)).await {
                    return Ok(());
                }
            }
        }
    }
}

fn retry_delay(errors: u32) -> Duration {
    let secs = 1u64 << (errors.saturating_sub(1)).min(4);
    Duration::from_secs(secs.min(30))
}

async fn sleep_or_cancel(shared: &Shared, dur: Duration) -> bool {
    tokio::select! {
        _ = shared.cancel.cancelled() => false,
        _ = tokio::time::sleep(dur) => true,
    }
}

fn flood_seconds(err: &InvocationError) -> Option<u64> {
    if let InvocationError::Rpc(r) = err
        && (r.code == 420 || r.name.contains("FLOOD"))
    {
        return Some(r.value.unwrap_or(30).max(1) as u64);
    }
    None
}

fn rpc_fatal(err: &InvocationError) -> bool {
    if let InvocationError::Rpc(r) = err {
        let name = r.name.as_str();
        if name.contains("FILE_REFERENCE")
            || name.starts_with("AUTH_KEY")
            || matches!(
                name,
                "DOCUMENT_INVALID"
                    | "CHANNEL_PRIVATE"
                    | "CHAT_FORBIDDEN"
                    | "CHAT_ADMIN_REQUIRED"
                    | "USER_DEACTIVATED_BAN"
            )
        {
            return true;
        }
        if matches!(r.code, 400 | 401 | 403 | 406) {
            return true;
        }
    }
    false
}

fn describe_invocation(err: &InvocationError) -> String {
    match err {
        InvocationError::Rpc(r) => format!("{} ({})", r.name, r.code),
        other => other.to_string(),
    }
}

#[cfg(unix)]
fn write_all_at(file: &File, offset: u64, data: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(data, offset)
}

#[cfg(windows)]
fn write_all_at(file: &File, offset: u64, mut data: &[u8]) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut at = offset;
    while !data.is_empty() {
        let n = file.seek_write(data, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::WriteZero.into());
        }
        at += n as u64;
        data = &data[n..];
    }
    Ok(())
}

fn write_state_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp_os);
    {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(windows)]
    {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::VERSION;

    fn sample_manifest(parts: Vec<crate::manifest::Part>) -> Manifest {
        let size = parts.iter().map(|p| p.length).sum();
        Manifest {
            version: VERSION,
            name: "sample.bin".into(),
            size,
            sha256: "ab".repeat(32),
            parts,
        }
    }

    #[test]
    fn chunks_cover_parts_in_order() {
        let m = sample_manifest(vec![
            crate::manifest::Part {
                dc_id: 5,
                document_id: 1,
                access_hash: 2,
                file_reference_hex: "00ff".into(),
                file_size: 2 * 1024 * 1024,
                start: 0,
                length: 1024 * 1024,
                source: None,
            },
            crate::manifest::Part {
                dc_id: 5,
                document_id: 3,
                access_hash: 4,
                file_reference_hex: "abcd".into(),
                file_size: 2 * 1024 * 1024,
                start: 4096,
                length: 600 * 1024,
                source: None,
            },
        ]);
        let chunks = build_chunks(&m).unwrap();
        assert_eq!(chunks.len(), 4);
        assert_eq!(chunks[0].global, 0);
        assert_eq!(chunks[1].global, CHUNK_SIZE);
        assert_eq!(chunks[2].global, 2 * CHUNK_SIZE);
        assert_eq!(chunks[3].global, 2 * CHUNK_SIZE + CHUNK_SIZE);
        assert_eq!(chunks[3].len as u64, 600 * 1024 - CHUNK_SIZE);
        assert_eq!(chunks[2].part, 1);
        assert_eq!(chunks[2].offset, 0);
    }

    #[test]
    fn tail_chunk_limit_aligns_to_4096_and_truncates_extra_bytes() {
        let m = sample_manifest(vec![crate::manifest::Part {
            dc_id: 5,
            document_id: 1,
            access_hash: 2,
            file_reference_hex: "00ff".into(),
            file_size: 5000,
            start: 0,
            length: 5000,
            source: None,
        }]);
        let chunks = build_chunks(&m).unwrap();
        assert_eq!(chunks.len(), 1);
        let chunk = &chunks[0];
        assert_eq!(chunk.len, 5000);

        // 5000-byte tail must ask Telegram for the next power-of-two multiple of 4096: 8192.
        let request_limit = aligned_request_limit(chunk.len, 5000);
        assert_eq!(request_limit, 8192);
        assert_eq!(aligned_request_limit(4096, 4096), 4096);
        assert_eq!(aligned_request_limit(1, 1), 4096);
        // A 1.9GB segment's 504,576-byte tail must ask for 524,288 bytes; Telegram
        // refused 507,904 (124*4096) and 503,808 (123*4096) with LIMIT_INVALID.
        assert_eq!(aligned_request_limit(504_576, 504_576), 524_288);
        assert_eq!(aligned_request_limit(262_144, 262_144), 262_144);
        assert_eq!(aligned_request_limit(262_145, 262_145), 524_288);
        assert_eq!(
            aligned_request_limit(CHUNK_SIZE as u32, 10 * 1024 * 1024),
            CHUNK_SIZE as u32
        );

        // Server may return the aligned 8192 bytes when the range is not at EOF;
        // only the declared 5000 bytes may be written.
        let extra = vec![0xAB; 8192];
        let payload = response_payload(&extra, chunk.len as usize, request_limit).unwrap();
        assert_eq!(payload.len(), 5000);
        assert!(payload.iter().all(|&b| b == 0xAB));

        // Server may also truncate at the real document end and return exactly 5000 bytes.
        let exactly = vec![0xCD; 5000];
        let payload = response_payload(&exactly, chunk.len as usize, request_limit).unwrap();
        assert_eq!(payload.len(), 5000);

        // Short or over-limit responses are rejected and retried.
        assert!(response_payload(&vec![0u8; 4999], 5000, request_limit).is_err());
        assert!(response_payload(&vec![0u8; 8193], 5000, request_limit).is_err());
    }

    #[test]
    fn prepare_resumes_matching_state_and_rejects_stale_fingerprint() {
        let dir = std::env::temp_dir().join(format!("mdm-telegram-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = sample_manifest(vec![crate::manifest::Part {
            dc_id: 5,
            document_id: 1,
            access_hash: 2,
            file_reference_hex: "00ff".into(),
            file_size: 2 * 1024 * 1024,
            start: 0,
            length: 2 * 1024 * 1024,
            source: None,
        }]);
        let config = Config {
            credential: crate::credential::StoredCredential {
                api_id: 1,
                auth_key: "ab".repeat(256),
                dc_id: 5,
                ip: "127.0.0.1".into(),
                port: 443,
            },
            manifest: manifest.clone(),
            output: dir.join("out.bin"),
            part_path: dir.join("out.bin.mdm.part"),
            state_path: dir.join("out.bin.mdm.json"),
            connections: 2,
            proxy_url: None,
            speed_limit: None,
        };
        config.validate().unwrap();
        // First prepare creates an empty part and state.
        let shared = Arc::new(Shared::new(&config));
        let first = prepare(&config, &shared).unwrap();
        assert_eq!(first.chunks.len(), 4);
        assert!(!first.bits.iter().any(|b| *b));
        assert!(first.file.metadata().unwrap().len() == manifest.size);

        // A matching state with two complete chunks resumes them and skips re-fetching.
        let state = ResumeFile {
            version: STATE_VERSION,
            size: manifest.size,
            sha256: manifest.sha256.clone(),
            fingerprint: manifest.fingerprint(),
            completed: vec![0, 2],
        };
        std::fs::write(&config.state_path, serde_json::to_vec(&state).unwrap()).unwrap();
        let shared = Arc::new(Shared::new(&config));
        let resumed = prepare(&config, &shared).unwrap();
        assert!(resumed.bits[0] && !resumed.bits[1] && resumed.bits[2] && !resumed.bits[3]);
        {
            let inner = shared.inner.lock().unwrap();
            assert_eq!(inner.resumed_chunks, 2);
            assert_eq!(inner.downloaded, 2 * CHUNK_SIZE);
        }

        // A state from a different manifest is ignored and the part starts empty.
        let mut stale = state;
        stale.fingerprint = "00".repeat(32);
        std::fs::write(&config.state_path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let shared = Arc::new(Shared::new(&config));
        let fresh = prepare(&config, &shared).unwrap();
        assert!(!fresh.bits.iter().any(|b| *b));
        drop(first);
        drop(resumed);
        drop(fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
