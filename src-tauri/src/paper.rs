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
            scenario.unwrap_or_else(no_scenario),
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
                            let frame = observe(&observed.wanted).unwrap_or_default();
                            observed.step(&mut driver, &frame, utc_now()?, &stopped)?;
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
                let mut start =
                    Scenario::parse(SCENARIO)?.start(start_uuid, version_id, settings, utc)?;
                start.scenario_revision = OBSERVED_REVISION.into();
                start.markets.clear();
                start.settlement_manifest.clear();
                // Go is blocked with a specific reason when a required source is not connected.
                let frame = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(&[]))
                    .ok_or_else(|| Failure::new("kalshi_disconnected"))?;
                for source in required_sources(&engine, version_id)? {
                    if !frame.open[source as usize] {
                        return Err(Failure::new(match source {
                            strategy::Source::Kalshi => "kalshi_disconnected",
                            strategy::Source::Brti => "brti_disconnected",
                            strategy::Source::Coinbase => "coinbase_disconnected",
                            strategy::Source::Kraken => "kraken_disconnected",
                        }));
                    }
                }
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
            // Ask for every pending result, then settle those already read; others stay pending.
            let run = engine.paper_summary(run_id)?;
            let go: i64 = run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?;
            let pending = pending_markets(&engine, run_id)?;
            let wanted: Vec<_> = pending.iter().map(|m| m.0.clone()).collect();
            let found = state
                .observe
                .as_ref()
                .and_then(|observe| observe(&wanted))
                .map(|frame| frame.results)
                .unwrap_or_default();
            let at = u64::try_from(utc_now()? - go).map_err(|_| Failure::new("range"))?;
            let results = settlements(&pending, &found, at);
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
            let (origin, clock) = origin(run.as_ref());
            json!({"kind":"snapshot","run":run,"qualification":qualification,"effective_paused":paused,"stop_after_market":stop_after,"effective_generation":generation.to_string(),"playback_error":error,"origin":origin,"clock_multiplier":clock})
        }
        Request::History {
            run_id,
            before_paper_market_id,
        } => json!({"kind":"history","page":engine.paper_history(run_id,before_paper_market_id)?}),
        Request::Market {
            run_id,
            paper_market_id,
        } => {
            let run = engine.paper_summary(run_id)?;
            let (origin, _) = origin(Some(&run));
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
    let (origin, clock) = origin(Some(&reply.summary));
    json!({"kind":"snapshot","run":reply.summary,"effective_paused":reply.effective_paused,"effective_generation":reply.effective_generation.to_string(),"completion_revision":reply.completion_revision,"origin":origin,"clock_multiplier":clock})
}
/// Each run's data origin and clock, from its immutable recorded provenance.
fn origin(run: Option<&RunSummary>) -> (&'static str, &'static str) {
    if run.is_some_and(|r| r.scenario_revision == OBSERVED_REVISION) {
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
/// Confirmed holdings without a settlement: (ticker, contract, close ms after Go).
fn pending_markets(engine: &Engine, run: i64) -> Result<Vec<(String, String, u64)>, Failure> {
    let go: i64 = engine
        .paper_summary(run)?
        .go_utc_ms
        .parse()
        .map_err(|_| Failure::new("storage"))?;
    let mut pending = Vec::new();
    for m in engine.paper_history(Some(run), None)?.markets {
        let filled = m.filled_quantity.as_deref().is_some_and(|q| q != "0");
        if filled && m.settled_net.is_none() {
            let close: i64 = m
                .close_utc_ms
                .parse()
                .map_err(|_| Failure::new("storage"))?;
            pending.push((
                m.source_market_id,
                m.source_contract_id,
                u64::try_from(close - go).map_err(|_| Failure::new("range"))?,
            ));
        }
    }
    // shortcut: only the newest history page (50 markets) is checked; page further if a run ever
    // leaves more than 50 holdings unsettled.
    Ok(pending)
}
/// Final results read after close for pending holdings, as settlement inputs available `at`.
fn settlements(
    pending: &[(String, String, u64)],
    found: &[(String, strategy::Side)],
    at: u64,
) -> Vec<SettlementManifestEntry> {
    pending
        .iter()
        .filter(|(_, _, close)| *close <= at)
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

/// One poll of the native source owner's published facts (times in UTC ms).
#[derive(Clone, Default)]
pub struct Frame {
    /// Connection per `strategy::Source as usize`.
    pub open: [bool; 4],
    /// Last frame proving each provider (Kalshi, Coinbase, Kraken) connected and in sequence.
    pub heard_utc: [Option<i64>; 3],
    /// Revocation counters per `sources::Stream as usize`; any change is a gap or loss.
    pub epochs: [u64; 6],
    pub markets: Vec<FrameMarket>,
    pub values: Vec<FrameValue>,
    /// Final results read after close.
    pub results: Vec<(String, strategy::Side)>,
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
    pub field: String,
    pub side: Option<strategy::Side>,
    pub market: Option<String>,
    pub value: strategy::Decimal,
    /// Contracts shown at a book price.
    pub quantity: Option<strategy::Decimal>,
    pub identity: String,
}
fn no_scenario() -> Scenario {
    Scenario {
        format: 1,
        revision: String::new(),
        origin: String::new(),
        markets: Vec::new(),
        observations: Vec::new(),
        settlements: Vec::new(),
    }
}
/// Decision 7: a price is usable while its feed is connected, in sequence and was heard from
/// within the last 10 seconds.
const HEARD_MS: i64 = 10_000;
const WINDOW_MS: u64 = 900_000;

/// Translates polled source facts into an observed run's inputs. It owns only what it already
/// sent; the run's SourceState decides usability, the engine decides purchases.
struct Observed {
    go_utc: i64,
    requirements: Vec<strategy::SourceRequirement>,
    catalog: Vec<strategy::BindingDescriptor>,
    epoch_ms: u64,
    open: [bool; 3],
    epochs: [u64; 6],
    /// Start of each provider's continuous heard interval, in run ms.
    span: [Option<u64>; 3],
    /// Markets registered in the run's current source state: (ticker, open ms after Go).
    markets: Vec<(String, u64)>,
    verified: Vec<String>,
    /// Per binding: value, quantity at that price, provider identity, observation number.
    sent: Vec<(
        u32,
        strategy::Decimal,
        Option<strategy::Decimal>,
        String,
        u64,
    )>,
    number: u64,
    settled: Vec<String>,
    wanted: Vec<String>,
}
fn provider(source: strategy::Source) -> usize {
    match source {
        strategy::Source::Kalshi | strategy::Source::Brti => 0,
        strategy::Source::Coinbase => 1,
        strategy::Source::Kraken => 2,
    }
}
fn stream(source: strategy::Source, field: &str) -> source::Stream {
    match (source, field) {
        (strategy::Source::Kalshi, "last_trade") => source::Stream::Trades,
        (strategy::Source::Kalshi, _) => source::Stream::Book,
        (strategy::Source::Brti, _) => source::Stream::Brti,
        (strategy::Source::Coinbase, _) => source::Stream::Coinbase,
        (strategy::Source::Kraken, _) => source::Stream::Kraken,
    }
}
impl Observed {
    fn new(engine: &Engine, run: &RunSummary) -> Result<Self, Failure> {
        let version = positive_id(&run.strategy_version_id)?;
        Ok(Self {
            go_utc: run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?,
            requirements: requirements(engine, version)?,
            catalog: Vec::new(),
            epoch_ms: 0,
            open: [false; 3],
            epochs: [0; 6],
            span: [None; 3],
            markets: Vec::new(),
            verified: Vec::new(),
            sent: Vec::new(),
            number: 0,
            settled: Vec::new(),
            wanted: Vec::new(),
        })
    }
    /// A rotated run (decision 10) starts a fresh source state: prepare everything again.
    fn reset_if_rotated(&mut self, driver: &Driver) {
        if driver.context.epoch_ms != self.epoch_ms {
            self.epoch_ms = driver.context.epoch_ms;
            self.open = [false; 3];
            self.span = [None; 3];
            self.markets.clear();
            self.verified.clear();
            self.sent.clear();
            self.catalog.clear();
        }
    }
    fn update(
        &self,
        driver: &mut Driver,
        at: u64,
        stream: source::Stream,
        updates: Vec<source::BindingUpdate>,
        coverage: Vec<strategy::CoverageFact>,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let token = driver.context.tokens[stream as usize];
        driver.event(
            at,
            source::SourceEvent::Update {
                stream,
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
        frame: &Frame,
        now_utc: i64,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let Ok(at) = u64::try_from(now_utc - self.go_utc) else {
            return Ok(());
        };
        if at < driver.virtual_ms {
            return Ok(());
        }
        self.reset_if_rotated(driver);
        let run = driver.context.run_id;
        let heard = |p: usize, at: u64| {
            frame.open[[0, 2, 3][p]]
                && frame.heard_utc[p].is_some_and(|h| {
                    let h = h - self.go_utc;
                    h <= at as i64 && (at as i64) - h < HEARD_MS
                })
        };
        // Feed loss, a gap or a revocation since the last poll ends the connection for paper.
        for p in 0..3 {
            let streams: &[usize] = match p {
                0 => &[0, 1, 2, 3],
                1 => &[4],
                _ => &[5],
            };
            let gap = streams.iter().any(|&i| frame.epochs[i] != self.epochs[i]);
            let (provider, connection) = match p {
                0 => (source::Provider::Kalshi, source::Stream::Book),
                1 => (source::Provider::Coinbase, source::Stream::Coinbase),
                _ => (source::Provider::Kraken, source::Stream::Kraken),
            };
            if self.open[p] && (!frame.open[[0, 2, 3][p]] || gap) {
                let token = driver.context.tokens[connection as usize];
                driver.event(
                    at,
                    source::SourceEvent::Connection {
                        provider,
                        token,
                        state: source::Connection::Disconnected,
                    },
                    stop,
                )?;
                self.open[p] = false;
                self.span[p] = None;
                let catalog = &self.catalog;
                let requirements = &self.requirements;
                self.sent.retain(|(id, ..)| {
                    catalog
                        .iter()
                        .find(|b| b.binding_id == *id)
                        .is_some_and(|b| {
                            requirements
                                .iter()
                                .any(|r| r.input_id == b.input_id && self::provider(r.source) != p)
                        })
                });
                if p == 0 {
                    self.verified.clear();
                }
            }
            if !self.open[p] && frame.open[[0, 2, 3][p]] {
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
            if heard(p, at) {
                self.span[p].get_or_insert(at);
            } else {
                self.span[p] = None;
            }
        }
        self.epochs = frame.epochs;
        // Markets as the source owner discovers and verifies them; at most two at a time.
        self.markets.retain(|(_, open)| open + WINDOW_MS > at);
        let markets = &self.markets;
        self.verified
            .retain(|t| markets.iter().any(|(m, _)| m == t));
        let catalog = &self.catalog;
        self.sent.retain(|(id, ..)| {
            catalog.iter().any(|b| {
                b.binding_id == *id
                    && match &b.scope {
                        strategy::BindingScope::Contract { market_id, .. } => {
                            markets.iter().any(|(m, _)| m == market_id)
                        }
                        _ => true,
                    }
            })
        });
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
                    self.sent.retain(|(id, ..)| {
                        !catalog.iter().any(|b| b.binding_id == *id && matches!(&b.scope,
                            strategy::BindingScope::Contract { market_id, .. } if *market_id == m.ticker))
                    });
                    let token = driver.context.metadata_token;
                    driver.event(
                        at,
                        source::SourceEvent::Metadata {
                            token,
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
                let token = driver.context.metadata_token;
                driver.event(
                    at,
                    source::SourceEvent::RegisterMarket {
                        token,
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
                self.catalog = driver.engine.paper_catalog(run)?;
            }
            if !self.verified.contains(&m.ticker) {
                let token = driver.context.metadata_token;
                driver.event(
                    at,
                    source::SourceEvent::Metadata {
                        token,
                        market_id: m.ticker.clone(),
                        verified: true,
                    },
                    stop,
                )?;
                self.verified.push(m.ticker.clone());
                let reference = self.catalog.iter().find(|b| {
                    matches!(&b.scope, strategy::BindingScope::Market { market_id } if *market_id == m.ticker)
                });
                if let (Some(binding), Some(value)) = (reference, m.opening) {
                    let update = source::BindingUpdate {
                        binding: binding.clone(),
                        unit: strategy::RuleUnit::UsdPerBtc,
                        value: Some(source::ValueUpdate::Initialize(value)),
                        valid_until_ms: Some(open + WINDOW_MS),
                    };
                    self.update(
                        driver,
                        at,
                        source::Stream::Metadata,
                        vec![update],
                        vec![],
                        stop,
                    )?;
                }
            }
        }
        // Exact openings, with quiet coverage through each so readiness is continuous.
        let mut openings: Vec<_> = self
            .markets
            .iter()
            .filter(|(_, open)| driver.virtual_ms < *open && *open <= at)
            .cloned()
            .collect();
        openings.sort_by_key(|(_, open)| *open);
        for (ticker, open) in openings {
            self.coverage(driver, open, stop)?;
            driver.event(
                open,
                source::SourceEvent::Boundary { market_id: ticker },
                stop,
            )?;
            if driver.context.epoch_ms != self.epoch_ms {
                return Ok(());
            }
        }
        // Prices: decision 8 counts a book observation only when the bound price or its quantity
        // changes; other feeds observe each new provider identity. Unchanged values renew.
        let mut by_stream: Vec<(source::Stream, Vec<source::BindingUpdate>)> = Vec::new();
        let mut books = Vec::new();
        for v in &frame.values {
            let p = provider(v.source);
            let retained = v.market.as_ref().is_none_or(|m| self.verified.contains(m));
            if !heard(p, at) || !retained {
                continue;
            }
            let Some(requirement) = self.requirements.iter().find(|r| {
                r.source == v.source && r.field == v.field && r.instrument != "current_market"
            }) else {
                continue;
            };
            let Some(binding) = self.catalog.iter().find(|b| {
                b.input_id == requirement.input_id
                    && match &b.scope {
                        strategy::BindingScope::Underlying => v.market.is_none(),
                        strategy::BindingScope::Contract {
                            market_id, side, ..
                        } => v.market.as_ref() == Some(market_id) && v.side == Some(*side),
                        strategy::BindingScope::Market { .. } => false,
                    }
            }) else {
                continue;
            };
            let lease = (frame.heard_utc[p].unwrap_or_default() - self.go_utc + HEARD_MS) as u64;
            let book = matches!(v.field.as_str(), "bid" | "buyable_ask");
            let previous = self.sent.iter().position(|s| s.0 == binding.binding_id);
            let changed = previous.is_none_or(|i| {
                let s = &self.sent[i];
                if book {
                    (s.1, s.2) != (v.value, v.quantity)
                } else {
                    s.3 != v.identity
                }
            });
            let value = if previous.is_none() {
                Some(source::ValueUpdate::Initialize(v.value))
            } else if changed {
                self.number = self
                    .number
                    .checked_add(1)
                    .ok_or_else(|| Failure::new("resource_limit"))?;
                Some(source::ValueUpdate::Observation {
                    number: self.number,
                    value: v.value,
                })
            } else {
                None
            };
            let number = match (&value, previous) {
                (Some(source::ValueUpdate::Observation { number, .. }), _) => *number,
                (_, Some(i)) => self.sent[i].4,
                _ => 0,
            };
            let entry = (
                binding.binding_id,
                v.value,
                v.quantity,
                v.identity.clone(),
                number,
            );
            match previous {
                Some(i) => self.sent[i] = entry,
                None => self.sent.push(entry),
            }
            if value.is_some()
                && v.field == "buyable_ask"
                && let (Some(side), Some(market), Some(quantity)) = (v.side, &v.market, v.quantity)
            {
                let contract = match &binding.scope {
                    strategy::BindingScope::Contract { contract_id, .. } => contract_id.clone(),
                    _ => continue,
                };
                books.push(Book {
                    source_market_id: market.clone(),
                    source_contract_id: contract,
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
            let s = stream(v.source, &v.field);
            let update = source::BindingUpdate {
                binding: binding.clone(),
                unit: requirement.unit,
                value,
                valid_until_ms: Some(lease),
            };
            match by_stream.iter_mut().find(|(x, _)| *x == s) {
                Some((_, updates)) => updates.push(update),
                None => by_stream.push((s, vec![update])),
            }
        }
        for (s, updates) in by_stream {
            let coverage = self.facts(s, &updates, at);
            self.update(driver, at, s, updates, coverage, stop)?;
            if s == source::Stream::Book {
                for mut book in books.drain(..) {
                    book.value_transaction = driver.context.last_value_transaction;
                    book.source_generation = driver.context.generation;
                    driver.submit(at, Payload::Book(book), stop)?;
                }
            }
        }
        if driver.virtual_ms < at {
            driver.submit(at, Payload::Advance, stop)?;
        }
        // Holdings settle only from each market's final result, read after close.
        let pending = pending_markets(&driver.engine, run)?;
        self.wanted = pending.iter().map(|m| m.0.clone()).collect();
        self.settled.retain(|t| self.wanted.contains(t));
        for entry in settlements(&pending, &frame.results, at) {
            if !self.settled.contains(&entry.source_market_id) {
                self.settled.push(entry.source_market_id.clone());
                driver.submit(at, Payload::Settlement(entry), stop)?;
            }
        }
        Ok(())
    }
    /// Coverage through `at` for one stream's updated bindings while its provider is heard;
    /// Kraken supplies only its latest price, never history.
    fn facts(
        &self,
        s: source::Stream,
        updates: &[source::BindingUpdate],
        at: u64,
    ) -> Vec<strategy::CoverageFact> {
        let p = match s {
            source::Stream::Coinbase => 1,
            source::Stream::Kraken => return Vec::new(),
            _ => 0,
        };
        let Some(start) = self.span[p].filter(|start| *start < at) else {
            return Vec::new();
        };
        updates
            .iter()
            .map(|u| strategy::CoverageFact {
                binding_id: u.binding.binding_id,
                start_ms: start,
                end_ms: at,
            })
            .collect()
    }
    /// Quiet coverage through an opening for bindings already sent, without new values.
    fn coverage(&self, driver: &mut Driver, open: u64, stop: &AtomicBool) -> Result<(), Failure> {
        let mut by_stream: Vec<(source::Stream, Vec<strategy::CoverageFact>)> = Vec::new();
        for (id, ..) in &self.sent {
            let Some(binding) = self.catalog.iter().find(|b| b.binding_id == *id) else {
                continue;
            };
            let Some(r) = self
                .requirements
                .iter()
                .find(|r| r.input_id == binding.input_id)
            else {
                continue;
            };
            let s = stream(r.source, &r.field);
            let p = provider(r.source);
            let Some(start) = self.span[p].filter(|start| *start < open) else {
                continue;
            };
            if s == source::Stream::Kraken {
                continue;
            }
            let fact = strategy::CoverageFact {
                binding_id: *id,
                start_ms: start,
                end_ms: open,
            };
            match by_stream.iter_mut().find(|(x, _)| *x == s) {
                Some((_, facts)) => facts.push(fact),
                None => by_stream.push((s, vec![fact])),
            }
        }
        for (s, coverage) in by_stream {
            self.update(driver, open, s, vec![], coverage, stop)?;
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
        let mut attempts = 0;
        let reply = loop {
            if stop.load(Ordering::SeqCst) {
                return Err(Failure::new("stopped_context"));
            }
            match self.engine.paper_input(input.clone()) {
                Err(error) if error.code == "busy" && attempts < 100 => {
                    attempts += 1;
                    thread::sleep(Duration::from_millis(5));
                }
                result => break result?,
            }
        };
        self.ordinal = input.ordinal;
        self.context = reply
            .context
            .ok_or_else(|| Failure::new("stopped_context"))?;
        self.summary = reply.summary;
        self.virtual_ms = at;
        Ok(())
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
                provider_identity: Some("synthetic_controlled".into()),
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
                token: self.context.book_token,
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
                    token: self.context.metadata_token,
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
                    token: self.context.book_token,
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
    fn learning(engine: &Engine) -> i64 {
        let text = include_str!("../../examples/learning.json");
        match engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: text.into(),
                reviewed_json: text.into(),
            })
            .unwrap()
        {
            metten_engine::StrategyResponse::Saved { version } => version.id.parse().unwrap(),
            _ => panic!("save"),
        }
    }
    fn price(text: &str) -> strategy::Decimal {
        strategy::Decimal::parse(text).unwrap()
    }
    /// Kalshi heard at `heard` (ms after Go) with market M's asks and the quantity at each.
    fn frame(heard: i64, epoch: u64, yes: (&str, &str), no: (&str, &str)) -> Frame {
        let ask = |side, (value, quantity): (&str, &str)| FrameValue {
            source: strategy::Source::Kalshi,
            field: "buyable_ask".into(),
            side: Some(side),
            market: Some("KXBTC15M-M".into()),
            value: price(value),
            quantity: Some(price(quantity)),
            identity: format!("1:{heard}"),
        };
        Frame {
            open: [true, false, false, false],
            heard_utc: [Some(GO + heard), None, None],
            epochs: [epoch, 0, 0, 0, 0, 0],
            markets: vec![FrameMarket {
                ticker: "KXBTC15M-M".into(),
                contract: "KXBTC15M-M".into(),
                open_utc: GO + 1000,
                verified: true,
                opening: Some(price("97000")),
            }],
            values: vec![ask(strategy::Side::Yes, yes), ask(strategy::Side::No, no)],
            results: vec![],
        }
    }
    fn bought(engine: &Engine, run: i64) -> (String, String) {
        let m = engine
            .paper_history(Some(run), None)
            .unwrap()
            .markets
            .remove(0);
        (m.filled_quantity.unwrap_or_default(), m.attempt_count)
    }

    /// Polled source facts drive an observed run: entry at the exact opening, a 10 s freshness
    /// lease, book observations only from the bound ask or its quantity (decision 8), no fill
    /// across a gap, and settlement only from the final result read after close.
    #[test]
    fn observed_frames_follow_decisions_seven_and_eight() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = learning(&engine);
        let mut start = Scenario::parse(SCENARIO)
            .unwrap()
            .start(
                "00000000-0000-4000-8000-000000000009".into(),
                version,
                Settings {
                    quantity: 10,
                    minimum_price: price("0"),
                    maximum_price: price("100"),
                    starting_balance: 100 * DOLLAR,
                    limits: Some(DailyLimits {
                        maximum_loss: 50 * DOLLAR,
                        profit_target: None,
                        resume_next_day: false,
                    }),
                },
                GO,
            )
            .unwrap();
        start.scenario_revision = OBSERVED_REVISION.into();
        start.markets.clear();
        start.settlement_manifest.clear();
        let reply = engine.paper_start(start).unwrap();
        let run = reply.context.unwrap().run_id;
        let mut driver = Driver::new(
            engine.clone(),
            reply.context.unwrap(),
            vec![],
            reply.summary.clone(),
            no_scenario(),
        );
        let mut observed = Observed::new(&engine, &reply.summary).unwrap();
        let stop = AtomicBool::new(false);
        let mut step = |frame: Frame, at: i64| {
            observed.step(&mut driver, &frame, GO + at, &stop).unwrap();
            observed.wanted.clone()
        };
        step(frame(0, 1, ("35", "100"), ("70", "100")), 0);
        step(frame(1500, 1, ("35", "100"), ("70", "100")), 1500);
        assert!(engine.paper_history(Some(run), None).unwrap().markets[0].participated);
        // Heard 10.5 s ago: the qualifying NO 25 quote is stale and buys nothing.
        step(frame(51000, 1, ("80", "100"), ("25", "4")), 61500);
        assert_eq!(bought(&engine, run).1, "0");
        // Fresh: four contracts are shown at 25, so the IOC fills four.
        step(frame(62000, 1, ("80", "100"), ("25", "4")), 62000);
        assert_eq!(bought(&engine, run), ("4".into(), "1".into()));
        // A deeper-book change (new identity, same ask and quantity) is not an observation.
        step(frame(63000, 1, ("80", "100"), ("25", "4")), 63000);
        assert_eq!(bought(&engine, run).1, "1");
        // A gap reconnects; the restated quote is not newer evidence and cannot buy.
        step(frame(64000, 2, ("80", "100"), ("25", "6")), 64000);
        assert_eq!(bought(&engine, run).1, "1");
        // A quantity change at the same ask is a new observation: the remainder fills.
        step(frame(65000, 2, ("80", "100"), ("25", "8")), 65000);
        assert_eq!(bought(&engine, run), ("10".into(), "2".into()));
        // A replaced schedule for the market blocks it; the restated quote buys nothing.
        let mut replaced = frame(66000, 2, ("80", "100"), ("20", "50"));
        replaced.markets[0].open_utc += 1000;
        step(replaced, 66000);
        assert_eq!(bought(&engine, run).1, "2");
        // After close the holding waits for its result, then settles from it once.
        let wanted = step(frame(902000, 2, ("50", "1"), ("50", "1")), 902000);
        assert!(engine.paper_summary(run).unwrap().pending_holdings);
        assert_eq!(wanted, vec!["KXBTC15M-M".to_string()]);
        let mut done = frame(903000, 2, ("50", "1"), ("50", "1"));
        done.results = vec![("KXBTC15M-M".into(), strategy::Side::No)];
        step(done, 903000);
        let summary = engine.paper_summary(run).unwrap();
        assert!(!summary.pending_holdings);
        assert_ne!(summary.control_state, "stopped");
    }

    #[test]
    fn kraken_never_supplies_coverage() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let reply = engine
            .paper_start({
                let mut start = Scenario::parse(SCENARIO)
                    .unwrap()
                    .start(
                        "00000000-0000-4000-8000-00000000000a".into(),
                        learning(&engine),
                        Settings {
                            quantity: 1,
                            minimum_price: price("0"),
                            maximum_price: price("100"),
                            starting_balance: DOLLAR,
                            limits: None,
                        },
                        GO,
                    )
                    .unwrap();
                start.scenario_revision = OBSERVED_REVISION.into();
                start
            })
            .unwrap();
        let mut observed = Observed::new(&engine, &reply.summary).unwrap();
        observed.span = [Some(0); 3];
        let update = |id| source::BindingUpdate {
            binding: strategy::BindingDescriptor {
                binding_id: id,
                input_id: "x".into(),
                scope: strategy::BindingScope::Underlying,
            },
            unit: strategy::RuleUnit::UsdPerBtc,
            value: None,
            valid_until_ms: Some(1),
        };
        assert!(
            observed
                .facts(source::Stream::Kraken, &[update(1)], 5000)
                .is_empty()
        );
        assert_eq!(
            observed
                .facts(source::Stream::Coinbase, &[update(1)], 5000)
                .len(),
            1
        );
    }

    #[test]
    fn observed_go_names_the_missing_source() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = learning(&engine);
        let go = |state: &mut NativePaper| {
            dispatch(engine.clone(), state, decode_request(&json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000b","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}})).unwrap())
        };
        assert_eq!(
            go(&mut NativePaper::default()).unwrap_err().code,
            "kalshi_disconnected"
        );
        let mut state = NativePaper {
            observe: Some(Arc::new(|_: &[String]| Some(Frame::default()))),
            ..NativePaper::default()
        };
        assert_eq!(go(&mut state).unwrap_err().code, "kalshi_disconnected");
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
