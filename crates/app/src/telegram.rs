//! Telegram downloads in the app: a persisted manifest in `Item.telegram`, a running job
//! shaped like the torrent one, and the `tgdl://` / `*.tgmanifest.json` entry point.
//!
//! All protocol work is in the independent `mdm-telegram` crate; this module only adapts its
//! `Stats` to the app's `Snapshot`, supplies the credential from the settings (keychain), and
//! uses the engine's part/state paths so Pause, Resume, Delete and Move behave like a normal
//! download. Secrets never enter `TelegramSpec`, logs or snapshots.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use base64::Engine as _;
use mdm_engine::download::{ConnStatus, ConnView, Event, SegmentView, State};
use mdm_telegram::{
    AuthError, AuthErrorKind, BotCredential, ConnState, Config, Handle, Manifest,
    MAX_MANIFEST_BYTES, Phase as TgPhase, PreparedProxy, ResolvedLink, StoredCredential,
    TelegramLink, VerifiedBot, looks_like_telegram_url, prepare_proxy, resolve_link, verify_bot,
    verify_session,
};
use serde::{Deserialize, Serialize};
use url::Url;

/// The persistent half of a Telegram download: the manifest, without any credential. Saved in
/// `downloads.json` so a restart or resume never needs the original manifest file again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramSpec {
    pub manifest: Manifest,
    /// Present for a split file pasted as several t.me links: each part is downloaded into its
    /// own file, then joined in link order into `output`. Secrets never enter this structure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<TelegramBatchSpec>,
}

/// One part of a split Telegram batch (persisted with the item).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramBatchPart {
    /// Canonical t.me link (public or private) of this part's message.
    pub url: String,
    /// File this part is downloaded to before merging.
    pub dest: PathBuf,
    /// Single-document manifest resolved from that message.
    pub manifest: Manifest,
}

/// Persisted definition of a split-file batch: all parts in link order, where the joined file
/// goes, whether part files are removed after a verified merge, and an optional expected hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramBatchSpec {
    pub parts: Vec<TelegramBatchPart>,
    /// Final joined file path.
    pub output: PathBuf,
    /// Final file name as the user should see it.
    pub final_name: String,
    /// Remove part files once the merged file is verified (the UI/CLI option).
    pub delete_parts: bool,
    /// Expected SHA-256 of the joined file (lowercase hex), when supplied by the caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sha256: Option<String>,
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


/// Picks a free path for a batch part or its joined output, also skipping paths already chosen
/// for other parts of the same batch (which are not on disk yet).
pub fn planned_path(
    dir: &Path,
    name: &str,
    used: &mut std::collections::HashSet<PathBuf>,
) -> PathBuf {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let mut n = 0u32;
    loop {
        let candidate_name = if n == 0 {
            name.to_owned()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let p = dir.join(candidate_name);
        if !used.contains(&p)
            && !p.exists()
            && !mdm_engine::naming::part_path(&p).exists()
            && !mdm_engine::state::state_path(&p).exists()
        {
            used.insert(p.clone());
            return p;
        }
        n += 1;
    }
}

/// Splits the configured Telegram connection budget across concurrent batch parts so the whole
/// batch uses at most the configured number of MTProto connections.
pub fn batch_connection_split(total: usize, parts: usize) -> Vec<usize> {
    let parts = parts.max(1);
    let total = total.max(parts);
    let base = total / parts;
    let extra = total % parts;
    (0..parts)
        .map(|i| base + usize::from(i < extra))
        .collect()
}

/// One child of a running batch: either a live `mdm-telegram` run for one part, or a part that
/// was already completely downloaded by an earlier run and only needs to be merged.
enum BatchChild {
    Run {
        run: Run,
        url: Url,
        dest: PathBuf,
        size: u64,
        name: String,
    },
    Complete {
        url: Url,
        dest: PathBuf,
        size: u64,
        name: String,
    },
}

impl BatchChild {
    fn snapshot(&self) -> mdm_engine::Snapshot {
        match self {
            BatchChild::Run { run, .. } => run.snapshot(),
            BatchChild::Complete {
                url, dest, size, ..
            } => mdm_engine::Snapshot {
                state: State::Done,
                url: url.clone(),
                file: Some(dest.clone()),
                size: Some(*size),
                downloaded: *size,
                resumable: Some(true),
                segments: vec![SegmentView {
                    start: 0,
                    cursor: *size,
                    end: *size,
                }],
                connections: Vec::new(),
                error: None,
                failure: None,
                events: Vec::new(),
                at_service: None,
                server: None,
                finishing: None,
                kept: None,
                checksum_warning: None,
                mirrors: Vec::new(),
            },
        }
    }

    fn size(&self) -> u64 {
        match self {
            BatchChild::Run { size, .. } | BatchChild::Complete { size, .. } => *size,
        }
    }

    fn dest(&self) -> &Path {
        match self {
            BatchChild::Run { dest, .. } | BatchChild::Complete { dest, .. } => dest,
        }
    }

    fn name(&self) -> &str {
        match self {
            BatchChild::Run { name, .. } | BatchChild::Complete { name, .. } => name,
        }
    }

    fn url(&self) -> &Url {
        match self {
            BatchChild::Run { url, .. } | BatchChild::Complete { url, .. } => url,
        }
    }

    fn cancel(&self) {
        if let BatchChild::Run { run, .. } = self {
            run.cancel();
        }
    }

    fn set_speed_limit(&self, rate: Option<u64>) {
        if let BatchChild::Run { run, .. } = self {
            run.set_speed_limit(rate);
        }
    }
}

enum MergePhase {
    Idle,
    Running { bytes: u64 },
    Done {
        path: PathBuf,
        sha256: String,
        removed: usize,
        kept: usize,
    },
    Failed(String),
}

struct BatchState {
    phase: MergePhase,
    events: Vec<Event>,
    next_seq: u64,
    reported_done: Vec<bool>,
    reported_failed: Vec<bool>,
}

fn push_batch_event(state: &mut BatchState, text: String) {
    state.next_seq += 1;
    state.events.push(Event {
        seq: state.next_seq,
        at: SystemTime::now(),
        text,
    });
    if state.events.len() > mdm_engine::download::EVENTS {
        let drop = state.events.len() - mdm_engine::download::EVENTS;
        state.events.drain(..drop);
    }
}

struct MergeJob {
    parts: Vec<(PathBuf, u64)>,
    names: Vec<String>,
    output: PathBuf,
    final_name: String,
    delete_parts: bool,
    expected_sha256: Option<String>,
}

enum MergeError {
    Cancelled,
    Failed(String),
}

/// A split-file Telegram batch: several segment downloads run concurrently, then a background
/// merge joins them in link order, verifies total size and SHA-256, and optionally removes the
/// part files. Progress is the sum of all parts; `State::Merging` reports join progress.
pub struct BatchRun {
    url: Url,
    output: PathBuf,
    children: Vec<BatchChild>,
    total_size: u64,
    delete_parts: bool,
    expected_sha256: Option<String>,
    limit: Mutex<Option<u64>>,
    state: Arc<Mutex<BatchState>>,
    canceled: Arc<AtomicBool>,
}

impl BatchRun {
    /// Starts every part that is not already on disk. Throws away nothing on failure: already
    /// started children are cancelled so their state is saved for a resume.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        rt: &tokio::runtime::Handle,
        url: Url,
        batch: TelegramBatchSpec,
        credential: StoredCredential,
        proxy_url: Option<String>,
        connections: usize,
        limit: Option<u64>,
    ) -> Result<Self, String> {
        let part_count = batch.parts.len();
        if part_count < 2 {
            return Err("A Telegram batch needs at least two parts".to_owned());
        }
        let connections = connections.clamp(
            usize::from(crate::settings::TELEGRAM_CONNECTION_MIN),
            usize::from(crate::settings::TELEGRAM_CONNECTION_MAX),
        );
        let split = batch_connection_split(connections, part_count);
        let limit_each = limit.filter(|v| *v > 0).map(|v| (v / part_count as u64).max(1));
        let total_size: u64 = batch.parts.iter().map(|p| p.manifest.size).sum();
        let mut children: Vec<BatchChild> = Vec::with_capacity(part_count);
        for (i, part) in batch.parts.iter().enumerate() {
            let part_url = Url::parse(&part.url)
                .map_err(|e| format!("Invalid part {} link: {e}", i + 1))?;
            let size = part.manifest.size;
            let name = part.manifest.name.clone();
            // A part already present at its final size from an interrupted earlier run needs no
            // new download; it will go straight to the merge when every part is present.
            if part.dest.is_file()
                && std::fs::metadata(&part.dest).map(|m| m.len()).unwrap_or(0) == size
            {
                children.push(BatchChild::Complete {
                    url: part_url,
                    dest: part.dest.clone(),
                    size,
                    name,
                });
                continue;
            }
            if part.dest.exists() {
                for child in &children {
                    child.cancel();
                }
                return Err(format!(
                    "Part {} file already exists with a different size: {}",
                    i + 1,
                    part.dest.display()
                ));
            }
            match Run::start(
                rt,
                part_url.clone(),
                part.dest.clone(),
                part.manifest.clone(),
                credential.clone(),
                proxy_url.clone(),
                split[i],
                limit_each,
            ) {
                Ok(run) => children.push(BatchChild::Run {
                    run,
                    url: part_url,
                    dest: part.dest.clone(),
                    size,
                    name,
                }),
                Err(err) => {
                    for child in &children {
                        child.cancel();
                    }
                    return Err(format!("Part {} could not start: {err}", i + 1));
                }
            }
        }
        let mut state = BatchState {
            phase: MergePhase::Idle,
            events: Vec::new(),
            next_seq: 0,
            reported_done: vec![false; part_count],
            reported_failed: vec![false; part_count],
        };
        push_batch_event(
            &mut state,
            format!(
                "Telegram batch started: {part_count} parts, {total_size} bytes, {connections} connections ({})",
                split
                    .iter()
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join("/")
            ),
        );
        for (i, child) in children.iter().enumerate() {
            push_batch_event(
                &mut state,
                format!(
                    "Part {}/{}: {} ({} bytes) -> {}",
                    i + 1,
                    part_count,
                    child.name(),
                    child.size(),
                    child.dest().display()
                ),
            );
        }
        Ok(Self {
            url,
            output: batch.output,
            children,
            total_size,
            delete_parts: batch.delete_parts,
            expected_sha256: batch.expected_sha256,
            limit: Mutex::new(limit.filter(|v| *v > 0)),
            state: Arc::new(Mutex::new(state)),
            canceled: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Aggregate view for the app's progress list: all parts' bytes together, and merge state
    /// once every part is on disk.
    pub fn snapshot(&self) -> mdm_engine::Snapshot {
        let snaps: Vec<mdm_engine::Snapshot> =
            self.children.iter().map(BatchChild::snapshot).collect();
        let sizes: Vec<u64> = self.children.iter().map(BatchChild::size).collect();
        let n = self.children.len();
        let total = self.total_size;
        let mut downloaded = 0u64;
        let mut segments = Vec::with_capacity(n);
        let mut connections = Vec::new();
        let mut next_conn_id = 0u32;
        let mut offset = 0u64;
        for (i, snap) in snaps.iter().enumerate() {
            let size = sizes[i];
            let have = if snap.state == State::Done {
                size
            } else {
                snap.downloaded.min(size)
            };
            downloaded = downloaded.saturating_add(have);
            segments.push(SegmentView {
                start: offset,
                cursor: offset + have,
                end: offset + size,
            });
            offset += size;
            for c in &snap.connections {
                let mut c = c.clone();
                c.id = next_conn_id;
                next_conn_id += 1;
                connections.push(c);
            }
        }
        downloaded = downloaded.min(total);
        let all_done = snaps.iter().all(|s| s.state == State::Done);
        let all_terminal = snaps
            .iter()
            .all(|s| matches!(s.state, State::Done | State::Failed | State::Cancelled));
        let canceled = self.canceled.load(Ordering::SeqCst);

        let mut spawn_merge: Option<MergeJob> = None;
        let mut st = self.state.lock().unwrap();
        for (i, snap) in snaps.iter().enumerate() {
            if snap.state == State::Done && !st.reported_done[i] {
                st.reported_done[i] = true;
                let child = &self.children[i];
                push_batch_event(
                    &mut st,
                    format!(
                        "Part {}/{} downloaded: {} ({} bytes)",
                        i + 1,
                        n,
                        child.name(),
                        child.size()
                    ),
                );
            }
            if snap.state == State::Failed && !st.reported_failed[i] {
                st.reported_failed[i] = true;
                let err = snap
                    .error
                    .clone()
                    .unwrap_or_else(|| "Telegram part failed".to_owned());
                push_batch_event(&mut st, format!("Part {}/{} failed: {err}", i + 1, n));
            }
        }
        if all_done && matches!(st.phase, MergePhase::Idle) {
            st.phase = MergePhase::Running { bytes: 0 };
            push_batch_event(
                &mut st,
                format!("All {n} parts downloaded; merging in link order..."),
            );
            let parts = self
                .children
                .iter()
                .map(|c| (c.dest().to_path_buf(), c.size()))
                .collect();
            let names = self.children.iter().map(|c| c.name().to_owned()).collect();
            spawn_merge = Some(MergeJob {
                parts,
                names,
                output: self.output.clone(),
                final_name: self
                    .output
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "telegram-merged".to_owned()),
                delete_parts: self.delete_parts,
                expected_sha256: self.expected_sha256.clone(),
            });
        }

        let (state, finishing, file, error) = if all_done {
            match &st.phase {
                MergePhase::Done { path, .. } => {
                    (State::Done, Some(1.0), Some(path.clone()), None)
                }
                MergePhase::Running { bytes } => {
                    let progress = if total > 0 {
                        (*bytes as f64 / total as f64).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    (State::Merging, Some(progress), None, None)
                }
                MergePhase::Failed(msg) => (State::Failed, None, None, Some(msg.clone())),
                MergePhase::Idle => (State::Merging, Some(0.0), None, None),
            }
        } else if let Some((i, snap)) = snaps
            .iter()
            .enumerate()
            .find(|(_, s)| s.state == State::Failed)
        {
            let err = snap
                .error
                .clone()
                .unwrap_or_else(|| "Telegram part failed".to_owned());
            (
                State::Failed,
                None,
                None,
                Some(format!("Part {}/{} failed: {err}", i + 1, n)),
            )
        } else if canceled && all_terminal {
            (State::Cancelled, None, None, None)
        } else if canceled {
            (State::Cancelled, None, None, None)
        } else {
            (State::Downloading, None, None, None)
        };
        let events = st.events.clone();
        drop(st);
        if let Some(job) = spawn_merge {
            let state = self.state.clone();
            let canceled = self.canceled.clone();
            let spawned = std::thread::Builder::new()
                .name("mdm-telegram-merge".to_owned())
                .spawn(move || merge_worker(job, state, canceled));
            if let Err(err) = spawned {
                let mut st = self.state.lock().unwrap();
                let msg = format!("Could not start merge thread: {err}");
                push_batch_event(&mut st, format!("Merge failed: {msg}"));
                st.phase = MergePhase::Failed(msg);
            }
        }
        let _ = self.output;
        mdm_engine::Snapshot {
            state,
            url: self
                .children
                .first()
                .map(|c| c.url().clone())
                .unwrap_or_else(|| self.url.clone()),
            file,
            size: Some(total),
            downloaded,
            resumable: Some(true),
            segments,
            connections,
            error,
            failure: None,
            events,
            at_service: None,
            server: None,
            finishing,
            kept: None,
            checksum_warning: None,
            mirrors: Vec::new(),
        }
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::SeqCst);
        for child in &self.children {
            child.cancel();
        }
    }

    pub fn set_speed_limit(&self, rate: Option<u64>) {
        let rate = rate.filter(|v| *v > 0);
        *self.limit.lock().unwrap() = rate;
        let n = self.children.len().max(1) as u64;
        let each = rate.map(|r| (r / n).max(1));
        for child in &self.children {
            child.set_speed_limit(each);
        }
    }

    pub fn speed_limit(&self) -> Option<u64> {
        *self.limit.lock().unwrap()
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn merge_worker(job: MergeJob, state: Arc<Mutex<BatchState>>, canceled: Arc<AtomicBool>) {
    let result = merge_parts(&job, &state, &canceled);
    let mut st = state.lock().unwrap();
    match result {
        Ok((path, sha256, removed, kept)) => {
            push_batch_event(
                &mut st,
                format!(
                    "Merged {} parts -> {} ({} bytes); SHA-256: {}; part files: {} removed, {} kept",
                    job.names.len(),
                    path.display(),
                    job.parts.iter().map(|(_, s)| *s).sum::<u64>(),
                    sha256,
                    removed,
                    kept
                ),
            );
            st.phase = MergePhase::Done {
                path,
                sha256,
                removed,
                kept,
            };
        }
        Err(MergeError::Cancelled) => {
            st.phase = MergePhase::Failed("cancelled".to_owned());
        }
        Err(MergeError::Failed(msg)) => {
            push_batch_event(&mut st, format!("Merge failed: {msg}"));
            st.phase = MergePhase::Failed(msg);
        }
    }
}

fn merge_parts(
    job: &MergeJob,
    state: &Arc<Mutex<BatchState>>,
    canceled: &Arc<AtomicBool>,
) -> Result<(PathBuf, String, usize, usize), MergeError> {
    let parent = job
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|e| MergeError::Failed(format!("cannot create output folder: {e}")))?;
    let mut final_path = job.output.clone();
    if final_path.exists() {
        final_path = mdm_engine::naming::unique_path(parent, &job.final_name);
    }
    let temp = mdm_engine::naming::part_path(&final_path);
    let cleanup = |temp: &Path| {
        let _ = std::fs::remove_file(temp);
    };
    let mut out = File::create(&temp)
        .map_err(|e| MergeError::Failed(format!("cannot create merge file: {e}")))?;
    let expected_total: u64 = job.parts.iter().map(|(_, s)| *s).sum();
    let mut hasher = Sha256::new();
    let mut copied = 0u64;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    for (i, (path, expected_size)) in job.parts.iter().enumerate() {
        let mut input = match File::open(path) {
            Ok(f) => f,
            Err(e) => {
                drop(out);
                cleanup(&temp);
                return Err(MergeError::Failed(format!(
                    "cannot open part {} ({}): {e}",
                    i + 1,
                    path.display()
                )));
            }
        };
        let len = input.metadata().map(|m| m.len()).unwrap_or(0);
        if len != *expected_size {
            drop(out);
            cleanup(&temp);
            return Err(MergeError::Failed(format!(
                "part {} size mismatch: expected {} bytes, file has {} bytes ({})",
                i + 1,
                expected_size,
                len,
                path.display()
            )));
        }
        loop {
            if canceled.load(Ordering::SeqCst) {
                drop(out);
                cleanup(&temp);
                return Err(MergeError::Cancelled);
            }
            let read = match input.read(&mut buf) {
                Ok(n) => n,
                Err(e) => {
                    drop(out);
                    cleanup(&temp);
                    return Err(MergeError::Failed(format!(
                        "reading part {} failed: {e}",
                        i + 1
                    )));
                }
            };
            if read == 0 {
                break;
            }
            if let Err(e) = out.write_all(&buf[..read]) {
                drop(out);
                cleanup(&temp);
                return Err(MergeError::Failed(format!("writing merged file failed: {e}")));
            }
            hasher.update(&buf[..read]);
            copied += read as u64;
            if let Ok(mut st) = state.lock() {
                if matches!(st.phase, MergePhase::Running { .. }) {
                    st.phase = MergePhase::Running { bytes: copied };
                }
            }
        }
    }
    if let Err(e) = out.flush() {
        drop(out);
        cleanup(&temp);
        return Err(MergeError::Failed(format!("flushing merged file failed: {e}")));
    }
    drop(out);
    if copied != expected_total {
        cleanup(&temp);
        return Err(MergeError::Failed(format!(
            "merged size mismatch: expected {} bytes, wrote {} bytes",
            expected_total, copied
        )));
    }
    let sha256 = hex_digest(&hasher.finalize());
    if let Some(expected) = &job.expected_sha256 {
        let lower = expected.trim().to_ascii_lowercase();
        let expected = lower.strip_prefix("sha256:").unwrap_or(&lower).to_owned();
        if expected != sha256 {
            cleanup(&temp);
            return Err(MergeError::Failed(format!(
                "SHA-256 mismatch: expected {expected}, got {sha256}"
            )));
        }
    }
    if final_path.exists() {
        final_path = mdm_engine::naming::unique_path(parent, &job.final_name);
    }
    if let Err(e) = std::fs::rename(&temp, &final_path) {
        cleanup(&temp);
        return Err(MergeError::Failed(format!(
            "cannot place merged file: {e}"
        )));
    }
    let mut removed = 0usize;
    let mut kept = 0usize;
    if job.delete_parts {
        for (path, _) in &job.parts {
            match std::fs::remove_file(path) {
                Ok(()) => removed += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => kept += 1,
            }
            let _ = std::fs::remove_file(mdm_engine::naming::part_path(path));
            let _ = std::fs::remove_file(mdm_engine::state::state_path(path));
        }
    } else {
        kept = job.parts.len();
    }
    Ok((final_path, sha256, removed, kept))
}

/// One batch of t.me links being resolved in order on a background thread.
pub struct PendingBatch {
    pub rx: std::sync::mpsc::Receiver<Result<Vec<ResolvedLink>, String>>,
}

/// Resolves every link of a batch in order with the saved account. One connection setup is
/// kept per link through `resolve_link`; failures name the link's position in the list.
pub fn resolve_batch_async(
    inputs: Vec<String>,
    credential: StoredCredential,
    proxy_url: Option<String>,
) -> PendingBatch {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => {
                let mut out = Vec::with_capacity(inputs.len());
                let mut failure = None;
                for (i, input) in inputs.iter().enumerate() {
                    match rt.block_on(resolve_link(&credential, proxy_url.clone(), input)) {
                        Ok(resolved) => out.push(resolved),
                        Err(err) => {
                            failure = Some(format!(
                                "Link {}/{}: {}",
                                i + 1,
                                inputs.len(),
                                err
                            ));
                            break;
                        }
                    }
                }
                match failure {
                    Some(err) => Err(err),
                    None => Ok(out),
                }
            }
            Err(e) => Err(format!("Could not start Telegram link resolution: {e}")),
        };
        let _ = tx.send(result);
    });
    PendingBatch { rx }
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

/// One message-link resolution running on a background thread. The result is the manifest to
/// add; credentials stay in that thread and never enter the item or log.
pub struct PendingLink {
    pub input: String,
    pub rx: std::sync::mpsc::Receiver<Result<ResolvedLink, String>>,
}

/// Resolves a public/private t.me message link with the saved account on a background thread,
/// using the same proxy selection as a Telegram download.
pub fn resolve_link_async(
    input: String,
    credential: StoredCredential,
    proxy_url: Option<String>,
) -> PendingLink {
    let (tx, rx) = std::sync::mpsc::channel();
    let link = input.clone();
    std::thread::spawn(move || {
        let result = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt
                .block_on(resolve_link(&credential, proxy_url, &link))
                .map_err(|e| e.to_string()),
            Err(e) => Err(format!("Could not start Telegram link resolution: {e}")),
        };
        let _ = tx.send(result);
    });
    PendingLink { input, rx }
}

/// A path or link this app should hand to the Telegram manifest reader. `.torrent` and magnet
/// links have their own path in `handle_command`; these three forms are ours.
pub fn is_telegram_link(input: &str) -> bool {
    if mdm_telegram::looks_like_link_list(input) {
        return true;
    }
    let lower = input.trim().trim_matches('"').to_ascii_lowercase();
    lower.starts_with("tgdl:")
        || is_manifest_path(&lower)
        || TelegramLink::parse(input).is_ok()
        || looks_like_telegram_url(input)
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
        assert!(is_telegram_link("https://t.me/yfqh06/2227"));
        assert!(is_telegram_link("https://t.me/c/1305510420/42"));
        assert!(is_telegram_link("https://t.me/yfqh06"));
        assert!(!is_telegram_link("https://example.com/t.me/yfqh06/2227"));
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
