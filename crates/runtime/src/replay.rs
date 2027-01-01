//! Rolling observed tick recorder and fast deterministic strategy replay.
//!
//! Records observed `Frame` streams as compact, crash-resilient compressed segments (see `tape`)
//! with strict disk size and age bounds, and replays recorded frames at full CPU speed through
//! `metten-engine` using the exact same `Observed` / `Driver` state machine as live observed paper
//! runs.

use crate::{
    arena::{self, FrameSink, StrategyEntry},
    ledger,
    paper::{self, Frame, FrameMarket, FrameValue},
    tape::{Encoder, Lines, Segment as RecordedSegment},
};
use flate2::{Compression, write::GzEncoder};
use metten_engine::{
    Engine,
    paper::{MarketReceipt, Request, decode_request},
    strategy::{Decimal, MarketSeries, Side, Source},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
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
/// A frame that names its series. Older builds skip it instead of reading it as BTC 15m.
const SERIES_RECORDING_VERSION: u8 = 2;
/// Default maximum disk budget across all rolling recording segments (512 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
/// Default target size per rolling compressed segment (4 MiB).
pub const DEFAULT_MAX_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;
/// Reads per segment, so that the dashboard can replay any one of them.
pub(crate) const MAX_SEGMENT_FRAMES: usize = 100_000;
/// Longest stretch of a tape a crash can lose, by its own clock.
const FLUSH_MS: u64 = 1000;
/// How long the recorder waits, by the tape's clock, after a failed write.
const RETRY_MS: u64 = 1000;
/// How far a segment's times may be ahead of the clock, after it was set back, and be believed.
const MAX_AHEAD_MS: u64 = 24 * 60 * 60 * 1000;
/// Default maximum retention age for closed recording segments (14 days).
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Default bounded in-memory frame queue separating live feed ingestion from disk I/O.
pub const DEFAULT_QUEUE_CAPACITY: usize = 2048;

const REPLAY_DISCLAIMER: &str = "Deterministic replay on recorded observed frames; never proves live exchange acceptance or fills.";

pub(crate) fn is_false(v: &bool) -> bool {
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

pub(crate) fn parse_decimal_opt(text: Option<&str>) -> Result<Option<Decimal>, String> {
    match text {
        None => Ok(None),
        Some(raw) => Decimal::parse(raw)
            .map(Some)
            .map_err(|_| format!("invalid decimal '{raw}'")),
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WireMarket {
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
            market: v.market.as_deref().map(Into::into),
            value: v.value.map(|d| d.to_string()),
            quantity: v.quantity.map(|d| d.to_string()),
            identity: v.identity.to_string(),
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
            market: w.market.map(Into::into),
            value: parse_decimal_opt(w.value.as_deref())?,
            quantity: parse_decimal_opt(w.quantity.as_deref())?,
            identity: w.identity.into(),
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
pub(crate) struct WireMetadata {
    pub(crate) utc: i64,
    pub(crate) market: WireMarket,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct WireResult {
    market: String,
    winner: String,
    close_utc: i64,
    accepted_utc: i64,
}

impl From<&(i64, FrameMarket)> for WireMetadata {
    fn from((utc, market): &(i64, FrameMarket)) -> Self {
        Self {
            utc: *utc,
            market: market.into(),
        }
    }
}

impl From<&(String, Side, i64, i64)> for WireResult {
    fn from((market, winner, close_utc, accepted_utc): &(String, Side, i64, i64)) -> Self {
        Self {
            market: market.clone(),
            winner: side_to_str(*winner).into(),
            close_utc: *close_utc,
            accepted_utc: *accepted_utc,
        }
    }
}

impl TryFrom<WireResult> for (String, Side, i64, i64) {
    type Error = String;

    fn try_from(r: WireResult) -> Result<Self, Self::Error> {
        Ok((
            r.market,
            str_to_side(&r.winner)?,
            r.close_utc,
            r.accepted_utc,
        ))
    }
}

/// Exact-decimal JSON representation of one whole observed `Frame`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedFrame {
    v: u8,
    /// Absent, in version 1, for the default series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    series: Option<String>,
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
        let named = frame.series != <&MarketSeries>::default();
        Self {
            v: if named {
                SERIES_RECORDING_VERSION
            } else {
                RECORDING_VERSION
            },
            series: named.then(|| frame.series.ticker.into()),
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
            metadata: frame.metadata.iter().map(WireMetadata::from).collect(),
            seeds: frame
                .seeds
                .iter()
                .map(|(utc, stream, values)| WireChange {
                    utc: *utc,
                    stream: *stream,
                    values: values.iter().map(WireValue::from).collect(),
                })
                .collect(),
            results: frame.results.iter().map(WireResult::from).collect(),
            rotated: frame.rotated,
        }
    }

    pub fn into_frame(self) -> Result<Frame, String> {
        let series = match (self.v, self.series.as_deref()) {
            (RECORDING_VERSION, None) => Default::default(),
            (SERIES_RECORDING_VERSION, Some(ticker)) => {
                MarketSeries::find(ticker).ok_or_else(|| format!("unknown series '{ticker}'"))?
            }
            _ => return Err(format!("unsupported recording frame version {}", self.v)),
        };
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
            .map(TryInto::try_into)
            .collect::<Result<Vec<_>, String>>()?;

        Ok(Frame {
            series,
            read_utc: self.read_utc,
            now_utc: self.now_utc,
            deferred: false,
            open: self.open,
            outage: None,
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

#[derive(Default)]
struct RecorderCounters {
    frames_written: AtomicU64,
    frames_dropped: AtomicU64,
    bytes_written: AtomicU64,
    segments_pruned: AtomicU64,
}

/// Non-blocking rolling tick recorder that enforces disk size and age bounds automatically.
pub struct TickRecorder {
    config: RecorderConfig,
    counters: Arc<RecorderCounters>,
    sender: Mutex<Option<SyncSender<Arc<Frame>>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

pub(crate) fn unix_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_segment_timestamp_ms(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    let ts_part = name.strip_prefix("frames-")?.split(['-', '.']).next()?;
    ts_part.parse::<u64>().ok()
}

/// Whether a file name is a recording's: compressed, or uncompressed as older builds wrote it.
pub(crate) fn is_recording(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.ends_with(".jsonl") || name.ends_with(".jsonl.gz")
}

/// The segments of a folder in the order they were written. One named for a time far ahead is from
/// before the clock was put right.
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
                    .is_some_and(|n| n.starts_with("frames-") && is_recording(n))
        })
        .collect();
    let believed = unix_now_ms().saturating_add(MAX_AHEAD_MS);
    files.sort_by_cached_key(|path| {
        let far = parse_segment_timestamp_ms(path).is_some_and(|ms| ms > believed);
        (!far, path.clone())
    });
    files
}

/// The latest time a folder's segments are named for. The clock may be behind it.
fn latest_segment_ms(dir: &Path) -> Option<u64> {
    let believed = unix_now_ms().saturating_add(MAX_AHEAD_MS);
    (list_segment_files(dir).iter())
        .filter_map(|path| parse_segment_timestamp_ms(path))
        .filter(|ms| *ms <= believed)
        .max()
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
    active: Option<Segment>,
    /// The time of the last failure. The next try waits, so a full disk does not keep it busy.
    failed_utc: Option<i64>,
}

/// Counts compressed bytes written to the underlying file without per-frame `fstat` syscalls.
struct CountingWriter {
    file: File,
    bytes: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.file.write(buf)?;
        self.bytes = self.bytes.saturating_add(n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

/// The segment being written. It starts from nothing, so it reads without any other.
struct Segment {
    path: PathBuf,
    writer: GzEncoder<CountingWriter>,
    encoder: Encoder,
    /// Compressed bytes on disk.
    bytes: u64,
    frames: usize,
    flushed_utc: i64,
    /// Reads written since the last flush: a failure may lose them all.
    unflushed: u64,
}

impl SegmentWriter {
    fn new(config: RecorderConfig, counters: Arc<RecorderCounters>) -> Self {
        let effective_segment_cap = config
            .max_segment_bytes
            .min((config.max_total_bytes / 2).max(1))
            .max(1);
        let writer = Self {
            config,
            counters,
            effective_segment_cap,
            seq: 0,
            active: None,
            failed_utc: None,
        };
        writer.prune(writer.config.max_total_bytes);
        writer
    }

    fn prune(&self, max_total_bytes: u64) {
        let pruned = prune_recordings(
            &self.config.dir,
            max_total_bytes,
            self.config.max_age,
            self.active.as_ref().map(|s| s.path.as_path()),
        );
        self.counters
            .segments_pruned
            .fetch_add(pruned, Ordering::Relaxed);
    }

    fn open(&mut self, now_utc: i64) -> std::io::Result<Segment> {
        // Leave room for the whole new segment, so the total passes the cap by one flush at most.
        let room = self.effective_segment_cap;
        self.prune(self.config.max_total_bytes.saturating_sub(room));
        // Replay and pruning go by name, so it is later than every other even if the clock is not.
        let latest = latest_segment_ms(&self.config.dir).map_or(0, |ms| ms + 1);
        let stamp = unix_now_ms().max(latest);
        let name = format!("frames-{stamp:016}-{:06}.jsonl.gz", self.seq);
        self.seq = self.seq.saturating_add(1);
        let path = self.config.dir.join(name);
        let file = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)?;
        Ok(Segment {
            path,
            writer: GzEncoder::new(CountingWriter { file, bytes: 0 }, Compression::default()),
            encoder: Encoder::default(),
            bytes: 0,
            frames: 0,
            flushed_utc: now_utc,
            unflushed: 0,
        })
    }

    fn write_frame(&mut self, frame: &Frame) {
        if frame.deferred {
            return;
        }
        if (self.active.as_ref()).is_some_and(|s| {
            s.bytes >= self.effective_segment_cap || s.frames >= MAX_SEGMENT_FRAMES
        }) {
            self.close();
        }
        let now_utc = frame.now_utc;
        if (self.failed_utc).is_some_and(|at| now_utc.abs_diff(at) < RETRY_MS) {
            self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let mut segment = match self.active.take() {
            Some(segment) => segment,
            None => match self.open(now_utc) {
                Ok(segment) => segment,
                Err(_) => {
                    self.failed_utc = Some(now_utc);
                    self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
                    return;
                }
            },
        };
        segment.frames += 1;
        segment.unflushed += 1;
        self.counters.frames_written.fetch_add(1, Ordering::Relaxed);
        let mut written = segment.write(frame);
        if written.is_ok() && now_utc.abs_diff(segment.flushed_utc) >= FLUSH_MS {
            segment.flushed_utc = now_utc;
            written = segment.writer.flush();
            if written.is_ok() {
                segment.unflushed = 0;
            }
        }
        if self.count(&mut segment, written) {
            self.active = Some(segment);
            self.failed_utc = None;
        } else {
            self.failed_utc = Some(now_utc);
        }
    }

    /// Counts what a write did. After a failed one the segment ends there, and the next frame
    /// starts a new one: later lines would build on a line that is not on disk.
    fn count(&self, segment: &mut Segment, written: std::io::Result<()>) -> bool {
        let bytes = if written.is_ok() {
            segment.writer.get_ref().bytes
        } else {
            segment
                .writer
                .get_ref()
                .file
                .metadata()
                .map_or(segment.writer.get_ref().bytes, |m| m.len())
        };
        self.counters
            .bytes_written
            .fetch_add(bytes.saturating_sub(segment.bytes), Ordering::Relaxed);
        segment.bytes = segment.bytes.max(bytes);
        if written.is_err() {
            let lost = segment.unflushed;
            let counters = &self.counters;
            counters.frames_written.fetch_sub(lost, Ordering::Relaxed);
            counters.frames_dropped.fetch_add(lost, Ordering::Relaxed);
            if bytes == 0 {
                let _ = fs::remove_file(&segment.path);
            }
        }
        written.is_ok()
    }

    fn close(&mut self) {
        if let Some(mut segment) = self.active.take() {
            let written = segment.writer.try_finish();
            self.count(&mut segment, written);
        }
        self.prune(self.config.max_total_bytes);
    }
}

impl Segment {
    fn write(&mut self, frame: &Frame) -> std::io::Result<()> {
        let line = self.encoder.line(frame).map_err(std::io::Error::other)?;
        self.writer.write_all(line)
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
        let counters = Arc::new(RecorderCounters::default());
        let (tx, rx) = mpsc::sync_channel::<Arc<Frame>>(config.queue_capacity.max(1));
        let worker_cfg = config.clone();
        let worker_counters = counters.clone();
        let handle = thread::Builder::new()
            .name("metten-tick-recorder".into())
            .spawn(move || {
                let mut writer = SegmentWriter::new(worker_cfg, worker_counters);
                while let Ok(frame) = rx.recv() {
                    writer.write_frame(&frame);
                }
                writer.close();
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
        Arc::new(move |frame: &Arc<Frame>| {
            recorder.record(frame);
        })
    }

    pub fn record(&self, frame: &Arc<Frame>) {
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
        match tx.try_send(frame.clone()) {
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
    /// Files with lines that could not be read or without their end: damaged, cut off by a crash,
    /// or, if the newest, perhaps still being written.
    pub incomplete_files: Vec<String>,
    pub first_utc_ms: Option<i64>,
    pub last_utc_ms: Option<i64>,
    pub span_ms: u64,
}

/// A recording to replay: its frames are read again from the start by every reader.
pub struct Recording {
    label: String,
    pub(crate) lines: Lines,
    files_read: usize,
}

/// Finds a recording: one `.jsonl.gz` or `.jsonl` file, or a directory of segments. What is added
/// to them later is not part of it.
pub fn open_recording(path: &Path) -> Result<Recording, String> {
    let files = if path.is_dir() {
        let mut list = list_segment_files(path);
        if list.is_empty() {
            // Also accept any recording files in a user-supplied directory.
            list = fs::read_dir(path)
                .map_err(|e| format!("cannot read recording directory {}: {e}", path.display()))?
                .filter_map(|e| e.ok().map(|d| d.path()))
                .filter(|p| {
                    p.is_file()
                        && p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(is_recording)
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

    Ok(Recording {
        label: path.display().to_string(),
        files_read: files.len(),
        lines: Lines::Files(
            (files.into_iter())
                .map(|path| RecordedSegment::note(path).map(Arc::new))
                .collect::<Result<_, _>>()?,
        ),
    })
}

impl Recording {
    /// An in-memory JSONL recording (used for bundled sample replay in the dashboard).
    pub fn bundled(label: &str, content: &'static str) -> Self {
        Self {
            label: label.to_owned(),
            lines: Lines::Text(content),
            files_read: 1,
        }
    }

    /// Reads the whole recording once and says what it holds. Refuses one of more than `max_reads`.
    pub fn info(&self, max_reads: usize) -> Result<RecordingInfo, String> {
        let mut reader = self.lines.frames();
        let mut frames_loaded = 0;
        let mut span = None;
        for frame in reader.by_ref() {
            frames_loaded += 1;
            if frames_loaded > max_reads {
                return Err(format!(
                    "recording {} is too long to replay here (over {max_reads} reads); copy it and \
                     use `metten replay`",
                    self.label
                ));
            }
            let (first, _) = *span.get_or_insert((frame.now_utc, frame.now_utc));
            span = Some((first, frame.now_utc));
        }
        if let Some(error) = reader.error {
            return Err(error);
        }
        let Some((first, last)) = span else {
            return Err(format!(
                "recording {} contained no valid observed frames",
                self.label
            ));
        };
        Ok(RecordingInfo {
            path: self.label.clone(),
            files_read: self.files_read,
            frames_loaded,
            skipped_corrupt_lines: reader.skipped,
            incomplete_files: reader.incomplete_files,
            first_utc_ms: Some(first),
            last_utc_ms: Some(last),
            span_ms: last.saturating_sub(first).max(0) as u64,
        })
    }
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
    pub attempts: u64,
    pub full_fills: u64,
    pub partial_fills: u64,
    pub zero_fills: u64,
    pub unsettled_markets: u64,
    pub filled_contracts: u64,
    pub wins: u64,
    pub losses: u64,
    pub win_rate_pct: Option<String>,
    pub skip_reasons: BTreeMap<String, u64>,
    pub error: Option<String>,
}

/// Complete replay outcome for one strategy, including its per-market journal rows (used by the
/// interactive web dashboard replay endpoint).
#[derive(Clone, Debug, Serialize)]
pub struct StrategyReplayOutcome {
    pub report: ReplayStrategyReport,
    pub markets: Vec<MarketReceipt>,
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

/// One market a strategy took part in. Money is in whole `10^-8` USD.
#[derive(Clone, Debug, Serialize)]
pub struct MarketRow {
    /// As in this strategy's `ReplayStrategyReport`.
    pub strategy_file: String,
    pub ticker: String,
    pub open_utc_ms: i64,
    /// The side bought, if any: a strategy buys only one in a market.
    pub side: Option<String>,
    pub contracts_bought: i64,
    /// Sold before settlement.
    pub contracts_sold: i64,
    /// Paid for the contracts bought, without the fee.
    pub cost_usd_1e8: i64,
    /// Received for the contracts sold, before the fee.
    pub sale_proceeds_usd_1e8: i64,
    /// Every fee of the market: buying and selling.
    pub fee_usd_1e8: i64,
    /// What the market adds to `settled_net_usd`. Absent if nothing was sold or settled.
    pub realized_net_usd_1e8: Option<i64>,
    /// `yes`, `no`, or `unknown` if nothing bought was settled.
    pub winning_side: String,
}

impl MarketRow {
    /// Refuses a figure it cannot read, because a zero in its place would look like a result.
    fn new(strategy_file: &str, market: &MarketReceipt) -> Result<Self, String> {
        let ticker = &market.source_market_id;
        let number = |text: &str| {
            (text.parse::<i64>()).map_err(|_| format!("market {ticker} has an unreadable figure"))
        };
        let amount = |text: &Option<String>| text.as_deref().map_or(Ok(0), number);
        let bought = amount(&market.filled_quantity)?;
        let (sold, proceeds, sale_fee, sale_net) = match &market.exit {
            Some(exit) => (
                number(&exit.filled_quantity)?,
                number(&exit.proceeds)?,
                number(&exit.fee)?,
                number(&exit.net)?,
            ),
            None => (0, 0, 0, 0),
        };
        let realized = sold > 0 || market.settled_net.is_some();
        Ok(Self {
            strategy_file: strategy_file.to_owned(),
            ticker: ticker.clone(),
            open_utc_ms: number(&market.open_utc_ms)?,
            side: market.side.clone().filter(|_| bought > 0),
            contracts_bought: bought,
            contracts_sold: sold,
            cost_usd_1e8: amount(&market.cost)?,
            sale_proceeds_usd_1e8: proceeds,
            fee_usd_1e8: amount(&market.fee)? + sale_fee,
            realized_net_usd_1e8: realized
                .then(|| amount(&market.settled_net).map(|net| net + sale_net))
                .transpose()?,
            winning_side: (market.winning_side.clone()).unwrap_or_else(|| "unknown".into()),
        })
    }
}

/// A recorded file, as far as the replay read it.
#[derive(Clone, Debug, Serialize)]
pub struct RecordingFile {
    pub name: String,
    pub bytes: u64,
}

/// A `ReplayReport` with each market's row and what a reader needs to refuse a bad replay.
#[derive(Clone, Debug, Serialize)]
pub struct MarketsReport {
    pub metten_version: &'static str,
    /// False if any strategy has an `error`; it then has no rows.
    pub all_strategies_replayed: bool,
    pub recording_files: Vec<RecordingFile>,
    #[serde(flatten)]
    pub report: ReplayReport,
    /// In the order of `strategies`, each strategy's oldest market first.
    pub markets: Vec<MarketRow>,
}

/// Replays one validated `format: 2` strategy JSON string in-memory (zero temp files or fsync)
/// over a recording read from its start, returning both the summary report and full market receipts.
pub fn replay_strategy_json(
    slug: &str,
    name: &str,
    strategy_file: &str,
    strategy_json: &str,
    settings_json: &Value,
    recording: &Recording,
) -> ((i64, i64), StrategyReplayOutcome) {
    let started = Instant::now();
    let mut frames = recording.lines.frames();
    let outcome = replay_frames(
        slug,
        name,
        strategy_file,
        strategy_json,
        settings_json,
        frames.by_ref(),
    );
    match frames.finish() {
        Some(error) => failed(slug, name, strategy_file, started, error),
        None => outcome,
    }
}

pub(crate) fn replay_frames(
    slug: &str,
    name: &str,
    strategy_file: &str,
    strategy_json: &str,
    settings_json: &Value,
    frames: impl Iterator<Item = Frame>,
) -> ((i64, i64), StrategyReplayOutcome) {
    let started = Instant::now();
    let run_result = (|| -> Result<(i64, i64, StrategyReplayOutcome), String> {
        let engine = Arc::new(Engine::open_ephemeral()?);
        let save = metten_engine::StrategyRequest::Save {
            json: strategy_json.to_owned(),
            reviewed_json: strategy_json.to_owned(),
        };
        let version_id: i64 = match engine.strategies(save) {
            Ok(metten_engine::StrategyResponse::Saved { version }) => version
                .id
                .parse()
                .map_err(|_| "invalid saved strategy version id".to_string())?,
            Ok(metten_engine::StrategyResponse::RuleErrors { errors, .. }) => {
                return Err(format!(
                    "strategy rejected: {}",
                    ledger::format_first_validation_error(&errors)
                ));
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
        let mut rows = ledger::collect_engine_markets(&engine, run_id)?;
        let m = ledger::score_markets(Some(&summary), &rows);
        // Keep newest-first journal order for UI display, matching Engine::paper_history.
        rows.sort_by_key(|r| {
            std::cmp::Reverse((
                ledger::parse_i64(&r.open_utc_ms),
                ledger::parse_i64(&r.paper_market_id),
            ))
        });

        let report = ReplayStrategyReport {
            slug: slug.to_owned(),
            name: name.to_owned(),
            strategy_file: strategy_file.to_owned(),
            control_state: m.control_state,
            frames_replayed,
            elapsed_ms: started.elapsed().as_millis() as u64,
            starting_balance_usd: ledger::format_usd_1e8(m.starting_balance),
            ending_cash_usd: ledger::format_usd_1e8(m.cash),
            settled_net_usd: ledger::format_usd_1e8(m.settled_net_sum),
            pending_holdings_usd: ledger::format_usd_1e8(m.pending_holdings),
            total_fees_usd: ledger::format_usd_1e8(m.total_fees),
            max_drawdown_usd: ledger::format_usd_1e8(m.max_drawdown),
            markets_seen: m.markets_seen,
            markets_traded: m.markets_traded,
            attempts: m.attempts,
            full_fills: m.full_fills,
            partial_fills: m.partial_fills,
            zero_fills: m.zero_fills,
            unsettled_markets: m.unsettled_markets,
            filled_contracts: m.filled_contracts,
            wins: m.wins,
            losses: m.losses,
            win_rate_pct: m.win_rate_pct,
            skip_reasons: m.skip_reasons,
            error: None,
        };
        Ok((
            m.settled_net_sum,
            m.max_drawdown,
            StrategyReplayOutcome {
                report,
                markets: rows,
            },
        ))
    })();

    match run_result {
        Ok((net, dd, outcome)) => ((net, dd), outcome),
        Err(err) => failed(slug, name, strategy_file, started, err),
    }
}

/// The outcome of a replay that could not run, ranked below every one that did.
fn failed(
    slug: &str,
    name: &str,
    strategy_file: &str,
    started: Instant,
    error: String,
) -> ((i64, i64), StrategyReplayOutcome) {
    let report = ReplayStrategyReport {
        slug: slug.to_owned(),
        name: name.to_owned(),
        strategy_file: strategy_file.to_owned(),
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
        attempts: 0,
        full_fills: 0,
        partial_fills: 0,
        zero_fills: 0,
        unsettled_markets: 0,
        filled_contracts: 0,
        wins: 0,
        losses: 0,
        win_rate_pct: None,
        skip_reasons: BTreeMap::new(),
        error: Some(error),
    };
    let markets = Vec::new();
    (
        (i64::MIN, i64::MAX),
        StrategyReplayOutcome { report, markets },
    )
}

/// One strategy's report, its rank, and its rows if `with_rows`.
type Replayed = ((i64, i64), ReplayStrategyReport, Vec<MarketRow>);

fn replay_one(
    entry: &StrategyEntry,
    settings_json: &Value,
    recording: &Recording,
    with_rows: bool,
) -> Replayed {
    let started = Instant::now();
    let file = entry.path.display().to_string();
    let (key, outcome) = match fs::read_to_string(&entry.path) {
        Ok(text) => replay_strategy_json(
            &entry.slug,
            &entry.name,
            &file,
            &text,
            settings_json,
            recording,
        ),
        Err(err) => {
            let error = format!("strategy unreadable: {err}");
            failed(&entry.slug, &entry.name, &file, started, error)
        }
    };
    if !with_rows {
        return (key, outcome.report, Vec::new());
    }
    // The markets come newest first.
    let rows = (outcome.markets.iter().rev())
        .map(|market| MarketRow::new(&file, market))
        .collect::<Result<_, _>>();
    match rows {
        Ok(rows) => (key, outcome.report, rows),
        Err(error) => {
            let (key, outcome) = failed(&entry.slug, &entry.name, &file, started, error);
            (key, outcome.report, Vec::new())
        }
    }
}

/// Deterministically replays one strategy JSON file OR a whole directory of strategy JSON files
/// over a recorded JSONL file or rolling recordings directory in parallel at full CPU speed.
pub fn replay_path(
    strategy_or_dir: &Path,
    settings_path: &Path,
    recording_path: &Path,
) -> Result<ReplayReport, String> {
    replay_all(strategy_or_dir, settings_path, recording_path, false).map(|all| all.report)
}

/// `replay_path` with a row for each market. A strategy in the directory that `replay_path` would
/// skip with a warning is an error here, so that none is missing unnoticed.
pub fn replay_markets(
    strategy_or_dir: &Path,
    settings_path: &Path,
    recording_path: &Path,
) -> Result<MarketsReport, String> {
    replay_all(strategy_or_dir, settings_path, recording_path, true)
}

/// Every strategy in `dir`, or why one of them cannot run.
fn discover_all(dir: &Path, settings_path: &Path) -> Result<Vec<StrategyEntry>, String> {
    let (entries, mut skipped) =
        ledger::discover_strategies_with_warnings(dir, Some(settings_path))?;
    skipped.extend(entries.iter().filter_map(|entry| {
        let why = entry.series.run_refusal()?;
        Some(format!("skipped {}: {why}", entry.path.display()))
    }));
    if skipped.is_empty() {
        Ok(entries)
    } else {
        Err(skipped.join("; "))
    }
}

fn replay_all(
    strategy_or_dir: &Path,
    settings_path: &Path,
    recording_path: &Path,
    with_rows: bool,
) -> Result<MarketsReport, String> {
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
        if with_rows {
            discover_all(strategy_or_dir, settings_path)?
        } else {
            arena::discover_strategies(strategy_or_dir, settings_path)?
        }
    } else if strategy_or_dir.is_file() {
        vec![ledger::load_strategy_entry(strategy_or_dir)?]
    } else {
        return Err(format!(
            "strategy path does not exist: {}",
            strategy_or_dir.display()
        ));
    };

    let tape = open_recording(recording_path)?;
    let (info, mut ranked) = thread::scope(|scope| {
        let info = scope.spawn(|| tape.info(usize::MAX));
        let handles: Vec<_> = entries
            .iter()
            .map(|entry| scope.spawn(|| replay_one(entry, &settings_json, &tape, with_rows)))
            .collect();
        let ranked: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("replay worker thread panicked"))
            .collect();
        (info.join().expect("recording reader panicked"), ranked)
    });
    let recording = info?;
    ranked.sort_by(|a, b| {
        b.0.0
            .cmp(&a.0.0)
            .then_with(|| a.0.1.cmp(&b.0.1))
            .then_with(|| a.1.slug.cmp(&b.1.slug))
    });

    let mut strategies = Vec::with_capacity(ranked.len());
    let mut markets = Vec::new();
    for (_, strategy, rows) in ranked {
        strategies.push(strategy);
        markets.extend(rows);
    }
    Ok(MarketsReport {
        metten_version: env!("CARGO_PKG_VERSION"),
        all_strategies_replayed: strategies.iter().all(|s| s.error.is_none()),
        recording_files: (tape.lines.files())
            .map(|(name, bytes)| RecordingFile { name, bytes })
            .collect(),
        report: ReplayReport {
            origin: "deterministic_replay",
            disclaimer: REPLAY_DISCLAIMER,
            recording,
            strategy_count: strategies.len(),
            total_elapsed_ms: total_started.elapsed().as_millis() as u64,
            strategies,
        },
        markets,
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

    fn segment_writer(dir: &Path) -> (SegmentWriter, Arc<RecorderCounters>) {
        let counters = Arc::new(RecorderCounters::default());
        let config = RecorderConfig {
            dir: dir.into(),
            max_total_bytes: 1 << 20,
            max_segment_bytes: 1 << 20,
            max_age: DEFAULT_MAX_AGE,
            queue_capacity: 1,
        };
        (SegmentWriter::new(config, counters.clone()), counters)
    }

    #[test]
    fn a_segment_ends_while_a_replay_can_still_load_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut writer, _) = segment_writer(dir.path());
        let mut write = |now_utc| {
            writer.write_frame(&Frame {
                now_utc,
                ..Default::default()
            });
            let files = list_segment_files(dir.path()).len();
            // As if all but one of the reads a segment may hold were already in it.
            let segment = writer.active.as_mut().unwrap();
            segment.frames = segment.frames.max(MAX_SEGMENT_FRAMES - 1);
            files
        };
        assert_eq!([0, 1_000, 2_000].map(&mut write), [1, 1, 2]);
    }

    #[test]
    fn a_failed_write_is_tried_again_only_a_second_later() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("recordings");
        let (mut writer, counters) = segment_writer(&dir);
        let mut write = |now_utc| {
            writer.write_frame(&Frame {
                now_utc,
                ..Default::default()
            });
            let count = |c: &AtomicU64| c.load(Ordering::Relaxed);
            (
                count(&counters.frames_written),
                count(&counters.frames_dropped),
            )
        };
        assert_eq!(write(1_000), (0, 1));
        fs::create_dir(&dir).unwrap();
        assert_eq!(write(1_999), (0, 2));
        assert_eq!(write(2_000), (1, 2));
    }

    /// A segment whose disk stops taking writes. Compression holds the lines until a flush.
    #[test]
    fn a_failed_flush_or_close_loses_every_read_since_the_last_good_flush() {
        let dir = tempfile::tempdir().unwrap();
        let (mut writer, counters) = segment_writer(dir.path());
        let counts = || {
            let count = |c: &AtomicU64| c.load(Ordering::Relaxed);
            (
                count(&counters.frames_written),
                count(&counters.frames_dropped),
            )
        };
        let write = |writer: &mut SegmentWriter, now_utc| {
            writer.write_frame(&Frame {
                now_utc,
                ..Default::default()
            });
        };
        let break_disk = |writer: &mut SegmentWriter| {
            let segment = writer.active.as_mut().unwrap();
            segment.writer.get_mut().file = File::open(&segment.path).unwrap();
        };

        // Flushed at 1000, so only the reads after it are lost.
        for at in [0, 400, 1_000] {
            write(&mut writer, at);
        }
        break_disk(&mut writer);
        for at in [1_100, 1_200] {
            write(&mut writer, at);
        }
        assert_eq!(counts(), (5, 0));
        write(&mut writer, 2_000);
        assert_eq!(counts(), (3, 3));

        // The broken segment ends there: what follows is readable from a new one.
        for at in [3_000, 3_100] {
            write(&mut writer, at);
        }
        assert_eq!(list_segment_files(dir.path()).len(), 2);
        assert_eq!(counts(), (5, 3));
        break_disk(&mut writer);
        writer.close();
        assert_eq!(counts(), (3, 5));

        write(&mut writer, 5_000);
        writer.close();
        assert_eq!(counts(), (4, 5));
        let tape = open_recording(dir.path()).unwrap();
        let read: Vec<_> = tape.lines.frames().map(|f| f.now_utc).collect();
        assert_eq!(read, [0, 400, 1_000, 5_000]);
    }

    /// The dashboard sums up a recording first, while the recorder may still be adding to it.
    #[test]
    fn a_recording_that_grows_is_summed_up_and_replayed_as_it_was_when_opened() {
        let sample = include_str!("../../../examples/btc15m-reversal-sample.jsonl");
        let settings = include_str!("../../../examples/paper-settings.example.json");
        let settings: Value = serde_json::from_str(settings).unwrap();
        let strategy = include_str!("../../../examples/reversal-2tick.json");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("frames-1.jsonl");
        let half = sample.match_indices('\n').nth(39).unwrap().0 + 1;
        fs::write(&path, &sample[..half]).unwrap();

        let tape = open_recording(dir.path()).unwrap();
        let replay = || {
            let (_, outcome) = replay_strategy_json("s", "s", "s", strategy, &settings, &tape);
            assert_eq!(outcome.report.error, None);
            let mut report = serde_json::to_value(outcome).unwrap();
            report["report"]["elapsed_ms"] = Value::Null;
            for market in report["markets"].as_array_mut().unwrap() {
                market["settlement_recorded_at"] = Value::Null;
            }
            report
        };
        assert_eq!(tape.info(usize::MAX).unwrap().frames_loaded, 40);
        let before = replay();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&sample.as_bytes()[half..]).unwrap();
        assert_eq!(replay(), before);
        assert_eq!(tape.info(usize::MAX).unwrap().frames_loaded, 40);
    }

    #[test]
    fn a_strategy_that_stops_early_still_checks_the_file_it_was_reading() {
        let sample = include_str!("../../../examples/btc15m-reversal-sample.jsonl");
        let settings = include_str!("../../../examples/paper-settings.example.json");
        let mut settings: Value = serde_json::from_str(settings).unwrap();
        settings["profit_target"] = json!("0.1");
        settings["resume_next_day"] = json!(false);
        let strategy = include_str!("../../../examples/reversal-2tick.json");
        let dir = tempfile::tempdir().unwrap();
        let path = |n| dir.path().join(format!("frames-{n}.jsonl"));
        let (first, second) = sample.split_at(sample.match_indices('\n').nth(50).unwrap().0 + 1);
        fs::write(path(1), first).unwrap();
        fs::write(path(2), second).unwrap();

        let tape = open_recording(dir.path()).unwrap();
        assert_eq!(tape.info(usize::MAX).unwrap().frames_loaded, 85);
        let replay = || {
            let (_, outcome) = replay_strategy_json("s", "s", "s", strategy, &settings, &tape);
            outcome.report
        };
        let before = replay();
        assert_eq!(before.error, None);
        assert_eq!(before.control_state, "stopped");
        assert!(before.frames_replayed < 51, "{}", before.frames_replayed);

        // It never opened the second file, so nothing there can have changed its result.
        fs::write(path(2), second.replace('5', "6")).unwrap();
        let after = replay();
        assert_eq!(after.error, None);
        assert_eq!(after.frames_replayed, before.frames_replayed);
        assert_eq!(after.settled_net_usd, before.settled_net_usd);

        // Other bytes in the file it stopped in, beyond where it stopped.
        let last = first.trim_end().rfind('\n').unwrap() + 1;
        fs::write(
            path(1),
            first[..last].to_owned() + &first[last..].replace('5', "6"),
        )
        .unwrap();
        let error = replay().error.expect("a changed file is noticed");
        assert!(error.contains("frames-1.jsonl changed"), "{error}");
    }

    #[test]
    fn segment_writer_enforces_size_caps_after_restart_and_failed_write() {
        let dir = tempfile::tempdir().unwrap();
        let make_writer = |max_segment_bytes, max_total_bytes| {
            let counters = Arc::new(RecorderCounters::default());
            let config = RecorderConfig {
                dir: dir.path().to_path_buf(),
                max_segment_bytes,
                max_total_bytes,
                max_age: Duration::from_secs(3600),
                queue_capacity: 16,
            };
            (SegmentWriter::new(config, counters.clone()), counters)
        };
        let (mut writer, counters) = make_writer(256, 768);
        for i in 0..40_i64 {
            writer.write_frame(&Frame {
                now_utc: 1_700_000_000_000 + i * 2_000,
                read_utc: 1_700_000_000_000 + i * 2_000,
                ..Default::default()
            });
        }
        // Before any failed write, `CountingWriter` must have counted compressed bytes and rotated
        // at least one segment under `max_segment_bytes = 256`.
        assert!(
            counters.bytes_written.load(Ordering::Relaxed) > 0,
            "CountingWriter must count bytes on normal writes"
        );
        assert!(
            list_segment_files(dir.path()).len() >= 2,
            "CountingWriter must trigger segment rotation at max_segment_bytes"
        );
        // Simulate a failed write on the active segment and confirm empty/failed tracking holds.
        if let Some(mut seg) = writer.active.take() {
            assert!(!writer.count(&mut seg, Err(std::io::Error::other("disk full"))));
        }
        writer.close();
        // Restarting a fresh SegmentWriter on the same directory must enforce `max_total_bytes`.
        let (mut restarted, _) = make_writer(256, 512);
        restarted.write_frame(&Frame {
            now_utc: 1_700_000_200_000,
            read_utc: 1_700_000_200_000,
            ..Default::default()
        });
        restarted.close();
        let total_on_disk: u64 = list_segment_files(dir.path())
            .into_iter()
            .map(|p| fs::metadata(p).map_or(0, |m| m.len()))
            .sum();
        assert!(
            total_on_disk <= 512,
            "restarted SegmentWriter exceeded max_total_bytes: {total_on_disk} > 512"
        );
    }

    #[test]
    fn recorded_frame_roundtrips_exact_decimals_and_events() {
        let original = Frame {
            series: Default::default(),
            read_utc: 1_700_000_000_123,
            now_utc: 1_700_000_000_120,
            deferred: false,
            open: [true, true, false, true],
            outage: None,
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
            max_total_bytes: 800,
            max_segment_bytes: 300,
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
                        identity: format!("tick-{i}").into(),
                    }],
                )],
                ..Default::default()
            };
            recorder.record(&Arc::new(frame));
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
            remaining_bytes <= 800,
            "remaining bytes {remaining_bytes} exceeded max_total_bytes 800"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn asks(ticker: &str, yes: &str, no: &str, quantity: &str) -> Vec<FrameValue> {
        [(Side::Yes, yes), (Side::No, no)]
            .map(|(side, price)| FrameValue {
                source: Source::Kalshi,
                field: "buyable_ask",
                side: Some(side),
                market: Some(ticker.into()),
                value: Some(Decimal::parse(price).unwrap()),
                quantity: Some(Decimal::parse(quantity).unwrap()),
                identity: format!("{price}-{quantity}").into(),
            })
            .into()
    }
    /// `asks` with the bids the same book shows: each side's bid is 100 less the other's ask.
    fn quotes(ticker: &str, yes: &str, no: &str, quantity: &str) -> Vec<FrameValue> {
        let mut values = asks(ticker, yes, no, quantity);
        for (side, price) in [(Side::Yes, no), (Side::No, yes)] {
            let bid = (100 - price.parse::<i64>().unwrap()).to_string();
            values.extend(
                asks(ticker, &bid, &bid, quantity)
                    .into_iter()
                    .filter_map(|v| {
                        (v.side == Some(side)).then_some(FrameValue { field: "bid", ..v })
                    }),
            );
        }
        values
    }

    /// One series' feed holding one market: asks of 55/45 before `open_utc`, `opened` (YES, NO)
    /// half a second after it, 60/42 a second later, then `winner` once the market has closed. It
    /// stays before the opening until `run_script` starts it by moving `phase` off zero.
    fn scripted_market(
        series: &'static MarketSeries,
        ticker: &'static str,
        base_utc: i64,
        open_utc: i64,
        opened: (&'static str, &'static str),
        winner: Side,
        phase: Arc<AtomicUsize>,
    ) -> paper::Observe {
        let close_utc = open_utc + 900_000;
        Arc::new(move |wanted| {
            // The arena asks this feed only about its own series' markets.
            for (asked, _) in wanted.into_iter().flatten() {
                assert_eq!(asked, ticker);
            }
            let mut step = phase.load(Ordering::SeqCst);
            if wanted.is_some() && step > 0 {
                step = phase.fetch_add(1, Ordering::SeqCst);
            }
            let t = match step {
                0 => base_utc,
                1..=4 => base_utc + 1_000,
                5 => open_utc + 500,
                6 => open_utc + 1_500,
                _ => close_utc + 2_000,
            };
            let mut frame = Frame {
                series,
                read_utc: t,
                now_utc: t,
                open: [true, false, false, false],
                epochs: [1; 6],
                markets: vec![FrameMarket {
                    ticker: ticker.into(),
                    contract: format!("{ticker}-C"),
                    open_utc,
                    verified: true,
                    opening: Some(Decimal::parse("85000").unwrap()),
                }],
                confirmations: vec![(t, Stream::Book as usize)],
                ..Default::default()
            };
            frame.heard_utc[Stream::Book as usize] = Some(t);
            match step {
                0..=4 => {
                    frame.seeds =
                        vec![(t, Stream::Book as usize, quotes(ticker, "55", "45", "20"))];
                }
                5 => {
                    frame.changes = vec![(
                        t,
                        Stream::Book as usize,
                        quotes(ticker, opened.0, opened.1, "10"),
                    )];
                }
                6 => {
                    frame.changes =
                        vec![(t, Stream::Book as usize, quotes(ticker, "60", "42", "10"))];
                }
                _ => {
                    frame.results = vec![(ticker.into(), winner, close_utc, close_utc + 1_000)];
                    frame.rotated = true;
                }
            }
            Some(frame)
        })
    }

    /// Starts the scripted feeds once every strategy is waiting for an opening, so none can miss it
    /// on a busy machine, and stops the arena when `traders` strategies have a settled result.
    fn run_script(
        phases: Vec<Arc<AtomicUsize>>,
        traders: usize,
    ) -> Box<dyn FnOnce(Arc<arena::ArenaControl>) + Send> {
        Box::new(move |control| {
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                let wait = |done: &dyn Fn(&[arena::StrategyScore]) -> bool| {
                    while Instant::now() < deadline && !done(&control.scorecard().strategies) {
                        thread::sleep(Duration::from_millis(50));
                    }
                };
                wait(&|all| all.iter().all(|s| s.control_state == "waiting"));
                for phase in &phases {
                    phase.store(1, Ordering::SeqCst);
                }
                wait(&|all| all.iter().filter(|s| s.wins + s.losses == 1).count() == traders);
                control.stop_all();
            });
        })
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
        // The first strategy again, selling at a profit before the market settles.
        let mut strat_c = strat_a.clone();
        strat_c["name"] = "Replay Parity Seller".into();
        let mut bid = strat_a["inputs"][0].clone();
        bid["id"] = "bid".into();
        bid["field"] = "bid".into();
        strat_c["inputs"].as_array_mut().unwrap().push(bid);
        strat_c["exits"] = json!([{
            "id": "take_profit",
            "when": {
                "type": "compare",
                "left": { "reference": "position_gain" },
                "comparison": "at_least",
                "right": { "value": "20", "unit": "contract_cents" }
            }
        }]);
        fs::write(strats_dir.join("03-seller.json"), strat_c.to_string()).unwrap();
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
        let phase = Arc::new(AtomicUsize::new(0));
        let upstream = scripted_market(
            Default::default(),
            "KXBTC15M-REPLAY0",
            base_utc,
            base_utc + 2_000,
            ("35", "65"),
            Side::Yes,
            phase.clone(),
        );

        let entries = discover_strategies(&strats_dir, &settings_path).unwrap();
        let live_scorecard = run_arena_with_feed(
            &root.join("live-ws"),
            entries,
            &settings_path,
            &|_| upstream.clone(),
            Arc::new(AtomicBool::new(false)),
            Some(recorder.frame_sink()),
            Arc::new(|_| None),
            None,
            Some(run_script(vec![phase], 2)),
        )
        .unwrap();

        let rec_stats = recorder.flush_and_stop();
        assert!(rec_stats.frames_written >= 3);

        // Now deterministically replay the recorded stream against the SAME strategies directory.
        let replay = replay_path(&strats_dir, &settings_path, &rec_dir).unwrap();
        assert_eq!(replay.origin, "deterministic_replay");
        assert_eq!(replay.strategy_count, 3);

        // The seller's one contract, bought at 35, is sold at the 58 bid: 23 cents less a 1.6
        // cent fee to buy and a 1.71 cent fee to sell. Live, scorecard, journal and replay agree.
        let score = |scores: &Value| {
            let all = scores["strategies"].as_array().unwrap();
            let mut seller = all
                .iter()
                .find(|s| s["slug"] == "03-seller")
                .unwrap()
                .clone();
            let cash = ["cash_usd", "ending_cash_usd"].map(|key| seller[key].take());
            let keys = [
                "settled_net_usd",
                "pending_holdings_usd",
                "total_fees_usd",
                "max_drawdown_usd",
                "markets_seen",
                "markets_traded",
                "attempts",
                "full_fills",
                "unsettled_markets",
                "filled_contracts",
                "wins",
                "losses",
                "error",
            ];
            let cash = cash.into_iter().find(|c| !c.is_null()).unwrap();
            (cash, keys.map(|key| seller[key].take()))
        };
        let live_score = score(&serde_json::to_value(&live_scorecard).unwrap());
        assert_eq!(live_score, score(&serde_json::to_value(&replay).unwrap()));
        assert_eq!(live_score.0, "100.1969");
        assert_eq!(live_score.1[0], "0.1969");
        assert_eq!(live_score.1[2], "0.0331");
        assert_eq!(
            live_score.1[8..12],
            [json!(0), json!(1), json!(1), json!(0)]
        );
        let engine = Engine::open(root.join("live-ws/arena/03-seller/session.sqlite")).unwrap();
        let live_rows = engine.paper_history(Some(1), None).unwrap().markets;
        let frames = open_recording(&rec_dir).unwrap();
        let settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        let (_, replayed) =
            replay_strategy_json("s", "s", "s", &strat_c.to_string(), &settings, &frames);
        for rows in [&live_rows, &replayed.markets] {
            assert_eq!(rows[0].reason, "exited");
            assert!(rows[0].settled_net.is_none() && rows[0].winning_side.is_none());
            let exit = rows[0].exit.as_ref().unwrap();
            assert_eq!(
                (
                    exit.rule_id.as_str(),
                    exit.price.as_str(),
                    exit.net.as_str()
                ),
                ("take_profit", "58000000", "19690000")
            );
        }

        // Export, a backup and its restore keep the sale.
        let live_ws = root.join("live-ws");
        drop(engine);
        let exported = || {
            crate::backup::export(&live_ws, Some("03-seller"), &[]).unwrap()["databases"][0]["runs"]
                .take()
        };
        let runs = exported();
        assert_eq!(runs[0]["markets"], json!(live_rows));
        assert_eq!(runs[0]["accounting"]["settled_net_sum"], 19_690_000);
        let backup = crate::backup::backup(&live_ws, 1).unwrap();
        crate::backup::restore(&live_ws, &live_ws.join(backup["backup"].as_str().unwrap()))
            .unwrap();
        assert_eq!(exported(), runs);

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
        assert_eq!(replay.strategies[1].slug, "03-seller");
        assert_eq!(replay.strategies[2].slug, "02-strict");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn two_series_share_one_arena_and_one_recording_without_mixing() {
        let root = unique_temp_dir("two-series");
        let strats_dir = root.join("strategies");
        fs::create_dir_all(&strats_dir).unwrap();
        let settings_path = root.join("settings.json");
        fs::write(
            &settings_path,
            r#"{"quantity":"5","minimum_price":"1","maximum_price":"99","starting_balance":"1000","maximum_loss":"100","profit_target":null,"resume_next_day":true}"#,
        )
        .unwrap();
        // Both rules hold for the other series' prices too, on the other side of the book.
        for (slug, series, side) in [
            ("btc", None, "yes"),
            ("eth", Some("KXETH15M"), "no"),
            ("hourly", Some("KXBTCD"), "yes"),
        ] {
            let mut strategy = json!({
                "format": 2,
                "name": slug,
                "inputs": [{
                    "id": "ask",
                    "source": "kalshi",
                    "instrument": "current_contract",
                    "field": "buyable_ask",
                    "unit": "contract_cents",
                    "side": "selected_side"
                }],
                "purchase_options": [{
                    "id": "buy",
                    "side": { "type": "fixed", "side": side },
                    "when": {
                        "type": "compare",
                        "left": { "reference": "ask" },
                        "comparison": "less_than",
                        "right": { "value": "40", "unit": "contract_cents" }
                    }
                }]
            });
            if let Some(series) = series {
                strategy["series"] = series.into();
            }
            fs::write(
                strats_dir.join(format!("{slug}.json")),
                strategy.to_string(),
            )
            .unwrap();
        }
        // The hourly strategy is valid but cannot run yet, and does not stop the other two.
        let entries = discover_strategies(&strats_dir, &settings_path).unwrap();
        assert_eq!(
            entries
                .iter()
                .map(|e| (e.slug.as_str(), e.series.ticker))
                .collect::<Vec<_>>(),
            [("btc", "KXBTC15M"), ("eth", "KXETH15M")]
        );

        let recordings = root.join("recordings");
        let recorder = TickRecorder::start(RecorderConfig {
            dir: recordings.clone(),
            max_total_bytes: 10 * 1024 * 1024,
            max_segment_bytes: 1024 * 1024,
            max_age: Duration::from_secs(3600),
            queue_capacity: 512,
        })
        .unwrap();

        // Different schedules, prices and outcomes: BTC opens YES 35 and YES wins, ETH opens five
        // minutes later at NO 30 and YES wins.
        let base_utc = unix_now_ms() as i64 - 1_500_000;
        let opens = [base_utc + 2_000, base_utc + 302_000];
        let phases = [(); 2].map(|_| Arc::new(AtomicUsize::new(0)));
        let eth = MarketSeries::find("KXETH15M").unwrap();
        let btc_feed = scripted_market(
            Default::default(),
            "KXBTC15M-TWO0",
            base_utc,
            opens[0],
            ("35", "65"),
            Side::Yes,
            phases[0].clone(),
        );
        let eth_feed = scripted_market(
            eth,
            "KXETH15M-TWO0",
            base_utc,
            opens[1],
            ("70", "30"),
            Side::Yes,
            phases[1].clone(),
        );
        let workspace = root.join("workspace");
        let live = run_arena_with_feed(
            &workspace,
            entries,
            &settings_path,
            &|series| {
                if series == eth {
                    eth_feed.clone()
                } else {
                    btc_feed.clone()
                }
            },
            Arc::new(AtomicBool::new(false)),
            Some(recorder.frame_sink()),
            Arc::new(|_| None),
            None,
            Some(run_script(phases.into(), 2)),
        )
        .unwrap();
        recorder.flush_and_stop();

        // Each strategy's own history holds only its own series' market, bought and settled there.
        for (slug, series_id, market, open_utc, side, price, net_is_gain) in [
            ("btc", "btc15m", "KXBTC15M-TWO0", opens[0], "yes", 35, true),
            (
                "eth",
                "KXETH15M",
                "KXETH15M-TWO0",
                opens[1],
                "no",
                30,
                false,
            ),
        ] {
            let engine =
                Engine::open(workspace.join(format!("arena/{slug}/session.sqlite"))).unwrap();
            let rows = engine.paper_history(Some(1), None).unwrap().markets;
            assert_eq!(rows.len(), 1, "{slug}");
            let row = &rows[0];
            assert_eq!(row.series_id, series_id);
            assert_eq!(row.source_market_id, market);
            assert_eq!(row.open_utc_ms, open_utc.to_string());
            assert_eq!(row.side.as_deref(), Some(side));
            assert_eq!(row.winning_side.as_deref(), Some("yes"));
            let cost: i64 = row.cost.as_deref().unwrap().parse().unwrap();
            assert_eq!(cost, 5 * price * 1_000_000, "{slug} paid its own ask");
            let net: i64 = row.settled_net.as_deref().unwrap().parse().unwrap();
            assert_eq!(net > 0, net_is_gain, "{slug} net {net}");
        }

        // The one tape holds both series, each frame naming only its own markets.
        let tape = open_recording(&recordings).unwrap();
        let info = tape.info(usize::MAX).unwrap();
        let frames: Vec<Frame> = tape.lines.frames().collect();
        assert_eq!(info.skipped_corrupt_lines, 0);
        for series in [<&MarketSeries>::default(), eth] {
            assert!(frames.iter().any(|f| f.series == series));
        }
        for frame in &frames {
            assert!(
                frame
                    .markets
                    .iter()
                    .all(|m| m.ticker.starts_with(frame.series.ticker))
            );
        }

        let replay = replay_path(&strats_dir, &settings_path, &recordings).unwrap();
        assert_eq!(replay.strategy_count, 2);
        for live in &live.strategies {
            let replayed = replay
                .strategies
                .iter()
                .find(|s| s.slug == live.slug)
                .unwrap();
            assert_eq!(replayed.error, None);
            assert_eq!(replayed.markets_seen, 1);
            assert_eq!(replayed.filled_contracts, 5);
            assert_eq!(
                (replayed.wins, replayed.losses),
                (live.wins, live.losses),
                "{}",
                live.slug
            );
            assert_eq!(replayed.settled_net_usd, live.settled_net_usd);
            assert_eq!(replayed.total_fees_usd, live.total_fees_usd);
            assert_eq!(replayed.ending_cash_usd, live.cash_usd);
        }

        // A tape without a strategy's series is an error for it, never the other series' prices.
        let btc_only: Vec<Frame> = frames
            .into_iter()
            .filter(|f| f.series == <&MarketSeries>::default())
            .collect();
        let settings: Value = serde_json::from_slice(&fs::read(&settings_path).unwrap()).unwrap();
        let eth_json = fs::read_to_string(strats_dir.join("eth.json")).unwrap();
        let (_, outcome) = replay_frames(
            "eth",
            "eth",
            "eth.json",
            &eth_json,
            &settings,
            btc_only.into_iter(),
        );
        assert!(
            outcome
                .report
                .error
                .as_deref()
                .unwrap()
                .contains("series_not_recorded")
        );
        assert!(outcome.markets.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_recorded_frame_names_any_series_but_the_default() {
        let eth = MarketSeries::find("KXETH15M").unwrap();
        let wire = |series| {
            serde_json::to_value(RecordedFrame::from_frame(&Frame {
                series,
                ..Default::default()
            }))
            .unwrap()
        };
        let read = |v: Value| {
            serde_json::from_value::<RecordedFrame>(v)
                .map_err(|e| e.to_string())
                .and_then(RecordedFrame::into_frame)
                .map(|f| f.series.ticker)
        };
        let btc = wire(Default::default());
        assert_eq!((&btc["v"], btc.get("series")), (&json!(1), None));
        assert_eq!(read(btc.clone()), Ok("KXBTC15M"));
        let named = wire(eth);
        assert_eq!(
            (&named["v"], &named["series"]),
            (&json!(2), &json!("KXETH15M"))
        );
        assert_eq!(read(named.clone()), Ok("KXETH15M"));
        // A frame that does not say plainly which series it holds is never read as BTC.
        let with = |mut frame: Value, key: &str, value: Value| {
            frame[key] = value;
            frame
        };
        for bad in [
            with(btc, "series", json!("KXETH15M")),
            with(named.clone(), "v", json!(1)),
            with(named.clone(), "series", Value::Null),
            with(named, "series", json!("KXDOGE15M")),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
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
