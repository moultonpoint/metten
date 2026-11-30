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
/// Reads the native source owner's latest published facts, first asking it to read these
/// markets' final results; `None` when no sources are running.
pub type Observe = Arc<dyn Fn(&[String]) -> Option<Frame> + Send + Sync>;
#[derive(Default)]
pub struct NativePaper {
    stop: Arc<AtomicBool>,
    playback: Option<Playback>,
    manual: bool,
    manual_driver: Option<Driver>,
    pub observe: Option<Observe>,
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
                        // Observed data at real time: poll the source owner four times a second.
                        while !stopped.load(Ordering::SeqCst)
                            && driver.summary.control_state != "stopped"
                        {
                            thread::sleep(Duration::from_millis(250));
                            // No source owner: every feed is lost.
                            let frame = observe(&observed.wanted).unwrap_or_else(|| Frame {
                                now_utc: utc_now().unwrap_or_default(),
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
            let (mut start, scenario) = if observed {
                // Go is blocked with a specific reason when a required source lacks its own
                // access or recent data.
                let frame = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(&[]))
                    .unwrap_or_default();
                for source in required_sources(&engine, version_id)? {
                    let (stream, code) = match source {
                        strategy::Source::Kalshi => (source::Stream::Book, "kalshi_disconnected"),
                        strategy::Source::Brti => (source::Stream::Brti, "brti_disconnected"),
                        strategy::Source::Coinbase => {
                            (source::Stream::Coinbase, "coinbase_disconnected")
                        }
                        strategy::Source::Kraken => (source::Stream::Kraken, "kraken_disconnected"),
                    };
                    if !frame.open[source as usize] || !frame.heard(stream as usize, i64::MIN) {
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
            // Ask for every closed holding's result and wait a bounded time for the reads; a
            // result that has not arrived stays pending for a later check.
            let go: i64 = engine
                .paper_summary(run_id)?
                .go_utc_ms
                .parse()
                .map_err(|_| Failure::new("storage"))?;
            let deadline = Instant::now() + Duration::from_secs(8);
            let results = loop {
                let at = u64::try_from(utc_now()? - go).map_err(|_| Failure::new("range"))?;
                let pending = engine.paper_unsettled(run_id, at as i64)?;
                let wanted: Vec<_> = pending.iter().map(|m| m.0.clone()).collect();
                let found = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(&wanted))
                    .map(|frame| frame.results);
                let results = settlements(&pending, found.as_deref().unwrap_or_default(), at);
                if found.is_none()
                    || results.len() == pending.len()
                    || Instant::now() >= deadline
                    || state.stop.load(Ordering::SeqCst)
                {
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
            let (origin, clock) = origin(run.as_ref().map(|r| r.scenario_revision.as_str()));
            json!({"kind":"snapshot","run":run,"qualification":qualification,"effective_paused":paused,"stop_after_market":stop_after,"effective_generation":generation.to_string(),"playback_error":error,"origin":origin,"clock_multiplier":clock})
        }
        Request::History {
            run_id,
            before_paper_market_id,
        } => {
            let page = engine.paper_history(run_id, before_paper_market_id)?;
            let origins: Vec<_> = page
                .markets
                .iter()
                .map(|m| origin(Some(&m.scenario_revision)).0)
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
            let (origin, _) = origin(Some(&run.scenario_revision));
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
    let (origin, clock) = origin(Some(&reply.summary.scenario_revision));
    json!({"kind":"snapshot","run":reply.summary,"effective_paused":reply.effective_paused,"effective_generation":reply.effective_generation.to_string(),"completion_revision":reply.completion_revision,"origin":origin,"clock_multiplier":clock})
}
/// Each run's data origin and clock, from its immutable recorded provenance.
fn origin(revision: Option<&str>) -> (&'static str, &'static str) {
    if revision == Some(OBSERVED_REVISION) {
        ("observed_kalshi", "1")
    } else {
        ("synthetic_controlled", "20")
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
fn requirements(
    engine: &Engine,
    version: i64,
) -> Result<Vec<strategy::SourceRequirement>, Failure> {
    match engine.strategies(metten_engine::StrategyRequest::Detail {
        version_id: version,
    }) {
        Ok(metten_engine::StrategyResponse::Detail { version }) => {
            metten_engine::ValidatedStrategy::parse(version.json.as_deref().unwrap_or_default())
                .map(|rules| rules.source_requirements())
                .map_err(|_| Failure::new("unsupported_input"))
        }
        _ => Err(Failure::new("unsupported_input")),
    }
}
fn required_sources(engine: &Engine, version: i64) -> Result<Vec<strategy::Source>, Failure> {
    let mut sources = vec![strategy::Source::Kalshi];
    for r in requirements(engine, version)? {
        if !sources.contains(&r.source) {
            sources.push(r.source);
        }
    }
    Ok(sources)
}
/// Final results read after close for pending holdings, as settlement inputs available `at`.
fn settlements(
    pending: &[(String, String, u64)],
    found: &[(String, strategy::Side)],
    at: u64,
) -> Vec<SettlementManifestEntry> {
    pending
        .iter()
        .filter_map(|(ticker, contract, close)| {
            let (_, side) = found.iter().find(|(t, _)| t == ticker)?;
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

/// One poll of the native source owner (times in UTC ms on its clock).
#[derive(Clone, Default)]
pub struct Frame {
    /// The source owner's clock when read; heard times use the same clock.
    pub now_utc: i64,
    /// Access per `strategy::Source as usize`: connected, enabled and its stream not blocked.
    pub open: [bool; 4],
    /// Per `sources::Stream as usize`: the last frame proving that stream connected and in
    /// sequence (decision 7).
    pub heard_utc: [Option<i64>; 6],
    /// Revocation counters per stream; any change is a gap or loss.
    pub epochs: [u64; 6],
    /// Per stream: accepted changes were dropped, or the clock was rebased, since the last poll.
    pub lost: [bool; 6],
    pub markets: Vec<FrameMarket>,
    /// Every accepted change since the last poll, oldest first: (stream, values).
    pub changes: Vec<(usize, Vec<FrameValue>)>,
    /// Final results read after close.
    pub results: Vec<(String, strategy::Side)>,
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
const STREAMS: [source::Stream; 6] = [
    source::Stream::Book,
    source::Stream::Trades,
    source::Stream::Brti,
    source::Stream::Metadata,
    source::Stream::Coinbase,
    source::Stream::Kraken,
];
/// Per stream, the `strategy::Source as usize` whose access it needs, and its provider.
const STREAM_SOURCE: [usize; 6] = [0, 0, 1, 0, 2, 3];
const STREAM_PROVIDER: [usize; 6] = [0, 0, 0, 0, 1, 2];
const PROVIDERS: [(source::Provider, source::Stream, usize); 3] = [
    (source::Provider::Kalshi, source::Stream::Book, 0),
    (source::Provider::Coinbase, source::Stream::Coinbase, 2),
    (source::Provider::Kraken, source::Stream::Kraken, 3),
];
const KRAKEN: usize = source::Stream::Kraken as usize;
const METADATA: usize = source::Stream::Metadata as usize;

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

/// Translates polled source facts into an observed run's inputs. It owns only what it already
/// sent; the run's SourceState decides usability, the engine decides purchases.
struct Observed {
    go_utc: i64,
    requirements: Vec<strategy::SourceRequirement>,
    catalog: Vec<strategy::BindingDescriptor>,
    epoch_ms: u64,
    open: [bool; 3],
    epochs: [u64; 6],
    /// Per stream: start of its continuously heard interval (run ms), and when it was last lost
    /// (UTC ms); only frames heard after a loss count again.
    span: [Option<u64>; 6],
    lost_utc: [i64; 6],
    /// Markets registered in the run's current source state: (ticker, open ms after Go).
    markets: Vec<(String, u64)>,
    verified: Vec<String>,
    sent: Vec<Sent>,
    number: u64,
    settled: Vec<String>,
    wanted: Vec<String>,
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
impl Observed {
    fn new(engine: &Engine, run: &RunSummary) -> Result<Self, Failure> {
        let version = positive_id(&run.strategy_version_id)?;
        Ok(Self {
            go_utc: run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?,
            requirements: requirements(engine, version)?,
            catalog: engine.paper_catalog(positive_id(&run.run_id)?)?,
            epoch_ms: 0,
            open: [false; 3],
            epochs: [0; 6],
            span: [None; 6],
            lost_utc: [i64::MIN; 6],
            markets: Vec::new(),
            verified: Vec::new(),
            sent: Vec::new(),
            number: 0,
            settled: Vec::new(),
            wanted: Vec::new(),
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
    fn update(
        &self,
        driver: &mut Driver,
        at: u64,
        stream: usize,
        updates: Vec<source::BindingUpdate>,
        coverage: Vec<strategy::CoverageFact>,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let token = driver.context.tokens[stream];
        driver.event(
            at,
            source::SourceEvent::Update {
                stream: STREAMS[stream],
                token,
                updates,
                coverage,
            },
            stop,
        )
    }
    /// Before the first input at `at`: renew each heard stream's leases (and the books bound to
    /// them, under the same observation identity) and certify its quiet coverage up to `at`.
    /// The first of these advances the evaluator's clock, so history streams go first.
    // shortcut: an input carries one stream's coverage, so with history on two streams the second
    // is uncovered between changes; let the engine take multi-stream coverage when one needs both.
    fn cover(
        &mut self,
        driver: &mut Driver,
        at: u64,
        frame: &Frame,
        renew: bool,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        if driver.virtual_ms >= at {
            return Ok(());
        }
        let mut streams: Vec<usize> = (0..6).collect();
        streams.sort_by_key(|&s| {
            !self
                .requirements
                .iter()
                .any(|r| stream(r) == s && r.startup_ms > 0)
        });
        for s in streams {
            let (Some(heard), true) = (
                frame.heard_utc[s],
                frame.open[STREAM_SOURCE[s]] && frame.heard(s, self.lost_utc[s]),
            ) else {
                continue;
            };
            let lease = u64::try_from(heard - self.go_utc + HEARD_MS).unwrap_or(0);
            let mut updates = Vec::new();
            let mut coverage = Vec::new();
            let mut books = Vec::new();
            for i in 0..self.sent.len() {
                if self.sent[i].stream != s {
                    continue;
                }
                let binding = self.sent[i].binding;
                let (Some(descriptor), Some(unit)) = (
                    self.catalog
                        .iter()
                        .find(|b| b.binding_id == binding)
                        .cloned(),
                    self.requirement(binding).map(|r| r.unit),
                ) else {
                    continue;
                };
                let x = &mut self.sent[i];
                if renew && lease > x.lease {
                    x.lease = lease;
                    updates.push(source::BindingUpdate {
                        binding: descriptor,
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
                // Kraken supplies only its latest price, never history.
                if let Some(start) = self.span[s].filter(|_| s != KRAKEN) {
                    let from = start.max(x.since);
                    if from < at {
                        coverage.push(strategy::CoverageFact {
                            binding_id: binding,
                            start_ms: from,
                            end_ms: at,
                        });
                    }
                }
            }
            if updates.is_empty() && coverage.is_empty() {
                continue;
            }
            self.update(driver, at, s, updates, coverage, stop)?;
            for book in books {
                driver.submit(at, Payload::Book(book), stop)?;
            }
        }
        Ok(())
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
            // Only a clock rebase steps back: the next poll treats every feed as lost.
            self.epochs = [0; 6];
            return Ok(());
        }
        self.reset_if_rotated(driver, stop)?;
        let run = driver.context.run_id;
        // A closed feed, a gap, a revocation or dropped changes since the last poll end the
        // connection for paper, dated at the last input so nothing covers the hole (U3); this
        // poll's changes from that provider may straddle the hole and are dropped.
        let mut lost = [false; 3];
        for (p, (provider, connection, source)) in PROVIDERS.into_iter().enumerate() {
            let streams = (0..6).filter(|&s| STREAM_PROVIDER[s] == p);
            lost[p] = self.open[p]
                && (!frame.open[source]
                    || streams
                        .clone()
                        .any(|s| frame.epochs[s] != self.epochs[s] || frame.lost[s]));
            if !lost[p] {
                continue;
            }
            for s in streams {
                self.lost_utc[s] = frame.now_utc;
            }
            let token = driver.context.tokens[connection as usize];
            driver.event(
                driver.virtual_ms,
                source::SourceEvent::Connection {
                    provider,
                    token,
                    state: source::Connection::Disconnected,
                },
                stop,
            )?;
            self.open[p] = false;
            self.sent.retain(|x| STREAM_PROVIDER[x.stream] != p);
            if p == 0 {
                self.verified.clear();
            }
        }
        self.epochs = frame.epochs;
        for s in 0..6 {
            if frame.open[STREAM_SOURCE[s]] && frame.heard(s, self.lost_utc[s]) {
                self.span[s].get_or_insert(at);
            } else {
                self.span[s] = None;
            }
        }
        // Exact openings first, with quiet coverage through each, so the engine retires the
        // closed market before a successor registers.
        // shortcut: changes take the poll's time (up to 250 ms late), so one that arrived just
        // before an opening applies after it; submit at receipt time if that ever matters.
        let mut openings: Vec<_> = self
            .markets
            .iter()
            .filter(|(_, open)| {
                driver.virtual_ms < *open && *open <= at && at - *open <= LATE_OPENING_MS
            })
            .cloned()
            .collect();
        openings.sort_by_key(|(_, open)| *open);
        for (ticker, open) in openings {
            self.cover(driver, open, &frame, false, stop)?;
            driver.event(
                open,
                source::SourceEvent::Boundary { market_id: ticker },
                stop,
            )?;
            if driver.context.epoch_ms != self.epoch_ms {
                // Rotated (decision 10): this poll describes the old state; start afresh.
                return Ok(());
            }
        }
        // Closed markets are retired: nothing at `at` names them again.
        self.markets.retain(|(_, open)| open + WINDOW_MS > at);
        let markets = &self.markets;
        self.verified
            .retain(|t| markets.iter().any(|(m, _)| m == t));
        let catalog = &self.catalog;
        self.sent.retain(|x| {
            catalog.iter().any(|b| {
                b.binding_id == x.binding
                    && market_of(b).is_none_or(|id| markets.iter().any(|(m, _)| m == id))
            })
        });
        // Renew leases before they lapse while their feed is heard.
        if self.sent.iter().any(|x| {
            x.lease < at + HEARD_MS as u64 / 2
                && frame.open[STREAM_SOURCE[x.stream]]
                && frame.heard(x.stream, self.lost_utc[x.stream])
        }) {
            self.cover(driver, at, &frame, true, stop)?;
        }
        for (p, (provider, connection, source)) in PROVIDERS.into_iter().enumerate() {
            if !self.open[p] && frame.open[source] {
                self.cover(driver, at, &frame, true, stop)?;
                let token = driver.context.tokens[connection as usize];
                driver.event(
                    at,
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
            let known = self.markets.iter().any(|(t, _)| *t == m.ticker);
            // A replaced schedule never re-verifies the registered one: purchases stay blocked.
            let replaced = self
                .markets
                .iter()
                .any(|(t, o)| *t == m.ticker && *o != open);
            if !m.verified || replaced || !self.open[0] || open + WINDOW_MS <= at {
                if known && (!m.verified || replaced) && self.verified.contains(&m.ticker) {
                    self.verified.retain(|t| *t != m.ticker);
                    // Revoked metadata revokes the market's prices too: restart them from scratch.
                    let catalog = &self.catalog;
                    self.sent.retain(|x| {
                        !catalog.iter().any(|b| {
                            b.binding_id == x.binding && market_of(b) == Some(m.ticker.as_str())
                        })
                    });
                    self.cover(driver, at, &frame, true, stop)?;
                    driver.event(
                        at,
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
            if !known {
                if self.markets.len() == 2 {
                    continue;
                }
                self.cover(driver, at, &frame, true, stop)?;
                // Retires a closed market whose opening was missed before its successor arrives.
                driver.submit(at, Payload::Advance, stop)?;
                driver.event(
                    at,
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
                self.markets.push((m.ticker.clone(), open));
                self.catalog = driver.catalog(stop)?;
            }
            if !self.verified.contains(&m.ticker) {
                self.cover(driver, at, &frame, true, stop)?;
                driver.event(
                    at,
                    source::SourceEvent::Metadata {
                        token: metadata,
                        market_id: m.ticker.clone(),
                        verified: true,
                    },
                    stop,
                )?;
                self.verified.push(m.ticker.clone());
            }
            // Decision 9: the opening reference, as soon as Kalshi shows it.
            let reference = self.catalog.iter().find(|b| {
                market_of(b) == Some(m.ticker.as_str())
                    && self
                        .requirement(b.binding_id)
                        .is_some_and(|r| r.field == "opening_reference")
                    && !self.sent.iter().any(|x| x.binding == b.binding_id)
            });
            if let (Some(binding), Some(value)) = (reference.cloned(), m.opening) {
                let unit = self
                    .requirement(binding.binding_id)
                    .map_or(strategy::RuleUnit::UsdPerBtc, |r| r.unit);
                self.cover(driver, at, &frame, true, stop)?;
                let update = source::BindingUpdate {
                    binding: binding.clone(),
                    unit,
                    value: Some(source::ValueUpdate::Initialize(value)),
                    valid_until_ms: Some(open + WINDOW_MS),
                };
                self.update(driver, at, METADATA, vec![update], vec![], stop)?;
                self.sent.push(Sent {
                    binding: binding.binding_id,
                    stream: METADATA,
                    value,
                    quantity: None,
                    identity: String::new(),
                    since: at,
                    lease: open + WINDOW_MS,
                    book: None,
                });
            }
        }
        // Every accepted change in arrival order, each applied before the next is evaluated.
        // Decision 8: a book change is an observation only when the bound price or its
        // quantity changes; other feeds observe each new provider identity.
        for (s, values) in std::mem::take(&mut frame.changes) {
            let p = STREAM_PROVIDER[s];
            if lost[p]
                || !self.open[p]
                || !frame.open[STREAM_SOURCE[s]]
                || !frame.heard(s, self.lost_utc[s])
            {
                continue;
            }
            let lease =
                u64::try_from(frame.heard_utc[s].unwrap_or_default() - self.go_utc + HEARD_MS)
                    .unwrap_or(0);
            let mut updates = Vec::new();
            let mut entries: Vec<Sent> = Vec::new();
            let mut books = Vec::new();
            for v in values {
                if v.market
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
                        strategy::BindingScope::Underlying => v.market.is_none(),
                        strategy::BindingScope::Contract {
                            market_id, side, ..
                        } => v.market.as_ref() == Some(market_id) && v.side == Some(*side),
                        strategy::BindingScope::Market { .. } => false,
                    };
                    if r.source != v.source || r.field != v.field || !scoped {
                        continue;
                    }
                    let previous = self.sent.iter().find(|x| x.binding == binding.binding_id);
                    let book = matches!(v.field, "bid" | "buyable_ask");
                    if previous.is_some_and(|x| {
                        if book {
                            (x.value, x.quantity) == (v.value, v.quantity)
                        } else {
                            x.identity == v.identity
                        }
                    }) {
                        continue;
                    }
                    let (value, number) = match previous {
                        None => (source::ValueUpdate::Initialize(v.value), 0),
                        Some(_) => {
                            self.number = self
                                .number
                                .checked_add(1)
                                .ok_or_else(|| Failure::new("resource_limit"))?;
                            (
                                source::ValueUpdate::Observation {
                                    number: self.number,
                                    value: v.value,
                                },
                                self.number,
                            )
                        }
                    };
                    updates.push(source::BindingUpdate {
                        binding: binding.clone(),
                        unit: r.unit,
                        value: Some(value),
                        valid_until_ms: Some(lease),
                    });
                    if v.field == "buyable_ask"
                        && let (
                            Some(side),
                            Some(market),
                            Some(quantity),
                            strategy::BindingScope::Contract { contract_id, .. },
                        ) = (v.side, &v.market, v.quantity, &binding.scope)
                    {
                        books.push(Book {
                            source_market_id: market.clone(),
                            source_contract_id: contract_id.clone(),
                            side,
                            binding_id: binding.binding_id,
                            source_generation: 0,
                            value_transaction: 0,
                            observation_number: number,
                            ask: v.value,
                            available_millionths: u64::try_from(quantity.millionths()).unwrap_or(0),
                            accepted_ms: at,
                            valid_until_ms: lease,
                        });
                    }
                    entries.push(Sent {
                        binding: binding.binding_id,
                        stream: s,
                        value: v.value,
                        quantity: v.quantity,
                        identity: v.identity.clone(),
                        since: previous.map_or(at, |x| x.since),
                        lease,
                        book: None,
                    });
                }
            }
            if updates.is_empty() {
                continue;
            }
            self.cover(driver, at, &frame, true, stop)?;
            self.update(driver, at, s, updates, vec![], stop)?;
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
        }
        // Holdings settle only from each market's final result, read after close.
        let pending = driver.engine.paper_unsettled(run, at as i64)?;
        self.wanted = pending.iter().map(|m| m.0.clone()).collect();
        self.settled.retain(|t| self.wanted.contains(t));
        for entry in settlements(&pending, &frame.results, at) {
            if !self.settled.contains(&entry.source_market_id) {
                self.cover(driver, at, &frame, true, stop)?;
                self.settled.push(entry.source_market_id.clone());
                driver.submit(at, Payload::Settlement(entry), stop)?;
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
                provider_identity: Some(origin(Some(&self.summary.scenario_revision)).0.into()),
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
    const GO: i64 = 1_795_046_400_000;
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
    /// A strategy buying `side` once every condition holds.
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
    /// Market `n` opens `n` windows after Go, plus one second.
    fn open(n: i64) -> i64 {
        1000 + n * WINDOW
    }
    fn ticker(n: i64) -> String {
        format!("KXBTC15M-M{n}")
    }
    /// The source owner `now` ms after Go: Kalshi connected and its book heard then, listing
    /// markets `markets` verified with their opening reference.
    fn poll(now: i64, markets: &[i64]) -> Frame {
        let mut heard_utc = [None; 6];
        heard_utc[source::Stream::Book as usize] = Some(GO + now);
        Frame {
            now_utc: GO + now,
            open: [true, false, false, false],
            heard_utc,
            epochs: [1; 6],
            lost: [false; 6],
            markets: markets
                .iter()
                .map(|n| FrameMarket {
                    ticker: ticker(*n),
                    contract: ticker(*n),
                    open_utc: GO + open(*n),
                    verified: true,
                    opening: Some(price("97000")),
                })
                .collect(),
            changes: Vec::new(),
            results: Vec::new(),
        }
    }
    /// `frame` with `stream` (Brti or Coinbase) also connected and heard at `heard` ms after Go.
    fn hearing(mut frame: Frame, stream: source::Stream, heard: i64) -> Frame {
        frame.open[STREAM_SOURCE[stream as usize]] = true;
        frame.heard_utc[stream as usize] = Some(GO + heard);
        frame
    }
    /// One accepted book change of market `n`: (ask, quantity shown) on each side.
    fn asks(n: i64, yes: (&str, &str), no: (&str, &str)) -> (usize, Vec<FrameValue>) {
        let ask = |side, (value, quantity): (&str, &str)| FrameValue {
            source: strategy::Source::Kalshi,
            field: "buyable_ask",
            side: Some(side),
            market: Some(ticker(n)),
            value: price(value),
            quantity: Some(price(quantity)),
            identity: String::new(),
        };
        (
            source::Stream::Book as usize,
            vec![ask(strategy::Side::Yes, yes), ask(strategy::Side::No, no)],
        )
    }
    /// One accepted underlying price: a Coinbase trade or a BRTI tick named `identity`.
    fn underlying(stream: source::Stream, value: &str, identity: &str) -> (usize, Vec<FrameValue>) {
        let (source, field) = match stream {
            source::Stream::Brti => (strategy::Source::Brti, "index_value"),
            _ => (strategy::Source::Coinbase, "last_trade"),
        };
        (
            stream as usize,
            vec![FrameValue {
                source,
                field,
                side: None,
                market: None,
                value: price(value),
                quantity: None,
                identity: identity.into(),
            }],
        )
    }
    fn observed_start(version: i64) -> Start {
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
            go_utc_ms: GO,
        }
    }
    /// An observed run that went at GO, with its native driver.
    struct Observing {
        engine: Arc<Engine>,
        driver: Driver,
        observed: Observed,
        run: i64,
        stop: AtomicBool,
        _workspace: Workspace,
    }
    impl Observing {
        /// Runs `strategy`, or the learning example when `None`.
        fn new(strategy: Option<&str>) -> Self {
            let workspace = Workspace::new();
            let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
            let version = strategy.map_or_else(|| learning(&engine), |text| save(&engine, text));
            let reply = engine.paper_start(observed_start(version)).unwrap();
            let driver = Driver::new(
                engine.clone(),
                reply.context.unwrap(),
                vec![],
                reply.summary.clone(),
                Scenario::default(),
            );
            let observed = Observed::new(&engine, &reply.summary).unwrap();
            Self {
                run: driver.context.run_id,
                engine,
                driver,
                observed,
                stop: AtomicBool::new(false),
                _workspace: workspace,
            }
        }
        fn step(&mut self, frame: Frame) {
            let now = frame.now_utc - GO;
            if let Err(error) = self.observed.step(&mut self.driver, frame, &self.stop) {
                panic!("step {now} ms after Go: {error:?}");
            }
        }
        /// Lists market `n` just before its opening, while `running` is still listed, with asks
        /// YES 35 and NO 70 when `ready`, then polls just after its exact opening. A ready market
        /// is entered there; one without prices is not.
        fn open_market(&mut self, n: i64, running: &[i64], ready: bool) {
            let listed = [running, &[n]].concat();
            self.step(Frame {
                changes: if ready {
                    vec![asks(n, ("35", "100"), ("70", "100"))]
                } else {
                    vec![]
                },
                ..poll(open(n) - 1000, &listed)
            });
            self.step(poll(open(n) + 200, &[n]));
        }
        fn enter(&mut self, n: i64, running: &[i64]) {
            self.open_market(n, running, true);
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
        /// The source updates the driver confirmed on `stream`: (time, values, coverage).
        fn updates(
            &self,
            stream: source::Stream,
        ) -> Vec<(u64, Vec<source::BindingUpdate>, Vec<strategy::CoverageFact>)> {
            self.driver
                .log
                .iter()
                .filter_map(|input| match &input.payload {
                    Payload::Source(source::Envelope {
                        event:
                            source::SourceEvent::Update {
                                stream: s,
                                updates,
                                coverage,
                                ..
                            },
                        ..
                    }) if *s == stream => {
                        Some((input.virtual_ms, updates.clone(), coverage.clone()))
                    }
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
    }
    /// Learning example: in market 0's purchase window (60–120 s after open) the NO ask moves
    /// from 70 to 25 (four shown) and back to 70 between two polls. Every accepted change is an
    /// ordered observation, so the 25 is seen and bought.
    #[test]
    fn observed_ask_moving_and_returning_between_polls_is_still_observed() {
        let mut h = Observing::new(None);
        h.enter(0, &[]);
        assert!(h.participated(0));
        // Inside the checkpoint window the remembered side is YES (35 < 40).
        h.step(poll(open(0) + 30_000, &[0]));
        h.step(Frame {
            changes: vec![
                asks(0, ("35", "100"), ("25", "4")),
                asks(0, ("35", "100"), ("70", "100")),
            ],
            ..poll(open(0) + 61_000, &[0])
        });
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
        let no: Vec<_> = h
            .updates(source::Stream::Book)
            .into_iter()
            .flat_map(|(_, updates, _)| updates)
            .filter(|u| {
                matches!(
                    u.binding.scope,
                    strategy::BindingScope::Contract {
                        side: strategy::Side::No,
                        ..
                    }
                ) && matches!(u.value, Some(source::ValueUpdate::Observation { .. }))
            })
            .map(|u| match u.value {
                Some(source::ValueUpdate::Observation { value, .. }) => value.to_string(),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(no, ["25", "70"]);
    }
    /// One poll holds a book change (the YES ask's quantity drops from 100 to 1) and then a
    /// Coinbase trade that makes the rule true. They apply in arrival order, so the purchase
    /// is evaluated against the book shown at that moment and fills one contract, not ten.
    #[test]
    fn observed_poll_applies_book_and_rule_inputs_in_arrival_order() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("coinbase", "coinbase", "last_trade"),
            ]
            .join(","),
            "",
            "yes",
            &[
                compare("coinbase", "at_least", "90000", "usd_per_btc"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Observing::new(Some(&text));
        let at = open(0) - 1000;
        h.step(hearing(
            Frame {
                changes: vec![
                    asks(0, ("40", "100"), ("60", "100")),
                    underlying(source::Stream::Coinbase, "89000", "1"),
                ],
                ..poll(at, &[0])
            },
            source::Stream::Coinbase,
            at,
        ));
        let at = open(0) + 200;
        h.step(hearing(poll(at, &[0]), source::Stream::Coinbase, at));
        assert!(h.participated(0));
        let at = open(0) + 5000;
        h.step(hearing(
            Frame {
                changes: vec![
                    asks(0, ("40", "1"), ("60", "100")),
                    underlying(source::Stream::Coinbase, "91000", "2"),
                ],
                ..poll(at, &[0])
            },
            source::Stream::Coinbase,
            at,
        ));
        assert_eq!(h.bought(0), ("1".into(), "1".into()));
    }
    /// A YES ask observed once stays unchanged while the book keeps being heard (deeper
    /// changes). The rule first qualifies 20 s later, after that observation's first lease, and
    /// fills against the renewed book. A retry needs a newer observation (decision 8).
    #[test]
    fn observed_unchanged_ask_keeps_its_book_current_but_a_retry_needs_a_new_observation() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("coinbase", "coinbase", "last_trade"),
            ]
            .join(","),
            "",
            "yes",
            &[
                compare("coinbase", "at_least", "90000", "usd_per_btc"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Observing::new(Some(&text));
        let both = |at: i64, changes| {
            hearing(
                Frame {
                    changes,
                    ..poll(at, &[0])
                },
                source::Stream::Coinbase,
                at,
            )
        };
        h.step(both(
            open(0) - 1000,
            vec![
                asks(0, ("60", "100"), ("40", "100")),
                underlying(source::Stream::Coinbase, "89000", "1"),
            ],
        ));
        h.step(both(open(0) + 200, vec![]));
        let observed = open(0) + 2000;
        h.step(both(observed, vec![asks(0, ("40", "4"), ("60", "100"))]));
        let mut at = observed;
        while at < observed + 20_000 {
            at += 4000;
            // Deeper book changes: heard, but the bound ask and its quantity are unchanged.
            h.step(both(at, vec![asks(0, ("40", "4"), ("60", "100"))]));
        }
        h.step(both(
            at + 1000,
            vec![underlying(source::Stream::Coinbase, "91000", "2")],
        ));
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
        for later in 2..6 {
            at += 4000;
            h.step(both(
                at,
                vec![underlying(
                    source::Stream::Coinbase,
                    "91500",
                    &later.to_string(),
                )],
            ));
        }
        assert_eq!(h.bought(0), ("4".into(), "1".into()));
    }
    /// A strategy reading both `yes_ask` and `no_ask` receives both from one book change.
    #[test]
    fn observed_yes_and_no_ask_inputs_are_both_supplied() {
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
        let mut h = Observing::new(Some(&text));
        h.step(Frame {
            changes: vec![asks(0, ("65", "100"), ("35", "100"))],
            ..poll(open(0) - 1000, &[0])
        });
        let first = &h.updates(source::Stream::Book)[0].1;
        let mut inputs: Vec<_> = first.iter().map(|u| u.binding.input_id.as_str()).collect();
        inputs.sort_unstable();
        assert_eq!(inputs, ["no_ask", "yes_ask"]);
        h.step(poll(open(0) + 200, &[0]));
        h.step(Frame {
            changes: vec![asks(0, ("66", "100"), ("28", "5"))],
            ..poll(open(0) + 2000, &[0])
        });
        assert_eq!(h.bought(0), ("5".into(), "1".into()));
    }
    /// Kalshi shows `floor_strike` only after the market is verified: the opening reference is
    /// supplied when it first appears (decision 9), once.
    #[test]
    fn observed_opening_reference_is_sent_when_it_first_appears() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.to_string()].join(","),
            "",
            "yes",
            &compare("opening", "at_least", "1", "usd_per_btc"),
        );
        let mut h = Observing::new(Some(&text));
        let mut early = poll(open(0) - 3000, &[0]);
        early.markets[0].opening = None;
        h.step(early);
        let references = |h: &Observing| {
            h.updates(source::Stream::Metadata)
                .into_iter()
                .flat_map(|(_, updates, _)| updates)
                .count()
        };
        assert_eq!(references(&h), 0);
        h.step(poll(open(0) - 2000, &[0]));
        h.step(poll(open(0) - 1000, &[0]));
        assert_eq!(references(&h), 1);
    }
    /// BRTI stalls while Kalshi book changes keep arriving: BRTI is heard on its own stream,
    /// so its price lapses and a rule needing it cannot buy until BRTI is heard again.
    #[test]
    fn observed_stalled_brti_lapses_while_the_book_keeps_arriving() {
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
        let mut h = Observing::new(Some(&text));
        let at = open(0) - 1000;
        h.step(hearing(
            Frame {
                changes: vec![
                    asks(0, ("60", "100"), ("40", "100")),
                    underlying(source::Stream::Brti, "91000", "1"),
                ],
                ..poll(at, &[0])
            },
            source::Stream::Brti,
            at,
        ));
        h.step(hearing(
            poll(open(0) + 200, &[0]),
            source::Stream::Brti,
            open(0) + 200,
        ));
        assert!(h.participated(0));
        // BRTI last heard at open + 200; the book keeps arriving and its ask now qualifies.
        let mut at = open(0) + 200;
        while at < open(0) + 16_000 {
            at += 4000;
            h.step(hearing(
                Frame {
                    changes: vec![asks(0, ("60", "100"), ("40", "100"))],
                    ..poll(at, &[0])
                },
                source::Stream::Brti,
                open(0) + 200,
            ));
        }
        h.step(hearing(
            Frame {
                changes: vec![asks(0, ("45", "3"), ("55", "100"))],
                ..poll(at + 1000, &[0])
            },
            source::Stream::Brti,
            open(0) + 200,
        ));
        assert!(h.receipt(0).unwrap().attempt_count == "0");
        let renewed_after_stall = h
            .updates(source::Stream::Brti)
            .iter()
            .any(|(t, _, _)| *t > (open(0) + 200 + HEARD_MS) as u64);
        assert!(!renewed_after_stall);
        // BRTI heard again with a new tick: the rule buys against the current book.
        let at = at + 2000;
        h.step(hearing(
            Frame {
                changes: vec![underlying(source::Stream::Brti, "91001", "2")],
                ..poll(at, &[0])
            },
            source::Stream::Brti,
            at,
        ));
        assert_eq!(h.bought(0), ("3".into(), "1".into()));
    }
    /// Coinbase history is covered from the start of its continuously heard interval. A gap
    /// (a skipped trade ID fails the feed and moves its epoch) or dropped changes end that
    /// interval: no later coverage reaches back across the hole.
    #[test]
    fn observed_coinbase_gap_or_dropped_change_breaks_coverage() {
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
        let mut h = Observing::new(Some(&text));
        let mut trade = 0;
        let mut feed = |h: &mut Observing, at: i64, change: fn(&mut Frame)| {
            trade += 1;
            let mut frame = hearing(
                Frame {
                    changes: vec![underlying(
                        source::Stream::Coinbase,
                        "90000",
                        &trade.to_string(),
                    )],
                    ..poll(at, &[])
                },
                source::Stream::Coinbase,
                at,
            );
            change(&mut frame);
            h.step(frame);
        };
        for at in (0..20_000).step_by(4000) {
            feed(&mut h, at, |_| ());
        }
        let covered = |h: &Observing, after: u64| {
            h.updates(source::Stream::Coinbase)
                .into_iter()
                .filter(|(t, _, _)| *t > after)
                .flat_map(|(_, _, coverage)| coverage)
                .map(|c| c.start_ms)
                .collect::<Vec<_>>()
        };
        assert!(covered(&h, 0).iter().any(|start| *start < 16_000));
        feed(&mut h, 20_000, |f| {
            f.epochs[source::Stream::Coinbase as usize] = 2
        });
        for at in (24_000..40_000).step_by(4000) {
            feed(&mut h, at, |f| {
                f.epochs[source::Stream::Coinbase as usize] = 2
            });
        }
        let after_gap = covered(&h, 20_000);
        assert!(!after_gap.is_empty());
        assert!(
            after_gap.iter().all(|start| *start >= 20_000),
            "{after_gap:?}"
        );
        feed(&mut h, 40_000, |f| {
            f.epochs[source::Stream::Coinbase as usize] = 2;
            f.lost[source::Stream::Coinbase as usize] = true;
        });
        for at in (44_000..60_000).step_by(4000) {
            feed(&mut h, at, |f| {
                f.epochs[source::Stream::Coinbase as usize] = 2
            });
        }
        let after_loss = covered(&h, 40_000);
        assert!(!after_loss.is_empty());
        assert!(
            after_loss.iter().all(|start| *start >= 40_000),
            "{after_loss:?}"
        );
        assert_ne!(h.state(), "stopped");
    }
    /// A sleep/wake rebase drops every feed's freshness: the driver disconnects, restarts
    /// prices as initializations and misses an opening it sees late. A clock that steps back
    /// submits nothing and counts as a loss on the next poll.
    #[test]
    fn observed_sleep_wake_rebase_restarts_feeds_and_misses_a_late_opening() {
        let mut h = Observing::new(None);
        h.step(Frame {
            changes: vec![asks(0, ("35", "100"), ("70", "100"))],
            ..poll(open(0) - 1000, &[0])
        });
        let disconnects = |h: &Observing| {
            h.events(|e| {
                matches!(
                    e,
                    source::SourceEvent::Connection {
                        state: source::Connection::Disconnected,
                        ..
                    }
                )
            })
            .len()
        };
        // Asleep across the opening; on wake the source owner rebased its clock.
        h.step(Frame {
            lost: [true; 6],
            changes: vec![asks(0, ("35", "100"), ("70", "100"))],
            ..poll(open(0) + 5000, &[0])
        });
        assert_eq!(disconnects(&h), 1);
        assert!(
            h.events(|e| matches!(e, source::SourceEvent::Boundary { .. }))
                .is_empty()
        );
        h.step(Frame {
            changes: vec![asks(0, ("35", "100"), ("70", "100"))],
            ..poll(open(0) + 6000, &[0])
        });
        assert!(!h.participated(0));
        let last = h.updates(source::Stream::Book).pop().unwrap();
        assert!(
            last.1
                .iter()
                .all(|u| matches!(u.value, Some(source::ValueUpdate::Initialize(_))))
        );
        // The clock steps back: nothing is submitted, and the next poll counts a loss.
        let inputs = h.driver.log.len();
        h.step(poll(open(0) + 2000, &[0]));
        assert_eq!(h.driver.log.len(), inputs);
        h.step(poll(open(0) + 7000, &[0]));
        assert_eq!(disconnects(&h), 2);
        assert_ne!(h.state(), "stopped");
    }
    /// Market 1 runs while the source owner discovers market 2. The poll that crosses their
    /// boundary also lists market 3: the boundary retires market 1 before anything registers,
    /// market 2 is entered and market 3 is taken on.
    #[test]
    fn observed_run_takes_on_successors_across_a_crossing_poll() {
        let mut h = Observing::new(None);
        h.enter(1, &[]);
        assert!(h.participated(1));
        // Discovered while market 1 runs, prepared and kept current until its opening.
        let mut at = open(1) + 30_000;
        h.step(Frame {
            changes: vec![asks(2, ("35", "100"), ("70", "100"))],
            ..poll(at, &[1, 2])
        });
        while at < open(2) - 4000 {
            at += 4000;
            h.step(poll(at, &[1, 2]));
        }
        h.step(poll(open(2) + 200, &[2, 3]));
        assert!(h.participated(2));
        let catalog = h.engine.paper_catalog(h.run).unwrap();
        assert!(
            catalog
                .iter()
                .any(|b| market_of(b) == Some(ticker(3).as_str()))
        );
        assert_ne!(h.state(), "stopped");
    }
    /// Decision 10, earlier if capacity requires: the evaluator's catalog holds 128 bindings.
    /// With 3 bindings per market the run rotates at the 42nd market's boundary (126 used, 3
    /// more would not fit), and with 7 at the 18th's; the market at that boundary is not
    /// entered and the next one is. Without the rotation the next registration stops the run.
    #[test]
    fn observed_run_rotates_before_its_catalog_is_full() {
        for (asks_inputs, rotation) in [(1, 42), (3, 18)] {
            let inputs: Vec<_> = (0..asks_inputs)
                .map(|i| ask_input(&format!("ask_{i}"), "selected_side"))
                .chain([OPENING_INPUT.to_string()])
                .collect();
            let conditions: Vec<_> = (0..asks_inputs)
                .map(|i| compare(&format!("ask_{i}"), "at_most", "5", "contract_cents"))
                .chain([compare("opening", "at_least", "1", "usd_per_btc")])
                .collect();
            let text = rules(&inputs.join(","), "", "yes", &conditions.join(","));
            let mut h = Observing::new(Some(&text));
            h.open_market(1, &[], false);
            for n in 2..=rotation + 1 {
                if n == rotation {
                    assert_eq!(h.driver.context.epoch_ms, 0);
                }
                // Only the markets around the rotation are priced: entered markets cost the
                // debug evaluator a step per millisecond.
                h.open_market(n, &[n - 1], n + 1 >= rotation);
                assert_ne!(h.state(), "stopped", "market {n}");
            }
            assert!(h.driver.context.epoch_ms > 0);
            assert!(h.participated(rotation - 1));
            assert!(!h.participated(rotation));
            assert!(h.participated(rotation + 1));
        }
    }
    /// A holding in market 1 stays unsettled while later markets are entered. The driver wants
    /// only holdings past close, from the recorder's scan (not a history page), and settles it
    /// once its result is read. The engine test `the_unsettled_scan_reaches_past_fifty_newer_markets`
    /// covers a holding older than 50 newer history rows.
    #[test]
    fn observed_settlement_wants_closed_holdings_from_the_scan() {
        // One binding per market keeps the debug evaluator's per-millisecond steps cheap.
        let text = rules(
            &ask_input("yes_ask", "yes"),
            "",
            "yes",
            &compare("yes_ask", "at_most", "30", "contract_cents"),
        );
        let mut h = Observing::new(Some(&text));
        h.enter(1, &[]);
        h.step(Frame {
            changes: vec![asks(1, ("25", "4"), ("70", "100"))],
            ..poll(open(1) + 2000, &[1])
        });
        assert_eq!(h.bought(1), ("4".into(), "1".into()));
        // Still open: not wanted yet.
        assert!(h.observed.wanted.is_empty());
        for n in 2..=3 {
            h.enter(n, &[n - 1]);
            assert_eq!(h.observed.wanted, [ticker(1)]);
        }
        assert!(h.engine.paper_summary(h.run).unwrap().pending_holdings);
        h.step(Frame {
            results: vec![(ticker(1), strategy::Side::No)],
            ..poll(open(3) + 4000, &[3])
        });
        assert!(!h.engine.paper_summary(h.run).unwrap().pending_holdings);
    }
    /// The explicit check of a stopped observed run waits a bounded time for the result read
    /// it asked for and settles in the same call.
    #[test]
    fn observed_explicit_check_settles_in_one_call() {
        let mut h = Observing::new(None);
        h.enter(1, &[]);
        h.step(poll(open(1) + 30_000, &[1]));
        h.step(Frame {
            changes: vec![asks(1, ("35", "100"), ("25", "4"))],
            ..poll(open(1) + 61_000, &[1])
        });
        h.engine
            .paper_control(h.run, Control::StopAfterMarket)
            .unwrap();
        let _ = h
            .driver
            .submit((open(2) + 1000) as u64, Payload::Advance, &h.stop);
        assert_eq!(h.state(), "stopped");
        let reads = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen = reads.clone();
        let mut state = NativePaper {
            observe: Some(Arc::new(move |wanted: &[String]| {
                let mut reads = seen.lock().unwrap();
                reads.push(wanted.to_vec());
                // The read arrives on the third poll.
                let results = if reads.len() >= 3 {
                    vec![(ticker(1), strategy::Side::No)]
                } else {
                    vec![]
                };
                Some(Frame {
                    results,
                    ..Frame::default()
                })
            })),
            ..NativePaper::default()
        };
        let reply = dispatch(
            h.engine.clone(),
            &mut state,
            Request::CheckSettlement { run_id: h.run },
        )
        .unwrap();
        assert_eq!(reply["run"]["pending_holdings"], false);
        assert_eq!(reads.lock().unwrap()[0], [ticker(1)]);
        let rows = h.engine.paper_history(Some(h.run), None).unwrap();
        assert!(rows.markets.iter().any(|m| m.settled_net.is_some()));
    }
    /// Go retried with the same id after a lost reply returns the same run, even though the
    /// run has since discovered markets that the observed Go never named.
    #[test]
    fn observed_go_retry_with_the_same_id_returns_the_running_run() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = learning(&engine);
        let mut state = NativePaper {
            observe: Some(Arc::new(|_: &[String]| {
                let now = utc_now().unwrap();
                let mut frame = poll(0, &[]);
                frame.now_utc = now;
                frame.heard_utc[source::Stream::Book as usize] = Some(now);
                frame.markets = vec![FrameMarket {
                    ticker: ticker(1),
                    contract: ticker(1),
                    open_utc: now + 60_000,
                    verified: true,
                    opening: None,
                }];
                Some(frame)
            })),
            ..NativePaper::default()
        };
        let go = json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000c","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}});
        let first = dispatch(engine.clone(), &mut state, decode_request(&go).unwrap()).unwrap();
        let run = positive_id(first["run"]["run_id"].as_str().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine.paper_catalog(run).map_or(true, |c| c.is_empty()) {
            assert!(Instant::now() < deadline, "no market discovered");
            thread::sleep(Duration::from_millis(20));
        }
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
        assert_ne!(engine.paper_summary(run).unwrap().control_state, "stopped");
        assert!(state.stop(Instant::now() + Duration::from_secs(5)));
    }
    /// Go names each required source that lacks its own access or recent data.
    #[test]
    fn observed_go_names_the_missing_source() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = save(
            &engine,
            &rules(
                &[
                    ask_input("yes_ask", "yes"),
                    underlying_input("brti", "brti", "index_value"),
                ]
                .join(","),
                "",
                "yes",
                &compare("brti", "at_least", "1", "usd_per_btc"),
            ),
        );
        let go = |frame: Option<Frame>| {
            let mut state = NativePaper {
                observe: frame
                    .map(|frame| Arc::new(move |_: &[String]| Some(frame.clone())) as Observe),
                ..NativePaper::default()
            };
            dispatch(engine.clone(), &mut state, decode_request(&json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000b","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}})).unwrap())
                .unwrap_err()
                .code
        };
        assert_eq!(go(None), "kalshi_disconnected");
        assert_eq!(go(Some(Frame::default())), "kalshi_disconnected");
        // The shared Kalshi socket is open and its book heard, but BRTI has no access of its own.
        assert_eq!(go(Some(poll(0, &[]))), "brti_disconnected");
        // BRTI has access but nothing heard within 10 s.
        let mut stale = hearing(poll(20_000, &[]), source::Stream::Brti, 0);
        stale.heard_utc[source::Stream::Book as usize] = Some(GO + 20_000);
        assert_eq!(go(Some(stale)), "brti_disconnected");
        assert!(engine.paper_latest().unwrap().is_none());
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
