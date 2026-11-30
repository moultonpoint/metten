use metten_engine::{Engine, paper::*, sources as source, strategy};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
const SCENARIO: &str = include_str!("../../examples/paper-learning-scenario.json");

pub fn decode(body: &tauri::ipc::InvokeBody) -> Result<Request, Failure> {
    let tauri::ipc::InvokeBody::Json(value) = body else {
        return Err(Failure::new("invalid_request"));
    };
    let request = decode_request(value)?;
    bounded_response(value, 16384)?;
    Ok(request)
}
/// Reads the native source owner's latest published facts (`SourceView::paper_frame`): with the
/// markets whose final results are wanted, the driver's read of every change since its last; with
/// `None`, a peek that changes nothing. `None` when no sources are running.
pub type Observe = Arc<dyn Fn(Option<&[String]>) -> Option<Frame> + Send + Sync>;
#[derive(Default)]
pub struct NativePaper {
    stop: Arc<AtomicBool>,
    playback: Option<Playback>,
    manual: bool,
    manual_driver: Option<Driver>,
    pub observe: Option<Observe>,
    /// Where the next explicit check's page of unsettled holdings starts.
    check_cursor: Option<String>,
}
struct Playback {
    run_id: i64,
    stop: Arc<AtomicBool>,
    error: Arc<Mutex<Option<&'static str>>>,
    thread: Option<thread::JoinHandle<()>>,
}
impl Playback {
    fn join_if_finished(&mut self) -> bool {
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            return false;
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            *self.error.lock().unwrap() = Some("unconfirmed");
        }
        true
    }
}
impl Drop for Playback {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop.store(true, Ordering::SeqCst);
            let _ = thread.join();
        }
    }
}
impl NativePaper {
    pub fn stop_signal(&self) -> Arc<AtomicBool> {
        self.stop.clone()
    }
    pub fn stop_owner(owner: &Mutex<Self>, deadline: Instant) -> bool {
        loop {
            match owner.try_lock() {
                Ok(mut state) => return state.stop(deadline),
                Err(std::sync::TryLockError::Poisoned(_)) => return false,
                Err(std::sync::TryLockError::WouldBlock) => (),
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
    pub fn stop(&mut self, deadline: Instant) -> bool {
        self.stop.store(true, Ordering::SeqCst);
        self.manual_driver.take();
        let Some(playback) = self.playback.as_mut() else {
            return true;
        };
        while !playback.join_if_finished() {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2));
        }
        true
    }
    fn begin(
        &mut self,
        engine: Arc<Engine>,
        reply: &Reply,
        scenario: Option<Scenario>,
    ) -> Result<(), Failure> {
        let id = positive_id(&reply.summary.run_id)?;
        if self
            .manual_driver
            .as_ref()
            .is_some_and(|driver| driver.summary.run_id == reply.summary.run_id)
            || self.playback.as_ref().is_some_and(|p| p.run_id == id)
        {
            return Ok(());
        }
        if self
            .playback
            .as_mut()
            .is_some_and(|p| !p.join_if_finished())
        {
            return Err(Failure::new("busy"));
        }
        let Some(context) = reply.context else {
            return Ok(());
        };
        if reply.summary.control_state == "stopped" || reply.summary.control_state == "unresolved" {
            return Ok(());
        }
        let stop = self.stop.clone();
        let stopped = stop.clone();
        let error = Arc::new(Mutex::new(None));
        let failed = error.clone();
        let observed = match scenario {
            Some(_) => None,
            None => Some((
                self.observe
                    .clone()
                    .ok_or_else(|| Failure::new("sources_unavailable"))?,
                Observed::new(&engine, &reply.summary)?,
            )),
        };
        let driver = Driver::new(
            engine.clone(),
            context,
            reply.bindings.clone(),
            reply.summary.clone(),
            scenario.unwrap_or_default(),
        );
        if self.manual && observed.is_none() {
            self.manual_driver = Some(driver);
            return Ok(());
        }

        let thread = thread::Builder::new()
            .name("metten-paper-playback".into())
            .spawn(move || {
                let result = (|| {
                    let mut driver = driver;
                    if let Some((observe, mut observed)) = observed {
                        // Observed data at real time: read the source owner four times a second.
                        while !stopped.load(Ordering::SeqCst)
                            && driver.summary.control_state != "stopped"
                        {
                            thread::sleep(Duration::from_millis(250));
                            // No readable source owner: every feed is lost at the run's own last
                            // time, never on another clock.
                            let frame = observe(Some(&observed.wanted)).unwrap_or_else(|| Frame {
                                now_utc: observed.go_utc + driver.virtual_ms as i64,
                                lost: [true; 6],
                                ..Frame::default()
                            });
                            observed.step(&mut driver, frame, &stopped)?;
                        }
                        return Ok(());
                    }
                    driver.prepare(&stopped)?;
                    while !stopped.load(Ordering::SeqCst)
                        && driver.summary.control_state != "stopped"
                    {
                        thread::sleep(Duration::from_millis(50));
                        if stopped.load(Ordering::SeqCst) {
                            break;
                        }
                        let next = driver
                            .virtual_ms
                            .checked_add(1000)
                            .ok_or_else(|| Failure::new("resource_limit"))?;
                        driver.advance(next, &stopped)?;
                    }
                    Ok::<(), Failure>(())
                })();
                if let Err(reason) = result
                    && reason.code != "stopped_context"
                {
                    *failed.lock().unwrap() = Some(reason.code);
                    let _ = engine.paper_control(id, Control::Pause);
                }
            })
            .map_err(|_| Failure::new("resource_limit"))?;
        self.playback = Some(Playback {
            run_id: id,
            stop,
            error,
            thread: Some(thread),
        });
        Ok(())
    }
}

pub fn admit_resume(engine: &Engine, request: &mut Request) {
    if let Request::Resume {
        admitted_generation,
        ..
    } = request
    {
        *admitted_generation = Some(engine.paper_effective().2);
    }
}

pub fn dispatch(
    engine: Arc<Engine>,
    state: &mut NativePaper,
    request: Request,
) -> Result<Value, Failure> {
    let mut value = match request {
        Request::Start {
            start_uuid,
            version_id,
            settings,
            auto_transition,
            observed,
        } => {
            let utc = utc_now()?;
            // A retried Go resolves to its committed run before anything is checked.
            let replay = engine
                .paper_latest()?
                .is_some_and(|run| run.start_uuid == start_uuid);
            let (mut start, scenario) = if observed {
                // Go is blocked with a specific reason when a required input lacks its own access
                // or recent accepted data; the execution book is always required. A peek: the
                // running run's changes stay with it.
                let frame = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(None))
                    .unwrap_or_default();
                let book = strategy::SourceRequirement {
                    input_id: String::new(),
                    source: strategy::Source::Kalshi,
                    instrument: "current_contract".into(),
                    field: "buyable_ask".into(),
                    unit: strategy::RuleUnit::ContractCents,
                    side: None,
                    startup_ms: 0,
                    implicit: true,
                };
                for r in rules(&engine, version_id)?
                    .source_requirements()
                    .iter()
                    .chain([&book])
                    .filter(|_| !replay)
                {
                    let code = match r.source {
                        strategy::Source::Kalshi => "kalshi_disconnected",
                        strategy::Source::Brti => "brti_disconnected",
                        strategy::Source::Coinbase => "coinbase_disconnected",
                        strategy::Source::Kraken => "kraken_disconnected",
                    };
                    // The opening reference arrives with each market's metadata, after Go.
                    let data = r.instrument == "current_market"
                        || (frame.heard(stream(r), i64::MIN)
                            && frame.accepted.contains(&(r.source, r.field.clone())));
                    if !frame.open[r.source as usize] || !data {
                        return Err(Failure::new(code));
                    }
                }
                let start = Start {
                    start_uuid,
                    strategy_version_id: version_id,
                    auto_transition: false,
                    settings,
                    scenario_revision: OBSERVED_REVISION.into(),
                    markets: Vec::new(),
                    settlement_manifest: Vec::new(),
                    go_utc_ms: utc,
                };
                (start, None)
            } else {
                let scenario = Scenario::parse(SCENARIO)?;
                (
                    scenario.start(start_uuid, version_id, settings, utc)?,
                    Some(scenario),
                )
            };
            start.auto_transition = auto_transition;
            if state
                .playback
                .as_mut()
                .is_some_and(|playback| !playback.join_if_finished())
                && engine
                    .paper_latest()?
                    .is_none_or(|run| run.start_uuid != start.start_uuid)
            {
                return Err(Failure::new("busy"));
            }
            let reply = engine.paper_start(start)?;
            if let Err(error) = state.begin(engine.clone(), &reply, scenario) {
                if error.code != "busy" {
                    let _ = engine.paper_control(
                        positive_id(&reply.summary.run_id)?,
                        Control::StopAfterMarket,
                    );
                }
                return Err(error);
            }
            reply_value(reply)
        }
        Request::Pause { run_id } => reply_value(engine.paper_control(run_id, Control::Pause)?),
        Request::Resume {
            run_id,
            admitted_generation,
        } => reply_value(engine.paper_resume_admitted(
            run_id,
            admitted_generation.unwrap_or_else(|| engine.paper_effective().2),
        )?),
        Request::StopAfterMarket { run_id } => {
            reply_value(engine.paper_control(run_id, Control::StopAfterMarket)?)
        }
        Request::CheckSettlement { run_id }
            if engine.paper_summary(run_id)?.scenario_revision == OBSERVED_REVISION =>
        {
            if state
                .playback
                .as_mut()
                .is_some_and(|p| !p.join_if_finished())
            {
                return Err(Failure::new("run_active"));
            }
            // Ask for one page of closed holdings' results and wait a bounded time for the reads;
            // a result that has not arrived stays pending for a later check, which reads the next
            // page.
            let go: i64 = engine
                .paper_summary(run_id)?
                .go_utc_ms
                .parse()
                .map_err(|_| Failure::new("storage"))?;
            let deadline = Instant::now() + Duration::from_secs(8);
            let results = loop {
                let at = u64::try_from(utc_now()? - go).map_err(|_| Failure::new("range"))?;
                let pending =
                    engine.paper_unsettled(run_id, at as i64, state.check_cursor.as_deref())?;
                let wanted: Vec<_> = pending.iter().map(|m| m.0.clone()).collect();
                let frame = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(Some(&wanted)))
                    .filter(|frame| frame.open[strategy::Source::Kalshi as usize]);
                // Results are read from Kalshi: without it a pending holding cannot settle.
                let Some(frame) = frame.filter(|_| !pending.is_empty()) else {
                    if pending.is_empty() {
                        state.check_cursor = None;
                        break Vec::new();
                    }
                    return Err(Failure::new("kalshi_disconnected"));
                };
                let results = settlements(&pending, &frame.results, at, go);
                if results.len() == pending.len()
                    || Instant::now() >= deadline
                    || state.stop.load(Ordering::SeqCst)
                {
                    state.check_cursor = pending.get(63).map(|m| m.0.clone());
                    break results;
                }
                thread::sleep(Duration::from_millis(250));
            };
            reply_value(engine.paper_check_settlement_with(run_id, results)?)
        }
        Request::CheckSettlement { run_id } => {
            if state
                .manual_driver
                .as_ref()
                .is_some_and(|d| d.summary.control_state != "stopped")
            {
                return Err(Failure::new("run_active"));
            }
            if state
                .playback
                .as_mut()
                .is_some_and(|p| !p.join_if_finished())
            {
                return Err(Failure::new("run_active"));
            }
            reply_value(engine.paper_check_settlement(run_id)?)
        }
        Request::Snapshot { version_id } => {
            let run = engine.paper_latest()?;
            let qualification = version_id
                .map(|id| {
                    engine
                        .paper_qualification(id)
                        .map(|proof| json!({"version_id":id.to_string(),"proof":proof}))
                })
                .transpose()?;
            let (paused, stop_after, generation) = engine.paper_effective();
            let error = state
                .playback
                .as_ref()
                .filter(|p| {
                    run.as_ref()
                        .is_some_and(|r| r.run_id == p.run_id.to_string())
                })
                .and_then(|p| *p.error.lock().unwrap());
            let origin = origin(run.as_ref().map(|r| r.scenario_revision.as_str()));
            json!({"kind":"snapshot","run":run,"qualification":qualification,"effective_paused":paused,"stop_after_market":stop_after,"effective_generation":generation.to_string(),"playback_error":error,"origin":origin})
        }
        Request::History {
            run_id,
            before_paper_market_id,
        } => {
            let page = engine.paper_history(run_id, before_paper_market_id)?;
            let origins: Vec<_> = page
                .markets
                .iter()
                .map(|m| origin(Some(&m.scenario_revision)))
                .collect();
            let mut value = json!({"kind":"history","page":page});
            if let Some(markets) = value["page"]["markets"].as_array_mut() {
                for (market, origin) in markets.iter_mut().zip(origins) {
                    market["origin"] = json!(origin);
                }
            }
            value
        }
        Request::Market {
            run_id,
            paper_market_id,
        } => {
            let run = engine.paper_summary(run_id)?;
            let origin = origin(Some(&run.scenario_revision));
            let settlement = if origin == "observed_kalshi" {
                "the market's final Kalshi result, read after close; no settlement fee"
            } else {
                "identified synthetic binary outcome; no settlement fee"
            };
            json!({"kind":"market","receipt":engine.paper_market(run_id,paper_market_id)?,"assumptions":{"origin":origin,"simulation_model":run.simulation_model,"fee_model":run.fee_model,"depth":simulation_depth(&run.simulation_model),"settlement":settlement},"run":run})
        }
        Request::Evidence {
            run_id,
            paper_market_id,
            before_evidence_id,
        } => {
            json!({"kind":"evidence","page":engine.paper_evidence(run_id,paper_market_id,before_evidence_id)?})
        }
    };
    if value["kind"] == "snapshot" {
        let (paused, stop_after, generation) = engine.paper_effective();
        value["effective_paused"] = json!(paused);
        value["stop_after_market"] = json!(stop_after);
        value["effective_generation"] = json!(generation.to_string());
    }
    if value["kind"] == "market" {
        bounded_response(&value, 64 * 1024)?;
    }
    bounded_response(&value, 256 * 1024)?;
    Ok(value)
}
fn reply_value(reply: Reply) -> Value {
    let origin = origin(Some(&reply.summary.scenario_revision));
    json!({"kind":"snapshot","run":reply.summary,"effective_paused":reply.effective_paused,"effective_generation":reply.effective_generation.to_string(),"completion_revision":reply.completion_revision,"origin":origin})
}
/// Each run's data origin, from its immutable recorded provenance; the origin names its clock.
fn origin(revision: Option<&str>) -> &'static str {
    if revision == Some(OBSERVED_REVISION) {
        "observed_kalshi"
    } else {
        "synthetic_controlled"
    }
}
fn utc_now() -> Result<i64, Failure> {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Failure::new("range"))?
            .as_millis(),
    )
    .map_err(|_| Failure::new("range"))
}
fn rules(engine: &Engine, version: i64) -> Result<metten_engine::ValidatedStrategy, Failure> {
    match engine.strategies(metten_engine::StrategyRequest::Detail {
        version_id: version,
    }) {
        Ok(metten_engine::StrategyResponse::Detail { version }) => {
            metten_engine::ValidatedStrategy::parse(version.json.as_deref().unwrap_or_default())
                .map_err(|_| Failure::new("unsupported_input"))
        }
        _ => Err(Failure::new("unsupported_input")),
    }
}
/// Final results read after close for pending holdings, as settlement inputs available `at`. A
/// result counts only when the provider's close matches the recorded one.
fn settlements(
    pending: &[(String, String, u64)],
    found: &[(String, strategy::Side, i64)],
    at: u64,
    go_utc: i64,
) -> Vec<SettlementManifestEntry> {
    pending
        .iter()
        .filter_map(|(ticker, contract, close)| {
            let (_, side, _) = found.iter().find(|(t, _, provider_close)| {
                t == ticker && provider_close.checked_sub(go_utc) == i64::try_from(*close).ok()
            })?;
            Some(SettlementManifestEntry {
                source_market_id: ticker.clone(),
                source_contract_id: contract.clone(),
                close_ms: *close,
                outcome_id: format!(
                    "{ticker}:{}",
                    if *side == strategy::Side::Yes {
                        "yes"
                    } else {
                        "no"
                    }
                ),
                winning_side: *side,
                available_ms: at,
            })
        })
        .collect()
}

/// One read of the native source owner (times in UTC ms on its clock).
#[derive(Clone, Default)]
pub struct Frame {
    /// The source owner's clock when read; heard and receipt times use the same clock.
    pub now_utc: i64,
    /// Access per `strategy::Source as usize`: connected, enabled and its stream not blocked.
    pub open: [bool; 4],
    /// Per `sources::Stream as usize`: the last frame proving that stream connected and in
    /// sequence (decision 7).
    pub heard_utc: [Option<i64>; 6],
    /// Continuity counters per stream: any change is a gap or loss. The source owner's own market
    /// rollover is not one.
    pub epochs: [u64; 6],
    /// Per stream: accepted changes were dropped, the reader stopped or the clock was rebased
    /// since the last read.
    pub lost: [bool; 6],
    /// (source, field) of every value the source owner has accepted since its stream's last loss.
    pub accepted: Vec<(strategy::Source, String)>,
    pub markets: Vec<FrameMarket>,
    /// Every accepted change since the last read, oldest first: (receipt UTC ms, stream, values).
    pub changes: Vec<(i64, usize, Vec<FrameValue>)>,
    /// Final results read after close: (market, winner, provider close UTC ms).
    pub results: Vec<(String, strategy::Side, i64)>,
    /// The result reader has tried every wanted market since that list last changed.
    pub rotated: bool,
    /// The memory reserved for `changes`, released when this read is dropped.
    pub charge: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}
impl Frame {
    /// Decision 7: the stream was heard within the last 10 seconds, and after `after_utc`.
    fn heard(&self, stream: usize, after_utc: i64) -> bool {
        self.heard_utc[stream]
            .is_some_and(|h| h > after_utc && h <= self.now_utc && self.now_utc - h < HEARD_MS)
    }
}
#[derive(Clone)]
pub struct FrameMarket {
    pub ticker: String,
    pub contract: String,
    pub open_utc: i64,
    pub verified: bool,
    /// Kalshi `floor_strike` (decision 9).
    pub opening: Option<strategy::Decimal>,
}
#[derive(Clone)]
pub struct FrameValue {
    pub source: strategy::Source,
    pub field: &'static str,
    pub side: Option<strategy::Side>,
    pub market: Option<String>,
    pub value: strategy::Decimal,
    /// Contracts shown at a book price.
    pub quantity: Option<strategy::Decimal>,
    pub identity: String,
}
/// Decision 7: a price is usable while its feed is connected, in sequence and was heard from
/// within the last 10 seconds.
const HEARD_MS: i64 = 10_000;
const WINDOW_MS: u64 = 900_000;
/// The paper guide: an opening seen later than this was missed, and its market is not entered.
const LATE_OPENING_MS: u64 = 1000;
/// Per provider: its connection stream and the source whose access it needs.
const PROVIDERS: [(source::Provider, source::Stream, strategy::Source); 3] = [
    (
        source::Provider::Kalshi,
        source::Stream::Book,
        strategy::Source::Kalshi,
    ),
    (
        source::Provider::Coinbase,
        source::Stream::Coinbase,
        strategy::Source::Coinbase,
    ),
    (
        source::Provider::Kraken,
        source::Stream::Kraken,
        strategy::Source::Kraken,
    ),
];
const KRAKEN: usize = source::Stream::Kraken as usize;
const METADATA: usize = source::Stream::Metadata as usize;
fn provider_of(stream: usize) -> usize {
    source::STREAMS[stream].provider() as usize
}
fn access(stream: usize) -> usize {
    source::STREAMS[stream].source() as usize
}

/// What the driver last sent for one binding.
struct Sent {
    binding: u32,
    stream: usize,
    value: strategy::Decimal,
    quantity: Option<strategy::Decimal>,
    identity: String,
    /// When the value was initialized: coverage starts no earlier (the binding's recovery).
    since: u64,
    lease: u64,
    /// The execution book last sent for an ask; it renews with the price's lease.
    book: Option<Book>,
}

/// Translates the source owner's accepted changes, at their receipt times, into an observed run's
/// inputs. It owns only what it already sent; the run's SourceState decides usability, the engine
/// decides purchases.
struct Observed {
    go_utc: i64,
    requirements: Vec<strategy::SourceRequirement>,
    /// Rule window edges, ms after each market's open: evaluated there with no new evidence.
    deadlines: Vec<u64>,
    catalog: Vec<strategy::BindingDescriptor>,
    epoch_ms: u64,
    open: [bool; 3],
    /// The continuity counters last read; `None` before the first read.
    epochs: Option<[u64; 6]>,
    /// Per stream: start of its continuously heard interval (run ms), and when it was last lost
    /// (UTC ms); only frames heard after a loss count again.
    span: [Option<u64>; 6],
    lost_utc: [i64; 6],
    /// Markets registered in the run's current source state: (ticker, open ms after Go, the
    /// opening reference first sent).
    markets: Vec<(String, u64, Option<strategy::Decimal>)>,
    verified: Vec<String>,
    sent: Vec<Sent>,
    number: u64,
    settled: Vec<String>,
    /// The page of unsettled holdings whose results are wanted, and where the next page starts.
    wanted: Vec<String>,
    cursor: Option<String>,
}
fn stream(r: &strategy::SourceRequirement) -> usize {
    (match (r.source, r.field.as_str()) {
        (strategy::Source::Kalshi, _) if r.instrument == "current_market" => {
            source::Stream::Metadata
        }
        (strategy::Source::Kalshi, "last_trade") => source::Stream::Trades,
        (strategy::Source::Kalshi, _) => source::Stream::Book,
        (strategy::Source::Brti, _) => source::Stream::Brti,
        (strategy::Source::Coinbase, _) => source::Stream::Coinbase,
        (strategy::Source::Kraken, _) => source::Stream::Kraken,
    }) as usize
}
fn market_of(binding: &strategy::BindingDescriptor) -> Option<&str> {
    match &binding.scope {
        strategy::BindingScope::Underlying => None,
        strategy::BindingScope::Market { market_id }
        | strategy::BindingScope::Contract { market_id, .. } => Some(market_id),
    }
}
/// When something is due within one read, in time order.
enum Due {
    Change(usize),
    Opening(String),
    Advance,
}
impl Observed {
    fn new(engine: &Engine, run: &RunSummary) -> Result<Self, Failure> {
        let rules = rules(engine, positive_id(&run.strategy_version_id)?)?;
        Ok(Self {
            go_utc: run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?,
            requirements: rules.source_requirements(),
            deadlines: rules.deadlines(),
            catalog: engine.paper_catalog(positive_id(&run.run_id)?)?,
            epoch_ms: 0,
            open: [false; 3],
            epochs: None,
            span: [None; 6],
            lost_utc: [i64::MIN; 6],
            markets: Vec::new(),
            verified: Vec::new(),
            sent: Vec::new(),
            number: 0,
            settled: Vec::new(),
            wanted: Vec::new(),
            cursor: None,
        })
    }
    /// A rotated run (decision 10) starts a fresh source state: prepare everything again.
    fn reset_if_rotated(&mut self, driver: &Driver, stop: &AtomicBool) -> Result<(), Failure> {
        if driver.context.epoch_ms != self.epoch_ms {
            self.epoch_ms = driver.context.epoch_ms;
            self.open = [false; 3];
            self.span = [None; 6];
            self.markets.clear();
            self.verified.clear();
            self.sent.clear();
            self.catalog = driver.catalog(stop)?;
        }
        Ok(())
    }
    fn requirement(&self, binding: u32) -> Option<&strategy::SourceRequirement> {
        let b = self.catalog.iter().find(|b| b.binding_id == binding)?;
        self.requirements.iter().find(|r| r.input_id == b.input_id)
    }
    /// Closed markets are retired: nothing at or after their close names them again.
    fn retire(&mut self, at: u64) {
        self.markets.retain(|(_, open, _)| open + WINDOW_MS > at);
        let markets = &self.markets;
        self.verified
            .retain(|t| markets.iter().any(|(m, ..)| m == t));
        let catalog = &self.catalog;
        self.sent.retain(|x| {
            catalog.iter().any(|b| {
                b.binding_id == x.binding
                    && market_of(b).is_none_or(|id| markets.iter().any(|(m, ..)| m == id))
            })
        });
    }
    /// Quiet coverage up to `at` for every binding of a stream heard continuously since its span
    /// began (decision 7). Kraken supplies only its latest price, never history.
    fn coverage(&self, at: u64, frame: &Frame) -> Vec<strategy::CoverageFact> {
        self.sent
            .iter()
            .filter_map(|x| {
                let s = x.stream;
                let start = self.span[s].filter(|_| {
                    s != KRAKEN
                        && self.open[provider_of(s)]
                        && frame.open[access(s)]
                        && frame.heard(s, self.lost_utc[s])
                })?;
                let from = start.max(x.since);
                (from < at).then_some(strategy::CoverageFact {
                    binding_id: x.binding,
                    start_ms: from,
                    end_ms: at,
                })
            })
            .collect()
    }
    /// One source update at `at` on `stream`, or a quiet certificate on the first covered stream.
    /// An input that advances the clock carries every heard stream's coverage, so rolling history
    /// on several streams warms up together.
    fn update(
        &self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        stream: Option<usize>,
        updates: Vec<source::BindingUpdate>,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let coverage = if driver.virtual_ms < at {
            self.coverage(at, frame)
        } else {
            Vec::new()
        };
        let Some(s) = stream.or_else(|| {
            let first = coverage.first()?;
            self.sent
                .iter()
                .find(|x| x.binding == first.binding_id)
                .map(|x| x.stream)
        }) else {
            return Ok(());
        };
        if updates.is_empty() && coverage.is_empty() {
            return Ok(());
        }
        let token = driver.context.tokens[s];
        driver.event(
            at,
            source::SourceEvent::Update {
                stream: source::STREAMS[s],
                token,
                updates,
                coverage,
            },
            stop,
        )
    }
    fn step(
        &mut self,
        driver: &mut Driver,
        mut frame: Frame,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let Ok(at) = u64::try_from(frame.now_utc - self.go_utc) else {
            return Ok(());
        };
        if at < driver.virtual_ms {
            // Only a clock rebase steps back: the next read treats every feed as lost.
            self.epochs = Some([0; 6]);
            return Ok(());
        }
        self.reset_if_rotated(driver, stop)?;
        let run = driver.context.run_id;
        let last = driver.virtual_ms;
        // A closed feed, a gap, a revocation, dropped changes or a rebase since the last read end
        // the connection for paper, dated at the last input so nothing covers the hole (U3). This
        // read's changes from that provider may straddle the hole and are dropped, even on the
        // first read.
        // shortcut: a reconnect's fresh snapshot in the same read is dropped too, so a quiet book
        // waits for its next change; record each change's continuity counter if that matters.
        let mut lost = [false; 3];
        for (p, (provider, connection, source)) in PROVIDERS.into_iter().enumerate() {
            let streams = (0..6).filter(|&s| provider_of(s) == p);
            lost[p] = (self.open[p] && !frame.open[source as usize])
                || streams
                    .clone()
                    .any(|s| frame.lost[s] || self.epochs.is_some_and(|e| e[s] != frame.epochs[s]));
            if !lost[p] {
                continue;
            }
            for s in streams {
                self.lost_utc[s] = frame.now_utc;
            }
            if self.open[p] {
                let token = driver.context.tokens[connection as usize];
                driver.event(
                    last,
                    source::SourceEvent::Connection {
                        provider,
                        token,
                        state: source::Connection::Disconnected,
                    },
                    stop,
                )?;
                self.open[p] = false;
                self.sent.retain(|x| provider_of(x.stream) != p);
                if p == 0 {
                    self.verified.clear();
                }
            }
        }
        self.epochs = Some(frame.epochs);
        for s in 0..6 {
            if frame.open[access(s)] && frame.heard(s, self.lost_utc[s]) {
                self.span[s].get_or_insert(at);
            } else {
                self.span[s] = None;
            }
        }
        for (p, (provider, connection, source)) in PROVIDERS.into_iter().enumerate() {
            if !self.open[p] && frame.open[source as usize] {
                let token = driver.context.tokens[connection as usize];
                driver.event(
                    last,
                    source::SourceEvent::Connection {
                        provider,
                        token,
                        state: source::Connection::Open,
                    },
                    stop,
                )?;
                self.open[p] = true;
            }
        }
        // Markets as the source owner discovers and verifies them; at most two at a time.
        let metadata = driver.context.tokens[METADATA];
        for m in &frame.markets {
            let Ok(open) = u64::try_from(m.open_utc - self.go_utc) else {
                continue;
            };
            let known = self.markets.iter().find(|(t, ..)| *t == m.ticker).cloned();
            // A replaced schedule, or an opening reference changed after it was sent (decision
            // 9), never re-verifies the registered market: purchases stay blocked.
            let replaced = known.as_ref().is_some_and(|(_, o, reference)| {
                *o != open || reference.is_some_and(|r| m.opening != Some(r))
            });
            if !m.verified || replaced || !self.open[0] || open + WINDOW_MS <= at {
                if known.is_some() && (!m.verified || replaced) && self.verified.contains(&m.ticker)
                {
                    self.verified.retain(|t| *t != m.ticker);
                    // Revoked metadata revokes the market's prices too: restart them from scratch.
                    let catalog = &self.catalog;
                    self.sent.retain(|x| {
                        !catalog.iter().any(|b| {
                            b.binding_id == x.binding && market_of(b) == Some(m.ticker.as_str())
                        })
                    });
                    driver.event(
                        last,
                        source::SourceEvent::Metadata {
                            token: metadata,
                            market_id: m.ticker.clone(),
                            verified: false,
                        },
                        stop,
                    )?;
                }
                continue;
            }
            if known.is_none() {
                if self.markets.len() == 2 {
                    continue;
                }
                driver.event(
                    last,
                    source::SourceEvent::RegisterMarket {
                        token: metadata,
                        descriptor: strategy::MarketDescriptor {
                            series_id: "btc15m".into(),
                            market_id: m.ticker.clone(),
                            contract_id: m.contract.clone(),
                            open_ms: open as i64,
                            close_ms: (open + WINDOW_MS) as i64,
                        },
                        bindings: vec![],
                        capabilities: vec![],
                    },
                    stop,
                )?;
                if driver.context.epoch_ms != self.epoch_ms {
                    // Rotated at capacity (decision 10): the next read starts afresh.
                    return Ok(());
                }
                self.markets.push((m.ticker.clone(), open, None));
                self.catalog = driver.catalog(stop)?;
            }
            if !self.verified.contains(&m.ticker) {
                driver.event(
                    last,
                    source::SourceEvent::Metadata {
                        token: metadata,
                        market_id: m.ticker.clone(),
                        verified: true,
                    },
                    stop,
                )?;
                self.verified.push(m.ticker.clone());
            }
            // Decision 9: every opening reference binding of the market, as soon as Kalshi shows it.
            let Some(value) = m.opening else {
                continue;
            };
            let updates: Vec<_> = self
                .catalog
                .iter()
                .filter(|b| {
                    market_of(b) == Some(m.ticker.as_str())
                        && !self.sent.iter().any(|x| x.binding == b.binding_id)
                })
                .filter_map(|b| {
                    let r = self
                        .requirement(b.binding_id)
                        .filter(|r| r.field == "opening_reference")?;
                    Some(source::BindingUpdate {
                        binding: b.clone(),
                        unit: r.unit,
                        value: Some(source::ValueUpdate::Initialize(value)),
                        valid_until_ms: Some(open + WINDOW_MS),
                    })
                })
                .collect();
            if updates.is_empty() {
                continue;
            }
            let sent: Vec<_> = updates.iter().map(|u| u.binding.binding_id).collect();
            self.update(driver, &frame, last, Some(METADATA), updates, stop)?;
            for binding in sent {
                self.sent.push(Sent {
                    binding,
                    stream: METADATA,
                    value,
                    quantity: None,
                    identity: String::new(),
                    since: last,
                    lease: open + WINDOW_MS,
                    book: None,
                });
            }
            if let Some(market) = self.markets.iter_mut().find(|(t, ..)| *t == m.ticker) {
                market.2 = Some(value);
            }
        }
        // Every accepted change at its receipt time, with each opening, close and rule deadline,
        // in time order. At the same time changes come first: no evaluation spends a book whose
        // change is due.
        let changes = std::mem::take(&mut frame.changes);
        let mut due: Vec<(u64, u8, Due)> = changes
            .iter()
            .enumerate()
            .map(|(i, (utc, _, _))| {
                let t = u64::try_from(utc - self.go_utc).unwrap_or(0);
                (t.clamp(last, at), 0, Due::Change(i))
            })
            .collect();
        for (ticker, open, _) in &self.markets {
            if last < *open && *open <= at && at - open <= LATE_OPENING_MS {
                due.push((*open, 1, Due::Opening(ticker.clone())));
            }
            for t in self
                .deadlines
                .iter()
                .map(|d| open + d)
                .chain([open + WINDOW_MS])
            {
                if last < t && t <= at {
                    due.push((t, 2, Due::Advance));
                }
            }
        }
        due.sort_by_key(|(t, rank, _)| (*t, *rank));
        for (t, _, item) in due {
            self.retire(t);
            match item {
                Due::Change(i) => {
                    let (_, s, values) = &changes[i];
                    self.change(driver, &frame, t, *s, values, lost[provider_of(*s)], stop)?;
                }
                Due::Opening(ticker) => {
                    self.update(driver, &frame, t, None, vec![], stop)?;
                    driver.event(t, source::SourceEvent::Boundary { market_id: ticker }, stop)?;
                    if driver.context.epoch_ms != self.epoch_ms {
                        // Rotated (decision 10): this read describes the old state; start afresh.
                        return Ok(());
                    }
                }
                Due::Advance => {
                    self.update(driver, &frame, t, None, vec![], stop)?;
                    if driver.virtual_ms < t {
                        driver.submit(t, Payload::Advance, stop)?;
                    }
                }
            }
        }
        self.retire(at);
        // Renew leases before they lapse while their feed is heard, with the books bound to them
        // under the same observation.
        for s in 0..6 {
            let Some(heard) = frame.heard_utc[s]
                .filter(|_| frame.open[access(s)] && frame.heard(s, self.lost_utc[s]))
            else {
                continue;
            };
            let lease = u64::try_from(heard - self.go_utc + HEARD_MS).unwrap_or(0);
            let mut updates = Vec::new();
            let mut books = Vec::new();
            for i in 0..self.sent.len() {
                let x = &self.sent[i];
                if x.stream != s || x.lease >= at + HEARD_MS as u64 / 2 || lease <= x.lease {
                    continue;
                }
                let (Some(binding), Some(unit)) = (
                    self.catalog
                        .iter()
                        .find(|b| b.binding_id == x.binding)
                        .cloned(),
                    self.requirement(x.binding).map(|r| r.unit),
                ) else {
                    continue;
                };
                let x = &mut self.sent[i];
                x.lease = lease;
                updates.push(source::BindingUpdate {
                    binding,
                    unit,
                    value: None,
                    valid_until_ms: Some(lease),
                });
                if let Some(book) = x
                    .book
                    .as_mut()
                    .filter(|b| b.source_generation == driver.context.generation)
                {
                    book.valid_until_ms = lease;
                    books.push(book.clone());
                }
            }
            if updates.is_empty() {
                continue;
            }
            self.update(driver, &frame, at, Some(s), updates, stop)?;
            for book in books {
                driver.submit(at, Payload::Book(book), stop)?;
            }
        }
        // Holdings settle only from each market's final result, read after close, one page of
        // up to 64 at a time: once the reader has tried every wanted market, the next page.
        if frame.rotated && !self.wanted.is_empty() {
            self.cursor = self.wanted.get(63).cloned();
        }
        let pending = driver
            .engine
            .paper_unsettled(run, at as i64, self.cursor.as_deref())?;
        self.wanted = pending.iter().map(|m| m.0.clone()).collect();
        self.settled.retain(|t| self.wanted.contains(t));
        for entry in settlements(&pending, &frame.results, at, self.go_utc) {
            if !self.settled.contains(&entry.source_market_id) {
                self.settled.push(entry.source_market_id.clone());
                driver.submit(at, Payload::Settlement(entry), stop)?;
            }
        }
        Ok(())
    }
    /// One accepted change at its receipt time `at`. Decision 8: a book change is an observation
    /// only when the bound price or its quantity changes; other feeds observe each new provider
    /// identity.
    #[allow(clippy::too_many_arguments)]
    fn change(
        &mut self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        s: usize,
        values: &[FrameValue],
        lost: bool,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        if lost
            || !self.open[provider_of(s)]
            || !frame.open[access(s)]
            || !frame.heard(s, self.lost_utc[s])
        {
            return Ok(());
        }
        let lease = at + HEARD_MS as u64;
        let mut updates = Vec::new();
        let mut entries: Vec<Sent> = Vec::new();
        let mut books = Vec::new();
        for value in values {
            if value
                .market
                .as_ref()
                .is_some_and(|m| !self.verified.contains(m))
            {
                continue;
            }
            // Every catalog binding whose requirement and scope this value supplies.
            for binding in &self.catalog {
                let Some(r) = self
                    .requirements
                    .iter()
                    .find(|r| r.input_id == binding.input_id)
                else {
                    continue;
                };
                let scoped = match &binding.scope {
                    strategy::BindingScope::Underlying => value.market.is_none(),
                    strategy::BindingScope::Contract {
                        market_id, side, ..
                    } => value.market.as_ref() == Some(market_id) && value.side == Some(*side),
                    strategy::BindingScope::Market { .. } => false,
                };
                if r.source != value.source || r.field != value.field || !scoped {
                    continue;
                }
                let previous = self.sent.iter().find(|x| x.binding == binding.binding_id);
                let book = matches!(value.field, "bid" | "buyable_ask");
                if previous.is_some_and(|x| {
                    if book {
                        (x.value, x.quantity) == (value.value, value.quantity)
                    } else {
                        x.identity == value.identity
                    }
                }) {
                    continue;
                }
                let (update, number) = match previous {
                    None => (source::ValueUpdate::Initialize(value.value), 0),
                    Some(_) => {
                        self.number = self
                            .number
                            .checked_add(1)
                            .ok_or_else(|| Failure::new("resource_limit"))?;
                        (
                            source::ValueUpdate::Observation {
                                number: self.number,
                                value: value.value,
                            },
                            self.number,
                        )
                    }
                };
                updates.push(source::BindingUpdate {
                    binding: binding.clone(),
                    unit: r.unit,
                    value: Some(update),
                    valid_until_ms: Some(lease),
                });
                if value.field == "buyable_ask"
                    && let (
                        Some(side),
                        Some(market),
                        Some(quantity),
                        strategy::BindingScope::Contract { contract_id, .. },
                    ) = (value.side, &value.market, value.quantity, &binding.scope)
                {
                    books.push(Book {
                        source_market_id: market.clone(),
                        source_contract_id: contract_id.clone(),
                        side,
                        binding_id: binding.binding_id,
                        source_generation: 0,
                        value_transaction: 0,
                        observation_number: number,
                        ask: value.value,
                        available_millionths: u64::try_from(quantity.millionths()).unwrap_or(0),
                        accepted_ms: at,
                        valid_until_ms: lease,
                    });
                }
                entries.push(Sent {
                    binding: binding.binding_id,
                    stream: s,
                    value: value.value,
                    quantity: value.quantity,
                    identity: value.identity.clone(),
                    since: previous.map_or(at, |x| x.since),
                    lease,
                    book: None,
                });
            }
        }
        if updates.is_empty() {
            return Ok(());
        }
        self.update(driver, frame, at, Some(s), updates, stop)?;
        for entry in entries {
            self.sent.retain(|x| x.binding != entry.binding);
            self.sent.push(entry);
        }
        for mut book in books {
            book.value_transaction = driver.context.last_value_transaction;
            book.source_generation = driver.context.generation;
            driver.submit(at, Payload::Book(book.clone()), stop)?;
            if let Some(x) = self.sent.iter_mut().find(|x| x.binding == book.binding_id) {
                x.book = Some(book);
            }
        }
        Ok(())
    }
}

struct Driver {
    engine: Arc<Engine>,
    context: InputContext,
    bindings: Vec<strategy::BindingDescriptor>,
    summary: RunSummary,
    scenario: Scenario,
    ordinal: i64,
    virtual_ms: u64,
    /// Every confirmed input, for tests to read what the driver claimed.
    #[cfg(test)]
    log: Vec<Input>,
}
impl Driver {
    fn new(
        engine: Arc<Engine>,
        context: InputContext,
        bindings: Vec<strategy::BindingDescriptor>,
        summary: RunSummary,
        scenario: Scenario,
    ) -> Self {
        Self {
            engine,
            context,
            bindings,
            summary,
            scenario,
            ordinal: 0,
            virtual_ms: 0,
            #[cfg(test)]
            log: Vec::new(),
        }
    }
    fn submit(&mut self, at: u64, payload: Payload, stop: &AtomicBool) -> Result<(), Failure> {
        let input = Input {
            context: self.context,
            ordinal: self
                .ordinal
                .checked_add(1)
                .ok_or_else(|| Failure::new("resource_limit"))?,
            virtual_ms: at,
            payload,
        };
        let reply = self.retry(stop, |engine| engine.paper_input(input.clone()))?;
        self.ordinal = input.ordinal;
        self.context = reply
            .context
            .ok_or_else(|| Failure::new("stopped_context"))?;
        self.summary = reply.summary;
        self.virtual_ms = at;
        #[cfg(test)]
        self.log.push(input);
        Ok(())
    }
    /// Calls the engine, waiting out a briefly busy paper owner (another job in flight).
    fn retry<T>(
        &self,
        stop: &AtomicBool,
        call: impl Fn(&Engine) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let mut attempts = 0;
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(Failure::new("stopped_context"));
            }
            match call(&self.engine) {
                Err(error) if error.code == "busy" && attempts < 100 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(5));
                }
                result => return result,
            }
        }
    }
    fn catalog(&self, stop: &AtomicBool) -> Result<Vec<strategy::BindingDescriptor>, Failure> {
        let run = self.context.run_id;
        self.retry(stop, |engine| engine.paper_catalog(run))
    }
    fn event(
        &mut self,
        at: u64,
        event: source::SourceEvent,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        self.submit(
            at,
            Payload::Source(source::Envelope {
                clock: source::Clock {
                    at_ms: at,
                    receipt_ms: at,
                    received_through_ms: at,
                    completed_frontier_ms: self
                        .summary
                        .last_evaluated_through_ms
                        .parse()
                        .map_err(|_| Failure::new("storage"))?,
                },
                provider_identity: Some(origin(Some(&self.summary.scenario_revision)).into()),
                provider_time_utc: None,
                event,
            }),
            stop,
        )
    }
    fn prepare(&mut self, stop: &AtomicBool) -> Result<(), Failure> {
        self.event(
            0,
            source::SourceEvent::Connection {
                provider: source::Provider::Kalshi,
                token: self.context.tokens[source::Stream::Book as usize],
                state: source::Connection::Open,
            },
            stop,
        )?;
        let markets = self
            .scenario
            .markets
            .iter()
            .map(|m| m.source_market_id.clone())
            .collect::<Vec<_>>();
        for market_id in markets {
            self.event(
                0,
                source::SourceEvent::Metadata {
                    token: self.context.tokens[source::Stream::Metadata as usize],
                    market_id,
                    verified: true,
                },
                stop,
            )?;
        }
        self.observations(0, stop)
    }
    fn observations(&mut self, at: u64, stop: &AtomicBool) -> Result<(), Failure> {
        let mut updates = Vec::new();
        let mut books = Vec::new();
        for observation in self.scenario.observations.iter().filter(|o| o.at_ms == at) {
            let initialized = self
                .scenario
                .observations
                .iter()
                .any(|o| o.source_market_id == observation.source_market_id && o.at_ms < at);
            let number = self
                .scenario
                .observations
                .iter()
                .filter(|o| {
                    o.source_market_id == observation.source_market_id
                        && o.at_ms > 0
                        && o.at_ms <= at
                })
                .count() as u64;
            for binding in &self.bindings {
                let strategy::BindingScope::Contract {
                    market_id,
                    contract_id,
                    side,
                } = &binding.scope
                else {
                    return Err(Failure::new("unsupported_input"));
                };
                if *market_id != observation.source_market_id {
                    continue;
                }
                let price = strategy::Decimal::parse(if *side == strategy::Side::Yes {
                    &observation.yes_ask
                } else {
                    &observation.no_ask
                })
                .map_err(|_| Failure::new("range"))?;
                updates.push(source::BindingUpdate {
                    binding: binding.clone(),
                    unit: strategy::RuleUnit::ContractCents,
                    value: Some(if initialized {
                        source::ValueUpdate::Observation {
                            number,
                            value: price,
                        }
                    } else {
                        source::ValueUpdate::Initialize(price)
                    }),
                    valid_until_ms: Some(observation.valid_until_ms),
                });
                books.push(Book {
                    source_market_id: market_id.clone(),
                    source_contract_id: contract_id.clone(),
                    side: *side,
                    binding_id: binding.binding_id,
                    source_generation: self.context.generation,
                    value_transaction: 0,
                    observation_number: number,
                    ask: price,
                    available_millionths: observation
                        .available_millionths
                        .parse()
                        .map_err(|_| Failure::new("range"))?,
                    accepted_ms: at,
                    valid_until_ms: observation.valid_until_ms,
                });
            }
        }
        if !updates.is_empty() {
            self.event(
                at,
                source::SourceEvent::Update {
                    stream: source::Stream::Book,
                    token: self.context.tokens[source::Stream::Book as usize],
                    updates,
                    coverage: Vec::new(),
                },
                stop,
            )?;
            for mut book in books {
                book.value_transaction = self.context.last_value_transaction;
                book.source_generation = self.context.generation;
                self.submit(at, Payload::Book(book), stop)?;
            }
        }
        Ok(())
    }
    fn advance(&mut self, target: u64, stop: &AtomicBool) -> Result<(), Failure> {
        let mut times = self
            .scenario
            .observations
            .iter()
            .map(|o| o.at_ms)
            .chain(
                self.scenario
                    .markets
                    .iter()
                    .filter_map(|m| u64::try_from(m.open_ms).ok()),
            )
            .chain(self.scenario.settlements.iter().map(|s| s.available_ms))
            .filter(|at| *at > self.virtual_ms && *at <= target)
            .collect::<Vec<_>>();
        times.sort_unstable();
        times.dedup();
        for at in times {
            let settlements = self
                .scenario
                .settlements
                .iter()
                .filter(|s| s.available_ms == at)
                .cloned()
                .collect::<Vec<_>>();
            for settlement in settlements {
                self.submit(at, Payload::Settlement(settlement), stop)?;
                if matches!(
                    self.summary.control_state.as_str(),
                    "stopped" | "unresolved"
                ) {
                    return Ok(());
                }
            }
            let boundaries = self
                .scenario
                .markets
                .iter()
                .filter(|m| m.open_ms == at as i64)
                .map(|m| m.source_market_id.clone())
                .collect::<Vec<_>>();
            for market_id in boundaries {
                self.event(at, source::SourceEvent::Boundary { market_id }, stop)?;
            }
            self.observations(at, stop)?;
            if self.summary.control_state == "stopped" {
                return Ok(());
            }
        }
        if target > self.virtual_ms {
            self.submit(target, Payload::Advance, stop)?;
        }
        Ok(())
    }
}

impl NativePaper {
    fn manual() -> Self {
        Self {
            manual: true,
            ..Self::default()
        }
    }
    fn advance_manual(&mut self, target: u64, stop: &AtomicBool) -> Result<(), Failure> {
        let driver = self
            .manual_driver
            .as_mut()
            .ok_or_else(|| Failure::new("stopped_context"))?;
        if target < driver.virtual_ms || target - driver.virtual_ms > 1000 {
            return Err(Failure::new("range"));
        }
        if driver.ordinal == 0 {
            driver.prepare(stop)?;
        }
        driver.advance(target, stop)
    }
}

pub fn check_entry() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--paper-check")) {
        return None;
    }
    let result = (|| {
        let path = args.next().ok_or_else(|| Failure::new("invalid_request"))?;
        if args.next().is_some() {
            return Err(Failure::new("invalid_request"));
        }
        let mut stop = StopInput::new()?;
        let value = check(std::path::Path::new(&path), &mut || stop.check())?;
        println!("{}", value);
        Ok::<(), Failure>(())
    })();
    Some(match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("paper_check_failed: {}", error.code);
            1
        }
    })
}

struct StopInput {
    flags: i32,
    bytes: Vec<u8>,
}
impl StopInput {
    fn new() -> Result<Self, Failure> {
        // Headless entry owns stdin exclusively; no Tauri or credential setup has run.
        let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_GETFL) };
        if flags < 0
            || unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, flags | libc::O_NONBLOCK) }
                < 0
        {
            return Err(Failure::new("unavailable"));
        }
        Ok(Self {
            flags,
            bytes: Vec::new(),
        })
    }
    fn check(&mut self) -> Result<(), Failure> {
        let mut bytes = [0_u8; 64];
        let read =
            unsafe { libc::read(libc::STDIN_FILENO, bytes.as_mut_ptr().cast(), bytes.len()) };
        if read > 0 {
            self.bytes.extend_from_slice(&bytes[..read as usize]);
            if self.bytes.len() > 64 {
                return Err(Failure::new("invalid_request"));
            }
            if self.bytes.ends_with(b"\n") {
                return Err(Failure::new(if self.bytes == b"STOP\n" {
                    "canceled"
                } else {
                    "invalid_request"
                }));
            }
        } else if read < 0
            && std::io::Error::last_os_error().kind() != std::io::ErrorKind::WouldBlock
        {
            return Err(Failure::new("unavailable"));
        }
        Ok(())
    }
}
impl Drop for StopInput {
    fn drop(&mut self) {
        unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFL, self.flags) };
    }
}

/// The check's first session loses every venue reply and lookup, so it must quit with the
/// purchase unresolved and reconcile it from the venue's record after reopening.
struct Unanswered(Box<dyn Venue>);
impl Venue for Unanswered {
    fn submit(&mut self, order: &Order) -> Option<Fill> {
        let _ = self.0.submit(order);
        None
    }
    fn lookup(&mut self, _: &str) -> Option<(Order, Fill)> {
        None
    }
}

fn check(
    path: &std::path::Path,
    cancel: &mut dyn FnMut() -> Result<(), Failure>,
) -> Result<Value, Failure> {
    use std::os::unix::fs::MetadataExt;
    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| Failure::new("invalid_workspace"))?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
        || std::fs::read_dir(path)
            .map_err(|_| Failure::new("invalid_workspace"))?
            .next()
            .is_some()
    {
        return Err(Failure::new("invalid_workspace"));
    }
    cancel()?;
    let engine = Arc::new(
        Engine::open_with_venue(path.join("session.sqlite"), |venue| {
            Box::new(Unanswered(venue))
        })
        .map_err(|_| Failure::new("storage"))?,
    );
    let text = include_str!("../../examples/learning.json");
    let version = match engine
        .strategies(metten_engine::StrategyRequest::Save {
            json: text.into(),
            reviewed_json: text.into(),
        })
        .map_err(|_| Failure::new("storage"))?
    {
        metten_engine::StrategyResponse::Saved { version } => version.id,
        _ => return Err(Failure::new("unconfirmed")),
    };
    let mut state = NativePaper::manual();
    let invoke = |engine: Arc<Engine>, state: &mut NativePaper, body: Value| {
        let request = decode(&tauri::ipc::InvokeBody::Json(body))?;
        dispatch(engine, state, request)
    };
    for refused in [
        json!({"operation":"start_live","balance":"100"}),
        json!({"operation":"snapshot","settlement":{"amount":"100"}}),
        json!({"operation":"snapshot","version_id":"01"}),
        json!({"operation":"start","start_uuid":"00000000-0000-4000-8000-000000000001","version_id":version,"auto_transition":"true","settings":{"quantity":"10","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false}}),
    ] {
        if decode(&tauri::ipc::InvokeBody::Json(refused))
            .err()
            .is_none_or(|error| error.code != "invalid_request")
        {
            return Err(Failure::new("unconfirmed"));
        }
    }
    let first = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"start","start_uuid":"00000000-0000-4000-8000-000000000001","version_id":version,"settings":{"quantity":"10","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false}}),
    )?;
    if first["run"]["auto_transition"] != false || !first["run"]["transition_market"].is_null() {
        return Err(Failure::new("unconfirmed"));
    }
    let run = first["run"]["run_id"]
        .as_str()
        .ok_or_else(|| Failure::new("unconfirmed"))?
        .to_string();
    let stopped = AtomicBool::new(false);
    for at in (0..=61000).step_by(1000) {
        cancel()?;
        state.advance_manual(at, &stopped)?;
    }
    // The reply is lost: nothing is debited, the reservation stays and the purchase is checked.
    let pending = invoke(engine.clone(), &mut state, json!({"operation":"snapshot"}))?;
    if pending["run"]["cash"] != "10000000000"
        || pending["run"]["reserved"] != "263200000"
        || pending["run"]["daily_risk"]["pending_attempts"] != "263200000"
        || pending["run"]["daily_risk"]["settled_net"] != "0"
        || pending["run"]["recovery"]["state"] != "dispatched"
    {
        return Err(Failure::new("unconfirmed"));
    }
    let history = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"history","run_id":run}),
    )?;
    let rows = history["page"]["markets"]
        .as_array()
        .ok_or_else(|| Failure::new("unconfirmed"))?;
    if rows.len() != 1
        || rows[0]["source_market_id"] != "KXBTC15M-PAPER-NEXT"
        || rows[0]["side"] != "no"
        || rows[0]["attempt_state"] != "dispatched"
        || rows[0]["reason"] != "checking_purchase"
        || rows[0]["filled_quantity"] != "0"
        || !rows[0]["settled_net"].is_null()
    {
        return Err(Failure::new("unconfirmed"));
    }
    let market = rows[0]["paper_market_id"]
        .as_str()
        .ok_or_else(|| Failure::new("unconfirmed"))?
        .to_string();
    cancel()?;
    engine.fence_paper_quit();
    state.stop(Instant::now() + Duration::from_secs(2));
    engine
        .stop_and_save()
        .map_err(|_| Failure::new("storage"))?;
    drop(state);
    drop(engine);
    let engine =
        Arc::new(Engine::open(path.join("session.sqlite")).map_err(|_| Failure::new("storage"))?);
    let mut state = NativePaper::manual();
    // Startup reconciliation confirms the original order from the venue; the run stays stopped.
    let reopen = invoke(engine.clone(), &mut state, json!({"operation":"snapshot"}))?;
    let recovered = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"history","run_id":run}),
    )?;
    let row = &recovered["page"]["markets"][0];
    if reopen["run"]["cash"] != "9736870000"
        || reopen["run"]["reserved"] != "0"
        || reopen["run"]["control_state"] != "stopped"
        || reopen["run"]["virtual_frontier_ms"] != "61000"
        || reopen["run"]["recovery"]["state"] != "full"
        || reopen["run"]["recovery"]["interrupted"] != "no_outcome"
        || row["filled_quantity"] != "10"
        || row["cost"] != "250000000"
        || row["fee"] != "13130000"
        || row["attempt_count"] != "1"
    {
        return Err(Failure::new("unconfirmed"));
    }
    cancel()?;
    let settled = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"check_settlement","run_id":run}),
    )?;
    let duplicate = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"check_settlement","run_id":run}),
    )?;
    if settled != duplicate
        || settled["run"]["cash"] != "10736870000"
        || settled["run"]["virtual_frontier_ms"] != "901000"
        || settled["run"]["last_evaluated_through_ms"] != reopen["run"]["last_evaluated_through_ms"]
        || settled["run"]["completed_ordinal"] != reopen["run"]["completed_ordinal"]
    {
        return Err(Failure::new("unconfirmed"));
    }
    let receipt = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"market","run_id":run,"paper_market_id":market}),
    )?;
    if receipt["receipt"]["settled_net"] != "736870000"
        || receipt["assumptions"]["simulation_model"] != SIMULATION_MODEL
    {
        return Err(Failure::new("unconfirmed"));
    }
    let qualification = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"snapshot","version_id":version}),
    )?["qualification"]
        .clone();
    if qualification != json!({"version_id":version,"proof":null}) {
        return Err(Failure::new("unconfirmed"));
    }
    let second = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"start","start_uuid":"00000000-0000-4000-8000-000000000002","version_id":version,"auto_transition":true,"settings":{"quantity":"101","minimum_price":"0","maximum_price":"90","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false}}),
    )?;
    let second_run = second["run"]["run_id"]
        .as_str()
        .ok_or_else(|| Failure::new("unconfirmed"))?
        .to_string();
    for at in (0..=901000).step_by(1000) {
        cancel()?;
        state.advance_manual(at, &stopped)?;
    }
    // 101 requested against 100 available: one partial IOC, then no newer observation to retry.
    let partial = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"history","run_id":second_run}),
    )?;
    let rows = partial["page"]["markets"]
        .as_array()
        .ok_or_else(|| Failure::new("unconfirmed"))?;
    if rows.len() != 1
        || rows[0]["attempt_state"] != "partial"
        || rows[0]["attempt_count"] != "1"
        || rows[0]["filled_quantity"] != "100"
        || rows[0]["cost"] != "2500000000"
        || rows[0]["fee"] != "131250000"
        || rows[0]["settled_net"] != "7368750000"
        || rows[0]["paper_market_id"] == market
        || engine.paper_latest()?.is_none_or(|r| {
            r.cash != "17368750000"
                || !r.auto_transition
                || r.transition_market.is_some()
                || r.daily_risk.is_none_or(|risk| {
                    risk.mode != "paper"
                        || risk.settled_net != "7368750000"
                        || risk.pending_holdings != "0"
                })
        })
    {
        return Err(Failure::new("unconfirmed"));
    }
    let snapshot = invoke(
        engine.clone(),
        &mut state,
        json!({"operation":"snapshot","version_id":version}),
    )?;
    if snapshot["qualification"] != qualification
        || snapshot["run"]["quantity"] != "101"
        || snapshot["run"]["maximum_price"] != "90"
    {
        return Err(Failure::new("unconfirmed"));
    }
    state.stop(Instant::now() + Duration::from_secs(2));
    engine
        .stop_and_save()
        .map_err(|_| Failure::new("storage"))?;
    Ok(
        json!({"protocol":"metten-paper-check-v1","kind":"paper_check","origin":"synthetic_controlled","pending_debit":"263200000","settled_cash":"10736870000","settled_net":"736870000","partial_fill_quantity":"100","recovered_attempt_state":"full","checks":["native_decode_dispatch","shared_learning_evaluator","finite_full_partial","exact_fee_settlement","numeric_identity_history","stopped_reopen","settlement_idempotency","lost_reply_reconciliation","paper_qualification_and_transition_authorization"]}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt;
    struct Workspace(std::path::PathBuf);
    impl Workspace {
        fn new() -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "metten-paper-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .unwrap();
            Self(path)
        }
    }
    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    const WINDOW: i64 = 900_000;
    fn save(engine: &Engine, text: &str) -> i64 {
        match engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        {
            metten_engine::StrategyResponse::Saved { version } => version.id.parse().unwrap(),
            other => panic!("save: {other:?}"),
        }
    }
    fn learning(engine: &Engine) -> i64 {
        save(engine, include_str!("../../examples/learning.json"))
    }
    fn price(text: &str) -> strategy::Decimal {
        strategy::Decimal::parse(text).unwrap()
    }
    /// A strategy buying `side` once every condition holds, during `during` when given.
    fn rules(inputs: &str, measurements: &str, side: &str, conditions: &str) -> String {
        format!(
            r#"{{"format":2,"name":"Observed driver test","inputs":[{inputs}],"measurements":[{measurements}],"purchase_options":[{{"id":"buy","side":{{"type":"fixed","side":"{side}"}},"when":{{"type":"all","conditions":[{conditions}]}}}}]}}"#
        )
    }
    fn ask_input(id: &str, side: &str) -> String {
        format!(
            r#"{{"id":"{id}","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"{side}"}}"#
        )
    }
    fn underlying_input(id: &str, source: &str, field: &str) -> String {
        format!(
            r#"{{"id":"{id}","source":"{source}","instrument":"btc_usd","field":"{field}","unit":"usd_per_btc"}}"#
        )
    }
    const OPENING_INPUT: &str = r#"{"id":"opening","source":"kalshi","instrument":"current_market","field":"opening_reference","unit":"usd_per_btc"}"#;
    fn compare(reference: &str, comparison: &str, value: &str, unit: &str) -> String {
        format!(
            r#"{{"type":"compare","left":{{"reference":"{reference}"}},"comparison":"{comparison}","right":{{"value":"{value}","unit":"{unit}"}}}}"#
        )
    }
    /// Buys YES while its ask is at most 50.
    fn yes_at_most_50() -> String {
        rules(
            &ask_input("yes_ask", "yes"),
            "",
            "yes",
            &compare("yes_ask", "at_most", "50", "contract_cents"),
        )
    }
    /// Market `n` opens `n` windows after Go, plus five seconds (worker ms; Go is worker time 0).
    fn open(n: i64) -> u64 {
        (5000 + n * WINDOW) as u64
    }
    fn ticker(n: i64) -> String {
        format!("KXBTC15M-M{n}")
    }
    fn descriptor(n: i64) -> strategy::MarketDescriptor {
        strategy::MarketDescriptor {
            series_id: "KXBTC15M".into(),
            market_id: ticker(n),
            contract_id: ticker(n),
            open_ms: open(n) as i64,
            close_ms: (open(n) as i64) + WINDOW,
        }
    }
    fn observed_start(version: i64, go: i64) -> Start {
        Start {
            start_uuid: "00000000-0000-4000-8000-000000000009".into(),
            strategy_version_id: version,
            auto_transition: false,
            settings: Settings {
                quantity: 10,
                minimum_price: price("0"),
                maximum_price: price("100"),
                starting_balance: 100 * DOLLAR,
                limits: Some(DailyLimits {
                    maximum_loss: 50 * DOLLAR,
                    profit_target: None,
                    resume_next_day: true,
                }),
            },
            scenario_revision: OBSERVED_REVISION.into(),
            markets: Vec::new(),
            settlement_manifest: Vec::new(),
            go_utc_ms: go,
        }
    }
    use crate::providers::{Fence, Intake, Provider, SourceWorker, memory::Memory};
    /// A source worker as the app runs it: the display requirements, every source enabled, Kalshi
    /// connected with its book subscribed.
    struct Sources {
        worker: SourceWorker,
        memory: Memory,
        /// One fence per provider (Kalshi, Coinbase, Kraken), so one provider's failure is its own.
        fences: [Fence; 3],
        /// Kalshi book and BRTI sequence numbers, and the last Coinbase trade ID.
        seq: [u64; 3],
    }
    impl Sources {
        fn new() -> Self {
            let memory = Memory::default();
            let worker =
                SourceWorker::new(source::SourceState::display().unwrap(), memory.clone()).unwrap();
            let mut sources = Self {
                worker,
                memory,
                fences: std::array::from_fn(|_| Fence::new()),
                seq: [0, 0, 9],
            };
            sources.connect(Provider::Kalshi, 0);
            sources.kalshi(
                r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
                0,
            );
            sources
        }
        /// The source worker's clock 0 in UTC ms: the run's Go.
        fn go(&self) -> i64 {
            self.worker
                .snapshot(0)
                .unwrap()
                .paper_frame(None)
                .unwrap()
                .now_utc
        }
        fn connect(&mut self, provider: Provider, at: u64) {
            let stream = match provider {
                Provider::Kalshi => source::Stream::Book,
                Provider::Coinbase => source::Stream::Coinbase,
                Provider::Kraken => source::Stream::Kraken,
            };
            let token = self.worker.tokens()[stream as usize];
            self.worker
                .connection(provider, token, source::Connection::Open, at)
                .unwrap();
        }
        /// One raw provider message, received at `at` (worker ms), through the real decoder.
        fn feed(
            &mut self,
            provider: Provider,
            bytes: &str,
            at: u64,
        ) -> Result<(), crate::providers::Failure> {
            let fence = &self.fences[provider as usize];
            let mut item = Intake::new(
                provider,
                fence,
                self.memory.copy(bytes.as_bytes()).unwrap(),
                tokio::time::Instant::now(),
            );
            item.source_tokens = Some(self.worker.tokens());
            item.receipt_ms = Some(at);
            self.worker.process(item, at, 0, |_| Ok(()))
        }
        fn kalshi(&mut self, bytes: &str, at: u64) {
            self.feed(Provider::Kalshi, bytes, at).unwrap();
        }
        /// A Kalshi book snapshot of market `n` showing these buyable asks: (cents, quantity).
        fn book(&mut self, n: i64, yes: (u32, &str), no: (u32, &str), at: u64) {
            self.seq[0] += 1;
            // Buying YES at its ask sells NO to the best NO bid, and the other way round.
            let bytes = format!(
                r#"{{"type":"orderbook_snapshot","sid":1,"seq":{},"msg":{{"market_ticker":"{}","yes_dollars_fp":[["0.{:02}","{}"]],"no_dollars_fp":[["0.{:02}","{}"]]}}}}"#,
                self.seq[0],
                ticker(n),
                100 - no.0,
                no.1,
                100 - yes.0,
                yes.1
            );
            self.kalshi(&bytes, at);
        }
        /// BRTI subscribed and listed on the shared Kalshi socket.
        fn brti(&mut self, at: u64) {
            self.kalshi(
                r#"{"type":"subscribed","msg":{"sid":2,"channel":"cfbenchmarks_value"}}"#,
                at,
            );
            self.seq[1] += 1;
            let list = format!(
                r#"{{"type":"cfbenchmarks_value_indexlist","sid":2,"seq":{},"msg":{{"index_ids":["BRTI"]}}}}"#,
                self.seq[1]
            );
            self.kalshi(&list, at);
        }
        /// One BRTI tick: a new provider time with `value`.
        fn tick(&mut self, value: &str, at: u64) {
            self.seq[1] += 1;
            let bytes = format!(
                r#"{{"type":"cfbenchmarks_value","sid":2,"seq":{},"msg":{{"index_id":"BRTI","data":"{{\"id\":\"BRTI\",\"time\":{},\"value\":\"{value}\"}}"}}}}"#,
                self.seq[1], self.seq[1]
            );
            self.kalshi(&bytes, at);
        }
        /// Coinbase connected and subscribed, with its initial trade at `value`.
        fn coinbase(&mut self, value: &str, at: u64) {
            self.connect(Provider::Coinbase, at);
            self.feed(Provider::Coinbase, r#"{"type":"subscriptions","channels":[{"name":"matches","product_ids":["BTC-USD"]},{"name":"heartbeat","product_ids":["BTC-USD"]}]}"#, at).unwrap();
            self.seq[2] += 1;
            self.trade("last_match", value, at).unwrap();
        }
        fn trade(
            &mut self,
            kind: &str,
            value: &str,
            at: u64,
        ) -> Result<(), crate::providers::Failure> {
            let bytes = format!(
                r#"{{"type":"{kind}","product_id":"BTC-USD","trade_id":{},"price":"{value}","time":"2026-11-30T00:00:00Z"}}"#,
                self.seq[2]
            );
            self.feed(Provider::Coinbase, &bytes, at)
        }
        /// The next consecutive Coinbase trade.
        fn matched(&mut self, value: &str, at: u64) {
            self.seq[2] += 1;
            self.trade("match", value, at).unwrap();
        }
        /// A Coinbase heartbeat naming the last trade: the quiet interval is proven (decision 7).
        fn heartbeat(&mut self, at: u64) {
            let bytes = format!(
                r#"{{"type":"heartbeat","product_id":"BTC-USD","last_trade_id":{}}}"#,
                self.seq[2]
            );
            self.feed(Provider::Coinbase, &bytes, at).unwrap();
        }
        /// The source owner lists markets `n`, verified by discovery, with `floor_strike` when
        /// given.
        fn list(&mut self, markets: &[i64], floor_strike: Option<&str>, at: u64) {
            let token = self.worker.tokens()[source::Stream::Metadata as usize];
            let descriptors: Vec<_> = markets.iter().map(|n| descriptor(*n)).collect();
            self.worker
                .install_markets(&descriptors, token, at, |_| Ok(()))
                .unwrap();
            if let Some(value) = floor_strike {
                self.reference(markets, value, at);
            }
        }
        fn reference(&mut self, markets: &[i64], value: &str, at: u64) {
            let references: Vec<_> = markets.iter().map(|n| (ticker(*n), price(value))).collect();
            self.worker.install_references(&references, at).unwrap();
        }
        /// The source owner's read at `at`, after its own clock reached it.
        fn frame(&mut self, at: u64, wanted: Option<&[String]>) -> Frame {
            self.worker.observe_stops(at).unwrap();
            self.worker.advance(at, |_| Ok(())).unwrap();
            self.worker
                .snapshot(at)
                .unwrap()
                .paper_frame(wanted)
                .unwrap()
        }
    }
    /// How long before the source worker's clock 0 the run went: its markets close in the past,
    /// so an explicit check on the real clock finds them closed. Reads move with it.
    const BEHIND: i64 = 7_200_000;
    /// An observed run whose driver reads a real source worker; run time equals worker time.
    struct Live {
        sources: Sources,
        engine: Arc<Engine>,
        driver: Driver,
        observed: Observed,
        run: i64,
        stop: AtomicBool,
        _workspace: Workspace,
    }
    impl Live {
        /// Runs `strategy`, or the learning example when `None`, from worker time 0; the first
        /// read starts the source owner recording changes for it.
        fn new(strategy: Option<&str>) -> Self {
            let mut sources = Sources::new();
            let workspace = Workspace::new();
            let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
            let version = strategy.map_or_else(|| learning(&engine), |text| save(&engine, text));
            let reply = engine
                .paper_start(observed_start(version, sources.go() - BEHIND))
                .unwrap();
            let driver = Driver::new(
                engine.clone(),
                reply.context.unwrap(),
                vec![],
                reply.summary.clone(),
                Scenario::default(),
            );
            let observed = Observed::new(&engine, &reply.summary).unwrap();
            sources.frame(0, Some(&[]));
            Self {
                sources,
                run: driver.context.run_id,
                engine,
                driver,
                observed,
                stop: AtomicBool::new(false),
                _workspace: workspace,
            }
        }
        /// The driver's read at `at`, as the playback thread makes it.
        fn read(&mut self, at: u64) {
            self.read_with(at, |_| ());
        }
        /// A read whose frame `change` alters first: only for what the worker cannot produce
        /// synchronously (a sleep/wake rebase, final results read over HTTP).
        fn read_with(&mut self, at: u64, change: impl FnOnce(&mut Frame)) {
            let mut frame = self.sources.frame(at, Some(&self.observed.wanted));
            for utc in [&mut frame.now_utc]
                .into_iter()
                .chain(frame.heard_utc.iter_mut().flatten())
                .chain(frame.changes.iter_mut().map(|c| &mut c.0))
                .chain(frame.markets.iter_mut().map(|m| &mut m.open_utc))
            {
                *utc -= BEHIND;
            }
            change(&mut frame);
            if let Err(error) = self.observed.step(&mut self.driver, frame, &self.stop) {
                panic!("read at {at}: {error:?}");
            }
        }
        /// Reads every `step` ms after `from` through `to`, after `feed` at each read's time.
        fn hold(&mut self, from: u64, to: u64, step: u64, mut feed: impl FnMut(&mut Sources, u64)) {
            let mut at = from;
            while at < to {
                at = (at + step).min(to);
                feed(&mut self.sources, at);
                self.read(at);
            }
        }
        fn receipt(&self, n: i64) -> Option<MarketReceipt> {
            self.engine
                .paper_history(Some(self.run), None)
                .unwrap()
                .markets
                .into_iter()
                .find(|m| m.source_market_id == ticker(n))
        }
        fn participated(&self, n: i64) -> bool {
            self.receipt(n).is_some_and(|m| m.participated)
        }
        /// (filled quantity, attempts) in market `n`.
        fn bought(&self, n: i64) -> (String, String) {
            let m = self.receipt(n).unwrap();
            (m.filled_quantity.unwrap_or_default(), m.attempt_count)
        }
        fn state(&self) -> String {
            self.engine.paper_summary(self.run).unwrap().control_state
        }
        /// Source updates the driver confirmed: (time, stream, values, coverage).
        #[allow(clippy::type_complexity)]
        fn updates(
            &self,
        ) -> Vec<(
            u64,
            source::Stream,
            Vec<source::BindingUpdate>,
            Vec<strategy::CoverageFact>,
        )> {
            self.driver
                .log
                .iter()
                .filter_map(|input| match &input.payload {
                    Payload::Source(source::Envelope {
                        event:
                            source::SourceEvent::Update {
                                stream,
                                updates,
                                coverage,
                                ..
                            },
                        ..
                    }) => Some((input.virtual_ms, *stream, updates.clone(), coverage.clone())),
                    _ => None,
                })
                .collect()
        }
        fn events(&self, wanted: impl Fn(&source::SourceEvent) -> bool) -> Vec<u64> {
            self.driver
                .log
                .iter()
                .filter_map(|input| match &input.payload {
                    Payload::Source(envelope) if wanted(&envelope.event) => Some(input.virtual_ms),
                    _ => None,
                })
                .collect()
        }
        fn disconnects(&self) -> usize {
            self.events(|e| {
                matches!(
                    e,
                    source::SourceEvent::Connection {
                        state: source::Connection::Disconnected,
                        ..
                    }
                )
            })
            .len()
        }
        /// The binding of `input` (and of market `n` when given).
        fn binding(&self, input: &str, n: Option<i64>) -> u32 {
            self.observed
                .catalog
                .iter()
                .find(|b| b.input_id == input && market_of(b) == n.map(ticker).as_deref())
                .unwrap()
                .binding_id
        }
    }
    /// The worker rolls market 0 over into prepared market 1: it fences its stale views, which for
    /// paper is continuity, not a Kalshi loss. Market 1's metadata and book stay current, and the
    /// run enters it at its opening.
    #[test]
    fn a_healthy_rollover_through_the_worker_enters_the_successor() {
        let mut h = Live::new(None);
        h.sources.list(&[0, 1], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.sources.book(1, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        // Only the successor's book keeps arriving; the run's own values renew while it is heard.
        h.hold(open(0) + 200, open(1) - 800, 4000, |s, at| {
            s.book(1, (35, "100"), (70, "100"), at)
        });
        h.sources.book(1, (35, "100"), (70, "100"), open(1) - 500);
        h.read(open(1) + 200);
        assert_eq!(h.disconnects(), 0);
        assert!(h.participated(1));
        assert_ne!(h.state(), "stopped");
    }
    /// A book change received just before an opening is applied before the boundary that could
    /// spend it, though the read comes after: the entry fill uses the new quantity.
    #[test]
    fn a_book_change_queued_at_an_opening_is_applied_before_it() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "3"), (60, "100"), open(0) - 100);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("3".into(), "1".into()));
    }
    /// Learning example: in market 0's purchase window (60–120 s after open) the NO ask moves
    /// from 70 to 25 (four shown) and back to 70 between two reads. Every accepted change is an
    /// ordered observation at its receipt time, so the 25 is seen and bought.
    #[test]
    fn an_ask_moving_and_returning_between_reads_is_still_observed() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        // Inside the checkpoint window the remembered side is YES (35 < 40).
        h.hold(open(0) + 200, open(0) + 60_000, 4000, |s, at| {
            s.book(0, (35, "100"), (70, "100"), at)
        });
        h.sources.book(0, (35, "100"), (25, "4"), open(0) + 60_500);
        h.sources
            .book(0, (35, "100"), (70, "100"), open(0) + 60_600);
        h.read(open(0) + 61_000);
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
    }
    /// Rolling history on two streams, Coinbase and BRTI, warms up together: every input that
    /// advances the clock carries coverage for every heard stream, so both histories are complete
    /// at the opening and the rule buys there.
    #[test]
    fn rolling_history_on_coinbase_and_brti_warms_up_and_buys() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("coinbase", "coinbase", "last_trade"),
                underlying_input("brti", "brti", "index_value"),
            ]
            .join(","),
            &[
                r#"{"id":"coinbase_average","operation":"rolling_average","of":{"reference":"coinbase"},"lookback_seconds":2}"#,
                r#"{"id":"brti_average","operation":"rolling_average","of":{"reference":"brti"},"lookback_seconds":2}"#,
            ]
            .join(","),
            "yes",
            &[
                r#"{"type":"compare","left":{"reference":"coinbase"},"comparison":"at_least","right":{"reference":"coinbase_average"}}"#.to_string(),
                r#"{"type":"compare","left":{"reference":"brti"},"comparison":"at_least","right":{"reference":"brti_average"}}"#.to_string(),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.sources.coinbase("97000", 0);
        h.sources.brti(0);
        h.sources.tick("97000", 0);
        h.hold(0, open(0) + 500, 500, |s, at| {
            s.heartbeat(at);
            s.tick("97000", at);
            s.book(0, (40, "100"), (60, "100"), at);
        });
        let covered = |h: &Live, binding: u32| {
            h.updates()
                .iter()
                .flat_map(|(_, _, _, coverage)| coverage)
                .any(|c| c.binding_id == binding)
        };
        assert!(covered(&h, h.binding("coinbase", None)));
        assert!(covered(&h, h.binding("brti", None)));
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
    }
    /// A purchase window one second long, with no change and no lease renewal inside it, is
    /// evaluated at its start: the rule's deadline is an input of its own.
    #[test]
    fn a_one_second_purchase_window_is_not_missed() {
        let text = format!(
            r#"{{"format":2,"name":"Short window","inputs":[{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":60,"end_seconds":61}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
            ask_input("yes_ask", "yes"),
            compare("yes_ask", "at_most", "50", "contract_cents"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        // Reads 4 s apart straddle [60 s, 61 s) without landing in it.
        h.hold(open(0) + 2000, open(0) + 66_000, 4000, |s, at| {
            s.book(0, (40, "100"), (60, "100"), at)
        });
        assert!(!h.driver.log.iter().any(|i| {
            (open(0) + 60_000..open(0) + 61_000).contains(&i.virtual_ms)
                && i.virtual_ms != open(0) + 60_000
        }));
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
    }
    /// Stop after this market on a quiet feed with no successor: the market's close is an input,
    /// so the run stops there.
    #[test]
    fn stop_after_this_market_stops_at_close_on_a_quiet_feed() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.engine
            .paper_control(h.run, Control::StopAfterMarket)
            .unwrap();
        // Nothing arrives at all: no change, no successor, no heard feed.
        h.hold(open(0) + 200, open(1) + 1000, 60_000, |_, _| ());
        assert_eq!(h.state(), "stopped");
        assert!(
            h.driver
                .log
                .iter()
                .any(|i| i.virtual_ms == open(1) && matches!(i.payload, Payload::Advance))
        );
    }
    /// Kalshi shows `floor_strike` after the market is verified: the opening reference is sent
    /// once, when it first appears (decision 9). If it later changes, the market is treated as
    /// replaced: unverified, never re-verified, and nothing is bought in it.
    #[test]
    fn a_late_floor_strike_is_sent_once_and_a_changed_one_blocks_purchases() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.to_string()].join(","),
            "",
            "yes",
            &[
                compare("opening", "at_least", "1", "usd_per_btc"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let references = |h: &Live| {
            h.updates()
                .into_iter()
                .filter(|(_, s, _, _)| *s == source::Stream::Metadata)
                .flat_map(|(_, _, updates, _)| updates)
                .count()
        };
        let unverified = |h: &Live| {
            h.events(|e| {
                matches!(
                    e,
                    source::SourceEvent::Metadata {
                        verified: false,
                        ..
                    }
                )
            })
            .len()
        };
        for changed in [false, true] {
            let mut h = Live::new(Some(&text));
            h.sources.list(&[0], None, 0);
            h.sources.book(0, (40, "100"), (60, "100"), 0);
            h.read(1000);
            assert_eq!(references(&h), 0);
            h.sources.reference(&[0], "97000", 1500);
            h.read(2000);
            h.read(3000);
            assert_eq!(references(&h), 1);
            if changed {
                h.sources.reference(&[0], "97100.5", 3500);
            }
            h.sources.book(0, (40, "100"), (60, "100"), open(0) - 500);
            h.read(open(0) - 100);
            h.read(open(0) + 200);
            assert_eq!(unverified(&h), usize::from(changed), "changed {changed}");
            assert_eq!(h.participated(0), !changed, "changed {changed}");
            assert_eq!(references(&h), 1);
        }
    }
    /// The first read that finds Coinbase open also finds its buffer overflowed: every change of
    /// that read is dropped, not the first 128 applied as if continuous. The next trade
    /// initializes the price.
    #[test]
    fn an_overflow_on_the_first_read_drops_that_read() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("coinbase", "coinbase", "last_trade"),
            ]
            .join(","),
            "",
            "yes",
            &compare("coinbase", "at_least", "1", "usd_per_btc"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.coinbase("97000", 10);
        for i in 0..129 {
            h.sources.matched(&format!("{}", 97001 + i), 20 + i);
        }
        h.sources.heartbeat(200);
        h.read(300);
        let coinbase = |h: &Live| {
            h.updates()
                .into_iter()
                .filter(|(_, s, updates, _)| {
                    *s == source::Stream::Coinbase && updates.iter().any(|u| u.value.is_some())
                })
                .count()
        };
        assert_eq!(coinbase(&h), 0);
        h.sources.matched("97500", 400);
        h.sources.heartbeat(450);
        h.read(500);
        assert_eq!(coinbase(&h), 1);
    }
    /// Coinbase history is covered from the start of its continuously heard interval. A gap (a
    /// skipped trade ID fails the feed) ends that interval: no later coverage reaches back
    /// across the hole.
    #[test]
    fn a_coinbase_gap_breaks_coverage() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), underlying_input("coinbase", "coinbase", "last_trade")].join(","),
            r#"{"id":"average","operation":"rolling_average","of":{"reference":"coinbase"},"lookback_seconds":60}"#,
            "yes",
            &[
                r#"{"type":"compare","left":{"reference":"coinbase"},"comparison":"at_least","right":{"reference":"average"}}"#.to_string(),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.coinbase("97000", 0);
        h.hold(0, 12_000, 1000, |s, at| s.heartbeat(at));
        let binding = h.binding("coinbase", None);
        let starts = |h: &Live, after: u64| {
            h.updates()
                .into_iter()
                .filter(|(t, ..)| *t > after)
                .flat_map(|(_, _, _, coverage)| coverage)
                .filter(|c| c.binding_id == binding)
                .map(|c| c.start_ms)
                .collect::<Vec<_>>()
        };
        assert!(starts(&h, 0).iter().any(|start| *start < 5000));
        // Trade 12 never arrives: 13 is a gap that fails the feed.
        h.sources.seq[2] += 2;
        assert!(h.sources.trade("match", "97001", 12_500).is_err());
        h.read(13_000);
        assert_eq!(h.disconnects(), 1);
        // Reconnected under a new connection, its initial trade restarts the sequence.
        let token = h.sources.worker.tokens()[source::Stream::Coinbase as usize];
        h.sources
            .worker
            .connection(
                Provider::Coinbase,
                token,
                source::Connection::Disconnected,
                13_500,
            )
            .unwrap();
        h.sources.fences[Provider::Coinbase as usize] = Fence::new();
        h.sources.coinbase("97002", 14_000);
        h.read(15_000);
        // That read also saw the reconnect's revocation and dropped its trade: the next one
        // initializes the price again.
        h.sources.matched("97003", 15_500);
        h.hold(15_500, 30_000, 1000, |s, at| s.heartbeat(at));
        let after_gap = starts(&h, 13_000);
        assert!(!after_gap.is_empty());
        assert!(
            after_gap.iter().all(|start| *start >= 13_000),
            "{after_gap:?}"
        );
        assert_ne!(h.state(), "stopped");
    }
    /// A read of an unreadable view (here a provider's failed connection not yet observed as
    /// stopped) fails, clears the buffer and marks every stream lost, so the next read drops
    /// nothing silently and mixes no changes across the hole.
    #[test]
    fn an_unreadable_view_loses_the_buffer() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.coinbase("97000", 1100);
        h.sources.seq[2] += 2;
        assert!(h.sources.trade("match", "97001", 1200).is_err());
        h.sources.book(0, (45, "100"), (55, "100"), 1300);
        let view = h.sources.worker.snapshot(1300).unwrap();
        assert!(view.paper_frame(Some(&[])).is_err());
        let frame = h.sources.frame(1400, Some(&[]));
        assert_eq!(frame.lost, [true; 6]);
        assert!(frame.changes.is_empty());
    }
    /// BRTI stalls while Kalshi book changes keep arriving: BRTI is heard on its own stream,
    /// so its price lapses and a rule needing it cannot buy until BRTI is heard again.
    #[test]
    fn a_stalled_brti_lapses_while_the_book_keeps_arriving() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("brti", "brti", "index_value"),
            ]
            .join(","),
            "",
            "yes",
            &[
                compare("brti", "at_least", "90000", "usd_per_btc"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.sources.brti(0);
        h.sources.tick("91000", 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        // BRTI last heard at 0; the book keeps arriving and its ask now qualifies.
        h.hold(open(0) + 200, open(0) + 16_000, 4000, |s, at| {
            s.book(0, (60, "100"), (40, "100"), at)
        });
        h.sources.book(0, (45, "3"), (55, "100"), open(0) + 17_000);
        h.read(open(0) + 17_000);
        assert_eq!(h.receipt(0).unwrap().attempt_count, "0");
        // BRTI heard again with a new tick: the rule buys against the current book.
        h.sources.tick("91001", open(0) + 19_000);
        h.read(open(0) + 19_000);
        assert_eq!(h.bought(0), ("3".into(), "1".into()));
    }
    /// A strategy reading both `yes_ask` and `no_ask` receives both from one book change.
    #[test]
    fn yes_and_no_ask_inputs_are_both_supplied() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), ask_input("no_ask", "no")].join(","),
            "",
            "no",
            &[
                compare("no_ask", "at_most", "30", "contract_cents"),
                compare("yes_ask", "at_least", "60", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (65, "100"), (35, "100"), 0);
        h.read(open(0) - 1000);
        let first = h
            .updates()
            .into_iter()
            .find(|(_, s, ..)| *s == source::Stream::Book)
            .unwrap()
            .2;
        let mut inputs: Vec<_> = first.iter().map(|u| u.binding.input_id.clone()).collect();
        inputs.sort_unstable();
        assert_eq!(inputs, ["no_ask", "yes_ask"]);
        h.read(open(0) + 200);
        h.sources.book(0, (66, "100"), (28, "5"), open(0) + 2000);
        h.read(open(0) + 2000);
        assert_eq!(h.bought(0), ("5".into(), "1".into()));
    }
    /// A sleep/wake rebase drops every feed's freshness: the driver disconnects, restarts prices
    /// as initializations and misses an opening it sees late. A clock that steps back submits
    /// nothing and counts as a loss on the next read. The rebase itself is the source owner's
    /// (its loss flags are set here); everything else comes through the worker.
    #[test]
    fn a_sleep_wake_rebase_restarts_feeds_and_misses_a_late_opening() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        // Asleep across the opening; on wake the source owner rebased its clock.
        h.sources.book(0, (35, "100"), (70, "100"), open(0) + 4900);
        h.read_with(open(0) + 5000, |f| f.lost = [true; 6]);
        assert_eq!(h.disconnects(), 1);
        assert!(
            h.events(|e| matches!(e, source::SourceEvent::Boundary { .. }))
                .is_empty()
        );
        h.sources.book(0, (34, "100"), (70, "100"), open(0) + 5900);
        h.read(open(0) + 6000);
        assert!(!h.participated(0));
        let last = h
            .updates()
            .into_iter()
            .rfind(|(_, s, u, _)| *s == source::Stream::Book && !u.is_empty())
            .unwrap();
        assert!(
            last.2
                .iter()
                .all(|u| matches!(u.value, Some(source::ValueUpdate::Initialize(_))))
        );
        // The clock steps back: nothing is submitted, and the next read counts a loss.
        let inputs = h.driver.log.len();
        h.read_with(open(0) + 7000, |f| f.now_utc -= 5000);
        assert_eq!(h.driver.log.len(), inputs);
        h.read(open(0) + 8000);
        assert_eq!(h.disconnects(), 2);
        assert_ne!(h.state(), "stopped");
    }
    /// Decision 10, earlier when capacity requires: 15 selected asks and an opening reference
    /// bind 31 per market, so four markets fit the evaluator's 128. Normally the run rotates at
    /// the fourth market's boundary. When that opening is missed (seen late) there is no
    /// boundary, and the next registration, which would not fit, rotates instead of overflowing.
    #[test]
    fn a_run_rotates_at_capacity_even_after_a_missed_opening() {
        let inputs: Vec<_> = (0..15)
            .map(|i| ask_input(&format!("ask_{i}"), "selected_side"))
            .chain([OPENING_INPUT.to_string()])
            .collect();
        let text = rules(
            &inputs.join(","),
            "",
            "yes",
            &compare("ask_0", "at_most", "5", "contract_cents"),
        );
        for missed in [false, true] {
            let mut h = Live::new(Some(&text));
            h.sources.list(&[0, 1], None, 0);
            h.read(open(0) + 200);
            for n in 1..=3 {
                // The successor is listed once its predecessor has closed.
                h.hold(open(n - 1) + 200, open(n) - 60_000, 300_000, |_, _| ());
                if n > 1 {
                    h.sources.list(&[n - 1, n], None, open(n) - 60_000);
                    h.read(open(n) - 59_000);
                }
                assert_eq!(h.driver.context.epoch_ms, 0, "market {n}");
                let late = if missed && n == 3 { 5000 } else { 200 };
                h.read(open(n) + late);
                assert_ne!(h.state(), "stopped", "market {n}");
            }
            if missed {
                h.sources.list(&[3, 4], None, open(3) + 6000);
                h.read(open(3) + 6000);
            }
            assert!(h.driver.context.epoch_ms > 0, "missed {missed}");
            assert_ne!(h.state(), "stopped", "missed {missed}");
        }
    }
    /// A holding settles only from its market's final result whose provider close matches the
    /// recorded close. The results are the reader's (read over HTTP after close, covered by the
    /// source tests); everything else comes through the worker.
    #[test]
    fn a_result_settles_only_when_its_close_matches() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "4"), (60, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
        // Still open: not wanted yet.
        assert!(h.observed.wanted.is_empty());
        h.hold(open(0) + 200, open(1) + 1000, 300_000, |_, _| ());
        assert_eq!(h.observed.wanted, [ticker(0)]);
        let close = h.observed.go_utc + open(1) as i64;
        h.read_with(open(1) + 2000, |f| {
            f.results = vec![(ticker(0), strategy::Side::No, close + 1000)]
        });
        assert!(h.engine.paper_summary(h.run).unwrap().pending_holdings);
        h.read_with(open(1) + 3000, |f| {
            f.results = vec![(ticker(0), strategy::Side::No, close)]
        });
        assert!(!h.engine.paper_summary(h.run).unwrap().pending_holdings);
    }
    /// The explicit check of a stopped observed run waits a bounded time for the result read it
    /// asked for and settles in the same call. With sources stopped and holdings pending it says
    /// Kalshi is disconnected rather than reporting success.
    #[test]
    fn the_explicit_check_settles_in_one_call_or_names_the_missing_source() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "4"), (60, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
        h.engine
            .paper_control(h.run, Control::StopAfterMarket)
            .unwrap();
        h.hold(open(0) + 200, open(1) + 1000, 300_000, |_, _| ());
        assert_eq!(h.state(), "stopped");
        let check = |observe: Option<Observe>| {
            let mut state = NativePaper {
                observe,
                ..NativePaper::default()
            };
            dispatch(
                h.engine.clone(),
                &mut state,
                Request::CheckSettlement { run_id: h.run },
            )
        };
        assert_eq!(check(None).unwrap_err().code, "kalshi_disconnected");
        let frame = h.sources.frame(open(1) + 2000, None);
        let close = h.observed.go_utc + open(1) as i64;
        let reads = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen = reads.clone();
        let reply = check(Some(Arc::new(move |wanted: Option<&[String]>| {
            let mut reads = seen.lock().unwrap();
            reads.push(wanted.unwrap().to_vec());
            let mut frame = frame.clone();
            // The read arrives on the third pass.
            if reads.len() >= 3 {
                frame.results = vec![(ticker(0), strategy::Side::No, close)];
            }
            Some(frame)
        })))
        .unwrap();
        assert_eq!(reply["run"]["pending_holdings"], false);
        assert_eq!(reads.lock().unwrap()[0], [ticker(0)]);
    }
    /// Go retried with the same id after a lost reply returns the running run without reading
    /// the sources: it neither takes the run's buffered changes nor clears its wanted results,
    /// and it is never refused for a source that has since gone.
    #[test]
    fn a_go_retry_returns_the_running_run_and_drains_nothing() {
        let mut sources = Sources::new();
        sources.list(&[0], None, 0);
        sources.book(0, (35, "100"), (70, "100"), 0);
        let frame = sources.frame(1000, None);
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = learning(&engine);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let seen = calls.clone();
        let gone = Arc::new(AtomicBool::new(false));
        let away = gone.clone();
        let mut state = NativePaper {
            observe: Some(Arc::new(move |wanted: Option<&[String]>| {
                seen.lock()
                    .unwrap()
                    .push((thread::current().id(), wanted.is_some()));
                (!away.load(Ordering::SeqCst)).then(|| frame.clone())
            })),
            ..NativePaper::default()
        };
        let go = json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000c","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}});
        let first = dispatch(engine.clone(), &mut state, decode_request(&go).unwrap()).unwrap();
        gone.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        // The running driver may hold the engine briefly; Go reports that as busy.
        let retry = loop {
            match dispatch(engine.clone(), &mut state, decode_request(&go).unwrap()) {
                Err(error) if error.code == "busy" && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5))
                }
                result => break result.unwrap(),
            }
        };
        assert_eq!(retry["run"]["run_id"], first["run"]["run_id"]);
        let here = thread::current().id();
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|(thread, read)| *thread != here || !read)
        );
        assert!(state.stop(Instant::now() + Duration::from_secs(5)));
    }
    /// Go names each required input that lacks its own access or recent accepted data: a
    /// healthy book does not supply Kalshi's last trade, and a Kraken heartbeat is not a price.
    #[test]
    fn go_names_the_input_without_accepted_data() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let strategy = |input: String| {
            save(
                &engine,
                &rules(
                    &[ask_input("yes_ask", "yes"), input].join(","),
                    "",
                    "yes",
                    &compare("yes_ask", "at_most", "50", "contract_cents"),
                ),
            )
        };
        let brti = strategy(underlying_input("brti", "brti", "index_value"));
        let trades = strategy(
            r#"{"id":"trade","source":"kalshi","instrument":"current_contract","field":"last_trade","unit":"contract_cents","side":"yes"}"#.into(),
        );
        let kraken = strategy(underlying_input("kraken", "kraken", "last_trade"));
        let go = |version: i64, frame: Option<Frame>| {
            let mut state = NativePaper {
                observe: frame.map(|frame| {
                    Arc::new(move |_: Option<&[String]>| Some(frame.clone())) as Observe
                }),
                ..NativePaper::default()
            };
            let result = dispatch(engine.clone(), &mut state, decode_request(&json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000b","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}})).unwrap());
            state.stop(Instant::now() + Duration::from_secs(5));
            result.map(|_| ()).map_err(|e| e.code)
        };
        assert_eq!(go(brti, None), Err("kalshi_disconnected"));
        let mut sources = Sources::new();
        sources.list(&[0], None, 0);
        assert_eq!(
            go(brti, Some(sources.frame(1000, None))),
            Err("kalshi_disconnected")
        );
        sources.book(0, (35, "100"), (70, "100"), 1000);
        let healthy = sources.frame(1500, None);
        assert_eq!(go(brti, Some(healthy.clone())), Err("brti_disconnected"));
        assert_eq!(go(trades, Some(healthy)), Err("kalshi_disconnected"));
        sources.connect(Provider::Kraken, 1500);
        sources
            .feed(Provider::Kraken, r#"{"method":"subscribe","success":true,"result":{"channel":"trade","symbol":"BTC/USD","snapshot":true}}"#, 1500)
            .unwrap();
        sources
            .feed(Provider::Kraken, r#"{"channel":"heartbeat"}"#, 1600)
            .unwrap();
        sources.book(0, (35, "100"), (70, "100"), 1600);
        assert_eq!(
            go(kraken, Some(sources.frame(1700, None))),
            Err("kraken_disconnected")
        );
        sources
            .feed(Provider::Kraken, r#"{"channel":"trade","type":"snapshot","data":[{"symbol":"BTC/USD","price":97000.5,"trade_id":13,"timestamp":"2026-11-30T00:00:00Z"}]}"#, 1800)
            .unwrap();
        assert_eq!(go(kraken, Some(sources.frame(1900, None))), Ok(()));
    }
    #[test]
    fn packaged_check_logic_uses_native_dispatch_and_shared_engine_without_accounts() {
        let workspace = Workspace::new();
        let result = check(&workspace.0, &mut || Ok(())).unwrap();
        assert_eq!(result["settled_cash"], "10736870000");
        assert_eq!(result["partial_fill_quantity"], "100");
        assert_eq!(result["recovered_attempt_state"], "full");
    }
    #[test]
    fn headless_check_rejects_existing_and_symlink_workspaces_and_cancels_before_open() {
        let workspace = Workspace::new();
        assert_eq!(
            check(&workspace.0, &mut || Err(Failure::new("canceled")))
                .unwrap_err()
                .code,
            "canceled"
        );
        assert_eq!(std::fs::read_dir(&workspace.0).unwrap().count(), 0);
        let alias = workspace.0.join("alias");
        std::os::unix::fs::symlink(&workspace.0, &alias).unwrap();
        assert_eq!(
            check(&alias, &mut || Ok(())).unwrap_err().code,
            "invalid_workspace"
        );
        assert_eq!(
            check(&workspace.0, &mut || Ok(())).unwrap_err().code,
            "invalid_workspace"
        );
    }
    #[test]
    fn pause_after_native_resume_admission_survives_delayed_dispatch() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let text = include_str!("../../examples/learning.json");
        let metten_engine::StrategyResponse::Saved { version } = engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        else {
            panic!("save failed")
        };
        let mut state = NativePaper::manual();
        let first = dispatch(engine.clone(), &mut state, decode_request(&json!({"operation":"start","start_uuid":"00000000-0000-4000-8000-000000000001","version_id":version.id,"settings":{"quantity":"10","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false}})).unwrap()).unwrap();
        let id = positive_id(first["run"]["run_id"].as_str().unwrap()).unwrap();
        engine.paper_control(id, Control::Pause).unwrap();
        let mut resume =
            decode_request(&json!({"operation":"resume","run_id":id.to_string()})).unwrap();
        admit_resume(&engine, &mut resume);
        let owner = Mutex::new(state);
        let held = owner.lock().unwrap();
        engine.fence_paper_control(id, Control::Pause).unwrap();
        drop(held);
        let result = dispatch(engine.clone(), &mut owner.lock().unwrap(), resume).unwrap();
        assert_eq!(result["effective_paused"], true);
        assert!(engine.paper_effective().0);
        let mut current =
            decode_request(&json!({"operation":"resume","run_id":id.to_string()})).unwrap();
        admit_resume(&engine, &mut current);
        let result = dispatch(engine.clone(), &mut owner.lock().unwrap(), current).unwrap();
        assert_eq!(result["effective_paused"], false);
    }

    #[test]
    fn playback_silence_expires_quotes_passes_the_deadline_and_closes_without_new_quotes() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let text = include_str!("../../examples/learning.json");
        let metten_engine::StrategyResponse::Saved { version } = engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        else {
            panic!("save failed")
        };
        // The qualifying NO 25 quote arrives at 40000 and expires at 50000, before the purchase
        // window opens at 61000; after it the feed is silent and nothing settles.
        let mut scenario: Value = serde_json::from_str(SCENARIO).unwrap();
        scenario["observations"][2]["at_ms"] = json!(40000);
        scenario["observations"][2]["valid_until_ms"] = json!(50000);
        scenario["settlements"] = json!([]);
        let scenario = Scenario::parse(&scenario.to_string()).unwrap();
        let settings = Settings {
            quantity: 10,
            minimum_price: strategy::Decimal::parse("0").unwrap(),
            maximum_price: strategy::Decimal::parse("100").unwrap(),
            starting_balance: 100 * DOLLAR,
            limits: None,
        };
        let start = scenario
            .start(
                "00000000-0000-4000-8000-000000000001".into(),
                version.id.parse().unwrap(),
                settings,
                1795046400000,
            )
            .unwrap();
        let reply = engine.paper_start(start).unwrap();
        let run = positive_id(&reply.summary.run_id).unwrap();
        let mut driver = Driver::new(
            engine.clone(),
            reply.context.unwrap(),
            reply.bindings.clone(),
            reply.summary.clone(),
            scenario,
        );
        let stop = AtomicBool::new(false);
        driver.prepare(&stop).unwrap();
        // The same one-second synthetic ticks the playback thread submits.
        let mut at = 0;
        while driver.summary.control_state != "stopped" {
            at += 1000;
            driver.advance(at, &stop).unwrap();
            if at == 121000 {
                assert_eq!(driver.summary.control_state, "active");
            }
        }
        assert_eq!(at, 901000);
        assert_eq!(driver.summary.virtual_frontier_ms, "901000");
        assert_eq!(driver.summary.cash, "10000000000");
        let markets = engine.paper_history(Some(run), None).unwrap().markets;
        assert_eq!(markets.len(), 1);
        assert_eq!(markets[0].source_market_id, "KXBTC15M-PAPER-NEXT");
        assert_eq!(markets[0].attempt_count, "0");
        assert!(markets[0].settled_net.is_none());
    }

    #[test]
    fn completed_playback_does_not_cancel_the_next_run() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let text = include_str!("../../examples/learning.json");
        let metten_engine::StrategyResponse::Saved { version } = engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        else {
            panic!("save failed")
        };
        let start = |uuid| {
            decode_request(&json!({
            "operation":"start", "start_uuid":uuid, "version_id":version.id,
            "settings":{"quantity":"10","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false},
        })).unwrap()
        };
        let mut state = NativePaper::default();
        let first = dispatch(
            engine.clone(),
            &mut state,
            start("00000000-0000-4000-8000-000000000001"),
        )
        .unwrap();
        let first_id = positive_id(first["run"]["run_id"].as_str().unwrap()).unwrap();
        engine
            .fence_paper_control(first_id, Control::StopAfterMarket)
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !state
            .playback
            .as_ref()
            .unwrap()
            .thread
            .as_ref()
            .unwrap()
            .is_finished()
        {
            assert!(Instant::now() < deadline, "first playback did not stop");
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(
            engine.paper_latest().unwrap().unwrap().control_state,
            "stopped"
        );
        let second = dispatch(
            engine.clone(),
            &mut state,
            start("00000000-0000-4000-8000-000000000002"),
        )
        .unwrap();
        assert_ne!(first["run"]["run_id"], second["run"]["run_id"]);
        assert!(!state.stop_signal().load(Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.paper_latest().unwrap().unwrap().virtual_frontier_ms == "0" {
            assert!(Instant::now() < deadline, "second playback did not advance");
            thread::sleep(Duration::from_millis(2));
        }
        assert!(state.stop(Instant::now() + Duration::from_secs(5)));
    }
    #[test]
    fn quit_signals_and_times_out_while_paper_owner_is_busy() {
        let state = NativePaper::default();
        let stop = state.stop_signal();
        let owner = Arc::new(Mutex::new(state));
        let guard = owner.lock().unwrap();
        let waiting = owner.clone();
        let (sent, received) = std::sync::mpsc::channel();
        stop.store(true, Ordering::SeqCst);
        let worker = thread::spawn(move || {
            sent.send(NativePaper::stop_owner(&waiting, Instant::now()))
                .unwrap();
        });
        let result = received.recv_timeout(Duration::from_secs(1));
        assert!(guard.stop.load(Ordering::SeqCst));
        drop(guard);
        worker.join().unwrap();
        assert!(!result.unwrap());
        assert!(NativePaper::stop_owner(
            &owner,
            Instant::now() + Duration::from_secs(1)
        ));
    }
    #[test]
    fn playback_timeout_keeps_the_handle_until_actual_exit() {
        let gate = Arc::new(AtomicBool::new(false));
        let worker_gate = gate.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let mut state = NativePaper {
            stop: stop.clone(),
            playback: Some(Playback {
                run_id: 1,
                stop,
                error: Arc::new(Mutex::new(None)),
                thread: Some(thread::spawn(move || {
                    while !worker_gate.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(1));
                    }
                })),
            }),
            ..Default::default()
        };
        assert!(!state.stop(Instant::now()));
        assert!(state.playback.as_ref().unwrap().thread.is_some());
        assert!(state.playback.as_ref().unwrap().stop.load(Ordering::SeqCst));
        gate.store(true, Ordering::SeqCst);
        assert!(state.stop(Instant::now() + Duration::from_secs(1)));
        assert!(state.playback.as_ref().unwrap().thread.is_none());
    }
    #[test]
    fn paper_decode_rejects_raw_unknown_live_source_and_noncanonical_ids() {
        for body in [
            json!({"operation":"snapshot","mode":"live"}),
            json!({"operation":"resume","run_id":"1","admitted_generation":0}),
            json!({"operation":"source","payload":{}}),
            json!({"operation":"market","run_id":"1","paper_market_id":"KXBTC15M-PAPER-NEXT"}),
            json!({"operation":"history","before_paper_market_id":"01"}),
            json!({"operation":"pause","run_id":1}),
            json!({"operation":"check_settlement","run_id":"1","result":"no"}),
        ] {
            assert!(decode(&tauri::ipc::InvokeBody::Json(body)).is_err());
        }
        assert!(decode(&tauri::ipc::InvokeBody::Raw(vec![])).is_err());
        assert!(decode(&tauri::ipc::InvokeBody::Json(json!({"operation":"evidence","run_id":"1","paper_market_id":"2","before_evidence_id":"3"}))).is_ok());
    }
}
