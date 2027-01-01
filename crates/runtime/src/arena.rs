//! Strategy Arena: fan out one shared live market-data feed across N independent paper runs,
//! each with its own isolated SQLite workspace, virtual balance, daily limits, and scorecard.

use crate::{
    SourceFeed,
    backup::{sync_dir, write_synced},
    ledger,
    paper::{self, Frame, NativePaper, Observe, Wanted},
    providers::{self, IntakeWake, PaperReader},
};
use metten_engine::{
    Engine, ValidatedStrategy,
    paper::{Control, Failure, MarketReceipt, RunSummary},
    strategy::{self, MarketSeries},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{File, OpenOptions},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub use crate::ledger::{StrategyDocSummary, StrategyEntry};

/// Maximum queued frames per subscriber before that slow subscriber is fenced with a loss flag,
/// protecting the shared hub and faster peers from unbounded memory growth or head-of-line stalls.
pub const MAX_SUBSCRIBER_FRAMES: usize = 512;
const HUB_HEARTBEAT: Duration = Duration::from_millis(250);
/// Present while the operator's Pause All is in force.
const ARENA_PAUSE_FILE: &str = "arena-paused";

/// Optional observer hook invoked once per non-deferred upstream frame (used by tick recording).
pub type FrameSink = Arc<dyn Fn(&Arc<Frame>) + Send + Sync>;

struct Subscriber {
    id: usize,
    active: bool,
    /// Frames are shared with the other subscribers and the recorder until one is read.
    queue: VecDeque<Arc<Frame>>,
    overflowed: bool,
    wanted: Vec<Wanted>,
    wake: Arc<IntakeWake>,
}

struct HubState {
    next_id: usize,
    subscribers: Vec<Subscriber>,
    latest: Option<Arc<Frame>>,
    reader: Option<Arc<PaperReader>>,
    frame_sink: Option<FrameSink>,
    /// Closed markets observed while recording (`(ticker, close_utc_ms)`) so `read_one_result`
    /// fetches final outcomes for EVERY market on the tape, not just markets traded by active
    /// strategies.
    recording_wanted: VecDeque<Wanted>,
}

/// Fans out a single upstream `Observe` source to multiple independent paper runners.
pub struct FeedHub {
    upstream: Observe,
    /// What the strategies read; with a frame sink the hub reads every stream.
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
                recording_wanted: VecDeque::new(),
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
                .and_then(|s| s.latest.as_ref().map(|f| f.clone_state_snapshot()));
            if cached.is_some() {
                return cached;
            }
            return (self.upstream)(None).map(|f| f.clone_state_snapshot());
        }
        let wanted = wanted.unwrap();
        let mut state = self.state.lock().ok()?;
        let latest = state.latest.clone();
        let snapshot = || latest.as_ref().map(|f| f.clone_state_snapshot());
        let sub = state.subscribers.iter_mut().find(|s| s.id == id)?;
        let wanted_changed = sub.wanted.as_slice() != wanted;
        if wanted_changed {
            sub.wanted.clear();
            sub.wanted.extend_from_slice(wanted);
            std::task::Wake::wake_by_ref(&self.hub_wake);
        }
        // The runner subscribes and reads first; then its playback thread waits. Waking the thread
        // that subscribed left each new price to that thread's 250 ms heartbeat.
        if !sub.wake.wakes_caller() {
            sub.wake = Arc::new(IntakeWake::default());
        }
        let wake = sub.wake.clone();
        if !sub.active {
            sub.active = true;
            sub.queue.clear();
            sub.overflowed = false;
            if let Some(mut frame) = snapshot() {
                frame.wake = Some(wake);
                return Some(frame);
            }
            drop(state);
            let mut frame = (self.upstream)(None)?.clone_state_snapshot();
            frame.wake = Some(wake);
            return Some(frame);
        }
        if let Some(frame) = sub.queue.pop_front() {
            let overflowed = std::mem::take(&mut sub.overflowed);
            if !sub.queue.is_empty() {
                std::task::Wake::wake_by_ref(&wake);
            }
            drop(state);
            let mut frame = frame.clone_payload();
            if overflowed {
                frame.lost = [true; 6];
            }
            frame.wake = Some(wake);
            return Some(frame);
        }
        if sub.overflowed {
            sub.overflowed = false;
            if let Some(mut frame) = snapshot() {
                frame.lost = [true; 6];
                frame.wake = Some(wake);
                return Some(frame);
            }
        }
        snapshot().map(|mut frame| {
            frame.wake = Some(wake);
            frame
        })
    }

    fn pump_loop(&self) {
        let mut wake: Option<Arc<IntakeWake>> = None;
        while !self.stop.load(Ordering::SeqCst) {
            let merged_wanted = self.collect_wanted();
            if let Some(mut frame) = (self.upstream)(Some(&merged_wanted)) {
                if let Some(w) = frame.wake.take() {
                    wake = Some(w);
                }
                // The payload carries no claim on the source owner's memory or subscription.
                let (reader, charge) = (frame.reader.take(), frame.charge.take());
                let payload = Arc::new(frame);
                let sink = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(reader) = reader {
                        reader.shared(self.read_streams, state.frame_sink.is_some());
                        state.reader = Some(reader);
                    }
                    if !payload.deferred {
                        if state.frame_sink.is_some() {
                            const MARKET_DURATION_MS: i64 = 900_000;
                            for m in payload
                                .markets
                                .iter()
                                .chain(payload.metadata.iter().map(|(_, m)| m))
                            {
                                let close_utc = m.open_utc.saturating_add(MARKET_DURATION_MS);
                                if payload.now_utc >= close_utc {
                                    let key = (m.ticker.clone(), close_utc);
                                    let already_settled = payload
                                        .results
                                        .iter()
                                        .any(|(t, _, c, _)| t == &key.0 && *c == key.1);
                                    if !already_settled && !state.recording_wanted.contains(&key) {
                                        if state.recording_wanted.len() >= 64 {
                                            state.recording_wanted.pop_front();
                                        }
                                        state.recording_wanted.push_back(key);
                                    }
                                }
                            }
                            if !payload.results.is_empty() {
                                state.recording_wanted.retain(|(t, c)| {
                                    !payload
                                        .results
                                        .iter()
                                        .any(|(rt, _, rc, _)| rt == t && rc == c)
                                });
                            }
                        }
                        state.latest = Some(payload.clone());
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
                                *sub.queue.back_mut().unwrap() = payload.clone();
                            } else if sub.queue.len() >= MAX_SUBSCRIBER_FRAMES {
                                sub.queue.clear();
                                sub.overflowed = true;
                            } else {
                                sub.queue.push_back(payload.clone());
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
                drop(charge);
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
        for item in &state.recording_wanted {
            if merged.len() >= 64 {
                return merged;
            }
            if !merged.contains(item) {
                merged.push(item.clone());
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
        let lock = Self::acquire_for_restore(workspace)?;
        if workspace.join(crate::backup::RESTORE_INCOMPLETE).exists() {
            return Err(format!(
                "a restore into workspace {} did not finish; run `metten restore` again before starting",
                workspace.display()
            ));
        }
        Ok(lock)
    }

    /// `acquire`, but allowed where an interrupted restore must be completed.
    pub(crate) fn acquire_for_restore(workspace: &Path) -> Result<Self, String> {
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

/// Discovers and validates all `format: 2` strategy JSON files inside `dir`, skipping the settings
/// file and any non-strategy JSON helpers (such as `*-settings*.json` or `*-scenario*.json`).
/// Invalid strategy files are logged and skipped instead of aborting valid strategies in the
/// folder; returns `Err` only if zero valid strategies are found.
/// A valid strategy whose series cannot run yet is skipped the same way.
pub fn discover_strategies(dir: &Path, settings_path: &Path) -> Result<Vec<StrategyEntry>, String> {
    let (mut entries, mut warnings) =
        ledger::discover_strategies_with_warnings(dir, Some(settings_path))?;
    entries.retain(|entry| {
        let refusal = entry.series.run_refusal();
        warnings.extend(refusal.map(|why| format!("skipped {}: {why}", entry.path.display())));
        refusal.is_none()
    });
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }
    if entries.is_empty() {
        return Err(format!(
            "no strategy in {} can run ({})",
            dir.display(),
            warnings.join("; ")
        ));
    }
    Ok(entries)
}

/// Each series the entries trade, once.
fn series_of(entries: &[StrategyEntry]) -> Vec<&'static MarketSeries> {
    let mut all: Vec<&'static MarketSeries> = Vec::new();
    for entry in entries {
        if !all.contains(&entry.series) {
            all.push(entry.series);
        }
    }
    all
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyScore {
    pub slug: String,
    pub name: String,
    pub strategy_file: String,
    pub mode: &'static str,
    /// The run every figure here belongs to; the page reads past runs again when it changes.
    pub run_id: Option<String>,
    pub control_state: String,
    pub cash_usd: String,
    pub starting_balance_usd: String,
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

#[derive(Clone, Debug, Serialize)]
pub struct StrategyHistoryResponse {
    pub slug: String,
    pub name: String,
    pub mode: &'static str,
    pub run: Option<RunSummary>,
    pub markets: Vec<MarketReceipt>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ArenaScorecard {
    pub mode: &'static str,
    pub strategy_count: usize,
    pub strategies: Vec<StrategyScore>,
}

impl ArenaScorecard {
    /// Whether the arena ends with an error: some strategy failed, and none came to a clean end.
    /// One that left a holding open does not hide another's failure.
    pub fn failed(&self) -> bool {
        self.strategies.iter().any(|s| s.error.is_some())
            && self
                .strategies
                .iter()
                .all(|s| s.error.is_some() || s.unsettled_markets > 0)
    }
}

pub fn score_from_parts(
    entry: &StrategyEntry,
    run: Option<&RunSummary>,
    rows: &[MarketReceipt],
    error: Option<String>,
) -> (i64, StrategyScore) {
    let m = ledger::score_markets(run, rows);
    let score = StrategyScore {
        slug: entry.slug.clone(),
        name: entry.name.clone(),
        strategy_file: entry.path.display().to_string(),
        mode: "paper",
        run_id: run.map(|run| run.run_id.clone()),
        control_state: m.control_state,
        cash_usd: ledger::format_usd_1e8(m.cash),
        starting_balance_usd: ledger::format_usd_1e8(m.starting_balance),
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
        error,
    };
    (m.settled_net_sum, score)
}

pub fn score_engine(
    entry: &StrategyEntry,
    engine: &Engine,
    mut error: Option<String>,
) -> (i64, StrategyScore) {
    let latest = match engine.paper_latest() {
        Ok(run) => run,
        Err(e) => {
            error.get_or_insert_with(|| format!("failed to read run state: {}", e.code));
            None
        }
    };
    let rows = if let Some(ref run) = latest
        && let Ok(run_id) = run.run_id.parse::<i64>()
    {
        match ledger::collect_engine_markets(engine, run_id) {
            Ok(rows) => rows,
            Err(err) => {
                error.get_or_insert(err);
                Vec::new()
            }
        }
    } else {
        Vec::new()
    };
    score_from_parts(entry, latest.as_ref(), &rows, error)
}

/// Shared runtime handle for inspecting and controlling a live Strategy Arena (used by CLI and HTTP API).
pub struct ArenaControl {
    entries: Vec<StrategyEntry>,
    loaded_catalog: Vec<StrategyDocSummary>,
    engines: Vec<Arc<Engine>>,
    errors: Mutex<Vec<Option<String>>>,
    stop_signal: Arc<AtomicBool>,
    source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    workspace: PathBuf,
    pause_file: PathBuf,
    /// One Pause or Resume at a time, so the saved pause always matches the last one.
    pause_order: Mutex<()>,
}

fn build_loaded_catalog(entries: &[StrategyEntry]) -> Vec<StrategyDocSummary> {
    entries
        .iter()
        .filter_map(|entry| {
            let json = std::fs::read_to_string(&entry.path).ok()?;
            let parsed = ValidatedStrategy::parse(&json).ok()?;
            let sources = parsed
                .source_requirements()
                .iter()
                .map(ledger::format_source_req)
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

/// Resumes the engine's open run, if it has one that is paused.
fn resume_open_run(engine: &Engine) -> Result<(), Failure> {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let Some(run) = engine.paper_latest()? else {
            return Ok(());
        };
        if matches!(run.control_state.as_str(), "stopped" | "unresolved")
            || !engine.paper_effective().0
        {
            return Ok(());
        }
        let run_id = run.run_id.parse().map_err(|_| Failure::new("storage"))?;
        match engine.paper_control(run_id, Control::Resume) {
            // A live run is briefly busy with each input it reads.
            Err(e) if e.code == "busy" && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            // A newer Pause or a feed loss landed first: it wins.
            Ok(reply) if reply.effective_paused => return Err(Failure::new("unconfirmed")),
            result => return result.map(|_| ()),
        }
    }
}

impl ArenaControl {
    /// Constructs an `ArenaControl` directly from prepared entries and engines (used by tests and
    /// standalone HTTP dashboard inspection). A pause saved in `workspace` holds every engine from
    /// here on.
    pub fn from_parts(
        workspace: &Path,
        entries: Vec<StrategyEntry>,
        engines: Vec<Arc<Engine>>,
        stop_signal: Arc<AtomicBool>,
        source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    ) -> Self {
        let count = entries.len();
        let loaded_catalog = build_loaded_catalog(&entries);
        let pause_file = workspace.join(ARENA_PAUSE_FILE);
        let control = Self {
            entries,
            loaded_catalog,
            engines,
            errors: Mutex::new(vec![None; count]),
            stop_signal,
            source_snapshot,
            workspace: workspace.to_owned(),
            pause_file,
            pause_order: Mutex::new(()),
        };
        if control.pause_saved() {
            control.hold_all();
        }
        control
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

    /// Pauses purchases now, in every later run and after a restart, until `resume_all`. An error
    /// means the pause could not be saved: it holds only while this process runs.
    pub fn pause_all(&self) -> Result<(), String> {
        self.hold_all();
        let _order = self.pause_order();
        // A Resume that was ahead of this Pause may have lifted the hold above.
        self.hold_all();
        for engine in &self.engines {
            // Records the pause at once. The hold already blocks purchases, so a refusal here
            // (`busy`) only leaves the record to the run's next input.
            if let Ok(Some(run)) = engine.paper_latest()
                && let Ok(run_id) = run.run_id.parse::<i64>()
            {
                let _ = engine.paper_control(run_id, Control::Pause);
            }
        }
        write_synced(&self.pause_file, b"")
            .and_then(|()| sync_dir(self.pause_file.parent().unwrap_or(Path::new("."))))
            .map_err(|e| format!("paused now, but saving it failed, so a restart may lift it: {e}"))
    }

    fn hold_all(&self) {
        for engine in &self.engines {
            engine.hold_paper(true);
        }
    }

    fn pause_order(&self) -> std::sync::MutexGuard<'_, ()> {
        self.pause_order
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Some strategy is held, so there is something to resume.
    pub fn held(&self) -> bool {
        self.engines.iter().any(|engine| engine.paper_held())
    }

    /// Every strategy is held, so nothing can buy.
    pub fn all_held(&self) -> bool {
        self.held() && self.engines.iter().all(|engine| engine.paper_held())
    }

    /// The next start comes up paused: only a file known to be absent says otherwise.
    pub fn pause_saved(&self) -> bool {
        !matches!(std::fs::symlink_metadata(&self.pause_file),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound)
    }

    /// Releases the pause, or says what is still paused and why. The saved pause goes last, so a
    /// crash part way comes back paused.
    pub fn resume_all(&self) -> Result<(), String> {
        let _order = self.pause_order();
        let mut refused = Vec::new();
        for (entry, engine) in self.entries.iter().zip(&self.engines) {
            engine.hold_paper(false);
            if let Err(e) = resume_open_run(engine) {
                engine.hold_paper(true);
                refused.push(format!("{} is still paused ({})", entry.slug, e.code));
            }
        }
        if !refused.is_empty() {
            if self.pause_saved() {
                refused.push("a restart would pause every strategy again".into());
            }
            return Err(refused.join("; "));
        }
        match std::fs::remove_file(&self.pause_file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                self.hold_all();
                Err(format!(
                    "still paused: cannot remove {}: {e}",
                    self.pause_file.display()
                ))
            }
            // Not synced: losing the removal to a power cut only comes back paused.
            _ => Ok(()),
        }
    }

    pub fn stop_all(&self) {
        // First, so that whoever sees the stop accepted can rely on it after a crash.
        paper::save_stop(&self.workspace);
        self.stop_signal.store(true, Ordering::SeqCst);
        for engine in &self.engines {
            if let Ok(Some(run)) = engine.paper_latest()
                && let Ok(run_id) = run.run_id.parse::<i64>()
            {
                let _ = engine.fence_paper_control(run_id, Control::StopAfterMarket);
            }
        }
    }

    /// An error if a restart may undo the stop asked for, because its file is not there.
    pub fn stop_saved(&self) -> Result<(), String> {
        match self.workspace.join(paper::STOP_FILE).try_exists() {
            Ok(true) => Ok(()),
            _ => Err(format!(
                "Metten is stopping, but a restart may undo it: {} could not be saved",
                paper::STOP_FILE
            )),
        }
    }

    pub fn source_snapshot(&self) -> Value {
        self.source_snapshot
            .as_ref()
            .map(|f| f())
            .unwrap_or_else(|| ledger::disconnected_sources_snapshot(None))
    }

    /// Keeps how strategy `idx` ended with an error, and logs it once: nothing else does.
    pub fn set_error(&self, idx: usize, err: String) {
        if let Some(entry) = self.entries.get(idx) {
            eprintln!("arena strategy {}: {err}", entry.slug);
        }
        if let Ok(mut errors) = self.errors.lock()
            && let Some(slot) = errors.get_mut(idx)
        {
            *slot = Some(err);
        }
    }

    pub fn strategies_catalog(&self) -> Vec<StrategyDocSummary> {
        self.loaded_catalog.clone()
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

/// Runs multiple validated strategies in parallel, each on its own series' shared feed (used by
/// both live `SourceFeed` containers and controlled multi-strategy arena tests).
#[allow(clippy::too_many_arguments)]
pub fn run_arena_with_feed(
    workspace: &Path,
    entries: Vec<StrategyEntry>,
    settings_path: &Path,
    upstream: &dyn Fn(&'static MarketSeries) -> Observe,
    stop_signal: Arc<AtomicBool>,
    frame_sink: Option<FrameSink>,
    access_refused: AccessRefusedFn,
    source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    on_ready: Option<Box<dyn FnOnce(Arc<ArenaControl>) + Send>>,
) -> Result<ArenaScorecard, String> {
    run_arena_inner(
        workspace,
        entries,
        settings_path,
        upstream,
        stop_signal,
        frame_sink,
        access_refused,
        source_snapshot,
        None,
        on_ready,
    )
}

/// Why one series' connections were refused, if they were.
pub type AccessRefusedFn = Arc<dyn Fn(&'static MarketSeries) -> Option<String> + Send + Sync>;

type SourceReconnectFn =
    Arc<dyn Fn(&'static MarketSeries, strategy::Source) -> Result<(), String> + Send + Sync>;

#[allow(clippy::too_many_arguments)]
fn run_arena_inner(
    workspace: &Path,
    entries: Vec<StrategyEntry>,
    settings_path: &Path,
    upstream: &dyn Fn(&'static MarketSeries) -> Observe,
    stop_signal: Arc<AtomicBool>,
    frame_sink: Option<FrameSink>,
    access_refused: AccessRefusedFn,
    source_snapshot: Option<Arc<dyn Fn() -> Value + Send + Sync>>,
    reconnect_source: Option<SourceReconnectFn>,
    on_ready: Option<Box<dyn FnOnce(Arc<ArenaControl>) + Send>>,
) -> Result<ArenaScorecard, String> {
    let _lock = WorkspaceLock::acquire(workspace)?;
    let finishing = paper::begin(workspace)?;

    // Open each strategy's isolated SQLite workspace up front so any storage failure aborts cleanly.
    let mut engines = Vec::with_capacity(entries.len());
    let mut workspaces = Vec::with_capacity(entries.len());
    for entry in &entries {
        let dir = workspace.join("arena").join(&entry.slug);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create arena folder {}: {e}", dir.display()))?;
        paper::remove_stop(&dir)?;
        let engine = Arc::new(Engine::open(dir.join("session.sqlite"))?);
        engines.push(engine);
        workspaces.push(dir);
    }

    let control = Arc::new(ArenaControl::from_parts(
        workspace,
        entries.clone(),
        engines.clone(),
        stop_signal.clone(),
        source_snapshot,
    ));
    if control.held() {
        eprintln!(
            "arena is PAUSED: no strategy will buy, though exits can still sell, because Pause All was in force when it last ran or its file cannot be checked; press Resume in the dashboard, or stop Metten, delete {} and start it again",
            control.pause_file.display()
        );
    }
    if let Some(callback) = on_ready {
        callback(control.clone());
    }

    // One hub per series: its frames reach only the strategies trading that series.
    let mut hubs = BTreeMap::new();
    for series in series_of(&entries) {
        let mut union_streams = [false; 6];
        for entry in entries.iter().filter(|e| e.series == series) {
            for (read, needed) in union_streams.iter_mut().zip(entry.streams) {
                *read |= needed;
            }
        }
        let hub = FeedHub::start_with_sink(upstream(series), union_streams, frame_sink.clone());
        hubs.insert(series.ticker, hub);
    }

    // Watch the root stop file so `touch <workspace>/stop-after-market` stops all arena runners,
    // and leave it for a stop signal. When finishing an earlier stop it is there from the start.
    let watcher_stop = stop_signal.clone();
    let watcher_done = Arc::new(AtomicBool::new(false));
    let watcher_done_flag = watcher_done.clone();
    let root = workspace.to_owned();
    let watcher = thread::Builder::new()
        .name("metten-arena-stop-watch".into())
        .spawn(move || {
            watch_stop(&root, finishing, &watcher_stop, &watcher_done_flag, || {
                thread::sleep(Duration::from_millis(50))
            })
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
        let observe = hubs[entry.series.ticker].subscribe();
        let settings = settings_path.to_path_buf();
        let stop = stop_signal.clone();
        let refused = access_refused.clone();
        let control_ref = control.clone();
        let reconnect = reconnect_source.clone();
        let handle = thread::Builder::new()
            .name(format!("metten-arena-{}", entry.slug))
            .spawn(move || {
                let mut native = NativePaper::default();
                native.observe = Some(observe);
                let paper_state = Mutex::new(native);
                let engine_res = Ok(engine.clone());
                let files = [entry.path.clone(), settings];
                let outcome = paper::run_or_finish(
                    &strategy_workspace,
                    &engine_res,
                    &files,
                    &stop,
                    finishing,
                    &mut |series, source| match &reconnect {
                        Some(cb) => cb(series, source),
                        None => Ok(()),
                    },
                    &|| refused(entry.series),
                    &mut |req| paper::route_request(&engine, &paper_state, req),
                );
                let _ = paper::NativePaper::stop_owner(
                    &paper_state,
                    Instant::now() + providers::SHUTDOWN,
                );
                let saved = (engine.stop_and_save())
                    .map_err(|e| format!("its stop could not be saved and read back: {e}"))
                    // The program is ending: there is no Quit to try again.
                    .map_err(|e| e.replace("Quit canceled. ", ""))
                    .map_err(|e| e.replace(" After fixing the problem, try Quit again.", ""));
                let error = match (outcome, saved) {
                    (Err(end), Err(stop)) => Some(format!("{end}; {stop}")),
                    (outcome, saved) => outcome.and(saved.map(|()| Value::Null)).err(),
                };
                if let Some(error) = error {
                    control_ref.set_error(idx, error);
                }
            })
            .map_err(|e| format!("cannot spawn runner for {}: {e}", entry.slug))?;
        handles.push((idx, handle));
    }

    for (idx, handle) in handles {
        if handle.join().is_err() {
            control.set_error(idx, "strategy runner thread panicked".into());
        }
    }
    watcher_done.store(true, Ordering::SeqCst);
    let _ = watcher.join();
    for hub in hubs.values() {
        hub.stop();
    }
    if stop_signal.load(Ordering::SeqCst)
        && let Err(e) = paper::keep_stop(workspace, paper::KEEP_STOP_LIMIT)
    {
        eprintln!("{e}");
    }

    let scorecard = control.scorecard();
    let scorecard_path = workspace.join("arena-scorecard.json");
    let tmp_path = workspace.join(format!("arena-scorecard.{}.tmp", std::process::id()));
    if let Ok(json) = serde_json::to_string_pretty(&scorecard)
        && std::fs::write(&tmp_path, json).is_ok()
    {
        let _ = std::fs::rename(&tmp_path, &scorecard_path);
    }
    Ok(scorecard)
}

/// Until the strategies have ended (`done`): turns the root stop file into the stop signal, and a
/// stop signal into the stop file, calling `wait` between two looks. The last look for a signal
/// comes after that end, so none is missed however fast the strategies stop (issue #182).
fn watch_stop(
    root: &Path,
    finishing: bool,
    stop: &AtomicBool,
    done: &AtomicBool,
    mut wait: impl FnMut(),
) {
    loop {
        // Read before the signal: an end seen here leaves no signal of this arena unread.
        let ended = done.load(Ordering::SeqCst);
        if stop.load(Ordering::SeqCst) {
            paper::save_stop(root);
            break;
        }
        if ended {
            break;
        }
        if !finishing && root.join(paper::STOP_FILE).exists() {
            stop.store(true, Ordering::SeqCst);
            break;
        }
        wait();
    }
}

/// Runs a live observed Strategy Arena on one shared `SourceFeed`, connecting every series its
/// strategies trade.
pub fn run_live_arena(
    workspace: &Path,
    strategies_dir: &Path,
    settings_path: &Path,
    feed: Arc<SourceFeed>,
    stop_signal: Arc<AtomicBool>,
    frame_sink: Option<FrameSink>,
    on_ready: Option<Box<dyn FnOnce(Arc<ArenaControl>) + Send>>,
) -> Result<ArenaScorecard, String> {
    let entries = discover_strategies(strategies_dir, settings_path)?;
    for series in series_of(&entries) {
        let mut required_sources = Vec::new();
        for entry in entries.iter().filter(|e| e.series == series) {
            for source in &entry.sources {
                if !required_sources.contains(source) {
                    required_sources.push(*source);
                }
            }
        }
        for source in &required_sources {
            feed.connect_source(series, *source)?;
        }
        // When recording ticks, connect all remaining public/auxiliary feeds best-effort so future
        // strategies using the index, Coinbase, or Kraken can replay against the captured tape.
        if frame_sink.is_some() {
            for extra in [
                strategy::Source::Brti,
                strategy::Source::Coinbase,
                strategy::Source::Kraken,
            ] {
                if !required_sources.contains(&extra)
                    && let Err(err) = feed.connect_source(series, extra)
                {
                    eprintln!(
                        "warning: recording auxiliary {} feed {extra:?} skipped: {err}",
                        series.ticker
                    );
                }
            }
        }
    }
    let refused = feed.access_refused_fn();
    let snapshot_fn = feed.snapshot_fn();
    let reconnect_feed = feed.clone();
    let reconnect: SourceReconnectFn =
        Arc::new(move |series, source| reconnect_feed.connect_source(series, source));
    run_arena_inner(
        workspace,
        entries,
        settings_path,
        &|series| feed.observe(series),
        stop_signal,
        frame_sink,
        refused,
        Some(snapshot_fn),
        Some(reconnect),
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
                        identity: format!("1:{n}").into(),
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

    /// A run subscribes and reads first on the thread that starts it, then a playback thread
    /// waits for prices. Each must wake that thread: it had waited out a 250 ms heartbeat.
    #[test]
    fn a_new_price_wakes_the_thread_that_reads_it() {
        let wake = Arc::new(Mutex::new(None));
        let (upstream_wake, sent) = (wake.clone(), Arc::new(AtomicUsize::new(0)));
        let upstream_sent = sent.clone();
        let seen = Arc::new(AtomicUsize::new(0));
        let upstream: Observe = Arc::new(move |wanted| {
            let mut frame = Frame::default();
            if wanted.is_some() {
                // The pump's own thread asks first, so it is the one woken below.
                let mut wake = upstream_wake.lock().unwrap();
                let wake = wake.get_or_insert_with(|| Arc::new(IntakeWake::default()));
                frame.wake = Some(wake.clone());
                let sent = upstream_sent.load(Ordering::SeqCst);
                if seen.swap(sent, Ordering::SeqCst) != sent {
                    frame.changes = vec![(sent as i64, 0, vec![])];
                }
            }
            Some(frame)
        });
        let hub = FeedHub::start(upstream, [true; 6]);
        let read = hub.subscribe();
        assert!(read(Some(&[])).is_some());
        while wake.lock().unwrap().is_none() {
            thread::sleep(Duration::from_millis(1)); // The pump has not asked yet.
        }
        let mut waits = thread::spawn(move || {
            let mut waits = vec![];
            for price in 1..=8 {
                // Nothing is queued: wait as playback does.
                let mut frame = read(Some(&[])).unwrap();
                assert!(frame.changes.is_empty());
                thread::sleep(Duration::from_millis(5));
                sent.store(price, Ordering::SeqCst);
                let from = Instant::now();
                std::task::Wake::wake_by_ref(wake.lock().unwrap().as_ref().unwrap());
                while frame.changes.is_empty() {
                    frame
                        .wake
                        .as_ref()
                        .unwrap()
                        .wait(Duration::from_millis(500));
                    frame = read(Some(&[])).unwrap();
                }
                waits.push(from.elapsed());
            }
            waits
        })
        .join()
        .unwrap();
        hub.stop();
        waits.sort_unstable();
        assert!(waits[4] < Duration::from_millis(100), "{waits:?}");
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
                        identity: format!("1:{n}").into(),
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

    /// Plays one market to a strategy that buys at up to 40c and one that buys at up to 20c, on ONE
    /// upstream that opens at 55c, drops to 35c and settles yes.
    fn play_tape(
        workspace: &Path,
        on_ready: impl FnOnce(&Arc<ArenaControl>) + Send + 'static,
    ) -> ArenaScorecard {
        let strategies_dir = workspace.join("strategies");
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
        let settings_path = workspace.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"quantity":"2","minimum_price":"1","maximum_price":"99","starting_balance":"100","maximum_loss":"25","profit_target":null,"resume_next_day":false}"#,
        )
        .unwrap();

        let entries = discover_strategies(&strategies_dir, &settings_path).unwrap();
        assert_eq!(entries.len(), 2);

        let stop_signal = Arc::new(AtomicBool::new(false));
        let base_utc = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        // Beyond the whole test, so Go always comes before the opening.
        let open_utc = base_utc + 120_000;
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
        // The tape moves to its next step only once every strategy has read the one before it,
        // so a slow machine cannot run it past them.
        let steps = [base_utc, open_utc + 500, close_utc + 500, close_utc + 2_000];
        let step = Arc::new(AtomicUsize::new(0));
        let tape_step = step.clone();
        let started = Instant::now();
        let sent_buy = AtomicBool::new(false);
        let upstream: Observe = Arc::new(move |wanted| {
            let step = tape_step.load(Ordering::SeqCst);
            let now = steps[step] + started.elapsed().as_millis() as i64;
            let read_utc = now + 10;
            let mut confirmations = vec![(now, 0), (now, 5)];
            let mut changes = vec![];
            let mut results = vec![];
            // Only the hub's own reads reach the strategies; a peek must not use up the change.
            if step == 1 && wanted.is_some() && !sent_buy.swap(true, Ordering::SeqCst) {
                // Market opens and YES ask drops to 35c: Strategy 1 (<=40c) buys, Strategy 2 (<=20c) skips!
                let ask = |side, value| FrameValue {
                    source: Source::Kalshi,
                    field: "buyable_ask",
                    side: Some(side),
                    market: Some("KXBTC15M-ARENA0".into()),
                    value: Some(Decimal::parse(value).unwrap()),
                    quantity: Some(Decimal::parse("100").unwrap()),
                    identity: "1:1".into(),
                };
                changes = vec![(now, 0, vec![ask(Side::Yes, "35"), ask(Side::No, "65")])];
                confirmations.splice(0..0, [(open_utc, 0), (open_utc, 5)]);
            }
            if step == 3 && wanted.is_some() {
                // Deliver YES settlement while the observed loop is still running.
                results = vec![(
                    "KXBTC15M-ARENA0".into(),
                    Side::Yes,
                    close_utc,
                    close_utc + 1_500,
                )];
            }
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
        // Every strategy's open run has read the tape up to `utc`.
        let read_to = |control: &ArenaControl, utc: i64| {
            control.engines.iter().all(|engine| {
                engine.paper_latest().unwrap().is_some_and(|run| {
                    run.control_state != "stopped"
                        && run.completed_ordinal != "0"
                        && ledger::parse_i64(&run.go_utc_ms)
                            + ledger::parse_i64(&run.virtual_frontier_ms)
                            >= utc
                })
            })
        };
        // Moves the tape on, then stops cleanly through ArenaControl once the buyer settles its
        // win. While paused, it has nothing to settle.
        let stopper: Box<dyn FnOnce(Arc<ArenaControl>) + Send> = Box::new(move |control| {
            on_ready(&control);
            thread::spawn(move || {
                // Only ends a hung test: no step depends on it.
                let deadline = Instant::now() + Duration::from_secs(60);
                while Instant::now() < deadline {
                    let at = step.load(Ordering::SeqCst);
                    if at < 3 && read_to(&control, steps[at]) {
                        step.store(at + 1, Ordering::SeqCst);
                    }
                    if at == 3
                        && read_to(&control, steps[3])
                        && (control.held()
                            || control.scorecard().strategies.iter().any(|s| s.wins == 1))
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                control.stop_all();
            });
        });
        run_arena_with_feed(
            workspace,
            entries,
            &settings_path,
            &|_| upstream.clone(),
            stop_signal,
            None,
            Arc::new(|_| None),
            None,
            Some(stopper),
        )
        .inspect(|_| paper::finished(workspace).unwrap())
        .unwrap()
    }

    #[test]
    fn arena_runs_multiple_strategies_in_parallel_with_isolated_accounting_and_preserves_history() {
        let ws = temp_workspace("parallel");
        let card1 = play_tape(&ws, |_| ());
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
        let card2 = play_tape(&ws, |_| ());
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

        // Pause All before Go: the same tape must not be bought.
        let card3 = play_tape(&ws, |control| {
            control.pause_all().unwrap();
        });
        let held = card3
            .strategies
            .iter()
            .find(|s| s.slug == "01-buys")
            .unwrap();
        assert_eq!(held.markets_seen, 1, "{held:?}");
        assert_eq!(held.attempts, 0, "paused strategy purchased: {held:?}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// An arena of one strategy, its engine, and a function starting its nth observed run.
    fn one_strategy(tag: &str) -> (PathBuf, Arc<Engine>, ArenaControl, impl Fn(u8) -> i64) {
        let ws = temp_workspace(tag);
        let engine = Arc::new(Engine::open(ws.join("session.sqlite")).unwrap());
        let json = strategy_with_cap("Held", 40);
        let version = match engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: json.clone(),
                reviewed_json: json,
            })
            .unwrap()
        {
            metten_engine::StrategyResponse::Saved { version } => version.id,
            other => panic!("{other:?}"),
        };
        let starter = engine.clone();
        let start = move |n: u8| {
            let request = serde_json::json!({
                "operation": "start", "origin": "observed", "version_id": version,
                "start_uuid": format!("00000000-0000-4000-8000-{n:012}"),
                "settings": {"quantity": "1", "minimum_price": "1", "maximum_price": "99",
                    "starting_balance": "100", "maximum_loss": "25", "profit_target": null,
                    "resume_next_day": true}
            });
            let Ok(metten_engine::paper::Request::Start {
                start_uuid,
                version_id,
                settings,
                ..
            }) = metten_engine::paper::decode_request(&request)
            else {
                panic!("start request rejected")
            };
            let reply = starter
                .paper_start(metten_engine::paper::Start {
                    start_uuid,
                    strategy_version_id: version_id,
                    auto_transition: false,
                    settings,
                    scenario_revision: metten_engine::paper::OBSERVED_REVISION.into(),
                    markets: Vec::new(),
                    settlement_manifest: Vec::new(),
                    go_utc_ms: 1_798_000_000_000 + i64::from(n),
                    continues: None,
                })
                .unwrap();
            reply.summary.run_id.parse::<i64>().unwrap()
        };
        let control = ArenaControl::from_parts(
            &ws,
            vec![StrategyEntry {
                slug: "held".into(),
                name: "Held".into(),
                path: ws.join("held.json"),
                series: Default::default(),
                sources: Vec::new(),
                streams: [false; 6],
            }],
            vec![engine.clone()],
            Arc::new(AtomicBool::new(false)),
            None,
        );
        (ws, engine, control, start)
    }

    #[test]
    fn pause_all_holds_through_new_runs_until_resume_all() {
        let (ws, engine, control, start) = one_strategy("pause-hold");
        let paused = || engine.paper_effective().0;
        control.pause_all().unwrap();
        let first = start(1);
        assert!(paused(), "a pause before the first run was lost");
        // The arena restarts a run the engine stopped: the pause must outlive it.
        engine
            .paper_control(first, Control::StopAfterMarket)
            .unwrap();
        let second = start(2);
        assert!(paused(), "a restart lifted the pause");

        assert!(control.held());
        control.resume_all().unwrap();
        assert!(!paused() && !control.held());
        engine
            .paper_control(second, Control::StopAfterMarket)
            .unwrap();
        start(3);
        assert!(
            !paused(),
            "a resumed arena must start the next run unpaused"
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_resume_never_lifts_a_newer_pause_and_a_refused_one_keeps_the_hold() {
        let (ws, engine, control, start) = one_strategy("resume-race");
        let paused = || engine.paper_effective().0;
        // A Resume still retrying when the operator pauses again reaches the engine last.
        let run = start(1);
        control.pause_all().unwrap();
        engine.paper_control(run, Control::Resume).unwrap();
        assert!(paused(), "an older Resume lifted a newer pause");

        engine.fence_paper_quit();
        let again = "a restart would pause every strategy again";
        assert!(control.resume_all().unwrap_err().contains(again));
        assert!(control.held(), "a refused Resume released the hold");
        std::fs::remove_file(ws.join(ARENA_PAUSE_FILE)).expect("a refused Resume keeps the file");
        assert!(!control.resume_all().unwrap_err().contains(again));
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Set, to its workspace, in a test's own child process, whose arena ends in SIGKILL.
    const KILLED: &str = "METTEN_TEST_KILLED_ARENA";
    fn run_killed(test: &str, ws: &Path) {
        use std::os::unix::process::ExitStatusExt;
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("arena::tests::{test}")])
            .env(KILLED, ws)
            .output()
            .unwrap();
        assert_eq!(child.status.signal(), Some(libc::SIGKILL), "{child:?}");
    }

    #[test]
    fn a_pause_survives_a_killed_arena_until_resume() {
        if let Some(ws) = std::env::var_os(KILLED) {
            play_tape(Path::new(&ws), move |control| {
                control.pause_all().unwrap();
                let control = control.clone();
                thread::spawn(move || {
                    let open = |engine: &Arc<Engine>| engine.paper_latest().unwrap().is_some();
                    while !control.engines.iter().all(open) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
                });
            });
            unreachable!("the arena outlived SIGKILL");
        }
        let ws = temp_workspace("killed");
        run_killed("a_pause_survives_a_killed_arena_until_resume", &ws);

        let buyer = |card: ArenaScorecard| {
            let mut all = card.strategies.into_iter();
            all.find(|s| s.slug == "01-buys").unwrap()
        };
        let held = buyer(play_tape(&ws, |_| ()));
        assert_eq!(held.attempts, 0, "a restart lifted the pause: {held:?}");
        assert_eq!(held.markets_seen, 1, "{held:?}");
        let resumed = buyer(play_tape(&ws, |control| {
            assert!(control.held());
            control.resume_all().unwrap();
        }));
        assert_eq!(resumed.wins, 1, "{resumed:?}");
        let again = buyer(play_tape(&ws, |_| ()));
        assert_eq!(again.wins, 1, "a resumed arena came back paused: {again:?}");
        let _ = std::fs::remove_dir_all(&ws);
    }

    /// Pause All with a position open, a kill, then a restart in the same market: the arena comes back
    /// paused, its exit still sells the position, and nothing buys, there or in the next market.
    #[test]
    fn a_saved_pause_with_an_open_holding_restarts_paused_and_still_sells() {
        let killed = std::env::var_os(KILLED).map(PathBuf::from);
        let ws = killed
            .clone()
            .unwrap_or_else(|| temp_workspace("pause-holding"));
        let strategies_dir = ws.join("strategies");
        std::fs::create_dir_all(&strategies_dir).unwrap();
        let mut seller: Value = serde_json::from_str(&strategy_with_cap("Seller", 40)).unwrap();
        let mut bid = seller["inputs"][0].clone();
        bid["id"] = "bid".into();
        bid["field"] = "bid".into();
        bid["side"] = "selected_side".into();
        seller["inputs"].as_array_mut().unwrap().push(bid);
        seller["exits"] = serde_json::json!([{"id": "stop_loss", "when": {"type": "compare",
            "left": {"reference": "position_gain"}, "comparison": "at_most",
            "right": {"value": "-10", "unit": "contract_cents"}}}]);
        std::fs::write(strategies_dir.join("01-seller.json"), seller.to_string()).unwrap();
        let settings = ws.join("settings.json");
        std::fs::write(
            &settings,
            r#"{"quantity":"2","minimum_price":"1","maximum_price":"99","starting_balance":"100","maximum_loss":"25","profit_target":null,"resume_next_day":true}"#,
        )
        .unwrap();

        // Each step's time after the first opening, YES ask and YES bid. Every ask from the
        // second step on is one the strategy buys at; the third step's bid is the stop-loss.
        const STEPS: [(i64, i64, i64); 5] = [
            (-1_000, 55, 53),
            (500, 35, 33),
            (60_000, 25, 20),
            (900_500, 35, 33),
            (1_800_500, 35, 33),
        ];
        let opening = 1_798_000_200_000;
        let step = Arc::new(AtomicUsize::new(if killed.is_some() { 0 } else { 2 }));
        let (tape, sent) = (step.clone(), AtomicUsize::new(0));
        let started = Instant::now();
        let upstream: Observe = Arc::new(move |wanted| {
            let at = tape.load(Ordering::SeqCst);
            let (after, ask, bid) = STEPS[at];
            let now = opening + after + started.elapsed().as_millis() as i64 / 100;
            let markets = [0, 1].map(|n| FrameMarket {
                ticker: format!("KXBTC15M-ARENA{n}"),
                contract: format!("KXBTC15M-ARENA{n}"),
                open_utc: opening + n * 900_000,
                verified: true,
                opening: None,
            });
            let quotes: Vec<_> = markets
                .iter()
                .flat_map(|m| {
                    [
                        ("buyable_ask", Side::Yes, ask),
                        ("bid", Side::Yes, bid),
                        ("buyable_ask", Side::No, 100 - bid),
                        ("bid", Side::No, 100 - ask),
                    ]
                    .map(|(field, side, value)| FrameValue {
                        source: Source::Kalshi,
                        field,
                        side: Some(side),
                        market: Some(m.ticker.as_str().into()),
                        value: Some(Decimal::parse(&value.to_string()).unwrap()),
                        quantity: Some(Decimal::parse("100").unwrap()),
                        identity: format!("1:{at}").into(),
                    })
                })
                .collect();
            let first = wanted.is_some() && sent.swap(at, Ordering::SeqCst) != at;
            Some(Frame {
                read_utc: now,
                now_utc: now,
                open: [true, false, false, false],
                heard_utc: [Some(now), None, None, None, None, Some(now)],
                markets: markets.to_vec(),
                seeds: vec![(now, 0, quotes.clone())],
                changes: first.then_some((now, 0, quotes)).into_iter().collect(),
                confirmations: vec![(now, 0), (now, 5)],
                ..Default::default()
            })
        });
        fn wait(control: &ArenaControl, done: impl Fn(&StrategyScore) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline && !done(&control.scorecard().strategies[0]) {
                thread::sleep(Duration::from_millis(10));
            }
        }

        let script = move |control: Arc<ArenaControl>| {
            if killed.is_some() {
                wait(&control, |s| s.control_state == "waiting");
                step.store(1, Ordering::SeqCst);
                wait(&control, |s| s.filled_contracts == 2);
                control.pause_all().unwrap();
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            }
            let latest = || control.engines[0].paper_latest().unwrap().unwrap();
            wait(&control, |_| latest().run_id == "2");
            step.store(3, Ordering::SeqCst);
            wait(&control, |s| s.markets_seen == 1);
            step.store(4, Ordering::SeqCst);
            control.stop_all();
        };
        if std::env::var_os(KILLED).is_none() {
            run_killed(
                "a_saved_pause_with_an_open_holding_restarts_paused_and_still_sells",
                &ws,
            );
        }
        let (ended, end) = std::sync::mpsc::channel();
        let card = run_arena_with_feed(
            &ws,
            discover_strategies(&strategies_dir, &settings).unwrap(),
            &settings,
            &|_| upstream.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
            Arc::new(|_| None),
            None,
            Some(Box::new(move |control| {
                let paused = control.all_held() && control.pause_saved();
                thread::spawn(move || {
                    script(control);
                    ended.send(paused).unwrap();
                });
            })),
        )
        .unwrap();
        // Its thread has let go of the engine, so the workspace can be opened again.
        assert!(end.recv().unwrap(), "the restart lost the pause");

        let engine = Engine::open(ws.join("arena/01-seller/session.sqlite")).unwrap();
        let first = &engine.paper_history(Some(1), None).unwrap().markets[0];
        let exit = first.exit.as_ref().expect("the pause trapped the position");
        assert_eq!(
            (exit.rule_id.as_str(), exit.filled_quantity.as_str()),
            ("stop_loss", "2")
        );
        assert_eq!(first.attempt_count, "1", "bought more while paused");
        let next = &card.strategies[0];
        assert_eq!((next.markets_seen, next.attempts), (1, 0), "{next:?}");
        // Killed, reopened to sell and only then ended, run 1 is still one run with one trade.
        let path = ws.join("arena/01-seller/session.sqlite");
        let past = ledger::KeptRuns::default().read(&path, None).unwrap();
        let ids: Vec<_> = past.runs.iter().map(|r| r.run_id.as_str()).collect();
        assert_eq!(ids, ["2", "1"]);
        let all = &past.all_time;
        assert_eq!((all.runs, all.settled_trades), (2, Some(1)));
        assert_eq!(
            (past.runs[0].trades, past.runs[1].losses),
            (Some(0), Some(1))
        );
        let export = crate::backup::export(&ws, Some("01-seller"), &[]).unwrap();
        let sold = &export["databases"][0]["runs"][0]["accounting"]["settled_net_sum"];
        assert_eq!(
            past.all_time.settled_net_usd,
            sold.as_i64().map(ledger::format_usd_1e8)
        );
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_newer_pause_outlasts_the_resume_it_waited_for() {
        let (ws, engine, control, _) = one_strategy("pause-order");
        thread::scope(|scope| {
            let resuming = control.pause_order();
            let pause = scope.spawn(|| control.pause_all());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !control.held() && Instant::now() < deadline {
                thread::yield_now();
            }
            assert!(control.held(), "a waiting Pause must hold at once");
            engine.hold_paper(false);
            drop(resuming);
            pause.join().unwrap().unwrap();
        });
        assert!(control.held(), "the Resume lifted the newer Pause");
        assert!(ws.join(ARENA_PAUSE_FILE).exists());
        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn a_pause_file_that_cannot_be_used_means_paused_and_is_reported() {
        let (ws, engine, control, _) = one_strategy("pause-file");
        assert!(!control.held());
        // A folder can be neither written nor removed as the file it stands for.
        std::fs::create_dir(ws.join(ARENA_PAUSE_FILE)).unwrap();
        assert!(
            control
                .pause_all()
                .unwrap_err()
                .contains("saving it failed")
        );
        assert!(control.held(), "an unsaved pause must still hold");
        std::fs::remove_dir(ws.join(ARENA_PAUSE_FILE)).unwrap();
        assert!(control.all_held() && !control.pause_saved());
        std::fs::create_dir(ws.join(ARENA_PAUSE_FILE)).unwrap();
        assert!(control.resume_all().unwrap_err().contains("still paused"));
        assert!(control.held());

        engine.hold_paper(false);
        let stop = Arc::new(AtomicBool::new(false));
        let (other_ws, other, ..) = one_strategy("pause-file-other");
        let engines = vec![engine.clone(), other];
        let reopened = ArenaControl::from_parts(&ws, vec![], engines, stop, None);
        assert!(reopened.all_held(), "an odd pause file must read as paused");
        engine.hold_paper(false);
        assert!(
            reopened.held() && !reopened.all_held(),
            "one strategy can buy, so the arena is not paused"
        );
        let _ = std::fs::remove_dir_all(&ws);
        let _ = std::fs::remove_dir_all(&other_ws);
    }

    /// A refused connection ends only the strategies of the series it belongs to.
    #[test]
    fn one_series_refusal_does_not_end_a_strategy_waiting_on_another() {
        let root = temp_workspace("series-refusal");
        let strategies = root.join("strategies");
        std::fs::create_dir_all(&strategies).unwrap();
        let btc = strategy_with_cap("BTC", 40);
        let eth = btc.replacen('{', r#"{"series":"KXETH15M","#, 1);
        std::fs::write(strategies.join("btc.json"), btc).unwrap();
        std::fs::write(strategies.join("eth.json"), eth).unwrap();
        let settings = root.join("settings.json");
        std::fs::write(
            &settings,
            include_str!("../../../examples/paper-settings.example.json"),
        )
        .unwrap();
        let entries = discover_strategies(&strategies, &settings).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let arena_stop = stop.clone();
        let (sender, ready) = std::sync::mpsc::channel();
        let workspace = root.join("workspace");
        let arena = thread::spawn(move || {
            run_arena_with_feed(
                &workspace,
                entries,
                &settings,
                &|_| Arc::new(|_| None),
                arena_stop,
                None,
                Arc::new(|series| (series.ticker == "KXETH15M").then(|| "eth refused".into())),
                None,
                Some(Box::new(move |control| sender.send(control).unwrap())),
            )
        });
        let control = ready.recv_timeout(Duration::from_secs(30)).unwrap();
        let error = |slug: &str| {
            let card = control.scorecard();
            let score = card.strategies.iter().find(|s| s.slug == slug).unwrap();
            score.error.clone()
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while error("eth").is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(error("eth").as_deref(), Some("eth refused"));
        // BTC checks for a refusal on every wait, so it would have ended by now too.
        thread::sleep(Duration::from_millis(500));
        assert_eq!(error("btc"), None);
        stop.store(true, Ordering::SeqCst);
        arena.join().unwrap().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Issue #142: a stop covers every strategy and outlives a crash, though one of them had failed:
    /// the next start opens no run and ends by itself; the one after it trades again.
    #[test]
    fn a_stop_of_the_whole_arena_outlives_a_crash() {
        let root = temp_workspace("stop-final");
        let strategies = root.join("strategies");
        std::fs::create_dir_all(&strategies).unwrap();
        let btc = strategy_with_cap("BTC", 40);
        let eth = btc.replacen('{', r#"{"series":"KXETH15M","#, 1);
        std::fs::write(strategies.join("btc.json"), btc).unwrap();
        std::fs::write(strategies.join("eth.json"), eth).unwrap();
        let settings = root.join("settings.json");
        std::fs::write(
            &settings,
            include_str!("../../../examples/paper-settings.example.json"),
        )
        .unwrap();
        let workspace = root.join("workspace");
        // How each strategy ended, BTC first; `None` for no stop in this process.
        let start = |stop: Option<fn(&ArenaControl, &AtomicBool)>, eth_fails: bool| {
            let signal = Arc::new(AtomicBool::new(false));
            let stopped = signal.clone();
            let card = run_arena_with_feed(
                &workspace,
                discover_strategies(&strategies, &settings).unwrap(),
                &settings,
                &|_| Arc::new(|_| None),
                signal,
                None,
                Arc::new(move |series| {
                    (eth_fails && series.ticker == "KXETH15M").then(|| "eth refused".into())
                }),
                None,
                Some(Box::new(move |control| {
                    // Without a stop, nothing outlives the arena that could hold its databases.
                    if let Some(stop) = stop {
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(500));
                            stop(&control, &stopped);
                        });
                    }
                })),
            )
            .unwrap();
            ["btc", "eth"].map(|slug| {
                let mut all = card.strategies.iter();
                all.find(|s| s.slug == slug).unwrap().error.clone()
            })
        };
        let file = workspace.join(paper::STOP_FILE);
        let dashboard: fn(&ArenaControl, &AtomicBool) = |control, _| control.stop_all();
        let signal: fn(&ArenaControl, &AtomicBool) = |_, signal| {
            signal.store(true, Ordering::SeqCst);
        };
        for stop in [dashboard, signal] {
            assert_eq!(start(Some(stop), true), [None, Some("eth refused".into())]);
            assert!(file.exists());
            // The process died before it could say that it had finished: Docker starts it again.
            assert_eq!(start(None, true), [None, None]);
            assert!(file.exists());
            paper::finished(&workspace).unwrap();
            let traded = start(None, false).map(|error| error.unwrap());
            assert!(traded.iter().all(|e| e.contains("no usable data")));
            assert!(!file.exists());
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Issue #192: a strategy whose stop cannot be saved ends with that error, in its score and once
    /// in the log, and is not shown as running. So does one whose records cannot be read when it
    /// stops: no clean end, and a failed arena.
    #[test]
    fn a_strategy_whose_records_fail_ends_with_an_error() {
        const CHILD: &str = "METTEN_ARENA_FAULT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("arena::tests::a_strategy_whose_records_fail_ends_with_an_error")
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(child.status.success(), "{child:?}");
            let log = String::from_utf8(child.stderr).unwrap();
            let ended = log.lines().filter(|l| l.starts_with("arena strategy btc:"));
            assert_eq!(ended.count(), 2, "{log}");
            return;
        }
        paper::faults::Faults::ready();
        let root = temp_workspace("records-fail");
        let strategies = root.join("strategies");
        std::fs::create_dir_all(&strategies).unwrap();
        std::fs::write(strategies.join("btc.json"), strategy_with_cap("BTC", 40)).unwrap();
        let settings = root.join("settings.json");
        std::fs::write(
            &settings,
            include_str!("../../../examples/paper-settings.example.json"),
        )
        .unwrap();
        let workspace = root.join("workspace");
        let db = workspace.join("arena/btc/session.sqlite");
        // First every save of a run's state fails from when it holds a contract. Then, in the next
        // process, a table is gone and a stop is asked for before another run has started.
        let end = |broken: bool| {
            let engine = Arc::new(Mutex::new(None::<Arc<Engine>>));
            let (seen, signal) = (engine.clone(), Arc::new(AtomicBool::new(false)));
            let (stop, faulty, failing) = (signal.clone(), db.clone(), AtomicBool::new(false));
            let prices = paper::tests::rolling(Side::Yes);
            let upstream: Observe = Arc::new(move |wanted| {
                let engine = seen.lock().unwrap().clone()?;
                if !broken
                    && let Ok(Some(run)) = engine.paper_latest()
                    && run.pending_holdings
                    && !failing.swap(true, Ordering::SeqCst)
                {
                    paper::faults::Faults::on(&faulty).fail(usize::MAX);
                }
                prices(wanted)
            });
            let gone = db.clone();
            run_arena_with_feed(
                &workspace,
                discover_strategies(&strategies, &settings).unwrap(),
                &settings,
                &|_| upstream.clone(),
                signal,
                None,
                Arc::new(|_| None),
                None,
                Some(Box::new(move |control| {
                    if broken {
                        let db = rusqlite::Connection::open(&gone).unwrap();
                        db.execute_batch("ALTER TABLE paper_settlements RENAME TO gone")
                            .unwrap();
                        stop.store(true, Ordering::SeqCst);
                    }
                    *engine.lock().unwrap() = Some(control.engines[0].clone());
                })),
            )
            .unwrap()
        };
        let unsaved = end(false);
        // Nobody asked for that end, so the next start trades.
        assert!(!workspace.join(paper::STOP_FILE).exists());
        paper::faults::Faults::on(&db).fail(0);
        let unread = end(true);
        let error = |card: &ArenaScorecard| card.strategies[0].error.clone().unwrap_or_default();
        let shown = format!("{unsaved:?}\n{unread:?}");
        let (btc, errors) = (&unsaved.strategies[0], [&unsaved, &unread].map(error));
        assert!(
            errors[0].contains("storage") && errors[1].contains("cannot be read"),
            "{errors:?}\n{shown}"
        );
        assert_eq!(btc.control_state, "unresolved", "{shown}");
        assert_eq!(btc.unsettled_markets, 1, "{shown}");
        assert!(unsaved.failed() && unread.failed(), "{shown}");
        assert!(!shown.contains("Quit"), "{shown}");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Issue #226: in the moment of the dashboard's Stop neither the records nor the stop file can
    /// be written. The arena ends with an error, and the start Docker makes after it opens no run:
    /// not when none was open, nor when one waited or held a contract.
    #[test]
    fn a_stop_survives_a_moment_in_which_nothing_can_be_saved() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Open {
            Nothing,
            Waiting,
            Holding,
        }
        let mut traded = Vec::new();
        for open in [Open::Nothing, Open::Waiting, Open::Holding] {
            let root = temp_workspace("stop-unsaved");
            let strategies = root.join("strategies");
            std::fs::create_dir_all(&strategies).unwrap();
            // Asked 35 cents, the one that waits never buys.
            let cap = if open == Open::Waiting { 30 } else { 40 };
            std::fs::write(strategies.join("btc.json"), strategy_with_cap("BTC", cap)).unwrap();
            let settings = root.join("settings.json");
            std::fs::write(
                &settings,
                include_str!("../../../examples/paper-settings.example.json"),
            )
            .unwrap();
            let workspace = root.join("workspace");
            let db = workspace.join("arena/btc/session.sqlite");
            let file = workspace.join(paper::STOP_FILE);
            let start = |upstream: Observe, signal, ready: Box<dyn FnOnce(_) + Send>| {
                run_arena_with_feed(
                    &workspace,
                    discover_strategies(&strategies, &settings).unwrap(),
                    &settings,
                    &|_| upstream.clone(),
                    signal,
                    None,
                    Arc::new(|_| None),
                    None,
                    Some(ready),
                )
                .unwrap()
            };

            let control = Arc::new(Mutex::new(None::<Arc<ArenaControl>>));
            let (held, locked) = (control.clone(), Arc::new(Mutex::new(None)));
            let (lock, faulty, blocked) = (locked.clone(), db.clone(), file.clone());
            let prices = paper::tests::rolling(Side::Yes);
            let upstream: Observe = Arc::new(move |wanted| {
                let mut held = held.lock().unwrap();
                if let Some(control) = held.as_ref() {
                    let run = control.engines[0].paper_latest().unwrap();
                    if run.map_or(open == Open::Nothing, |run| {
                        run.pending_holdings == (open == Open::Holding)
                    }) {
                        // The stop file cannot be created through a link that leads nowhere.
                        std::os::unix::fs::symlink("missing/file", &blocked).unwrap();
                        let db = rusqlite::Connection::open(&faulty).unwrap();
                        db.execute_batch("BEGIN IMMEDIATE").unwrap();
                        *lock.lock().unwrap() = Some(db);
                        control.stop_all();
                        assert!(control.stop_saved().unwrap_err().contains("may undo"));
                        *held = None;
                        let blocked = blocked.clone();
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(1));
                            std::fs::remove_file(blocked).unwrap();
                        });
                    }
                }
                if open == Open::Nothing {
                    return None;
                }
                prices(wanted)
            });
            let ready = control.clone();
            let card = start(
                upstream,
                Default::default(),
                Box::new(move |control| *ready.lock().unwrap() = Some(control)),
            );
            assert!(locked.lock().unwrap().take().is_some(), "{open:?}");
            assert!(card.failed(), "{open:?}: {card:?}");
            let before = card.strategies[0].run_id.clone();
            assert_eq!(before.is_some(), open != Open::Nothing, "{card:?}");

            // Docker starts it again, now with prices. Any new run is stopped at once.
            let signal = Arc::new(AtomicBool::new(false));
            let (stop, last) = (signal.clone(), before.clone());
            let card = start(
                paper::tests::rolling(Side::Yes),
                signal,
                Box::new(move |control: Arc<ArenaControl>| {
                    let engine = Arc::downgrade(&control.engines[0]);
                    thread::spawn(move || {
                        while let Some(engine) = engine.upgrade() {
                            let run = engine.paper_latest().ok().flatten().map(|r| r.run_id);
                            if run != last {
                                stop.store(true, Ordering::SeqCst);
                                break;
                            }
                            drop(engine);
                            thread::sleep(Duration::from_millis(20));
                        }
                    });
                }),
            );
            if card.strategies[0].run_id != before || !file.exists() {
                traded.push((open, card.strategies[0].run_id.clone()));
            }
            std::fs::remove_dir_all(root).unwrap();
        }
        assert_eq!(traded, [], "a stop was undone");
    }

    /// Issue #182: the strategies can end between two looks of the stop watcher. A stop asked for in
    /// that moment is still saved, and nothing else is.
    #[test]
    fn a_stop_between_the_watchers_last_two_looks_is_saved() {
        let root = temp_workspace("stop-watch");
        let file = root.join(paper::STOP_FILE);
        // What happens while the watcher waits after its first look, just before the last strategy
        // ends; then whether the file is there and whether the signal is set.
        let watch = |finishing: bool, meanwhile: &dyn Fn(&AtomicBool)| {
            let (stop, done) = (AtomicBool::new(false), AtomicBool::new(false));
            watch_stop(&root, finishing, &stop, &done, || {
                assert!(!done.load(Ordering::SeqCst), "it waited after the end");
                meanwhile(&stop);
                done.store(true, Ordering::SeqCst);
            });
            (file.exists(), stop.into_inner())
        };
        let nothing: &dyn Fn(&AtomicBool) = &|_| ();
        let signal: &dyn Fn(&AtomicBool) = &|stop| stop.store(true, Ordering::SeqCst);
        assert_eq!(watch(false, nothing), (false, false), "nobody asked");
        assert_eq!(watch(false, signal), (true, true), "a stop was lost");
        // The file of an earlier stop is no new signal, and stays; a new signal keeps it too.
        assert_eq!(watch(true, nothing), (true, false));
        assert_eq!(watch(true, signal), (true, true));
        // A touched file is the signal. Seen, it is not written again.
        let unseen: &dyn Fn(&AtomicBool) = &|_| panic!("the file was not seen at once");
        assert_eq!(watch(false, unseen), (true, true));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A strategy stopped with its holding open is no clean end that hides another's failure.
    #[test]
    fn an_open_holding_hides_no_failure() {
        let (ws, _, control, _) = one_strategy("failed");
        let score = |error: bool, open: u64| {
            let mut score = control.scorecard().strategies.remove(0);
            score.error = error.then(|| "failed".into());
            score.unsettled_markets = open;
            score
        };
        for (first, second, failed) in [
            ((true, 0), (true, 0), true),
            ((true, 0), (false, 1), true),
            ((true, 0), (false, 0), false),
            ((false, 1), (false, 0), false),
            ((false, 1), (false, 1), false),
        ] {
            let mut card = control.scorecard();
            card.strategies = [first, second].map(|(e, open)| score(e, open)).into();
            assert_eq!(card.failed(), failed, "{first:?} {second:?}");
        }
        std::fs::remove_dir_all(ws).unwrap();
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
