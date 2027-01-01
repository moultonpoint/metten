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
const SCENARIO: &str = include_str!("../../../examples/paper-learning-scenario.json");

pub fn decode(value: &Value) -> Result<Request, Failure> {
    let request = decode_request(value)?;
    // Only `--paper-run` restarts continue a daily account; external callers never do.
    if matches!(
        request,
        Request::Start {
            continues: Some(_),
            ..
        }
    ) {
        return Err(Failure::new("invalid_request"));
    }
    bounded_response(value, 16384)?;
    Ok(request)
}
/// Reads the native source owner's latest published facts (`SourceView::paper_frame`): with the
/// markets whose final results are wanted, the driver's read of every change since its last; with
/// `None`, a peek that changes nothing. `None` when no sources are running.
pub type Wanted = (String, i64);
pub type Observe = Arc<dyn Fn(Option<&[Wanted]>) -> Option<Frame> + Send + Sync>;
#[derive(Default)]
pub struct NativePaper {
    stop: Arc<AtomicBool>,
    playback: Option<Playback>,
    manual: bool,
    manual_driver: Option<Driver>,
    pub observe: Option<Observe>,
    /// Where the next explicit check's page of unsettled holdings starts.
    check_cursor: Option<String>,
    /// When stopped runs were reopened to watch a holding's exits (`restart_allowed`).
    reopened: Vec<Instant>,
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
    /// What ended the playback of `run`, if an error did.
    fn playback_error(&self, run: &str) -> Option<&'static str> {
        (self.playback.as_ref())
            .filter(|p| p.run_id.to_string() == run)
            .and_then(|p| *p.error.lock().unwrap())
    }
    /// A restart or an engine error can leave a stopped run holding contracts in a market that is
    /// still open. When its strategy has exits, that run plays again until the market closes or
    /// they are sold, and never buys. `None` when there is nothing to watch, or not yet.
    fn reopen(&mut self, engine: &Arc<Engine>, run: &RunSummary) -> Result<Option<Reply>, Failure> {
        let rules = rules(engine, positive_id(&run.strategy_version_id)?)?;
        let mut recent = self.reopened.clone();
        if !run.pending_holdings
            || rules.exit_bid().is_none()
            || !restart_allowed(&mut recent, Instant::now())
        {
            return Ok(None);
        }
        // The feed may now read another series; that holding stays until its result.
        let Some(frame) = self
            .observe
            .as_ref()
            .and_then(|observe| observe(None))
            .filter(|frame| frame.series == rules.series())
        else {
            return Ok(None);
        };
        let go: i64 = run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?;
        let Ok(at) = u64::try_from(frame.read_utc - go) else {
            return Ok(None);
        };
        let id = positive_id(&run.run_id)?;
        let Ok(reply) = engine.paper_reopen(id, at) else {
            return Ok(None);
        };
        self.reopened = recent;
        self.playback = None;
        // With this frame as its Go, the first read that takes changes starts from current prices: one
        // queued while that read was deferred may be from before a gap (issue #180).
        self.begin(engine.clone(), &reply, None, Some(frame))?;
        eprintln!("paper run {id} reopened: watching its holding's exits until the market closes");
        Ok(Some(reply))
    }
    fn begin(
        &mut self,
        engine: Arc<Engine>,
        reply: &Reply,
        scenario: Option<Scenario>,
        go: Option<Frame>,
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
            None => {
                let observe = self
                    .observe
                    .clone()
                    .ok_or_else(|| Failure::new("sources_unavailable"))?;
                let observed = Observed::new(&engine, &reply.summary)?;
                // Listen before spawning: accepted changes must survive the first poll's delay.
                let first = observe(Some(&[]))
                    .unwrap_or_else(|| Frame::unavailable(observed.go_utc, Duration::ZERO));
                if let Some(reader) = &first.reader {
                    reader.reads(observed.reads());
                }
                Some((observe, observed, go, first))
            }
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
                    if let Some((observe, mut observed, go, first)) = observed {
                        if let Some(mut go) = go {
                            // Keep the schedule already verified at Go. Prices and their history
                            // initialize only when the listener actually reads them.
                            go.now_utc = observed.go_utc;
                            go.changes.clear();
                            go.confirmations.clear();
                            go.seeds.clear();
                            go.metadata.clear();
                            go.results.clear();
                            go.reader = None;
                            go.charge = None;
                            observed.step(&mut driver, go, &stopped)?;
                        }
                        observed.step(&mut driver, first, &stopped)?;
                        // The control clock keeps moving if the source owner stops publishing.
                        let mut anchor =
                            (observed.go_utc + driver.virtual_ms as i64, Instant::now());
                        let mut wake: Option<Arc<crate::providers::IntakeWake>> = None;
                        let mut silent = false;
                        while !stopped.load(Ordering::SeqCst)
                            && driver.summary.control_state != "stopped"
                        {
                            // Read as soon as a change arrives; the heartbeat moves the clock,
                            // rule deadlines and results when nothing does.
                            match &wake {
                                Some(wake) => wake.wait(HEARTBEAT),
                                None => thread::sleep(HEARTBEAT),
                            }
                            let frame = match observe(Some(&observed.wanted)) {
                                Some(frame) if !frame.deferred && frame.now_utc > anchor.0 => {
                                    anchor = (frame.now_utc, Instant::now());
                                    Some(frame)
                                }
                                Some(frame)
                                    if anchor.1.elapsed() < crate::providers::MAX_INTAKE_AGE =>
                                {
                                    Some(frame)
                                }
                                _ => None,
                            };
                            if frame.is_none() && !silent {
                                crate::providers::print_loss(
                                    observed.series.ticker,
                                    "strategy",
                                    format_args!("all streams, source owner silent"),
                                );
                            }
                            silent = frame.is_none();
                            let frame = frame.unwrap_or_else(|| {
                                Frame::unavailable(anchor.0, anchor.1.elapsed())
                            });
                            if frame.wake.is_some() {
                                wake = frame.wake.clone();
                            }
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

/// Shared paper-request seam used by both `ContainerSession` and parallel Strategy Arena runners:
/// admits resume generation, fences pause/stop immediately before taking the playback lock, and
/// dispatches through `NativePaper`.
pub fn route_request(
    engine: &Arc<Engine>,
    paper_state: &Mutex<NativePaper>,
    mut request: Request,
) -> Result<Value, Failure> {
    if matches!(&request, Request::Resume { .. }) {
        admit_resume(engine, &mut request);
    }
    if let Request::Pause { run_id } | Request::StopAfterMarket { run_id } = &request {
        engine.fence_paper_control(
            *run_id,
            if matches!(&request, Request::Pause { .. }) {
                Control::Pause
            } else {
                Control::StopAfterMarket
            },
        )?;
    }
    let mut owner = paper_state
        .lock()
        .map_err(|_| Failure::new("unconfirmed"))?;
    dispatch(engine.clone(), &mut owner, request)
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
            continues,
        } => {
            let mut utc = utc_now()?;
            let mut go = None;
            // A retried Go resolves to its committed run before anything is checked.
            let replay = engine
                .paper_latest()?
                .is_some_and(|run| run.start_uuid == start_uuid);
            let (mut start, scenario) = if observed {
                // Go is blocked with a specific reason when a required input lacks its own access
                // or recent accepted data; the execution book is always required. A peek: the
                // running run's changes stay with it.
                if !replay {
                    let frame = state
                        .observe
                        .as_ref()
                        .and_then(|observe| observe(None))
                        .unwrap_or_default();
                    let reqs = rules(&engine, version_id)?.source_requirements();
                    if let Some(code) = missing_go_source(&frame, &reqs) {
                        let code = match outage(&frame)? {
                            // A closure explains only Kalshi's missing prices.
                            Some(CLOSED) => {
                                let mut others = reqs;
                                others.retain(|r| r.source != strategy::Source::Kalshi);
                                missing_go_source(&frame, &others).unwrap_or(CLOSED)
                            }
                            outage => outage.unwrap_or(code),
                        };
                        return Err(Failure::new(code));
                    }
                    utc = frame.read_utc;
                    go = Some(frame);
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
                    continues: None,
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
            start.continues = continues;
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
            if let Err(error) = state.begin(engine.clone(), &reply, scenario, go) {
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
            // A stop that could not be saved is saved now, or its error ends this check at once.
            engine.paper_save_stop()?;
            let run = engine.paper_summary(run_id)?;
            // Its thread has ended, so a run that has not watches nothing: never wait for it.
            if !matches!(run.control_state.as_str(), "stopped" | "unresolved")
                && let Some(code) = state.playback_error(&run.run_id)
            {
                return Err(Failure::new(code));
            }
            if let Some(reply) = state.reopen(&engine, &run)? {
                return Ok(reply_value(reply));
            }
            // Ask for one page of closed holdings' results and wait a bounded time for the reads;
            // a result that has not arrived stays pending for a later check, which reads the next
            // page.
            let go: i64 = run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?;
            let deadline = Instant::now() + Duration::from_secs(8);
            let results = loop {
                let at = u64::try_from(utc_now()? - go).map_err(|_| Failure::new("range"))?;
                let pending =
                    engine.paper_unsettled(run_id, at as i64, state.check_cursor.as_deref())?;
                let wanted: Vec<_> = pending
                    .iter()
                    .map(|m| (m.0.clone(), go + m.2 as i64))
                    .collect();
                if pending.is_empty() {
                    state.check_cursor = None;
                    break Vec::new();
                }
                let Some(frame) = state
                    .observe
                    .as_ref()
                    .and_then(|observe| observe(Some(&wanted)))
                else {
                    return Err(Failure::new("kalshi_disconnected"));
                };
                // Results are read over HTTP: one already read settles even while Kalshi's live
                // stream is down; a later check looks again for the rest.
                let connected = frame.open[strategy::Source::Kalshi as usize];
                let results = settlements(&pending, &frame.results, at, go);
                if results.is_empty() && !connected {
                    let code = outage(&frame)?.unwrap_or("kalshi_disconnected");
                    return Err(Failure::new(code));
                }
                if results.len() == pending.len()
                    || !connected
                    || Instant::now() >= deadline
                    || state.stop.load(Ordering::SeqCst)
                {
                    if results.is_empty() && outage(&frame)? == Some(CLOSED) {
                        return Err(Failure::new(CLOSED));
                    }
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
            if let Some(playback) = state.playback.as_mut() {
                playback.join_if_finished();
            }
            let error = (run.as_ref()).and_then(|run| state.playback_error(&run.run_id));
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
    found: &[(String, strategy::Side, i64, i64)],
    at: u64,
    go_utc: i64,
) -> Vec<SettlementManifestEntry> {
    pending
        .iter()
        .filter_map(|(ticker, contract, close)| {
            let (_, side, _, _) = found.iter().find(|(t, _, provider_close, received)| {
                t == ticker
                    && provider_close.checked_sub(go_utc) == i64::try_from(*close).ok()
                    && *received <= go_utc.saturating_add(at as i64)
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

/// Kalshi cannot be reached, though its source keeps trying (issue #142), or is closed. A Kalshi
/// that answers but refuses, or sends what cannot be read, is neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outage {
    /// Nothing was refused on the last connection.
    Clean,
    /// Something was refused on the last connection, so it may be refused again.
    AfterRefusal,
    /// Kalshi answers and refuses nothing, but its list shows no open market: its weekly closure.
    Closed,
}
/// What a start or a settlement check answers in an outage: only a wait for this has no limit.
const OUTAGE: &str = "kalshi_unreachable";
const OUTAGE_AFTER_REFUSAL: &str = "kalshi_unreachable_after_refusal";
const CLOSED: &str = "kalshi_closed";
/// The answer for an outage `frame` reports, unless it is old: its source may have ended since.
fn outage(frame: &Frame) -> Result<Option<&'static str>, Failure> {
    let current = utc_now()?.abs_diff(frame.read_utc) < HEARD_MS.unsigned_abs();
    Ok(frame.outage.filter(|_| current).map(|outage| match outage {
        Outage::Clean => OUTAGE,
        Outage::AfterRefusal => OUTAGE_AFTER_REFUSAL,
        Outage::Closed => CLOSED,
    }))
}

/// Native facts in UTC ms, with a separate wall-UTC read stamp.
#[derive(Clone, Default)]
pub struct Frame {
    /// The one series every market, price and result here belongs to.
    pub series: &'static strategy::MarketSeries,
    /// Wall UTC when the read began; Go eligibility uses this command time.
    pub read_utc: i64,
    /// Evidence processed through this source-clock time, held behind pending receipts.
    pub now_utc: i64,
    /// A source publication handoff is in progress; no clock or continuity claim is made.
    pub deferred: bool,
    /// Access per `strategy::Source as usize`: connected, enabled and its stream not blocked.
    pub open: [bool; 4],
    /// Only the waits before a start and for a holding read this; it is not recorded.
    pub outage: Option<Outage>,
    /// Per `sources::Stream as usize`: the last frame proving that stream connected and in
    /// sequence (decision 7).
    pub heard_utc: [Option<i64>; 6],
    /// Continuity counters per stream: any change is a gap or loss. The source owner's own market
    /// rollover is not one.
    pub epochs: [u64; 6],
    /// Per stream: accepted changes were dropped, the reader stopped or the clock was rebased
    /// since the last read.
    pub lost: [bool; 6],
    pub markets: Vec<FrameMarket>,
    /// Accepted value events since the last read, oldest first: (receipt UTC ms, stream, values).
    /// An in-sequence book delta with unchanged best prices and sizes confirms the stream only.
    pub changes: Vec<(i64, usize, Vec<FrameValue>)>,
    /// Accepted stream confirmations, with their receipt on the worker clock.
    pub confirmations: Vec<(i64, usize)>,
    /// Metadata accepted at its receipt time, including reference changes.
    pub metadata: Vec<(i64, FrameMarket)>,
    /// Current values to initialize a new epoch, without an observation or earlier history.
    pub seeds: Vec<(i64, usize, Vec<FrameValue>)>,
    /// Final results: (market, winner, provider close UTC ms, accepted UTC ms).
    pub results: Vec<(String, strategy::Side, i64, i64)>,
    /// The result reader has tried every wanted market since that list last changed.
    pub rotated: bool,
    /// The memory reserved for `changes`, released when this read is dropped.
    pub charge: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    pub reader: Option<Arc<crate::providers::PaperReader>>,
    /// Wakes this reading thread when the source owner queues new changes.
    pub(crate) wake: Option<Arc<crate::providers::IntakeWake>>,
}
impl Frame {
    /// Clones frame data without transferring upstream memory-pool permits or reader ownership.
    pub fn clone_payload(&self) -> Self {
        Self {
            series: self.series,
            read_utc: self.read_utc,
            now_utc: self.now_utc,
            deferred: self.deferred,
            open: self.open,
            outage: self.outage,
            heard_utc: self.heard_utc,
            epochs: self.epochs,
            lost: self.lost,
            markets: self.markets.clone(),
            changes: self.changes.clone(),
            confirmations: self.confirmations.clone(),
            metadata: self.metadata.clone(),
            seeds: self.seeds.clone(),
            results: self.results.clone(),
            rotated: self.rotated,
            charge: None,
            reader: None,
            wake: None,
        }
    }
    /// Clones current state for a quiet heartbeat or Go peek without re-delivering edge events.
    pub fn clone_state_snapshot(&self) -> Self {
        Self {
            series: self.series,
            read_utc: self.read_utc,
            now_utc: self.now_utc,
            deferred: self.deferred,
            open: self.open,
            outage: self.outage,
            heard_utc: self.heard_utc,
            epochs: self.epochs,
            lost: [false; 6],
            markets: self.markets.clone(),
            changes: Vec::new(),
            confirmations: Vec::new(),
            metadata: Vec::new(),
            seeds: self.seeds.clone(),
            results: self.results.clone(),
            rotated: self.rotated,
            charge: None,
            reader: None,
            wake: None,
        }
    }
    fn unavailable(last_utc: i64, elapsed: Duration) -> Self {
        Self {
            now_utc: last_utc
                .saturating_add(i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)),
            lost: [true; 6],
            ..Self::default()
        }
    }
    /// Decision 7: the stream was heard within the last 10 seconds, and after `after_utc`.
    fn heard(&self, stream: usize, after_utc: i64) -> bool {
        self.heard_utc[stream]
            .is_some_and(|h| h > after_utc && h <= self.read_utc && self.read_utc - h < HEARD_MS)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameMarket {
    pub ticker: String,
    pub contract: String,
    pub open_utc: i64,
    pub verified: bool,
    /// Kalshi `floor_strike` (decision 9).
    pub opening: Option<strategy::Decimal>,
}
#[derive(Clone, Debug)]
pub struct FrameValue {
    pub source: strategy::Source,
    pub field: &'static str,
    pub side: Option<strategy::Side>,
    pub market: Option<Arc<str>>,
    /// Missing liquidity expires only this scoped field at its receipt time.
    pub value: Option<strategy::Decimal>,
    /// Contracts shown at a book price.
    pub quantity: Option<strategy::Decimal>,
    pub identity: Arc<str>,
}
/// Decision 7: a price is usable while its feed is connected, in sequence and was heard from
/// within the last 10 seconds.
const HEARD_MS: i64 = 10_000;
const WINDOW_MS: u64 = 900_000;
/// The longest an observed run waits between reads when no change arrives.
const HEARTBEAT: Duration = Duration::from_millis(250);
/// An opening read later than this was missed, and its market is not entered. Changes replay in
/// receipt order, so a read a few seconds late (the engine takes ~12 ms per change) still enters
/// exactly at the opening.
const LATE_OPENING_MS: u64 = 5000;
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
    identity: Arc<str>,
    /// When the value was initialized: coverage starts no earlier (the binding's recovery).
    since: u64,
    lease: u64,
    /// The book last sent for an ask, or for a bid that exits sell at; it renews with the price's
    /// lease.
    book: Option<Book>,
}

/// Translates the source owner's accepted changes, at their receipt times, into an observed run's
/// inputs. It retains admitted identities and sent values; SourceState decides usability, the engine
/// decides purchases.
struct Observed {
    go_utc: i64,
    series: &'static strategy::MarketSeries,
    requirements: Vec<strategy::SourceRequirement>,
    /// The input whose bids the strategy's exits sell at.
    exit_bid: Option<String>,
    /// Reopened to watch one holding: every market it lists is already open.
    resumed: bool,
    /// Rule window edges, ms after each market's open: evaluated there with no new evidence.
    deadlines: Vec<u64>,
    catalog: Vec<strategy::BindingDescriptor>,
    /// Index into `requirements` parallel to `catalog`, rebuilt whenever `catalog` changes.
    catalog_reqs: Vec<Option<usize>>,
    epoch_ms: u64,
    open: [bool; 3],
    /// The continuity counters last read; `None` before the first read.
    epochs: Option<[u64; 6]>,
    /// Loss remains pending while the evidence horizon is before Go or the accepted frontier.
    pending_loss: [bool; 6],
    /// Per stream: start of its continuously heard interval (run ms), and when it was last lost
    /// (UTC ms); only frames heard after a loss count again.
    span: [Option<u64>; 6],
    heard_utc: [Option<i64>; 6],
    /// Markets registered in the run's current source state: (ticker, open ms after Go, the
    /// first verified opening reference).
    markets: Vec<(String, u64, Option<strategy::Decimal>)>,
    verified: Vec<String>,
    metadata_state: Vec<FrameMarket>,
    blocked: Vec<(String, u64)>,
    sent: Vec<Sent>,
    number: u64,
    /// Each binding's last observation number, kept across a feed loss as the engine keeps it.
    observed: std::collections::HashMap<u32, u64>,
    settled: Vec<String>,
    /// The page of unsettled holdings whose results are wanted, and where the next page starts.
    wanted: Vec<Wanted>,
    cursor: Option<String>,
    reader: Option<Arc<crate::providers::PaperReader>>,
}
fn stream(r: &strategy::SourceRequirement) -> usize {
    crate::ledger::stream_for_requirement(r)
}

/// Checks Go eligibility against one observed `Frame` using the exact same rules for live observed
/// runs and deterministic frame replays. Returns the first missing source error code, if any.
pub(crate) fn missing_go_source(
    frame: &Frame,
    reqs: &[strategy::SourceRequirement],
) -> Option<&'static str> {
    for r in reqs {
        let code = match r.source {
            strategy::Source::Kalshi => "kalshi_disconnected",
            strategy::Source::Brti => "brti_disconnected",
            strategy::Source::Coinbase => "coinbase_disconnected",
            strategy::Source::Kraken => "kraken_disconnected",
        };
        // The opening reference arrives with each market's metadata, after Go.
        let data =
            r.instrument == "current_market"
                || (frame.heard(stream(r), i64::MIN)
                    && match r.side {
                        Some(strategy::SourceSide::Selected) => {
                            [strategy::Side::Yes, strategy::Side::No]
                                .into_iter()
                                .all(|side| {
                                    frame.seeds.iter().flat_map(|(_, _, values)| values).any(
                                        |value| {
                                            value.source == r.source
                                                && value.field == r.field
                                                && value.side == Some(side)
                                        },
                                    )
                                })
                        }
                        side => frame
                            .seeds
                            .iter()
                            .flat_map(|(_, _, values)| values)
                            .any(|value| {
                                value.source == r.source
                                    && value.field == r.field
                                    && value.side
                                        == match side {
                                            Some(strategy::SourceSide::Fixed(side)) => Some(side),
                                            _ => None,
                                        }
                            }),
                    });
        if !frame.open[r.source as usize] || !data {
            return Some(code);
        }
    }
    None
}

/// Synchronously replays recorded observed frames, one at a time, through the exact same `Observed`
/// and `Driver` machinery used by live observed paper runs, with zero wall-clock sleeps.
pub(crate) fn replay_observed_frames(
    engine: &Arc<Engine>,
    version_id: i64,
    settings: Settings,
    frames: impl IntoIterator<Item = Frame>,
) -> Result<(RunSummary, usize), Failure> {
    let rules = rules(engine, version_id)?;
    let reqs = rules.source_requirements();
    // One tape can hold several series; a strategy sees only its own.
    let mut frames = (frames.into_iter()).filter(|f| f.series == rules.series() && !f.deferred);
    let mut missing = "series_not_recorded";
    let go_frame = loop {
        let frame = frames.next().ok_or_else(|| Failure::new(missing))?;
        match missing_go_source(&frame, &reqs) {
            None => break frame,
            Some(code) => missing = code,
        }
    };

    let start = Start {
        start_uuid: "00000000-0000-4000-8000-000000000001".into(),
        strategy_version_id: version_id,
        auto_transition: false,
        settings,
        scenario_revision: OBSERVED_REVISION.into(),
        markets: Vec::new(),
        settlement_manifest: Vec::new(),
        go_utc_ms: go_frame.read_utc,
        continues: None,
    };
    let reply = engine.paper_start(start)?;
    let context = reply
        .context
        .ok_or_else(|| Failure::new("stopped_context"))?;
    let mut observed = Observed::new(engine, &reply.summary)?;
    let mut driver = Driver::new(
        engine.clone(),
        context,
        reply.bindings.clone(),
        reply.summary.clone(),
        Scenario::default(),
    );
    let stop = AtomicBool::new(false);

    let mut go = go_frame.clone_state_snapshot();
    go.now_utc = observed.go_utc;
    go.changes.clear();
    go.confirmations.clear();
    go.seeds.clear();
    go.metadata.clear();
    go.results.clear();
    go.reader = None;
    go.charge = None;
    observed.step(&mut driver, go, &stop)?;

    let first = go_frame.clone_state_snapshot();
    observed.step(&mut driver, first, &stop)?;

    let mut replayed = 1usize;
    while driver.summary.control_state != "stopped"
        && let Some(frame) = frames.next()
    {
        observed.step(&mut driver, frame, &stop)?;
        replayed += 1;
    }

    // If the run stopped early (e.g., daily loss limit or profit target) while a filled holding
    // was still open, settle any matching final results recorded later in the tape.
    if driver.summary.control_state == "stopped"
        && let Ok(run_id) = positive_id(&driver.summary.run_id)
    {
        for frame in frames.filter(|f| !f.results.is_empty()) {
            let Ok(pending) = engine.paper_unsettled(run_id, i64::MAX, None) else {
                break;
            };
            if pending.is_empty() {
                break;
            }
            let at = frame.now_utc.saturating_sub(observed.go_utc).max(0) as u64;
            let entries = settlements(&pending, &frame.results, at, observed.go_utc);
            if !entries.is_empty()
                && let Ok(updated) = engine.paper_check_settlement_with(run_id, entries)
            {
                driver.summary = updated.summary;
            }
        }
    }

    Ok((driver.summary, replayed))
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
    Confirm(usize),
    Metadata(usize),
    Change(usize),
    Seed(usize),
    Result(usize),
    Opening(String),
    Close,
    Advance,
}
impl Observed {
    fn new(engine: &Engine, run: &RunSummary) -> Result<Self, Failure> {
        let rules = rules(engine, positive_id(&run.strategy_version_id)?)?;
        let requirements = rules.source_requirements();
        let catalog = engine.paper_catalog(positive_id(&run.run_id)?)?;
        let catalog_reqs = Self::index_catalog(&catalog, &requirements);
        Ok(Self {
            go_utc: run.go_utc_ms.parse().map_err(|_| Failure::new("storage"))?,
            series: rules.series(),
            requirements,
            exit_bid: rules.exit_bid().map(str::to_owned),
            resumed: run.virtual_frontier_ms != "0",
            deadlines: rules.deadlines(),
            catalog,
            catalog_reqs,
            epoch_ms: 0,
            open: [false; 3],
            epochs: None,
            pending_loss: [false; 6],
            span: [None; 6],
            heard_utc: [None; 6],
            markets: Vec::new(),
            verified: Vec::new(),
            metadata_state: Vec::new(),
            blocked: Vec::new(),
            sent: Vec::new(),
            number: 0,
            observed: Default::default(),
            settled: Vec::new(),
            wanted: Vec::new(),
            cursor: None,
            reader: None,
        })
    }
    /// Rotation keeps verified identities, but values and history start from fresh initialization.
    fn reset_if_rotated(&mut self, driver: &Driver, stop: &AtomicBool) -> Result<(), Failure> {
        if driver.context.epoch_ms != self.epoch_ms {
            self.epoch_ms = driver.context.epoch_ms;
            self.open = [false; 3];
            self.span = [None; 6];
            self.heard_utc = [None; 6];
            self.metadata_state.clear();
            self.verified.clear();
            self.sent.clear();
            self.observed.clear();
            self.catalog = driver.catalog(stop)?;
            self.catalog_reqs = Self::index_catalog(&self.catalog, &self.requirements);
            self.markets.retain(|(ticker, ..)| {
                self.catalog
                    .iter()
                    .any(|binding| market_of(binding) == Some(ticker.as_str()))
            });
        }
        Ok(())
    }
    /// Decision 3 (issue #99): only a stream the run reads can cost it its provider. Every
    /// purchase reads the book, and every market's identity comes from metadata.
    fn reads(&self) -> [bool; 6] {
        std::array::from_fn(|s| {
            s == source::Stream::Book as usize
                || s == source::Stream::Metadata as usize
                || self.requirements.iter().any(|r| stream(r) == s)
        })
    }
    fn index_catalog(
        catalog: &[strategy::BindingDescriptor],
        requirements: &[strategy::SourceRequirement],
    ) -> Vec<Option<usize>> {
        catalog
            .iter()
            .map(|b| requirements.iter().position(|r| r.input_id == b.input_id))
            .collect()
    }
    fn requirement(&self, binding: u32) -> Option<&strategy::SourceRequirement> {
        let index = self.catalog.iter().position(|b| b.binding_id == binding)?;
        let req_index = (*self.catalog_reqs.get(index)?)?;
        self.requirements.get(req_index)
    }
    /// Closed markets are retired: nothing at or after their close names them again.
    fn retire(&mut self, at: u64) {
        let has_expired_market = self
            .markets
            .iter()
            .any(|(_, open, _)| open + WINDOW_MS <= at);
        let has_expired_blocked = self.blocked.iter().any(|(_, close)| *close <= at);
        if !has_expired_market
            && !has_expired_blocked
            && self.metadata_state.len() <= self.markets.len()
        {
            return;
        }
        self.markets.retain(|(_, open, _)| open + WINDOW_MS > at);
        let markets = &self.markets;
        self.verified
            .retain(|t| markets.iter().any(|(m, ..)| m == t));
        self.metadata_state
            .retain(|info| markets.iter().any(|(m, ..)| m == &info.ticker));
        self.blocked.retain(|(_, close)| *close > at);
        let catalog = &self.catalog;
        self.sent.retain(|x| {
            catalog.iter().any(|b| {
                b.binding_id == x.binding
                    && market_of(b).is_none_or(|id| markets.iter().any(|(m, ..)| m == id))
            })
        });
    }
    fn usable(&self, stream: usize, at: u64, frame: &Frame) -> bool {
        self.open[provider_of(stream)]
            && frame.open[access(stream)]
            && (stream == METADATA
                || self.heard_utc[stream].is_some_and(|heard| {
                    let utc = self.go_utc.saturating_add(at as i64);
                    heard <= utc && utc - heard < HEARD_MS
                }))
    }
    /// Coverage never spans a freshness gap, a reset or the initialization of a new binding.
    fn coverage(&self, at: u64, frame: &Frame) -> Vec<strategy::CoverageFact> {
        self.sent
            .iter()
            .filter_map(|value| {
                let from = self.span[value.stream]?.max(value.since);
                (value.stream != KRAKEN
                    && from < at
                    && at <= value.lease
                    && self.usable(value.stream, at, frame))
                .then_some(strategy::CoverageFact {
                    binding_id: value.binding,
                    start_ms: from,
                    end_ms: at,
                })
            })
            .collect()
    }
    #[allow(clippy::too_many_arguments)]
    fn update(
        &self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        stream: Option<usize>,
        updates: Vec<source::BindingUpdate>,
        books: Vec<Book>,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let coverage = if driver.virtual_ms < at {
            self.coverage(at, frame)
        } else {
            vec![]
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
        let event = source::SourceEvent::Update {
            stream: source::STREAMS[s],
            token: driver.context.tokens[s],
            updates,
            coverage,
        };
        if books.is_empty() {
            driver.event(at, event, stop)
        } else {
            let envelope = driver.envelope(at, event)?;
            driver.submit(at, Payload::SourceBook { envelope, books }, stop)
        }
    }
    fn metadata(
        &mut self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        m: &FrameMarket,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        let Ok(open) = u64::try_from(m.open_utc - self.go_utc) else {
            return Ok(());
        };
        if open + WINDOW_MS <= at || !self.open[0] {
            return Ok(());
        }
        let known = self
            .markets
            .iter()
            .find(|(ticker, ..)| ticker == &m.ticker)
            .cloned();
        let replaced = known.as_ref().is_some_and(|(_, old_open, reference)| {
            *old_open != open
                || reference
                    .zip(m.opening)
                    .is_some_and(|(old, new)| old != new)
                || self.catalog.iter().any(|binding| {
                    matches!(&binding.scope,
                    strategy::BindingScope::Contract { market_id, contract_id, .. }
                    if market_id == &m.ticker && contract_id != &m.contract)
                })
        });
        self.metadata_state.retain(|old| old.ticker != m.ticker);
        self.metadata_state.push(m.clone());
        if replaced && !self.blocked.iter().any(|(ticker, _)| ticker == &m.ticker) {
            let until = known.as_ref().map_or(open, |(_, old, _)| (*old).max(open)) + WINDOW_MS;
            self.blocked.push((m.ticker.clone(), until));
        }
        if (!m.verified || replaced) && self.verified.contains(&m.ticker) {
            driver.event(
                at,
                source::SourceEvent::Metadata {
                    token: driver.context.tokens[METADATA],
                    market_id: m.ticker.clone(),
                    verified: false,
                },
                stop,
            )?;
            // SourceState invalidates all market-scoped bindings on a metadata revocation.
            self.verified.clear();
            let catalog = &self.catalog;
            self.sent.retain(|value| {
                catalog
                    .iter()
                    .any(|b| b.binding_id == value.binding && market_of(b).is_none())
            });
            self.span[METADATA] = None;
        }
        if known.is_none() {
            if self.markets.len() == 2 {
                return Ok(());
            }
            driver.event(
                at,
                source::SourceEvent::RegisterMarket {
                    token: driver.context.tokens[METADATA],
                    descriptor: strategy::MarketDescriptor {
                        series_id: self.series.record_id.into(),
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
            self.markets.push((m.ticker.clone(), open, None));
            if at > open && !self.resumed {
                // Metadata first heard after an opening cannot authorize it: the journal row
                // stays `prepared`, so say why (issue #99).
                eprintln!(
                    "paper market {} not entered: open for {} s when it was listed",
                    m.ticker,
                    (at - open) / 1000
                );
            }
            if driver.context.epoch_ms != self.epoch_ms {
                return Ok(());
            }
            self.catalog = driver.catalog(stop)?;
            self.catalog_reqs = Self::index_catalog(&self.catalog, &self.requirements);
        }
        // Only metadata already accepted on this timeline can restore a healthy peer.
        for ready in self.metadata_state.clone() {
            if !ready.verified
                || self
                    .blocked
                    .iter()
                    .any(|(ticker, _)| ticker == &ready.ticker)
                || !self
                    .markets
                    .iter()
                    .any(|(ticker, ..)| ticker == &ready.ticker)
            {
                continue;
            }
            if !self.verified.contains(&ready.ticker) {
                driver.event(
                    at,
                    source::SourceEvent::Metadata {
                        token: driver.context.tokens[METADATA],
                        market_id: ready.ticker.clone(),
                        verified: true,
                    },
                    stop,
                )?;
                self.verified.push(ready.ticker.clone());
            }
            let Some(value) = ready.opening else { continue };
            if let Some(market) = self
                .markets
                .iter_mut()
                .find(|(ticker, ..)| ticker == &ready.ticker)
            {
                market.2.get_or_insert(value);
            }
            let close = u64::try_from(ready.open_utc - self.go_utc).unwrap_or(0) + WINDOW_MS;
            let updates: Vec<_> = self
                .catalog
                .iter()
                .filter(|b| {
                    market_of(b) == Some(ready.ticker.as_str())
                        && !self.sent.iter().any(|x| x.binding == b.binding_id)
                })
                .filter_map(|b| {
                    let requirement = self
                        .requirement(b.binding_id)
                        .filter(|r| r.field == "opening_reference")?;
                    Some(source::BindingUpdate {
                        binding: b.clone(),
                        unit: requirement.unit,
                        value: Some(source::ValueUpdate::Initialize(value)),
                        valid_until_ms: Some(close),
                    })
                })
                .collect();
            if updates.is_empty() {
                continue;
            }
            let sent: Vec<_> = updates.iter().map(|u| u.binding.binding_id).collect();
            self.update(driver, frame, at, Some(METADATA), updates, vec![], stop)?;
            self.span[METADATA].get_or_insert(at);
            for binding in sent {
                self.sent.push(Sent {
                    binding,
                    stream: METADATA,
                    value,
                    quantity: None,
                    identity: "".into(),
                    since: at,
                    lease: close,
                    book: None,
                });
            }
        }
        Ok(())
    }
    fn renew(
        &mut self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        for stream in 0..6 {
            if stream == METADATA || !self.usable(stream, at, frame) {
                continue;
            }
            let lease = u64::try_from(self.heard_utc[stream].unwrap() - self.go_utc + HEARD_MS)
                .unwrap_or(0);
            let mut updates = vec![];
            let mut books = vec![];
            for index in 0..self.sent.len() {
                let value = &self.sent[index];
                if value.stream != stream
                    || value.lease >= at + HEARD_MS as u64 / 2
                    || lease <= value.lease
                {
                    continue;
                }
                let (Some(binding), Some(unit)) = (
                    self.catalog
                        .iter()
                        .find(|b| b.binding_id == value.binding)
                        .cloned(),
                    self.requirement(value.binding).map(|r| r.unit),
                ) else {
                    continue;
                };
                let value = &mut self.sent[index];
                // Freshness can recover current data, but never certify the intervening hole.
                let expired = value.lease <= at;
                if expired {
                    value.since = at;
                    self.span[stream] = Some(at);
                }
                value.lease = lease;
                updates.push(source::BindingUpdate {
                    binding,
                    unit,
                    value: expired.then_some(source::ValueUpdate::Initialize(value.value)),
                    valid_until_ms: Some(lease),
                });
                if let Some(book) = &mut value.book {
                    if expired {
                        book.source_generation = 0;
                        book.value_transaction = 0;
                        book.observation_number = 0;
                        book.accepted_ms = at;
                    }
                    book.valid_until_ms = lease;
                    books.push(book.clone());
                }
            }
            if updates.is_empty() {
                continue;
            }
            self.update(driver, frame, at, Some(stream), updates, books, stop)?;
            for sent in self.sent.iter_mut().filter(|value| value.stream == stream) {
                if let Some(book) = &mut sent.book
                    && book.source_generation == 0
                {
                    book.source_generation = driver.context.generation;
                    book.value_transaction = driver.context.last_value_transaction;
                }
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
        if let Some(reader) = frame.reader.clone() {
            reader.reads(self.reads());
            self.reader = Some(reader);
        }
        if frame.deferred {
            return Ok(());
        }
        for (pending, lost) in self.pending_loss.iter_mut().zip(frame.lost) {
            *pending |= lost;
        }
        let Ok(at) = u64::try_from(frame.now_utc - self.go_utc) else {
            return Ok(());
        };
        if at < driver.virtual_ms {
            self.epochs = Some([0; 6]);
            return Ok(());
        }
        frame.lost = std::mem::take(&mut self.pending_loss);
        self.reset_if_rotated(driver, stop)?;
        let run = driver.context.run_id;
        let last = driver.virtual_ms;
        // Kalshi revokes its market views (book, trades, metadata) just after each opening. Heard
        // in the read that crosses an opening, that revocation is reported one read later, so the
        // opening is still entered. It moves the three counters together. A loss moves the book's or
        // trades' further (see `not_a_notice`) and, like every other stream's, is reported at once,
        // because the prices from before it must not be used (issue #180).
        let reads = self.reads();
        let mut epochs = frame.epochs;
        if let Some(old) = self.epochs
            && self
                .markets
                .iter()
                .any(|(_, open, _)| last < *open && *open <= at)
        {
            let moved = |s: usize| epochs[s].wrapping_sub(old[s]);
            let market = crate::providers::MARKET_STREAMS.map(|s| s as usize);
            if market
                .iter()
                .all(|&s| !reads[s] || moved(s) == moved(METADATA))
            {
                for s in market {
                    epochs[s] = old[s];
                }
            }
        }
        let mut lost = [false; 3];
        for (p, (provider, connection, named)) in PROVIDERS.into_iter().enumerate() {
            let read = |s: &usize| provider_of(*s) == p && reads[*s];
            lost[p] = (self.open[p] && !frame.open[named as usize])
                || (0..6)
                    .filter(read)
                    .any(|s| frame.lost[s] || self.epochs.is_some_and(|old| old[s] != epochs[s]));
            if lost[p] {
                if self.open[p] {
                    // A lost stream was already logged by the source owner, with its reason.
                    if !(0..6).filter(read).any(|s| frame.lost[s]) {
                        if frame.open[named as usize] {
                            // Name the streams whose source-owner counter moved.
                            let moved = (0..6)
                                .filter(read)
                                .filter(|&s| self.epochs.is_some_and(|old| old[s] != epochs[s]))
                                .map(|s| format!("{:?}", source::STREAMS[s]))
                                .collect::<Vec<_>>();
                            crate::providers::print_loss(
                                self.series.ticker,
                                "strategy",
                                format_args!("{provider:?} {} stream restarted", moved.join("+")),
                            );
                        } else {
                            crate::providers::print_loss(
                                self.series.ticker,
                                "strategy",
                                format_args!("{provider:?} disconnected: no reason recorded"),
                            );
                        }
                    }
                    driver.event(
                        last,
                        source::SourceEvent::Connection {
                            provider,
                            token: driver.context.tokens[connection as usize],
                            state: source::Connection::Disconnected,
                        },
                        stop,
                    )?;
                }
                self.open[p] = false;
                for s in (0..6).filter(|&s| provider_of(s) == p) {
                    self.heard_utc[s] = None;
                    self.span[s] = None;
                }
                self.sent.retain(|value| provider_of(value.stream) != p);
                if p == 0 {
                    self.verified.clear();
                }
            }
            if !self.open[p] && frame.open[named as usize] {
                driver.event(
                    last,
                    source::SourceEvent::Connection {
                        provider,
                        token: driver.context.tokens[connection as usize],
                        state: source::Connection::Open,
                    },
                    stop,
                )?;
                self.open[p] = true;
            }
        }
        self.epochs = Some(epochs);
        let changes = std::mem::take(&mut frame.changes);
        let mut metadata = std::mem::take(&mut frame.metadata);
        // A newly listening or rotated evaluator starts from current metadata at the horizon.
        for market in &frame.markets {
            if lost[0]
                || !self.metadata_state.contains(market)
                || !self.verified.contains(&market.ticker)
                || !self
                    .markets
                    .iter()
                    .any(|(ticker, ..)| ticker == &market.ticker)
            {
                metadata.push((frame.now_utc, market.clone()));
            }
        }
        let has_due_results = frame
            .results
            .iter()
            .any(|(_, _, _, utc)| *utc <= frame.now_utc);
        let pending = if has_due_results {
            driver
                .engine
                .paper_unsettled(run, at as i64, self.cursor.as_deref())?
        } else {
            Vec::new()
        };
        let relative = |utc: i64| {
            u64::try_from(utc - self.go_utc)
                .unwrap_or(0)
                .clamp(last, at)
        };
        let mut due = Vec::with_capacity(
            frame.confirmations.len() + metadata.len() + changes.len() + frame.seeds.len() + 2,
        );
        for (index, (utc, _)) in frame.confirmations.iter().enumerate() {
            due.push((relative(*utc), 0, Due::Confirm(index)));
        }
        for (index, (utc, _)) in metadata.iter().enumerate() {
            due.push((relative(*utc), 1, Due::Metadata(index)));
        }
        for (index, (utc, _, _)) in changes.iter().enumerate() {
            due.push((relative(*utc), 2, Due::Change(index)));
        }
        for (index, (utc, _, _)) in frame.seeds.iter().enumerate() {
            due.push((relative(*utc), 3, Due::Seed(index)));
        }
        for (index, (_, _, _, utc)) in frame.results.iter().enumerate() {
            if *utc <= frame.now_utc {
                due.push((relative(*utc), 4, Due::Result(index)));
            }
        }
        for (ticker, open, _) in &self.markets {
            if last < *open && *open <= at && at - *open <= LATE_OPENING_MS {
                due.push((*open, 5, Due::Opening(ticker.clone())));
            }
            for deadline in self.deadlines.iter().map(|d| *open + d) {
                if last < deadline && deadline <= at {
                    due.push((deadline, 6, Due::Advance));
                }
            }
            if last < *open + WINDOW_MS && *open + WINDOW_MS <= at {
                due.push((*open + WINDOW_MS, 6, Due::Close));
            }
        }
        if !metadata.is_empty() {
            let mut extra_markets: Vec<(&str, u64)> = Vec::new();
            for (_, market) in &metadata {
                if let Ok(open) = u64::try_from(market.open_utc - self.go_utc)
                    && !self
                        .markets
                        .iter()
                        .any(|(ticker, ..)| ticker == &market.ticker)
                    && !extra_markets
                        .iter()
                        .any(|(ticker, _)| *ticker == market.ticker.as_str())
                {
                    extra_markets.push((market.ticker.as_str(), open));
                }
            }
            for (ticker, open) in extra_markets {
                if last < open && open <= at && at - open <= LATE_OPENING_MS {
                    due.push((open, 5, Due::Opening(ticker.to_owned())));
                }
                for deadline in self.deadlines.iter().map(|d| open + d) {
                    if last < deadline && deadline <= at {
                        due.push((deadline, 6, Due::Advance));
                    }
                }
                if last < open + WINDOW_MS && open + WINDOW_MS <= at {
                    due.push((open + WINDOW_MS, 6, Due::Close));
                }
            }
        }
        due.push((at, 6, Due::Advance));
        due.sort_by_key(|(time, rank, _)| (*time, *rank));
        for (time, _, item) in due {
            // Keep outgoing values until their covered interval has actually been evaluated.
            self.retire(driver.virtual_ms);
            match item {
                Due::Confirm(index) => {
                    let (heard, stream) = frame.confirmations[index];
                    if self.heard_utc[stream].is_none_or(|old| old < heard) {
                        if self.heard_utc[stream].is_none_or(|old| heard - old >= HEARD_MS) {
                            self.span[stream] = None;
                        }
                        self.heard_utc[stream] = Some(heard);
                    }
                }
                Due::Metadata(index) => {
                    if !lost[0] || metadata[index].0 == frame.now_utc {
                        self.metadata(driver, &frame, time, &metadata[index].1, stop)?;
                    }
                }
                Due::Change(index) => {
                    let (_, stream, values) = &changes[index];
                    if !lost[provider_of(*stream)] {
                        self.change(driver, &frame, time, *stream, values, false, stop)?;
                    }
                }
                Due::Seed(index) => {
                    let (_, stream, values) = &frame.seeds[index];
                    self.change(driver, &frame, time, *stream, values, true, stop)?;
                }
                Due::Result(index) => {
                    // Settle after earlier covered decisions, before any later opening.
                    self.renew(driver, &frame, time, stop)?;
                    self.update(driver, &frame, time, None, vec![], vec![], stop)?;
                    if driver.virtual_ms < time {
                        driver.submit(time, Payload::Advance, stop)?;
                    }
                    for entry in settlements(
                        &pending,
                        std::slice::from_ref(&frame.results[index]),
                        time,
                        self.go_utc,
                    ) {
                        if !self.settled.contains(&entry.source_market_id) {
                            self.settled.push(entry.source_market_id.clone());
                            driver.submit(time, Payload::Settlement(entry), stop)?;
                        }
                    }
                }
                Due::Opening(ticker) => {
                    self.renew(driver, &frame, time, stop)?;
                    self.update(driver, &frame, time, None, vec![], vec![], stop)?;
                    if driver.summary.control_state != "stopped" && self.verified.contains(&ticker)
                    {
                        driver.event(
                            time,
                            source::SourceEvent::Boundary { market_id: ticker },
                            stop,
                        )?;
                    }
                }
                Due::Close | Due::Advance => {
                    self.renew(driver, &frame, time, stop)?;
                    self.update(driver, &frame, time, None, vec![], vec![], stop)?;
                    if matches!(item, Due::Close) || driver.virtual_ms < time {
                        driver.submit(time, Payload::Advance, stop)?;
                    }
                }
            }
            if driver.context.epoch_ms != self.epoch_ms {
                return Ok(());
            }
            if driver.summary.control_state == "stopped" {
                break;
            }
        }
        if frame.rotated && !self.wanted.is_empty() {
            self.cursor = self.wanted.get(63).map(|m| m.0.clone());
        }
        if driver.summary.pending_holdings || !self.wanted.is_empty() {
            let pending = driver
                .engine
                .paper_unsettled(run, at as i64, self.cursor.as_deref())?;
            self.wanted = pending
                .iter()
                .map(|m| (m.0.clone(), self.go_utc + m.2 as i64))
                .collect();
            self.settled
                .retain(|ticker| self.wanted.iter().any(|m| &m.0 == ticker));
        } else {
            self.settled.clear();
        }
        Ok(())
    }
    /// Apply an observed price and its execution quantity together; snapshots only initialize.
    #[allow(clippy::too_many_arguments)]
    fn change(
        &mut self,
        driver: &mut Driver,
        frame: &Frame,
        at: u64,
        stream: usize,
        values: &[FrameValue],
        seed: bool,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        if !self.usable(stream, at, frame) {
            return Ok(());
        }
        let lease =
            u64::try_from(self.heard_utc[stream].unwrap() - self.go_utc + HEARD_MS).unwrap_or(0);
        let mut updates = vec![];
        let mut entries = vec![];
        let mut books = vec![];
        let mut expired = vec![];
        for value in values {
            if value
                .market
                .as_deref()
                .is_some_and(|m| !self.verified.iter().any(|v| v == m))
            {
                continue;
            }
            for (binding, req_index) in self.catalog.iter().zip(self.catalog_reqs.iter()) {
                let Some(requirement) = req_index.and_then(|i| self.requirements.get(i)) else {
                    continue;
                };
                let scoped = match &binding.scope {
                    strategy::BindingScope::Underlying => value.market.is_none(),
                    strategy::BindingScope::Contract {
                        market_id, side, ..
                    } => value.market.as_deref() == Some(market_id) && value.side == Some(*side),
                    strategy::BindingScope::Market { .. } => false,
                };
                if requirement.source != value.source || requirement.field != value.field || !scoped
                {
                    continue;
                }
                let previous = self.sent.iter().find(|x| x.binding == binding.binding_id);
                if seed && previous.is_some() {
                    continue;
                }
                let Some(price) = value.value else {
                    if previous.is_some() {
                        updates.push(source::BindingUpdate {
                            binding: binding.clone(),
                            unit: requirement.unit,
                            value: None,
                            valid_until_ms: Some(at),
                        });
                        expired.push(binding.binding_id);
                    }
                    continue;
                };
                let same = previous.is_some_and(|old| {
                    if matches!(value.field, "bid" | "buyable_ask") {
                        (old.value, old.quantity) == (price, value.quantity)
                    } else {
                        old.identity == value.identity
                    }
                });
                // A quote the source delivered (not a seed or a cached value) keeps the binding's
                // last observation number, so it stays buyable after a loss.
                let observed = (!seed)
                    .then(|| self.observed.get(&binding.binding_id).copied())
                    .flatten()
                    .unwrap_or(0);
                let current = previous.is_some_and(|old| old.lease > at);
                // The same price, still current, but held only as a seeded or cached book.
                let resent = same
                    && current
                    && observed > 0
                    && previous.is_some_and(|old| {
                        old.book
                            .as_ref()
                            .is_some_and(|book| book.observation_number != observed)
                    });
                if same && current && !resent {
                    continue;
                }
                let initialize = seed || resent || !current;
                let (update, number) = if initialize {
                    (source::ValueUpdate::Initialize(price), observed)
                } else {
                    self.number = self
                        .number
                        .checked_add(1)
                        .ok_or_else(|| Failure::new("resource_limit"))?;
                    self.observed.insert(binding.binding_id, self.number);
                    (
                        source::ValueUpdate::Observation {
                            number: self.number,
                            value: price,
                        },
                        self.number,
                    )
                };
                updates.push(source::BindingUpdate {
                    binding: binding.clone(),
                    unit: requirement.unit,
                    value: Some(update),
                    valid_until_ms: Some(lease),
                });
                let book = if value.field == "buyable_ask"
                    || self.exit_bid.as_ref() == Some(&requirement.input_id)
                {
                    if let (
                        Some(side),
                        Some(market),
                        Some(quantity),
                        strategy::BindingScope::Contract { contract_id, .. },
                    ) = (value.side, &value.market, value.quantity, &binding.scope)
                    {
                        Some(Book {
                            source_market_id: market.to_string(),
                            source_contract_id: contract_id.clone(),
                            side,
                            binding_id: binding.binding_id,
                            source_generation: 0,
                            value_transaction: 0,
                            observation_number: number,
                            ask: price,
                            available_millionths: u64::try_from(quantity.millionths()).unwrap_or(0),
                            accepted_ms: at,
                            valid_until_ms: lease,
                        })
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(book) = &book {
                    books.push(book.clone());
                }
                entries.push(Sent {
                    binding: binding.binding_id,
                    stream,
                    value: price,
                    quantity: value.quantity,
                    identity: value.identity.clone(),
                    since: if initialize && !resent {
                        at
                    } else {
                        previous.unwrap().since
                    },
                    lease,
                    book,
                });
            }
        }
        if updates.is_empty() {
            return self.update(driver, frame, at, None, vec![], vec![], stop);
        }
        self.update(driver, frame, at, Some(stream), updates, books, stop)?;
        if !expired.is_empty() {
            self.sent.retain(|old| !expired.contains(&old.binding));
        }
        self.span[stream].get_or_insert(at);
        for mut entry in entries {
            if let Some(book) = &mut entry.book {
                book.source_generation = driver.context.generation;
                book.value_transaction = driver.context.last_value_transaction;
            }
            self.sent.retain(|old| old.binding != entry.binding);
            self.sent.push(entry);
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
            ordinal: summary.completed_ordinal.parse().unwrap_or(0),
            virtual_ms: summary.virtual_frontier_ms.parse().unwrap_or(0),
            summary,
            scenario,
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
        if !crate::bench::decided(&input) {
            self.log.push(input);
        }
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
    fn envelope(&self, at: u64, event: source::SourceEvent) -> Result<source::Envelope, Failure> {
        Ok(source::Envelope {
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
        })
    }
    fn event(
        &mut self,
        at: u64,
        event: source::SourceEvent,
        stop: &AtomicBool,
    ) -> Result<(), Failure> {
        self.submit(at, Payload::Source(self.envelope(at, event)?), stop)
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

/// Runs the controlled synthetic paper check in an empty owned directory without stdin wiring.
pub fn run_controlled_check(path: &std::path::Path) -> Result<Value, Failure> {
    check(path, &mut || Ok(()))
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

/// Touching this file in the workspace stops a `--paper-run` after the current market.
pub const STOP_FILE: &str = "stop-after-market";
/// There while a bot is at work in the workspace, so a start can tell who came before it. Only the
/// command's end without an error removes it: next to the stop file it means that a stop was asked
/// for and never finished, so Docker, not a person, may have started this one.
const WORKING_FILE: &str = "not-finished";
const RUN_POLL: Duration = Duration::from_millis(250);

/// Whether this start follows a stop that never finished (true), and so may start no run. If not,
/// a person started it: the old stop file goes.
pub(crate) fn begin(workspace: &std::path::Path) -> Result<bool, String> {
    // Only a file known to be absent counts as absent: when in doubt the stop holds.
    let there = |name| workspace.join(name).try_exists().unwrap_or(true);
    if there(STOP_FILE) && there(WORKING_FILE) {
        eprintln!(
            "STOPPED: a stop was asked for and the bot ended before finishing it (an error, a crash or a kill), so this start buys nothing and starts no run. It settles what is left and ends. To trade again, start Metten once more after that"
        );
        return Ok(true);
    }
    // In this order: a kill in between must not leave both.
    remove_stop(workspace)?;
    crate::backup::write_synced(&workspace.join(WORKING_FILE), b"")?;
    crate::backup::sync_dir(workspace)?;
    Ok(false)
}
pub(crate) fn remove_stop(workspace: &std::path::Path) -> Result<(), String> {
    let stop = workspace.join(STOP_FILE);
    match std::fs::remove_file(&stop) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {e}", stop.display()))
        }
        _ => crate::backup::sync_dir(workspace),
    }
}
/// Leaves the stop file, as touching it does, so a stop asked for in another way outlives this
/// process too.
pub(crate) fn save_stop(workspace: &std::path::Path) {
    if let Err(e) = write_stop(workspace) {
        eprintln!("stopping, but a restart may undo it: {e}");
    }
}
fn write_stop(workspace: &std::path::Path) -> Result<(), String> {
    crate::backup::write_synced(&workspace.join(STOP_FILE), b"")
        .and_then(|()| crate::backup::sync_dir(workspace))
}
/// How long a program that was asked to stop keeps trying to save that before it ends. Docker
/// gives the whole stop 21 minutes (`stop_grace_period`).
pub(crate) const KEEP_STOP_LIMIT: Duration = Duration::from_secs(5);
/// The last act on a stop that was asked for, before the program may end with an error and Docker
/// start it again: saves the stop file once more, trying for `limit` (issue #226).
pub(crate) fn keep_stop(workspace: &std::path::Path, limit: Duration) -> Result<(), String> {
    let until = Instant::now() + limit;
    while let Err(e) = write_stop(workspace) {
        if Instant::now() >= until {
            return Err(format!(
                "STOP NOT SAVED, tried for {} seconds: a restart may undo this stop and trade again, and Docker restarts Metten after an error. If it comes back, stop it again: {e}",
                limit.as_secs()
            ));
        }
        std::thread::sleep(RUN_POLL);
    }
    Ok(())
}
/// The command's last act before it ends without an error: from here on the next start trades.
pub fn finished(workspace: &std::path::Path) -> Result<(), String> {
    let _lock = crate::arena::WorkspaceLock::acquire(workspace)?;
    let working = workspace.join(WORKING_FILE);
    match std::fs::remove_file(&working) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("cannot remove {}: {e}", working.display()))
        }
        _ => crate::backup::sync_dir(workspace),
    }
}
/// How long Go may keep naming the same disconnected source before `--paper-run` gives up. Time in
/// a Kalshi outage or closure does not count.
pub(crate) const LATE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 8 } else { 60 });
/// How long a stopped `--paper-run` asks for its last holdings' final results before printing.
const SETTLE_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 300 });
/// How long a holding left by the run before may take to settle before Go: its market may still
/// have a whole window to run when that run ended, then its result is published. A restart's Go
/// also waits this long for a source. Time in a Kalshi outage or closure does not count.
pub(crate) const GO_SETTLE_LIMIT: Duration =
    Duration::from_secs(if cfg!(test) { 15 } else { 1200 });
/// How often that wait connects Kalshi again while it is down.
const RECONNECT_EVERY: Duration = Duration::from_secs(30);
/// Decision 4 (issue #99): a run the engine stopped on an error starts again, at most this many
/// times within `RESTART_WINDOW`; the next error ends the command.
const RESTARTS: usize = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(3600);

/// Whether a run may restart at `now` after `restarts`; a restart it allows is recorded.
fn restart_allowed(restarts: &mut Vec<Instant>, now: Instant) -> bool {
    restarts.retain(|at| now.duration_since(*at) < RESTART_WINDOW);
    let allowed = restarts.len() < RESTARTS;
    if allowed {
        restarts.push(now);
    }
    allowed
}

/// `metten --paper-run <strategy.json> <settings.json>`; `None` when started otherwise.
pub fn run_args() -> Option<Result<[std::path::PathBuf; 2], &'static str>> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(std::ffi::OsStr::new("--paper-run")) {
        return None;
    }
    Some(match [args.next(), args.next(), args.next()] {
        [Some(strategy), Some(settings), None] => Ok([strategy.into(), settings.into()]),
        _ => Err("usage: metten --paper-run <strategy.json> <settings.json>"),
    })
}

/// A headless observed paper run: saves the strategy, connects each required source, then starts
/// an observed paper run, retrying while a feed is late or Kalshi cannot be reached. Touching
/// `stop-after-market` in the workspace (or sending SIGTERM/SIGINT via `paper_run_with_stop`) stops cleanly after the
/// current market and returns the engine's summary and history.
pub fn paper_run(
    workspace: &std::path::Path,
    engine: &Result<Arc<Engine>, String>,
    files: &[std::path::PathBuf; 2],
    connect: &mut dyn FnMut(
        &'static strategy::MarketSeries,
        strategy::Source,
    ) -> Result<(), String>,
    refused: &dyn Fn() -> Option<String>,
    paper: &mut dyn FnMut(Request) -> Result<Value, Failure>,
) -> Result<Value, String> {
    let signal = AtomicBool::new(false);
    paper_run_with_stop(workspace, engine, files, &signal, connect, refused, paper)
}

/// Same as `paper_run`, additionally honoring an external shutdown signal (such as SIGTERM/SIGINT
/// from `docker stop`) as a clean stop-after-market request.
pub fn paper_run_with_stop(
    workspace: &std::path::Path,
    engine: &Result<Arc<Engine>, String>,
    files: &[std::path::PathBuf; 2],
    stop_signal: &AtomicBool,
    connect: &mut dyn FnMut(
        &'static strategy::MarketSeries,
        strategy::Source,
    ) -> Result<(), String>,
    refused: &dyn Fn() -> Option<String>,
    paper: &mut dyn FnMut(Request) -> Result<Value, Failure>,
) -> Result<Value, String> {
    let finishing = begin(workspace)?;
    if stop_signal.load(Ordering::SeqCst) {
        // It came before the old stop file went.
        save_stop(workspace);
    }
    let result = run_or_finish(
        workspace,
        engine,
        files,
        stop_signal,
        finishing,
        connect,
        refused,
        paper,
    );
    if result.is_err()
        && stop_signal.load(Ordering::SeqCst)
        && let Err(e) = keep_stop(workspace, KEEP_STOP_LIMIT)
    {
        eprintln!("{e}");
    }
    result
}

/// `paper_run_with_stop` after `begin`. `finishing` a stop, it settles the last run's holding and
/// starts no run.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_or_finish(
    workspace: &std::path::Path,
    engine: &Result<Arc<Engine>, String>,
    [strategy, settings]: &[std::path::PathBuf; 2],
    stop_signal: &AtomicBool,
    finishing: bool,
    connect: &mut dyn FnMut(
        &'static strategy::MarketSeries,
        strategy::Source,
    ) -> Result<(), String>,
    refused: &dyn Fn() -> Option<String>,
    paper: &mut dyn FnMut(Request) -> Result<Value, Failure>,
) -> Result<Value, String> {
    let engine = engine
        .as_ref()
        .map_err(|e| format!("workspace unavailable: {e}"))?;
    let stop = workspace.join(STOP_FILE);
    let text =
        std::fs::read_to_string(strategy).map_err(|e| format!("strategy file unreadable: {e}"))?;
    let mut settings: Value = std::fs::read(settings)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or("settings file is not readable JSON")?;
    // The window's Go request, so settings pass its validation unchanged; each run has its own id.
    // A restart names the run it continues, whose daily account the new run keeps.
    let go = |settings: &Value, continues: &Value, version: i64| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "clock unavailable")?
            .as_nanos();
        let h = format!("{nanos:032x}");
        let uuid = format!(
            "{}-{}-{}-{}-{}",
            &h[..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..]
        );
        let mut request = json!({"operation":"start","origin":"observed","start_uuid":uuid,"version_id":version.to_string(),"settings":settings});
        if !continues.is_null() {
            request["continues_run_id"] = continues.clone();
        }
        decode_request(&request).map_err(|e| format!("settings file rejected: {}", e.code))
    };
    go(&settings, &Value::Null, 1)?;
    let save = metten_engine::StrategyRequest::Save {
        json: text.clone(),
        reviewed_json: text,
    };
    let version = match engine.strategies(save) {
        Ok(metten_engine::StrategyResponse::Saved { version }) => {
            positive_id(&version.id).map_err(|e| e.code)?
        }
        Ok(metten_engine::StrategyResponse::RuleErrors { errors, .. }) => {
            let first = errors.first().map_or("", |e| e.message);
            let path = errors.first().map_or("", |e| e.path.as_str());
            return Err(format!("strategy file rejected: {path}: {first}"));
        }
        Ok(_) => return Err("strategy file rejected".into()),
        Err(e) => return Err(format!("strategy file rejected: {}", e.message)),
    };
    let rules = rules(engine, version).map_err(|e| e.code)?;
    let series = rules.series();
    if let Some(reason) = series.run_refusal() {
        return Err(format!("paper run not started: {reason}"));
    }
    let connect = &mut |source| connect(series, source);
    let (sources, _) = crate::ledger::streams_for_strategy(&rules);
    for source in sources {
        connect(source)?;
    }
    let stop_requested = || stop.exists() || stop_signal.load(Ordering::SeqCst);
    let not_started = |e: Failure| format!("paper run not started: {}", e.code);
    // Every run this command started, oldest first; the last one is the summary.
    let mut reports: Vec<Value> = Vec::new();
    let mut restarts: Vec<Instant> = Vec::new();
    loop {
        // The run's report, why it is not a clean finish, and whether the engine stopped it; none
        // when the stop file or termination signal ends the wait before its run starts.
        let mut run = || -> Result<Option<(Value, Option<String>, bool)>, String> {
            // A holding the last run's wait left pending blocks every new start: settle it first.
            let mut latest = json!(engine.paper_latest().map_err(not_started)?);
            if latest["control_state"] == "stopped" && latest["pending_holdings"] == true {
                let id = positive_id(latest["run_id"].as_str().unwrap_or_default())
                    .map_err(not_started)?;
                let waited = settle(
                    id,
                    &mut latest,
                    GO_SETTLE_LIMIT,
                    (!finishing).then_some(stop.as_path()),
                    Some(stop_signal),
                    connect,
                    paper,
                )
                .map_err(not_started)?;
                if let Some(why) = waited.filter(|_| finishing || stop_requested()) {
                    eprintln!(
                        "paper run {id}'s holding is left open ({why}); the next start settles it"
                    );
                    return Ok(None);
                }
                if let Some(why) = waited {
                    return Err(format!(
                        "paper run not started: run {id}'s holding is still pending after {} minutes: {why}",
                        GO_SETTLE_LIMIT.as_secs() / 60
                    ));
                }
                eprintln!("paper run {id}'s holding settled");
            }
            if finishing {
                return Ok(None);
            }
            // A restarted run carries on with the money the run before it ended with.
            // shortcut: a balance of 0 or $1M and more fails as "settings file rejected", give it
            // its own reason if a run ever ends there.
            let restarted = !reports.is_empty();
            if restarted {
                let cash: i64 = latest["cash"]
                    .as_str()
                    .and_then(|c| c.parse().ok())
                    .ok_or("paper run not started: the last run's balance is unreadable")?;
                settings["starting_balance"] =
                    format!("{}.{:08}", cash / DOLLAR, cash % DOLLAR).into();
            }
            let continues = if restarted {
                latest["run_id"].clone()
            } else {
                Value::Null
            };
            let go = go(&settings, &continues, version)?;
            // The feed loss that stopped a run may outlast a first Go's wait: a restart waits as
            // long as a settle and connects the source again, as the window's Connect does.
            let late = if restarted {
                GO_SETTLE_LIMIT
            } else {
                LATE_LIMIT
            };
            let mut reconnected: Option<Instant> = None;
            let mut waiting = ("", Instant::now());
            let mut shown = "";
            let run_id = loop {
                let pass = Instant::now();
                // Before a refusal: after an error Docker starts the command again, and that start
                // deletes the stop file.
                if stop_requested() {
                    return Ok(None);
                }
                if let Some(reason) = refused() {
                    return Err(reason);
                }
                match paper(go.clone()) {
                    Ok(reply) => {
                        break positive_id(reply["run"]["run_id"].as_str().unwrap_or_default())
                            .map_err(|e| e.code)?;
                    }
                    // `busy`: the run before is still finishing its last input.
                    Err(e)
                        if e.code.ends_with("_disconnected")
                            || matches!(
                                e.code,
                                "busy" | OUTAGE | OUTAGE_AFTER_REFUSAL | CLOSED
                            ) =>
                    {
                        let (name, source) = match e.code {
                            "kalshi_disconnected" | OUTAGE | OUTAGE_AFTER_REFUSAL | CLOSED => {
                                ("Kalshi", Some(strategy::Source::Kalshi))
                            }
                            "brti_disconnected" => {
                                (series.asset.index_id, Some(strategy::Source::Brti))
                            }
                            "coinbase_disconnected" => {
                                ("Coinbase", Some(strategy::Source::Coinbase))
                            }
                            "kraken_disconnected" => ("Kraken", Some(strategy::Source::Kraken)),
                            code => (code, None),
                        };
                        if shown != e.code {
                            let why = match e.code {
                                // Also when only the index is silent: it shares the connection.
                                OUTAGE | OUTAGE_AFTER_REFUSAL => {
                                    ": Kalshi did not answer, or sent nothing for a stream it was asked for"
                                }
                                CLOSED => ": Kalshi lists no open market",
                                _ => "",
                            };
                            eprintln!("paper run waiting: {}{why}", e.code);
                            shown = e.code;
                        }
                        if e.code == OUTAGE {
                            // The limit starts afresh once Kalshi answers.
                            waiting.0 = "";
                        } else if matches!(e.code, OUTAGE_AFTER_REFUSAL | CLOSED) {
                            // The limit stands still, so a refusal between outages still ends.
                        } else if waiting.0 != e.code {
                            waiting = (e.code, Instant::now());
                        } else if waiting.1.elapsed() >= late {
                            // Connected but quiet looks the same to Go: no usable data either way.
                            return Err(format!(
                                "paper run not started: no usable data from {name} for {} s",
                                late.as_secs()
                            ));
                        }
                        if let Some(source) = source.filter(|_| restarted)
                            && reconnected.is_none_or(|at| at.elapsed() >= RECONNECT_EVERY)
                        {
                            reconnected = Some(Instant::now());
                            if let Err(why) = connect(source) {
                                eprintln!("paper run waiting: {why}");
                            }
                        }
                        thread::sleep(RUN_POLL);
                        if matches!(e.code, OUTAGE_AFTER_REFUSAL | CLOSED) {
                            waiting.1 += pass.elapsed();
                        }
                    }
                    Err(e) if e.code == "run_active" => {
                        return Err("paper run not started: an earlier run is unresolved, has a purchase still being checked or holds an unsettled result; inspect the workspace state before starting a new run".into());
                    }
                    Err(e) => return Err(not_started(e)),
                }
            };
            eprintln!(
                "paper run {run_id} started; send SIGTERM/SIGINT or touch {} to stop after the current market",
                stop.display()
            );
            let failed = |e: Failure| format!("paper run {run_id}: {}", e.code);
            let mut requested = false;
            let mut summary = loop {
                thread::sleep(RUN_POLL);
                // The stop is fenced before the engine can answer busy; the next poll asks again.
                if !requested && stop_requested() {
                    requested = paper(Request::StopAfterMarket { run_id }).is_ok();
                }
                let snapshot = paper(Request::Snapshot { version_id: None }).map_err(failed)?;
                if !snapshot["playback_error"].is_null()
                    || matches!(
                        snapshot["run"]["control_state"].as_str(),
                        Some("stopped" | "unresolved")
                    )
                {
                    break snapshot;
                }
            };
            // A run stops cleanly on this command's Stop after market, or once a daily limit that
            // may not resume the next day has ended its day. Any other stop is the engine's, after
            // an error or a feed loss that came while it was busy.
            let day_over = |run: &Value| {
                run["daily_risk"]["stop_reason"].is_string()
                    && run["daily_risk"]["resume_next_day"] == false
            };
            // A stop the engine refused as busy is still fenced, so the file or signal is what counts.
            let asked = requested || stop_requested();
            let stopped = summary["run"]["control_state"] == "stopped";
            let unasked = stopped && !asked && !day_over(&summary["run"]);
            let clean = stopped
                && !unasked
                && summary["run"]["error_code"].is_null()
                && summary["playback_error"].is_null();
            // The last market's result is published after its close: wait for it so the printed
            // summary is final. A run the engine stopped may hold a market that has not closed;
            // the operator's stop file or signal ends that longer wait.
            let wait = if clean {
                SETTLE_LIMIT
            } else if unasked {
                GO_SETTLE_LIMIT
            } else {
                Duration::ZERO
            };
            let mut key_refused = None;
            let waited = if wait.is_zero() {
                None
            } else {
                // Connecting again clears a refusal until it is refused again.
                let connect = &mut |source| {
                    key_refused = refused();
                    connect(source)
                };
                let interrupt = unasked.then_some(stop.as_path());
                let signal = unasked.then_some(stop_signal);
                settle(
                    run_id,
                    &mut summary["run"],
                    wait,
                    interrupt,
                    signal,
                    connect,
                    paper,
                )
                .map_err(failed)?
            };
            // That last result may have ended the day.
            let interrupted = unasked && stop_requested();
            let engine_stop = unasked && !interrupted && !day_over(&summary["run"]);
            let ended_clean = stopped
                && !engine_stop
                && summary["run"]["error_code"].is_null()
                && summary["playback_error"].is_null();
            let code = summary["run"]["error_code"]
                .as_str()
                .unwrap_or("a feed loss while it was busy")
                .to_owned();
            let mut history = Vec::new();
            let mut before = None;
            loop {
                let page = paper(Request::History {
                    run_id: Some(run_id),
                    before_paper_market_id: before,
                })
                .map_err(failed)?;
                before = page["page"]["next_cursor"]
                    .as_str()
                    .and_then(|c| c.parse().ok());
                history.push(page);
                if before.is_none() {
                    break;
                }
            }
            let why = if interrupted {
                eprintln!(
                    "paper run {run_id} stopped by the engine: {code}; not restarted: {} was touched",
                    stop.display()
                );
                None
            } else if let Some(why) = waited.filter(|why| {
                clean
                    && *why != NOT_ENDED
                    && (*why != NOT_CONNECTED || refused().or(key_refused.take()).is_none())
                    && stop_requested()
            }) {
                // Only the result is missing. An error would only have Docker start the bot again.
                eprintln!(
                    "paper run {run_id} stopped; its last market's result was not out after {} minutes ({why}), so its holding is left open: the next start settles it",
                    wait.as_secs() / 60
                );
                None
            } else if let Some(why) = waited {
                Some(format!(
                    "paper run {run_id} stopped, but its last market's result was not out after {} minutes: {why}",
                    wait.as_secs() / 60
                ))
            } else if ended_clean && summary["run"]["pending_holdings"] == false {
                None
            } else if engine_stop {
                Some(format!("paper run {run_id} stopped by the engine: {code}"))
            } else {
                Some(format!(
                    "paper run {run_id} ended {}: {} {}",
                    summary["run"]["control_state"],
                    summary["run"]["error_code"],
                    summary["playback_error"]
                ))
            };
            let report = json!({"summary":summary,"history":history});
            Ok(Some((report, why, engine_stop && waited.is_none())))
        };
        let outcome = run();
        // One JSON document for the whole command: the last run's summary and history, with the
        // runs before it in `earlier_runs`.
        let document = |mut reports: Vec<Value>| {
            let mut last = reports.pop().unwrap_or_default();
            last["earlier_runs"] = reports.into();
            last
        };
        let why = match outcome {
            // Only a run the engine stopped restarts: never an unresolved one or one asked to stop.
            Ok(None) => {
                if finishing {
                    eprintln!("no paper run started: this start only finished the earlier stop");
                } else {
                    eprintln!("no paper run started: stop requested ({})", stop.display());
                }
                return Ok(document(reports));
            }
            Ok(Some((report, why, error))) => {
                reports.push(report);
                let Some(why) = why else {
                    return Ok(document(reports));
                };
                if error && stop_requested() {
                    eprintln!("{why}; not restarted: stop requested ({})", stop.display());
                    return Ok(document(reports));
                } else if !error {
                    why
                } else if restart_allowed(&mut restarts, Instant::now()) {
                    eprintln!(
                        "{why}; starting a new run ({} of {RESTARTS} restarts this hour)",
                        restarts.len()
                    );
                    continue;
                } else {
                    format!("{why}; not restarted: {RESTARTS} restarts already in the last hour")
                }
            }
            Err(why) if reports.is_empty() => return Err(why),
            Err(why) => why,
        };
        println!("{}", document(reports));
        return Err(why);
    }
}

const NOT_ENDED: &str = "the run had not ended";
const NOT_CONNECTED: &str = "Kalshi not connected";
/// Asks for stopped run `run_id`'s pending results as the window's Check remaining outcomes does,
/// until `run` (its summary) holds none, `limit` passes or the `interrupt` file appears; then,
/// what it was waiting on. For a wait the file can interrupt, a Kalshi outage or closure does not
/// count against `limit`.
/// Results are read by Kalshi's source task, which reconnects by itself but ends for good when
/// access is refused; while Kalshi is down the wait connects it again, as the window's Connect does
/// (that restarts only a task that has ended).
fn settle(
    run_id: i64,
    run: &mut Value,
    limit: Duration,
    interrupt: Option<&std::path::Path>,
    signal: Option<&AtomicBool>,
    connect: &mut dyn FnMut(strategy::Source) -> Result<(), String>,
    paper: &mut dyn FnMut(Request) -> Result<Value, Failure>,
) -> Result<Option<&'static str>, Failure> {
    let mut settle_by = Instant::now() + limit;
    let mut refused = None;
    let mut reconnected: Option<Instant> = None;
    while run["pending_holdings"] == true {
        let pass = Instant::now();
        if interrupt.is_some_and(std::path::Path::exists)
            || signal.is_some_and(|s| s.load(Ordering::SeqCst))
        {
            return Ok(Some("stop was requested"));
        }
        if Instant::now() >= settle_by {
            return Ok(Some(match refused {
                Some("run_active") => NOT_ENDED,
                Some(code) if code != CLOSED => NOT_CONNECTED,
                _ => "Kalshi had not published it",
            }));
        }
        match paper(Request::CheckSettlement { run_id }) {
            Ok(reply) => {
                *run = reply["run"].clone();
                refused = None;
            }
            Err(e)
                if matches!(
                    e.code,
                    "run_active" | "kalshi_disconnected" | OUTAGE | OUTAGE_AFTER_REFUSAL | CLOSED
                ) =>
            {
                if !matches!(e.code, "run_active" | CLOSED)
                    && reconnected.is_none_or(|at| at.elapsed() >= RECONNECT_EVERY)
                {
                    reconnected = Some(Instant::now());
                    eprintln!(
                        "paper run {run_id}: Kalshi not connected; asking it to connect to read the result"
                    );
                    if let Err(why) = connect(strategy::Source::Kalshi) {
                        eprintln!("paper run {run_id}: {why}");
                    }
                }
                refused = Some(e.code)
            }
            Err(e) => return Err(e),
        }
        thread::sleep(RUN_POLL);
        if interrupt.is_some() && matches!(refused, Some(OUTAGE | OUTAGE_AFTER_REFUSAL | CLOSED)) {
            settle_by += pass.elapsed();
        }
    }
    Ok(None)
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
    let text = include_str!("../../../examples/learning.json");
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
        let request = decode(&body)?;
        dispatch(engine, state, request)
    };
    for refused in [
        json!({"operation":"start_live","balance":"100"}),
        json!({"operation":"snapshot","settlement":{"amount":"100"}}),
        json!({"operation":"snapshot","version_id":"01"}),
        json!({"operation":"start","start_uuid":"00000000-0000-4000-8000-000000000001","version_id":version,"auto_transition":"true","settings":{"quantity":"10","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"100","profit_target":null,"resume_next_day":false}}),
    ] {
        if decode(&refused)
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
#[path = "../../engine/tests/support/faults.rs"]
pub(crate) mod faults;
#[cfg(test)]
pub(crate) mod tests {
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
        save(engine, include_str!("../../../examples/learning.json"))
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
            continues: None,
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
            let worker = SourceWorker::new(
                source::SourceState::display(Default::default()).unwrap(),
                memory.clone(),
            )
            .unwrap();
            let mut sources = Self {
                worker,
                memory,
                fences: std::array::from_fn(|_| Fence::new()),
                seq: [0, 0, 9],
            };
            sources.kalshi_open(0);
            sources
        }
        /// Kalshi connected on a new connection, with its book subscribed.
        fn kalshi_open(&mut self, at: u64) {
            self.fences[0] = Fence::new();
            self.seq[0] = 0;
            self.connect(Provider::Kalshi, at);
            self.kalshi(
                r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
                at,
            );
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
        /// A book message of market `n` after one that never arrived: a real gap.
        fn book_gap(&mut self, n: i64, at: u64) {
            self.seq[0] += 2;
            let bytes = format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{}","side":"no","price_dollars":"0.60","delta_fp":"1"}}}}"#,
                self.seq[0],
                ticker(n)
            );
            self.kalshi(&bytes, at);
        }
        /// Kalshi's lifecycle notice number `seq` about market `n`, on subscription 4.
        fn notice(&mut self, n: i64, seq: u64, at: u64) {
            let bytes = format!(
                r#"{{"type":"market_lifecycle_v2","sid":4,"seq":{seq},"msg":{{"market_ticker":"{}"}}}}"#,
                ticker(n)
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
        fn frame(&mut self, at: u64, wanted: Option<&[Wanted]>) -> Frame {
            self.worker.observe_stops(at).unwrap();
            self.worker.advance(at, |_| Ok(())).unwrap();
            let mut frame = self
                .worker
                .snapshot(at)
                .unwrap()
                .paper_frame(wanted)
                .unwrap();
            // This fixture drives the source clock without waiting for wall time.
            frame.read_utc = frame.now_utc;
            frame
        }
    }
    /// How long before the source worker's clock 0 the run went: its markets close in the past,
    /// so an explicit check on the real clock finds them closed. Reads move with it. Go is just
    /// after noon UTC yesterday, so no run crosses UTC midnight, whatever time the tests run.
    static BEHIND: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
        const DAY: i64 = 86_400_000;
        utc_now().unwrap().rem_euclid(DAY) + DAY / 2
    });
    /// Moves a worker read's times `BEHIND`, onto the run's clock.
    fn behind(frame: &mut Frame) {
        for utc in [&mut frame.now_utc]
            .into_iter()
            .chain(frame.heard_utc.iter_mut().flatten())
            .chain(frame.changes.iter_mut().map(|c| &mut c.0))
            .chain(frame.confirmations.iter_mut().map(|c| &mut c.0))
            .chain(frame.seeds.iter_mut().map(|c| &mut c.0))
            .chain(frame.markets.iter_mut().map(|m| &mut m.open_utc))
        {
            *utc -= *BEHIND;
        }
        for (utc, market) in &mut frame.metadata {
            *utc -= *BEHIND;
            market.open_utc -= *BEHIND;
        }
        for (_, _, close, receipt) in &mut frame.results {
            *close -= *BEHIND;
            *receipt -= *BEHIND;
        }
    }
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
                .paper_start(observed_start(version, sources.go() - *BEHIND))
                .unwrap();
            let driver = Driver::new(
                engine.clone(),
                reply.context.unwrap(),
                vec![],
                reply.summary.clone(),
                Scenario::default(),
            );
            let mut observed = Observed::new(&engine, &reply.summary).unwrap();
            observed.reader = sources.frame(0, Some(&[])).reader;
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
            let wanted = self
                .observed
                .wanted
                .iter()
                .map(|(ticker, close)| (ticker.clone(), close + *BEHIND))
                .collect::<Vec<_>>();
            let mut frame = self.sources.frame(at, Some(&wanted));
            behind(&mut frame);
            change(&mut frame);
            if let Err(error) = self.observed.step(&mut self.driver, frame, &self.stop) {
                panic!("read at {at}: {error:?}");
            }
        }
        /// A read at `at` in which the source worker, on its own thread, meets a book gap in market
        /// `n` after the read checked its view and before it is finished.
        fn read_with_a_gap_inside(&mut self, n: i64, at: u64) {
            self.sources.worker.advance(at, |_| Ok(())).unwrap();
            let published = self.sources.worker.snapshot(at).unwrap();
            let (begin, begun) = std::sync::mpsc::channel();
            let (finish, finished) = std::sync::mpsc::channel();
            published.during_next_read(move || {
                begin.send(()).unwrap();
                finished.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            let sources = &mut self.sources;
            let mut frame = std::thread::scope(|scope| {
                scope.spawn(move || {
                    begun.recv().unwrap();
                    sources.book_gap(n, at);
                    finish.send(()).unwrap();
                });
                published.paper_frame(Some(&[])).unwrap()
            });
            assert!(!frame.deferred);
            frame.read_utc = frame.now_utc;
            behind(&mut frame);
            self.observed
                .step(&mut self.driver, frame, &self.stop)
                .unwrap();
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
            self.receipt(n).map_or_else(
                || ("0".into(), "0".into()),
                |m| {
                    (
                        m.filled_quantity.unwrap_or_else(|| "0".into()),
                        m.attempt_count,
                    )
                },
            )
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
                .filter_map(|input| {
                    let envelope = match &input.payload {
                        Payload::Source(e) | Payload::SourceBook { envelope: e, .. } => e,
                        _ => return None,
                    };
                    match &envelope.event {
                        source::SourceEvent::Update {
                            stream,
                            updates,
                            coverage,
                            ..
                        } => Some((input.virtual_ms, *stream, updates.clone(), coverage.clone())),
                        _ => None,
                    }
                })
                .collect()
        }
        fn events(&self, wanted: impl Fn(&source::SourceEvent) -> bool) -> Vec<u64> {
            self.driver
                .log
                .iter()
                .filter_map(|input| match &input.payload {
                    Payload::Source(envelope) | Payload::SourceBook { envelope, .. }
                        if wanted(&envelope.event) =>
                    {
                        Some(input.virtual_ms)
                    }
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
    /// Kalshi's lifecycle notice for the closing market is heard in the read that crosses the
    /// successor's opening: the opening is still entered, and the revocation is a loss one read on.
    #[test]
    fn a_lifecycle_notice_heard_with_an_opening_does_not_miss_it() {
        let mut h = Live::new(None);
        h.sources.list(&[0, 1], None, 0);
        h.sources.kalshi(
            r#"{"type":"subscribed","msg":{"sid":4,"channel":"market_lifecycle_v2"}}"#,
            0,
        );
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.sources.book(1, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        h.hold(open(0) + 200, open(1) - 800, 4000, |s, at| {
            s.book(1, (35, "100"), (70, "100"), at)
        });
        h.sources.book(1, (35, "100"), (70, "100"), open(1) - 500);
        h.read(open(1) - 100);
        let notice = format!(
            r#"{{"type":"market_lifecycle_v2","sid":4,"seq":1,"msg":{{"market_ticker":"{}"}}}}"#,
            ticker(0)
        );
        h.sources.kalshi(&notice, open(1) + 300);
        h.read(open(1) + 600);
        assert!(h.participated(1));
        assert_eq!(h.disconnects(), 0);
        h.read(open(1) + 900);
        assert_eq!(h.disconnects(), 1);
    }
    /// Kalshi's notice about the market that just opened revokes its market views. A read before
    /// the worker publishes again still holds the older view (issue #177). Kalshi's book, trades
    /// and metadata start again; BRTI and Coinbase kept working, and the opening is still entered.
    #[test]
    fn a_read_during_the_notice_after_an_opening_loses_no_working_stream() {
        let mut h = Live::new(None);
        h.sources.list(&[0, 1], None, 0);
        h.sources.kalshi(
            r#"{"type":"subscribed","msg":{"sid":4,"channel":"market_lifecycle_v2"}}"#,
            0,
        );
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.sources.book(1, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        h.hold(open(0) + 200, open(1) - 800, 4000, |s, at| {
            s.book(1, (35, "100"), (70, "100"), at)
        });
        h.sources.brti(open(1) - 600);
        h.sources.coinbase("97000", open(1) - 600);
        h.sources.book(1, (35, "100"), (70, "100"), open(1) - 500);
        h.read(open(1) - 100);
        // The arena's shared reader takes every stream while it records.
        h.observed.reader.as_ref().unwrap().reads([true; 6]);
        h.sources.worker.advance(open(1) + 200, |_| Ok(())).unwrap();
        h.sources.tick("97001", open(1) + 210);
        h.sources.matched("97001", open(1) + 220);
        let published = h.sources.worker.snapshot(open(1) + 250).unwrap();
        let notice = format!(
            r#"{{"type":"market_lifecycle_v2","sid":4,"seq":1,"msg":{{"market_ticker":"{}"}}}}"#,
            ticker(1)
        );
        h.sources.kalshi(&notice, open(1) + 300);
        // The worker publishes its next view only after the notice is processed.
        let raced = published.paper_frame(Some(&[]));
        h.read_with(open(1) + 600, |frame| {
            assert_eq!(frame.lost, [false; 6]);
            for stream in [source::Stream::Brti, source::Stream::Coinbase] {
                assert!(frame.changes.iter().any(|c| c.1 == stream as usize));
            }
        });
        assert!(raced.unwrap().deferred);
        assert!(h.participated(1));
        assert_eq!(h.disconnects(), 0);
        // The notice itself is still a loss, and the book needs a new snapshot.
        h.read_with(open(1) + 900, |frame| {
            let book = source::Stream::Book as usize;
            assert!(frame.seeds.iter().all(|(_, stream, _)| *stream != book));
        });
        assert_eq!(h.disconnects(), 1);
    }
    /// A real loss in that same moment is not hidden: after a missed Kalshi message the price sent
    /// before it is never bought at, and buying waits for a new book snapshot.
    #[test]
    fn a_gap_during_a_read_is_still_a_loss() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (60, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.sources.book(0, (40, "100"), (70, "100"), open(0) + 300);
        let published = h.sources.worker.snapshot(open(0) + 300).unwrap();
        let delta = |seq: u64| {
            format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{seq},"msg":{{"market_ticker":"{}","side":"no","price_dollars":"0.60","delta_fp":"1"}}}}"#,
                ticker(0)
            )
        };
        h.sources.seq[0] += 2;
        let missed = delta(h.sources.seq[0]);
        h.sources.kalshi(&missed, open(0) + 310);
        assert!(published.paper_frame(Some(&[])).unwrap().deferred);
        h.read(open(0) + 400);
        assert_eq!(h.disconnects(), 1);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        h.sources.book(0, (40, "100"), (70, "100"), open(0) + 1000);
        h.read(open(0) + 1200);
        assert_eq!(h.disconnects(), 1);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
    }
    /// `yes_at_most_50` with market 0 listed, its YES ask at 40, and Kalshi's lifecycle channel.
    fn one_market_with_lifecycle() -> Live {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.kalshi(
            r#"{"type":"subscribed","msg":{"sid":4,"channel":"market_lifecycle_v2"}}"#,
            0,
        );
        h.sources.book(0, (40, "100"), (70, "100"), 0);
        h
    }
    /// A missed book message just before an opening is no lifecycle notice: the read that crosses
    /// the opening reports it, once, and nothing is bought at the price from before it (issue #180).
    #[test]
    fn a_gap_just_before_an_opening_is_lost_in_the_crossing_read() {
        for notice in [false, true] {
            let mut h = one_market_with_lifecycle();
            h.read(open(0) - 1000);
            h.sources.book_gap(0, open(0) - 50);
            if notice {
                h.sources.notice(0, 1, open(0) - 40);
            }
            h.read(open(0) + 200);
            assert_eq!(h.bought(0), ("0".into(), "0".into()), "notice: {notice}");
            assert_eq!(h.disconnects(), 1);
            h.read(open(0) + 400);
            assert_eq!(h.bought(0), ("0".into(), "0".into()));
            assert_eq!(h.disconnects(), 1, "the one gap was reported again");
        }
    }
    /// A gap on Kalshi trades, which this strategy does not read, does not turn the notice at an
    /// opening into a loss of the book.
    #[test]
    fn an_unread_trades_gap_with_the_notice_at_an_opening_does_not_miss_it() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        for (sid, channel) in [(3, "trade"), (4, "market_lifecycle_v2")] {
            h.sources.kalshi(
                &format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#),
                0,
            );
        }
        let trade = |seq: u64| {
            format!(
                r#"{{"type":"trade","sid":3,"seq":{seq},"msg":{{"market_ticker":"{}","trade_id":"t{seq}","yes_price_dollars":"0.40","no_price_dollars":"0.60"}}}}"#,
                ticker(0)
            )
        };
        h.sources.kalshi(&trade(1), 0);
        h.sources.book(0, (40, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.sources.kalshi(&trade(3), open(0) + 50);
        h.sources.notice(0, 1, open(0) + 100);
        h.read(open(0) + 200);
        assert_eq!(h.disconnects(), 0);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        h.read(open(0) + 400);
        assert_eq!(h.disconnects(), 1);
    }
    /// A missed lifecycle message moves the same three counters as a notice, but says nothing of
    /// what it was and leaves the book unread until a new snapshot: a gap, never a notice.
    #[test]
    fn a_missed_lifecycle_message_before_an_opening_is_lost_in_the_crossing_read() {
        let mut h = one_market_with_lifecycle();
        // Notices about a market this feed does not list change nothing.
        h.sources.notice(9, 1, 0);
        h.read(open(0) - 1000);
        h.sources.notice(9, 3, open(0) - 60);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        assert_eq!(h.disconnects(), 1);
        h.read(open(0) + 400);
        assert_eq!(h.disconnects(), 1, "the one gap was reported again");
    }
    /// Kalshi's connection ends with no logged reason and a new one opens, all within the read that
    /// crosses an opening: nothing is bought at the old connection's price.
    #[test]
    fn a_reconnect_inside_a_crossing_read_is_lost_in_it() {
        let mut h = one_market_with_lifecycle();
        h.read(open(0) - 1000);
        h.sources.fences[0].revoke();
        h.sources.worker.observe_stops(open(0) - 60).unwrap();
        h.sources.kalshi_open(open(0) - 50);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        assert_eq!(h.disconnects(), 1);
        h.read(open(0) + 400);
        assert_eq!(h.disconnects(), 1, "the one loss was reported again");
    }
    /// Discovery finds another opening time for a listed market. Its book starts again, so the read
    /// that crosses the old opening buys nothing at the price from before.
    #[test]
    fn a_market_replaced_before_its_opening_is_lost_in_the_crossing_read() {
        let mut h = one_market_with_lifecycle();
        h.read(open(0) - 1000);
        let mut moved = descriptor(0);
        moved.open_ms += 60_000;
        moved.close_ms += 60_000;
        let token = h.sources.worker.tokens()[source::Stream::Metadata as usize];
        let at = open(0) - 60;
        assert!(
            h.sources
                .worker
                .install_markets(&[moved], token, at, |_| Ok(()))
                .is_err()
        );
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        assert_eq!(h.disconnects(), 1);
    }
    /// A clock check held up for more than 2 s discards the book even when the clock is right. Just
    /// before an opening that is no lifecycle notice either; a check on time loses nothing.
    #[test]
    fn a_late_clock_check_before_an_opening_is_lost_in_the_crossing_read() {
        for (passed, bought, losses) in [(2000, "10", 0), (2001, "0", 1)] {
            let mut h = one_market_with_lifecycle();
            h.read(open(0) - 1000);
            h.sources.worker.clock_check(passed, open(0) - 60);
            h.read(open(0) + 200);
            assert_eq!(h.bought(0).0, bought, "{passed} ms");
            assert_eq!(h.disconnects(), losses, "{passed} ms");
            h.read(open(0) + 400);
            assert_eq!(h.disconnects(), losses, "{passed} ms: reported again");
        }
    }
    /// A provider's failure is marked before the source worker revokes its view. A read in between
    /// reports the loss and hands over none of that provider's prices, to buy or to sell at.
    #[test]
    fn a_failure_read_before_its_view_is_revoked_carries_no_old_price() {
        nothing_trades_after(false);
    }
    /// The same for a stream Kalshi refuses.
    #[test]
    fn a_refusal_read_before_its_view_is_revoked_carries_no_old_price() {
        nothing_trades_after(true);
    }
    fn nothing_trades_after(refused: bool) {
        for holding in [false, true] {
            let mut h = if holding {
                Live::new(Some(&with_a_stop_loss().replace(
                    r#""id":"stop_loss","#,
                    r#""id":"stop_loss","during":{"start_seconds":60,"end_seconds":900},"#,
                )))
            } else {
                Live::new(Some(&yes_at_most_50_after_a_minute()))
            };
            h.sources.list(&[0], None, 0);
            h.sources.book(0, (40, "100"), (61, "100"), 0);
            h.read(open(0) - 1000);
            h.read(open(0) + 200);
            h.sources
                .book(0, (40, "100"), (70, "100"), open(0) + 58_000);
            h.read(open(0) + 59_000);
            let view = h.sources.worker.snapshot(open(0) + 59_000).unwrap();
            if refused {
                view.refuse_market_streams();
            } else {
                view.fail_provider(Provider::Kalshi);
            }
            h.read_with(open(0) + 60_100, |frame| {
                assert!(frame.lost[source::Stream::Book as usize]);
            });
            let traded = (h.receipt(0).unwrap().exit.is_some(), h.bought(0).1);
            let bought = if holding { "1" } else { "0" };
            assert_eq!(traded, (false, bought.into()), "holding: {holding}");
        }
    }
    /// A gap that lands inside a read belongs to the next one, whose view shows it: the old price
    /// is dropped there and buys nothing at the opening that follows (issue #180).
    #[test]
    fn a_gap_inside_a_read_never_leaves_its_old_ask_to_buy_at() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read_with_a_gap_inside(0, open(0) - 600);
        h.read(open(0) - 300);
        assert_eq!(h.disconnects(), 1);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        assert_eq!(h.disconnects(), 1);
    }
    /// The same for a sale: the stop-loss does not sell at the bid from before the gap, and sells
    /// once a new snapshot shows the bid again.
    #[test]
    fn a_gap_inside_a_read_never_leaves_its_old_bid_to_sell_at() {
        let text = with_a_stop_loss().replace(
            r#""id":"stop_loss","#,
            r#""id":"stop_loss","during":{"start_seconds":60,"end_seconds":900},"#,
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (61, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        let sold = |h: &Live| h.receipt(0).unwrap().exit.is_some();
        h.sources
            .book(0, (40, "100"), (70, "100"), open(0) + 58_000);
        h.read(open(0) + 58_100);
        h.read_with_a_gap_inside(0, open(0) + 59_000);
        h.read(open(0) + 59_500);
        h.read(open(0) + 60_200);
        assert!(!sold(&h), "sold at the bid from before the gap");
        assert_eq!(h.disconnects(), 1);
        h.sources
            .book(0, (40, "100"), (70, "100"), open(0) + 61_000);
        h.read(open(0) + 61_200);
        assert!(sold(&h));
    }
    /// Kraken's largest burst seen between two reads was 180 records (issue #177): it is kept
    /// whole, while more than the queue holds is still a loss.
    #[test]
    fn a_kraken_burst_of_the_size_seen_live_is_kept() {
        let kraken = source::Stream::Kraken as usize;
        for (burst, lost) in [(180_u64, false), (513, true)] {
            let mut sources = Sources::new();
            let _reading = sources.frame(0, Some(&[]));
            sources.connect(Provider::Kraken, 100);
            sources.feed(Provider::Kraken, r#"{"method":"subscribe","success":true,"result":{"channel":"trade","symbol":"BTC/USD","snapshot":true}}"#, 100).unwrap();
            let mut trades = |kind: &str, ids: std::ops::RangeInclusive<u64>, at| {
                let rows: Vec<_> = ids
                    .map(|id| format!(r#"{{"symbol":"BTC/USD","price":97000,"trade_id":{id},"timestamp":"2026-12-31T00:00:00Z"}}"#))
                    .collect();
                let bytes = format!(
                    r#"{{"channel":"trade","type":"{kind}","data":[{}]}}"#,
                    rows.join(",")
                );
                sources.feed(Provider::Kraken, &bytes, at).unwrap();
            };
            trades("snapshot", 1..=1, 100);
            for id in 2..=burst {
                trades("update", id..=id, 200);
            }
            let frame = sources.frame(300, Some(&[]));
            assert_eq!(frame.lost[kraken], lost);
            let kept = frame.changes.iter().filter(|c| c.1 == kraken).count();
            assert_eq!(kept as u64, if lost { 0 } else { burst });
        }
    }
    #[test]
    fn book_burst_observes_the_temporary_ask() {
        for (messages, expected_fill) in [(129_u64, false), (132, true)] {
            let mut run = Live::new(Some(&yes_at_most_50()));
            run.sources.list(&[0], None, 0);
            run.sources.book(0, (60, "100"), (70, "100"), 0);
            run.read(open(0) - 1_000);
            run.read(open(0) + 200);
            assert!(run.participated(0));

            let first_receipt = open(0) + 500;
            let go = run.observed.go_utc;
            let ticker = ticker(0);
            for index in 0..messages {
                let (price, quantity_change) = match index {
                    30 => ("0.40", "1"),
                    31 => ("0.60", "4"),
                    32 => ("0.60", "-4"),
                    _ if expected_fill => ("0.20", "1"),
                    _ => ("0.40", "1"),
                };
                run.sources.seq[0] += 1;
                let sequence = run.sources.seq[0];
                let message = format!(
                    r#"{{"type":"orderbook_delta","sid":1,"seq":{sequence},"msg":{{"market_ticker":"{ticker}","side":"no","price_dollars":"{price}","delta_fp":"{quantity_change}"}}}}"#
                );
                run.sources.kalshi(&message, first_receipt + index);
            }
            run.read_with(open(0) + 900, |frame| {
                let book = source::Stream::Book as usize;
                assert!(!frame.lost[book]);
                if expected_fill {
                    assert_eq!(
                        frame
                            .changes
                            .iter()
                            .filter(|entry| entry.1 == book)
                            .map(|(utc, _, _)| (utc - go) as u64)
                            .collect::<Vec<_>>(),
                        [first_receipt + 30, first_receipt + 31, first_receipt + 32]
                    );
                    let mut receipts = frame
                        .confirmations
                        .iter()
                        .filter(|(_, stream)| *stream == book)
                        .map(|(utc, _)| (utc - go) as u64)
                        .collect::<Vec<_>>();
                    receipts.sort_unstable();
                    assert_eq!(
                        receipts,
                        (first_receipt..first_receipt + messages).collect::<Vec<_>>()
                    );
                }
            });

            if expected_fill {
                assert_eq!(run.bought(0), ("4".into(), "1".into()));
                assert_eq!(
                    run.receipt(0).unwrap().attempt_virtual_ms,
                    Some((first_receipt + 31).to_string())
                );
                assert_eq!(run.disconnects(), 0);
            } else {
                // The book queue holds the whole burst: no loss, and the ask is bought.
                assert_eq!(run.bought(0), ("4".into(), "1".into()));
                assert_eq!(run.disconnects(), 0);
            }
        }
    }

    /// What the calling thread did that makes reading slow, counted rather than timed.
    mod cost {
        use std::alloc::{GlobalAlloc, Layout, System};
        use std::cell::Cell;
        #[derive(Clone, Copy, Debug, Default)]
        pub struct Cost {
            /// Disk waits (a synced commit is one, a log checkpoint two or three) and sleeps.
            pub waits: u64,
            pub allocations: u64,
            pub bytes: u64,
        }
        thread_local!(static SPENT: Cell<Cost> = const {
            Cell::new(Cost { waits: 0, allocations: 0, bytes: 0 })
        });
        fn spend(waits: u64, allocations: u64, bytes: usize) {
            let _ = SPENT.try_with(|spent| {
                let mut cost = spent.get();
                cost.waits += waits;
                cost.allocations += allocations;
                cost.bytes += bytes as u64;
                spent.set(cost);
            });
        }
        /// What `work` cost on this thread; other tests' threads do not count.
        pub fn of(work: impl FnOnce()) -> Cost {
            SPENT.set(Cost::default());
            work();
            SPENT.get()
        }
        struct Counting;
        #[global_allocator]
        static ALLOCATOR: Counting = Counting;
        // SAFETY: every call goes to the system allocator unchanged; counting allocates nothing.
        unsafe impl GlobalAlloc for Counting {
            unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
                spend(0, 1, layout.size());
                unsafe { System.alloc(layout) }
            }
            unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
                spend(0, 1, layout.size());
                unsafe { System.alloc_zeroed(layout) }
            }
            unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
                unsafe { System.dealloc(pointer, layout) }
            }
            unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
                spend(0, 1, size);
                unsafe { System.realloc(pointer, layout, size) }
            }
        }
        // SQLite and the standard library in this test binary call these instead of libc's own.
        // SAFETY: the same system call libc makes, with its result and `errno`.
        #[unsafe(no_mangle)]
        unsafe extern "C" fn fsync(fd: libc::c_int) -> libc::c_int {
            spend(1, 0, 0);
            unsafe { libc::syscall(libc::SYS_fsync, fd) as libc::c_int }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn fdatasync(fd: libc::c_int) -> libc::c_int {
            spend(1, 0, 0);
            unsafe { libc::syscall(libc::SYS_fdatasync, fd) as libc::c_int }
        }
        #[unsafe(no_mangle)]
        unsafe extern "C" fn clock_nanosleep(
            clock: libc::clockid_t,
            flags: libc::c_int,
            time: *const libc::timespec,
            left: *mut libc::timespec,
        ) -> libc::c_int {
            spend(1, 0, 0);
            // Unlike the others it returns its error instead of leaving it in `errno`.
            match unsafe { libc::syscall(libc::SYS_clock_nanosleep, clock, flags, time, left) } {
                0 => 0,
                _ => std::io::Error::last_os_error().raw_os_error().unwrap(),
            }
        }
    }

    /// The busy end of a live market (issue #99): every quote flips a condition, so every input
    /// changes the decision's evidence. The reader must take in the burst faster than it arrives;
    /// a synced commit per changed decision held it seconds behind. What a change costs is counted,
    /// not timed, so the machine's speed and load do not matter (issue #183).
    #[test]
    fn a_burst_of_changed_decisions_is_read_as_fast_as_it_arrives() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), ask_input("no_ask", "no")].join(","),
            "",
            "yes",
            &[
                compare("yes_ask", "at_most", "50", "contract_cents"),
                compare("no_ask", "at_most", "30", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (60, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        let start = open(0) + 1000;
        let changes = 1000;
        for n in 0..changes {
            h.sources.book(
                0,
                (if n % 2 == 1 { 40 } else { 60 }, "100"),
                (70, "100"),
                start + 6 * n,
            );
        }
        let inputs = h.driver.log.len();
        let cost = cost::of(|| h.read(start + 6 * changes));
        assert!(h.driver.log.len() - inputs >= changes as usize);
        // The checkpoint each second of run time waits for the disk, 12 times in all when this was
        // written; a changed decision does not. Zero would mean that nothing is counted.
        assert!((1..changes / 10).contains(&cost.waits), "{cost:?}");
        // Each change then took 516 allocations of 56 kB in all. Twice that is a real slowdown,
        // such as a pass that copies the queue for every change in it.
        assert!(cost.allocations < 1000 * changes, "{cost:?}");
        assert!(cost.bytes < 110_000 * changes, "{cost:?}");
        assert_eq!(h.disconnects(), 0);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
    }

    /// A full book queue is a feed loss, never a silent skip: the run reads no quote from the
    /// gap, records Kalshi disconnected and buys nothing on it. Fresh data after the loss resumes
    /// the market it had already entered.
    #[test]
    fn a_full_book_queue_is_a_feed_loss_and_the_entered_market_resumes() {
        let capacity = crate::providers::PAPER_BOOK_CHANGES as u64;
        let book = source::Stream::Book as usize;
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        // One more changed quote than the queue holds. A buyable ask appears and goes again
        // inside the gap: a queue that dropped quotes silently could still have bought it.
        let at = |n: u64| open(0) + 300 + n / 16;
        for n in 0..capacity {
            let yes = if n == capacity / 2 {
                40
            } else {
                60 + (n % 2) as u32
            };
            h.sources.book(0, (yes, "100"), (40, "100"), at(n));
        }
        h.sources.book(0, (60, "100"), (40, "100"), at(capacity));
        h.read_with(at(capacity) + 100, |frame| {
            assert!(frame.lost[book]);
            assert!(frame.changes.iter().all(|(_, stream, _)| *stream != book));
        });
        assert_eq!(h.disconnects(), 1);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        // Fresh data after the loss: the entered market carries on.
        let fresh = at(capacity) + 1000;
        h.sources.book(0, (40, "100"), (60, "100"), fresh);
        h.read(fresh + 200);
        assert_eq!(h.disconnects(), 1);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        assert_eq!(
            h.receipt(0).unwrap().attempt_virtual_ms,
            Some(fresh.to_string())
        );
    }

    /// Kalshi's weekly closure (issue #99, 10 December): the last market closes with no successor,
    /// then Kalshi ends the lifecycle subscription with its transient channel error. That is a
    /// dropped connection for the provider's own reconnect, so nothing waits for a person: when
    /// Kalshi lists markets again the same run registers the one already open, which it could not
    /// watch from its opening, and enters the next.
    #[test]
    fn a_subscription_kalshi_ends_is_a_dropped_connection_and_the_run_resumes() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.sources.kalshi(
            r#"{"type":"subscribed","msg":{"sid":3,"channel":"market_lifecycle_v2"}}"#,
            0,
        );
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.hold(open(0) + 200, open(1) - 1000, 4000, |s, at| {
            s.book(0, (35, "100"), (70, "100"), at)
        });
        let ended = open(3);
        h.hold(open(1) - 1000, ended, 60_000, |_, _| ());
        assert_eq!(
            h.sources.feed(
                Provider::Kalshi,
                r#"{"type":"error","sid":3,"seq":1,"msg":{"code":10}}"#,
                ended
            ),
            Err(crate::providers::Failure::Transport)
        );
        h.read(ended + 250);
        assert_eq!(h.disconnects(), 1);
        let back = open(8) + 30_000;
        h.hold(ended + 250, back - 1000, 60_000, |_, _| ());
        // Kalshi reopens: the provider's reconnect gets through, and markets 8 (open for 30 s)
        // and 9 are listed.
        h.sources.kalshi_open(back);
        h.sources.list(&[8, 9], None, back);
        h.hold(back, open(9) - 800, 4000, |s, at| {
            for n in [8, 9] {
                s.book(n, (35, "100"), (70, "100"), at)
            }
        });
        h.sources.book(9, (35, "100"), (70, "100"), open(9) - 500);
        h.read(open(9) + 200);
        assert_eq!(h.disconnects(), 1);
        // Market 8 is journaled as listed but, already open, is not entered; market 9 is.
        let listed = h.events(|e| {
            matches!(e, source::SourceEvent::RegisterMarket { descriptor, .. }
                if descriptor.market_id == ticker(8))
        });
        assert_eq!(listed.len(), 1);
        assert!(!h.participated(8));
        assert!(h.participated(9));
        assert_ne!(h.state(), "stopped");
    }

    /// Buys YES at most 50 only from one minute after the opening.
    fn yes_at_most_50_after_a_minute() -> String {
        yes_at_most_50().replace(
            r#""when""#,
            r#""during":{"start_seconds":60,"end_seconds":900},"when""#,
        )
    }
    /// An entered market whose YES ask was observed at 45 (not yet buyable), then a full book
    /// queue: a Kalshi feed loss at `open(0) + 2000`, before the rule's window opens.
    fn observed_ask_then_feed_loss() -> Live {
        let capacity = crate::providers::PAPER_BOOK_CHANGES as u64;
        let mut h = Live::new(Some(&yes_at_most_50_after_a_minute()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.sources.book(0, (45, "100"), (40, "100"), open(0) + 500);
        h.read(open(0) + 1000);
        for n in 0..=capacity {
            h.sources
                .book(0, (45 + (n % 2) as u32, "100"), (40, "100"), open(0) + 1500);
        }
        h.read(open(0) + 2000);
        assert_eq!(h.disconnects(), 1);
        h
    }
    /// After a feed loss the source sends the same quote again, unchanged, at once or seconds
    /// later: it is current and buyable once the rule is met, without waiting for it to change.
    #[test]
    fn an_unchanged_quote_resent_after_a_feed_loss_is_bought() {
        for first in [50, 3000] {
            let mut h = observed_ask_then_feed_loss();
            h.sources
                .book(0, (45, "100"), (40, "100"), open(0) + 2000 + first);
            h.read(open(0) + 2000 + first);
            h.hold(open(0) + 2000 + first, open(0) + 62_000, 3000, |s, at| {
                s.book(0, (45, "100"), (40, "100"), at)
            });
            assert_eq!(h.disconnects(), 1);
            assert_eq!(h.bought(0), ("10".into(), "1".into()), "{first}");
            // Bought when the rule's window opens, on the quote sent again.
            assert_eq!(
                h.receipt(0).unwrap().attempt_virtual_ms,
                Some((open(0) + 60_000).to_string()),
                "{first}"
            );
        }
    }
    /// After a feed loss only the NO side is sent again: the YES quote from before the loss was
    /// not delivered again, so it is never bought.
    #[test]
    fn a_quote_not_resent_after_a_feed_loss_is_not_bought() {
        let mut h = observed_ask_then_feed_loss();
        let ticker = ticker(0);
        h.hold(open(0) + 2000, open(0) + 62_000, 3000, |s, at| {
            s.seq[0] += 1;
            let message = format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{ticker}","side":"yes","price_dollars":"0.{:02}","delta_fp":"1"}}}}"#,
                s.seq[0],
                10 + at % 7,
            );
            s.kalshi(&message, at);
        });
        assert_eq!(h.disconnects(), 1);
        // The rule is fully met on the YES ask; only its book is not current evidence.
        let receipt = h.receipt(0).unwrap();
        let witness = receipt.primary_witness.unwrap();
        assert_eq!(
            (
                witness["observed"].as_str(),
                witness["root_status"].as_str()
            ),
            (Some("45"), Some("true"))
        );
        assert_eq!(receipt.reason, "evidence_mismatch");
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
    }
    /// An order-book overflow reported in the read that crosses an opening is a Kalshi loss at
    /// that opening: its schedule is no longer verified there, so the market is not entered.
    #[test]
    fn book_buffer_overflow_across_an_opening_misses_that_market() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(open(0) - 400);
        for i in 0..=crate::providers::PAPER_BOOK_CHANGES as u64 {
            h.sources
                .book(0, (40, "100"), (60, "100"), open(0) - 200 + i / 32);
        }
        h.read_with(open(0) + 50, |frame| {
            assert!(frame.lost[source::Stream::Book as usize]);
        });
        assert_eq!(h.disconnects(), 1);
        assert!(!h.participated(0));
        h.sources.book(0, (40, "100"), (60, "100"), open(0) + 100);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
    }
    /// A book change received just before an opening is applied before the boundary that could
    /// spend it, though the read comes after: the entry fill uses the new quantity.
    #[test]
    fn a_quiet_prepared_book_is_available_when_playback_begins() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "3"), (60, "100"), 0);
        h.sources.frame(1000, Some(&[]));
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("3".into(), "1".into()));
    }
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
    #[test]
    fn a_temporarily_missing_reference_can_recover_without_being_replaced() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
            "",
            "yes",
            &[
                compare("opening", "at_least", "1", "usd_per_btc"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            ]
            .join(","),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], Some("97000"), 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.read(1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.read_with(open(0) + 500, |frame| {
            let mut awaiting = frame.markets[0].clone();
            awaiting.verified = false;
            awaiting.opening = None;
            frame.metadata.push((frame.now_utc, awaiting));
        });
        h.sources.list(&[0], Some("97000"), open(0) + 1000);
        h.sources.book(0, (40, "100"), (60, "100"), open(0) + 1000);
        h.read(open(0) + 1200);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
    }
    #[test]
    fn a_coinbase_trade_cannot_extend_its_confirming_heartbeat() {
        let text = format!(
            r#"{{"format":2,"name":"Heartbeat expiry","inputs":[{},{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":6,"end_seconds":8}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
            ask_input("yes_ask", "yes"),
            underlying_input("coinbase", "coinbase", "last_trade"),
            compare("coinbase", "at_least", "98000", "usd_per_btc"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.coinbase("97000", 0);
        h.sources.heartbeat(0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), 4900);
        h.read(5200);
        assert!(h.participated(0));
        h.sources.matched("99000", 9000);
        h.read(9200);
        h.sources.book(0, (40, "100"), (60, "100"), 11_000);
        h.read(11_200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
    }
    #[test]
    fn a_late_opening_reference_waits_within_the_monitored_window_without_backdating() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
            "",
            "yes",
            &compare("opening", "at_least", "1", "usd_per_btc"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), 4900);
        h.read(5200);
        assert!(h.participated(0));
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        h.sources.reference(&[0], "97000", 8000);
        h.read(8200);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        assert!(
            h.receipt(0)
                .unwrap()
                .attempt_virtual_ms
                .unwrap()
                .parse::<u64>()
                .unwrap()
                >= 8000
        );
    }
    #[test]
    fn waiting_for_the_opening_reference_does_not_extend_a_purchase_deadline() {
        let text = format!(
            r#"{{"format":2,"name":"Reference after deadline","inputs":[{},{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":1,"end_seconds":2}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
            ask_input("yes_ask", "yes"),
            OPENING_INPUT,
            compare("opening", "at_least", "1", "usd_per_btc"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), 4900);
        h.read(5200);
        assert!(h.participated(0));
        h.sources.reference(&[0], "97000", 8000);
        h.read(8200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
    }
    #[test]
    fn a_changed_reference_does_not_stop_the_healthy_successor() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
            "",
            "yes",
            &compare("opening", "at_least", "1", "usd_per_btc"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0, 1], Some("97000"), 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.sources.book(1, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.reference(&[0], "97100", 1500);
        h.read(2000);
        h.sources.book(1, (41, "100"), (60, "100"), 2500);
        h.read(3000);
        assert_ne!(h.state(), "stopped");
        assert!(h.observed.verified.contains(&ticker(1)));
        assert!(!h.observed.verified.contains(&ticker(0)));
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
    /// Kalshi delivers bursts of trades between two reads; the largest measured was 213 (issue
    /// #99, fourth live run). A run whose rules read no trade queues none, so no burst is a loss
    /// for it (eight of the acceptance run's nine full queues were such trades); one that reads
    /// Kalshi trades keeps its quote through the measured peak and loses the feed only when a
    /// burst overflows the trades queue.
    #[test]
    fn a_trade_burst_costs_only_a_run_that_reads_trades() {
        let traded = r#"{"id":"traded","source":"kalshi","instrument":"current_contract","field":"last_trade","unit":"contract_cents","side":"yes"}"#;
        for (reads_trades, burst) in [(false, 600), (true, 213), (true, 600)] {
            let inputs = if reads_trades {
                format!("{},{traded}", ask_input("yes_ask", "yes"))
            } else {
                ask_input("yes_ask", "yes")
            };
            let text = format!(
                r#"{{"format":2,"name":"Window","inputs":[{inputs}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":31,"end_seconds":32}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
                compare("yes_ask", "at_most", "50", "contract_cents"),
            );
            let mut h = Live::new(Some(&text));
            h.sources.list(&[0], None, 0);
            h.sources.book(0, (40, "100"), (60, "100"), 0);
            h.sources.kalshi(
                r#"{"type":"subscribed","msg":{"sid":2,"channel":"trade"}}"#,
                0,
            );
            h.read(open(0) - 1000);
            h.read(open(0) + 200);
            assert!(h.participated(0));
            let refresh = |s: &mut Sources, at| s.book(0, (40, "100"), (60, "100"), at);
            h.hold(open(0) + 200, open(0) + 30_000, 4000, refresh);
            for n in 1..=burst {
                h.sources.kalshi(
                    &format!(
                        r#"{{"type":"trade","sid":2,"seq":{n},"msg":{{"market_ticker":"{}","trade_id":"t{n}","ts_ms":1,"yes_price_dollars":"0.40","no_price_dollars":"0.60"}}}}"#,
                        ticker(0)
                    ),
                    open(0) + 30_100,
                );
            }
            let lost = reads_trades && burst > 512;
            h.read_with(open(0) + 30_500, |frame| {
                assert_eq!(frame.lost[source::Stream::Trades as usize], lost);
                let trades = frame.changes.iter();
                let trades = trades.filter(|c| c.1 == source::Stream::Trades as usize);
                // A lost stream's records are dropped with it; an unread stream's never queue.
                let queued = if reads_trades && !lost { burst } else { 0 };
                assert_eq!(trades.count(), queued);
            });
            h.hold(open(0) + 30_500, open(0) + 36_000, 4000, refresh);
            assert_eq!(h.disconnects(), usize::from(lost), "{reads_trades} {burst}");
            if !lost {
                assert_eq!(
                    h.bought(0),
                    ("10".into(), "1".into()),
                    "{reads_trades} {burst}"
                );
            }
        }
    }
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
    #[test]
    fn an_empty_successor_side_does_not_discard_a_current_purchase_interval() {
        for loss in ["none", "gap", "overflow"] {
            let text = format!(
                r#"{{"format":2,"name":"Empty successor side","inputs":[{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":1,"end_seconds":2}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
                ask_input("yes_ask", "yes"),
                compare("yes_ask", "at_most", "50", "contract_cents"),
            );
            let mut h = Live::new(Some(&text));
            h.sources.list(&[0, 1], None, 0);
            h.sources.book(0, (60, "100"), (40, "100"), 0);
            h.sources.book(1, (60, "100"), (40, "100"), 0);
            h.read(open(0) - 1000);
            h.read(open(0) + 200);
            assert!(h.participated(0));
            h.sources.book(0, (40, "100"), (60, "100"), open(0) + 1100);
            h.sources.seq[0] += 1;
            h.sources.kalshi(
            &format!(r#"{{"type":"orderbook_snapshot","sid":1,"seq":{},"msg":{{"market_ticker":"{}","yes_dollars_fp":[["0.40","100"]],"no_dollars_fp":[]}}}}"#, h.sources.seq[0], ticker(1)),
            open(0) + 1200,
        );
            if loss == "gap" {
                let token = h.sources.worker.tokens()[source::Stream::Book as usize];
                h.sources.seq[0] += 2;
                let bytes = format!(
                    r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{}","side":"no","price_dollars":"0.40","delta_fp":"1"}}}}"#,
                    h.sources.seq[0],
                    ticker(0)
                );
                h.sources
                    .feed(Provider::Kalshi, &bytes, open(0) + 1800)
                    .unwrap();
                assert_ne!(
                    h.sources.worker.tokens()[source::Stream::Book as usize],
                    token
                );
            } else {
                if loss == "overflow" {
                    for n in 0..crate::providers::PAPER_BOOK_CHANGES as u64 {
                        h.sources
                            .book(0, (60, "100"), (40, "100"), open(0) + 1201 + n / 16);
                    }
                }
                h.sources.book(0, (60, "100"), (40, "100"), open(0) + 1800);
            }
            h.read(open(0) + 2000);
            if loss == "none" {
                assert_eq!(h.bought(0), ("10".into(), "1".into()));
                assert_eq!(h.disconnects(), 0);
            } else {
                assert_eq!(h.bought(0), ("0".into(), "0".into()), "{loss}");
                assert_eq!(h.disconnects(), 1, "{loss}");
            }
        }
    }
    #[test]
    fn removing_the_last_ask_blocks_purchases_until_real_liquidity_returns() {
        let text = format!(
            r#"{{"format":2,"name":"Removed ask","inputs":[{}],"purchase_options":[{{"id":"buy","during":{{"start_seconds":1,"end_seconds":3}},"side":{{"type":"fixed","side":"yes"}},"when":{}}}]}}"#,
            ask_input("yes_ask", "yes"),
            compare("yes_ask", "at_most", "50", "contract_cents"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.sources.seq[0] += 1;
        h.sources.kalshi(
            &format!(r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{}","side":"no","price_dollars":"0.60","delta_fp":"-100"}}}}"#, h.sources.seq[0], ticker(0)),
            open(0) + 500,
        );
        h.read(open(0) + 500);
        h.read(open(0) + 1000);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        h.sources.book(0, (45, "100"), (60, "100"), open(0) + 1500);
        h.read(open(0) + 1500);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
    }
    /// Stop after this market on a quiet feed with no successor: the market's close is an input,
    /// so the run stops there.
    #[test]
    fn a_hold_maturing_before_close_is_evaluated_before_retirement() {
        let text = format!(
            r#"{{"format":2,"name":"Last interval","inputs":[{}],"purchase_options":[{{"id":"buy","side":{{"type":"fixed","side":"yes"}},"when":{{"type":"held_for","duration_seconds":1,"condition":{}}}}}]}}"#,
            ask_input("yes_ask", "yes"),
            compare("yes_ask", "less_than", "50", "contract_cents"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0, 1], None, 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.sources.book(1, (60, "100"), (40, "100"), 0);
        h.read(1000);
        h.read(open(0) + 200);
        let close = open(1);
        h.hold(open(0) + 200, close - 1500, 4000, |s, at| {
            s.book(0, (60, "100"), (40, "100"), at)
        });
        h.sources.book(0, (40, "100"), (60, "100"), close - 1100);
        h.read(close - 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        h.read(close + 200);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        assert_eq!(
            h.receipt(0).unwrap().attempt_virtual_ms,
            Some((close - 100).to_string())
        );
    }

    #[test]
    fn a_missed_opening_with_continuous_coverage_still_frees_the_expired_slot() {
        let text = rules(
            &[
                ask_input("yes_ask", "yes"),
                underlying_input("coinbase", "coinbase", "last_trade"),
            ]
            .join(","),
            "",
            "yes",
            &compare("yes_ask", "less_than", "5", "contract_cents"),
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0, 1], None, 0);
        h.sources.book(0, (60, "100"), (40, "100"), 0);
        h.sources.book(1, (60, "100"), (40, "100"), 0);
        h.sources.coinbase("97000", 0);
        h.sources.heartbeat(0);
        h.read(1000);
        h.read(open(0) + 200);
        h.hold(open(0) + 200, open(1) - 200, 4000, |s, at| {
            s.book(0, (60, "100"), (40, "100"), at);
            s.heartbeat(at);
        });
        h.read(open(1) + 6000);
        assert!(!h.participated(1));
        h.sources.list(&[1, 2], None, open(1) + 6500);
        h.sources.book(2, (60, "100"), (40, "100"), open(1) + 6500);
        h.sources.heartbeat(open(1) + 6500);
        h.read(open(1) + 7000);
        assert_ne!(h.state(), "stopped");
        assert!(
            h.driver
                .catalog(&h.stop)
                .unwrap()
                .iter()
                .any(|b| market_of(b) == Some(ticker(2).as_str()))
        );
    }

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
    fn an_overflow_discards_observations_and_initializes_only_the_current_price() {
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
        assert_eq!(coinbase(&h), 1);
        assert!(
            h.updates()
                .iter()
                .filter(|(_, stream, _, _)| *stream == source::Stream::Coinbase)
                .flat_map(|(_, _, updates, _)| updates)
                .all(|u| matches!(u.value, Some(source::ValueUpdate::Initialize(_))))
        );
        h.sources.matched("97500", 400);
        h.sources.heartbeat(450);
        h.read(500);
        assert_eq!(coinbase(&h), 2);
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
    /// stopped) takes nothing. The next read reports that provider's stream lost and drops its
    /// changes, and keeps what the other providers sent meanwhile.
    #[test]
    fn an_unreadable_view_loses_only_the_failed_provider() {
        let mut h = Live::new(Some(&yes_at_most_50()));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.coinbase("97000", 1100);
        h.sources.seq[2] += 2;
        assert!(h.sources.trade("match", "97001", 1200).is_err());
        h.sources.book(0, (45, "100"), (55, "100"), 1300);
        let view = h.sources.worker.snapshot(1300).unwrap();
        let unread = view.paper_frame(Some(&[]));
        let frame = h.sources.frame(1400, Some(&[]));
        let coinbase = source::Stream::Coinbase;
        assert_eq!(frame.lost, source::STREAMS.map(|s| s == coinbase));
        assert!(unread.unwrap().deferred);
        assert_eq!(frame.changes.len(), 1);
        assert_eq!(frame.changes[0].1, source::Stream::Book as usize);
        assert!(!frame.open[strategy::Source::Coinbase as usize]);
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
    /// Only Kalshi's own rollover is deferred across an opening: BRTI withdrawn just before it is
    /// a loss in the crossing read, and nothing is bought on the withdrawn value.
    #[test]
    fn brti_withdrawn_before_an_opening_is_lost_in_the_crossing_read() {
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
        h.sources.book(0, (45, "3"), (55, "100"), 0);
        h.sources.brti(0);
        h.sources.tick("91000", 0);
        h.read(open(0) - 1000);
        h.sources.seq[1] += 1;
        let withdrawn = format!(
            r#"{{"type":"cfbenchmarks_value_indexlist","sid":2,"seq":{},"msg":{{"index_ids":[]}}}}"#,
            h.sources.seq[1]
        );
        h.sources.kalshi(&withdrawn, open(0) - 300);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        assert_eq!(h.disconnects(), 1);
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
    /// A message received just after a read, in a millisecond that read already covered, holds
    /// the next read there. The live run (issue #99) restarted Kalshi on nearly every read when
    /// that held read stepped the clock back.
    #[test]
    fn a_message_received_just_after_a_read_does_not_restart_the_feed() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        for at in [1200, 2200, 3200] {
            // The fixture's clock runs ahead of wall time, so any receipt now is already covered.
            let decoding = h.sources.worker.receiving();
            h.sources
                .book(0, (35, "100"), (70, "100"), open(0) + at - 100);
            h.read(open(0) + at);
            drop(decoding);
            h.read(open(0) + at + 500);
        }
        assert_eq!(h.disconnects(), 0);
    }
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
        assert!(
            h.updates()
                .iter()
                .filter(
                    |(at, stream, _, _)| *at == open(0) + 5000 && *stream == source::Stream::Book
                )
                .flat_map(|(_, _, updates, _)| updates)
                .any(|u| matches!(u.value, Some(source::ValueUpdate::Initialize(_))))
        );
        assert!(
            h.updates()
                .iter()
                .flat_map(|(_, _, _, coverage)| coverage)
                .all(|c| c.end_ms <= open(0) + 5000 || c.start_ms >= open(0) + 5000)
        );
        // The clock steps back: nothing is submitted, and the next read counts a loss.
        let inputs = h.driver.log.len();
        h.read_with(open(0) + 7000, |f| f.now_utc -= 5000);
        assert_eq!(h.driver.log.len(), inputs);
        h.read(open(0) + 8000);
        assert_eq!(h.disconnects(), 2);
        assert_ne!(h.state(), "stopped");
    }
    #[test]
    fn rotation_keeps_the_opening_while_reference_data_is_pending() {
        let inputs: Vec<_> = (0..31)
            .map(|i| ask_input(&format!("ask_{i}"), "selected_side"))
            .chain([OPENING_INPUT.to_string()])
            .collect();
        let text = rules(
            &inputs.join(","),
            "",
            "yes",
            &compare("ask_0", "at_most", "5", "contract_cents"),
        );
        for loss in [false, true] {
            let mut h = Live::new(Some(&text));
            h.sources.list(&[0, 1], None, 0);
            h.read(1000);
            h.read(open(0) + 200);
            assert!(h.driver.context.epoch_ms > 0);
            assert!(h.participated(0));
            assert_eq!(h.bought(0), ("0".into(), "0".into()));
            h.sources.reference(&[0], "97000", 8000);
            h.sources.book(0, (3, "100"), (97, "100"), 8000);
            h.read_with(8200, |frame| frame.lost = [loss; 6]);
            assert_eq!(h.bought(0), ("10".into(), "1".into()));
        }
    }
    /// Decisions 10/11: 31 selected asks and an opening reference bind 63 per market, so two
    /// markets fit the evaluator's 128. Normally the run rotates at the next full opening.
    /// When that opening is missed (seen late) there is no
    /// boundary, and the next registration, which would not fit, rotates instead of overflowing.
    #[test]
    fn a_run_rotates_at_capacity_even_after_a_missed_opening() {
        let inputs: Vec<_> = (0..31)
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
            h.read(1000);
            h.read(open(0) + 200);
            h.sources.book(0, (60, "100"), (40, "100"), open(0) + 500);
            h.read(open(0) + 1000);
            h.sources.book(0, (61, "100"), (39, "100"), open(0) + 1100);
            h.read(open(0) + 1200);
            assert!(!h.observed.observed.is_empty());
            let previous_epoch = h.driver.context.epoch_ms;
            h.hold(open(0) + 1200, open(1) - 60_000, 300_000, |_, _| ());
            h.read(open(1) + if missed { 5500 } else { 200 });
            if missed {
                h.sources.list(&[1, 2], None, open(1) + 6000);
                h.read(open(1) + 6000);
            }
            assert!(
                h.driver.context.epoch_ms > previous_epoch,
                "missed {missed}"
            );
            // The driver resets on its next read. A rotated catalog may reuse binding ids, so no
            // number survives for a resent quote.
            h.read(open(1) + 7000);
            assert!(h.observed.observed.is_empty(), "missed {missed}");
            assert_ne!(h.state(), "stopped", "missed {missed}");
            assert_eq!(h.participated(1), !missed);
            let ready = open(1) + 8000;
            h.sources.reference(&[1], "97000", ready);
            h.sources.book(1, (3, "100"), (97, "100"), ready);
            h.read(ready + 200);
            if missed {
                assert!(!h.participated(1));
                assert_eq!(h.bought(1), ("0".into(), "0".into()));
            } else {
                assert_eq!(h.bought(1), ("10".into(), "1".into()));
                assert!(
                    h.receipt(1)
                        .unwrap()
                        .attempt_virtual_ms
                        .unwrap()
                        .parse::<u64>()
                        .unwrap()
                        >= ready
                );
            }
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
        assert_eq!(
            h.observed.wanted,
            [(ticker(0), h.observed.go_utc + open(1) as i64)]
        );
        let close = h.observed.go_utc + open(1) as i64;
        h.read_with(open(1) + 2000, |f| {
            f.results = vec![(ticker(0), strategy::Side::No, close + 1000, f.now_utc)]
        });
        assert!(h.engine.paper_summary(h.run).unwrap().pending_holdings);
        h.read_with(open(1) + 3000, |f| {
            f.results = vec![(ticker(0), strategy::Side::No, close, f.now_utc)]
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
        let mut frame = h.sources.frame(open(1) + 2000, None);
        frame.now_utc -= *BEHIND;
        let close = h.observed.go_utc + open(1) as i64;
        let reads = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let seen = reads.clone();
        let reply = check(Some(Arc::new(move |wanted: Option<&[Wanted]>| {
            let mut reads = seen.lock().unwrap();
            reads.push(wanted.unwrap().iter().map(|m| m.0.clone()).collect());
            let mut frame = frame.clone();
            // The read arrives on the third pass.
            if reads.len() >= 3 {
                frame.results = vec![(ticker(0), strategy::Side::No, close, frame.now_utc)];
            }
            Some(frame)
        })))
        .unwrap();
        assert_eq!(reply["run"]["pending_holdings"], false);
        assert_eq!(reads.lock().unwrap()[0], [ticker(0)]);
    }
    #[test]
    fn a_deferred_first_read_keeps_its_listener_without_advancing_time() {
        let mut h = Live::new(None);
        h.observed.reader = None;
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        let before = h.sources.worker.snapshot(1000).unwrap();
        h.sources.seq[0] += 1;
        h.sources.kalshi(
            &format!(r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{}","side":"no","price_dollars":"0.60","delta_fp":"-100"}}}}"#, h.sources.seq[0], ticker(0)),
            1100,
        );
        let frame = before.paper_frame(Some(&[])).unwrap();
        assert!(frame.deferred);
        let reader = Arc::downgrade(frame.reader.as_ref().expect("deferred read must listen"));
        h.observed.step(&mut h.driver, frame, &h.stop).unwrap();
        assert!(reader.upgrade().is_some());
        assert_eq!(h.driver.virtual_ms, 0);
        h.sources.book(0, (45, "100"), (60, "100"), 1200);
        let after = h.sources.frame(1200, Some(&[]));
        assert!(after.changes.iter().any(|(at, _, _)| *at == after.now_utc));
    }

    /// A verified schedule survives the first poll without seeding pre-Go price history.
    fn go_boundary(case: &str) {
        let loss = case == "loss";
        let mut sources = Sources::new();
        sources.list(&[0], (case == "changed_reference").then_some("97000"), 0);
        sources.book(0, (40, "100"), (60, "100"), 4800);
        if case == "previous_reader" {
            drop(sources.frame(4850, Some(&[])));
        }
        let mut peek = sources.frame(4900, None);
        let early = matches!(case, "ordinary" | "loss" | "pending_loss");
        let mut initial = early.then(|| sources.frame(4900, Some(&[])));
        if case == "changed_reference" {
            sources.reference(&[0], "97100", 4940);
        }
        sources.book(0, (60, "100"), (40, "100"), 4950);
        if case == "changed_reference" {
            initial = Some(sources.frame(4970, Some(&[])));
        }
        if case == "reference" {
            sources.reference(&[0], "97000", 5005);
        }
        sources.book(0, (40, "100"), (60, "100"), 5050);
        let mut initial = initial.unwrap_or_else(|| sources.frame(5100, Some(&[])));
        let mut first = sources.frame(5300, Some(&[]));
        if loss {
            first.lost = [true; 6];
        }
        if case == "late" {
            // Go arrives after opening while decoding is still before that boundary.
            peek.read_utc = peek.now_utc + 250;
        }
        let held = (case == "pending_loss").then(|| {
            peek.now_utc -= 50;
            initial.now_utc = peek.now_utc;
            for (at, _, _) in &mut initial.seeds {
                *at = initial.now_utc;
            }
            let mut held = initial.clone();
            held.read_utc = peek.read_utc + 250;
            held.seeds.clear();
            held.confirmations.clear();
            held.heard_utc[source::Stream::Book as usize] = None;
            held.lost[source::Stream::Book as usize] = true;
            held
        });
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let text = if case == "reference" {
            rules(
                &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
                "",
                "yes",
                &[
                    compare("yes_ask", "at_most", "50", "contract_cents"),
                    compare("opening", "at_least", "96000", "usd_per_btc"),
                ]
                .join(","),
            )
        } else {
            yes_at_most_50()
        };
        let version = save(&engine, &text);
        let caller = thread::current().id();
        let go_utc = peek.read_utc;
        let through = u64::try_from(first.now_utc - go_utc).unwrap();
        let held_read = AtomicBool::new(false);
        let mut state = NativePaper {
            observe: Some(Arc::new(move |wanted| {
                Some(if wanted.is_none() {
                    peek.clone()
                } else if thread::current().id() == caller {
                    initial.clone()
                } else if let Some(held) = &held
                    && !held_read.swap(true, Ordering::SeqCst)
                {
                    held.clone()
                } else {
                    first.clone()
                })
            })),
            ..NativePaper::default()
        };
        let request = json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000d","version_id":version.to_string(),"settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}});
        let reply = dispatch(
            engine.clone(),
            &mut state,
            decode_request(&request).unwrap(),
        )
        .unwrap();
        let run = reply["run"]["run_id"].as_str().unwrap().parse().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while engine
            .paper_summary(run)
            .unwrap()
            .virtual_frontier_ms
            .parse::<u64>()
            .unwrap()
            < through
        {
            assert!(
                Instant::now() < deadline,
                "observed playback did not reach its first read"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(state.stop(Instant::now() + Duration::from_secs(5)));
        let receipt = engine
            .paper_history(Some(run), None)
            .unwrap()
            .markets
            .into_iter()
            .find(|m| m.source_market_id == ticker(0));
        if loss || matches!(case, "late" | "pending_loss" | "changed_reference") {
            assert!(receipt.is_none_or(|r| !r.participated && r.attempt_count == "0"));
            assert_eq!(engine.paper_summary(run).unwrap().cash, "10000000000");
        } else {
            let receipt = receipt.unwrap();
            assert!(receipt.participated);
            assert_eq!(receipt.filled_quantity.as_deref(), Some("1"));
            let at = receipt.attempt_virtual_ms.unwrap().parse::<u64>().unwrap();
            assert_eq!(
                at,
                if early { 150 } else { 200 },
                "purchase preceded actual price/reference initialization"
            );
        }
        assert_eq!(reply["run"]["go_utc_ms"], go_utc.to_string());
    }

    #[test]
    fn go_just_before_an_opening_preserves_the_schedule_and_queued_prices() {
        go_boundary("ordinary");
        go_boundary("loss");
    }
    #[test]
    fn go_applies_a_reference_first_seen_by_its_listener() {
        go_boundary("reference");
    }
    #[test]
    fn a_new_go_keeps_its_schedule_after_the_previous_reader_was_dropped() {
        go_boundary("previous_reader");
    }
    #[test]
    fn go_blocks_a_changed_reference_even_when_the_strategy_does_not_bind_it() {
        go_boundary("changed_reference");
    }
    #[test]
    fn go_after_open_cannot_use_an_older_processing_horizon_to_enter() {
        go_boundary("late");
    }
    #[test]
    fn go_retains_active_loss_while_a_pending_receipt_holds_its_horizon_before_go() {
        go_boundary("pending_loss");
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
            observe: Some(Arc::new(move |wanted: Option<&[Wanted]>| {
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
        let calls = calls.lock().unwrap();
        let caller_reads: Vec<_> = calls
            .iter()
            .filter_map(|(thread, read)| (*thread == here).then_some(*read))
            .collect();
        assert_eq!(caller_reads, [false, true]);
        drop(calls);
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
                    Arc::new(move |_: Option<&[Wanted]>| Some(frame.clone())) as Observe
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
        let mut stale = healthy.clone();
        stale.read_utc += HEARD_MS;
        assert_eq!(go(brti, Some(stale)), Err("kalshi_disconnected"));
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
        let yes = save(&engine, &yes_at_most_50());
        let mut opposite = Sources::new();
        opposite.list(&[0], None, 0);
        opposite.seq[0] += 1;
        opposite.kalshi(&format!(r#"{{"type":"orderbook_snapshot","sid":1,"seq":{},"msg":{{"market_ticker":"{}","yes_dollars_fp":[["0.40","10"]],"no_dollars_fp":[]}}}}"#, opposite.seq[0], ticker(0)), 1000);
        assert_eq!(
            go(yes, Some(opposite.frame(1500, None))),
            Err("kalshi_disconnected")
        );
        sources
            .feed(Provider::Kraken, r#"{"channel":"trade","type":"snapshot","data":[{"symbol":"BTC/USD","price":97000.5,"trade_id":13,"timestamp":"2026-11-30T00:00:00Z"}]}"#, 1800)
            .unwrap();
        assert_eq!(go(kraken, Some(sources.frame(1900, None))), Ok(()));
    }
    #[test]
    fn rolling_opening_reference_warms_up_and_buys() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
            r#"{"id":"opening_average","operation":"rolling_average","of":{"reference":"opening"},"lookback_seconds":2}"#,
            "yes",
            r#"{"type":"compare","left":{"reference":"opening"},"comparison":"at_least","right":{"reference":"opening_average"}}"#,
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], Some("97000"), 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), open(0) - 100);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        let binding = h.binding("opening", Some(0));
        assert!(h.updates().iter().any(|(_, stream, _, coverage)| {
            *stream == source::Stream::Metadata
                && coverage.iter().any(|c| {
                    c.binding_id == binding && c.end_ms >= open(0) && c.start_ms < open(0) - 2000
                })
        }));
    }

    #[test]
    fn a_late_opening_reference_warms_up_from_its_receipt_inside_the_same_window() {
        let text = rules(
            &[ask_input("yes_ask", "yes"), OPENING_INPUT.into()].join(","),
            r#"{"id":"opening_average","operation":"rolling_average","of":{"reference":"opening"},"lookback_seconds":2}"#,
            "yes",
            r#"{"type":"compare","left":{"reference":"opening"},"comparison":"at_least","right":{"reference":"opening_average"}}"#,
        );
        let mut h = Live::new(Some(&text));
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), 4900);
        h.read(5200);
        assert!(h.participated(0));
        h.sources.reference(&[0], "97000", 6000);
        h.read(6200);
        assert_eq!(h.bought(0), ("0".into(), "0".into()));
        h.hold(6200, 8400, 200, |s, at| {
            s.book(0, (40, "100"), (60, "100"), at)
        });
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        assert!(
            h.receipt(0)
                .unwrap()
                .attempt_virtual_ms
                .unwrap()
                .parse::<u64>()
                .unwrap()
                >= 8000
        );
        let binding = h.binding("opening", Some(0));
        let updates = h.updates();
        let coverage: Vec<_> = updates
            .iter()
            .flat_map(|(_, _, _, coverage)| coverage)
            .filter(|c| c.binding_id == binding)
            .collect();
        assert!(!coverage.is_empty());
        assert!(coverage.iter().all(|c| c.start_ms >= 6000));
    }

    #[test]
    fn a_final_result_received_before_an_opening_enforces_its_profit_target() {
        let mut sources = Sources::new();
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let version = save(&engine, &yes_at_most_50());
        let mut start = observed_start(version, sources.go() - *BEHIND);
        start.settings.limits.as_mut().unwrap().profit_target = Some(DOLLAR);
        let reply = engine.paper_start(start).unwrap();
        let driver = Driver::new(
            engine.clone(),
            reply.context.unwrap(),
            vec![],
            reply.summary.clone(),
            Scenario::default(),
        );
        let observed = Observed::new(&engine, &reply.summary).unwrap();
        sources.frame(0, Some(&[]));
        let mut h = Live {
            sources,
            run: driver.context.run_id,
            engine,
            driver,
            observed,
            stop: AtomicBool::new(false),
            _workspace: workspace,
        };
        let go = h.observed.go_utc;
        h.sources.list(&[0, 1], None, 0);
        h.sources.book(0, (40, "100"), (60, "100"), 0);
        h.sources.book(1, (60, "100"), (40, "100"), 0);
        h.read(1000);
        h.sources.book(0, (40, "100"), (60, "100"), open(0) - 100);
        h.read(open(0) + 200);
        assert_eq!(h.bought(0), ("10".into(), "1".into()));
        h.hold(open(0) + 200, open(1) + 200, 4000, |s, at| {
            s.book(1, (60, "100"), (40, "100"), at);
        });
        h.sources.list(&[1, 2], None, open(1) + 500);
        h.sources.book(2, (40, "100"), (60, "100"), open(1) + 500);
        h.read(open(1) + 700);
        h.hold(open(1) + 700, open(2) - 500, 4000, |s, at| {
            s.book(1, (60, "100"), (40, "100"), at);
            s.book(2, (40, "100"), (60, "100"), at);
        });
        h.sources.book(2, (40, "100"), (60, "100"), open(2) - 100);
        h.read_with(open(2) + 200, |frame| {
            frame.results.push((
                ticker(0),
                strategy::Side::Yes,
                go + open(1) as i64,
                go + open(2) as i64 - 100,
            ));
        });
        assert!(!h.participated(2));
        assert_eq!(h.bought(2), ("0".into(), "0".into()));
        assert!(h.receipt(0).unwrap().settled_net.is_some());
        let settlement = h
            .driver
            .log
            .iter()
            .position(|input| matches!(input.payload, Payload::Settlement(_)))
            .unwrap();
        let flushed = &h.driver.log[settlement - 1];
        assert_eq!(flushed.virtual_ms, h.driver.log[settlement].virtual_ms);
        assert!(matches!(
            flushed.payload,
            Payload::Advance | Payload::Source(_) | Payload::SourceBook { .. }
        ));
    }

    // Suggested production helper:
    // Frame::unavailable(last_source_utc: i64, elapsed: Duration) -> Frame.
    // NativePaper::begin calls it on Observe=None, anchored to its last frame/Instant.
    #[test]
    fn stop_after_market_advances_without_a_readable_source_owner() {
        let mut h = Live::new(None);
        h.sources.list(&[0], None, 0);
        h.sources.book(0, (35, "100"), (70, "100"), 0);
        h.read(open(0) - 1000);
        h.read(open(0) + 200);
        assert!(h.participated(0));
        h.engine
            .paper_control(h.run, Control::StopAfterMarket)
            .unwrap();
        let last = open(0) + 200;
        let frame = Frame::unavailable(
            h.observed.go_utc + last as i64,
            Duration::from_millis(open(1) + 1000 - last),
        );
        assert!(!frame.open.iter().any(|open| *open));
        h.observed.step(&mut h.driver, frame, &h.stop).unwrap();
        assert_eq!(h.state(), "stopped");
        assert!(
            h.driver
                .log
                .iter()
                .any(|i| i.virtual_ms == open(1) && matches!(i.payload, Payload::Advance))
        );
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
        let text = include_str!("../../../examples/learning.json");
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
        let text = include_str!("../../../examples/learning.json");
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
        let text = include_str!("../../../examples/learning.json");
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
    fn a_driver_that_panicked_shows_in_the_next_snapshot() {
        let workspace = Workspace::new();
        let engine = Arc::new(Engine::open(workspace.0.join("session.sqlite")).unwrap());
        let text = include_str!("../../../examples/learning.json");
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
        let thread = thread::spawn(|| std::panic::resume_unwind(Box::new(())));
        while !thread.is_finished() {
            thread::sleep(Duration::from_millis(1));
        }
        state.playback = Some(Playback {
            run_id: id,
            stop: state.stop_signal(),
            error: Arc::new(Mutex::new(None)),
            thread: Some(thread),
        });
        let snapshot =
            dispatch(engine, &mut state, Request::Snapshot { version_id: None }).unwrap();
        // The command's poll loop ends on this, then exits non-zero.
        assert_eq!(snapshot["playback_error"], "unconfirmed");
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
            // Only `--paper-run` restarts continue a daily account.
            json!({"operation":"start","origin":"observed","start_uuid":"00000000-0000-4000-8000-00000000000b","version_id":"1","continues_run_id":"1","settings":{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}}),
        ] {
            assert!(decode(&body).is_err());
        }
        assert!(decode(&json!("raw-string")).is_err());
        assert!(decode(&json!({"operation":"evidence","run_id":"1","paper_market_id":"2","before_evidence_id":"3"})).is_ok());
    }

    const RUN_SETTINGS: &str = r#"{"quantity":"1","minimum_price":"0","maximum_price":"100","starting_balance":"100","maximum_loss":"10","profit_target":null,"resume_next_day":false}"#;
    /// `--paper-run` on these files, with every request going through the window's dispatch
    /// (Stop after market fenced first, as the command does) and `observe` as the sources. The
    /// operator touches the stop file once a snapshot or settlement check reports the run as
    /// `stop_when` wants (any run, for `any`). The first `busy` stop requests are fenced and then refused, as a busy engine
    /// does. Returns the outcome, the sources connected and each paper request in order.
    #[allow(clippy::too_many_arguments)]
    fn headless(
        engine: &Result<Arc<Engine>, String>,
        workspace: &std::path::Path,
        [strategy, settings]: [&str; 2],
        observe: Observe,
        mut connect: impl FnMut(strategy::Source) -> Result<(), String>,
        refused: Option<&str>,
        mut busy: usize,
        stop_when: fn(&Value) -> bool,
    ) -> (Result<Value, String>, Vec<strategy::Source>, Vec<String>) {
        let files = [
            workspace.join("strategy.json"),
            workspace.join("settings.json"),
        ];
        std::fs::write(&files[0], strategy).unwrap();
        std::fs::write(&files[1], settings).unwrap();
        let mut state = NativePaper {
            observe: Some(observe),
            ..NativePaper::default()
        };
        let stop = workspace.join(STOP_FILE);
        let mut connected = Vec::new();
        let mut requests = Vec::new();
        let result = paper_run(
            workspace,
            engine,
            &files,
            &mut |_, source| {
                connected.push(source);
                connect(source)
            },
            &|| refused.map(str::to_owned),
            &mut |request| {
                let name = format!("{request:?}");
                let name = name.split([' ', '{']).next().unwrap().to_owned();
                requests.push(if name == "Start" {
                    format!("Start stop_file={}", stop.exists())
                } else {
                    name.clone()
                });
                let engine = engine.as_ref().unwrap();
                if let Request::StopAfterMarket { run_id } = &request {
                    engine.fence_paper_control(*run_id, Control::StopAfterMarket)?;
                    if busy > 0 {
                        busy -= 1;
                        return Err(Failure::new("busy"));
                    }
                }
                let reply = dispatch(engine.clone(), &mut state, request);
                if matches!(name.as_str(), "Snapshot" | "CheckSettlement")
                    && reply.as_ref().is_ok_and(stop_when)
                {
                    std::fs::write(&stop, "").unwrap();
                    if name == "CheckSettlement" {
                        requests.push("Stopped".into());
                    }
                }
                reply
            },
        );
        state.stop(Instant::now() + Duration::from_secs(5));
        if result.is_ok() {
            finished(workspace).unwrap();
        }
        (result, connected, requests)
    }
    /// The stop file, once touched, ended a wait for a result before it asked again.
    fn asked_no_more(requests: &[String]) {
        let stopped = requests.iter().position(|r| r == "Stopped").unwrap();
        let after = &requests[stopped..];
        assert!(!after.iter().any(|r| r == "CheckSettlement"), "{after:?}");
    }
    /// Sources that deliver `frame` after `late` empty reads.
    fn after(late: usize, frame: Frame) -> Observe {
        let reads = std::sync::atomic::AtomicUsize::new(0);
        Arc::new(move |_: Option<&[Wanted]>| {
            (reads.fetch_add(1, Ordering::SeqCst) >= late).then(|| frame.clone())
        })
    }
    /// Sources `BEHIND` the real clock, as `Live` runs them: Go is a second before market 0 opens
    /// with YES at 35, the run's first read crosses that opening, and each later read moves a
    /// minute with the books refreshed. Market 0's final YES result is read from read `result` on.
    fn moving(result: u64) -> Observe {
        let mut sources = Sources::new();
        sources.list(&[0, 1], None, 0);
        let state = Mutex::new((sources, 0_u64));
        Arc::new(move |wanted: Option<&[Wanted]>| {
            let (sources, reads) = &mut *state.lock().unwrap();
            *reads += 1;
            let at = match *reads {
                1 => open(0) - 1000,
                n => open(0) + 200 + (n - 2) * 60_000,
            };
            for n in [0, 1] {
                sources.book(n, (35, "100"), (70, "100"), at);
            }
            let fixture: Option<Vec<Wanted>> =
                wanted.map(|w| w.iter().map(|(t, c)| (t.clone(), c + *BEHIND)).collect());
            let mut frame = sources.frame(at, fixture.as_deref());
            behind(&mut frame);
            frame.read_utc -= *BEHIND;
            if *reads >= result {
                for (ticker, close) in wanted.unwrap_or_default() {
                    let receipt = frame.now_utc;
                    frame
                        .results
                        .push((ticker.clone(), strategy::Side::Yes, *close, receipt));
                }
            }
            Some(frame)
        })
    }
    fn any(_: &Value) -> bool {
        true
    }
    /// Sources `BEHIND` the real clock like `moving`, with Kalshi listing the current and next
    /// market as time moves and YES at 35 in each; every wanted result is out, won by `winner`.
    pub(crate) fn rolling(winner: strategy::Side) -> Observe {
        let mut sources = Sources::new();
        sources.list(&[0, 1], None, 0);
        let state = Mutex::new((sources, 0_u64, 0));
        Arc::new(move |wanted: Option<&[Wanted]>| {
            let (sources, reads, listed) = &mut *state.lock().unwrap();
            *reads += 1;
            // Each opening is read just after it, as `moving` reads market 0's.
            let at = match *reads {
                1 => open(0) - 1000,
                n => open(0) + 200 + (n - 2) * 60_000,
            };
            let n = (at.saturating_sub(open(0)) / WINDOW as u64) as i64;
            if n != *listed {
                // The closed market retires before its successor's successor is listed.
                sources.frame(at, None);
                sources.list(&[n, n + 1], None, at);
                *listed = n;
            }
            for n in [n, n + 1] {
                sources.book(n, (35, "100"), (70, "100"), at);
            }
            let fixture: Option<Vec<Wanted>> =
                wanted.map(|w| w.iter().map(|(t, c)| (t.clone(), c + *BEHIND)).collect());
            let mut frame = sources.frame(at, fixture.as_deref());
            behind(&mut frame);
            frame.read_utc -= *BEHIND;
            for (ticker, close) in wanted.unwrap_or_default() {
                let receipt = frame.now_utc;
                frame
                    .results
                    .push((ticker.clone(), winner, *close, receipt));
            }
            Some(frame)
        })
    }
    /// The engine and its run's context, as last read before an input.
    type LastRead = Arc<Mutex<Option<(std::sync::Weak<Engine>, InputContext)>>>;
    /// The forced feed failure of decision 4 (issue #99): a Kalshi loss for the run arrives while
    /// the engine is still recording a purchase, as a feed drop during a busy moment does. Each of
    /// the first `losses` purchases meets one; `answer` false also loses their venue replies.
    struct LossDuringPurchase {
        venue: Box<dyn Venue>,
        run: LastRead,
        losses: usize,
        answer: bool,
    }
    impl Venue for LossDuringPurchase {
        fn submit(&mut self, order: &Order) -> Option<Fill> {
            let fill = self.venue.submit(order);
            if self.losses > 0 {
                self.losses -= 1;
                let (engine, context) = self.run.lock().unwrap().clone().unwrap();
                let token = context.tokens[source::Stream::Book as usize];
                let loss = Input {
                    context,
                    ordinal: 0,
                    virtual_ms: 0,
                    payload: Payload::Source(source::Envelope {
                        clock: source::Clock {
                            at_ms: 0,
                            receipt_ms: 0,
                            received_through_ms: 0,
                            completed_frontier_ms: 0,
                        },
                        provider_identity: None,
                        provider_time_utc: None,
                        event: source::SourceEvent::Connection {
                            provider: source::Provider::Kalshi,
                            token,
                            state: source::Connection::Disconnected,
                        },
                    }),
                };
                let refused = engine.upgrade().unwrap().paper_input(loss).unwrap_err();
                assert_eq!(refused.code, "busy");
            }
            fill.filter(|_| self.answer)
        }
        fn sell(&mut self, order: &Order) -> Option<Fill> {
            self.venue.sell(order).filter(|_| self.answer)
        }
        fn lookup(&mut self, id: &str) -> Option<(Order, Fill)> {
            self.venue.lookup(id).filter(|_| self.answer)
        }
    }
    /// An engine whose purchases meet `LossDuringPurchase`, and `observe` read for it.
    fn losing(
        workspace: &std::path::Path,
        losses: usize,
        answer: bool,
        observe: Observe,
    ) -> (Result<Arc<Engine>, String>, Observe) {
        let run = Arc::new(Mutex::new(None));
        let venue_run = run.clone();
        let engine = Engine::open_with_venue(workspace.join("session.sqlite"), move |venue| {
            Box::new(LossDuringPurchase {
                venue,
                run: venue_run,
                losses,
                answer,
            })
        })
        .map(Arc::new);
        let reader = engine.clone().unwrap();
        let observe: Observe = Arc::new(move |wanted: Option<&[Wanted]>| {
            if let Some(id) = reader.paper_latest().ok().flatten()
                && let Ok(context) = reader.paper_context(id.run_id.parse().unwrap())
            {
                *run.lock().unwrap() = Some((Arc::downgrade(&reader), context));
            }
            observe(wanted)
        });
        (engine, observe)
    }
    /// Each run's history rows, by run id.
    fn markets(report: &Value) -> Vec<(String, Value)> {
        report["earlier_runs"]
            .as_array()
            .unwrap()
            .iter()
            .chain([report])
            .flat_map(|run| run["history"].as_array().unwrap())
            .flat_map(|page| page["page"]["markets"].as_array().unwrap().clone())
            .map(|m| (m["run_id"].as_str().unwrap().to_owned(), m))
            .collect()
    }
    fn kalshi_frame() -> Frame {
        let mut sources = Sources::new();
        sources.list(&[0], None, 0);
        sources.book(0, (35, "100"), (70, "100"), 0);
        sources.frame(1000, None)
    }
    fn coinbase_average() -> String {
        rules(
            &[
                ask_input("no_ask", "no"),
                underlying_input("coinbase", "coinbase", "last_trade"),
            ]
            .join(","),
            r#"{"id":"coinbase_average","operation":"rolling_average","of":{"reference":"coinbase"},"lookback_seconds":30}"#,
            "no",
            &[
                r#"{"type":"compare","left":{"reference":"coinbase"},"comparison":"at_most","right":{"reference":"coinbase_average"}}"#.to_string(),
                compare("no_ask", "at_most", "40", "contract_cents"),
            ]
            .join(","),
        )
    }

    /// Two structurally different strategy files run through the same command: each is saved,
    /// its own sources connected, an observed run started, and the stop file left by an earlier
    /// run is removed first; touching it stops the run and returns the engine's summary and
    /// history.
    #[test]
    fn paper_run_runs_any_valid_strategy_file_until_the_stop_file() {
        let coinbase = {
            let mut sources = Sources::new();
            sources.list(&[0], None, 0);
            sources.book(0, (35, "100"), (70, "100"), 0);
            sources.coinbase("90000", 500);
            sources.heartbeat(600);
            sources.frame(1000, None)
        };
        for (text, frame, wanted) in [
            (
                include_str!("../../../examples/learning.json").to_owned(),
                kalshi_frame(),
                vec![strategy::Source::Kalshi],
            ),
            (
                coinbase_average(),
                coinbase,
                vec![strategy::Source::Kalshi, strategy::Source::Coinbase],
            ),
        ] {
            let workspace = Workspace::new();
            let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
            std::fs::write(workspace.0.join(STOP_FILE), "").unwrap();
            let (result, connected, requests) = headless(
                &engine,
                &workspace.0,
                [&text, RUN_SETTINGS],
                after(0, frame),
                |_| Ok(()),
                None,
                0,
                any,
            );
            let report = result.unwrap();
            assert_eq!(connected, wanted);
            assert_eq!(
                requests,
                [
                    "Start stop_file=false",
                    "Snapshot",
                    "StopAfterMarket",
                    "Snapshot",
                    "History"
                ]
            );
            let run = &report["summary"]["run"];
            assert_eq!(run["control_state"], "stopped");
            assert!(run["error_code"].is_null());
            assert_eq!(report["summary"]["origin"], "observed_kalshi");
            assert_eq!(report["history"][0]["kind"], "history");
            // The run uses the file exactly as written, through the engine's own Save.
            let version_id = run["strategy_version_id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            let Ok(metten_engine::StrategyResponse::Detail { version }) = engine
                .as_ref()
                .unwrap()
                .strategies(metten_engine::StrategyRequest::Detail { version_id })
            else {
                panic!("saved version")
            };
            assert_eq!(version.json.as_deref(), Some(text.as_str()));
        }
    }
    #[test]
    fn paper_run_refuses_a_series_that_cannot_run_before_connecting_anything() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let hourly = include_str!("../../../examples/learning.json").replacen(
            '{',
            r#"{"series":"KXBTCD","#,
            1,
        );
        let (result, connected, requests) = headless(
            &engine,
            &workspace.0,
            [&hourly, RUN_SETTINGS],
            after(0, kalshi_frame()),
            |_| Ok(()),
            None,
            0,
            any,
        );
        let error = result.unwrap_err();
        assert!(
            error.starts_with("paper run not started: Hourly series"),
            "{error}"
        );
        assert!(connected.is_empty() && requests.is_empty());
    }
    /// A feed that is merely late is waited for: Go is retried until the data arrives.
    #[test]
    fn paper_run_waits_for_a_late_feed() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let text = yes_at_most_50();
        let (result, _, requests) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            after(3, kalshi_frame()),
            |_| Ok(()),
            None,
            0,
            any,
        );
        assert_eq!(
            result.unwrap()["summary"]["run"]["control_state"],
            "stopped"
        );
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("Start")).count(),
            4
        );
    }
    /// A stop file noticed while the engine is busy with the run's own input is asked again on
    /// the next poll; the run still stops cleanly.
    #[test]
    fn paper_run_retries_a_stop_the_busy_engine_refused() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let text = yes_at_most_50();
        let (result, _, requests) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            after(0, kalshi_frame()),
            |_| Ok(()),
            None,
            2,
            any,
        );
        let report = result.unwrap();
        assert_eq!(report["summary"]["run"]["control_state"], "stopped");
        assert!(requests.iter().filter(|r| *r == "StopAfterMarket").count() >= 2);
    }
    /// A stop with a holding in the last market asks for its result, as the window's Check
    /// remaining outcomes does, until it arrives: the printed summary and history are final.
    #[test]
    fn paper_run_settles_the_last_market_before_printing() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let text = yes_at_most_50();
        let (result, _, requests) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            moving(25),
            |_| Ok(()),
            None,
            0,
            any,
        );
        let report = result.unwrap();
        assert_eq!(report["summary"]["run"]["pending_holdings"], false);
        let market = &report["history"][0]["page"]["markets"][0];
        assert_eq!(market["source_market_id"], ticker(0));
        assert_eq!(market["filled_quantity"], "1");
        assert!(!market["settled_net"].is_null());
        assert!(requests.iter().any(|r| r == "CheckSettlement"));
    }
    /// One process on `workspace`, from opening its engine to its end as the command ends. `change`
    /// sees the name of each request and its reply, and gives the reply the command gets.
    fn process(
        workspace: &std::path::Path,
        signal: &AtomicBool,
        observe: Observe,
        refused: &dyn Fn() -> Option<String>,
        mut change: impl FnMut(&str, Result<Value, Failure>) -> Result<Value, Failure>,
    ) -> (Result<Value, String>, Vec<String>) {
        let files = ["strategy.json", "settings.json"].map(|name| workspace.join(name));
        std::fs::write(&files[0], yes_at_most_50()).unwrap();
        std::fs::write(&files[1], RUN_SETTINGS).unwrap();
        let engine = Engine::open(workspace.join("session.sqlite")).map(Arc::new);
        let state = Mutex::new(NativePaper {
            observe: Some(observe),
            ..NativePaper::default()
        });
        let mut requests = Vec::new();
        let result = paper_run_with_stop(
            workspace,
            &engine,
            &files,
            signal,
            &mut |_, _| Ok(()),
            refused,
            &mut |request| {
                let name = format!("{request:?}");
                let name = name.split([' ', '{']).next().unwrap().to_owned();
                let reply = route_request(engine.as_ref().unwrap(), &state, request);
                requests.push(name);
                change(requests.last().unwrap(), reply)
            },
        );
        NativePaper::stop_owner(&state, Instant::now() + Duration::from_secs(5));
        engine.unwrap().stop_and_save().unwrap();
        if result.is_ok() {
            finished(workspace).unwrap();
        }
        (result, requests)
    }
    fn holds(reply: &Result<Value, Failure>) -> bool {
        let reply = reply.as_ref();
        reply.is_ok_and(|r| r["run"]["pending_holdings"] == true)
    }
    /// Run 1 of `workspace` and the last run's id.
    fn runs(workspace: &std::path::Path) -> (RunSummary, String) {
        let engine = Engine::open(workspace.join("session.sqlite")).unwrap();
        let last = engine.paper_latest().unwrap().unwrap().run_id;
        (engine.paper_summary(1).unwrap(), last)
    }
    /// A start a person makes: it settles run 1's holding, trades in run `run`, and is stopped.
    fn trades_again(workspace: &std::path::Path, run: &str) -> RunSummary {
        let stop = workspace.join(STOP_FILE);
        let (result, requests) = process(
            workspace,
            &AtomicBool::new(false),
            moving(1),
            &|| None,
            |name, reply| {
                if name == "Start" {
                    assert!(!stop.exists());
                }
                if name == "Snapshot" {
                    std::fs::write(&stop, "").unwrap();
                }
                reply
            },
        );
        assert_eq!(result.unwrap()["summary"]["run"]["run_id"], run);
        assert!(requests.iter().any(|r| r == "Start"));
        let (first, last) = runs(workspace);
        assert!(!first.pending_holdings);
        assert_eq!(last, run);
        first
    }
    /// Issue #142: a stop whose last result is still missing at the deadline ends without an error,
    /// so Docker does not start the bot again: asked for by the file or a signal, in an outage, in
    /// a closure, or while Kalshi answers but has no result. The next start settles the holding,
    /// once.
    #[test]
    fn a_stop_with_only_the_last_result_missing_is_final() {
        let case = |signalled: bool, wait: Option<&'static str>| {
            let workspace = Workspace::new();
            let stop = workspace.0.join(STOP_FILE);
            let signal = AtomicBool::new(false);
            let (result, requests) = process(
                &workspace.0,
                &signal,
                moving(u64::MAX),
                &|| None,
                |name, reply| match name {
                    "Snapshot" if signalled => {
                        signal.store(true, Ordering::SeqCst);
                        reply
                    }
                    "Snapshot" => {
                        std::fs::write(&stop, "").unwrap();
                        reply
                    }
                    "CheckSettlement" => wait.map_or(reply, |code| Err(Failure::new(code))),
                    _ => reply,
                },
            );
            let report = result.unwrap();
            assert_eq!(report["summary"]["run"]["pending_holdings"], true);
            assert_eq!(report["summary"]["run"]["control_state"], "stopped");
            assert!(requests.iter().any(|r| r == "CheckSettlement"));
            assert_eq!(stop.exists(), !signalled, "the command's handler leaves it");
            assert!(runs(&workspace.0).0.pending_holdings);
            let settled = trades_again(&workspace.0, "2");
            assert_eq!(trades_again(&workspace.0, "3").cash, settled.cash);
        };
        let case = &case;
        thread::scope(|all| {
            for signalled in [false, true] {
                for wait in [None, Some(OUTAGE), Some(OUTAGE_AFTER_REFUSAL), Some(CLOSED)] {
                    all.spawn(move || case(signalled, wait));
                }
            }
        });
    }
    /// The same wait still ends as an error for a refused key, a database fault, or without a stop.
    #[test]
    fn a_missing_last_result_hides_no_fault() {
        for fault in ["key", "storage", "no stop"] {
            let workspace = Workspace::new();
            let stop = workspace.0.join(STOP_FILE);
            let refused = std::cell::Cell::new(false);
            let (result, _) = process(
                &workspace.0,
                &AtomicBool::new(false),
                moving(u64::MAX),
                &|| refused.get().then(|| "key refused".into()),
                |name, reply| match name {
                    "Snapshot" if fault == "no stop" => {
                        // Its daily loss limit ended the day.
                        let mut reply = reply?;
                        reply["run"]["control_state"] = "stopped".into();
                        reply["run"]["pending_holdings"] = true.into();
                        reply["run"]["daily_risk"] =
                            json!({"stop_reason":"maximum_loss","resume_next_day":false});
                        Ok(reply)
                    }
                    "Snapshot" => {
                        std::fs::write(&stop, "").unwrap();
                        reply
                    }
                    "CheckSettlement" if fault == "no stop" => Err(Failure::new(CLOSED)),
                    "CheckSettlement" if fault == "key" => {
                        refused.set(true);
                        Err(Failure::new("kalshi_disconnected"))
                    }
                    "CheckSettlement" => Err(Failure::new("storage")),
                    _ => reply,
                },
            );
            let error = result.unwrap_err();
            let expected = match fault {
                "key" => "result was not out after 0 minutes: Kalshi not connected",
                "storage" => "paper run 1: storage",
                _ => "result was not out after 0 minutes: Kalshi had not published it",
            };
            assert!(error.ends_with(expected), "{error}");
            assert_eq!(stop.exists(), fault != "no stop");
        }
    }
    /// Issue #142: a stop is final. After an error or a crash that follows it, the start Docker
    /// makes opens no run: it settles the holding, or leaves it, and ends without an error. The
    /// start after that is a person's, and trades.
    #[test]
    fn a_stop_outlives_an_error_after_it() {
        for published in [true, false] {
            let workspace = Workspace::new();
            let stop = workspace.0.join(STOP_FILE);
            let signal = AtomicBool::new(false);
            let start = |observe, fails: bool| {
                process(&workspace.0, &signal, observe, &|| None, |name, reply| {
                    assert!(fails || name != "Start", "a new run");
                    if !holds(&reply) || !fails {
                        return reply;
                    }
                    std::fs::write(&stop, "").unwrap();
                    Err(Failure::new("storage"))
                })
            };
            let (result, _) = start(moving(u64::MAX), true);
            assert_eq!(result.unwrap_err(), "paper run 1: storage");
            // Docker's start fails too, and its next one does not.
            let (result, requests) = start(moving(u64::MAX), true);
            assert_eq!(result.unwrap_err(), "paper run not started: storage");
            assert_eq!(requests, ["CheckSettlement"]);
            let began = Instant::now();
            let (result, requests) = start(moving(if published { 1 } else { u64::MAX }), false);
            assert_eq!(result.unwrap(), json!({"earlier_runs": []}));
            assert!(requests.iter().all(|r| r == "CheckSettlement"));
            assert!(published || began.elapsed() >= GO_SETTLE_LIMIT);
            assert!(stop.exists());
            let (first, last) = runs(&workspace.0);
            assert_eq!((first.pending_holdings, last.as_str()), (!published, "1"));
            let settled = trades_again(&workspace.0, "2");
            assert!(!published || settled.cash == first.cash);
        }
    }
    /// An error without a stop: the next start trades, as Docker's restarts always did. So does a
    /// start on a workspace an older version stopped, which leaves only the stop file.
    #[test]
    fn a_start_trades_unless_an_unfinished_stop_came_before_it() {
        let workspace = Workspace::new();
        let (result, _) = process(
            &workspace.0,
            &AtomicBool::new(false),
            moving(u64::MAX),
            &|| None,
            |_, reply| {
                if holds(&reply) {
                    return Err(Failure::new("storage"));
                }
                reply
            },
        );
        assert_eq!(result.unwrap_err(), "paper run 1: storage");
        assert!(workspace.0.join(WORKING_FILE).exists());
        trades_again(&workspace.0, "2");
        // Whatever moment a kill comes at, `begin` or `finished` leaves one of these.
        for (stopped, working, finishing) in [
            (true, false, false),
            (false, true, false),
            (false, false, false),
            (true, true, true),
        ] {
            for (name, there) in [(STOP_FILE, stopped), (WORKING_FILE, working)] {
                let _ = std::fs::remove_file(workspace.0.join(name));
                if there {
                    std::fs::write(workspace.0.join(name), "").unwrap();
                }
            }
            assert_eq!(begin(&workspace.0), Ok(finishing));
            assert_eq!(workspace.0.join(STOP_FILE).exists(), finishing);
            assert!(workspace.0.join(WORKING_FILE).exists());
        }
        // A signal that came before the old stop file went is kept.
        std::fs::remove_file(workspace.0.join(STOP_FILE)).unwrap();
        let signal = AtomicBool::new(true);
        let (result, requests) = process(&workspace.0, &signal, moving(1), &|| None, |_, r| r);
        result.unwrap();
        assert!(!requests.iter().any(|r| r == "Start"));
        assert!(workspace.0.join(STOP_FILE).exists());
    }
    /// Issue #226: a stop whose file cannot be written for a moment is saved before the command
    /// ends with an error. If it never can be, the wait is short and the log says what follows.
    #[test]
    fn a_stop_file_that_cannot_be_written_is_tried_again_for_a_moment() {
        let workspace = Workspace::new();
        let file = workspace.0.join(STOP_FILE);
        // Nothing can be created through a link that leads nowhere.
        let block = || std::os::unix::fs::symlink("missing/file", &file).unwrap();
        block();
        let error = keep_stop(&workspace.0, Duration::from_millis(300)).unwrap_err();
        assert!(error.contains("a restart may undo this stop"), "{error}");

        std::fs::remove_file(&file).unwrap();
        let signal = AtomicBool::new(false);
        let (result, _) = process(
            &workspace.0,
            &signal,
            moving(u64::MAX),
            &|| None,
            |_, reply| {
                if !holds(&reply) {
                    return reply;
                }
                block();
                signal.store(true, Ordering::SeqCst);
                let blocked = file.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(600));
                    std::fs::remove_file(blocked).unwrap();
                });
                Err(Failure::new("storage"))
            },
        );
        assert_eq!(result.unwrap_err(), "paper run 1: storage");
        assert_eq!(begin(&workspace.0), Ok(true));
    }
    /// A holding the last run's wait left pending blocks every new start, so the next command
    /// asks for it first: settled, the new run starts; still pending, nothing starts.
    #[test]
    fn paper_run_settles_the_last_runs_pending_holding_before_go() {
        let text = yes_at_most_50();
        for result in [1, u64::MAX] {
            let workspace = Workspace::new();
            let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
            let run = |observe| {
                headless(
                    &engine,
                    &workspace.0,
                    [&text, RUN_SETTINGS],
                    observe,
                    |_| Ok(()),
                    None,
                    0,
                    // Only a run's snapshot: the stop file would end the wait for run 1's holding.
                    |s| s.get("playback_error").is_some(),
                )
            };
            run(moving(u64::MAX)).0.unwrap();
            let (outcome, _, requests) = run(moving(result));
            let engine = engine.as_ref().unwrap();
            let first = engine.paper_summary(1).unwrap();
            if result == 1 {
                outcome.unwrap();
                assert!(!first.pending_holdings);
                assert_eq!(engine.paper_latest().unwrap().unwrap().run_id, "2");
            } else {
                let error = outcome.unwrap_err();
                assert_eq!(
                    error,
                    "paper run not started: run 1's holding is still pending after 0 minutes: Kalshi had not published it"
                );
                assert!(first.pending_holdings);
                assert_eq!(engine.paper_latest().unwrap().unwrap().run_id, "1");
                assert!(!requests.iter().any(|r| r.starts_with("Start")));
            }
        }
    }
    /// The stop file ends the wait for the last run's holding before Go, and nothing starts.
    #[test]
    fn paper_run_stop_file_ends_the_wait_for_the_last_runs_holding() {
        let text = yes_at_most_50();
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let run = |stop_when| {
            headless(
                &engine,
                &workspace.0,
                [&text, RUN_SETTINGS],
                moving(u64::MAX),
                |_| Ok(()),
                None,
                0,
                stop_when,
            )
        };
        run(any).0.unwrap();
        // A settlement check's reply has no playback error field.
        let (outcome, _, requests) =
            run(|s| s.get("playback_error").is_none() && s["run"]["pending_holdings"] == true);
        // Clean, so Docker does not start the command again, which would delete the stop file.
        assert_eq!(outcome.unwrap(), json!({"earlier_runs": []}));
        assert!(workspace.0.join(STOP_FILE).exists());
        asked_no_more(&requests);
        assert!(!requests.iter().any(|r| r.starts_with("Start")));
    }
    /// Leaves run 1 in `dir` stopped with an unsettled holding: its market, and that market's close.
    pub(crate) fn leave_a_holding(dir: &std::path::Path) -> (String, i64) {
        let engine = Engine::open(dir.join("session.sqlite")).map(Arc::new);
        let text = yes_at_most_50();
        let (result, _, _) = headless(
            &engine,
            dir,
            [&text, RUN_SETTINGS],
            moving(u64::MAX),
            |_| Ok(()),
            None,
            0,
            any,
        );
        drop(result);
        let engine = engine.unwrap();
        let go: i64 = engine.paper_summary(1).unwrap().go_utc_ms.parse().unwrap();
        let held = engine.paper_unsettled(1, i64::MAX, None).unwrap();
        (held[0].0.clone(), go + held[0].2 as i64)
    }
    /// `observe` with Kalshi's live stream down from read `from` on, as the live run's source
    /// reported it at the close (issue #99); results read over HTTP still arrive.
    fn offline(from: u64, observe: Observe) -> Observe {
        let reads = std::sync::atomic::AtomicU64::new(0);
        Arc::new(move |wanted: Option<&[Wanted]>| {
            let read = reads.fetch_add(1, Ordering::SeqCst) + 1;
            observe(wanted).map(|mut frame| {
                frame.open[strategy::Source::Kalshi as usize] &= read < from;
                frame
            })
        })
    }
    /// Kalshi's stream drops before the close. Its result, read over HTTP, still settles the
    /// holding; without one, the holding is left open and the stop still ends without an error.
    /// Connect is asked at most once per 30 s, and one that fails does not end the wait.
    #[test]
    fn paper_run_settles_with_kalshi_down_or_leaves_the_holding() {
        let text = yes_at_most_50();
        for result in [18, u64::MAX] {
            let workspace = Workspace::new();
            let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
            let mut calls = 0;
            let (outcome, connected, _) = headless(
                &engine,
                &workspace.0,
                [&text, RUN_SETTINGS],
                offline(16, moving(result)),
                |_| {
                    calls += 1;
                    if calls == 1 {
                        Ok(())
                    } else {
                        Err("Kalshi unavailable".into())
                    }
                },
                None,
                0,
                any,
            );
            let run = engine.as_ref().unwrap().paper_latest().unwrap().unwrap();
            assert_eq!(run.control_state, "stopped");
            if result == 18 {
                let report = outcome.unwrap();
                assert_eq!(report["summary"]["run"]["pending_holdings"], false);
                let market = &report["history"][0]["page"]["markets"][0];
                assert_eq!(market["filled_quantity"], "1");
                assert!(!market["settled_net"].is_null());
            } else {
                let report = outcome.unwrap();
                assert_eq!(report["summary"]["run"]["pending_holdings"], true);
                assert!(run.pending_holdings);
                // Go's connect, then one reconnect across the whole wait.
                assert_eq!(connected, [strategy::Source::Kalshi; 2]);
            }
        }
    }
    /// `observe` with Kalshi's provider gone from read `from` on, as in the fifth live run (issue
    /// #99): its result reader goes with it, so nothing is read until `connect` starts Kalshi again.
    fn failed(
        from: u64,
        observe: Observe,
    ) -> (Observe, impl FnMut(strategy::Source) -> Result<(), String>) {
        let reads = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let restarted = Arc::new(AtomicBool::new(false));
        let (counted, back) = (reads.clone(), restarted.clone());
        let observe: Observe = Arc::new(move |wanted: Option<&[Wanted]>| {
            let read = counted.fetch_add(1, Ordering::SeqCst) + 1;
            observe(wanted).map(|mut frame| {
                if read >= from && !back.load(Ordering::SeqCst) {
                    frame.open[strategy::Source::Kalshi as usize] = false;
                    frame.results.clear();
                }
                frame
            })
        });
        let connect = move |source| {
            if source == strategy::Source::Kalshi && reads.load(Ordering::SeqCst) >= from {
                restarted.store(true, Ordering::SeqCst);
            }
            Ok(())
        };
        (observe, connect)
    }
    /// Kalshi's provider fails before the close and does not come back by itself, so its result
    /// is never read. The wait connects Kalshi again, as the window's Connect does, and the result
    /// published after the close settles the holding.
    #[test]
    fn paper_run_connects_kalshi_again_to_settle_after_it_failed_before_the_close() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let (observe, connect) = failed(16, moving(18));
        let (outcome, connected, _) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            connect,
            None,
            0,
            any,
        );
        let report = outcome.unwrap();
        assert_eq!(report["summary"]["run"]["pending_holdings"], false);
        let market = &report["history"][0]["page"]["markets"][0];
        assert_eq!(market["filled_quantity"], "1");
        assert!(!market["settled_net"].is_null());
        assert_eq!(connected, [strategy::Source::Kalshi; 2]);
    }
    /// Go naming the same disconnected source past the limit ends the wait with one line.
    #[test]
    fn paper_run_gives_up_on_a_source_that_never_arrives() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let text = yes_at_most_50();
        let started = Instant::now();
        let (result, _, requests) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            after(usize::MAX, kalshi_frame()),
            |_| Ok(()),
            None,
            0,
            any,
        );
        assert_eq!(
            result.unwrap_err(),
            format!(
                "paper run not started: no usable data from Kalshi for {} s",
                LATE_LIMIT.as_secs()
            )
        );
        assert!(started.elapsed() >= LATE_LIMIT);
        assert!(requests.iter().all(|r| r.starts_with("Start")));
    }
    /// `paper_run` on a first start whose every request `answer` answers, given how many came before.
    fn first_start(
        refused: &dyn Fn() -> Option<String>,
        mut answer: impl FnMut(u32) -> &'static str,
    ) -> Result<Value, String> {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let files = ["strategy.json", "settings.json"].map(|name| workspace.0.join(name));
        std::fs::write(&files[0], yes_at_most_50()).unwrap();
        std::fs::write(&files[1], RUN_SETTINGS).unwrap();
        let mut asked = 0;
        let mut paper = |request| {
            assert!(matches!(request, Request::Start { .. }), "{request:?}");
            asked += 1;
            assert!(asked < 8 * PAST_LIMIT, "still waiting");
            Err(Failure::new(answer(asked - 1)))
        };
        let connect = &mut |_: &'static strategy::MarketSeries, _| Ok(());
        paper_run(&workspace.0, &engine, &files, connect, refused, &mut paper)
    }
    /// Polls that outlast a first start's limit.
    const PAST_LIMIT: u32 = 2 * (LATE_LIMIT.as_millis() / RUN_POLL.as_millis()) as u32;
    /// However long an outage has lasted, a database fault or a refused key ends the wait at once.
    fn a_fault_or_a_refused_key_ends(wait: &'static str) {
        let result = first_start(&|| None, |n| if n < PAST_LIMIT { wait } else { "storage" });
        assert_eq!(result.unwrap_err(), "paper run not started: storage");
        let polls = std::cell::Cell::new(0);
        let refused = || (polls.get() > PAST_LIMIT).then(|| "key refused".to_owned());
        let result = first_start(&refused, |n| {
            polls.set(n + 1);
            wait
        });
        assert_eq!(result.unwrap_err(), "key refused");
    }
    #[test]
    fn a_fault_or_a_refused_key_ends_the_wait_in_an_outage() {
        a_fault_or_a_refused_key_ends(OUTAGE);
    }
    #[test]
    fn a_fault_or_a_refused_key_ends_the_wait_in_a_closure() {
        a_fault_or_a_refused_key_ends(CLOSED);
    }
    /// A refusal between outages or closures: only the time it lasts counts, and it still ends the
    /// start.
    fn a_refusal_between_still_ends(wait: &'static str) {
        let mut answered = 0;
        let result = first_start(&|| None, |n| {
            if n % 2 == 0 {
                answered += 1;
                "brti_disconnected"
            } else {
                wait
            }
        });
        assert!(result.unwrap_err().contains("no usable data from BRTI"));
        // The limit's worth of polls, not half of it: the waits between them did not count.
        assert!(answered > PAST_LIMIT / 3, "{answered}");
    }
    #[test]
    fn a_refusal_between_outages_still_ends_the_start() {
        a_refusal_between_still_ends(OUTAGE_AFTER_REFUSAL);
    }
    #[test]
    fn a_refusal_between_closures_still_ends_the_start() {
        a_refusal_between_still_ends(CLOSED);
    }
    /// The five minutes after an ordinary stop cannot be interrupted, so an outage does not extend
    /// them, as before.
    #[test]
    fn an_outage_does_not_extend_the_wait_after_an_ordinary_stop() {
        for (code, why) in [
            (OUTAGE, "Kalshi not connected"),
            (CLOSED, "Kalshi had not published it"),
        ] {
            let mut polls = 0;
            let waited = settle(
                1,
                &mut json!({"pending_holdings": true}),
                RUN_POLL * 2,
                None,
                None,
                &mut |_| Ok(()),
                &mut |_| {
                    polls += 1;
                    assert!(polls < 20, "no limit");
                    Err(Failure::new(code))
                },
            );
            assert_eq!(waited.unwrap(), Some(why));
        }
    }
    /// Each startup failure ends the command at once with one line saying why, before any run
    /// starts; a bad settings file is refused before the strategy is saved.
    #[test]
    fn paper_run_refuses_bad_files_missing_key_unavailable_sources_and_a_second_copy() {
        let text = yes_at_most_50();
        let coinbase = coinbase_average();
        let bad_settings =
            RUN_SETTINGS.replace(r#""maximum_price":"100""#, r#""maximum_price":"101""#);
        let missing = |source| {
            Err(if source == strategy::Source::Kalshi {
                "Kalshi credentials are missing. Save the configured key before connecting.".into()
            } else {
                String::new()
            })
        };
        let unavailable = |source| {
            if source == strategy::Source::Coinbase {
                Err("Coinbase unavailable".into())
            } else {
                Ok(())
            }
        };
        type Connect = fn(strategy::Source) -> Result<(), String>;
        let cases: [(&str, &str, Connect, Option<&str>, &str); 6] = [
            ("{", RUN_SETTINGS, |_| Ok(()), None, "strategy file"),
            (
                r#"{"format":2}"#,
                RUN_SETTINGS,
                |_| Ok(()),
                None,
                "strategy file rejected",
            ),
            (
                &text,
                &bad_settings,
                |_| Ok(()),
                None,
                "settings file rejected: range",
            ),
            (&text, "not json", |_| Ok(()), None, "settings file"),
            (
                &text,
                RUN_SETTINGS,
                missing,
                None,
                "Kalshi credentials are missing",
            ),
            (
                &coinbase,
                RUN_SETTINGS,
                unavailable,
                None,
                "Coinbase unavailable",
            ),
        ];
        for (strategy_text, settings, connect, refused, reason) in cases {
            let workspace = Workspace::new();
            let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
            let (result, _, requests) = headless(
                &engine,
                &workspace.0,
                [strategy_text, settings],
                after(0, kalshi_frame()),
                connect,
                refused,
                0,
                any,
            );
            let error = result.unwrap_err();
            assert!(error.contains(reason), "{error} lacks {reason}");
            assert!(!error.contains('\n'));
            assert!(requests.is_empty(), "{reason}: {requests:?}");
            if reason.starts_with("settings") {
                assert!(matches!(
                    engine.as_ref().unwrap().strategies(metten_engine::StrategyRequest::List { before_id: None }),
                    Ok(metten_engine::StrategyResponse::Versions { versions, .. }) if versions.is_empty()
                ));
            }
        }
        // Access refused while waiting for data ends the wait.
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let (result, _, _) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            after(usize::MAX, kalshi_frame()),
            |_| Ok(()),
            Some("kalshi access refused"),
            0,
            any,
        );
        assert_eq!(result.unwrap_err(), "kalshi access refused");
        // A second copy cannot open the same workspace.
        let second = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let (result, connected, requests) = headless(
            &second,
            &workspace.0,
            [&text, RUN_SETTINGS],
            after(0, kalshi_frame()),
            |_| Ok(()),
            None,
            0,
            any,
        );
        assert!(result.unwrap_err().starts_with("workspace unavailable"));
        assert!(connected.is_empty() && requests.is_empty());
    }

    /// A feed failure ends the first run with an engine error: without anyone touching it, the
    /// command starts a new run, which never buys the market the first one bought. Both runs are
    /// in the one printed document, the first under `earlier_runs`.
    #[test]
    fn paper_run_restarts_after_a_feed_failure_and_never_rebuys_a_market() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let (outcome, _, requests) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |s| s["run"]["run_id"] == "2" && s["run"]["pending_holdings"] == true,
        );
        let report = outcome.unwrap();
        let first = &report["earlier_runs"][0]["summary"]["run"];
        assert_eq!(first["run_id"], "1");
        assert_eq!(first["control_state"], "stopped");
        assert_eq!(report["earlier_runs"].as_array().unwrap().len(), 1);
        // Nobody asked the first run to stop.
        let second_go = requests
            .iter()
            .rposition(|r| r.starts_with("Start"))
            .unwrap();
        assert!(!requests[..second_go].contains(&"StopAfterMarket".to_owned()));
        let second = &report["summary"]["run"];
        assert_eq!(second["run_id"], "2");
        assert!(second["error_code"].is_null());
        assert_eq!(second["pending_holdings"], false);
        assert_eq!(
            requests
                .iter()
                .filter(|r| *r == "Start stop_file=false")
                .count(),
            2
        );
        let bought = |run: &str| -> Vec<String> {
            markets(&report)
                .into_iter()
                .filter(|(id, m)| id == run && m["attempt_state"] == "full")
                .map(|(_, m)| m["source_market_id"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(bought("1"), [ticker(0)]);
        // The second run started while market 0 was still open, so only the guard kept it out.
        let ms = |v: &Value| v.as_str().unwrap().parse::<i64>().unwrap();
        let (_, first_market) = markets(&report)
            .into_iter()
            .find(|(id, _)| id == "1")
            .unwrap();
        assert!(ms(&second["go_utc_ms"]) < ms(&first_market["close_utc_ms"]));
        assert!(!bought("2").is_empty());
        assert!(!bought("2").contains(&ticker(0)), "{:?}", bought("2"));
    }
    /// `yes_at_most_50` that sells once its bid is 3 or more below what it paid.
    fn with_a_stop_loss() -> String {
        let bid = ask_input("held_bid", "selected_side").replace("buyable_ask", "bid");
        let sell = compare("position_gain", "at_most", "-3", "contract_cents");
        let exits = format!(r#"],"exits":[{{"id":"stop_loss","when":{sell}}}],"measurements":["#);
        yes_at_most_50()
            .replacen(r#"],"measurements":["#, &exits, 1)
            .replacen(r#""inputs":["#, &format!(r#""inputs":[{bid},"#), 1)
    }
    /// A feed failure during the purchase stops a run that then holds a contract in a market still
    /// open. The command reopens that run, whose stop-loss sells the contract at the bid, before
    /// it starts the next run; the market's later result pays nothing.
    #[test]
    fn paper_run_reopens_a_stopped_runs_holding_and_its_exit_sells_it() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&with_a_stop_loss(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |s| s["run"]["run_id"] == "2",
        );
        let report = outcome.unwrap();
        let first = engine.as_ref().unwrap().paper_summary(1).unwrap();
        assert_eq!(
            (first.control_state.as_str(), first.pending_holdings),
            ("stopped", false)
        );
        let (_, market) = markets(&report)
            .into_iter()
            .find(|(id, _)| id == "1")
            .unwrap();
        assert_eq!(market["source_market_id"], ticker(0));
        assert_eq!(market["reason"], "exited");
        assert!(market["settled_net"].is_null());
        assert_eq!(market["exit"]["rule_id"], "stop_loss");
        assert_eq!(market["exit"]["price"], "30000000");
        // Bought at 35 with a 1.6 cent fee, sold at 30 with a 1.47 cent fee.
        assert_eq!(market["exit"]["net"], "-8070000");
        assert_eq!(first.cash, "9991930000");
        // It carried on in the same open market; the next run starts with that money.
        let second = &report["summary"]["run"];
        assert_eq!(second["run_id"], "2");
        assert_eq!(second["starting_balance"], first.cash);
    }
    /// A reopened run whose exit never fires ends at the close, and the result settles its holding.
    #[test]
    fn a_reopened_run_that_never_sells_ends_at_the_close_and_settles() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let text = with_a_stop_loss().replace("\"-3\"", "\"-30\"");
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |s| s["run"]["run_id"] == "2",
        );
        let report = outcome.unwrap();
        let (_, market) = markets(&report)
            .into_iter()
            .find(|(id, _)| id == "1")
            .unwrap();
        assert!(market.get("exit").is_none());
        assert_eq!(market["settled_net"], "63400000");
        let first = &report["earlier_runs"][0]["summary"]["run"];
        assert_eq!(first["control_state"], "stopped");
        let ms = |v: &Value| v.as_str().unwrap().parse::<i64>().unwrap();
        assert_eq!(
            ms(&first["go_utc_ms"]) + ms(&first["last_evaluated_through_ms"]),
            ms(&market["close_utc_ms"])
        );
    }
    /// `observe`, calling `then` once, before the first read that finds run 1 holding a contract:
    /// as it was first started, or `reopened` after it had stopped.
    fn once_held(
        engine: &Arc<Engine>,
        reopened: bool,
        observe: Observe,
        then: impl Fn() + Send + Sync + 'static,
    ) -> Observe {
        let engine = Arc::downgrade(engine);
        let (stopped, called) = (AtomicBool::new(false), AtomicBool::new(false));
        Arc::new(move |wanted| {
            if let Some(engine) = engine.upgrade()
                && let Ok(Some(run)) = engine.paper_latest()
                && run.pending_holdings
            {
                match run.control_state.as_str() {
                    "stopped" => stopped.store(true, Ordering::SeqCst),
                    "active"
                        if thread::current().name() == Some("metten-paper-playback")
                            && stopped.load(Ordering::SeqCst) == reopened
                            && !called.swap(true, Ordering::SeqCst) =>
                    {
                        then()
                    }
                    _ => (),
                }
            }
            observe(wanted)
        })
    }
    /// A holding of run 1 is paid once, by the first of two later starts, and never traded again.
    fn settles_once(workspace: &std::path::Path) {
        for run in ["2", "3"] {
            let first = trades_again(workspace, run);
            assert_eq!(
                (first.control_state.as_str(), first.cash.as_str()),
                ("stopped", "10063400000")
            );
        }
        let db = rusqlite::Connection::open(workspace.join("session.sqlite")).unwrap();
        for table in ["paper_settlements", "paper_attempts"] {
            let sql = format!("SELECT count(*) FROM {table} WHERE run_id=1");
            let rows: i64 = db.query_row(&sql, [], |r| r.get(0)).unwrap();
            assert_eq!(rows, 1, "{table}");
        }
    }
    /// Issue #192: one, two or all saves failing from a moment on end the command at once with the
    /// storage error, whether the run that holds a contract was reopened or not, and the run is
    /// not reported as running. The next start settles the holding once.
    #[test]
    fn a_run_whose_saves_fail_ends_at_once_and_settles_once_after_a_restart() {
        failed_saves(false);
    }
    #[test]
    fn a_reopened_run_whose_saves_fail_ends_at_once_and_settles_once_after_a_restart() {
        failed_saves(true);
    }
    fn failed_saves(reopened: bool) {
        faults::Faults::ready();
        for saves in [1, 2, usize::MAX] {
            let case = format!("reopened: {reopened}, failed saves: {saves}");
            let workspace = Workspace::new();
            let rolling = rolling(strategy::Side::Yes);
            let (engine, observe) = losing(&workspace.0, reopened.into(), true, rolling);
            let path = workspace.0.join("session.sqlite");
            let armed = Arc::new(Mutex::new(None));
            let arm = (faults::Faults::on(&path), armed.clone());
            let observe = once_held(engine.as_ref().unwrap(), reopened, observe, move || {
                *arm.1.lock().unwrap() = Some(Instant::now());
                arm.0.fail(saves);
            });
            let text = with_a_stop_loss().replace("\"-3\"", "\"-30\"");
            let (outcome, _, _) = headless(
                &engine,
                &workspace.0,
                [&text, RUN_SETTINGS],
                observe,
                |_| Ok(()),
                None,
                0,
                |_| false,
            );
            let took = armed.lock().unwrap().unwrap().elapsed();
            let error = outcome.unwrap_err();
            // A saved stop is found `unresolved` by the next check, an unsaved one is not.
            let named = error.contains("storage") || (reopened && error.contains("unresolved"));
            assert!(named, "{case}: {error}");
            assert!(took < GO_SETTLE_LIMIT / 3, "{case}: {took:?}");
            let engine = engine.unwrap();
            for run in [
                engine.paper_latest().unwrap().unwrap(),
                engine.paper_summary(1).unwrap(),
            ] {
                assert_eq!(run.control_state, "unresolved", "{case}");
                assert_eq!(run.error_code.as_deref(), Some("storage"), "{case}");
            }
            assert_eq!(
                engine.stop_and_save().is_err(),
                saves == usize::MAX,
                "{case}"
            );
            drop(engine);
            faults::Faults::on(&path).fail(0);
            settles_once(&workspace.0);
        }
    }
    /// A reopened run whose thread died without closing it is not one that is still watching its
    /// holding: the command ends at once with what ended the thread.
    #[test]
    fn a_reopened_run_whose_thread_died_is_not_waited_for() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let observe = once_held(engine.as_ref().unwrap(), true, observe, || {
            panic!("forced: the playback thread dies")
        });
        let text = with_a_stop_loss().replace("\"-3\"", "\"-30\"");
        let from = Instant::now();
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&text, RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |_| false,
        );
        assert_eq!(outcome.unwrap_err(), "paper run 1: unconfirmed");
        assert!(from.elapsed() < GO_SETTLE_LIMIT);
        engine.unwrap().stop_and_save().unwrap();
        settles_once(&workspace.0);
    }
    /// Issue #192, the second path: the stop of an ordinary run that holds nothing cannot be saved.
    /// The command ends with the storage error instead of waiting for a run that has ended.
    #[test]
    fn a_stop_that_cannot_be_saved_ends_the_command() {
        faults::Faults::ready();
        for saves in [1, 2, usize::MAX] {
            let workspace = Workspace::new();
            let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
            let faults = faults::Faults::on(&workspace.0.join("session.sqlite"));
            let files = ["strategy.json", "settings.json"].map(|name| workspace.0.join(name));
            std::fs::write(&files[0], yes_at_most_50()).unwrap();
            std::fs::write(&files[1], RUN_SETTINGS).unwrap();
            let mut state = NativePaper {
                observe: Some(after(0, kalshi_frame())),
                ..NativePaper::default()
            };
            let (from, mut asked) = (Instant::now(), false);
            let result = paper_run(
                &workspace.0,
                &engine,
                &files,
                &mut |_, _| Ok(()),
                &|| None,
                &mut |request| {
                    if from.elapsed() > Duration::from_secs(10) {
                        return Err(Failure::new("the command did not end"));
                    }
                    let reply = dispatch(engine.clone().unwrap(), &mut state, request);
                    if !asked
                        && reply
                            .as_ref()
                            .is_ok_and(|r| r["run"]["control_state"] == "waiting")
                    {
                        asked = true;
                        faults.fail(saves);
                        std::fs::write(workspace.0.join(STOP_FILE), "").unwrap();
                    }
                    reply
                },
            );
            state.stop(Instant::now() + Duration::from_secs(5));
            assert!(asked);
            let error = result.unwrap_err();
            assert!(
                error.starts_with("paper run 1 ended \"unresolved\": \"storage\""),
                "{saves}: {error}"
            );
        }
    }
    /// The cause of a storage error reaches the log in the database's own words, once however many
    /// saves it fails.
    #[test]
    fn the_log_names_the_databases_reason_once() {
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("paper::tests::a_stop_that_cannot_be_saved_ends_the_command")
            .output()
            .unwrap();
        assert!(child.status.success(), "{child:?}");
        let log = String::from_utf8(child.stderr).unwrap();
        let named: Vec<_> = (log.lines())
            .filter(|line| line.contains("disk I/O error"))
            .collect();
        assert_eq!(named, ["storage error: disk I/O error (SQLite code 10)"]);
    }
    /// A reopened run's first read is deferred, and Kalshi's book is lost before the second: the bid
    /// queued before that gap never sells its holding.
    #[test]
    fn a_reopened_run_never_sells_at_a_bid_from_before_a_gap() {
        let workspace = Workspace::new();
        let (command, all) = (std::thread::current().id(), rolling(strategy::Side::Yes));
        let state = Mutex::new((0, 0, Frame::default()));
        let gap: Observe = Arc::new(move |wanted| {
            let (begun, reads, last) = &mut *state.lock().unwrap();
            // The command's thread makes each playback's first read; the second one reopens run 1.
            if wanted == Some(&[]) && std::thread::current().id() == command {
                *begun += 1;
                if *begun == 2 {
                    return Some(Frame {
                        deferred: true,
                        ..Frame::default()
                    });
                }
            }
            if *begun != 2 || wanted.is_none() {
                return all(wanted);
            }
            *reads += 1;
            // Reads follow each other within the bid's lease, as they do live.
            if (2..6).contains(reads) {
                last.now_utc += 200;
                last.read_utc += 200;
                return Some(last.clone_state_snapshot());
            }
            let mut frame = all(wanted)?;
            let book = source::Stream::Book as usize;
            frame.epochs[book] += 1;
            frame.changes.retain(|(_, stream, _)| *stream != book);
            if *reads == 1 {
                // The deferred read began the queue, so the book sent before the gap is in it.
                let sent = frame.seeds.iter().filter(|(_, stream, _)| *stream == book);
                frame.changes.extend(sent.cloned());
            }
            frame.seeds.retain(|(_, stream, _)| *stream != book);
            *last = frame.clone_state_snapshot();
            Some(frame)
        });
        let (engine, observe) = losing(&workspace.0, 1, true, gap);
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&with_a_stop_loss(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |s| s["run"]["run_id"] == "2",
        );
        let report = outcome.unwrap();
        let (_, market) = markets(&report)
            .into_iter()
            .find(|(id, _)| id == "1")
            .unwrap();
        assert!(market.get("exit").is_none(), "{market}");
    }
    /// A run that ends on a feed failure and then settles past its daily profit target, with
    /// `resume_next_day` true, restarts the same UTC day still stopped for that day, with the
    /// money the first run ended with.
    #[test]
    fn paper_run_restarted_the_same_day_keeps_the_daily_stop_and_balance() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let settings = RUN_SETTINGS
            .replace(r#""profit_target":null"#, r#""profit_target":"0.5""#)
            .replace(r#""resume_next_day":false"#, r#""resume_next_day":true"#);
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), &settings],
            observe,
            |_| Ok(()),
            None,
            0,
            |s| s["run"]["run_id"] == "2" && s["run"]["daily_risk"]["stop_reason"].is_string(),
        );
        let report = outcome.unwrap();
        let first = engine.as_ref().unwrap().paper_summary(1).unwrap();
        // The first run's market settled with a profit past the target on its close day.
        let (_, won) = markets(&report)
            .into_iter()
            .find(|(id, _)| id == "1")
            .unwrap();
        assert_eq!(won["settled_net"], "63400000");
        let second = &report["summary"]["run"];
        assert_eq!(second["run_id"], "2");
        assert_eq!(second["starting_balance"], first.cash);
        assert_eq!(first.cash, "10063400000");
        assert_eq!(second["daily_risk"]["utc_day"], won["close_day"]);
        assert_eq!(second["daily_risk"]["settled_net"], "63400000");
        assert_eq!(second["daily_risk"]["stop_reason"], "daily_profit");
        // The second run opens no market before the next UTC day; the stop file then stops it.
        assert!(markets(&report).iter().all(|(id, _)| id != "2"));
        assert_eq!(second["control_state"], "stopped");
        assert_eq!(report["earlier_runs"].as_array().unwrap().len(), 1);
    }
    /// A fourth engine error within the hour ends the command non-zero with the reason.
    #[test]
    fn paper_run_stops_restarting_after_three_restarts_in_an_hour() {
        let workspace = Workspace::new();
        let (engine, observe) =
            losing(&workspace.0, usize::MAX, true, rolling(strategy::Side::Yes));
        let (outcome, _, _) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |_| false,
        );
        assert_eq!(
            outcome.unwrap_err(),
            "paper run 4 stopped by the engine: a feed loss while it was busy; not restarted: 3 restarts already in the last hour"
        );
        let engine = engine.as_ref().unwrap();
        assert_eq!(engine.paper_latest().unwrap().unwrap().run_id, "4");
        for run in 1..=4 {
            assert_eq!(engine.paper_summary(run).unwrap().control_state, "stopped");
        }
    }
    /// The same feed failure while a purchase's outcome is unknown leaves the run unresolved: it
    /// stays stopped and the command exits non-zero.
    #[test]
    fn paper_run_never_restarts_an_unresolved_run() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, false, rolling(strategy::Side::Yes));
        let (outcome, _, requests) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            |_| false,
        );
        let error = outcome.unwrap_err();
        assert!(
            error.starts_with("paper run 1 ended \"unresolved\""),
            "{error}"
        );
        let engine = engine.as_ref().unwrap();
        assert_eq!(engine.paper_latest().unwrap().unwrap().run_id, "1");
        assert_eq!(engine.paper_summary(1).unwrap().control_state, "unresolved");
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("Start")).count(),
            1
        );
        // Nor does the engine let a run continue it.
        let go = engine.paper_summary(1).unwrap().go_utc_ms.parse().unwrap();
        let mut start = observed_start(1, go);
        start.continues = Some(1);
        assert_eq!(
            engine.paper_start(start).unwrap_err().code,
            "continued_run_not_stopped"
        );
    }

    /// The same run settling past its profit target with `resume_next_day` false has ended its
    /// day: the command never restarts it, even though the engine stopped it.
    #[test]
    fn paper_run_never_restarts_a_run_whose_daily_limit_ended_the_day() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let settings = RUN_SETTINGS.replace(r#""profit_target":null"#, r#""profit_target":"0.5""#);
        let (outcome, _, requests) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), &settings],
            observe,
            |_| Ok(()),
            None,
            0,
            |_| false,
        );
        let report = outcome.unwrap();
        assert_eq!(report["earlier_runs"], json!([]));
        assert_eq!(report["summary"]["run"]["run_id"], "1");
        assert_eq!(
            report["summary"]["run"]["daily_risk"]["stop_reason"],
            "daily_profit"
        );
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("Start")).count(),
            1
        );
    }
    /// After a restart, Kalshi stays down for longer than a first Go waits. The command connects
    /// it again, as the window's Connect does, and starts the new run once data is back.
    #[test]
    fn paper_run_restart_waits_past_the_late_limit_and_connects_kalshi_again() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let reader = engine.clone().unwrap();
        // When the first run stopped and settled, and whether Kalshi was connected after that.
        let down = Arc::new(Mutex::new((None::<Instant>, false)));
        let gate = down.clone();
        let observe: Observe = Arc::new(move |wanted: Option<&[Wanted]>| {
            let mut down = gate.lock().unwrap();
            if down.0.is_none()
                && reader.paper_latest().ok().flatten().is_some_and(|r| {
                    r.run_id == "1" && r.control_state == "stopped" && !r.pending_holdings
                })
            {
                down.0 = Some(Instant::now());
            }
            let back = |at: Instant| at.elapsed() >= LATE_LIMIT + Duration::from_millis(500);
            if down.0.is_some_and(|at| !down.1 || !back(at)) {
                return None;
            }
            drop(down);
            observe(wanted)
        });
        let (outcome, connected, _) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            move |_| {
                let mut down = down.lock().unwrap();
                down.1 = down.0.is_some();
                Ok(())
            },
            None,
            0,
            |s| s["run"]["run_id"] == "2" && s["run"]["pending_holdings"] == true,
        );
        let report = outcome.unwrap();
        assert_eq!(report["summary"]["run"]["run_id"], "2");
        assert_eq!(report["earlier_runs"].as_array().unwrap().len(), 1);
        assert_eq!(connected, [strategy::Source::Kalshi; 2]);
    }
    /// Touching the stop file while the command waits for a stopped run's last result ends the
    /// wait: the operator's stop, so the command exits cleanly and starts no new run.
    #[test]
    fn paper_run_stop_file_ends_the_wait_after_an_engine_stop() {
        let workspace = Workspace::new();
        let feed = rolling(strategy::Side::Yes);
        let unpublished: Observe = Arc::new(move |wanted: Option<&[Wanted]>| {
            let mut frame = feed(wanted)?;
            frame.results.clear();
            Some(frame)
        });
        let (engine, observe) = losing(&workspace.0, 1, true, unpublished);
        let started = Instant::now();
        let (outcome, _, requests) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            |_| Ok(()),
            None,
            0,
            // A settlement check's reply has no playback error field.
            |s| s.get("playback_error").is_none() && s["run"]["pending_holdings"] == true,
        );
        let report = outcome.unwrap();
        assert_eq!(report["summary"]["run"]["run_id"], "1");
        assert_eq!(report["summary"]["run"]["pending_holdings"], true);
        assert_eq!(report["earlier_runs"], json!([]));
        assert_eq!(
            requests.iter().filter(|r| r.starts_with("Start")).count(),
            1
        );
        asked_no_more(&requests);
        assert!(started.elapsed() < GO_SETTLE_LIMIT + Duration::from_secs(10));
    }
    /// Three restarts within an hour block a fourth; once the oldest is an hour old, it is
    /// forgotten and a restart is allowed again.
    #[test]
    fn restarts_older_than_an_hour_are_forgotten() {
        let start = Instant::now();
        let mut restarts = Vec::new();
        for minute in [0, 10, 20] {
            assert!(restart_allowed(
                &mut restarts,
                start + Duration::from_secs(minute * 60)
            ));
        }
        assert!(!restart_allowed(
            &mut restarts,
            start + RESTART_WINDOW - Duration::from_secs(1)
        ));
        assert!(restart_allowed(&mut restarts, start + RESTART_WINDOW));
        assert!(!restart_allowed(
            &mut restarts,
            start + RESTART_WINDOW + Duration::from_secs(1)
        ));
        assert_eq!(restarts.len(), RESTARTS);
    }
    /// Quit just after a snapshot shows the run stopped with no error code, as a run Quit fenced
    /// shows: every request after it is refused, so the command ends as it always did on Quit,
    /// naming it, and never starts another run.
    #[test]
    fn paper_run_quit_after_the_run_stopped_never_restarts() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let files = [
            workspace.0.join("strategy.json"),
            workspace.0.join("settings.json"),
        ];
        std::fs::write(&files[0], yes_at_most_50()).unwrap();
        std::fs::write(&files[1], RUN_SETTINGS).unwrap();
        let mut state = NativePaper {
            observe: Some(observe),
            ..NativePaper::default()
        };
        let (mut quitting, mut starts) = (false, 0);
        let result = paper_run(
            &workspace.0,
            &engine,
            &files,
            &mut |_, _| Ok(()),
            &|| None,
            &mut |request| {
                if quitting {
                    return Err(Failure::new("quitting"));
                }
                starts += usize::from(format!("{request:?}").starts_with("Start"));
                let reply = dispatch(engine.clone().unwrap(), &mut state, request)?;
                quitting = reply["run"]["control_state"] == "stopped";
                Ok(reply)
            },
        );
        state.stop(Instant::now() + Duration::from_secs(5));
        assert_eq!(result.unwrap_err(), "paper run 1: quitting");
        assert_eq!(starts, 1);
    }

    /// A new command the same UTC day starts its own daily account: the earlier command's run
    /// ended its day on the profit target, and the new run still buys (issue #99 step 7).
    #[test]
    fn paper_run_a_new_command_the_same_day_is_not_blocked_by_an_earlier_daily_stop() {
        let workspace = Workspace::new();
        let engine = Engine::open(workspace.0.join("session.sqlite")).map(Arc::new);
        let settings = RUN_SETTINGS.replace(r#""profit_target":null"#, r#""profit_target":"0.5""#);
        let command = || {
            let (outcome, _, _) = headless(
                &engine,
                &workspace.0,
                [&yes_at_most_50(), &settings],
                rolling(strategy::Side::Yes),
                |_| Ok(()),
                None,
                0,
                |_| false,
            );
            outcome.unwrap()
        };
        let first = command();
        assert_eq!(
            first["summary"]["run"]["daily_risk"]["stop_reason"],
            "daily_profit"
        );
        let second = command();
        let run = &second["summary"]["run"];
        assert_eq!(run["run_id"], "2");
        assert_eq!(second["earlier_runs"], json!([]));
        let bought = |report: &Value, run: &str| {
            markets(report)
                .into_iter()
                .find(|(id, m)| id == run && m["attempt_state"] == "full")
                .unwrap()
                .1["close_day"]
                .clone()
        };
        assert_eq!(bought(&second, "2"), bought(&first, "1"));
    }
    /// Touching the stop file while a restart waits for a feed that is down ends the command
    /// cleanly with the stopped run's report and no new run.
    #[test]
    fn paper_run_stop_file_ends_a_restarts_wait_for_the_feed() {
        let workspace = Workspace::new();
        let (engine, observe) = losing(&workspace.0, 1, true, rolling(strategy::Side::Yes));
        let reader = engine.clone().unwrap();
        let down = Arc::new(AtomicBool::new(false));
        let gate = down.clone();
        let observe: Observe = Arc::new(move |wanted: Option<&[Wanted]>| {
            let settled = reader.paper_latest().ok().flatten().is_some_and(|r| {
                r.run_id == "1" && r.control_state == "stopped" && !r.pending_holdings
            });
            if gate.load(Ordering::SeqCst) || settled {
                gate.store(true, Ordering::SeqCst);
                return None;
            }
            observe(wanted)
        });
        let stop = workspace.0.join(STOP_FILE);
        let started = Instant::now();
        let (outcome, connected, requests) = headless(
            &engine,
            &workspace.0,
            [&yes_at_most_50(), RUN_SETTINGS],
            observe,
            // The operator stops it while the restart connects Kalshi again.
            move |_| {
                if down.load(Ordering::SeqCst) {
                    std::fs::write(&stop, "").unwrap();
                }
                Ok(())
            },
            None,
            0,
            |_| false,
        );
        let report = outcome.unwrap();
        assert_eq!(report["summary"]["run"]["run_id"], "1");
        assert_eq!(report["earlier_runs"], json!([]));
        assert_eq!(connected, [strategy::Source::Kalshi; 2]);
        assert_eq!(
            requests
                .iter()
                .filter(|r| *r == "Start stop_file=false")
                .count(),
            2
        );
        assert_eq!(
            engine
                .as_ref()
                .unwrap()
                .paper_latest()
                .unwrap()
                .unwrap()
                .run_id,
            "1"
        );
        assert!(started.elapsed() < Duration::from_secs(60));
    }

    /// Quiet `orderbook_delta` messages (below top-of-book) flowing through the real `Kalshi`
    /// decoder and `SourceWorker` still confirm book freshness across the 10-second `HEARD_MS`
    /// window so a time-gated strategy buys at market open, while stopping quiet deltas lets the
    /// book go stale and blocks the buy.
    #[test]
    fn quiet_book_confirmations_keep_time_dependent_strategy_fresh_past_heard_window() {
        let delayed_rule = yes_at_most_50().replacen(
            r#""when""#,
            r#""during":{"start_seconds":60,"end_seconds":900},"when""#,
            1,
        );
        let run_case = |send_quiet_deltas: bool| {
            let mut run = Live::new(Some(&delayed_rule));
            run.sources.list(&[0], None, 0);
            // YES ask = 42c (NO bid = 58c), NO ask = 60c (YES bid = 40c).
            run.sources.book(0, (42, "100"), (60, "100"), 0);
            run.read(open(0) - 1_000);
            run.read(open(0) + 200);
            assert!(run.participated(0));
            assert_eq!(run.bought(0), ("0".into(), "0".into()));
            // Advance past HEARD_MS (10s) to the 60s rule window (open(0) + 60_000 = 65_000) in 4s steps.
            for step in 2..=17_u64 {
                let at = step * 4_000;
                if send_quiet_deltas {
                    run.sources.seq[0] += 1;
                    let delta = format!(
                        r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{}","side":"yes","price_dollars":"0.30","delta_fp":"1"}}}}"#,
                        run.sources.seq[0],
                        ticker(0),
                    );
                    run.sources.kalshi(&delta, at);
                }
                run.read(at);
            }
            run.bought(0)
        };

        assert_eq!(
            run_case(true),
            ("10".into(), "1".into()),
            "quiet book deltas must keep the book fresh past HEARD_MS so the time-gated buy fills"
        );
        assert_eq!(
            run_case(false),
            ("0".into(), "0".into()),
            "without quiet deltas, the book must expire after HEARD_MS and block the buy"
        );
    }
}
