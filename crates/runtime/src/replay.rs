//! Rolling observed tick recorder and fast deterministic strategy replay.
//!
//! Records observed `Frame` streams as compact, crash-resilient JSONL segments with strict disk
//! size and age bounds, and replays recorded frames at full CPU speed through `metten-engine`
//! using the exact same `Observed` / `Driver` state machine as live observed paper runs.

use crate::{
    arena::{self, FrameSink, StrategyEntry},
    paper::{self, Frame, FrameMarket, FrameValue},
};
use metten_engine::{
    Engine, ValidatedStrategy,
    paper::{DOLLAR, Request, decode_request},
    strategy::{Decimal, Side, Source},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender, TrySendError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Current JSONL recording frame schema version.
pub const RECORDING_VERSION: u8 = 1;
/// Default maximum disk budget across all rolling recording segments (512 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
/// Default target size per rolling JSONL segment (16 MiB).
pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
/// Default maximum retention age for closed recording segments (14 days).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Default bounded in-memory frame queue separating live feed ingestion from disk I/O.
pub const DEFAULT_QUEUE_CAPACITY: usize = 2048;

const REPLAY_DISCLAIMER: &str = "Deterministic replay on recorded observed frames; never proves live exchange acceptance or fills.";

fn is_false(v: &bool) -> bool {
    !*v
}

fn source_to_str(source: Source) -> &'static str {
    match source {
        Source::Kalshi => "kalshi",
        Source::Brti => "brti",
        Source::Coinbase => "coinbase",
        Source::Kraken => "kraken",
    }
}

fn str_to_source(s: &str) -> Result<Source, String> {
    match s {
        "kalshi" => Ok(Source::Kalshi),
        "brti" => Ok(Source::Brti),
        "coinbase" => Ok(Source::Coinbase),
        "kraken" => Ok(Source::Kraken),
        other => Err(format!("unknown source '{other}'")),
    }
}

fn side_to_str(side: Side) -> &'static str {
    match side {
        Side::Yes => "yes",
        Side::No => "no",
    }
}

fn str_to_side(s: &str) -> Result<Side, String> {
    match s {
        "yes" => Ok(Side::Yes),
        "no" => Ok(Side::No),
        other => Err(format!("unknown side '{other}'")),
    }
}

fn intern_field(field: &str) -> Result<&'static str, String> {
    match field {
        "buyable_ask" => Ok("buyable_ask"),
        "bid" => Ok("bid"),
        "last_trade" => Ok("last_trade"),
        "index_value" => Ok("index_value"),
        "opening_reference" => Ok("opening_reference"),
        "settlement_reference" => Ok("settlement_reference"),
        other => Err(format!("unknown field '{other}'")),
    }
}

fn parse_decimal_opt(text: Option<&str>) -> Result<Option<Decimal>, String> {
    match text {
        None => Ok(None),
        Some(raw) => Decimal::parse(raw)
            .map(Some)
            .map_err(|_| format!("invalid decimal '{raw}'")),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireMarket {
    ticker: String,
    contract: String,
    open_utc: i64,
    verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opening: Option<String>,
}

impl From<&FrameMarket> for WireMarket {
    fn from(m: &FrameMarket) -> Self {
        Self {
            ticker: m.ticker.clone(),
            contract: m.contract.clone(),
            open_utc: m.open_utc,
            verified: m.verified,
            opening: m.opening.map(|d| d.to_string()),
        }
    }
}

impl TryFrom<WireMarket> for FrameMarket {
    type Error = String;

    fn try_from(w: WireMarket) -> Result<Self, Self::Error> {
        Ok(Self {
            ticker: w.ticker,
            contract: w.contract,
            open_utc: w.open_utc,
            verified: w.verified,
            opening: parse_decimal_opt(w.opening.as_deref())?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireValue {
    source: String,
    field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    side: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    market: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quantity: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    identity: String,
}

impl From<&FrameValue> for WireValue {
    fn from(v: &FrameValue) -> Self {
        Self {
            source: source_to_str(v.source).into(),
            field: v.field.into(),
            side: v.side.map(|s| side_to_str(s).into()),
            market: v.market.clone(),
            value: v.value.map(|d| d.to_string()),
            quantity: v.quantity.map(|d| d.to_string()),
            identity: v.identity.clone(),
        }
    }
}

impl TryFrom<WireValue> for FrameValue {
    type Error = String;

    fn try_from(w: WireValue) -> Result<Self, Self::Error> {
        Ok(Self {
            source: str_to_source(&w.source)?,
            field: intern_field(&w.field)?,
            side: match w.side.as_deref() {
                None => None,
                Some(s) => Some(str_to_side(s)?),
            },
            market: w.market,
            value: parse_decimal_opt(w.value.as_deref())?,
            quantity: parse_decimal_opt(w.quantity.as_deref())?,
            identity: w.identity,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireChange {
    utc: i64,
    stream: usize,
    values: Vec<WireValue>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireMetadata {
    utc: i64,
    market: WireMarket,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct WireResult {
    market: String,
    winner: String,
    close_utc: i64,
    accepted_utc: i64,
}

/// Compact exact-decimal JSONL representation of one observed `Frame`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedFrame {
    v: u8,
    read_utc: i64,
    now_utc: i64,
    open: [bool; 4],
    heard_utc: [Option<i64>; 6],
    epochs: [u64; 6],
    #[serde(default, skip_serializing_if = "all_false_6")]
    lost: [bool; 6],
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    markets: Vec<WireMarket>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    changes: Vec<WireChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    confirmations: Vec<(i64, usize)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    metadata: Vec<WireMetadata>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    seeds: Vec<WireChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    results: Vec<WireResult>,
    #[serde(default, skip_serializing_if = "is_false")]
    rotated: bool,
}

fn all_false_6(arr: &[bool; 6]) -> bool {
    !arr.iter().any(|&b| b)
}

impl RecordedFrame {
    pub fn from_frame(frame: &Frame) -> Self {
        Self {
            v: RECORDING_VERSION,
            read_utc: frame.read_utc,
            now_utc: frame.now_utc,
            open: frame.open,
            heard_utc: frame.heard_utc,
            epochs: frame.epochs,
            lost: frame.lost,
            markets: frame.markets.iter().map(WireMarket::from).collect(),
            changes: frame
                .changes
                .iter()
                .map(|(utc, stream, values)| WireChange {
                    utc: *utc,
                    stream: *stream,
                    values: values.iter().map(WireValue::from).collect(),
                })
                .collect(),
            confirmations: frame.confirmations.clone(),
            metadata: frame
                .metadata
                .iter()
                .map(|(utc, m)| WireMetadata {
                    utc: *utc,
                    market: WireMarket::from(m),
                })
                .collect(),
            seeds: frame
                .seeds
                .iter()
                .map(|(utc, stream, values)| WireChange {
                    utc: *utc,
                    stream: *stream,
                    values: values.iter().map(WireValue::from).collect(),
                })
                .collect(),
            results: frame
                .results
                .iter()
                .map(|(market, winner, close_utc, accepted_utc)| WireResult {
                    market: market.clone(),
                    winner: side_to_str(*winner).into(),
                    close_utc: *close_utc,
                    accepted_utc: *accepted_utc,
                })
                .collect(),
            rotated: frame.rotated,
        }
    }

    pub fn into_frame(self) -> Result<Frame, String> {
        if self.v != RECORDING_VERSION {
            return Err(format!("unsupported recording frame version {}", self.v));
        }
        let markets = self
            .markets
            .into_iter()
            .map(FrameMarket::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let changes = self
            .changes
            .into_iter()
            .map(|c| {
                if c.stream >= 6 {
                    return Err(format!("invalid stream index {}", c.stream));
                }
                let values = c
                    .values
                    .into_iter()
                    .map(FrameValue::try_from)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((c.utc, c.stream, values))
            })
            .collect::<Result<Vec<_>, String>>()?;
        for &(_, stream) in &self.confirmations {
            if stream >= 6 {
                return Err(format!("invalid confirmation stream index {stream}"));
            }
        }
        let metadata = self
            .metadata
            .into_iter()
            .map(|m| Ok((m.utc, FrameMarket::try_from(m.market)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let seeds = self
            .seeds
            .into_iter()
            .map(|s| {
                if s.stream >= 6 {
                    return Err(format!("invalid seed stream index {}", s.stream));
                }
                let values = s
                    .values
                    .into_iter()
                    .map(FrameValue::try_from)
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((s.utc, s.stream, values))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let results = self
            .results
            .into_iter()
            .map(|r| {
                Ok((
                    r.market,
                    str_to_side(&r.winner)?,
                    r.close_utc,
                    r.accepted_utc,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;

        Ok(Frame {
            read_utc: self.read_utc,
            now_utc: self.now_utc,
            deferred: false,
            open: self.open,
            heard_utc: self.heard_utc,
            epochs: self.epochs,
            lost: self.lost,
            markets,
            changes,
            confirmations: self.confirmations,
            metadata,
            seeds,
            results,
            rotated: self.rotated,
            charge: None,
            reader: None,
            wake: None,
        })
    }
}

/// Configuration for the rolling observed tick recorder.
#[derive(Clone, Debug)]
pub struct RecorderConfig {
    pub dir: PathBuf,
    pub max_total_bytes: u64,
    pub max_segment_bytes: u64,
    pub max_age: Duration,
    pub queue_capacity: usize,
}

impl RecorderConfig {
    pub fn for_workspace(workspace: &Path) -> Self {
        let dir = std::env::var_os("METTEN_RECORD_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace.join("recordings"));
        let max_total_bytes = std::env::var("METTEN_RECORD_MAX_MIB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&mib| mib > 0)
            .map(|mib| mib.saturating_mul(1024 * 1024))
            .unwrap_or(DEFAULT_MAX_TOTAL_BYTES);
        let max_age = std::env::var("METTEN_RECORD_MAX_AGE_DAYS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&days| days > 0)
            .map(|days| Duration::from_secs(days.saturating_mul(24 * 60 * 60)))
            .unwrap_or(DEFAULT_MAX_AGE);
        Self {
            dir,
            max_total_bytes,
            max_segment_bytes: DEFAULT_MAX_SEGMENT_BYTES.min((max_total_bytes / 2).max(1024)),
            max_age,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct RecorderStats {
    pub dir: String,
    pub frames_written: u64,
    pub frames_dropped: u64,
    pub bytes_written: u64,
    pub segments_pruned: u64,
    pub max_total_bytes: u64,
    pub max_age_secs: u64,
}

struct RecorderCounters {
    frames_written: AtomicU64,
    frames_dropped: AtomicU64,
    bytes_written: AtomicU64,
    segments_pruned: AtomicU64,
}

/// Non-blocking rolling JSONL tick recorder that enforces disk size and age bounds automatically.
pub struct TickRecorder {
    config: RecorderConfig,
    counters: Arc<RecorderCounters>,
    sender: Mutex<Option<SyncSender<Frame>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_segment_timestamp_ms(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let rest = name.strip_prefix("frames-")?.strip_suffix(".jsonl")?;
    let ts_part = rest.split('-').next()?;
    ts_part.parse::<u64>().ok()
}

fn list_segment_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("frames-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    files
}

/// Removes closed recording segments older than `max_age` or exceeding `max_total_bytes`,
/// returning the number of deleted files.
pub fn prune_recordings(
    dir: &Path,
    max_total_bytes: u64,
    max_age: Duration,
    active_segment: Option<&Path>,
) -> u64 {
    let files = list_segment_files(dir);
    let now_ms = unix_now_ms();
    let max_age_ms = u64::try_from(max_age.as_millis()).unwrap_or(u64::MAX);
    let mut pruned = 0u64;
    let mut kept: Vec<(PathBuf, u64, bool)> = Vec::with_capacity(files.len());

    for path in files {
        let is_active = active_segment.is_some_and(|a| a == path);
        let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        if !is_active && max_age_ms > 0 {
            let expired = if let Some(ts_ms) = parse_segment_timestamp_ms(&path) {
                now_ms.saturating_sub(ts_ms) > max_age_ms
            } else {
                fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|mtime| SystemTime::now().duration_since(mtime).ok())
                    .is_some_and(|age| age > max_age)
            };
            if expired && fs::remove_file(&path).is_ok() {
                pruned += 1;
                continue;
            }
        }
        kept.push((path, len, is_active));
    }

    let mut total_bytes: u64 = kept.iter().map(|(_, len, _)| *len).sum();
    for (path, len, is_active) in kept {
        if total_bytes <= max_total_bytes {
            break;
        }
        if is_active {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(len);
            pruned += 1;
        }
    }
    pruned
}

struct SegmentWriter {
    config: RecorderConfig,
    counters: Arc<RecorderCounters>,
    effective_segment_cap: u64,
    seq: u64,
    active_path: Option<PathBuf>,
    writer: Option<BufWriter<File>>,
    active_bytes: u64,
    wrote_initial: bool,
    last_state_key: Option<([bool; 4], [u64; 6], usize)>,
}

impl SegmentWriter {
    fn new(config: RecorderConfig, counters: Arc<RecorderCounters>) -> Self {
        let effective_segment_cap = config
            .max_segment_bytes
            .min((config.max_total_bytes / 2).max(1))
            .max(1);
        let pruned = prune_recordings(&config.dir, config.max_total_bytes, config.max_age, None);
        if pruned > 0 {
            counters
                .segments_pruned
                .fetch_add(pruned, Ordering::Relaxed);
        }
        Self {
            config,
            counters,
            effective_segment_cap,
            seq: 0,
            active_path: None,
            writer: None,
            active_bytes: 0,
            wrote_initial: false,
            last_state_key: None,
        }
    }

    fn rotate(&mut self) -> std::io::Result<()> {
        if let Some(mut w) = self.writer.take() {
            let _ = w.flush();
        }
        self.active_path = None;
        self.active_bytes = 0;

        let pruned = prune_recordings(
            &self.config.dir,
            self.config.max_total_bytes,
            self.config.max_age,
            None,
        );
        if pruned > 0 {
            self.counters
                .segments_pruned
                .fetch_add(pruned, Ordering::Relaxed);
        }

        let name = format!("frames-{:016}-{:06}.jsonl", unix_now_ms(), self.seq);
        self.seq = self.seq.saturating_add(1);
        let path = self.config.dir.join(name);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.writer = Some(BufWriter::new(file));
        self.active_path = Some(path);
        Ok(())
    }

    fn write_frame(&mut self, frame: &Frame) {
        if frame.deferred {
            return;
        }
        let has_events = !frame.changes.is_empty()
            || !frame.confirmations.is_empty()
            || !frame.metadata.is_empty()
            || !frame.results.is_empty()
            || frame.lost.iter().any(|&l| l);
        let state_key = (frame.open, frame.epochs, frame.markets.len());
        // Always record the initial frame, any frame with events, or any connection/market change;
        // skip completely idle no-event duplicates.
        if self.wrote_initial && !has_events && self.last_state_key == Some(state_key) {
            return;
        }
        self.wrote_initial = true;
        self.last_state_key = Some(state_key);

        let record = RecordedFrame::from_frame(frame);
        let Ok(mut line) = serde_json::to_vec(&record) else {
            return;
        };
        line.push(b'\n');

        let line_len = line.len() as u64;
        let needs_rotate = self.writer.is_none()
            || (self.active_bytes > 0
                && self.active_bytes.saturating_add(line_len) > self.effective_segment_cap);
        if needs_rotate && self.rotate().is_err() {
            self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }

        if let Some(writer) = self.writer.as_mut() {
            if writer.write_all(&line).is_err() || writer.flush().is_err() {
                self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }
            self.active_bytes = self.active_bytes.saturating_add(line_len);
            self.counters.frames_written.fetch_add(1, Ordering::Relaxed);
            self.counters
                .bytes_written
                .fetch_add(line_len, Ordering::Relaxed);

            if self.active_bytes >= self.effective_segment_cap {
                let pruned = prune_recordings(
                    &self.config.dir,
                    self.config.max_total_bytes,
                    self.config.max_age,
                    self.active_path.as_deref(),
                );
                if pruned > 0 {
                    self.counters
                        .segments_pruned
                        .fetch_add(pruned, Ordering::Relaxed);
                }
            }
        }
    }

    fn finish(&mut self) {
        if let Some(mut w) = self.writer.take() {
            let _ = w.flush();
        }
        self.active_path = None;
        let pruned = prune_recordings(
            &self.config.dir,
            self.config.max_total_bytes,
            self.config.max_age,
            None,
        );
        if pruned > 0 {
            self.counters
                .segments_pruned
                .fetch_add(pruned, Ordering::Relaxed);
        }
    }
}

impl TickRecorder {
    pub fn start(config: RecorderConfig) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&config.dir).map_err(|e| {
            format!(
                "cannot create recordings directory {}: {e}",
                config.dir.display()
            )
        })?;
        let counters = Arc::new(RecorderCounters {
            frames_written: AtomicU64::new(0),
            frames_dropped: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            segments_pruned: AtomicU64::new(0),
        });
        let (tx, rx) = mpsc::sync_channel::<Frame>(config.queue_capacity.max(1));
        let worker_cfg = config.clone();
        let worker_counters = counters.clone();
        let handle = thread::Builder::new()
            .name("metten-tick-recorder".into())
            .spawn(move || {
                let mut writer = SegmentWriter::new(worker_cfg, worker_counters);
                while let Ok(frame) = rx.recv() {
                    writer.write_frame(&frame);
                }
                writer.finish();
            })
            .map_err(|e| format!("failed to spawn tick recorder thread: {e}"))?;

        Ok(Arc::new(Self {
            config,
            counters,
            sender: Mutex::new(Some(tx)),
            worker: Mutex::new(Some(handle)),
        }))
    }

    /// Returns a non-blocking `FrameSink` suitable for `FeedHub` or `ContainerSession`.
    /// Never blocks live quote ingestion; counts dropped frames if the writer queue fills.
    pub fn frame_sink(self: &Arc<Self>) -> FrameSink {
        let recorder = self.clone();
        Arc::new(move |frame: &Frame| {
            recorder.record(frame);
        })
    }

    pub fn record(&self, frame: &Frame) {
        if frame.deferred {
            return;
        }
        let guard = match self.sender.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let Some(tx) = guard.as_ref() else {
            return;
        };
        match tx.try_send(frame.clone_payload()) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn stats(&self) -> RecorderStats {
        RecorderStats {
            dir: self.config.dir.display().to_string(),
            frames_written: self.counters.frames_written.load(Ordering::Relaxed),
            frames_dropped: self.counters.frames_dropped.load(Ordering::Relaxed),
            bytes_written: self.counters.bytes_written.load(Ordering::Relaxed),
            segments_pruned: self.counters.segments_pruned.load(Ordering::Relaxed),
            max_total_bytes: self.config.max_total_bytes,
            max_age_secs: self.config.max_age.as_secs(),
        }
    }

    /// Flushes all queued frames to disk, enforces final retention bounds, and joins the writer.
    pub fn flush_and_stop(&self) -> RecorderStats {
        if let Ok(mut tx) = self.sender.lock() {
            tx.take();
        }
        if let Ok(mut handle) = self.worker.lock()
            && let Some(h) = handle.take()
        {
            let _ = h.join();
        }
        self.stats()
    }
}

impl Drop for TickRecorder {
    fn drop(&mut self) {
        let _ = self.flush_and_stop();
    }
}

/// Recording metadata returned alongside decoded frames.
#[derive(Clone, Debug, Serialize)]
pub struct RecordingInfo {
    pub path: String,
    pub files_read: usize,
    pub frames_loaded: usize,
    pub skipped_corrupt_lines: usize,
    pub first_utc_ms: Option<i64>,
    pub last_utc_ms: Option<i64>,
    pub span_ms: u64,
}

/// Loads recorded frames from a single `.jsonl` file or a directory of `frames-*.jsonl` segments.
pub fn load_recording(path: &Path) -> Result<(Vec<Frame>, RecordingInfo), String> {
    let files = if path.is_dir() {
        let mut list = list_segment_files(path);
        if list.is_empty() {
            // Also accept any `.jsonl` files in a user-supplied directory.
            list = fs::read_dir(path)
                .map_err(|e| format!("cannot read recording directory {}: {e}", path.display()))?
                .filter_map(|e| e.ok().map(|d| d.path()))
                .filter(|p| {
                    p.is_file()
                        && p.extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
                })
                .collect();
            list.sort();
        }
        if list.is_empty() {
            return Err(format!(
                "no JSONL recording files found in {}",
                path.display()
            ));
        }
        list
    } else if path.is_file() {
        vec![path.to_path_buf()]
    } else {
        return Err(format!("recording path does not exist: {}", path.display()));
    };

    let mut frames = Vec::new();
    let mut skipped_corrupt_lines = 0usize;
    for file_path in &files {
        let file = File::open(file_path)
            .map_err(|e| format!("cannot open recording {}: {e}", file_path.display()))?;
        let reader = BufReader::new(file);
        for line_res in reader.lines() {
            let line = match line_res {
                Ok(l) => l,
                Err(_) => {
                    skipped_corrupt_lines += 1;
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<RecordedFrame>(trimmed)
                .map_err(|e| e.to_string())
                .and_then(RecordedFrame::into_frame)
            {
                Ok(frame) => frames.push(frame),
                Err(_) => skipped_corrupt_lines += 1,
            }
        }
    }

    if frames.is_empty() {
        return Err(format!(
            "recording {} contained no valid observed frames",
            path.display()
        ));
    }

    let first_utc_ms = frames.first().map(|f| f.now_utc);
    let last_utc_ms = frames.last().map(|f| f.now_utc);
    let span_ms = match (first_utc_ms, last_utc_ms) {
        (Some(a), Some(b)) if b >= a => (b - a) as u64,
        _ => 0,
    };

    Ok((
        frames.clone(),
        RecordingInfo {
            path: path.display().to_string(),
            files_read: files.len(),
            frames_loaded: frames.len(),
            skipped_corrupt_lines,
            first_utc_ms,
            last_utc_ms,
            span_ms,
        },
    ))
}

#[derive(Clone, Debug, Serialize)]
pub struct ReplayStrategyReport {
    pub slug: String,
    pub name: String,
    pub strategy_file: String,
    pub control_state: String,
    pub frames_replayed: usize,
    pub elapsed_ms: u64,
    pub starting_balance_usd: String,
    pub ending_cash_usd: String,
    pub settled_net_usd: String,
    pub pending_holdings_usd: String,
    pub total_fees_usd: String,
    pub max_drawdown_usd: String,
    pub markets_seen: u64,
    pub markets_traded: u64,
    pub full_fills: u64,
    pub partial_fills: u64,
    pub zero_fills: u64,
    pub filled_contracts: u64,
    pub wins: u64,
    pub losses: u64,
    pub win_rate_pct: Option<String>,
    pub skip_reasons: BTreeMap<String, u64>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReplayReport {
    pub origin: &'static str,
    pub disclaimer: &'static str,
    pub recording: RecordingInfo,
    pub strategy_count: usize,
    pub total_elapsed_ms: u64,
    pub strategies: Vec<ReplayStrategyReport>,
}

fn format_usd_1e8(raw: i64) -> String {
    let sign = if raw < 0 { "-" } else { "" };
    let abs = i128::from(raw).unsigned_abs();
    let whole = abs / (DOLLAR as u128);
    let frac = abs % (DOLLAR as u128);
    let frac_str = format!("{frac:08}");
    let trimmed = frac_str.trim_end_matches('0');
    if trimmed.len() <= 2 {
        format!("{sign}{whole}.{:02}", frac / 1_000_000)
    } else {
        format!("{sign}{whole}.{trimmed}")
    }
}

fn parse_i64(text: &str) -> i64 {
    text.parse::<i64>().unwrap_or(0)
}

fn replay_one(
    entry: &StrategyEntry,
    settings_json: &Value,
    frames: &[Frame],
) -> ((i64, i64), ReplayStrategyReport) {
    let started = Instant::now();
    let run_result = (|| -> Result<(i64, i64, ReplayStrategyReport), String> {
        let dir = std::env::temp_dir().join(format!(
            "metten-replay-{}-{}-{}",
            std::process::id(),
            entry.slug,
            unix_now_ms()
        ));
        fs::create_dir_all(&dir).map_err(|e| format!("cannot create replay temp dir: {e}"))?;
        let db_path = dir.join("replay.sqlite");

        let outcome = (|| -> Result<(i64, i64, ReplayStrategyReport), String> {
            let engine = Arc::new(Engine::open(&db_path)?);
            let strategy_text =
                fs::read_to_string(&entry.path).map_err(|e| format!("strategy unreadable: {e}"))?;
            let save = metten_engine::StrategyRequest::Save {
                json: strategy_text.clone(),
                reviewed_json: strategy_text,
            };
            let version_id: i64 = match engine.strategies(save) {
                Ok(metten_engine::StrategyResponse::Saved { version }) => version
                    .id
                    .parse()
                    .map_err(|_| "invalid saved strategy version id".to_string())?,
                Ok(metten_engine::StrategyResponse::RuleErrors { errors, .. }) => {
                    let first = errors.first().map_or("", |e| e.message);
                    let path = errors.first().map_or("", |e| e.path.as_str());
                    return Err(format!("strategy rejected: {path}: {first}"));
                }
                Ok(_) => return Err("strategy rejected".into()),
                Err(e) => return Err(format!("strategy rejected: {}", e.message)),
            };

            let req_val = json!({
                "operation": "start",
                "origin": "observed",
                "start_uuid": "00000000-0000-4000-8000-000000000001",
                "version_id": version_id.to_string(),
                "settings": settings_json,
            });
            let settings = match decode_request(&req_val) {
                Ok(Request::Start { settings, .. }) => settings,
                Ok(_) => return Err("unexpected decoded request".into()),
                Err(e) => return Err(format!("settings rejected: {}", e.code)),
            };

            let (summary, frames_replayed) =
                paper::replay_observed_frames(&engine, version_id, settings, frames)
                    .map_err(|e| format!("replay could not start or advance: {}", e.code))?;

            let run_id = summary
                .run_id
                .parse::<i64>()
                .map_err(|_| "invalid replay run_id".to_string())?;
            let mut rows = Vec::new();
            let mut cursor = None;
            while let Ok(page) = engine.paper_history(Some(run_id), cursor) {
                rows.extend(page.markets);
                cursor = page.next_cursor.and_then(|c| c.parse::<i64>().ok());
                if cursor.is_none() {
                    break;
                }
            }
            // Chronological order for exact peak-to-trough drawdown across settled markets.
            rows.sort_by_key(|r| (parse_i64(&r.open_utc_ms), parse_i64(&r.paper_market_id)));

            let mut markets_seen = 0u64;
            let mut markets_traded = 0u64;
            let mut full_fills = 0u64;
            let mut partial_fills = 0u64;
            let mut zero_fills = 0u64;
            let mut filled_contracts = 0u64;
            let mut wins = 0u64;
            let mut losses = 0u64;
            let mut total_fees: i64 = 0;
            let mut settled_net_sum: i64 = 0;
            let mut equity: i64 = 0;
            let mut peak: i64 = 0;
            let mut max_drawdown: i64 = 0;
            let mut skip_reasons: BTreeMap<String, u64> = BTreeMap::new();

            for row in &rows {
                markets_seen += 1;
                let filled = row
                    .filled_quantity
                    .as_deref()
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                match row.attempt_state.as_deref() {
                    Some("full") => full_fills += 1,
                    Some("partial") => partial_fills += 1,
                    Some("no_fill") => zero_fills += 1,
                    _ if row.participated && filled == 0 => zero_fills += 1,
                    _ => {}
                }
                if filled > 0 {
                    markets_traded += 1;
                    filled_contracts += filled;
                    if let Some(ref fee_str) = row.fee {
                        total_fees = total_fees.saturating_add(parse_i64(fee_str));
                    }
                    if let Some(ref net_str) = row.settled_net {
                        let net = parse_i64(net_str);
                        settled_net_sum = settled_net_sum.saturating_add(net);
                        equity = equity.saturating_add(net);
                        if equity > peak {
                            peak = equity;
                        }
                        let dd = peak.saturating_sub(equity);
                        if dd > max_drawdown {
                            max_drawdown = dd;
                        }
                        if net > 0 {
                            wins += 1;
                        } else if net < 0 {
                            losses += 1;
                        }
                    }
                } else {
                    *skip_reasons.entry(row.reason.clone()).or_insert(0) += 1;
                }
            }

            let decided = wins + losses;
            let win_rate_pct = (decided > 0).then(|| {
                let bps = (wins * 10_000) / decided;
                format!("{}.{:02}", bps / 100, bps % 100)
            });
            let starting = parse_i64(&summary.starting_balance);
            let cash = parse_i64(&summary.cash);
            let pending = summary
                .daily_risk
                .as_ref()
                .map(|r| parse_i64(&r.pending_holdings))
                .unwrap_or(0);

            Ok((
                settled_net_sum,
                max_drawdown,
                ReplayStrategyReport {
                    slug: entry.slug.clone(),
                    name: entry.name.clone(),
                    strategy_file: entry.path.display().to_string(),
                    control_state: summary.control_state,
                    frames_replayed,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    starting_balance_usd: format_usd_1e8(starting),
                    ending_cash_usd: format_usd_1e8(cash),
                    settled_net_usd: format_usd_1e8(settled_net_sum),
                    pending_holdings_usd: format_usd_1e8(pending),
                    total_fees_usd: format_usd_1e8(total_fees),
                    max_drawdown_usd: format_usd_1e8(max_drawdown),
                    markets_seen,
                    markets_traded,
                    full_fills,
                    partial_fills,
                    zero_fills,
                    filled_contracts,
                    wins,
                    losses,
                    win_rate_pct,
                    skip_reasons,
                    error: None,
                },
            ))
        })();

        let _ = fs::remove_dir_all(&dir);
        outcome
    })();

    match run_result {
        Ok((net, dd, report)) => ((net, dd), report),
        Err(err) => (
            (i64::MIN, i64::MAX),
            ReplayStrategyReport {
                slug: entry.slug.clone(),
                name: entry.name.clone(),
                strategy_file: entry.path.display().to_string(),
                control_state: "error".into(),
                frames_replayed: 0,
                elapsed_ms: started.elapsed().as_millis() as u64,
                starting_balance_usd: "0.00".into(),
                ending_cash_usd: "0.00".into(),
                settled_net_usd: "0.00".into(),
                pending_holdings_usd: "0.00".into(),
                total_fees_usd: "0.00".into(),
                max_drawdown_usd: "0.00".into(),
                markets_seen: 0,
                markets_traded: 0,
                full_fills: 0,
                partial_fills: 0,
                zero_fills: 0,
                filled_contracts: 0,
                wins: 0,
                losses: 0,
                win_rate_pct: None,
                skip_reasons: BTreeMap::new(),
                error: Some(err),
            },
        ),
    }
}

fn single_strategy_entry(path: &Path) -> Result<StrategyEntry, String> {
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read strategy {}: {e}", path.display()))?;
    let parsed = ValidatedStrategy::parse(&text).map_err(|errors| {
        let first = errors
            .first()
            .map(|e| format!("{}: {} ({})", e.path, e.message, e.code))
            .unwrap_or_else(|| "invalid strategy".into());
        format!("strategy {} rejected: {first}", path.display())
    })?;
    let slug = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("strategy")
        .to_ascii_lowercase();
    Ok(StrategyEntry {
        slug,
        name: parsed.name().to_owned(),
        path: path.to_path_buf(),
        sources: Vec::new(),
        streams: [false; 6],
    })
}

/// Deterministically replays one strategy JSON file OR a whole directory of strategy JSON files
/// over a recorded JSONL file or rolling recordings directory at full CPU speed.
pub fn replay_path(
    strategy_or_dir: &Path,
    settings_path: &Path,
    recording_path: &Path,
) -> Result<ReplayReport, String> {
    let total_started = Instant::now();
    let settings_json: Value = fs::read(settings_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| {
            format!(
                "settings file {} is not readable JSON",
                settings_path.display()
            )
        })?;

    let entries = if strategy_or_dir.is_dir() {
        arena::discover_strategies(strategy_or_dir, settings_path)?
    } else if strategy_or_dir.is_file() {
        vec![single_strategy_entry(strategy_or_dir)?]
    } else {
        return Err(format!(
            "strategy path does not exist: {}",
            strategy_or_dir.display()
        ));
    };

    let (frames, recording) = load_recording(recording_path)?;
    let mut ranked: Vec<((i64, i64), ReplayStrategyReport)> = entries
        .iter()
        .map(|entry| replay_one(entry, &settings_json, &frames))
        .collect();
    ranked.sort_by(|a, b| {
        b.0.0
            .cmp(&a.0.0)
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| a.1.slug.cmp(&b.1.slug))
    });

    Ok(ReplayReport {
        origin: "deterministic_replay",
        disclaimer: REPLAY_DISCLAIMER,
        recording,
        strategy_count: ranked.len(),
        total_elapsed_ms: total_started.elapsed().as_millis() as u64,
        strategies: ranked.into_iter().map(|(_, r)| r).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::{discover_strategies, run_arena_with_feed};
    use metten_engine::{sources::Stream, strategy::Decimal};
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metten-replay-test-{label}-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn recorded_frame_roundtrips_exact_decimals_and_events() {
        let original = Frame {
            read_utc: 1_700_000_000_123,
            now_utc: 1_700_000_000_120,
            deferred: false,
            open: [true, true, false, true],
            heard_utc: [
                Some(1_700_000_000_100),
                Some(1_700_000_000_110),
                None,
                Some(1_700_000_000_090),
                None,
                Some(1_700_000_000_080),
            ],
            epochs: [1, 2, 3, 4, 5, 6],
            lost: [false, false, true, false, false, false],
            markets: vec![FrameMarket {
                ticker: "KXBTC15M-26DEC-001".into(),
                contract: "KXBTC15M-26DEC-001-C".into(),
                open_utc: 1_700_000_005_000,
                verified: true,
                opening: Some(Decimal::parse("91234.567891").unwrap()),
            }],
            changes: vec![(
                1_700_000_000_115,
                Stream::Book as usize,
                vec![FrameValue {
                    source: Source::Kalshi,
                    field: "buyable_ask",
                    side: Some(Side::Yes),
                    market: Some("KXBTC15M-26DEC-001".into()),
                    value: Some(Decimal::parse("37.25").unwrap()),
                    quantity: Some(Decimal::parse("12.5").unwrap()),
                    identity: "seq-99".into(),
                }],
            )],
            confirmations: vec![(1_700_000_000_115, Stream::Book as usize)],
            metadata: vec![(
                1_700_000_000_110,
                FrameMarket {
                    ticker: "KXBTC15M-26DEC-001".into(),
                    contract: "KXBTC15M-26DEC-001-C".into(),
                    open_utc: 1_700_000_005_000,
                    verified: true,
                    opening: Some(Decimal::parse("91234.567891").unwrap()),
                },
            )],
            seeds: vec![(
                1_700_000_000_100,
                Stream::Brti as usize,
                vec![FrameValue {
                    source: Source::Brti,
                    field: "index_value",
                    side: None,
                    market: None,
                    value: Some(Decimal::parse("91250.125").unwrap()),
                    quantity: None,
                    identity: "brti-1".into(),
                }],
            )],
            results: vec![(
                "KXBTC15M-26DEC-000".into(),
                Side::No,
                1_700_000_000_000,
                1_700_000_000_118,
            )],
            rotated: true,
            charge: None,
            reader: None,
            wake: None,
        };

        let wire = RecordedFrame::from_frame(&original);
        let json = serde_json::to_string(&wire).unwrap();
        let decoded: RecordedFrame = serde_json::from_str(&json).unwrap();
        let roundtrip = decoded.into_frame().unwrap();

        assert_eq!(roundtrip.read_utc, original.read_utc);
        assert_eq!(roundtrip.now_utc, original.now_utc);
        assert_eq!(roundtrip.open, original.open);
        assert_eq!(roundtrip.heard_utc, original.heard_utc);
        assert_eq!(roundtrip.epochs, original.epochs);
        assert_eq!(roundtrip.lost, original.lost);
        assert_eq!(roundtrip.markets, original.markets);
        assert_eq!(roundtrip.confirmations, original.confirmations);
        assert_eq!(roundtrip.metadata, original.metadata);
        assert_eq!(roundtrip.results, original.results);
        assert_eq!(roundtrip.rotated, original.rotated);
        assert_eq!(roundtrip.changes.len(), 1);
        assert_eq!(
            roundtrip.changes[0].2[0].value.unwrap().to_string(),
            "37.25"
        );
        assert_eq!(
            roundtrip.changes[0].2[0].quantity.unwrap().to_string(),
            "12.5"
        );
        assert_eq!(
            roundtrip.seeds[0].2[0].value.unwrap().to_string(),
            "91250.125"
        );
    }

    #[test]
    fn tick_recorder_prunes_oldest_segments_under_size_and_age_limits() {
        let dir = unique_temp_dir("retention");
        // Seed a stale expired segment (timestamp far in the past).
        let stale_path = dir.join("frames-0000000000001000-000000.jsonl");
        fs::write(&stale_path, "{\"v\":1}\n").unwrap();

        let recorder = TickRecorder::start(RecorderConfig {
            dir: dir.clone(),
            max_total_bytes: 1_500,
            max_segment_bytes: 600,
            max_age: Duration::from_secs(60),
            queue_capacity: 128,
        })
        .unwrap();

        let base_utc = 1_700_000_000_000i64;
        for i in 0..30i64 {
            let frame = Frame {
                read_utc: base_utc + i * 1000,
                now_utc: base_utc + i * 1000,
                open: [true, false, false, false],
                epochs: [1; 6],
                confirmations: vec![(base_utc + i * 1000, Stream::Book as usize)],
                changes: vec![(
                    base_utc + i * 1000,
                    Stream::Book as usize,
                    vec![FrameValue {
                        source: Source::Kalshi,
                        field: "buyable_ask",
                        side: Some(Side::Yes),
                        market: Some("KXBTC15M-PRUNE".into()),
                        value: Some(Decimal::parse("42").unwrap()),
                        quantity: Some(Decimal::parse("10").unwrap()),
                        identity: format!("tick-{i}"),
                    }],
                )],
                ..Default::default()
            };
            recorder.record(&frame);
        }

        let stats = recorder.flush_and_stop();
        assert!(!stale_path.exists(), "expired segment should be pruned");
        assert_eq!(stats.frames_written, 30);
        assert!(
            stats.segments_pruned >= 2,
            "expected stale + oldest segments pruned, got {}",
            stats.segments_pruned
        );

        let remaining_bytes: u64 = list_segment_files(&dir)
            .iter()
            .map(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            .sum();
        assert!(
            remaining_bytes <= 1_500,
            "remaining bytes {remaining_bytes} exceeded max_total_bytes 1500"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_observed_arena_and_recorded_replay_produce_identical_decisions() {
        let root = unique_temp_dir("parity");
        let strats_dir = root.join("strategies");
        let rec_dir = root.join("recordings");
        fs::create_dir_all(&strats_dir).unwrap();

        let settings_path = root.join("settings.json");
        fs::write(
            &settings_path,
            serde_json::to_string_pretty(&json!({
                "quantity": "1",
                "minimum_price": "1",
                "maximum_price": "99",
                "starting_balance": "100",
                "maximum_loss": "25",
                "profit_target": null,
                "resume_next_day": true
            }))
            .unwrap(),
        )
        .unwrap();

        let strat_a = json!({
            "format": 2,
            "name": "Replay Parity Buyer",
            "inputs": [{
                "id": "ask",
                "source": "kalshi",
                "instrument": "current_contract",
                "field": "buyable_ask",
                "unit": "contract_cents",
                "side": "selected_side"
            }],
            "purchase_options": [{
                "id": "buy_yes",
                "side": { "type": "fixed", "side": "yes" },
                "when": {
                    "type": "compare",
                    "left": { "reference": "ask" },
                    "comparison": "less_than",
                    "right": { "value": "40", "unit": "contract_cents" }
                }
            }]
        });
        let strat_b = json!({
            "format": 2,
            "name": "Replay Parity Strict",
            "inputs": [{
                "id": "ask",
                "source": "kalshi",
                "instrument": "current_contract",
                "field": "buyable_ask",
                "unit": "contract_cents",
                "side": "selected_side"
            }],
            "purchase_options": [{
                "id": "buy_yes_strict",
                "side": { "type": "fixed", "side": "yes" },
                "when": {
                    "type": "compare",
                    "left": { "reference": "ask" },
                    "comparison": "less_than",
                    "right": { "value": "20", "unit": "contract_cents" }
                }
            }]
        });
        fs::write(
            strats_dir.join("01-buyer.json"),
            serde_json::to_string(&strat_a).unwrap(),
        )
        .unwrap();
        fs::write(
            strats_dir.join("02-strict.json"),
            serde_json::to_string(&strat_b).unwrap(),
        )
        .unwrap();

        let recorder = TickRecorder::start(RecorderConfig {
            dir: rec_dir.clone(),
            max_total_bytes: 10 * 1024 * 1024,
            max_segment_bytes: 1024 * 1024,
            max_age: Duration::from_secs(3600),
            queue_capacity: 512,
        })
        .unwrap();

        let base_utc = unix_now_ms() as i64 - 1_200_000;
        let open_utc = base_utc + 2_000;
        let close_utc = open_utc + 900_000;
        let market = FrameMarket {
            ticker: "KXBTC15M-REPLAY0".into(),
            contract: "KXBTC15M-REPLAY0-C".into(),
            open_utc,
            verified: true,
            opening: Some(Decimal::parse("85000").unwrap()),
        };
        let seed_yes = FrameValue {
            source: Source::Kalshi,
            field: "buyable_ask",
            side: Some(Side::Yes),
            market: Some("KXBTC15M-REPLAY0".into()),
            value: Some(Decimal::parse("55").unwrap()),
            quantity: Some(Decimal::parse("20").unwrap()),
            identity: "seed-yes".into(),
        };
        let seed_no = FrameValue {
            source: Source::Kalshi,
            field: "buyable_ask",
            side: Some(Side::No),
            market: Some("KXBTC15M-REPLAY0".into()),
            value: Some(Decimal::parse("45").unwrap()),
            quantity: Some(Decimal::parse("20").unwrap()),
            identity: "seed-no".into(),
        };

        let phase = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let phase_obs = phase.clone();
        let market_obs = market.clone();
        let seed_yes_obs = seed_yes.clone();
        let seed_no_obs = seed_no.clone();

        let upstream: paper::Observe = Arc::new(move |wanted| {
            let step = if wanted.is_some() {
                phase_obs.fetch_add(1, Ordering::SeqCst)
            } else {
                phase_obs.load(Ordering::SeqCst)
            };
            let mut frame = Frame {
                open: [true, false, false, false],
                epochs: [1; 6],
                markets: vec![market_obs.clone()],
                ..Default::default()
            };
            match step {
                0..=3 => {
                    frame.read_utc = base_utc;
                    frame.now_utc = base_utc;
                    frame.heard_utc[Stream::Book as usize] = Some(base_utc);
                    frame.confirmations = vec![(base_utc, Stream::Book as usize)];
                    frame.seeds = vec![(
                        base_utc,
                        Stream::Book as usize,
                        vec![seed_yes_obs.clone(), seed_no_obs.clone()],
                    )];
                }
                4..=5 => {
                    let t = base_utc + 1_000;
                    frame.read_utc = t;
                    frame.now_utc = t;
                    frame.heard_utc[Stream::Book as usize] = Some(t);
                    frame.confirmations = vec![(t, Stream::Book as usize)];
                    frame.seeds = vec![(
                        t,
                        Stream::Book as usize,
                        vec![seed_yes_obs.clone(), seed_no_obs.clone()],
                    )];
                }
                6 => {
                    let t = open_utc + 500;
                    frame.read_utc = t;
                    frame.now_utc = t;
                    frame.heard_utc[Stream::Book as usize] = Some(t);
                    frame.confirmations = vec![(t, Stream::Book as usize)];
                    frame.changes = vec![(
                        t,
                        Stream::Book as usize,
                        vec![
                            FrameValue {
                                source: Source::Kalshi,
                                field: "buyable_ask",
                                side: Some(Side::Yes),
                                market: Some("KXBTC15M-REPLAY0".into()),
                                value: Some(Decimal::parse("35").unwrap()),
                                quantity: Some(Decimal::parse("10").unwrap()),
                                identity: "yes-35".into(),
                            },
                            FrameValue {
                                source: Source::Kalshi,
                                field: "buyable_ask",
                                side: Some(Side::No),
                                market: Some("KXBTC15M-REPLAY0".into()),
                                value: Some(Decimal::parse("65").unwrap()),
                                quantity: Some(Decimal::parse("10").unwrap()),
                                identity: "no-65".into(),
                            },
                        ],
                    )];
                }
                _ => {
                    let t = close_utc + 2_000;
                    frame.read_utc = t;
                    frame.now_utc = t;
                    frame.heard_utc[Stream::Book as usize] = Some(t);
                    frame.confirmations = vec![(t, Stream::Book as usize)];
                    frame.results = vec![(
                        "KXBTC15M-REPLAY0".into(),
                        Side::Yes,
                        close_utc,
                        close_utc + 1_000,
                    )];
                    frame.rotated = true;
                }
            }
            Some(frame)
        });

        let entries = discover_strategies(&strats_dir, &settings_path).unwrap();
        let stop_watch = stop.clone();
        let phase_watch = phase.clone();
        let live_scorecard = run_arena_with_feed(
            &root.join("live-ws"),
            entries,
            &settings_path,
            upstream,
            stop,
            Some(recorder.frame_sink()),
            Arc::new(|| None),
            None,
            Some(Box::new(move |ctrl| {
                thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(15);
                    while Instant::now() < deadline {
                        let sc = ctrl.scorecard();
                        let settled = sc
                            .strategies
                            .iter()
                            .any(|s| s.slug == "01-buyer" && s.wins == 1);
                        if settled && phase_watch.load(Ordering::SeqCst) >= 8 {
                            stop_watch.store(true, Ordering::SeqCst);
                            ctrl.stop_all();
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    stop_watch.store(true, Ordering::SeqCst);
                    ctrl.stop_all();
                });
            })),
        )
        .unwrap();

        let rec_stats = recorder.flush_and_stop();
        assert!(rec_stats.frames_written >= 3);

        // Now deterministically replay the recorded stream against the SAME strategies directory.
        let replay = replay_path(&strats_dir, &settings_path, &rec_dir).unwrap();
        assert_eq!(replay.origin, "deterministic_replay");
        assert_eq!(replay.strategy_count, 2);

        let live_buyer = live_scorecard
            .strategies
            .iter()
            .find(|s| s.slug == "01-buyer")
            .unwrap();
        let live_strict = live_scorecard
            .strategies
            .iter()
            .find(|s| s.slug == "02-strict")
            .unwrap();

        let replay_buyer = replay
            .strategies
            .iter()
            .find(|s| s.slug == "01-buyer")
            .unwrap();
        let replay_strict = replay
            .strategies
            .iter()
            .find(|s| s.slug == "02-strict")
            .unwrap();

        // Exact parity between live observed playback and deterministic recorded replay.
        assert_eq!(replay_buyer.error, None);
        assert_eq!(replay_buyer.markets_traded, live_buyer.markets_traded);
        assert_eq!(replay_buyer.filled_contracts, live_buyer.filled_contracts);
        assert_eq!(replay_buyer.wins, live_buyer.wins);
        assert_eq!(replay_buyer.losses, live_buyer.losses);
        assert_eq!(replay_buyer.settled_net_usd, live_buyer.settled_net_usd);
        assert_eq!(replay_buyer.total_fees_usd, live_buyer.total_fees_usd);
        assert_eq!(replay_buyer.ending_cash_usd, live_buyer.cash_usd);
        assert!(replay_buyer.markets_traded >= 1);
        assert_eq!(replay_buyer.wins, 1);

        assert_eq!(replay_strict.error, None);
        assert_eq!(replay_strict.markets_traded, live_strict.markets_traded);
        assert_eq!(replay_strict.markets_traded, 0);
        assert_eq!(replay_strict.settled_net_usd, live_strict.settled_net_usd);

        // Leaderboard ranks the winning buyer ahead of the non-trading strict variant.
        assert_eq!(replay.strategies[0].slug, "01-buyer");
        assert_eq!(replay.strategies[1].slug, "02-strict");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn replay_tolerates_truncated_trailing_line_and_computes_drawdown() {
        let root = unique_temp_dir("drawdown");
        let strategy_path = root.join("buyer.json");
        let settings_path = root.join("settings.json");
        let recording_path = root.join("capture.jsonl");

        fs::write(
            &strategy_path,
            serde_json::to_string(&json!({
                "format": 2,
                "name": "Two Market Drawdown Check",
                "inputs": [{
                    "id": "ask",
                    "source": "kalshi",
                    "instrument": "current_contract",
                    "field": "buyable_ask",
                    "unit": "contract_cents",
                    "side": "selected_side"
                }],
                "purchase_options": [{
                    "id": "buy_yes",
                    "side": { "type": "fixed", "side": "yes" },
                    "when": {
                        "type": "compare",
                        "left": { "reference": "ask" },
                        "comparison": "less_than",
                        "right": { "value": "45", "unit": "contract_cents" }
                    }
                }]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(
            &settings_path,
            serde_json::to_string(&json!({
                "quantity": "1",
                "minimum_price": "1",
                "maximum_price": "99",
                "starting_balance": "100",
                "maximum_loss": "25",
                "profit_target": null,
                "resume_next_day": true
            }))
            .unwrap(),
        )
        .unwrap();

        let base = 1_700_000_000_000i64;
        let open1 = base + 2_000;
        let close1 = open1 + 900_000;
        let open2 = close1 + 10_000;
        let close2 = open2 + 900_000;

        let m1 = FrameMarket {
            ticker: "KXBTC15M-DD1".into(),
            contract: "KXBTC15M-DD1-C".into(),
            open_utc: open1,
            verified: true,
            opening: Some(Decimal::parse("85000").unwrap()),
        };
        let m2 = FrameMarket {
            ticker: "KXBTC15M-DD2".into(),
            contract: "KXBTC15M-DD2-C".into(),
            open_utc: open2,
            verified: true,
            opening: Some(Decimal::parse("85100").unwrap()),
        };
        let make_ask = |ticker: &str, side: Side, val: &str, id: &str| FrameValue {
            source: Source::Kalshi,
            field: "buyable_ask",
            side: Some(side),
            market: Some(ticker.into()),
            value: Some(Decimal::parse(val).unwrap()),
            quantity: Some(Decimal::parse("10").unwrap()),
            identity: id.into(),
        };

        let frames = vec![
            // Go snapshot
            Frame {
                read_utc: base,
                now_utc: base,
                open: [true, false, false, false],
                heard_utc: [Some(base), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m1.clone()],
                seeds: vec![(
                    base,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD1", Side::Yes, "55", "s1y"),
                        make_ask("KXBTC15M-DD1", Side::No, "45", "s1n"),
                    ],
                )],
                confirmations: vec![(base, Stream::Book as usize)],
                ..Default::default()
            },
            // Warmup frame before market 1 opens
            Frame {
                read_utc: base + 1_000,
                now_utc: base + 1_000,
                open: [true, false, false, false],
                heard_utc: [Some(base + 1_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m1.clone()],
                seeds: vec![(
                    base + 1_000,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD1", Side::Yes, "55", "s1y"),
                        make_ask("KXBTC15M-DD1", Side::No, "45", "s1n"),
                    ],
                )],
                confirmations: vec![(base + 1_000, Stream::Book as usize)],
                ..Default::default()
            },
            // Market 1 opens and drops to 40c -> buys Yes
            Frame {
                read_utc: open1 + 500,
                now_utc: open1 + 500,
                open: [true, false, false, false],
                heard_utc: [Some(open1 + 500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m1.clone()],
                confirmations: vec![(open1 + 500, Stream::Book as usize)],
                changes: vec![(
                    open1 + 500,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD1", Side::Yes, "40", "m1y40"),
                        make_ask("KXBTC15M-DD1", Side::No, "60", "m1n60"),
                    ],
                )],
                ..Default::default()
            },
            // Market 1 settles as a WIN (Yes) and market 2 is listed + seeded
            Frame {
                read_utc: close1 + 2_000,
                now_utc: close1 + 2_000,
                open: [true, false, false, false],
                heard_utc: [Some(close1 + 2_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m2.clone()],
                confirmations: vec![(close1 + 2_000, Stream::Book as usize)],
                seeds: vec![(
                    close1 + 2_000,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD2", Side::Yes, "55", "s2y"),
                        make_ask("KXBTC15M-DD2", Side::No, "45", "s2n"),
                    ],
                )],
                results: vec![("KXBTC15M-DD1".into(), Side::Yes, close1, close1 + 1_000)],
                rotated: true,
                ..Default::default()
            },
            // Warmup for market 2 right before open2
            Frame {
                read_utc: open2 - 1_000,
                now_utc: open2 - 1_000,
                open: [true, false, false, false],
                heard_utc: [Some(open2 - 1_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m2.clone()],
                confirmations: vec![(open2 - 1_000, Stream::Book as usize)],
                seeds: vec![(
                    open2 - 1_000,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD2", Side::Yes, "55", "s2y"),
                        make_ask("KXBTC15M-DD2", Side::No, "45", "s2n"),
                    ],
                )],
                ..Default::default()
            },
            // Market 2 opens and drops to 40c -> buys Yes
            Frame {
                read_utc: open2 + 500,
                now_utc: open2 + 500,
                open: [true, false, false, false],
                heard_utc: [Some(open2 + 500), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![m2.clone()],
                confirmations: vec![(open2 + 500, Stream::Book as usize)],
                changes: vec![(
                    open2 + 500,
                    Stream::Book as usize,
                    vec![
                        make_ask("KXBTC15M-DD2", Side::Yes, "40", "m2y40"),
                        make_ask("KXBTC15M-DD2", Side::No, "60", "m2n60"),
                    ],
                )],
                ..Default::default()
            },
            // Market 2 settles as a LOSS (No)
            Frame {
                read_utc: close2 + 2_000,
                now_utc: close2 + 2_000,
                open: [true, false, false, false],
                heard_utc: [Some(close2 + 2_000), None, None, None, None, None],
                epochs: [1; 6],
                markets: vec![],
                confirmations: vec![(close2 + 2_000, Stream::Book as usize)],
                results: vec![("KXBTC15M-DD2".into(), Side::No, close2, close2 + 1_000)],
                rotated: true,
                ..Default::default()
            },
        ];

        let mut content = String::new();
        for f in &frames {
            content.push_str(&serde_json::to_string(&RecordedFrame::from_frame(f)).unwrap());
            content.push('\n');
        }
        // Append a simulated crash-truncated trailing JSONL line.
        content.push_str("{\"v\":1,\"read_utc\":17000");
        fs::write(&recording_path, content).unwrap();

        let report = replay_path(&strategy_path, &settings_path, &recording_path).unwrap();
        assert_eq!(report.recording.skipped_corrupt_lines, 1);
        assert_eq!(report.recording.frames_loaded, frames.len());
        let strat = &report.strategies[0];
        assert_eq!(strat.error, None);
        assert_eq!(strat.markets_traded, 2);
        assert_eq!(strat.wins, 1);
        assert_eq!(strat.losses, 1);
        assert_eq!(strat.win_rate_pct.as_deref(), Some("50.00"));
        assert_ne!(
            strat.max_drawdown_usd, "0.00",
            "second losing trade after winning trade must register positive peak-to-trough drawdown"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
