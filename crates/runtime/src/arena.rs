//! Strategy Arena: fan out one shared live market-data feed across N independent paper runs,
//! each with its own isolated SQLite workspace, virtual balance, daily limits, and scorecard.

use crate::{
    SourceFeed,
    paper::{self, Frame, NativePaper, Observe, Wanted},
    providers::{self, IntakeWake, PaperReader},
};
use metten_engine::{
    Engine, ValidatedStrategy,
    paper::{Control, DOLLAR, Failure, Request},
    sources as engine_sources, strategy,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Maximum queued frames per subscriber before that slow subscriber is fenced with a loss flag,
/// protecting the shared hub and faster peers from unbounded memory growth or head-of-line stalls.
pub const MAX_SUBSCRIBER_FRAMES: usize = 512;
const HUB_HEARTBEAT: Duration = Duration::from_millis(250);
const ARENA_STOP_FILE: &str = "stop-after-market";

/// Optional observer hook invoked once per non-deferred upstream frame (used by tick recording).
pub type FrameSink = Arc<dyn Fn(&Frame) + Send + Sync>;

struct Subscriber {
    id: usize,
    active: bool,
    queue: VecDeque<Frame>,
    overflowed: bool,
    wanted: Vec<Wanted>,
    wake: Arc<IntakeWake>,
}

struct HubState {
    next_id: usize,
    subscribers: Vec<Subscriber>,
    latest: Option<Frame>,
    reader: Option<Arc<PaperReader>>,
    frame_sink: Option<FrameSink>,
}

/// Fans out a single upstream `Observe` source to multiple independent paper runners.
pub struct FeedHub {
    upstream: Observe,
    read_streams: [bool; 6],
    state: Mutex<HubState>,
    hub_wake: Arc<IntakeWake>,
    stop: AtomicBool,
    pump: Mutex<Option<JoinHandle<()>>>,
}

impl FeedHub {
    pub fn start(upstream: Observe, read_streams: [bool; 6]) -> Arc<Self> {
        Self::start_with_sink(upstream, read_streams, None)
    }

    pub fn start_with_sink(
        upstream: Observe,
        read_streams: [bool; 6],
        frame_sink: Option<FrameSink>,
    ) -> Arc<Self> {
        let hub = Arc::new(Self {
            upstream,
            read_streams,
            state: Mutex::new(HubState {
                next_id: 1,
                subscribers: Vec::new(),
                latest: None,
                reader: None,
                frame_sink,
            }),
            hub_wake: Arc::new(IntakeWake::default()),
            stop: AtomicBool::new(false),
            pump: Mutex::new(None),
        });
        let worker_hub = hub.clone();
        let handle = thread::Builder::new()
            .name("metten-arena-hub".into())
            .spawn(move || worker_hub.pump_loop())
            .expect("failed to spawn arena feed hub");
        *hub.pump.lock().unwrap() = Some(handle);
        hub
    }

    pub fn set_frame_sink(&self, sink: Option<FrameSink>) {
        if let Ok(mut state) = self.state.lock() {
            state.frame_sink = sink;
        }
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        std::task::Wake::wake_by_ref(&self.hub_wake);
        if let Ok(state) = self.state.lock() {
            for sub in &state.subscribers {
                std::task::Wake::wake_by_ref(&sub.wake);
            }
        }
        if let Ok(mut pump) = self.pump.lock()
            && let Some(handle) = pump.take()
        {
            let _ = handle.join();
        }
    }

    /// Registers a new independent paper-run subscriber and returns its `Observe` callback.
    pub fn subscribe(self: &Arc<Self>) -> Observe {
        let id = {
            let mut state = self.state.lock().unwrap();
            let id = state.next_id;
            state.next_id += 1;
            state.subscribers.push(Subscriber {
                id,
                active: false,
                queue: VecDeque::new(),
                overflowed: false,
                wanted: Vec::new(),
                wake: Arc::new(IntakeWake::default()),
            });
            id
        };
        let hub = self.clone();
        Arc::new(move |wanted: Option<&[Wanted]>| hub.read_for(id, wanted))
    }

    fn read_for(&self, id: usize, wanted: Option<&[Wanted]>) -> Option<Frame> {
        // Peek (Go eligibility): return latest state snapshot without altering subscriber queues.
        if wanted.is_none() {
            let cached = self
                .state
                .lock()
                .ok()
                .and_then(|s| s.latest.as_ref().map(Frame::clone_state_snapshot));
            if cached.is_some() {
                return cached;
            }
            return (self.upstream)(None).map(|f| f.clone_state_snapshot());
        }
        let wanted = wanted.unwrap();
        let mut state = self.state.lock().ok()?;
        let latest_snapshot = state.latest.as_ref().map(Frame::clone_state_snapshot);
        let sub = state.subscribers.iter_mut().find(|s| s.id == id)?;
        let wanted_changed = sub.wanted.as_slice() != wanted;
        if wanted_changed {
            sub.wanted.clear();
            sub.wanted.extend_from_slice(wanted);
            std::task::Wake::wake_by_ref(&self.hub_wake);
        }
        let wake = sub.wake.clone();
        if !sub.active {
            sub.active = true;
            sub.queue.clear();
            sub.overflowed = false;
            if let Some(mut frame) = latest_snapshot {
                frame.wake = Some(wake);
                return Some(frame);
            }
            drop(state);
            let mut frame = (self.upstream)(None)?.clone_state_snapshot();
            frame.wake = Some(wake);
            return Some(frame);
        }
        if let Some(mut frame) = sub.queue.pop_front() {
            if sub.overflowed {
                frame.lost = [true; 6];
                sub.overflowed = false;
            }
            frame.wake = Some(wake.clone());
            if !sub.queue.is_empty() {
                std::task::Wake::wake_by_ref(&wake);
            }
            return Some(frame);
        }
        if sub.overflowed {
            sub.overflowed = false;
            if let Some(mut frame) = latest_snapshot {
                frame.lost = [true; 6];
                frame.wake = Some(wake);
                return Some(frame);
            }
        }
        latest_snapshot.map(|mut frame| {
            frame.wake = Some(wake);
            frame
        })
    }

    fn pump_loop(&self) {
        let mut wake: Option<Arc<IntakeWake>> = None;
        while !self.stop.load(Ordering::SeqCst) {
            let merged_wanted = self.collect_wanted();
            if let Some(frame) = (self.upstream)(Some(&merged_wanted)) {
                if let Some(ref w) = frame.wake {
                    wake = Some(w.clone());
                }
                if let Some(ref reader) = frame.reader {
                    reader.reads(self.read_streams);
                }
                let payload = frame.clone_payload();
                let sink = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(reader) = frame.reader {
                        state.reader = Some(reader);
                    }
                    if !payload.deferred {
                        state.latest = Some(payload.clone_payload());
                        for sub in &mut state.subscribers {
                            if !sub.active {
                                continue;
                            }
                            let has_events = !payload.changes.is_empty()
                                || !payload.confirmations.is_empty()
                                || !payload.metadata.is_empty()
                                || !payload.results.is_empty()
                                || payload.lost.iter().any(|&l| l);
                            if !has_events {
                                continue;
                            }
                            let is_quiet_confirm = payload.changes.is_empty()
                                && payload.metadata.is_empty()
                                && payload.results.is_empty()
                                && !payload.lost.iter().any(|&l| l);
                            let tail_is_quiet_confirm = sub.queue.back().is_some_and(|back| {
                                back.changes.is_empty()
                                    && back.metadata.is_empty()
                                    && back.results.is_empty()
                                    && !back.lost.iter().any(|&l| l)
                            });
                            if is_quiet_confirm && tail_is_quiet_confirm {
                                *sub.queue.back_mut().unwrap() = payload.clone_payload();
                            } else if sub.queue.len() >= MAX_SUBSCRIBER_FRAMES {
                                sub.queue.clear();
                                sub.overflowed = true;
                            } else {
                                sub.queue.push_back(payload.clone_payload());
                            }
                            std::task::Wake::wake_by_ref(&sub.wake);
                        }
                    }
                    state.frame_sink.clone()
                };
                if !payload.deferred
                    && let Some(sink) = sink
                {
                    sink(&payload);
                }
            }
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            match &wake {
                Some(w) => w.wait(HUB_HEARTBEAT),
                None => self.hub_wake.wait(Duration::from_millis(25)),
            }
        }
        if let Ok(mut state) = self.state.lock() {
            state.reader = None;
        }
    }

    fn collect_wanted(&self) -> Vec<Wanted> {
        let state = self.state.lock().unwrap();
        let mut merged = Vec::new();
        for sub in &state.subscribers {
            for item in &sub.wanted {
                if merged.len() >= 64 {
                    return merged;
                }
                if !merged.contains(item) {
                    merged.push(item.clone());
                }
            }
        }
        merged
    }
}

impl Drop for FeedHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        std::task::Wake::wake_by_ref(&self.hub_wake);
        if let Ok(mut pump) = self.pump.lock()
            && let Some(handle) = pump.take()
        {
            let _ = handle.join();
        }
    }
}

/// Exclusive advisory workspace lock preventing duplicate Arena processes on the same workspace.
pub struct WorkspaceLock {
    _file: File,
}

impl WorkspaceLock {
    pub fn acquire(workspace: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(workspace)
            .map_err(|e| format!("cannot create workspace {}: {e}", workspace.display()))?;
        let lock_path = workspace.join("arena.lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("cannot open workspace lock {}: {e}", lock_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                return Err(format!(
                    "another Metten arena instance already holds workspace {}",
                    workspace.display()
                ));
            }
        }
        Ok(Self { _file: file })
    }
}

#[derive(Clone, Debug)]
pub struct StrategyEntry {
    pub slug: String,
    pub name: String,
    pub path: PathBuf,
    pub sources: Vec<strategy::Source>,
    pub streams: [bool; 6],
}

fn sanitize_slug(stem: &str) -> String {
    let mut out = String::new();
    for ch in stem.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') {
            out.push('-');
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "strategy".into()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn streams_for_strategy(parsed: &ValidatedStrategy) -> (Vec<strategy::Source>, [bool; 6]) {
    let mut sources = vec![strategy::Source::Kalshi];
    let mut streams = [false; 6];
    // Execution book and metadata lifecycle are always required for observed paper runs.
    streams[engine_sources::Stream::Book as usize] = true;
    streams[engine_sources::Stream::Metadata as usize] = true;
    for req in parsed.source_requirements() {
        if !sources.contains(&req.source) {
            sources.push(req.source);
        }
        let stream = match (req.source, req.field.as_str()) {
            (strategy::Source::Kalshi, _) if req.instrument == "current_market" => {
                engine_sources::Stream::Metadata
            }
            (strategy::Source::Kalshi, "last_trade") => engine_sources::Stream::Trades,
            (strategy::Source::Kalshi, _) => engine_sources::Stream::Book,
            (strategy::Source::Brti, _) => engine_sources::Stream::Brti,
            (strategy::Source::Coinbase, _) => engine_sources::Stream::Coinbase,
            (strategy::Source::Kraken, _) => engine_sources::Stream::Kraken,
        };
        streams[stream as usize] = true;
    }
    (sources, streams)
}

/// Discovers and validates all `format: 2` strategy JSON files inside `dir`, skipping the settings
/// file and any non-strategy JSON helpers (such as `*-settings*.json` or `*-scenario*.json`).
pub fn discover_strategies(dir: &Path, settings_path: &Path) -> Result<Vec<StrategyEntry>, String> {
    let settings_canon = std::fs::canonicalize(settings_path).ok();
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| format!("cannot read strategies directory {}: {e}", dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .collect();
    paths.sort();

    let mut used_slugs = BTreeSet::new();
    let mut entries = Vec::new();
    for path in paths {
        if settings_canon
            .as_ref()
            .is_some_and(|s| std::fs::canonicalize(&path).ok().as_ref() == Some(s))
        {
            continue;
        }
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if file_name.contains("settings") || file_name.contains("scenario") {
            continue;
        }
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read strategy {}: {e}", path.display()))?;
        let parsed = ValidatedStrategy::parse(&text).map_err(|errors| {
            let first = errors
                .first()
                .map(|e| format!("{}: {} ({})", e.path, e.message, e.code))
                .unwrap_or_else(|| "invalid strategy".into());
            format!("strategy {} rejected: {first}", path.display())
        })?;
        let base_slug = sanitize_slug(
            path.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("strategy"),
        );
        let mut slug = base_slug.clone();
        let mut suffix = 2usize;
        while !used_slugs.insert(slug.clone()) {
            slug = format!("{base_slug}-{suffix}");
            suffix += 1;
        }
        let (sources, streams) = streams_for_strategy(&parsed);
        entries.push(StrategyEntry {
            slug,
            name: parsed.name().to_owned(),
            path,
            sources,
            streams,
        });
    }
    if entries.is_empty() {
        return Err(format!(
            "no valid strategy JSON files found in {}",
            dir.display()
        ));
    }
    Ok(entries)
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyScore {
    pub slug: String,
    pub name: String,
    pub strategy_file: String,
    pub mode: &'static str,
    pub control_state: String,
    pub cash_usd: String,
    pub starting_balance_usd: String,
    pub settled_net_usd: String,
    pub pending_holdings_usd: String,
    pub total_fees_usd: String,
    pub markets_seen: u64,
    pub markets_traded: u64,
    pub attempts: u64,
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
pub struct StrategyDocSummary {
    pub slug: String,
    pub name: String,
    pub sources: Vec<String>,
    pub explanation: String,
    pub json: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyHistoryResponse {
    pub slug: String,
    pub name: String,
    pub mode: &'static str,
    pub run: Option<metten_engine::paper::RunSummary>,
    pub markets: Vec<metten_engine::paper::MarketReceipt>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArenaScorecard {
    pub mode: &'static str,
    pub strategy_count: usize,
    pub strategies: Vec<StrategyScore>,
}

pub(crate) fn format_usd_1e8(raw: i64) -> String {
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

pub fn score_engine(
    entry: &StrategyEntry,
    engine: &Engine,
    error: Option<String>,
) -> (i64, StrategyScore) {
    let latest = engine.paper_latest().ok().flatten();
    let mut markets_seen = 0u64;
    let mut markets_traded = 0u64;
    let mut attempts = 0u64;
    let mut full_fills = 0u64;
    let mut partial_fills = 0u64;
    let mut zero_fills = 0u64;
    let mut filled_contracts = 0u64;
    let mut wins = 0u64;
    let mut losses = 0u64;
    let mut total_fees: i64 = 0;
    let mut settled_net_sum: i64 = 0;
    let mut skip_reasons: BTreeMap<String, u64> = BTreeMap::new();

    if let Some(ref run) = latest
        && let Ok(run_id) = run.run_id.parse::<i64>()
    {
        let mut cursor = None;
        while let Ok(page) = engine.paper_history(Some(run_id), cursor) {
            for row in &page.markets {
                markets_seen += 1;
                let row_attempts = row.attempt_count.parse::<u64>().unwrap_or(0);
                attempts = attempts.saturating_add(row_attempts);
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
            cursor = page.next_cursor.and_then(|c| c.parse::<i64>().ok());
            if cursor.is_none() {
                break;
            }
        }
    }

    let (control_state, cash, starting, pending) = match latest {
        Some(run) => (
            run.control_state,
            parse_i64(&run.cash),
            parse_i64(&run.starting_balance),
            run.daily_risk
                .map(|r| parse_i64(&r.pending_holdings))
                .unwrap_or(0),
        ),
        None => ("starting".into(), 0, 0, 0),
    };
    let decided = wins + losses;
    let win_rate_pct = (decided > 0).then(|| {
        let bps = (wins * 10_000) / decided;
        format!("{}.{:02}", bps / 100, bps % 100)
    });
    let score = StrategyScore {
        slug: entry.slug.clone(),
        name: entry.name.clone(),
        strategy_file: entry.path.display().to_string(),
        mode: "paper",
        control_state,
        cash_usd: format_usd_1e8(cash),
        starting_balance_usd: format_usd_1e8(starting),
        settled_net_usd: format_usd_1e8(settled_net_sum),
        pending_holdings_usd: format_usd_1e8(pending),
        total_fees_usd: format_usd_1e8(total_fees),
        markets_seen,
        markets_traded,
        attempts,
        full_fills,
        partial_fills,
        zero_fills,
        filled_contracts,
        wins,
        losses,
        win_rate_pct,
        skip_reasons,
        error,
    };
    (settled_net_sum, score)
}

/// Shared runtime handle for inspecting and controlling a live Strategy Arena (used by CLI and HTTP API).
pub struct ArenaControl {
    entries: Vec<StrategyEntry>,
    engines: Vec<Arc<Engine>>,
    errors: Mutex<Vec<Option<String>>>,
    stop_signal: Arc<AtomicBool>,
    source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
}

impl ArenaControl {
    /// Constructs an `ArenaControl` directly from prepared entries and engines (used by tests and
    /// standalone HTTP dashboard inspection).
    pub fn from_parts(
        entries: Vec<StrategyEntry>,
        engines: Vec<Arc<Engine>>,
        stop_signal: Arc<AtomicBool>,
        source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    ) -> Self {
        let count = entries.len();
        Self {
            entries,
            engines,
            errors: Mutex::new(vec![None; count]),
            stop_signal,
            source_snapshot,
        }
    }

    pub fn scorecard(&self) -> ArenaScorecard {
        let errors = self.errors.lock().unwrap();
        let mut ranked: Vec<(i64, StrategyScore)> = self
            .entries
            .iter()
            .zip(&self.engines)
            .enumerate()
            .map(|(idx, (entry, engine))| {
                score_engine(entry, engine, errors.get(idx).cloned().flatten())
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.slug.cmp(&b.1.slug)));
        ArenaScorecard {
            mode: "paper",
            strategy_count: ranked.len(),
            strategies: ranked.into_iter().map(|(_, s)| s).collect(),
        }
    }

    pub fn pause_all(&self) {
        for engine in &self.engines {
            if let Ok(Some(run)) = engine.paper_latest()
                && let Ok(run_id) = run.run_id.parse::<i64>()
            {
                let _ = engine.fence_paper_control(run_id, Control::Pause);
                let _ = engine.paper_control(run_id, Control::Pause);
            }
        }
    }

    pub fn stop_all(&self) {
        self.stop_signal.store(true, Ordering::SeqCst);
        for engine in &self.engines {
            if let Ok(Some(run)) = engine.paper_latest()
                && let Ok(run_id) = run.run_id.parse::<i64>()
            {
                let _ = engine.fence_paper_control(run_id, Control::StopAfterMarket);
            }
        }
    }

    pub fn source_snapshot(&self) -> Value {
        self.source_snapshot
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(|| serde_json::json!({ "sources": [] }))
    }

    pub fn set_error(&self, idx: usize, err: String) {
        if let Ok(mut errors) = self.errors.lock()
            && let Some(slot) = errors.get_mut(idx)
        {
            *slot = Some(err);
        }
    }

    pub fn strategies_catalog(&self) -> Vec<StrategyDocSummary> {
        self.entries
            .iter()
            .filter_map(|entry| {
                let json = std::fs::read_to_string(&entry.path).ok()?;
                let parsed = ValidatedStrategy::parse(&json).ok()?;
                let sources = parsed
                    .source_requirements()
                    .iter()
                    .map(|r| format!("{:?}.{}.{}", r.source, r.instrument, r.field))
                    .collect();
                Some(StrategyDocSummary {
                    slug: entry.slug.clone(),
                    name: entry.name.clone(),
                    sources,
                    explanation: parsed.explanation().to_owned(),
                    json,
                })
            })
            .collect()
    }

    pub fn strategy_history(
        &self,
        slug: &str,
        before: Option<i64>,
    ) -> Result<Option<StrategyHistoryResponse>, String> {
        let Some((entry, engine)) = self
            .entries
            .iter()
            .zip(&self.engines)
            .find(|(e, _)| e.slug == slug)
        else {
            return Ok(None);
        };
        let run = engine
            .paper_latest()
            .map_err(|e| format!("failed to read strategy run: {}", e.code))?;
        let (markets, next_cursor) = if let Some(ref latest) = run
            && let Ok(run_id) = latest.run_id.parse::<i64>()
        {
            let page = engine
                .paper_history(Some(run_id), before)
                .map_err(|e| format!("failed to read strategy history: {}", e.code))?;
            (page.markets, page.next_cursor)
        } else {
            (Vec::new(), None)
        };
        Ok(Some(StrategyHistoryResponse {
            slug: entry.slug.clone(),
            name: entry.name.clone(),
            mode: "paper",
            run,
            markets,
            next_cursor,
        }))
    }
}

/// Runs multiple validated strategies in parallel on ONE shared `Observe` feed (used by both live
/// `SourceFeed` containers and controlled multi-strategy arena tests).
#[allow(clippy::too_many_arguments)]
pub fn run_arena_with_feed(
    workspace: &Path,
    entries: Vec<StrategyEntry>,
    settings_path: &Path,
    upstream: Observe,
    stop_signal: Arc<AtomicBool>,
    frame_sink: Option<FrameSink>,
    access_refused: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    on_ready: Option<Box<dyn FnOnce(Arc<ArenaControl>) + Send>>,
) -> Result<ArenaScorecard, String> {
    let _lock = WorkspaceLock::acquire(workspace)?;
    let stop_file = workspace.join(ARENA_STOP_FILE);
    if let Err(e) = std::fs::remove_file(&stop_file)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("cannot remove {}: {e}", stop_file.display()));
    }

    let mut union_streams = [false; 6];
    for entry in &entries {
        for i in 0..6 {
            union_streams[i] |= entry.streams[i];
        }
    }

    // Open each strategy's isolated SQLite workspace up front so any storage failure aborts cleanly.
    let mut engines = Vec::with_capacity(entries.len());
    let mut workspaces = Vec::with_capacity(entries.len());
    for entry in &entries {
        let dir = workspace.join("arena").join(&entry.slug);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create arena folder {}: {e}", dir.display()))?;
        let engine = Arc::new(Engine::open(dir.join("session.sqlite"))?);
        engines.push(engine);
        workspaces.push(dir);
    }

    let control = Arc::new(ArenaControl {
        entries: entries.clone(),
        engines: engines.clone(),
        errors: Mutex::new(vec![None; entries.len()]),
        stop_signal: stop_signal.clone(),
        source_snapshot,
    });
    if let Some(callback) = on_ready {
        callback(control.clone());
    }

    let hub = FeedHub::start_with_sink(upstream, union_streams, frame_sink);

    // Watch the root stop file so `touch <workspace>/stop-after-market` stops all arena runners.
    let watcher_stop = stop_signal.clone();
    let watcher_done = Arc::new(AtomicBool::new(false));
    let watcher_done_flag = watcher_done.clone();
    let root_stop_file = stop_file.clone();
    let watcher = thread::Builder::new()
        .name("metten-arena-stop-watch".into())
        .spawn(move || {
            while !watcher_done_flag.load(Ordering::SeqCst) {
                if root_stop_file.exists() {
                    watcher_stop.store(true, Ordering::SeqCst);
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
        })
        .expect("failed to spawn arena stop watcher");

    let mut handles = Vec::with_capacity(entries.len());
    for (idx, ((entry, engine), strategy_workspace)) in entries
        .iter()
        .cloned()
        .zip(engines.iter().cloned())
        .zip(workspaces)
        .enumerate()
    {
        let observe = hub.subscribe();
        let settings = settings_path.to_path_buf();
        let stop = stop_signal.clone();
        let refused = access_refused.clone();
        let control_ref = control.clone();
        let handle = thread::Builder::new()
            .name(format!("metten-arena-{}", entry.slug))
            .spawn(move || {
                let mut native = NativePaper::default();
                native.observe = Some(observe);
                let paper_state = Mutex::new(native);
                let engine_res = Ok(engine.clone());
                let files = [entry.path.clone(), settings];
                let outcome = paper::paper_run_with_stop(
                    &strategy_workspace,
                    &engine_res,
                    &files,
                    &stop,
                    &mut |_source| Ok(()),
                    &|| refused(),
                    &mut |mut req| {
                        if matches!(&req, Request::Resume { .. }) {
                            paper::admit_resume(&engine, &mut req);
                        }
                        if let Request::Pause { run_id } | Request::StopAfterMarket { run_id } =
                            &req
                        {
                            engine.fence_paper_control(
                                *run_id,
                                if matches!(&req, Request::Pause { .. }) {
                                    Control::Pause
                                } else {
                                    Control::StopAfterMarket
                                },
                            )?;
                        }
                        let mut owner = paper_state
                            .lock()
                            .map_err(|_| Failure::new("unconfirmed"))?;
                        paper::dispatch(engine.clone(), &mut owner, req)
                    },
                );
                let _ = paper::NativePaper::stop_owner(
                    &paper_state,
                    Instant::now() + providers::SHUTDOWN,
                );
                let _ = engine.stop_and_save();
                if let Err(err) = outcome {
                    control_ref.set_error(idx, err);
                }
            })
            .map_err(|e| format!("cannot spawn runner for {}: {e}", entry.slug))?;
        handles.push(handle);
    }

    for handle in handles {
        let _ = handle.join();
    }
    watcher_done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    hub.stop();

    let scorecard = control.scorecard();
    let scorecard_path = workspace.join("arena-scorecard.json");
    if let Ok(json) = serde_json::to_string_pretty(&scorecard) {
        let _ = std::fs::write(scorecard_path, json);
    }
    Ok(scorecard)
}

/// Runs a live observed Strategy Arena using a single shared `SourceFeed` connection.
pub fn run_live_arena(
    workspace: &Path,
    strategies_dir: &Path,
    settings_path: &Path,
    feed: &SourceFeed,
    stop_signal: Arc<AtomicBool>,
    frame_sink: Option<FrameSink>,
    on_ready: Option<Box<dyn FnOnce(Arc<ArenaControl>) + Send>>,
) -> Result<ArenaScorecard, String> {
    let entries = discover_strategies(strategies_dir, settings_path)?;
    let mut required_sources = Vec::new();
    for entry in &entries {
        for source in &entry.sources {
            if !required_sources.contains(source) {
                required_sources.push(*source);
            }
        }
    }
    for source in required_sources {
        feed.connect_source(source)?;
    }
    let upstream = feed.observe();
    let refused = feed.access_refused_fn();
    let snapshot_fn = feed.snapshot_fn();
    run_arena_with_feed(
        workspace,
        entries,
        settings_path,
        upstream,
        stop_signal,
        frame_sink,
        refused,
        Some(snapshot_fn),
        on_ready,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paper::{FrameMarket, FrameValue};
    use metten_engine::strategy::{Decimal, Side, Source};
    use std::sync::atomic::AtomicUsize;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metten-arena-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn strategy_with_cap(name: &str, cap_cents: u32) -> String {
        format!(
            r#"{{
  "format": 2,
  "name": "{name}",
  "inputs": [
    {{
      "id": "yes_ask",
      "source": "kalshi",
      "instrument": "current_contract",
      "field": "buyable_ask",
      "unit": "contract_cents",
      "side": "yes"
    }}
  ],
  "purchase_options": [
    {{
      "id": "buy",
      "during": {{ "start_seconds": 0, "end_seconds": 900 }},
      "side": {{ "type": "fixed", "side": "yes" }},
      "when": {{
        "type": "compare",
        "left": {{ "reference": "yes_ask" }},
        "comparison": "at_most",
        "right": {{ "value": "{cap_cents}", "unit": "contract_cents" }}
      }}
    }}
  ]
}}"#
        )
    }

    #[test]
    fn feed_hub_fans_out_one_upstream_stream_and_merges_wanted_tickers() {
        let merged_seen = Arc::new(Mutex::new(Vec::<Vec<Wanted>>::new()));
        let merged_seen_ref = merged_seen.clone();
        let tick = Arc::new(AtomicUsize::new(0));
        let tick_ref = tick.clone();
        let upstream: Observe = Arc::new(move |wanted| {
            if let Some(w) = wanted
                && !w.is_empty()
            {
                merged_seen_ref.lock().unwrap().push(w.to_vec());
            }
            let n = tick_ref.fetch_add(1, Ordering::SeqCst) as i64;
            let now = 1_798_000_000_000 + n * 100;
            Some(Frame {
                read_utc: now,
                now_utc: now,
                open: [true, false, false, false],
                heard_utc: [Some(now), None, None, None, None, Some(now)],
                changes: vec![(
                    now,
                    0,
                    vec![FrameValue {
                        source: Source::Kalshi,
                        field: "buyable_ask",
                        side: Some(Side::Yes),
                        market: Some("KXBTC15M-TEST".into()),
                        value: Some(Decimal::parse("35").unwrap()),
                        quantity: Some(Decimal::parse("50").unwrap()),
                        identity: format!("1:{n}"),
                    }],
                )],
                ..Default::default()
            })
        });

        let hub = FeedHub::start(upstream, [true, false, false, false, false, true]);
        let sub1 = hub.subscribe();
        let sub2 = hub.subscribe();
        let sub3 = hub.subscribe();

        // Activate subscribers with distinct wanted settlement tickers.
        let w1 = vec![("MKT-1".to_string(), 1000)];
        let w2 = vec![("MKT-2".to_string(), 2000)];
        let w3 = vec![("MKT-1".to_string(), 1000), ("MKT-3".to_string(), 3000)];
        assert!(sub1(Some(&w1)).is_some());
        assert!(sub2(Some(&w2)).is_some());
        assert!(sub3(Some(&w3)).is_some());

        // Wait until all 3 subscribers receive changes AND the hub has polled with all 3 wanted.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut received = [false; 3];
        let mut saw_merged = false;
        while Instant::now() < deadline && (!received.iter().all(|&r| r) || !saw_merged) {
            for (i, (sub, w)) in [(&sub1, &w1), (&sub2, &w2), (&sub3, &w3)]
                .into_iter()
                .enumerate()
            {
                if let Some(frame) = sub(Some(w))
                    && !frame.changes.is_empty()
                {
                    received[i] = true;
                }
            }
            saw_merged = merged_seen.lock().unwrap().iter().any(|list| {
                list.contains(&("MKT-1".into(), 1000))
                    && list.contains(&("MKT-2".into(), 2000))
                    && list.contains(&("MKT-3".into(), 3000))
                    && list.len() == 3
            });
            thread::sleep(Duration::from_millis(10));
        }
        hub.stop();
        assert!(
            received.iter().all(|&r| r),
            "all subscribers should receive fanned-out changes"
        );
        assert!(
            saw_merged,
            "hub must deduplicate and merge wanted tickers across subscribers"
        );
    }

    #[test]
    fn slow_subscriber_overflow_fences_only_itself_without_blocking_fast_peers() {
        let counter = Arc::new(AtomicUsize::new(0));
        let counter_ref = counter.clone();
        let wake = Arc::new(IntakeWake::default());
        let wake_ref = wake.clone();
        let upstream: Observe = Arc::new(move |_| {
            let n = counter_ref.fetch_add(1, Ordering::SeqCst) as i64;
            if n > 0 {
                thread::sleep(Duration::from_micros(500));
            }
            let now = 1_798_000_000_000 + n;
            std::task::Wake::wake_by_ref(&wake_ref);
            Some(Frame {
                read_utc: now,
                now_utc: now,
                open: [true, false, false, false],
                heard_utc: [Some(now), None, None, None, None, Some(now)],
                changes: vec![(
                    now,
                    0,
                    vec![FrameValue {
                        source: Source::Kalshi,
                        field: "buyable_ask",
                        side: Some(Side::Yes),
                        market: Some("KXBTC15M-OVF".into()),
                        value: Some(Decimal::parse("40").unwrap()),
                        quantity: Some(Decimal::parse("10").unwrap()),
                        identity: format!("1:{n}"),
                    }],
                )],
                confirmations: vec![(now, 0)],
                wake: Some(wake_ref.clone()),
                ..Default::default()
            })
        });
        let hub = FeedHub::start(upstream, [true; 6]);
        let slow = hub.subscribe();
        let fast = hub.subscribe();
        assert!(slow(Some(&[])).is_some());
        assert!(fast(Some(&[])).is_some());

        // Actively drain fast while neglecting slow past MAX_SUBSCRIBER_FRAMES.
        let mut fast_frames = 0usize;
        let mut fast_lost = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && fast_frames < MAX_SUBSCRIBER_FRAMES + 40 {
            if let Some(frame) = fast(Some(&[]))
                && !frame.confirmations.is_empty()
            {
                fast_frames += 1;
                if frame.lost.iter().any(|&l| l) {
                    fast_lost = true;
                }
            }
            thread::yield_now();
        }
        // Slow subscriber must report lost on its next read, while fast suffered zero loss.
        let slow_frame = slow(Some(&[])).unwrap();
        hub.stop();
        assert!(
            fast_frames >= MAX_SUBSCRIBER_FRAMES + 40,
            "expected fast peer to receive > {MAX_SUBSCRIBER_FRAMES} frames, got {fast_frames}"
        );
        assert!(
            !fast_lost,
            "fast peer must never inherit slow peer overflow"
        );
        assert!(
            slow_frame.lost.iter().any(|&l| l),
            "slow peer must observe overflow as a feed loss"
        );
    }

    #[test]
    fn arena_runs_multiple_strategies_in_parallel_with_isolated_accounting_and_preserves_history() {
        let ws = temp_workspace("parallel");
        let strategies_dir = ws.join("strategies");
        std::fs::create_dir_all(&strategies_dir).unwrap();
        std::fs::write(
            strategies_dir.join("01-buys.json"),
            strategy_with_cap("Buys at 40c", 40),
        )
        .unwrap();
        std::fs::write(
            strategies_dir.join("02-skips.json"),
            strategy_with_cap("Only buys at 20c", 20),
        )
        .unwrap();
        let settings_path = ws.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"quantity":"2","minimum_price":"1","maximum_price":"99","starting_balance":"100","maximum_loss":"25","profit_target":null,"resume_next_day":false}"#,
        )
        .unwrap();

        let entries = discover_strategies(&strategies_dir, &settings_path).unwrap();
        assert_eq!(entries.len(), 2);

        // Shared scripted observed timeline driven by ONE upstream callback.
        let run_once = |workspace: &Path| {
            let stop_signal = Arc::new(AtomicBool::new(false));
            let base_utc = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64;
            let open_utc = base_utc + 2_000;
            let close_utc = open_utc + 900_000;
            let m0 = FrameMarket {
                ticker: "KXBTC15M-ARENA0".into(),
                contract: "KXBTC15M-ARENA0".into(),
                open_utc,
                verified: true,
                opening: Some(Decimal::parse("90000").unwrap()),
            };
            let seed_yes = FrameValue {
                source: Source::Kalshi,
                field: "buyable_ask",
                side: Some(Side::Yes),
                market: Some("KXBTC15M-ARENA0".into()),
                value: Some(Decimal::parse("55").unwrap()),
                quantity: Some(Decimal::parse("100").unwrap()),
                identity: "1:0".into(),
            };
            let seed_no = FrameValue {
                source: Source::Kalshi,
                field: "buyable_ask",
                side: Some(Side::No),
                market: Some("KXBTC15M-ARENA0".into()),
                value: Some(Decimal::parse("45").unwrap()),
                quantity: Some(Decimal::parse("100").unwrap()),
                identity: "1:0".into(),
            };
            let started = Instant::now();
            let sent_buy = Arc::new(AtomicBool::new(false));
            let sent_buy_ref = sent_buy.clone();
            let upstream: Observe = Arc::new(move |wanted| {
                let elapsed = started.elapsed().as_millis() as i64;
                let (now, read_utc, changes, confirmations, results) = if elapsed < 350 {
                    // Initial Go phase: fresh wall clock + seeded prices, before open_utc.
                    let now = base_utc + elapsed;
                    (now, now + 10, vec![], vec![(now, 0), (now, 5)], vec![])
                } else if !sent_buy_ref.swap(true, Ordering::SeqCst) {
                    // Market opens and YES ask drops to 35c: Strategy 1 (<=40c) buys, Strategy 2 (<=20c) skips!
                    let t = open_utc + 500;
                    (
                        t,
                        t + 10,
                        vec![(
                            t,
                            0,
                            vec![
                                FrameValue {
                                    source: Source::Kalshi,
                                    field: "buyable_ask",
                                    side: Some(Side::Yes),
                                    market: Some("KXBTC15M-ARENA0".into()),
                                    value: Some(Decimal::parse("35").unwrap()),
                                    quantity: Some(Decimal::parse("100").unwrap()),
                                    identity: "1:1".into(),
                                },
                                FrameValue {
                                    source: Source::Kalshi,
                                    field: "buyable_ask",
                                    side: Some(Side::No),
                                    market: Some("KXBTC15M-ARENA0".into()),
                                    value: Some(Decimal::parse("65").unwrap()),
                                    quantity: Some(Decimal::parse("100").unwrap()),
                                    identity: "1:1".into(),
                                },
                            ],
                        )],
                        vec![(open_utc, 0), (open_utc, 5), (t, 0), (t, 5)],
                        vec![],
                    )
                } else if elapsed < 900 {
                    let t = open_utc + 1_000 + elapsed;
                    (t, t + 10, vec![], vec![(t, 0), (t, 5)], vec![])
                } else if elapsed < 1_300 {
                    // Cross market close so the engine closes the market and lists it in `paper_unsettled`.
                    let t = close_utc + 500 + (elapsed - 900);
                    (t, t + 10, vec![], vec![(t, 0), (t, 5)], vec![])
                } else {
                    // Deliver YES settlement while the observed loop is still running.
                    let t = close_utc + 2_000 + (elapsed - 1_300);
                    let res = if wanted.is_some() {
                        vec![(
                            "KXBTC15M-ARENA0".into(),
                            Side::Yes,
                            close_utc,
                            close_utc + 1_500,
                        )]
                    } else {
                        vec![]
                    };
                    (t, t + 10, vec![], vec![(t, 0), (t, 5)], res)
                };
                Some(Frame {
                    read_utc,
                    now_utc: now,
                    open: [true, false, false, false],
                    heard_utc: [Some(now), None, None, None, None, Some(now)],
                    markets: vec![m0.clone()],
                    seeds: vec![(now, 0, vec![seed_yes.clone(), seed_no.clone()])],
                    changes,
                    confirmations,
                    results,
                    ..Default::default()
                })
            });
            // Stop cleanly through ArenaControl as soon as the buyer settles its win.
            let stopper: Box<dyn FnOnce(Arc<ArenaControl>) + Send> = Box::new(move |control| {
                thread::spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < deadline {
                        let card = control.scorecard();
                        let buyer_settled = card
                            .strategies
                            .iter()
                            .any(|s| s.slug == "01-buys" && s.wins == 1);
                        let skipper_closed = card
                            .strategies
                            .iter()
                            .any(|s| s.slug == "02-skips" && s.markets_seen == 1);
                        if buyer_settled && skipper_closed {
                            control.stop_all();
                            return;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                    control.stop_all();
                });
            });
            run_arena_with_feed(
                workspace,
                entries.clone(),
                &settings_path,
                upstream,
                stop_signal,
                None,
                Arc::new(|| None),
                None,
                Some(stopper),
            )
            .unwrap()
        };

        let card1 = run_once(&ws);
        assert_eq!(card1.strategy_count, 2);
        let buyer = card1
            .strategies
            .iter()
            .find(|s| s.slug == "01-buys")
            .unwrap();
        let skipper = card1
            .strategies
            .iter()
            .find(|s| s.slug == "02-skips")
            .unwrap();
        assert_eq!(
            buyer.markets_traded, 1,
            "buyer must fill 1 market: {buyer:?}"
        );
        assert_eq!(buyer.filled_contracts, 2);
        assert_eq!(buyer.wins, 1);
        assert_eq!(
            skipper.markets_traded, 0,
            "skipper must not trade: {skipper:?}"
        );
        assert_eq!(skipper.cash_usd, "100.00");
        // Leaderboard sorts highest settled_net first.
        assert_eq!(card1.strategies[0].slug, "01-buys");

        // Fresh second run on the same workspace keeps run 1's SQLite history while starting fresh cash.
        let card2 = run_once(&ws);
        assert_eq!(card2.strategy_count, 2);
        let buyer_db = ws.join("arena/01-buys/session.sqlite");
        let eng = Engine::open(&buyer_db).unwrap();
        let latest = eng.paper_latest().unwrap().unwrap();
        assert_eq!(
            latest.run_id, "2",
            "second arena test must create a fresh run without wiping run 1"
        );
        let run1_history = eng.paper_history(Some(1), None).unwrap();
        assert_eq!(
            run1_history.markets.len(),
            1,
            "run 1's market history must remain intact in SQLite"
        );
        drop(eng);
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn workspace_lock_rejects_duplicate_arena_instance() {
        let ws = temp_workspace("lock");
        let _first = WorkspaceLock::acquire(&ws).unwrap();
        let second = WorkspaceLock::acquire(&ws);
        assert!(second.is_err());
        let _ = std::fs::remove_dir_all(&ws);
    }
}
