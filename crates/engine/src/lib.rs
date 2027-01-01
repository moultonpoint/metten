//! A controlled non-trading session. No desktop, network, or exchange dependency.
pub mod paper;
pub mod sources;
mod storage;
pub mod strategy;
pub use strategy::{
    AdvanceBatch, Decision, Evaluator, RuleError, RunContext, SliceControl, SliceResult,
    ValidatedStrategy,
};

pub const STRATEGY_DOCUMENT_BYTES: usize = 256 * 1024;
pub const STRATEGY_DETAIL_BYTES: usize = 1024 * 1024;
pub const STRATEGY_PAGE_BYTES: usize = 32 * 1024;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StrategyFailure {
    pub code: &'static str,
    pub message: &'static str,
}
impl StrategyFailure {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            message: match code {
                "busy" => "Strategy action already in progress. Wait and retry.",
                "quitting" => "Quitting — wait for the stopped state to be saved.",
                "not_reviewed" => "Preview the current text before saving.",
                "not_found" => "This version was not found. Refresh saved versions.",
                "resource_limit" => {
                    "This strategy response is too large to show completely. Stored history is preserved."
                }
                "storage" => {
                    "Local strategy action failed. Inspect saved versions before retrying a save."
                }
                _ => "Invalid strategy request.",
            },
        }
    }
}
#[derive(Clone, Debug)]
pub enum StrategyRequest {
    Preview { json: String },
    Save { json: String, reviewed_json: String },
    List { before_id: Option<i64> },
    Detail { version_id: i64 },
}
/// Decode before cloning any caller-provided text; never echo framework diagnostics.
pub fn decode_strategy_request(
    value: &serde_json::Value,
) -> Result<StrategyRequest, StrategyFailure> {
    let invalid = || StrategyFailure::new("invalid_request");
    let object = value.as_object().ok_or_else(invalid)?;
    let operation = object
        .get("operation")
        .and_then(|v| v.as_str())
        .ok_or_else(invalid)?;
    let allowed: &[&str] = match operation {
        "preview" => &["operation", "json"],
        "save" => &["operation", "json", "reviewed_json"],
        "list" => &["operation", "before_id"],
        "detail" => &["operation", "version_id"],
        _ => return Err(invalid()),
    };
    if object.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(invalid());
    }
    let text = |key| -> Result<&str, StrategyFailure> {
        let text = object
            .get(key)
            .and_then(|v| v.as_str())
            .ok_or_else(invalid)?;
        if text.len() > STRATEGY_DOCUMENT_BYTES {
            return Err(StrategyFailure::new("resource_limit"));
        }
        Ok(text)
    };
    let id = |key| -> Result<i64, StrategyFailure> {
        let s = object
            .get(key)
            .and_then(|v| v.as_str())
            .ok_or_else(invalid)?;
        if s.is_empty()
            || s.len() > 19
            || s.starts_with('0')
            || !s.bytes().all(|c| c.is_ascii_digit())
        {
            return Err(invalid());
        }
        s.parse::<i64>().ok().filter(|n| *n > 0).ok_or_else(invalid)
    };
    Ok(match operation {
        "preview" => StrategyRequest::Preview {
            json: text("json")?.into(),
        },
        "save" => {
            let json = text("json")?;
            let reviewed = text("reviewed_json")?;
            StrategyRequest::Save {
                json: json.into(),
                reviewed_json: reviewed.into(),
            }
        }
        "list" => StrategyRequest::List {
            before_id: if object.contains_key("before_id") {
                Some(id("before_id")?)
            } else {
                None
            },
        },
        "detail" => StrategyRequest::Detail {
            version_id: id("version_id")?,
        },
        _ => unreachable!(),
    })
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VersionStatus {
    Supported,
    LegacyReadOnly,
    Unsupported,
    InvalidRecord,
}
#[derive(Clone, Debug, Serialize)]
pub struct StrategySummary {
    pub id: String,
    pub recorded_at: String,
    pub display_name: Option<String>,
    pub format_revision: Option<i64>,
    pub status: VersionStatus,
}
#[derive(Clone, Debug, Serialize)]
pub struct StrategyDetail {
    pub summary: StrategySummary,
    pub json: Option<String>,
    pub explanation: Option<String>,
    pub meaning_id: Option<String>,
    pub notice: &'static str,
}
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StrategyResponse {
    Preview {
        format_revision: u8,
        meaning_id: &'static str,
        explanation: String,
        requirements: strategy::Requirements,
        notice: &'static str,
    },
    RuleErrors {
        errors: Vec<RuleError>,
        truncated: bool,
    },
    Saved {
        version: StrategySummary,
    },
    Versions {
        versions: Vec<StrategySummary>,
        next_cursor: Option<String>,
    },
    Detail {
        version: StrategyDetail,
    },
}

use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
};
use storage::Recorder;
pub use storage::WorkspaceLock;

/// Contents of one workspace database, by count only.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DatabaseSummary {
    pub schema_version: i64,
    pub strategy_versions: i64,
    pub runs: i64,
    pub markets: i64,
    /// Purchases that may have been sent but have no confirmed outcome.
    pub unconfirmed_purchases: i64,
    /// Markets with a confirmed holding and no recorded settlement.
    pub unsettled_holdings: i64,
    /// Restored from a backup: orders sent after it are unknown, so live starts are refused.
    pub live_blocked_by_restore: bool,
}

/// Everything a workspace database records about strategies and runs, oldest first.
#[derive(Clone, Debug, Serialize)]
pub struct WorkspaceHistory {
    pub summary: DatabaseSummary,
    pub strategies: Vec<StrategyRecord>,
    pub runs: Vec<(paper::RunSummary, Vec<paper::MarketReceipt>)>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StrategyRecord {
    pub version: StrategyDetail,
    pub qualification: Option<paper::Qualification>,
}

/// Reads a workspace's runs one at a time, for a caller that needs only some of what
/// `Engine::inspect_readonly_workspace` reads. Strictly read-only and without the workspace lock,
/// so a live run is never changed. It can be made to wait: SQLite lets a reader that catches the
/// log's index half written hold the write lock for a moment. Every save waits for that lock.
pub struct RunReader(Recorder);

impl RunReader {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let (recorder, _) = Engine::readonly_snapshot(path.as_ref())?;
        recorder.end_snapshot()?;
        Ok(Self(recorder))
    }
    /// Runs `read` on one snapshot. Keep it short: while a snapshot is held SQLite cannot fold its
    /// log, and the live run's own writes then pay for the longer one.
    pub fn at_once<T>(&self, read: impl FnOnce(&Self) -> T) -> Result<T, String> {
        self.0.begin_snapshot()?;
        let result = read(self);
        self.0.end_snapshot()?;
        Ok(result)
    }
    /// Every recorded run, oldest first.
    pub fn run_ids(&self) -> Result<Vec<i64>, String> {
        self.0.run_ids()
    }
    pub fn run(&self, id: i64) -> Result<paper::RunSummary, String> {
        self.0
            .paper_summary(id)
            .map_err(|e| format!("failed to read strategy run: {}", e.code))
    }
    /// All of a run's markets, newest first.
    pub fn markets(&self, id: i64) -> Result<Vec<paper::MarketReceipt>, String> {
        Engine::readonly_markets(&self.0, &id.to_string())
    }
    /// One page of a run's markets, as `Engine::paper_history`.
    pub fn history(&self, id: i64, before: Option<i64>) -> Result<paper::HistoryPage, String> {
        self.0
            .paper_history(Some(id), before, None)
            .map_err(|e| format!("failed to read strategy history: {}", e.code))
    }
}

static EPHEMERAL_DB_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start,
    Pause,
    Advance,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Stopped,
    Running,
    Paused,
}
impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Running => "running",
            Self::Paused => "paused",
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Record {
    pub id: i64,
    pub status: Status,
    pub tick: i64,
    pub reason: String,
    pub recorded_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WriterSettings {
    pub journal_mode: String,
    pub synchronous: i64,
    pub fullfsync: i64,
    pub checkpoint_fullfsync: i64,
    pub sqlite_version: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Snapshot {
    /// Effective control state; pause takes effect before its recording completes.
    pub running: bool,
    pub pending: usize,
    pub recording_error: Option<String>,
    /// Only committed rows read back from SQLite, newest first.
    pub history: Vec<Record>,
    pub writer_settings: WriterSettings,
}

struct Shared {
    snapshot: Snapshot,
    generation: u64,
    stop_requested: bool,
    paper_busy: bool,
    paper_panicked: bool,
    paper_run_id: Option<i64>,
    paper_summary: Option<paper::RunSummary>,
    paper_context: Option<paper::InputContext>,
    /// Published with `paper_context`: retired scheduled markets, so admission can tell a late
    /// result from a source loss without locking the run.
    paper_retired: Vec<String>,
    /// Published with `paper_context`: observation numbers a quote sent again may keep.
    paper_observations: Vec<(u32, u64)>,
    #[cfg(test)]
    pause_recording_barrier: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    #[cfg(test)]
    paper_publication_barrier: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    #[cfg(test)]
    paper_admission_barrier: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
    #[cfg(test)]
    stop_control_barrier: Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Control(Action),
    Stop,
}
struct Request {
    operation: Operation,
    generation: u64,
    completion: Option<mpsc::Sender<Result<(), String>>>,
}

struct PaperRuntime {
    owner: paper::Owner,
    venue: Box<dyn paper::Venue>,
}

/// Lock ordering (strictly acyclic):
///   `paper_runtime` -> `recorder` -> `shared` -> `paper_fence`
/// (`control_worker` is acquired only outside `paper_runtime` and `recorder`;
/// `paper_idle` is waited on while holding only `shared`.)
pub struct Engine {
    recorder: Arc<Mutex<Recorder>>,
    paper_runtime: Arc<Mutex<PaperRuntime>>,
    paper_idle: Arc<std::sync::Condvar>,
    control_worker: Mutex<Option<(mpsc::SyncSender<Request>, thread::JoinHandle<()>)>>,
    shared: Arc<Mutex<Shared>>,
    paper_fence: Arc<Mutex<paper::Fence>>,
}

fn recording_error(detail: &str) -> String {
    format!(
        "Session stopped: recording failed. The requested change is not confirmed saved. Check free disk space and workspace permissions, close other workspace tools, then quit and reopen Metten. Saved history is retained. Details: {detail}"
    )
}

impl Engine {
    /// The caller selects a local, nonsecret workspace; the renderer cannot select paths.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_with_venue(path, |venue| venue)
    }

    /// Opens a fast throwaway in-memory engine for deterministic replay only (zero disk writes or
    /// fsync). Never use this for persistent paper or live runs.
    pub fn open_ephemeral() -> Result<Self, String> {
        let id = EPHEMERAL_DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let uri = format!(
            "file:metten_ephemeral_{}_{id}?mode=memory&cache=shared",
            std::process::id()
        );
        let (recorder, settings) =
            Recorder::open_ephemeral(&uri).map_err(|e| recording_error(&e))?;
        let venue =
            Box::new(storage::PaperVenue::open_ephemeral(&uri).map_err(|e| recording_error(&e))?);
        Self::finish_open(recorder, settings, venue)
    }

    /// Reads the latest paper run summary from a SQLite workspace strictly read-only, without
    /// acquiring the exclusive workspace lock, running crash recovery, or writing any rows.
    pub fn inspect_readonly_latest(
        path: impl AsRef<Path>,
    ) -> Result<Option<paper::RunSummary>, String> {
        let recorder = Recorder::open_readonly(path.as_ref())?;
        if !recorder.has_paper_tables()? {
            return Ok(None);
        }
        recorder
            .paper_latest()
            .map_err(|e| format!("failed to read strategy run: {}", e.code))
    }

    /// Reads one page of paper history from a SQLite workspace strictly read-only, without
    /// acquiring the exclusive workspace lock, running crash recovery, or writing any rows.
    pub fn inspect_readonly_history(
        path: impl AsRef<Path>,
        run: Option<i64>,
        before: Option<i64>,
    ) -> Result<paper::HistoryPage, String> {
        let recorder = Recorder::open_readonly(path.as_ref())?;
        if !recorder.has_paper_tables()? {
            return Ok(paper::HistoryPage {
                markets: Vec::new(),
                next_cursor: None,
            });
        }
        recorder
            .paper_history(run, before, None)
            .map_err(|e| format!("failed to read strategy history: {}", e.code))
    }

    /// Reads the latest run and all of its recorded markets strictly read-only, propagating any
    /// SQLite read errors instead of truncating totals.
    pub fn inspect_readonly_run_markets(
        path: impl AsRef<Path>,
    ) -> Result<(Option<paper::RunSummary>, Vec<paper::MarketReceipt>), String> {
        let recorder = Recorder::open_readonly(path.as_ref())?;
        if !recorder.has_paper_tables()? {
            return Ok((None, Vec::new()));
        }
        let latest = recorder
            .paper_latest()
            .map_err(|e| format!("failed to read strategy run: {}", e.code))?;
        let rows = match &latest {
            Some(run) => Self::readonly_markets(&recorder, &run.run_id)?,
            None => Vec::new(),
        };
        Ok((latest, rows))
    }

    fn readonly_markets(
        recorder: &Recorder,
        run_id: &str,
    ) -> Result<Vec<paper::MarketReceipt>, String> {
        let run_id = run_id
            .parse::<i64>()
            .map_err(|_| "invalid stored run_id".to_string())?;
        let mut rows = Vec::new();
        let mut cursor = None;
        loop {
            let page = recorder
                .paper_history(Some(run_id), cursor, None)
                .map_err(|e| format!("failed to read strategy history: {}", e.code))?;
            rows.extend(page.markets);
            cursor = page.next_cursor.and_then(|c| c.parse::<i64>().ok());
            if cursor.is_none() {
                return Ok(rows);
            }
        }
    }

    fn readonly_snapshot(path: &Path) -> Result<(Recorder, DatabaseSummary), String> {
        let recorder = Recorder::open_readonly(path)?;
        recorder.begin_snapshot()?;
        let summary = recorder.database_summary()?;
        if summary.schema_version != storage::SCHEMA_VERSION {
            return Err(format!(
                "database schema {} predates this Metten; start it once with this version to upgrade it",
                summary.schema_version
            ));
        }
        Ok((recorder, summary))
    }

    /// Reads every strategy version, run and market from one snapshot, strictly read-only and
    /// without the workspace lock, so a live run is never changed and waits at most as for
    /// `RunReader`.
    pub fn inspect_readonly_workspace(path: impl AsRef<Path>) -> Result<WorkspaceHistory, String> {
        let (recorder, summary) = Self::readonly_snapshot(path.as_ref())?;
        let strategy_error = |e: StrategyFailure| format!("failed to read strategies: {}", e.code);
        let mut strategies = Vec::new();
        let mut before = None;
        loop {
            let StrategyResponse::Versions {
                versions,
                next_cursor,
            } = recorder.strategy_versions(before).map_err(strategy_error)?
            else {
                return Err("failed to read strategies".into());
            };
            for version in versions {
                let id = version
                    .id
                    .parse()
                    .map_err(|_| "invalid stored strategy id".to_string())?;
                let StrategyResponse::Detail { version } =
                    recorder.strategy_detail(id).map_err(strategy_error)?
                else {
                    return Err("failed to read strategies".into());
                };
                strategies.push(StrategyRecord {
                    version,
                    qualification: recorder
                        .paper_qualification(id)
                        .map_err(|e| format!("failed to read qualification: {}", e.code))?,
                });
            }
            before = next_cursor.and_then(|c| c.parse().ok());
            if before.is_none() {
                break;
            }
        }
        strategies.reverse();
        let mut runs = Vec::new();
        for id in recorder.run_ids()? {
            let run = recorder
                .paper_summary(id)
                .map_err(|e| format!("failed to read strategy run: {}", e.code))?;
            let mut markets = Self::readonly_markets(&recorder, &run.run_id)?;
            markets.reverse();
            runs.push((run, markets));
        }
        Ok(WorkspaceHistory {
            summary,
            strategies,
            runs,
        })
    }

    /// Counts what a workspace database holds, strictly read-only; refuses unsupported schemas.
    pub fn inspect_readonly_summary(path: impl AsRef<Path>) -> Result<DatabaseSummary, String> {
        Recorder::open_readonly(path.as_ref())?.database_summary()
    }

    /// Writes a consistent single-file copy of a workspace, even while it is open and writing,
    /// to `to`, which must not exist yet.
    pub fn backup_database(from: impl AsRef<Path>, to: impl AsRef<Path>) -> Result<(), String> {
        storage::copy_database(from.as_ref(), to.as_ref())
    }

    /// Readies a private copy of a backup to become a workspace: upgrades its schema, checks its
    /// accounting, stops every run, keeps unresolved purchases and blocks live starts.
    pub fn prepare_restored(path: impl AsRef<Path>) -> Result<(), String> {
        let (mut recorder, _) = Recorder::open(path.as_ref())?;
        recorder
            .paper_validate_balances()
            .map_err(|_| "its account records do not add up".to_string())?;
        recorder
            .paper_restore_disputes()
            .map_err(|_| "its dispute history could not be kept".to_string())?;
        recorder.fence_restored()
    }

    /// Holds a workspace database closed to every other Metten process until dropped.
    pub fn lock_workspace(path: impl AsRef<Path>) -> Result<WorkspaceLock, String> {
        WorkspaceLock::acquire(path.as_ref())
    }

    /// Opens with the workspace's controlled paper venue, which `wrap` may observe or interrupt
    /// (tests and the packaged check lose replies or exit around it).
    pub fn open_with_venue(
        path: impl AsRef<Path>,
        wrap: impl FnOnce(Box<dyn paper::Venue>) -> Box<dyn paper::Venue>,
    ) -> Result<Self, String> {
        let (recorder, settings) =
            Recorder::open(path.as_ref()).map_err(|e| recording_error(&e))?;
        let venue = wrap(Box::new(
            storage::PaperVenue::open(path.as_ref()).map_err(|e| recording_error(&e))?,
        ));
        Self::finish_open(recorder, settings, venue)
    }

    fn finish_open(
        mut recorder: Recorder,
        settings: WriterSettings,
        mut venue: Box<dyn paper::Venue>,
    ) -> Result<Self, String> {
        recorder.paper_validate_balances().map_err(|_| {
            recording_error(
                "Paper account integrity could not be established. Saved records are retained.",
            )
        })?;
        recorder
            .paper_restore_disputes()
            .map_err(|_| recording_error("Paper dispute history could not be retained."))?;
        recorder
            .paper_stop_all()
            .map_err(|_| recording_error("Paper stopped boundary was not confirmed."))?;
        let recorder = Arc::new(Mutex::new(recorder));
        // Crash recovery looks up unconfirmed purchases without sending; runs stay stopped. A
        // failure leaves the attempt unconfirmed and its run visibly unresolved.
        let _ = paper::reconcile(&recorder, venue.as_mut(), None, "restart");
        let (history, initial_paper) = {
            let mut recorder = recorder
                .lock()
                .map_err(|_| recording_error("Recorder unavailable."))?;
            recorder
                .paper_apply_deferred(None, 0)
                .map_err(|_| recording_error("Deferred settlement could not be recorded."))?;
            let previous = recorder.latest().map_err(|e| recording_error(&e))?;
            let tick = previous.first().map_or(0, |r| r.tick);
            // Every open records a stopped boundary, including after an unexpected exit.
            let history = recorder
                .append(Status::Stopped, tick, "Workspace opened — stopped")
                .map_err(|e| recording_error(&e))?;
            let initial_paper = recorder
                .paper_latest()
                .map_err(|_| recording_error("Paper state could not be read."))?;
            (history, initial_paper)
        };
        let shared = Arc::new(Mutex::new(Shared {
            snapshot: Snapshot {
                running: false,
                pending: 0,
                recording_error: None,
                history,
                writer_settings: settings,
            },
            generation: 0,
            stop_requested: false,
            paper_busy: false,
            paper_panicked: false,
            paper_run_id: initial_paper.as_ref().and_then(|r| r.run_id.parse().ok()),
            paper_summary: initial_paper,
            paper_context: None,
            paper_retired: Vec::new(),
            paper_observations: Vec::new(),
            #[cfg(test)]
            pause_recording_barrier: None,
            #[cfg(test)]
            paper_publication_barrier: None,
            #[cfg(test)]
            paper_admission_barrier: None,
            #[cfg(test)]
            stop_control_barrier: None,
        }));
        let paper_runtime = Arc::new(Mutex::new(PaperRuntime {
            owner: paper::Owner::new(),
            venue,
        }));
        let paper_idle = Arc::new(std::sync::Condvar::new());
        let paper_fence = Arc::new(Mutex::new(paper::Fence::default()));
        Ok(Self {
            recorder,
            paper_runtime,
            paper_idle,
            control_worker: Mutex::new(None),
            shared,
            paper_fence,
        })
    }

    fn execute_control_request(
        request: Request,
        state: &Arc<Mutex<Shared>>,
        writer: &Arc<Mutex<Recorder>>,
        paper_runtime: &Arc<Mutex<PaperRuntime>>,
        paper_idle: &Arc<std::sync::Condvar>,
    ) -> bool {
        let stopping = request.operation == Operation::Stop;
        let Request {
            operation,
            generation,
            completion,
        } = request;
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let (tick, failed) = {
                let state = state.lock().expect("engine state poisoned");
                (
                    state.snapshot.history[0].tick,
                    state.snapshot.recording_error.is_some(),
                )
            };
            if failed && !stopping {
                state
                    .lock()
                    .expect("engine state poisoned")
                    .snapshot
                    .pending -= 1;
                return (false, None);
            }
            #[cfg(test)]
            if operation == Operation::Control(Action::Pause) {
                let barrier = state.lock().unwrap().pause_recording_barrier.take();
                if let Some((entered, resume)) = barrier {
                    entered.send(()).unwrap();
                    resume.recv().unwrap();
                }
            }
            let (status, tick, reason) = match operation {
                Operation::Control(Action::Start) => {
                    (Status::Running, tick, "Controlled session started")
                }
                Operation::Control(Action::Pause) => {
                    (Status::Paused, tick, "Controlled session paused")
                }
                Operation::Control(Action::Advance) => (
                    Status::Running,
                    tick.checked_add(1).unwrap_or(-1),
                    "Test clock advanced one second",
                ),
                Operation::Stop => (Status::Stopped, tick, "Workspace closed — stopped"),
            };
            let (paper_stopped, panicked) = if stopping {
                // Wait for any already-admitted paper job to finish before stopping, preserving
                // FIFO order without holding `paper_runtime` while waiting.
                let already_panicked = {
                    let mut s = state.lock().expect("engine state poisoned");
                    while s.paper_busy && !s.paper_panicked {
                        s = paper_idle.wait(s).expect("engine state poisoned");
                    }
                    s.paper_panicked
                };
                if already_panicked {
                    (None, true)
                } else {
                    match paper_runtime.lock() {
                        Ok(mut rt) => {
                            if state.lock().expect("engine state poisoned").paper_panicked {
                                (None, true)
                            } else {
                                let PaperRuntime { owner, venue } = &mut *rt;
                                (Some(owner.stop(writer, venue.as_mut())), false)
                            }
                        }
                        Err(_) => (None, true),
                    }
                }
            } else {
                (None, false)
            };
            if panicked {
                let mut s = state.lock().expect("engine state poisoned");
                s.snapshot.pending -= 1;
                s.stop_requested = false;
                return (
                    false,
                    Some(Err(
                        "Quit canceled: recorder unavailable. Reopen Metten after checking the workspace."
                            .to_string(),
                    )),
                );
            }
            let mut recorder = writer.lock().expect("recorder poisoned");
            let mut result = if let Some(paper_stopped) = paper_stopped {
                paper_stopped
                    .map_err(|_| "Paper stopped state is not confirmed saved.".to_string())
                    .and_then(|()| {
                        recorder
                            .latest()
                            .and_then(|rows| recorder.append(status, rows[0].tick, reason))
                    })
            } else if tick < 0 {
                Err("The test clock reached its supported limit.".into())
            } else {
                recorder.append(status, tick, reason)
            };
            // A stop is only confirmed once it can be read back: the run's last state is what
            // everyone is shown from here on.
            let mut stopped_paper = None;
            if stopping {
                match recorder.paper_latest() {
                    Ok(latest) => stopped_paper = Some(latest),
                    Err(_) if result.is_ok() => {
                        result = Err("The stopped paper state cannot be read.".into());
                    }
                    Err(_) => (),
                }
            }
            let reply_result = result.as_ref().map(|_| ()).map_err(|error| {
                let error = recording_error(error);
                if stopping {
                    format!("Quit canceled. {error} After fixing the problem, try Quit again.")
                } else {
                    error
                }
            });
            let mut s = state.lock().expect("engine state poisoned");
            s.snapshot.pending -= 1;
            if let Some(latest) = stopped_paper {
                s.paper_summary = latest;
            } else if let Some(kept) = s.paper_summary.as_mut() {
                recorder.paper_show_unsaved_stop(kept);
            }
            match result {
                Ok(history) => {
                    s.snapshot.history = history;
                    if stopping {
                        s.snapshot.recording_error = None;
                    }
                    if s.generation == generation {
                        s.snapshot.running = status == Status::Running;
                    }
                }
                Err(_) => {
                    if stopping {
                        s.stop_requested = false;
                    }
                    s.snapshot.running = false;
                    s.snapshot.recording_error = reply_result.as_ref().err().cloned();
                }
            }
            drop(s);
            let stopped = stopping && reply_result.is_ok();
            (stopped, Some(reply_result))
        }));
        match outcome {
            Ok((stopped, reply_result)) => {
                if let (Some(reply), Some(res)) = (completion, reply_result) {
                    let _ = reply.send(res);
                }
                stopped
            }
            Err(_) => {
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                s.snapshot.pending = s.snapshot.pending.saturating_sub(1);
                if stopping {
                    s.stop_requested = false;
                    s.paper_panicked = true;
                    paper_idle.notify_all();
                }
                drop(s);
                if let Some(reply) = completion {
                    let _ = reply.send(Err(
                        "Quit canceled: recorder unavailable. Reopen Metten after checking the workspace."
                            .to_string(),
                    ));
                }
                false
            }
        }
    }

    fn ensure_control_worker(&self) -> Result<mpsc::SyncSender<Request>, String> {
        let mut worker = self
            .control_worker
            .lock()
            .map_err(|_| "Engine closed".to_string())?;
        if let Some((sender, _)) = worker.as_ref() {
            return Ok(sender.clone());
        }
        let (sender, receiver) = mpsc::sync_channel::<Request>(8);
        let state = self.shared.clone();
        let writer = self.recorder.clone();
        let paper_runtime = self.paper_runtime.clone();
        let paper_idle = self.paper_idle.clone();
        let handle = thread::Builder::new()
            .name("metten-recorder".into())
            .spawn(move || {
                for request in receiver {
                    if Self::execute_control_request(
                        request,
                        &state,
                        &writer,
                        &paper_runtime,
                        &paper_idle,
                    ) {
                        break;
                    }
                }
            })
            .map_err(|e| e.to_string())?;
        let out = sender.clone();
        *worker = Some((sender, handle));
        Ok(out)
    }

    /// Acceptance means queued, never saved. Observe pending/error and committed history.
    pub fn request(&self, action: Action) -> Result<(), String> {
        self.enqueue(Operation::Control(action), None)
    }

    /// Stop immediately, then wait for the saved stop. Call off the desktop event thread.
    /// On failure the engine stays stopped and this operation may be retried.
    pub fn stop_and_save(&self) -> Result<(), String> {
        self.fence_paper_quit();
        // Hold `control_worker` while checking whether a worker exists and (if not) setting
        // `stop_requested = true`, so a concurrent `Engine::request` cannot spawn a worker and
        // enqueue a control row after `stop_and_save` has chosen the direct path.
        let generation = {
            let worker = self
                .control_worker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if worker.is_some() {
                drop(worker);
                let (reply, result) = mpsc::channel();
                self.enqueue(Operation::Stop, Some(reply))?;
                return result.recv().map_err(|_| {
                    "Quit canceled: recorder unavailable. Reopen Metten after checking the workspace."
                        .to_string()
                })?;
            }
            #[cfg(test)]
            {
                let barrier = self
                    .shared
                    .lock()
                    .ok()
                    .and_then(|mut s| s.stop_control_barrier.take());
                if let Some((entered, proceed)) = barrier {
                    let _ = entered.send(());
                    let _ = proceed.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
            let mut state = self
                .shared
                .lock()
                .map_err(|_| "Engine unavailable. Quit and reopen Metten.".to_string())?;
            if state.stop_requested {
                return Err("The session is stopping or closed.".into());
            }
            state.snapshot.running = false;
            state.generation += 1;
            state.stop_requested = true;
            state.snapshot.pending += 1;
            state.generation
        };
        let (reply, result) = mpsc::channel();
        let request = Request {
            operation: Operation::Stop,
            generation,
            completion: Some(reply),
        };
        Self::execute_control_request(
            request,
            &self.shared,
            &self.recorder,
            &self.paper_runtime,
            &self.paper_idle,
        );
        result.recv().map_err(|_| {
            "Quit canceled: recorder unavailable. Reopen Metten after checking the workspace."
                .to_string()
        })?
    }

    fn enqueue(
        &self,
        operation: Operation,
        completion: Option<mpsc::Sender<Result<(), String>>>,
    ) -> Result<(), String> {
        let sender = self.ensure_control_worker()?;
        let mut state = self
            .shared
            .lock()
            .map_err(|_| "Engine unavailable. Quit and reopen Metten.".to_string())?;
        if state.stop_requested {
            return Err("The session is stopping or closed.".into());
        }
        if matches!(
            operation,
            Operation::Control(Action::Pause) | Operation::Stop
        ) {
            state.snapshot.running = false;
            state.generation += 1;
        }
        if operation != Operation::Stop
            && let Some(error) = &state.snapshot.recording_error
        {
            return Err(error.clone());
        }
        if state.snapshot.pending > 0
            && !matches!(
                operation,
                Operation::Control(Action::Pause) | Operation::Stop
            )
        {
            return Err("Wait for recording to finish.".into());
        }
        match operation {
            Operation::Control(Action::Start) if state.snapshot.running => {
                return Err("The session is already running.".into());
            }
            Operation::Control(Action::Advance) if !state.snapshot.running => {
                return Err("Start the controlled session before advancing the clock.".into());
            }
            _ => (),
        }
        let request = Request {
            operation,
            generation: state.generation,
            completion,
        };
        sender.try_send(request).map_err(|_| {
            "Controls are busy. The session remains paused; wait for recording to finish."
                .to_string()
        })?;
        if operation == Operation::Stop {
            state.stop_requested = true;
        }
        state.snapshot.pending += 1;
        Ok(())
    }

    pub fn fence_paper_quit(&self) {
        let mut fence = self.paper_fence.lock().unwrap_or_else(|e| e.into_inner());
        fence.quit = true;
        fence.paused = true;
        fence.generation = fence.generation.saturating_add(1);
    }

    /// Pauses purchases now and in every later run, with or without a run open. Releasing the
    /// hold leaves an open run paused: it still needs its own Resume, which a hold outranks.
    pub fn hold_paper(&self, held: bool) {
        let mut fence = self.paper_fence.lock().unwrap_or_else(|e| e.into_inner());
        fence.held = held;
        if held {
            fence.paused = true;
            fence.generation = fence.generation.saturating_add(1);
        }
    }
    pub fn paper_held(&self) -> bool {
        self.paper_fence
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .held
    }

    pub fn paper_start(&self, start: paper::Start) -> Result<paper::Reply, paper::Failure> {
        self.paper_job(paper::Job::Start(start, false), None)
    }
    #[cfg(test)]
    fn fixture_live_start(&self, start: paper::Start) -> Result<paper::Reply, paper::Failure> {
        self.paper_job(paper::Job::Start(start, true), None)
    }

    #[cfg(test)]
    fn fixture_live_funds(&self, run: i64, funds: paper::LiveFunds) -> Result<(), paper::Failure> {
        self.paper_job(paper::Job::FixtureFunds(run, funds), None)
            .map(|_| ())
    }

    /// Reopens the latest stopped observed paper run, only to watch the exits of a holding it left
    /// in a market still open `at_ms` after its Go. `stopped_context` when it left none.
    pub fn paper_reopen(&self, run: i64, at_ms: u64) -> Result<paper::Reply, paper::Failure> {
        self.paper_job(paper::Job::Reopen(run, at_ms), None)
    }

    pub fn paper_input(&self, input: paper::Input) -> Result<paper::Reply, paper::Failure> {
        self.paper_job(paper::Job::Input(Arc::new(input), false, None), None)
    }
    pub fn paper_context(&self, run: i64) -> Result<paper::InputContext, paper::Failure> {
        self.paper_job(paper::Job::Context(run), None)?
            .context
            .ok_or_else(|| paper::Failure::new("stopped_context"))
    }
    pub fn paper_control(
        &self,
        run: i64,
        control: paper::Control,
    ) -> Result<paper::Reply, paper::Failure> {
        let generation = self.fence_paper_control(run, control)?;
        self.paper_job(paper::Job::Control(run, control), Some(generation))
    }
    pub fn paper_resume_admitted(
        &self,
        run: i64,
        generation: u64,
    ) -> Result<paper::Reply, paper::Failure> {
        self.fence_paper_control(run, paper::Control::Resume)?;
        self.paper_job(
            paper::Job::Control(run, paper::Control::Resume),
            Some(generation),
        )
    }
    pub fn fence_paper_control(
        &self,
        run: i64,
        control: paper::Control,
    ) -> Result<u64, paper::Failure> {
        {
            let state = self
                .shared
                .lock()
                .map_err(|_| paper::Failure::new("unconfirmed"))?;
            if state.paper_run_id != Some(run) {
                return Err(paper::Failure::new("stale_run"));
            }
            let mut fence = self.paper_fence.lock().unwrap_or_else(|e| e.into_inner());
            match control {
                paper::Control::Pause => {
                    fence.paused = true;
                    fence.generation = fence.generation.saturating_add(1);
                }
                paper::Control::StopAfterMarket => {
                    fence.stop_after_market = true;
                    fence.generation = fence.generation.saturating_add(1);
                }
                paper::Control::Resume => (),
            }
            Ok(fence.generation)
        }
    }
    pub fn paper_check_settlement(&self, run: i64) -> Result<paper::Reply, paper::Failure> {
        self.paper_check_settlement_with(run, Vec::new())
    }
    /// Explicit settlement check of a stopped observed run with final results read after close.
    pub fn paper_check_settlement_with(
        &self,
        run: i64,
        results: Vec<paper::SettlementManifestEntry>,
    ) -> Result<paper::Reply, paper::Failure> {
        self.paper_job(paper::Job::CheckSettlement(run, results), None)
    }
    /// Up to 64 confirmed holdings of `run` without a settlement whose market closed by
    /// `through_ms` after Go, oldest first after the market `after` (a cursor, so newer holdings
    /// are reached past 64 older ones): (market, contract, close ms after Go).
    pub fn paper_unsettled(
        &self,
        run: i64,
        through_ms: i64,
        after: Option<&str>,
    ) -> Result<Vec<(String, String, u64)>, paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_unsettled(run, through_ms, after)
    }
    /// The open run's current binding catalog, including markets it has discovered.
    pub fn paper_catalog(
        &self,
        run: i64,
    ) -> Result<Vec<strategy::BindingDescriptor>, paper::Failure> {
        Ok(self.paper_job(paper::Job::Context(run), None)?.bindings)
    }
    pub fn paper_summary(&self, run: i64) -> Result<paper::RunSummary, paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_summary(run)
    }
    pub fn paper_effective(&self) -> (bool, bool, u64) {
        let fence = self.paper_fence.lock().unwrap_or_else(|e| e.into_inner());
        (
            fence.purchases_blocked() || fence.quit,
            fence.stop_after_market,
            fence.generation,
        )
    }
    pub fn paper_latest(&self) -> Result<Option<paper::RunSummary>, paper::Failure> {
        Ok(self
            .shared
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_summary
            .clone())
    }
    pub fn paper_qualification(
        &self,
        version: i64,
    ) -> Result<Option<paper::Qualification>, paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_qualification(version)
    }
    pub fn paper_history(
        &self,
        run: Option<i64>,
        before: Option<i64>,
    ) -> Result<paper::HistoryPage, paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_history(run, before, None)
    }
    pub fn paper_market(
        &self,
        run: i64,
        market: i64,
    ) -> Result<paper::MarketReceipt, paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_history(Some(run), None, Some(market))?
            .markets
            .into_iter()
            .next()
            .ok_or_else(|| paper::Failure::new("not_found"))
    }
    pub fn paper_evidence(
        &self,
        run: i64,
        market: i64,
        before: Option<i64>,
    ) -> Result<paper::EvidencePage, paper::Failure> {
        self.paper_market(run, market)?;
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_evidence(run, market, before)
    }

    /// Saves the stop of a run that ended while the workspace could not be written; nothing when
    /// every stop is saved. Until it is, the run's summaries say that it has ended.
    pub fn paper_save_stop(&self) -> Result<(), paper::Failure> {
        self.recorder
            .lock()
            .map_err(|_| paper::Failure::new("storage"))?
            .paper_save_stop()
    }

    /// The latest run as saved, or as last shown when it cannot be read but is known to have ended.
    fn latest_paper(&self, recorder: &Recorder) -> Option<paper::RunSummary> {
        recorder.paper_latest().ok().flatten().or_else(|| {
            let mut shown = self.shared.lock().unwrap().paper_summary.clone()?;
            recorder
                .paper_show_unsaved_stop(&mut shown)
                .then_some(shown)
        })
    }

    fn paper_job(
        &self,
        mut job: paper::Job,
        admitted_generation: Option<u64>,
    ) -> Result<paper::Reply, paper::Failure> {
        let admitted_generation = {
            let mut state = self
                .shared
                .lock()
                .map_err(|_| paper::Failure::new("unconfirmed"))?;
            let quit = self
                .paper_fence
                .lock()
                .map_err(|_| paper::Failure::new("unconfirmed"))?
                .quit;
            if state.stop_requested || quit {
                return Err(paper::Failure::new("stopped_context"));
            }
            let revocation = matches!(&job, paper::Job::Input(input, ..)
                if state.paper_context.as_ref().is_some_and(|current| input.revokes(current, &state.paper_retired)));
            if let paper::Job::Input(_, loss, _) = &mut job {
                *loss = revocation;
            }
            if revocation {
                let mut fence = self
                    .paper_fence
                    .lock()
                    .map_err(|_| paper::Failure::new("unconfirmed"))?;
                fence.source_losses = fence.source_losses.saturating_add(1);
                fence.generation = fence.generation.saturating_add(1);
                fence.input_stopped |= state.paper_busy;
            }
            if state.paper_busy || state.paper_panicked || state.snapshot.pending >= 8 {
                if revocation {
                    self.paper_fence
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .input_stopped = true;
                }
                return Err(paper::Failure::new("busy"));
            }
            if let paper::Job::Input(input, _, canonical) = &mut job {
                *canonical = input.validate_canonical()?;
                input.resent(&state.paper_observations)?;
            }
            if let paper::Job::Start(start, _) = &job {
                start.validate()?;
            }
            let generation = match admitted_generation {
                Some(g) => g,
                None => {
                    self.paper_fence
                        .lock()
                        .map_err(|_| paper::Failure::new("unconfirmed"))?
                        .generation
                }
            };
            state.paper_busy = true;
            generation
        };
        let executed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let starting = matches!(&job, paper::Job::Start(..) | paper::Job::Reopen(..));
            let resuming = matches!(&job, paper::Job::Control(_, paper::Control::Resume));
            let is_input = matches!(&job, paper::Job::Input(..));
            #[cfg(test)]
            {
                let barrier = self.shared.lock().unwrap().paper_admission_barrier.take();
                if let Some((entered, proceed)) = barrier {
                    let _ = entered.send(());
                    let _ = proceed.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
            let mut rt = self.paper_runtime.lock().expect("paper runtime poisoned");
            let mut result = {
                let PaperRuntime { owner, venue } = &mut *rt;
                owner.handle(job, &self.recorder, venue.as_mut(), &self.paper_fence)
            };
            #[cfg(test)]
            {
                let barrier = self.shared.lock().unwrap().paper_publication_barrier.take();
                if let Some((entered, proceed)) = barrier {
                    let _ = entered.send(());
                    let _ = proceed.recv_timeout(std::time::Duration::from_secs(5));
                }
            }
            let created_context = result
                .as_ref()
                .is_ok_and(|reply| starting && reply.created_context);
            if result.is_ok() && (created_context || resuming) {
                let mut fence = self.paper_fence.lock().unwrap();
                if fence.generation == admitted_generation
                    && !fence.quit
                    && (!fence.input_stopped || created_context)
                {
                    fence.paused = fence.held;
                    fence.source_losses = 0;
                    if created_context {
                        fence.stop_after_market = false;
                        fence.input_stopped = false;
                    }
                }
            }
            let mut confirmed = if is_input
                && let Ok(reply) = &result
                && reply.context.is_some()
            {
                #[cfg(debug_assertions)]
                {
                    let latest = self
                        .recorder
                        .lock()
                        .expect("recorder poisoned")
                        .paper_latest()
                        .ok()
                        .flatten();
                    assert_eq!(latest.as_ref(), Some(&reply.summary));
                }
                Some(reply.summary.clone())
            } else {
                self.latest_paper(&self.recorder.lock().expect("recorder poisoned"))
                    // An open-context reply already contains committed current-run state.
                    // A historical reply cannot replace the current admission context.
                    .or_else(|| {
                        result
                            .as_ref()
                            .ok()
                            .filter(|reply| reply.context.is_some())
                            .map(|reply| reply.summary.clone())
                    })
            };
            let mut revocation_recorded = false;
            // Admission and idle publication share this lock so a Busy revocation cannot be missed.
            loop {
                let mut shared = self.shared.lock().unwrap();
                let must_stop = self.paper_fence.lock().unwrap().input_stopped;
                if must_stop && !revocation_recorded {
                    drop(shared);
                    let mut recorder = self.recorder.lock().expect("recorder poisoned");
                    if let Err(error) = rt.owner.revoke_input(&mut recorder) {
                        result = Err(error);
                    }
                    confirmed = self.latest_paper(&recorder);
                    if let Ok(reply) = &mut result
                        && let Some(summary) = &confirmed
                        && reply.summary.run_id == summary.run_id
                    {
                        reply.summary = summary.clone();
                        reply.context = None;
                    }
                    revocation_recorded = true;
                    continue;
                }
                if let Ok(reply) = &mut result {
                    let fence = self.paper_fence.lock().unwrap();
                    reply.effective_paused = fence.purchases_blocked() || fence.quit;
                    reply.effective_generation = fence.generation;
                }
                shared.paper_busy = false;
                if let Some(summary) = confirmed {
                    shared.paper_run_id = summary.run_id.parse().ok();
                    if summary.control_state == "stopped" || summary.control_state == "unresolved" {
                        shared.paper_context = None;
                    } else if let Ok(reply) = &result
                        && reply.summary.run_id == summary.run_id
                    {
                        shared.paper_context = reply.context;
                        shared.paper_retired = reply.retired.clone();
                        shared.paper_observations = reply.observations.clone();
                    }
                    shared.paper_summary = Some(summary);
                }
                if shared.stop_requested {
                    self.paper_idle.notify_all();
                }
                break;
            }
            result
        }));
        match executed {
            Ok(result) => result,
            Err(_) => {
                // Keep `paper_busy = true` and mark `paper_panicked = true` so this engine
                // permanently refuses every later paper job and never reports a clean stop.
                self.paper_fence
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .paused = true;
                let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                shared.paper_panicked = true;
                self.paper_idle.notify_all();
                Err(paper::Failure::new("unconfirmed"))
            }
        }
    }

    /// All writes revalidate the exact reviewed bytes under the fixed format-2 meaning.
    pub fn strategies(
        &self,
        request: StrategyRequest,
    ) -> Result<StrategyResponse, StrategyFailure> {
        self.strategies_unless_quitting(request, &std::sync::atomic::AtomicBool::new(false))
    }

    /// Recheck shutdown after validation and storage admission, immediately before a write.
    pub fn strategies_unless_quitting(
        &self,
        request: StrategyRequest,
        quitting: &std::sync::atomic::AtomicBool,
    ) -> Result<StrategyResponse, StrategyFailure> {
        let response = match request {
            StrategyRequest::Preview { json } => match ValidatedStrategy::parse(&json) {
                Ok(rules) => StrategyResponse::Preview {
                    format_revision: 2,
                    meaning_id: "metten_rules_2",
                    explanation: rules.explanation().into(),
                    requirements: rules.requirements().clone(),
                    notice: "Rule support only. Source access is unverified; no trading is connected.",
                },
                Err(errors) => StrategyResponse::RuleErrors {
                    truncated: errors.len() > 20,
                    errors: errors.into_iter().take(20).collect(),
                },
            },
            StrategyRequest::Save {
                json,
                reviewed_json,
            } => {
                if json != reviewed_json {
                    return Err(StrategyFailure::new("not_reviewed"));
                }
                let rules = match ValidatedStrategy::parse(&json) {
                    Ok(rules) => rules,
                    Err(errors) => {
                        return Ok(StrategyResponse::RuleErrors {
                            truncated: errors.len() > 20,
                            errors: errors.into_iter().take(20).collect(),
                        });
                    }
                };
                let mut recorder = self
                    .recorder
                    .lock()
                    .map_err(|_| StrategyFailure::new("storage"))?;
                if quitting.load(std::sync::atomic::Ordering::SeqCst) {
                    return Err(StrategyFailure::new("quitting"));
                }
                StrategyResponse::Saved {
                    version: recorder.save_strategy(&rules)?,
                }
            }
            StrategyRequest::List { before_id } => self
                .recorder
                .lock()
                .map_err(|_| StrategyFailure::new("storage"))?
                .strategy_versions(before_id)?,
            StrategyRequest::Detail { version_id } => self
                .recorder
                .lock()
                .map_err(|_| StrategyFailure::new("storage"))?
                .strategy_detail(version_id)?,
        };
        if serde_json::to_vec(&response)
            .map_err(|_| StrategyFailure::new("storage"))?
            .len()
            > STRATEGY_DETAIL_BYTES
        {
            return Err(StrategyFailure::new("resource_limit"));
        }
        Ok(response)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.shared
            .lock()
            .expect("engine state poisoned")
            .snapshot
            .clone()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.fence_paper_quit();
        if let Ok(mut worker) = self.control_worker.lock()
            && let Some((sender, handle)) = worker.take()
        {
            drop(sender);
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use crate::{paper::*, sources as src, strategy as rules};
    fn price(text: &str) -> rules::Decimal {
        rules::Decimal::parse(text).unwrap()
    }
    mod fixture {
        include!("../tests/support/paper.rs");
    }
    use fixture::Driver;
    fn learning_paper_start(engine: &Engine) -> paper::Start {
        fixture::scenario(fixture::saved(engine))
    }
    #[test]
    fn refused_loss_after_start_summary_read_failure_blocks_until_resume_or_new_run() {
        for new_run in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
            engine
                .recorder
                .lock()
                .unwrap()
                .fail_next_paper_latest
                .set(true);
            let mut driver = Driver::start(&engine);
            assert!(!engine.recorder.lock().unwrap().fail_next_paper_latest.get());
            // Refused before source apply, so only admission can remember the reported loss.
            assert_eq!(
                engine
                    .paper_input(kalshi_loss(driver.context, 0, 0))
                    .unwrap_err()
                    .code,
                "range"
            );
            assert!(engine.paper_effective().0);
            driver.prepare();
            driver.input(61000, Payload::Book(driver.book(100_000_000)));
            let market = &engine
                .paper_history(Some(driver.context.run_id), None)
                .unwrap()
                .markets[0];
            assert_eq!(market.attempt_count, "0");
            assert_eq!(driver.summary.cash, "10000000000");
            assert!(engine.paper_effective().0);
            if new_run {
                engine
                    .paper_control(driver.context.run_id, Control::StopAfterMarket)
                    .unwrap();
                driver.input(901000, Payload::Advance);
                let mut start = fixture::scenario(fixture::saved(&engine));
                start.start_uuid.replace_range(35.., "2");
                let reply = engine.paper_start(start).unwrap();
                assert_ne!(reply.context.unwrap().run_id, driver.context.run_id);
                assert!(!reply.effective_paused);
                driver = Driver {
                    engine: &engine,
                    context: reply.context.unwrap(),
                    ordinal: 0,
                    summary: reply.summary,
                };
                driver.prepare();
                driver.input(61000, Payload::Book(driver.book(100_000_000)));
            } else {
                let reply = engine
                    .paper_control(driver.context.run_id, Control::Resume)
                    .unwrap();
                assert!(!reply.effective_paused);
                driver.context = reply.context.unwrap();
                driver.observe(62000, 2, "80", "25");
                driver.input(
                    62000,
                    Payload::Book(driver.side_book(rules::Side::No, "25", 2, 62000, 100_000_000)),
                );
            }
            let history = engine
                .paper_history(Some(driver.context.run_id), None)
                .unwrap();
            assert_eq!(history.markets[0].attempt_count, "1");
            assert_eq!(history.markets[0].filled_quantity.as_deref(), Some("10"));
        }
    }

    #[test]
    fn valid_loss_after_start_summary_read_failure_is_applied_and_blocks_purchases() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        engine
            .recorder
            .lock()
            .unwrap()
            .fail_next_paper_latest
            .set(true);
        let mut driver = Driver::start(&engine);
        assert!(!engine.recorder.lock().unwrap().fail_next_paper_latest.get());
        let before = driver.context;
        let loss = kalshi_loss(before, 1, 0);
        driver.input(0, loss.payload);
        assert!(driver.context.generation > before.generation);
        assert_ne!(
            driver.context.tokens[src::Stream::Book as usize],
            before.tokens[src::Stream::Book as usize]
        );
        // The applied loss leaves no admission block: source state now owns the interruption.
        assert!(!engine.paper_effective().0);
        // Reconnect, establish qualifying evidence, then verify another applied loss prevents a buy.
        driver.prepare();
        let loss = kalshi_loss(driver.context, driver.ordinal + 1, 61000);
        driver.input(61000, loss.payload);
        driver.input(61000, Payload::Book(driver.book(100_000_000)));
        let history = engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap();
        assert_eq!(history.markets[0].attempt_count, "0");
        assert_eq!(driver.summary.cash, "10000000000");
        assert!(!engine.paper_effective().0);
    }

    #[test]
    fn historical_start_summary_read_failure_preserves_current_admission_context() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let old = learning_paper_start(&engine);
        let first = engine.paper_start(old.clone()).unwrap();
        engine
            .paper_control(first.context.unwrap().run_id, Control::StopAfterMarket)
            .unwrap();
        let mut fresh = old.clone();
        fresh.start_uuid.replace_range(35.., "2");
        let current = engine.paper_start(fresh).unwrap();
        engine
            .recorder
            .lock()
            .unwrap()
            .fail_next_paper_latest
            .set(true);
        let replay = engine.paper_start(old).unwrap();
        assert_eq!(replay.summary.run_id, first.summary.run_id);
        assert!(replay.context.is_none());
        assert_eq!(
            engine.paper_latest().unwrap().unwrap().run_id,
            current.summary.run_id
        );
        assert_eq!(
            engine
                .paper_input(kalshi_loss(current.context.unwrap(), 0, 0))
                .unwrap_err()
                .code,
            "range"
        );
        assert!(engine.paper_effective().0);
        let reply = engine
            .paper_control(current.context.unwrap().run_id, Control::Resume)
            .unwrap();
        assert!(!reply.effective_paused);
    }

    /// Only paper runs continue a daily account: a live start never names a run to continue, and
    /// a paper start never continues a live run.
    #[test]
    fn a_daily_account_is_continued_only_from_paper_to_paper() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = learning_paper_start(&engine);
        start.settings.limits = Some(DailyLimits {
            maximum_loss: 100 * DOLLAR,
            profit_target: None,
            resume_next_day: false,
        });
        let stopped = |reply: paper::Reply| {
            let run: i64 = reply.summary.run_id.parse().unwrap();
            engine.paper_control(run, Control::StopAfterMarket).unwrap();
            assert_eq!(engine.paper_summary(run).unwrap().control_state, "stopped");
            run
        };
        let paper = stopped(engine.paper_start(start.clone()).unwrap());
        let mut live = start.clone();
        live.start_uuid.replace_range(35.., "2");
        live.continues = Some(paper);
        assert_eq!(
            engine.fixture_live_start(live.clone()).unwrap_err().code,
            "continued_run_live"
        );
        live.continues = None;
        let live = stopped(engine.fixture_live_start(live).unwrap());
        let mut next = start;
        next.start_uuid.replace_range(35.., "3");
        next.continues = Some(live);
        assert_eq!(
            engine.paper_start(next).unwrap_err().code,
            "continued_run_live"
        );
    }
    /// Issue #118: any 15-minute series runs on paper, only BTC 15m may run live, and an hourly
    /// series runs nowhere.
    #[test]
    fn only_the_default_series_starts_live_and_hourly_series_never_start() {
        for (series, on_paper, live) in [
            ("KXBTC15M", true, true),
            ("KXETH15M", true, false),
            ("KXSOL15M", true, false),
            ("KXBTCD", false, false),
            ("KXETHD", false, false),
        ] {
            let json = include_str!("../../../examples/learning.json").replacen(
                '{',
                &format!(r#"{{"series":"{series}","#),
                1,
            );
            for (is_live, allowed) in [(false, on_paper), (true, live)] {
                let dir = tempfile::tempdir().unwrap();
                let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
                let mut start = learning_paper_start(&engine);
                let Ok(StrategyResponse::Saved { version }) =
                    engine.strategies(StrategyRequest::Save {
                        json: json.clone(),
                        reviewed_json: json.clone(),
                    })
                else {
                    panic!("{series} did not save");
                };
                start.strategy_version_id = version.id.parse().unwrap();
                // The scenario's markets are BTC 15m: no other series' strategy may use them.
                if !is_live && series != "KXBTC15M" {
                    assert_eq!(
                        engine.paper_start(start.clone()).unwrap_err().code,
                        "unsupported_input",
                        "{series} on BTC markets"
                    );
                }
                start.settings.limits = Some(DailyLimits {
                    maximum_loss: 100 * DOLLAR,
                    profit_target: None,
                    resume_next_day: false,
                });
                start.scenario_revision = paper::OBSERVED_REVISION.into();
                start.markets.clear();
                start.settlement_manifest.clear();
                start.start_uuid.replace_range(35.., "2");
                let started = if is_live {
                    engine.fixture_live_start(start)
                } else {
                    engine.paper_start(start)
                };
                assert_eq!(
                    started.map(|_| ()).map_err(|e| e.code),
                    if allowed {
                        Ok(())
                    } else {
                        Err("unsupported_input")
                    },
                    "{series} live {is_live}"
                );
            }
        }
    }
    const WITH_EXIT: &str = r#"{"format":2,"name":"Exit","inputs":[
        {"id":"selected_side_ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"},
        {"id":"selected_side_bid","source":"kalshi","instrument":"current_contract","field":"bid","unit":"contract_cents","side":"selected_side"}],
        "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"selected_side_ask"},"comparison":"at_most","right":{"value":"40","unit":"contract_cents"}}}],
        "exits":[{"id":"out","during":{"start_seconds":60,"end_seconds":900},"when":{"type":"compare","left":{"reference":"selected_side_bid"},"comparison":"at_least","right":{"value":"1","unit":"contract_cents"}}}]}"#;
    fn exit_start(engine: &Engine) -> Start {
        let mut start = learning_paper_start(engine);
        let Ok(StrategyResponse::Saved { version }) = engine.strategies(StrategyRequest::Save {
            json: WITH_EXIT.into(),
            reviewed_json: WITH_EXIT.into(),
        }) else {
            panic!("exit strategy did not save");
        };
        start.strategy_version_id = version.id.parse().unwrap();
        start.settings.limits = Some(DailyLimits {
            maximum_loss: 100 * DOLLAR,
            profit_target: None,
            resume_next_day: false,
        });
        start.scenario_revision = paper::OBSERVED_REVISION.into();
        start.markets.clear();
        start.settlement_manifest.clear();
        start.start_uuid.replace_range(35.., "2");
        start
    }
    /// Issue #117: live exits need separate owner authorization, so such a strategy never goes
    /// live, while the same start on paper is accepted.
    #[test]
    fn a_strategy_with_exits_never_starts_live() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let start = exit_start(&engine);
        assert_eq!(
            engine.fixture_live_start(start.clone()).unwrap_err().code,
            "unsupported_input"
        );
        assert!(engine.paper_latest().unwrap().is_none());
        engine.paper_start(start).unwrap();
    }
    /// A Kalshi loss admitted between a sale's saved intent and its dispatch cancels the sale;
    /// a Pause there does not.
    #[test]
    fn a_feed_loss_during_an_exit_fences_it_but_a_pause_does_not() {
        for loss in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let engine = Arc::new(Engine::open(&path).unwrap());
            let mut driver = Driver::from_start(&engine, exit_start(&engine));
            let run = driver.context.run_id;
            driver.source(
                0,
                src::SourceEvent::Connection {
                    provider: src::Provider::Kalshi,
                    token: driver.context.tokens[src::Stream::Book as usize],
                    state: src::Connection::Open,
                },
            );
            let token = driver.context.tokens[src::Stream::Metadata as usize];
            driver.source(
                0,
                src::SourceEvent::RegisterMarket {
                    token,
                    descriptor: crate::strategy::MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: "M".into(),
                        contract_id: "C".into(),
                        open_ms: 1000,
                        close_ms: 901_000,
                    },
                    bindings: vec![],
                    capabilities: vec![],
                },
            );
            driver.source(
                0,
                src::SourceEvent::Metadata {
                    token,
                    market_id: "M".into(),
                    verified: true,
                },
            );
            let quotes = |driver: &Driver, at: u64, ask: Option<u64>| {
                let quoted = driver
                    .engine
                    .paper_catalog(run)
                    .unwrap()
                    .into_iter()
                    .filter(|b| {
                        matches!(
                            b.scope,
                            crate::strategy::BindingScope::Contract {
                                side: rules::Side::Yes,
                                ..
                            }
                        )
                    })
                    .filter(|b| ask.is_none() || b.input_id == "selected_side_ask")
                    .map(|binding| {
                        let value = price(match (ask, binding.input_id.as_str()) {
                            (Some(_), _) => "40",
                            (None, "selected_side_ask") => "60",
                            _ => "38",
                        });
                        let book = Book {
                            source_market_id: "M".into(),
                            source_contract_id: "C".into(),
                            side: rules::Side::Yes,
                            binding_id: binding.binding_id,
                            source_generation: 0,
                            value_transaction: 0,
                            observation_number: ask.unwrap_or(0),
                            ask: value,
                            available_millionths: 10_000_000,
                            accepted_ms: at,
                            valid_until_ms: 901_000,
                        };
                        let update = src::BindingUpdate {
                            binding,
                            unit: rules::RuleUnit::ContractCents,
                            value: Some(match ask {
                                Some(number) => src::ValueUpdate::Observation { number, value },
                                None => src::ValueUpdate::Initialize(value),
                            }),
                            valid_until_ms: Some(901_000),
                        };
                        (update, book)
                    });
                let (updates, books) = quoted.unzip();
                Payload::SourceBook {
                    envelope: src::Envelope {
                        clock: src::Clock {
                            at_ms: at,
                            receipt_ms: at,
                            received_through_ms: at,
                            completed_frontier_ms: driver
                                .summary
                                .last_evaluated_through_ms
                                .parse()
                                .unwrap(),
                        },
                        provider_identity: None,
                        provider_time_utc: None,
                        event: src::SourceEvent::Update {
                            stream: src::Stream::Book,
                            token: driver.context.tokens[src::Stream::Book as usize],
                            updates,
                            coverage: vec![],
                        },
                    },
                    books,
                }
            };
            let first = quotes(&driver, 0, None);
            driver.input(0, first);
            driver.source(
                1000,
                src::SourceEvent::Boundary {
                    market_id: "M".into(),
                },
            );
            let ask = quotes(&driver, 2000, Some(1));
            driver.input(2000, ask);
            let held = driver.summary.cash.clone();
            assert_eq!(held, "9583200000");
            let (entered, at_stop) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            engine.paper_fence.lock().unwrap().dispatch_barrier = Some((entered, proceed));
            let jump = Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 90_000,
                payload: Payload::Advance,
            };
            let worker = engine.clone();
            let jump = thread::spawn(move || worker.paper_input(jump));
            // The sale's intent is committed; its dispatch marker is not.
            at_stop.recv_timeout(Duration::from_secs(5)).unwrap();
            if loss {
                let loss = kalshi_loss(driver.context, driver.ordinal + 2, 90_000);
                assert_eq!(engine.paper_input(loss).unwrap_err().code, "busy");
            } else {
                engine.fence_paper_control(run, Control::Pause).unwrap();
            }
            resume.send(()).unwrap();
            if !loss {
                at_stop.recv_timeout(Duration::from_secs(5)).unwrap();
                resume.send(()).unwrap();
            }
            let reply = jump.join().unwrap().unwrap();
            let sold = rusqlite::Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT state,(SELECT count(*) FROM paper_venue_orders WHERE action='sell') FROM paper_exits",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .unwrap();
            if loss {
                assert_eq!(sold, ("canceled".into(), 0));
                assert_eq!(reply.summary.cash, held);
                assert!(reply.summary.pending_holdings);
            } else {
                assert_eq!(sold, ("full".into(), 1));
                assert!(!reply.summary.pending_holdings);
            }
        }
    }
    /// Issue #99 decision 2: a live run still commits its input record twice per input (the
    /// pending receipt, then its completion); a paper run's quiet inputs write nothing until an
    /// event or the one-second checkpoint.
    #[test]
    fn live_inputs_commit_each_input_while_paper_inputs_wait_for_an_event_or_checkpoint() {
        for live in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let engine = Engine::open(&path).unwrap();
            let mut start = learning_paper_start(&engine);
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            let reply = if live {
                engine.fixture_live_start(start)
            } else {
                engine.paper_start(start)
            }
            .unwrap();
            let mut driver = Driver {
                engine: &engine,
                context: reply.context.unwrap(),
                ordinal: 0,
                summary: reply.summary,
            };
            if live {
                let funds = LiveFunds {
                    cash: 100 * DOLLAR,
                    valid_from: 0,
                    valid_until: 1_000_000,
                };
                engine
                    .fixture_live_funds(driver.context.run_id, funds)
                    .unwrap();
            }
            driver.enter();
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE input_writes(completed INTEGER, pending INTEGER);
                 CREATE TRIGGER log_input_writes AFTER UPDATE OF completed_ordinal,pending_ordinal
                 ON paper_runs BEGIN
                   INSERT INTO input_writes VALUES(NEW.completed_ordinal,NEW.pending_ordinal);
                 END",
            )
            .unwrap();
            let writes = || {
                db.prepare("SELECT completed,pending FROM input_writes ORDER BY rowid")
                    .unwrap()
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                    .unwrap()
                    .map(Result::unwrap)
                    .collect::<Vec<(i64, Option<i64>)>>()
            };
            let first = driver.ordinal + 1;
            for at in [1100, 1200, 1300] {
                driver.input(at, Payload::Advance);
            }
            if live {
                let expected = (first..first + 3)
                    .flat_map(|n| [(n - 1, Some(n)), (n, None)])
                    .collect::<Vec<_>>();
                assert_eq!(writes(), expected);
            } else {
                assert_eq!(writes(), []);
                // The engine still reports the inputs it holds in memory.
                assert_eq!(driver.summary.completed_ordinal, (first + 2).to_string());
                assert_eq!(driver.summary.virtual_frontier_ms, "1300");
                driver.input(2500, Payload::Advance);
                let written = writes();
                assert!(!written.is_empty());
                assert!(
                    written
                        .iter()
                        .all(|(_, pending)| *pending == Some(first + 3) || pending.is_none())
                );
            }
        }
    }

    /// Issue #99 step 4: only observed paper lets an initialized book keep the binding's
    /// observation number. Live and synthetic runs still accept only 0, refused at admission.
    #[test]
    fn live_and_synthetic_runs_accept_only_zero_on_an_initialized_book() {
        for live in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
            let mut start = learning_paper_start(&engine);
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            let reply = if live {
                engine.fixture_live_start(start)
            } else {
                engine.paper_start(start)
            }
            .unwrap();
            let mut driver = Driver {
                engine: &engine,
                context: reply.context.unwrap(),
                ordinal: 0,
                summary: reply.summary,
            };
            // The NO ask of the next market now holds observation 1.
            driver.prepare();
            let resent = |driver: &Driver, number: u64| {
                let book = driver.book(100_000_000);
                Input {
                    context: driver.context,
                    ordinal: driver.ordinal + 1,
                    virtual_ms: 62000,
                    payload: Payload::SourceBook {
                        envelope: src::Envelope {
                            clock: src::Clock {
                                at_ms: 62000,
                                receipt_ms: 62000,
                                received_through_ms: 62000,
                                completed_frontier_ms: 61000,
                            },
                            provider_identity: None,
                            provider_time_utc: None,
                            event: src::SourceEvent::Update {
                                stream: src::Stream::Book,
                                token: driver.context.tokens[src::Stream::Book as usize],
                                updates: vec![src::BindingUpdate {
                                    binding: rules::BindingDescriptor {
                                        binding_id: book.binding_id,
                                        input_id: "selected_side_ask".into(),
                                        scope: rules::BindingScope::Contract {
                                            market_id: book.source_market_id.clone(),
                                            contract_id: book.source_contract_id.clone(),
                                            side: book.side,
                                        },
                                    },
                                    unit: rules::RuleUnit::ContractCents,
                                    value: Some(src::ValueUpdate::Initialize(book.ask)),
                                    valid_until_ms: Some(book.valid_until_ms),
                                }],
                                coverage: vec![],
                            },
                        },
                        books: vec![Book {
                            source_generation: 0,
                            value_transaction: 0,
                            observation_number: number,
                            accepted_ms: 62000,
                            ..book
                        }],
                    },
                }
            };
            assert_eq!(
                engine.paper_input(resent(&driver, 1)).unwrap_err().code,
                "unavailable_evidence",
                "live {live}"
            );
            assert!(
                engine.paper_input(resent(&driver, 0)).is_ok(),
                "live {live}"
            );
        }
    }

    #[test]
    fn live_daily_limit_uses_workspace_results_and_sticky_rollover_permissions() {
        const MIDNIGHT: i64 = 20_779 * 86_400_000;
        for (resume, pause) in [(false, false), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("workspace.sqlite");
            let engine = Engine::open(&path).unwrap();
            let mut paper_start = learning_paper_start(&engine);
            paper_start.go_utc_ms = MIDNIGHT - 1_802_000;
            paper_start.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            let paper_reply = engine.paper_start(paper_start.clone()).unwrap();
            let mut paper = Driver {
                engine: &engine,
                context: paper_reply.context.unwrap(),
                ordinal: 0,
                summary: paper_reply.summary,
            };
            paper.prepare();
            paper.input(61000, Payload::Book(paper.book(100_000_000)));
            paper.input(
                901000,
                Payload::Settlement(paper_start.settlement_manifest.remove(0)),
            );
            assert_eq!(paper.summary.cash, "10736870000");

            let mut start = learning_paper_start(&engine);
            start.start_uuid.replace_range(35.., "2");
            start.go_utc_ms = MIDNIGHT - 1_802_000;
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            start.settlement_manifest[0].winning_side = rules::Side::Yes;
            start.settlement_manifest[0].available_ms = 1_201_000;
            let live_version = start.strategy_version_id;
            let reply = engine.fixture_live_start(start.clone()).unwrap();
            let mut old = Driver {
                engine: &engine,
                context: reply.context.unwrap(),
                ordinal: 0,
                summary: reply.summary,
            };
            assert_eq!(old.summary.daily_risk.as_ref().unwrap().settled_net, "0");
            old.prepare();
            let funds = |cash, valid_until| LiveFunds {
                cash,
                valid_from: 0,
                valid_until,
            };
            engine
                .fixture_live_funds(old.context.run_id, funds(100 * DOLLAR, 61000))
                .unwrap();
            old.input(61000, Payload::Book(old.book(100_000_000)));
            let old_run = old.context.run_id;
            let history = engine.paper_history(Some(old_run), None).unwrap();
            assert_eq!(
                history.markets[0].risk_block.as_deref(),
                Some("funds_unavailable")
            );
            assert_eq!(history.markets[0].attempt_count, "0");
            engine
                .fixture_live_funds(old_run, funds(5 * DOLLAR, 62000))
                .unwrap();
            old.input(61000, Payload::Book(old.book(100_000_000)));
            let history = engine.paper_history(Some(old_run), None).unwrap();
            assert_eq!(
                history.markets[0].risk_block.as_deref(),
                Some("insufficient_funds")
            );
            assert_eq!(history.markets[0].attempt_count, "0");
            engine
                .fixture_live_funds(old_run, funds(100 * DOLLAR, 62000))
                .unwrap();
            old.input(61000, Payload::Book(old.book(100_000_000)));
            assert_eq!(
                old.summary.daily_risk.as_ref().unwrap().pending_holdings,
                "263130000"
            );
            old.input(901000, Payload::Advance);
            assert_eq!(old.summary.control_state, "stopped");

            start.start_uuid.replace_range(35.., "3");
            start.go_utc_ms = MIDNIGHT - 901_000;
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 263130000,
                profit_target: None,
                resume_next_day: resume,
            });
            start.settlement_manifest.clear();
            start.markets[0].open_ms = 1000;
            start.markets[0].close_ms = 901000;
            start.markets[1].open_ms = 901000;
            start.markets[1].close_ms = 1801000;
            let reply = engine.fixture_live_start(start.clone()).unwrap();
            let mut current = Driver {
                engine: &engine,
                context: reply.context.unwrap(),
                ordinal: 0,
                summary: reply.summary,
            };
            assert_eq!(
                current
                    .summary
                    .daily_risk
                    .as_ref()
                    .unwrap()
                    .pending_holdings,
                "263130000"
            );
            current.source(
                0,
                src::SourceEvent::Connection {
                    provider: src::Provider::Kalshi,
                    token: current.context.tokens[src::Stream::Book as usize],
                    state: src::Connection::Open,
                },
            );
            for market in &start.markets {
                current.source(
                    0,
                    src::SourceEvent::Metadata {
                        token: current.context.tokens[src::Stream::Metadata as usize],
                        market_id: market.market_id.clone(),
                        verified: true,
                    },
                );
            }
            current.update(0, true);
            current.source(
                1000,
                src::SourceEvent::Boundary {
                    market_id: start.markets[0].market_id.clone(),
                },
            );
            assert_eq!(current.summary.control_state, "active");
            let early = engine.paper_check_settlement(old_run).unwrap().summary;
            assert!(early.pending_holdings);
            let early = engine
                .paper_summary(current.context.run_id)
                .unwrap()
                .daily_risk
                .unwrap();
            assert_eq!(early.pending_holdings, "263130000");
            assert_eq!(early.stop_reason, None);
            current.input(301000, Payload::Advance);
            engine.paper_check_settlement(old_run).unwrap();
            let run = current.context.run_id;
            let daily = engine.paper_summary(run).unwrap().daily_risk.unwrap();
            assert_eq!(daily.settled_net, "-263130000");
            assert_eq!(daily.pending_holdings, "0");
            assert_eq!(daily.stop_reason, Some("daily_loss".into()));
            engine
                .fixture_live_funds(run, funds(100 * DOLLAR, 1_000_000))
                .unwrap();
            if pause {
                engine.paper_control(run, Control::Pause).unwrap();
            }
            current.source(
                901000,
                src::SourceEvent::Boundary {
                    market_id: start.markets[1].market_id.clone(),
                },
            );
            let history = engine.paper_history(Some(run), None).unwrap();
            let next = history
                .markets
                .iter()
                .find(|r| r.source_market_id == start.markets[1].market_id)
                .unwrap();
            assert_eq!(next.participated, resume && !pause);
            assert_eq!(
                current.summary.daily_risk.as_ref().unwrap().settled_net,
                "0"
            );
            assert_eq!(
                current
                    .summary
                    .daily_risk
                    .as_ref()
                    .unwrap()
                    .stop_reason
                    .is_none(),
                resume && !pause
            );

            drop(engine);
            let reopened = Engine::open(&path).unwrap();
            assert_eq!(
                reopened.paper_summary(run).unwrap().control_state,
                "stopped"
            );
            assert!(reopened.paper_context(run).is_err());
            start.start_uuid.replace_range(35.., "4");
            assert_eq!(
                reopened.fixture_live_start(start).unwrap_err().code,
                "range"
            );
            assert_eq!(
                reopened
                    .paper_summary(old_run)
                    .unwrap()
                    .daily_risk
                    .unwrap()
                    .settled_net,
                "-263130000"
            );
            assert!(
                reopened
                    .paper_qualification(live_version)
                    .unwrap()
                    .is_none()
            );

            // A qualified paper run can still enter on paper when the workspace live ledger
            // would refuse automatic entry on the loss day. The paper ledger stays independent.
            if !resume && !pause {
                let mut authorized = paper_start.clone();
                authorized.settlement_manifest =
                    fixture::scenario(authorized.strategy_version_id).settlement_manifest;
                authorized.start_uuid.replace_range(35.., "5");
                authorized.go_utc_ms = MIDNIGHT - 900_000;
                authorized.auto_transition = true;
                let reply = reopened.paper_start(authorized).unwrap();
                let mut paper = Driver {
                    engine: &reopened,
                    context: reply.context.unwrap(),
                    ordinal: 0,
                    summary: reply.summary,
                };
                paper.enter();
                assert_eq!(paper.summary.control_state, "active");
                assert!(paper.summary.transition_market.is_none());
                let risk = paper.summary.daily_risk.unwrap();
                assert_eq!(risk.mode, "paper");
                assert_eq!(risk.stop_reason, None);
            }
        }
    }

    #[test]
    fn pause_stays_effective_after_start_saves_before_pause_saves() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.sqlite");
        let engine = Engine::open(&path).unwrap();
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (entered, at_pause) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        engine.shared.lock().unwrap().pause_recording_barrier = Some((entered, proceed));
        engine.request(Action::Start).unwrap();
        engine.request(Action::Pause).unwrap();
        lock.execute_batch("ROLLBACK").unwrap();
        at_pause.recv_timeout(Duration::from_secs(5)).unwrap();
        // Start has published; Pause has not begun recording. No timing-based sleep.
        let between_records = engine.snapshot();
        resume.send(()).unwrap();
        engine.stop_and_save().unwrap();
        assert_eq!(between_records.pending, 1);
        assert_eq!(between_records.history[0].status, Status::Running);
        assert!(
            !between_records.running,
            "a saved Start must not undo Pause"
        );
        assert!(
            engine
                .snapshot()
                .history
                .iter()
                .any(|r| r.status == Status::Paused)
        );
    }
    #[test]
    fn late_revocation_publishes_stopped_and_preserves_unresolved_purchase() {
        use paper::*;
        for unresolved in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let engine = Arc::new(Engine::open(&path).unwrap());
            let start = learning_paper_start(&engine);
            let first = engine.paper_start(start).unwrap();
            let context = first.context.unwrap();
            let db = rusqlite::Connection::open(&path).unwrap();
            if unresolved {
                // A possibly sent order the venue cannot find is an unresolved purchase.
                db.execute("INSERT INTO paper_attempts(run_id,paper_market_id,proposal_ordinal,side,quantity,price,available_millionths,evidence_identity,intent_virtual_ms,reserved,dispatched_virtual_ms,state) SELECT run_id,paper_market_id,1,'no',10,25000000,10000000,'{}',0,263130000,0,'dispatched' FROM paper_markets WHERE run_id=?1 AND source_market_id='KXBTC15M-PAPER-NEXT'",[context.run_id]).unwrap();
                db.execute(
                    "UPDATE paper_runs SET reserved=263130000 WHERE run_id=?1",
                    [context.run_id],
                )
                .unwrap();
                db.execute_batch("CREATE TRIGGER fail_input BEFORE UPDATE OF pending_ordinal ON paper_runs BEGIN SELECT RAISE(ABORT,'controlled write failure'); END").unwrap();
            }
            let (entered, waiting) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            engine.shared.lock().unwrap().paper_publication_barrier = Some((entered, proceed));
            let worker = engine.clone();
            let pending = thread::spawn(move || {
                worker.paper_input(Input {
                    context,
                    ordinal: 1,
                    virtual_ms: 0,
                    payload: Payload::Advance,
                })
            });
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            let revocation = Input {
                context,
                ordinal: 2,
                virtual_ms: 0,
                payload: Payload::Source(sources::Envelope {
                    clock: sources::Clock {
                        at_ms: 0,
                        receipt_ms: 0,
                        received_through_ms: 0,
                        completed_frontier_ms: 0,
                    },
                    provider_identity: None,
                    provider_time_utc: None,
                    event: sources::SourceEvent::Connection {
                        provider: sources::Provider::Kalshi,
                        token: context.tokens[src::Stream::Book as usize],
                        state: sources::Connection::Disconnected,
                    },
                }),
            };
            let busy = engine.paper_input(revocation).unwrap_err();
            resume.send(()).unwrap();
            let result = pending.join().unwrap();
            assert_eq!(busy.code, "busy");
            assert!(engine.paper_effective().0);
            let summary = engine.paper_latest().unwrap().unwrap();
            if unresolved {
                assert_eq!(result.unwrap_err().code, "storage");
                assert_eq!(summary.control_state, "unresolved");
                assert_eq!(summary.error_code.as_deref(), Some("storage"));
                assert_eq!(summary.reserved, "263130000");
                assert_eq!(summary.cash, "10000000000");
                assert_eq!(
                    db.query_row("SELECT state FROM paper_attempts", [], |row| row
                        .get::<_, String>(0))
                        .unwrap(),
                    "dispatched"
                );
                assert_eq!(
                    db.query_row("SELECT count(*) FROM paper_settlements", [], |row| row
                        .get::<_, i64>(0))
                        .unwrap(),
                    0
                );
                assert_eq!(
                    engine
                        .paper_check_settlement(context.run_id)
                        .unwrap_err()
                        .code,
                    "unresolved"
                );
                // Settlement guards the unconfirmed order even if a control row is inconsistent.
                db.execute(
                    "UPDATE paper_runs SET control_state='stopped' WHERE run_id=?1",
                    [context.run_id],
                )
                .unwrap();
                assert_eq!(
                    engine
                        .paper_check_settlement(context.run_id)
                        .unwrap_err()
                        .code,
                    "unresolved"
                );
            } else {
                let reply = result.unwrap();
                assert_eq!(reply.summary.control_state, "stopped");
                assert!(reply.context.is_none());
                assert_eq!(summary.control_state, "stopped");
                assert_eq!(
                    engine.paper_summary(context.run_id).unwrap().control_state,
                    "stopped"
                );
            }
        }
    }
    /// Issue #192: a feed loss that stops a run while its stop cannot be saved. The run is shown as
    /// stopped by that loss, and the next settlement check saves it so.
    #[test]
    fn a_revoked_run_whose_stop_cannot_be_saved_is_stopped_and_saved_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Arc::new(Engine::open(&path).unwrap());
        let first = engine.paper_start(learning_paper_start(&engine)).unwrap();
        let context = first.context.unwrap();
        let (entered, waiting) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        engine.shared.lock().unwrap().paper_publication_barrier = Some((entered, proceed));
        let worker = engine.clone();
        let pending = thread::spawn(move || {
            worker.paper_input(Input {
                context,
                ordinal: 1,
                virtual_ms: 0,
                payload: Payload::Advance,
            })
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let db = rusqlite::Connection::open(&path).unwrap();
        db.execute_batch("CREATE TRIGGER fail BEFORE UPDATE OF control_state ON paper_runs BEGIN SELECT RAISE(ABORT,'controlled write failure'); END").unwrap();
        let loss = kalshi_loss(context, 2, 0);
        assert_eq!(engine.paper_input(loss).unwrap_err().code, "busy");
        resume.send(()).unwrap();
        assert_eq!(pending.join().unwrap().unwrap_err().code, "storage");
        let run = context.run_id;
        let shown = || {
            let run = engine.paper_latest().unwrap().unwrap();
            (run.control_state, run.error_code)
        };
        let ended = ("stopped".into(), Some("unavailable_evidence".into()));
        assert_eq!(shown(), ended);
        let check = || engine.paper_check_settlement(run);
        assert_eq!(check().unwrap_err().code, "storage");
        assert_eq!(shown(), ended);
        db.execute_batch("DROP TRIGGER fail").unwrap();
        check().unwrap();
        assert_eq!(shown(), ended);
        let saved: String = db
            .query_row("SELECT control_state FROM paper_runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(saved, "stopped");
    }
    #[test]
    fn queue_full_revocation_survives_same_go_retry_and_only_fresh_go_restarts() {
        use paper::*;
        let dir = tempfile::tempdir().unwrap();
        let engine = Arc::new(Engine::open(dir.path().join("paper.sqlite")).unwrap());
        let start = learning_paper_start(&engine);
        let first = engine.paper_start(start.clone()).unwrap();
        let context = first.context.unwrap();
        let (entered, waiting) = mpsc::channel();
        let (resume, proceed) = mpsc::channel();
        engine.shared.lock().unwrap().pause_recording_barrier = Some((entered, proceed));
        engine.request(Action::Pause).unwrap();
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        let filled: Vec<_> = (0..8).map(|_| engine.request(Action::Pause)).collect();
        let revocation = Input {
            context,
            ordinal: 1,
            virtual_ms: 0,
            payload: Payload::Source(sources::Envelope {
                clock: sources::Clock {
                    at_ms: 0,
                    receipt_ms: 0,
                    received_through_ms: 0,
                    completed_frontier_ms: 0,
                },
                provider_identity: None,
                provider_time_utc: None,
                event: sources::SourceEvent::Connection {
                    provider: sources::Provider::Kalshi,
                    token: context.tokens[src::Stream::Book as usize],
                    state: sources::Connection::Disconnected,
                },
            }),
        };
        let worker = engine.clone();
        let (done, result) = mpsc::channel();
        let revoke = thread::spawn(move || done.send(worker.paper_input(revocation)).unwrap());
        let busy = result.recv_timeout(Duration::from_secs(1));
        resume.send(()).unwrap();
        revoke.join().unwrap();
        assert!(filled.iter().all(Result::is_ok));
        assert_eq!(busy.unwrap().unwrap_err().code, "busy");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let replay = loop {
            match engine.paper_start(start.clone()) {
                Err(error) if error.code == "busy" => {
                    assert!(std::time::Instant::now() < deadline);
                    thread::yield_now();
                }
                other => break other.unwrap(),
            }
        };
        assert_eq!(replay.summary.run_id, first.summary.run_id);
        assert!(replay.effective_paused);
        assert!(replay.context.is_none());
        assert_eq!(replay.summary.control_state, "stopped");
        assert_eq!(
            engine
                .paper_input(Input {
                    context,
                    ordinal: 1,
                    virtual_ms: 0,
                    payload: Payload::Advance
                })
                .unwrap_err()
                .code,
            "stopped_context"
        );
        let mut fresh = start;
        fresh.start_uuid = "00000000-0000-4000-8000-000000000002".into();
        let next = engine.paper_start(fresh).unwrap();
        assert_ne!(next.summary.run_id, first.summary.run_id);
        assert!(!next.effective_paused);
        engine
            .paper_input(Input {
                context: next.context.unwrap(),
                ordinal: 1,
                virtual_ms: 0,
                payload: Payload::Advance,
            })
            .unwrap();
    }
    #[test]
    fn pause_and_busy_revocation_fence_qualifying_input_before_worker_handles_it() {
        for revocation in [false, true] {
            use std::sync::Arc;
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("paper.sqlite");
            let engine = Arc::new(Engine::open(&path).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let context = driver.context;
            let input = Input {
                context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61000,
                payload: Payload::Book(driver.book(100_000_000)),
            };
            let recorder = engine.recorder.lock().unwrap();
            let worker = engine.clone();
            let thread = std::thread::spawn(move || {
                loop {
                    match worker.paper_input(input.clone()) {
                        Err(error) if error.code == "busy" => std::thread::yield_now(),
                        reply => break reply,
                    }
                }
            });
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
            while !engine.shared.lock().unwrap().paper_busy {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            if revocation {
                let mut input = Input {
                    context,
                    ordinal: driver.ordinal + 2,
                    virtual_ms: 61000,
                    payload: Payload::Source(src::Envelope {
                        clock: src::Clock {
                            at_ms: 61000,
                            receipt_ms: 61000,
                            received_through_ms: 61000,
                            completed_frontier_ms: 61000,
                        },
                        provider_identity: None,
                        provider_time_utc: None,
                        event: src::SourceEvent::Connection {
                            provider: src::Provider::Kalshi,
                            token: context.tokens[src::Stream::Book as usize],
                            state: src::Connection::Disconnected,
                        },
                    }),
                };
                if let Payload::Source(envelope) = &mut input.payload
                    && let src::SourceEvent::Connection { token, .. } = &mut envelope.event
                {
                    *token = context.tokens[src::Stream::Metadata as usize];
                }
                assert_eq!(engine.paper_input(input.clone()).unwrap_err().code, "busy");
                assert!(!engine.paper_effective().0);
                if let Payload::Source(envelope) = &mut input.payload
                    && let src::SourceEvent::Connection { token, .. } = &mut envelope.event
                {
                    *token = context.tokens[src::Stream::Book as usize];
                }
                assert_eq!(engine.paper_input(input).unwrap_err().code, "busy");
                assert!(engine.paper_effective().0);
                // Source loss blocks through its own flag, never by imitating a user Pause.
                let fence = engine.paper_fence.lock().unwrap();
                assert!(fence.source_losses == 1 && fence.input_stopped && !fence.paused);
                drop(fence);
            } else {
                engine
                    .fence_paper_control(context.run_id, Control::Pause)
                    .unwrap();
            }
            drop(recorder);
            let result = thread.join().unwrap();
            let summary = match result {
                Ok(reply) => reply.summary,
                Err(error) if revocation && error.code == "stopped_context" => {
                    engine.paper_latest().unwrap().unwrap()
                }
                Err(error) => panic!("unexpected input error: {error:?}"),
            };
            assert_eq!(summary.cash, "10000000000");
            assert_eq!(summary.reserved, "0");
            assert_eq!(
                summary.control_state,
                if revocation { "stopped" } else { "paused" }
            );
            let db = rusqlite::Connection::open(&path).unwrap();
            assert_eq!(
                db.query_row("SELECT count(*) FROM paper_attempts", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }
    fn kalshi_loss(context: InputContext, ordinal: i64, at: u64) -> Input {
        source_input(
            context,
            ordinal,
            at,
            src::SourceEvent::Connection {
                provider: src::Provider::Kalshi,
                token: context.tokens[src::Stream::Book as usize],
                state: src::Connection::Disconnected,
            },
        )
    }
    fn source_input(
        context: InputContext,
        ordinal: i64,
        at: u64,
        event: src::SourceEvent,
    ) -> Input {
        Input {
            context,
            ordinal,
            virtual_ms: at,
            payload: Payload::Source(src::Envelope {
                clock: src::Clock {
                    at_ms: at,
                    receipt_ms: at,
                    received_through_ms: at,
                    completed_frontier_ms: at,
                },
                provider_identity: None,
                provider_time_utc: None,
                event,
            }),
        }
    }

    #[test]
    fn pause_or_stop_admitted_during_an_opening_fences_the_transition() {
        for control in [Control::Pause, Control::StopAfterMarket] {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("paper.sqlite")).unwrap());
            let mut start = learning_paper_start(&engine);
            start.scenario_revision = paper::OBSERVED_REVISION.into();
            let mut prior = Driver::from_start(&engine, start.clone());
            prior.prepare();
            prior.input(61000, Payload::Book(prior.book(4_000_000)));
            prior.input(
                901000,
                Payload::Settlement(start.settlement_manifest[0].clone()),
            );
            // An observed run continues until stopped; this one stops after its market.
            engine
                .paper_control(prior.context.run_id, Control::StopAfterMarket)
                .unwrap();
            prior.input(901000, Payload::Advance);
            assert!(
                engine
                    .paper_qualification(start.strategy_version_id)
                    .unwrap()
                    .is_some()
            );

            start.start_uuid.replace_range(35.., "2");
            start.go_utc_ms += 900000;
            start.auto_transition = true;
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            let mut driver = Driver::from_start(&engine, start);
            driver.source(
                0,
                src::SourceEvent::Connection {
                    provider: src::Provider::Kalshi,
                    token: driver.context.tokens[src::Stream::Book as usize],
                    state: src::Connection::Open,
                },
            );
            let market = "KXBTC15M-PAPER-NEXT";
            driver.source(
                0,
                src::SourceEvent::Metadata {
                    token: driver.context.tokens[src::Stream::Metadata as usize],
                    market_id: market.into(),
                    verified: true,
                },
            );
            driver.update(0, true);
            let opening = source_input(
                driver.context,
                driver.ordinal + 1,
                1000,
                src::SourceEvent::Boundary {
                    market_id: market.into(),
                },
            );
            let (entered, at_opening) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            engine.paper_fence.lock().unwrap().transition_barrier = Some((entered, proceed));
            let worker = engine.clone();
            let opening = thread::spawn(move || worker.paper_input(opening));
            at_opening.recv_timeout(Duration::from_secs(5)).unwrap();
            engine
                .fence_paper_control(driver.context.run_id, control)
                .unwrap();
            resume.send(()).unwrap();
            assert!(
                opening
                    .join()
                    .unwrap()
                    .unwrap()
                    .summary
                    .transition_market
                    .is_none(),
                "{control:?}"
            );
            assert!(
                engine
                    .paper_summary(driver.context.run_id)
                    .unwrap()
                    .transition_market
                    .is_none()
            );
        }
    }

    #[test]
    fn pause_or_loss_during_a_long_jump_and_a_slow_dispatch_marker_is_serialized_with_dispatch() {
        for arm in ["pause", "loss", "marker"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let engine = Arc::new(Engine::open(&path).unwrap());
            let mut driver = Driver::start(&engine);
            let run = driver.context.run_id;
            driver.enter();
            // A qualifying ask and its book before the purchase window; then one 60 s jump.
            driver.observe(30000, 1, "80", "25");
            driver.input(
                30000,
                Payload::Book(driver.side_book(rules::Side::No, "25", 1, 30000, 10_000_000)),
            );
            let (entered, at_stop) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            engine.paper_fence.lock().unwrap().dispatch_barrier = Some((entered, proceed));
            let jump = Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 90000,
                payload: Payload::Advance,
            };
            let worker = engine.clone();
            let jump = thread::spawn(move || worker.paper_input(jump));
            // The jump's intent is committed; its dispatch marker is not.
            at_stop.recv_timeout(Duration::from_secs(5)).unwrap();
            let pause = if arm == "pause" {
                // Pause is admitted at once while the jump is still in flight.
                engine.fence_paper_control(run, Control::Pause).unwrap();
                resume.send(()).unwrap();
                None
            } else if arm == "loss" {
                // A Kalshi loss is admitted between intent and marker (the worker is busy).
                let loss = kalshi_loss(driver.context, driver.ordinal + 2, 90000);
                assert_eq!(engine.paper_input(loss).unwrap_err().code, "busy");
                resume.send(()).unwrap();
                None
            } else {
                resume.send(()).unwrap();
                // The worker now holds the fence while the marker is (slowly) recorded.
                at_stop.recv_timeout(Duration::from_secs(5)).unwrap();
                assert!(engine.paper_fence.try_lock().is_err());
                let worker = engine.clone();
                let (done, finished) = mpsc::channel();
                let pause = thread::spawn(move || {
                    let result = worker.fence_paper_control(run, Control::Pause);
                    let _ = done.send(());
                    result
                });
                // Pause holds the session lock while it waits for the fence: it cannot overtake.
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while engine.shared.try_lock().is_ok() {
                    assert!(std::time::Instant::now() < deadline, "Pause never waited");
                    thread::yield_now();
                }
                assert!(finished.try_recv().is_err());
                resume.send(()).unwrap();
                Some(pause)
            };
            let reply = jump.join().unwrap().unwrap();
            if let Some(pause) = pause {
                pause.join().unwrap().unwrap();
            }
            assert!(engine.paper_effective().0);
            let db = rusqlite::Connection::open(&path).unwrap();
            let outcome = || {
                db.query_row(
                    "SELECT (SELECT group_concat(state) FROM paper_attempts),(SELECT count(*) FROM paper_venue_orders)",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
                )
                .unwrap()
            };
            if arm == "marker" {
                assert_eq!(outcome(), ("full".into(), 1));
                assert_eq!(reply.summary.cash, "9736870000");
            } else {
                assert_eq!(outcome(), ("canceled".into(), 0));
                assert_eq!(reply.summary.cash, "10000000000");
            }
            assert_eq!(reply.summary.reserved, "0");
            if arm == "loss" {
                // Known limit: a loss admitted while busy stops the run.
                assert_eq!(reply.summary.control_state, "stopped");
                continue;
            }
            // A later qualifying observation sends nothing while paused.
            driver.ordinal += 1;
            driver.context = reply.context.unwrap();
            driver.summary = reply.summary;
            let before = outcome();
            driver.observe(91000, 2, "80", "25");
            driver.input(
                91000,
                Payload::Book(driver.side_book(rules::Side::No, "25", 2, 91000, 10_000_000)),
            );
            assert_eq!(outcome(), before);
        }
    }
    #[test]
    fn feed_loss_while_a_user_request_is_in_flight_stops_the_run_but_a_stale_result_does_not() {
        for stale in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let engine = Arc::new(Engine::open(&path).unwrap());
            let mut driver = Driver::start(&engine);
            let run = driver.context.run_id;
            driver.prepare();
            let (entered, waiting) = mpsc::channel();
            let (resume, proceed) = mpsc::channel();
            engine.shared.lock().unwrap().paper_publication_barrier = Some((entered, proceed));
            let worker = engine.clone();
            let pause = thread::spawn(move || worker.paper_control(run, Control::Pause));
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            let late = if stale {
                // CURRENT closed at 1000 and was retired: this is a late result, not a loss.
                source_input(
                    driver.context,
                    driver.ordinal + 1,
                    61000,
                    src::SourceEvent::Metadata {
                        token: driver.context.tokens[src::Stream::Metadata as usize],
                        market_id: "KXBTC15M-PAPER-CURRENT".into(),
                        verified: false,
                    },
                )
            } else {
                kalshi_loss(driver.context, driver.ordinal + 1, 61000)
            };
            assert_eq!(engine.paper_input(late).unwrap_err().code, "busy");
            resume.send(()).unwrap();
            let reply = pause.join().unwrap().unwrap();
            if stale {
                assert_eq!(reply.summary.control_state, "paused");
                engine.paper_control(run, Control::Resume).unwrap();
                assert!(!engine.paper_effective().0);
                driver.observe(62000, 2, "80", "25");
                driver.input(
                    62000,
                    Payload::Book(driver.side_book(rules::Side::No, "25", 2, 62000, 10_000_000)),
                );
                assert_eq!(driver.summary.control_state, "active");
                continue;
            }
            // Known limit: the undeliverable loss permanently stops the run.
            assert_eq!(reply.summary.control_state, "stopped");
            assert!(reply.context.is_none());
            let book = Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61000,
                payload: Payload::Book(driver.book(10_000_000)),
            };
            assert_eq!(
                engine.paper_input(book).unwrap_err().code,
                "stopped_context"
            );
            let db = rusqlite::Connection::open(&path).unwrap();
            assert_eq!(
                db.query_row("SELECT count(*) FROM paper_attempts", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn inspect_readonly_reads_active_workspace_without_locking_or_mutating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.sqlite");
        let engine = Engine::open(&path).unwrap();
        let text = include_str!("../../../examples/learning.json");
        let StrategyResponse::Saved { version } = engine
            .strategies(StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        else {
            panic!("saved strategy")
        };
        let settings = paper::Settings {
            quantity: 1,
            minimum_price: strategy::Decimal::parse("1").unwrap(),
            maximum_price: strategy::Decimal::parse("99").unwrap(),
            starting_balance: 100 * paper::DOLLAR,
            limits: None,
        };
        engine
            .paper_start(paper::Start {
                start_uuid: "00000000-0000-4000-8000-000000000777".into(),
                strategy_version_id: version.id.parse().unwrap(),
                auto_transition: false,
                settings,
                scenario_revision: paper::OBSERVED_REVISION.into(),
                markets: Vec::new(),
                settlement_manifest: Vec::new(),
                go_utc_ms: 1_795_046_400_000,
                continues: None,
            })
            .unwrap();

        let count_events = || -> i64 {
            let db = rusqlite::Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            db.query_row("SELECT count(*) FROM session_events", [], |r| r.get(0))
                .unwrap()
        };
        let events_before = count_events();

        // While the live Engine holds the exclusive workspace lock and has a collecting run,
        // read-only inspection must succeed and leave both session_events and control_state intact.
        for _ in 0..5 {
            let (latest, markets) = Engine::inspect_readonly_run_markets(&path).unwrap();
            let run = latest.expect("expected active run summary");
            assert_eq!(run.control_state, "collecting");
            assert!(markets.is_empty());
        }
        assert_eq!(count_events(), events_before);
        assert_eq!(
            engine.paper_latest().unwrap().unwrap().control_state,
            "collecting"
        );
        engine.stop_and_save().unwrap();
    }

    /// A backup can be older than the last live order, so a restored copy refuses live starts and
    /// never treats a live intent as unsent. Paper, whose venue is in the same copy, may go on.
    #[test]
    fn a_restored_copy_refuses_live_starts_and_keeps_live_intents_unresolved() {
        for intent in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("session.sqlite");
            let copy = dir.path().join("copy.sqlite");
            let live = |engine: &Engine, uuid: &str| {
                let mut start = learning_paper_start(engine);
                start.start_uuid.replace_range(35.., uuid);
                start.settings.limits = Some(DailyLimits {
                    maximum_loss: 100 * DOLLAR,
                    profit_target: None,
                    resume_next_day: false,
                });
                engine.fixture_live_start(start)
            };
            {
                let engine = Engine::open(&path).unwrap();
                live(&engine, "1").unwrap();
            }
            if intent {
                let db = rusqlite::Connection::open(&path).unwrap();
                db.execute_batch(
                    "INSERT INTO paper_attempts(run_id,paper_market_id,proposal_ordinal,side,quantity,price,available_millionths,evidence_identity,intent_virtual_ms,reserved,state)
                       VALUES(1,1,1,'no',10,25000000,10000000,'{}',61000,263130000,'intent');
                     UPDATE paper_runs SET reserved=263130000;",
                )
                .unwrap();
            }
            Engine::backup_database(&path, &copy).unwrap();
            assert!(Engine::backup_database(&path, &copy).is_err());
            Engine::prepare_restored(&copy).unwrap();
            let summary = Engine::inspect_readonly_summary(&copy).unwrap();
            assert!(summary.live_blocked_by_restore);
            assert_eq!(summary.unconfirmed_purchases, i64::from(intent));

            // The original workspace still starts live; only the restored copy refuses.
            let original = Engine::open(&path).unwrap();
            live(&original, "2").unwrap();
            for _ in 0..2 {
                let restored = Engine::open(&copy).unwrap();
                assert_eq!(live(&restored, "2").unwrap_err().code, "run_active");
                let run = restored.paper_summary(1).unwrap();
                if intent {
                    assert_eq!(run.control_state, "unresolved");
                    assert_eq!(run.reserved, "263130000");
                    assert_eq!(run.recovery.unwrap().state, "dispatched");
                } else {
                    assert_eq!(run.control_state, "stopped");
                }
            }
            let restored = Engine::open(&copy).unwrap();
            let mut paper = learning_paper_start(&restored);
            paper.start_uuid.replace_range(35.., "3");
            assert_eq!(restored.paper_start(paper).is_ok(), !intent);
        }
    }

    #[test]
    fn open_ephemeral_runs_in_memory_without_writing_disk_files() {
        let engine = Engine::open_ephemeral().unwrap();
        let text = include_str!("../../../examples/learning.json");
        let StrategyResponse::Saved { version } = engine
            .strategies(StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        else {
            panic!("saved strategy")
        };
        let settings = paper::Settings {
            quantity: 1,
            minimum_price: strategy::Decimal::parse("1").unwrap(),
            maximum_price: strategy::Decimal::parse("99").unwrap(),
            starting_balance: 100 * paper::DOLLAR,
            limits: None,
        };
        let reply = engine
            .paper_start(paper::Start {
                start_uuid: "00000000-0000-4000-8000-000000000888".into(),
                strategy_version_id: version.id.parse().unwrap(),
                auto_transition: false,
                settings,
                scenario_revision: paper::OBSERVED_REVISION.into(),
                markets: Vec::new(),
                settlement_manifest: Vec::new(),
                go_utc_ms: 1_795_046_400_000,
                continues: None,
            })
            .unwrap();
        assert_eq!(reply.summary.control_state, "collecting");
        engine.stop_and_save().unwrap();
    }

    #[test]
    fn panic_in_paper_job_poisons_engine_permanently_and_preserves_crash_recovery() {
        struct PanicOnSubmit(Box<dyn paper::Venue>);
        impl paper::Venue for PanicOnSubmit {
            fn submit(&mut self, _order: &paper::Order) -> Option<paper::Fill> {
                panic!("simulated mid-job panic after paper_dispatch");
            }
            fn sell(&mut self, order: &paper::Order) -> Option<paper::Fill> {
                self.0.sell(order)
            }
            fn lookup(&mut self, client_order_id: &str) -> Option<(paper::Order, paper::Fill)> {
                self.0.lookup(client_order_id)
            }
        }

        let dir1 = tempfile::tempdir().unwrap();
        let path1 = dir1.path().join("paper1.sqlite");
        let engine1 = Engine::open_with_venue(&path1, |v| Box::new(PanicOnSubmit(v))).unwrap();

        let dir2 = tempfile::tempdir().unwrap();
        let engine2 = Engine::open(dir2.path().join("paper2.sqlite")).unwrap();

        let mut d1 = Driver::start(&engine1);
        d1.prepare();
        let mut d2 = Driver::start(&engine2);
        d2.prepare();

        // Trigger a purchase attempt: `paper_dispatch` commits the pending dispatch, then
        // `PanicOnSubmit::submit` panics mid-job before saving the outcome.
        let trigger = paper::Input {
            context: d1.context,
            ordinal: d1.ordinal + 1,
            virtual_ms: 61_000,
            payload: Payload::Book(d1.book(100_000_000)),
        };
        assert_eq!(
            engine1.paper_input(trigger.clone()).unwrap_err().code,
            "unconfirmed"
        );
        // Finding 4: the panic path must pause the fence immediately.
        assert!(engine1.paper_effective().0);

        // Every subsequent paper job on the panicked engine is permanently refused.
        assert_eq!(engine1.paper_input(trigger).unwrap_err().code, "busy");
        assert_eq!(
            engine1
                .paper_control(d1.context.run_id, Control::Pause)
                .unwrap_err()
                .code,
            "busy"
        );
        // `stop_and_save` must NOT report a clean save it did not make.
        assert!(engine1.stop_and_save().is_err());

        // The second independent engine (another arena strategy) carries on unaffected.
        d2.input(61_000, Payload::Book(d2.book(100_000_000)));
        assert_eq!(
            engine2
                .paper_history(Some(d2.context.run_id), None)
                .unwrap()
                .markets[0]
                .attempt_count,
            "1"
        );
        engine2.stop_and_save().unwrap();

        // Reopening the crashed workspace recovers identically to an unexpected crash:
        // the dispatched order was never confirmed, so recovery marks the run unresolved.
        let run_id1 = d1.context.run_id;
        drop(d1);
        drop(engine1);
        let recovered = Engine::open(&path1).unwrap();
        let latest = recovered.paper_latest().unwrap().unwrap();
        assert_eq!(latest.control_state, "unresolved");
        let market = &recovered
            .paper_history(Some(run_id1), None)
            .unwrap()
            .markets[0];
        assert_eq!(market.attempt_count, "1");
        recovered.stop_and_save().unwrap();
    }

    #[test]
    fn concurrent_stop_pause_status_and_input_race_without_deadlock() {
        for _ in 0..8 {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("race.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let run_id = driver.context.run_id;
            let e_input = engine.clone();
            let e_pause = engine.clone();
            let e_status = engine.clone();
            let e_stop = engine.clone();
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    for step in 1..=20 {
                        let res = e_input.paper_input(paper::Input {
                            context: driver.context,
                            ordinal: driver.ordinal + step,
                            virtual_ms: 61_000 + step as u64 * 100,
                            payload: Payload::Advance,
                        });
                        if res.is_err() {
                            break;
                        }
                    }
                });
                scope.spawn(move || {
                    for _ in 0..10 {
                        let _ = e_pause.paper_control(run_id, Control::Pause);
                    }
                });
                scope.spawn(move || {
                    for _ in 0..20 {
                        let _ = e_status.paper_latest();
                        let _ = e_status.snapshot();
                    }
                });
                scope.spawn(move || {
                    std::thread::sleep(Duration::from_millis(1));
                    let _ = e_stop.stop_and_save();
                });
            });
            let latest = engine.paper_latest().unwrap().unwrap();
            assert_eq!(latest.control_state, "stopped");
        }
    }

    #[test]
    fn lazy_catalog_sees_market_registered_in_same_batch_as_boundary() {
        let rules =
            ValidatedStrategy::parse(include_str!("../../../examples/learning.json")).unwrap();
        let mut eval = strategy::Evaluator::new(
            rules,
            strategy::RunContext {
                strategy_version: "1".into(),
                run_id: "1".into(),
                go_time: "0".into(),
                series_id: "kalshi_btc_15m".into(),
                markets: vec![],
                bindings: vec![],
            },
        )
        .unwrap();
        let descriptor = strategy::MarketDescriptor {
            series_id: "kalshi_btc_15m".into(),
            market_id: "KXBTC15M-SAMEBATCH".into(),
            contract_id: "KXBTC15M-SAMEBATCH".into(),
            open_ms: 1000,
            close_ms: 901_000,
        };
        let bindings = vec![
            strategy::BindingDescriptor {
                binding_id: 1,
                input_id: "selected_side_ask".into(),
                scope: strategy::BindingScope::Contract {
                    market_id: descriptor.market_id.clone(),
                    contract_id: descriptor.contract_id.clone(),
                    side: strategy::Side::Yes,
                },
            },
            strategy::BindingDescriptor {
                binding_id: 2,
                input_id: "selected_side_ask".into(),
                scope: strategy::BindingScope::Contract {
                    market_id: descriptor.market_id.clone(),
                    contract_id: descriptor.contract_id.clone(),
                    side: strategy::Side::No,
                },
            },
        ];
        let batch = strategy::AdvanceBatch {
            target_ms: 1000,
            received_through_ms: 1000,
            current_admission: strategy::Admission::Allowed,
            coverage: vec![],
            transactions: vec![strategy::NormalizedTransaction {
                number: 1,
                at_ms: 1000,
                changes: vec![
                    strategy::EvidenceChange::RegisterMarket {
                        descriptor,
                        bindings,
                    },
                    strategy::EvidenceChange::MarketBoundary {
                        market_id: "KXBTC15M-SAMEBATCH".into(),
                    },
                ],
            }],
        };
        eval.begin_actionable(batch, strategy::Admission::Allowed)
            .unwrap();
        let done = loop {
            match eval.process_paper(None, false) {
                strategy::PaperSliceResult::Pending { .. } => continue,
                strategy::PaperSliceResult::Complete(d) => break d,
                other => panic!("unexpected slice result: {other:?}"),
            }
        };
        assert_eq!(done.phase, "Active");
        assert_eq!(eval.current_market(), Some("KXBTC15M-SAMEBATCH"));
    }

    #[test]
    fn stop_waits_for_admitted_start_and_input_before_stopping() {
        // Case 1: `stop_and_save` arrives in the gap after `paper_start` is admitted.
        // `paper_start` must finish before `stop_and_save`, leaving the run saved as `stopped`.
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("start_gap.sqlite")).unwrap());
            let start = learning_paper_start(&engine);
            let (entered_tx, entered_rx) = mpsc::channel();
            let (proceed_tx, proceed_rx) = mpsc::channel();
            engine.shared.lock().unwrap().paper_admission_barrier = Some((entered_tx, proceed_rx));
            let e_start = engine.clone();
            let t_start = thread::spawn(move || e_start.paper_start(start));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let e_stop = engine.clone();
            let t_stop = thread::spawn(move || e_stop.stop_and_save());
            // Give `stop_and_save` time to reach the wait point; it must NOT finish while
            // `paper_start` is still admitted.
            thread::sleep(Duration::from_millis(30));
            assert!(
                !t_stop.is_finished(),
                "stop_and_save finished before admitted paper_start"
            );
            proceed_tx.send(()).unwrap();
            t_start.join().unwrap().unwrap();
            t_stop.join().unwrap().unwrap();
            let latest = engine.paper_latest().unwrap().unwrap();
            assert_eq!(
                latest.control_state, "stopped",
                "stop_and_save overtook admitted paper_start"
            );
        }

        // Case 2: `stop_and_save` arrives in the gap after `paper_input` is admitted.
        // `stop_and_save` must wait for the admitted input to exit (never overtake it while held).
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("input_gap.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (proceed_tx, proceed_rx) = mpsc::channel();
            engine.shared.lock().unwrap().paper_admission_barrier = Some((entered_tx, proceed_rx));
            let input = paper::Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 0,
                payload: Payload::Advance,
            };
            let e_in = engine.clone();
            let t_in = thread::spawn(move || e_in.paper_input(input));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let e_stop = engine.clone();
            let t_stop = thread::spawn(move || e_stop.stop_and_save());
            thread::sleep(Duration::from_millis(30));
            assert!(
                !t_stop.is_finished(),
                "stop_and_save overtook admitted paper_input"
            );
            proceed_tx.send(()).unwrap();
            let _ = t_in.join().unwrap();
            t_stop.join().unwrap().unwrap();
            let latest = engine.paper_latest().unwrap().unwrap();
            assert_eq!(latest.control_state, "stopped");
        }

        // Case 3: `stop_and_save` arrives in the gap after `Resume` is admitted.
        // `Resume` must finish (not fail with `stale_run`) before `stop_and_save` stops the run.
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("resume_gap.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            engine
                .paper_control(driver.context.run_id, Control::Pause)
                .unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (proceed_tx, proceed_rx) = mpsc::channel();
            engine.shared.lock().unwrap().paper_admission_barrier = Some((entered_tx, proceed_rx));
            let run_id = driver.context.run_id;
            let e_res = engine.clone();
            let t_res = thread::spawn(move || e_res.paper_control(run_id, Control::Resume));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let e_stop = engine.clone();
            let t_stop = thread::spawn(move || e_stop.stop_and_save());
            thread::sleep(Duration::from_millis(30));
            assert!(
                !t_stop.is_finished(),
                "stop_and_save overtook admitted Resume"
            );
            proceed_tx.send(()).unwrap();
            t_res
                .join()
                .unwrap()
                .expect("admitted Resume must complete before stop_and_save");
            t_stop.join().unwrap().unwrap();
            let latest = engine.paper_latest().unwrap().unwrap();
            assert_eq!(latest.control_state, "stopped");
        }
    }

    #[test]
    fn panics_in_stop_venue_lookup_and_poisoned_recorder_return_errors_never_unwind() {
        // Case A: Venue::lookup panics during `stop_and_save` (reconciling an unanswered dispatch).
        {
            struct PanicOnLookup(Box<dyn paper::Venue>);
            impl paper::Venue for PanicOnLookup {
                fn submit(&mut self, _order: &paper::Order) -> Option<paper::Fill> {
                    None // leave unconfirmed so `stop_and_save` calls `lookup`
                }
                fn sell(&mut self, order: &paper::Order) -> Option<paper::Fill> {
                    self.0.sell(order)
                }
                fn lookup(
                    &mut self,
                    _client_order_id: &str,
                ) -> Option<(paper::Order, paper::Fill)> {
                    panic!("simulated venue lookup panic during stop_and_save");
                }
            }
            let dir = tempfile::tempdir().unwrap();
            let engine = Engine::open_with_venue(dir.path().join("lookup_panic.sqlite"), |v| {
                Box::new(PanicOnLookup(v))
            })
            .unwrap();
            let mut driver = Driver::start(&engine);
            driver.prepare();
            driver.input(61_000, Payload::Book(driver.book(100_000_000)));
            let stopped =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.stop_and_save()));
            let res = stopped.expect("stop_and_save must return Err, not unwind into caller");
            assert!(res.is_err());
        }

        // Case B: Poisoned recorder lock must return Err on input, pause, and stop_and_save,
        // never unwinding into the caller.
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("poisoned.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let e_poison = engine.clone();
            let _ = thread::spawn(move || {
                let _guard = e_poison.recorder.lock().unwrap();
                panic!("poison recorder lock");
            })
            .join();
            let input = paper::Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 1000,
                payload: Payload::Advance,
            };
            let res_in = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.paper_input(input)
            }));
            assert_eq!(
                res_in
                    .expect("paper_input must not unwind on poisoned recorder")
                    .unwrap_err()
                    .code,
                "unconfirmed"
            );
            let res_pause = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.paper_control(driver.context.run_id, Control::Pause)
            }));
            assert!(
                res_pause
                    .expect("paper_control must not unwind on poisoned recorder")
                    .is_err()
            );
            let res_stop =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| engine.stop_and_save()));
            assert!(
                res_stop
                    .expect("stop_and_save must not unwind on poisoned recorder")
                    .is_err()
            );
        }

        // Case C: Panic while `stop_and_save` is already waiting on `paper_idle` must wake the
        // waiting stop (never hang) and make it return `Err`.
        {
            struct PanicOnSubmit {
                inner: Box<dyn paper::Venue>,
                entered: Mutex<Option<mpsc::Sender<()>>>,
                proceed: Mutex<Option<mpsc::Receiver<()>>>,
            }
            impl paper::Venue for PanicOnSubmit {
                fn submit(&mut self, _order: &paper::Order) -> Option<paper::Fill> {
                    if let Some(tx) = self.entered.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = self.proceed.lock().unwrap().take() {
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                    panic!("panic while stop_and_save is waiting");
                }
                fn sell(&mut self, order: &paper::Order) -> Option<paper::Fill> {
                    self.inner.sell(order)
                }
                fn lookup(&mut self, client_order_id: &str) -> Option<(paper::Order, paper::Fill)> {
                    self.inner.lookup(client_order_id)
                }
            }
            let (entered_tx, entered_rx) = mpsc::channel();
            let (proceed_tx, proceed_rx) = mpsc::channel();
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(
                Engine::open_with_venue(dir.path().join("wake_on_panic.sqlite"), |v| {
                    Box::new(PanicOnSubmit {
                        inner: v,
                        entered: Mutex::new(Some(entered_tx)),
                        proceed: Mutex::new(Some(proceed_rx)),
                    })
                })
                .unwrap(),
            );
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let trigger = paper::Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61_000,
                payload: Payload::Book(driver.book(100_000_000)),
            };
            let e_in = engine.clone();
            let t_in = thread::spawn(move || e_in.paper_input(trigger));
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let e_stop = engine.clone();
            let (stop_done_tx, stop_done_rx) = mpsc::channel();
            let t_stop = thread::spawn(move || {
                let res = e_stop.stop_and_save();
                let _ = stop_done_tx.send(res);
            });
            thread::sleep(Duration::from_millis(30));
            proceed_tx.send(()).unwrap();
            assert_eq!(t_in.join().unwrap().unwrap_err().code, "unconfirmed");
            let stop_res = stop_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("stop_and_save hung instead of waking on panic");
            assert!(stop_res.is_err());
            t_stop.join().unwrap();
        }

        // Case D: Poisoned `paper_fence` or `shared` returns `unconfirmed` at admission and
        // never unwinds `hold_paper`, `paper_effective`, or `fence_paper_control`.
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("poison_fence.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let e_poison = engine.clone();
            let _ = thread::spawn(move || {
                let _g = e_poison.paper_fence.lock().unwrap();
                panic!("poison paper_fence");
            })
            .join();
            engine.hold_paper(true);
            assert!(engine.paper_held());
            assert!(engine.paper_effective().0);
            let input = paper::Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61_100,
                payload: Payload::Advance,
            };
            assert_eq!(engine.paper_input(input).unwrap_err().code, "unconfirmed");
        }
        {
            let dir = tempfile::tempdir().unwrap();
            let engine = Arc::new(Engine::open(dir.path().join("poison_shared.sqlite")).unwrap());
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let e_poison = engine.clone();
            let _ = thread::spawn(move || {
                let _g = e_poison.shared.lock().unwrap();
                panic!("poison shared");
            })
            .join();
            let input = paper::Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61_100,
                payload: Payload::Advance,
            };
            assert_eq!(engine.paper_input(input).unwrap_err().code, "unconfirmed");
            assert_eq!(
                engine
                    .fence_paper_control(driver.context.run_id, Control::Pause)
                    .unwrap_err()
                    .code,
                "unconfirmed"
            );
        }
    }

    #[test]
    fn stop_and_save_blocks_concurrent_control_request_from_saving_late_row() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stop_control_race.sqlite");
        let engine = Arc::new(Engine::open(&path).unwrap());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (proceed_tx, proceed_rx) = mpsc::channel();
        engine.shared.lock().unwrap().stop_control_barrier = Some((entered_tx, proceed_rx));

        let e_stop = engine.clone();
        let t_stop = thread::spawn(move || e_stop.stop_and_save());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // While `stop_and_save` holds `control_worker` before setting `stop_requested`, a
        // concurrent `Engine::request(Action::Start)` must block on `control_worker` rather than
        // spawning a worker and writing a control row after the clean stop.
        let (req_done_tx, req_done_rx) = mpsc::channel();
        let e_req = engine.clone();
        let t_req = thread::spawn(move || {
            let res = e_req.request(Action::Start);
            let _ = req_done_tx.send(res);
        });
        assert!(
            req_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "Engine::request bypassed stop_and_save's control_worker lock"
        );
        proceed_tx.send(()).unwrap();
        t_stop.join().unwrap().unwrap();
        let req_res = req_done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("Engine::request did not finish");
        t_req.join().unwrap();
        assert!(
            req_res.is_err(),
            "concurrent Engine::request must be refused after stop_and_save: {req_res:?}"
        );
        // Reopen and verify no Start control row was saved after the clean stop.
        drop(engine);
        let reopened = Engine::open(&path).unwrap();
        assert!(!reopened.snapshot().running);
        assert!(
            !reopened
                .snapshot()
                .history
                .iter()
                .any(|entry| entry.status == Status::Running),
            "no late Start row may be saved after stop_and_save"
        );
    }
}
