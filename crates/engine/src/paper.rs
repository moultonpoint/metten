//! Controlled paper economics; all amounts are integer 10^-8 USD.
use crate::strategy::Decimal;

pub const DOLLAR: i64 = 100_000_000;
pub const FEE_MODEL: &str = "controlled_general_taker_2026_07_07_m1";
pub const SIMULATION_MODEL: &str = "controlled_best_ask_finite_ioc_v2";
/// Data-origin provenance of a run on observed Kalshi market data. Qualification and transition
/// openings accept only this recorded origin (an allowlist); the built-in example, earlier and
/// unmarked runs never qualify. The run row's origin is immutable once the run starts.
/// It names the data model, first built for BTC 15m; each market's `series_id` names its series.
pub const OBSERVED_REVISION: &str = "observed_kalshi_btc15m_v1";

/// Depth assumption for a run's recorded simulation model; runs recorded before finite IOC
/// retries keep their original model's description.
pub fn simulation_depth(model: &str) -> &'static str {
    if model == SIMULATION_MODEL {
        "one finite best ask per observation; each IOC fills whole contracts up to that quantity and cancels the rest; retries need a newer observation and complete only the unfilled remainder"
    } else {
        "one best ask; full fill or zero fill; no partial fills or retries"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaperError {
    Range,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub quantity: u64,
    pub minimum_price: Decimal,
    pub maximum_price: Decimal,
    pub starting_balance: i64,
    pub limits: Option<DailyLimits>,
}
impl Settings {
    pub fn validate(&self) -> Result<(), PaperError> {
        if !(1..=1_000_000).contains(&self.quantity)
            || !(1..=1_000_000 * DOLLAR).contains(&self.starting_balance)
            || self.limits.is_some_and(|limits| !limits.valid())
            || self.minimum_price.millionths() < 0
            || self.maximum_price.millionths() > i128::from(DOLLAR)
            || self.minimum_price.millionths() > self.maximum_price.millionths()
        {
            return Err(PaperError::Range);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DailyLimits {
    pub maximum_loss: i64,
    pub profit_target: Option<i64>,
    pub resume_next_day: bool,
}

impl DailyLimits {
    fn valid(self) -> bool {
        let amounts = 1..=1_000_000 * DOLLAR;
        amounts.contains(&self.maximum_loss)
            && self
                .profit_target
                .is_none_or(|target| amounts.contains(&target))
    }

    pub(crate) fn reached(self, settled: i64) -> Option<&'static str> {
        if settled <= -self.maximum_loss {
            Some("daily_loss")
        } else if self.profit_target.is_some_and(|target| settled >= target) {
            Some("daily_profit")
        } else {
            None
        }
    }
}

pub(crate) fn objective_bound(quantity: u64, price: Decimal) -> Result<i64, Failure> {
    // Rounding each contract separately bounds every partition of the controlled IOC.
    charge(1, price)?
        .debit
        .checked_mul(i64::try_from(quantity).map_err(|_| Failure::new("range"))?)
        .ok_or_else(|| Failure::new("range"))
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DailyRisk {
    pub mode: &'static str,
    pub utc_day: String,
    pub settled_net: String,
    pub pending_holdings: String,
    pub pending_attempts: String,
    pub maximum_loss: Option<String>,
    pub profit_target: Option<String>,
    pub resume_next_day: bool,
    pub stop_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Charge {
    pub cost: i64,
    pub fee: i64,
    pub debit: i64,
}

/// Combined cost and unrounded taker fee rounded upward to $0.0001.
pub fn charge(quantity: u64, ask: Decimal) -> Result<Charge, PaperError> {
    trade(quantity, ask, 1)
}

/// A sale at `bid`: the same taker fee and rounding, so its credit is proceeds less the fee
/// rounded down to $0.0001. Money received is negative: `cost` is minus the proceeds and `debit`
/// minus the credit.
pub fn sale(quantity: u64, bid: Decimal) -> Result<Charge, PaperError> {
    trade(quantity, bid, -1)
}

/// `sign` is 1 to buy and -1 to sell.
fn trade(quantity: u64, price: Decimal, sign: i128) -> Result<Charge, PaperError> {
    let p = price.millionths();
    if !(1..=1_000_000).contains(&quantity) || !(0..=i128::from(DOLLAR)).contains(&p) {
        return Err(PaperError::Range);
    }
    let q = i128::from(quantity);
    let cost = q.checked_mul(sign * p).ok_or(PaperError::Range)?;
    // fee units = 7*q*p*(DOLLAR-p)/(100*DOLLAR); round the combined rational once.
    let denominator = 100 * i128::from(DOLLAR);
    let fee_numerator = 7_i128
        .checked_mul(q)
        .and_then(|n| n.checked_mul(p))
        .and_then(|n| n.checked_mul(i128::from(DOLLAR) - p))
        .ok_or(PaperError::Range)?;
    let numerator = cost
        .checked_mul(denominator)
        .and_then(|n| n.checked_add(fee_numerator))
        .ok_or(PaperError::Range)?;
    let quantum = 10_000;
    let rounding_divisor = denominator * quantum;
    let debit = numerator
        .checked_add(rounding_divisor - 1)
        .and_then(|n| n.div_euclid(rounding_divisor).checked_mul(quantum))
        .ok_or(PaperError::Range)?;
    Ok(Charge {
        cost: i64::try_from(cost).map_err(|_| PaperError::Range)?,
        fee: i64::try_from(debit - cost).map_err(|_| PaperError::Range)?,
        debit: i64::try_from(debit).map_err(|_| PaperError::Range)?,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fill {
    Full { quantity: u64, charge: Charge },
    Partial { quantity: u64, charge: Charge },
    Zero { available_millionths: u64 },
}

/// One IOC against a finite book: fill whole contracts up to the available quantity; the
/// exchange cancels the remainder. The caller must first commit intent and bind the exact
/// evaluated ask/book identity, and must never dispatch twice against the same book.
pub fn simulate(
    quantity: u64,
    ask: Decimal,
    available_millionths: u64,
) -> Result<Fill, PaperError> {
    execute(quantity, ask, available_millionths, charge)
}

/// `simulate` for a sale into the visible bid.
pub fn simulate_sale(
    quantity: u64,
    bid: Decimal,
    available_millionths: u64,
) -> Result<Fill, PaperError> {
    execute(quantity, bid, available_millionths, sale)
}

fn execute(
    quantity: u64,
    price: Decimal,
    available_millionths: u64,
    charge: fn(u64, Decimal) -> Result<Charge, PaperError>,
) -> Result<Fill, PaperError> {
    let whole = charge(quantity, price)?;
    let filled = quantity.min(available_millionths / 1_000_000);
    Ok(if filled == 0 {
        Fill::Zero {
            available_millionths,
        }
    } else if filled == quantity {
        Fill::Full {
            quantity,
            charge: whole,
        }
    } else {
        Fill::Partial {
            quantity: filled,
            charge: charge(filled, price)?,
        }
    })
}

/// One controlled IOC request, rebuilt from its durable attempt for dispatch and lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Order {
    pub client_order_id: String,
    pub source_market_id: String,
    pub source_contract_id: String,
    pub side: Side,
    pub quantity: u64,
    pub price: Decimal,
    pub available_millionths: u64,
}

/// The execution venue. The engine sends each client order id at most once, only after its
/// dispatch marker commits, and never relies on the venue to deduplicate a repeat.
pub trait Venue: Send {
    /// Whether this venue executes against a real external exchange orderbook where actual fill
    /// size, price improvement, and exchange-reported fees may differ from the pre-trade local
    /// book snapshot (while remaining strictly bounded by requested quantity, limit price, and
    /// committed cash reservation). Defaults to `false` for deterministic paper simulation.
    fn is_exchange(&self) -> bool {
        false
    }
    /// Executes one IOC. `None` means no reply: the order may or may not have been accepted.
    fn submit(&mut self, order: &Order) -> Option<Fill>;
    /// Sells as `submit` buys. Only the paper exchange does: live exits need separate owner
    /// authorization (issue #117), and the engine refuses a live start for a strategy with exits.
    fn sell(&mut self, _order: &Order) -> Option<Fill> {
        None
    }
    /// The venue's durable record of one order. `None` covers not found, incomplete or
    /// unreadable records, none of which establishes a zero fill.
    fn lookup(&mut self, client_order_id: &str) -> Option<(Order, Fill)>;
}

/// Which kind of order an attempt id names. Each kind has its own record and ids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Leg {
    /// A purchase.
    Entry,
    /// A sale of the confirmed holding before settlement.
    Exit,
}
impl Leg {
    pub(crate) fn table(self) -> &'static str {
        match self {
            Self::Entry => "paper_attempts",
            Self::Exit => "paper_exits",
        }
    }
}

/// A run's or market's latest interrupted or unconfirmed attempt, for explaining the check.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Recovery {
    pub paper_market_id: String,
    pub source_market_id: String,
    pub side: String,
    pub requested_quantity: String,
    /// `intent`, `dispatched` or `unknown` while checking; otherwise the confirmed result.
    pub state: String,
    pub filled_quantity: String,
    /// Confirmed fills in that market, including earlier attempts.
    pub confirmed_quantity: String,
    /// `no_outcome`, `restart` or `legacy`.
    pub interrupted: Option<String>,
    /// Set for a sale; its fills are the contracts sold.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exit: bool,
}

pub fn payout(quantity: u64, won: bool) -> Result<i64, PaperError> {
    if quantity > 1_000_000 {
        return Err(PaperError::Range);
    }
    Ok(if won {
        i64::try_from(quantity)
            .ok()
            .and_then(|n| n.checked_mul(DOLLAR))
            .ok_or(PaperError::Range)?
    } else {
        0
    })
}

use crate::strategy::{AskWitness, Side};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Book {
    pub source_market_id: String,
    pub source_contract_id: String,
    pub side: Side,
    pub binding_id: u32,
    pub source_generation: u64,
    pub value_transaction: u64,
    pub observation_number: u64,
    /// The price shown: the best ask, or for a `bid` binding the best bid.
    pub ask: Decimal,
    pub available_millionths: u64,
    pub accepted_ms: u64,
    pub valid_until_ms: u64,
}
impl Book {
    pub fn matches(
        &self,
        market: &str,
        contract: &str,
        side: Side,
        source_generation: u64,
        evaluated_through_ms: u64,
        ask: &AskWitness,
    ) -> bool {
        self.source_market_id == market
            && self.source_contract_id == contract
            && self.side == side
            && self.source_generation == source_generation
            && self.binding_id == ask.binding_id
            && self.value_transaction == ask.value_transaction
            && self.observation_number == ask.observation_number
            && self.ask == ask.price
            && self.accepted_ms <= evaluated_through_ms
            && evaluated_through_ms < self.valid_until_ms
            && evaluated_through_ms < ask.valid_until_ms
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SettlementManifestEntry {
    pub source_market_id: String,
    pub source_contract_id: String,
    pub close_ms: u64,
    pub outcome_id: String,
    pub winning_side: Side,
    pub available_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Start {
    pub start_uuid: String,
    pub strategy_version_id: i64,
    pub auto_transition: bool,
    pub settings: Settings,
    pub scenario_revision: String,
    pub markets: Vec<crate::strategy::MarketDescriptor>,
    pub settlement_manifest: Vec<SettlementManifestEntry>,
    pub go_utc_ms: i64,
    /// The stopped run a restart continues: the new run keeps that run's daily account (issue #99
    /// decision 4). Only `--paper-run` sets it; the engine checks it at start.
    pub continues: Option<i64>,
}
impl Start {
    pub fn validate(&self) -> Result<(), PaperError> {
        self.settings.validate()?;
        if (self.auto_transition && self.settings.limits.is_none())
            || !valid_uuid(&self.start_uuid)
            || self.start_uuid.capacity() > 128
            || self.strategy_version_id <= 0
            || self.scenario_revision.is_empty()
            || self.scenario_revision.len() > 128
            || self.scenario_revision.capacity() > 128
            || self.go_utc_ms < 899000
            || self
                .continues
                .is_some_and(|run| run <= 0 || self.settings.limits.is_none() || self.auto_transition)
            // Observed runs take on markets as discovered and settle only from supplied results.
            || (self.markets.is_empty() != (self.scenario_revision == OBSERVED_REVISION))
            || (self.scenario_revision == OBSERVED_REVISION && !self.settlement_manifest.is_empty())
            || self.markets.len() > 2
            || self.markets.capacity() > 4
            || self.settlement_manifest.len() > 2
            || self.settlement_manifest.capacity() > 4
        {
            return Err(PaperError::Range);
        }
        for (index, market) in self.markets.iter().enumerate() {
            if market.series_id != "btc15m"
                || market.series_id.capacity() > 128
                || market.market_id.is_empty()
                || market.market_id.len() > 128
                || market.market_id.capacity() > 128
                || market.contract_id.is_empty()
                || market.contract_id.len() > 128
                || market.contract_id.capacity() > 128
                || market.open_ms.checked_add(900000) != Some(market.close_ms)
                || market
                    .open_ms
                    .checked_add(self.go_utc_ms)
                    .is_none_or(|n| n < 0)
                || market.close_ms.checked_add(self.go_utc_ms).is_none()
                || self.markets[..index]
                    .iter()
                    .any(|old| old.market_id == market.market_id || old.close_ms > market.open_ms)
            {
                return Err(PaperError::Range);
            }
        }
        for (index, entry) in self.settlement_manifest.iter().enumerate() {
            if entry.outcome_id.is_empty()
                || entry.outcome_id.len() > 128
                || entry.outcome_id.capacity() > 128
                || entry.source_market_id.capacity() > 128
                || entry.source_contract_id.capacity() > 128
                || entry.available_ms < entry.close_ms
                || entry.available_ms > i64::MAX as u64
                || !self.markets.iter().any(|market| {
                    market.market_id == entry.source_market_id
                        && market.contract_id == entry.source_contract_id
                        && u64::try_from(market.close_ms).ok() == Some(entry.close_ms)
                })
                || self.settlement_manifest[..index]
                    .iter()
                    .any(|old| old.source_market_id == entry.source_market_id)
            {
                return Err(PaperError::Range);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Failure {
    pub code: &'static str,
}
impl Failure {
    pub fn new(code: &'static str) -> Self {
        Self { code }
    }
}
impl From<PaperError> for Failure {
    fn from(error: PaperError) -> Self {
        Self::new(match error {
            PaperError::Range => "range",
        })
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Qualification {
    pub strategy_version_id: String,
    pub run_id: String,
    pub market_id: String,
    pub quantity: String,
    pub minimum_price: String,
    pub maximum_price: String,
    pub starting_balance: String,
    pub maximum_loss: Option<String>,
    pub profit_target: Option<String>,
    pub resume_next_day: bool,
    pub filled_quantity: String,
    pub settled_net: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct RunSummary {
    pub run_id: String,
    pub strategy_version_id: String,
    pub revision: String,
    pub control_state: String,
    pub cash: String,
    pub reserved: String,
    pub virtual_frontier_ms: String,
    pub last_evaluated_through_ms: String,
    pub completed_ordinal: String,
    pub pending_ordinal: Option<String>,
    pub error_code: Option<String>,
    pub quantity: String,
    pub minimum_price: String,
    pub maximum_price: String,
    pub starting_balance: String,
    pub fee_model: String,
    pub simulation_model: String,
    pub scenario_revision: String,
    pub go_utc_ms: String,
    pub history_revision: String,
    pub start_uuid: String,
    pub pending_holdings: bool,
    pub recovery: Option<Recovery>,
    pub daily_risk: Option<DailyRisk>,
    pub current_risk_block: Option<String>,
    pub auto_transition: bool,
    pub transition_market: Option<String>,
}

use crate::{sources, storage::Recorder, strategy};
use std::sync::{Arc, Mutex, MutexGuard};

fn lock(store: &Mutex<Recorder>) -> Result<MutexGuard<'_, Recorder>, Failure> {
    store.lock().map_err(|_| Failure::new("storage"))
}

/// Settles each unconfirmed attempt from venue evidence alone, never by sending again. An intent
/// without its dispatch marker was never sent and is canceled. A possibly sent order keeps its
/// reservation and blocks purchases until the venue reports that exact order; a lookup miss or
/// incomplete record leaves it unknown. Lookups run without the recorder lock. A report that
/// contradicts the request is recorded on the run and returned as `report_conflict`.
pub(crate) fn reconcile(
    store: &Mutex<Recorder>,
    venue: &mut dyn Venue,
    run: Option<i64>,
    cause: &str,
) -> Result<(), Failure> {
    let pending = lock(store)?.paper_unconfirmed(run)?;
    for (run, leg, attempt, state) in pending {
        let order = {
            let mut recorder = lock(store)?;
            recorder.paper_interrupt(run, leg, attempt, cause)?;
            if state == "intent" {
                recorder.paper_finish(run, leg, attempt, None, false)?;
                continue;
            }
            recorder.paper_order(leg, attempt)?
        };
        let Some((reported, fill)) = venue.lookup(&order.client_order_id) else {
            continue;
        };
        let mut recorder = lock(store)?;
        let exchange = venue.is_exchange();
        let identity_matches = if exchange {
            reported.client_order_id == order.client_order_id
                && reported.source_market_id == order.source_market_id
                && reported.side == order.side
                && reported.quantity == order.quantity
                && reported.price == order.price
        } else {
            reported == order
        };
        let result = if identity_matches {
            recorder.paper_finish(run, leg, attempt, Some(fill), exchange)
        } else {
            Err(Failure::new("input_conflict"))
        };
        conflict(&mut recorder, run, leg, attempt, result)?;
    }
    Ok(())
}

/// A report that contradicts the request or an earlier report blocks the run's purchases for good.
fn conflict(
    recorder: &mut Recorder,
    run: i64,
    leg: Leg,
    attempt: i64,
    result: Result<(), Failure>,
) -> Result<(), Failure> {
    match result {
        Err(error) if error.code == "input_conflict" => {
            // The durable block first: an exit before the cause is saved still leaves it blocked.
            recorder.paper_control(run, "unresolved", true, Some("report_conflict"))?;
            recorder.paper_interrupt(run, leg, attempt, "no_outcome")?;
            Err(Failure::new("report_conflict"))
        }
        other => other,
    }
}

const BOOK: usize = sources::Stream::Book as usize;
const METADATA: usize = sources::Stream::Metadata as usize;
#[derive(Clone, Copy, Debug)]
pub struct InputContext {
    pub run_id: i64,
    pub generation: u64,
    pub last_value_transaction: u64,
    /// Every stream's current token, indexed by `sources::Stream as usize`.
    pub tokens: [sources::StreamToken; 6],
    /// When the run's current source state started; it changes only at a 12-hour rotation.
    pub epoch_ms: u64,
}
#[derive(Clone, Debug)]
pub enum Payload {
    Source(sources::Envelope),
    /// A genuine book update and its finite depth are evaluated as one event. The engine fills
    /// the books' zero generation/transaction placeholders from the accepted source update.
    SourceBook {
        envelope: sources::Envelope,
        books: Vec<Book>,
    },
    Book(Book),
    Advance,
    Settlement(SettlementManifestEntry),
}
#[derive(Clone, Debug)]
pub struct Input {
    pub context: InputContext,
    pub ordinal: i64,
    pub virtual_ms: u64,
    pub payload: Payload,
}
#[derive(Clone, Copy, Debug)]
pub enum Control {
    Pause,
    Resume,
    StopAfterMarket,
}
#[derive(Clone, Debug)]
pub struct Reply {
    pub(crate) created_context: bool,
    pub summary: RunSummary,
    pub context: Option<InputContext>,
    pub effective_paused: bool,
    pub effective_generation: u64,
    pub completion_revision: Option<String>,
    pub bindings: Vec<strategy::BindingDescriptor>,
    /// Scheduled markets the run's source state has retired, for classifying late results.
    pub(crate) retired: Vec<String>,
    /// `Run::observations`, so admission refuses a wrong one without locking the run.
    pub(crate) observations: Vec<(u32, u64)>,
}

#[derive(Default)]
pub(crate) struct Fence {
    pub paused: bool,
    /// Every new run context starts paused until the operator releases the hold.
    pub held: bool,
    /// Kalshi losses admitted but not yet applied to source state. Each applied loss removes
    /// only its own admission; Resume or a new run context resets it. A user Pause stays in
    /// `paused`.
    pub source_losses: u32,
    pub input_stopped: bool,
    pub quit: bool,
    pub stop_after_market: bool,
    pub generation: u64,
    /// Test-only: stops dispatch after the intent commits, then again inside the marker lock.
    #[cfg(test)]
    pub dispatch_barrier: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
    #[cfg(test)]
    pub transition_barrier: Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>,
}
impl Fence {
    /// Every purchase gate and "paused" description reads both blocks.
    pub fn purchases_blocked(&self) -> bool {
        self.paused || self.source_losses > 0
    }
    /// A Pause holds purchases only: an open position keeps its take-profit and stop-loss. A
    /// lost feed blocks both kinds of order.
    fn blocked(&self, leg: Leg) -> bool {
        match leg {
            Leg::Entry => self.purchases_blocked(),
            Leg::Exit => self.source_losses > 0,
        }
    }
}
pub(crate) enum Job {
    Start(Start, bool),
    /// Watches the exits of the holding a stopped run left open, from this many ms after its Go.
    Reopen(i64, u64),
    /// The flag records whether admission counted this input as a source loss; the optional text
    /// is the input's canonical form when admission had to materialize it (large/settlement inputs).
    Input(std::sync::Arc<Input>, bool, Option<String>),
    Control(i64, Control),
    Context(i64),
    CheckSettlement(i64, Vec<SettlementManifestEntry>),
    #[cfg(test)]
    FixtureFunds(i64, LiveFunds),
}
pub(crate) struct Owner {
    run: Option<Run>,
}
#[cfg(test)]
pub(crate) struct LiveFunds {
    pub cash: i64,
    pub valid_from: i64,
    pub valid_until: i64,
}

struct Run {
    id: i64,
    generation: u64,
    /// Empty only while a rotation replaces it: one evaluator's memory at a time.
    evaluator: Option<strategy::Evaluator>,
    sources: sources::SourceState,
    start: Start,
    live: bool,
    live_funds: Option<std::ops::Range<i64>>,
    bindings: Vec<strategy::BindingDescriptor>,
    books: Vec<Book>,
    open: bool,
    current_market: Option<String>,
    participating: bool,
    last_value_transaction: u64,
    minimum_book_ms: u64,
    /// Started before any market was known: markets arrive as the source owner discovers them
    /// and the run continues until stopped, settling from final results supplied after close.
    discovering: bool,
    /// When the current source state and evaluator started, in virtual ms.
    epoch_ms: u64,
    /// The shape and virtual time of the last decision written as evidence.
    recorded: Option<(u64, u64)>,
    /// The purchase refusal recorded with that decision, if any.
    refused: Option<&'static str>,
    /// The input its exits sell at, for a strategy with exits.
    exit_bid: Option<String>,
    /// A reopened run's one market and its close: it only watches that holding's exits.
    resumed: Option<(String, u64)>,
}
/// A live decision whose statuses match the last one recorded refreshes its evidence this
/// often; a paper run's evidence is written only when its decision changes (issue #99).
const EVIDENCE_REFRESH_MS: u64 = 1000;
/// What recording a decision would add beyond refreshed values: its statuses, latches and outcome.
#[cfg(debug_assertions)]
pub(crate) fn shape(market: &str, decision: &strategy::Decision) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    (market, decision.more_evidence).hash(&mut hash);
    for id in decision.checkpoints.keys() {
        id.hash(&mut hash);
    }
    for w in &decision.witnesses {
        (&w.path, w.side.map(|side| side as u8), w.kind, w.status).hash(&mut hash);
        (w.root_status, w.interval_state, &w.blocked_by_checkpoint).hash(&mut hash);
    }
    for leaf in &decision.leaves {
        (leaf.purchase_block, leaf.reason, leaf.eligible).hash(&mut hash);
    }
    hash.finish()
}
impl Owner {
    pub(crate) fn new() -> Self {
        Self { run: None }
    }
    pub(crate) fn handle(
        &mut self,
        job: Job,
        store: &Mutex<Recorder>,
        venue: &mut dyn Venue,
        fence: &Arc<Mutex<Fence>>,
    ) -> Result<Reply, Failure> {
        let include_bindings = matches!(&job, Job::Start(..) | Job::Reopen(..) | Job::Context(_));
        // These address a stopped run, so their failure has no run to close.
        let on_stopped_run = matches!(&job, Job::CheckSettlement(..) | Job::Reopen(..));
        let reopening = matches!(&job, Job::Reopen(..));
        // A stop that could not be saved is saved first: until then the workspace says that the
        // run goes on (issue #192).
        if !matches!(&job, Job::Input(..) | Job::Context(_)) {
            lock(store)?.paper_save_stop()?;
        }
        let mut created_context = false;
        // Only the run this job addresses may be closed by its failure. Before a Go's run id is
        // known it addresses only an open run with the same Go id; once the id is known, it
        // addresses the run with that id, even if it is stopped, or the run it creates.
        let mut target = match &job {
            Job::Start(start, _) => self
                .run
                .as_ref()
                .filter(|run| run.open && run.start.start_uuid == start.start_uuid)
                .map(|run| run.id),
            Job::Input(input, ..) => Some(input.context.run_id),
            Job::Control(id, _)
            | Job::Context(id)
            | Job::Reopen(id, _)
            | Job::CheckSettlement(id, _) => Some(*id),
            #[cfg(test)]
            Job::FixtureFunds(id, _) => Some(*id),
        };
        let result = (|| {
            let (summary, context) = match job {
                Job::Start(start, live) => {
                    let mut recorder = lock(store)?;
                    let rules = saved_rules(&recorder, start.strategy_version_id)?;
                    for r in rules.source_requirements() {
                        if start.scenario_revision != OBSERVED_REVISION
                            && (r.source != strategy::Source::Kalshi
                                || r.field != "buyable_ask"
                                || r.startup_ms != 0)
                        {
                            return Err(Failure::new("unsupported_input"));
                        }
                        // Observed paper cannot supply these (source profiles U5 and decision 7).
                        if r.field == "settlement_reference" {
                            return Err(Failure::new("settlement_reference_unavailable"));
                        }
                        if r.source == strategy::Source::Kraken && r.startup_ms > 0 {
                            return Err(Failure::new("kraken_history_unavailable"));
                        }
                    }
                    let (id, existing) =
                        recorder.paper_prepare_id(&start.start_uuid, live, start.continues)?;
                    // Discovery prepares the current/next pair in one evaluator before rotating.
                    // A committed Go still answers by its saved identity and settings.
                    let requirements = rules.source_requirements();
                    if !existing
                        && start.scenario_revision == OBSERVED_REVISION
                        && !rules.fits_catalog(
                            2,
                            scoped_bindings(&requirements, None, 1).len()
                                + 2 * market_bindings(&requirements),
                        )
                    {
                        return Err(Failure::new("market_capacity"));
                    }
                    target = Some(id);
                    let prepared = if existing {
                        None
                    } else {
                        Some(Run::new(id, start.clone(), rules, live)?)
                    };
                    let summary = recorder.paper_start(&start, id, live)?;
                    if self.run.as_ref().is_some_and(|run| run.id == id) {
                        (
                            summary,
                            self.run.as_ref().filter(|r| r.open).map(Run::context),
                        )
                    } else {
                        if summary.control_state == "stopped"
                            || summary.control_state == "unresolved"
                        {
                            return Ok(Reply {
                                created_context: false,
                                summary,
                                context: None,
                                effective_paused: true,
                                effective_generation: fence.lock().unwrap().generation,
                                completion_revision: recorder.paper_completion_revision(id)?,
                                bindings: Vec::new(),
                                retired: Vec::new(),
                                observations: Vec::new(),
                            });
                        }
                        let run = prepared.ok_or_else(|| Failure::new("stopped_context"))?;
                        let context = run.context();
                        self.run = Some(run);
                        created_context = true;
                        (summary, Some(context))
                    }
                }
                Job::Reopen(id, at) => {
                    if self.run.as_ref().is_some_and(|run| run.open) {
                        return Err(Failure::new("run_active"));
                    }
                    let run = Run::reopen(&mut *lock(store)?, id, at)?;
                    let context = run.context();
                    self.run = Some(run);
                    created_context = true;
                    (lock(store)?.paper_summary(id)?, Some(context))
                }
                Job::Context(id) => {
                    let run = self
                        .run
                        .as_ref()
                        .filter(|r| r.id == id && r.open)
                        .ok_or_else(|| Failure::new("stopped_context"))?;
                    (lock(store)?.paper_summary(id)?, Some(run.context()))
                }
                Job::Input(input, loss, canonical) => {
                    let run = self
                        .run
                        .as_mut()
                        .filter(|r| r.id == input.context.run_id && r.open)
                        .ok_or_else(|| Failure::new("stopped_context"))?;
                    run.input(&input, canonical.as_deref(), loss, store, venue, fence)?;
                    (lock(store)?.paper_summary(run.id)?, Some(run.context()))
                }
                Job::Control(id, control) => {
                    let run = self
                        .run
                        .as_mut()
                        .filter(|r| r.id == id && r.open)
                        .ok_or_else(|| Failure::new("stale_run"))?;
                    let mut recorder = lock(store)?;
                    let state = match control {
                        Control::Pause => "paused",
                        // Resume never lifts the block on a purchase still being checked.
                        Control::Resume if recorder.paper_has_unconfirmed_purchase(id)? => {
                            return Err(Failure::new("checking_purchase"));
                        }
                        Control::Resume => {
                            if run.participating {
                                "active"
                            } else {
                                "waiting"
                            }
                        }
                        Control::StopAfterMarket => {
                            if run.participating || run.resumed.is_some() {
                                "active"
                            } else {
                                run.open = false;
                                "stopped"
                            }
                        }
                    };
                    if state == "stopped" {
                        recorder.paper_finalize_markets(id)?;
                    }
                    let summary = recorder.paper_control(
                        id,
                        state,
                        matches!(control, Control::StopAfterMarket),
                        None,
                    )?;
                    if matches!(control, Control::Resume) {
                        // A pause never held exits, so a quiet bid still backs one.
                        let bids = run.exit_bindings();
                        run.books.retain(|book| bids.contains(&book.binding_id));
                        run.minimum_book_ms = run
                            .evaluator()?
                            .snapshot()
                            .evaluated_through_ms
                            .checked_add(1)
                            .ok_or_else(|| Failure::new("resource_limit"))?;
                    }
                    (summary, Some(run.context()))
                }
                #[cfg(test)]
                Job::FixtureFunds(id, funds) => {
                    let run = self
                        .run
                        .as_mut()
                        .filter(|run| run.id == id && run.live && run.open)
                        .ok_or_else(|| Failure::new("stale_run"))?;
                    let mut recorder = lock(store)?;
                    if funds.cash < 0
                        || funds.valid_from < 0
                        || funds.valid_until <= funds.valid_from
                        || recorder.paper_has_unconfirmed_purchase(id)?
                    {
                        return Err(Failure::new("range"));
                    }
                    recorder.fixture_live_cash(id, funds.cash)?;
                    run.live_funds = Some(funds.valid_from..funds.valid_until);
                    (recorder.paper_summary(id)?, Some(run.context()))
                }
                Job::CheckSettlement(id, results) => {
                    if self.run.as_ref().is_some_and(|r| r.id == id && r.open) {
                        return Err(Failure::new("run_active"));
                    }
                    // A stopped run retries its purchase check before settling from the manifest.
                    reconcile(store, venue, Some(id), "no_outcome")?;
                    (lock(store)?.paper_check_settlement(id, results)?, None)
                }
            };
            let recorder = lock(store)?;
            let completion_revision = recorder.paper_completion_revision(
                summary
                    .run_id
                    .parse()
                    .map_err(|_| Failure::new("storage"))?,
            )?;
            let f = fence.lock().unwrap();
            Ok(Reply {
                created_context,
                summary,
                context,
                effective_paused: f.purchases_blocked() || f.quit,
                effective_generation: f.generation,
                completion_revision,
                retired: self.run.as_ref().map_or_else(Vec::new, Run::retired),
                observations: self.run.as_ref().map_or_else(Vec::new, Run::observations),
                bindings: if include_bindings {
                    self.run
                        .as_ref()
                        .map_or_else(Vec::new, |r| r.bindings.clone())
                } else {
                    Vec::new()
                },
            })
        })();
        if let Err(error) = &result
            && !on_stopped_run
            && ![
                "stale_input",
                "busy",
                "range",
                "unsupported_input",
                "settlement_reference_unavailable",
                "kraken_history_unavailable",
                "market_capacity",
                "stale_run",
                "run_active",
                "stopped_context",
                "checking_purchase",
                "stale_result",
            ]
            .contains(&error.code)
            && let Some(run) = self.run.as_mut().filter(|run| Some(run.id) == target)
        {
            fence.lock().unwrap().paused = true;
            run.open = false;
            if let Ok(mut recorder) = lock(store) {
                let _ = recorder.paper_control(
                    run.id,
                    if error.code == "storage" || error.code == "unconfirmed" {
                        "unresolved"
                    } else {
                        "stopped"
                    },
                    true,
                    Some(error.code),
                );
            }
        }
        // Reopened in the workspace, but its caller learns only the error and so watches nothing.
        if result.is_err()
            && reopening
            && created_context
            && let Some(run) = self.run.as_mut()
        {
            run.open = false;
            let _ = lock(store)?.paper_control(run.id, "stopped", true, None);
        }
        result
    }
    pub(crate) fn revoke_input(&mut self, recorder: &mut Recorder) -> Result<(), Failure> {
        let revoked = self.save_revocation(recorder);
        if revoked.is_err()
            && let Some(run) = &self.run
        {
            recorder.paper_stop_unsaved(run.id);
        }
        revoked
    }
    fn save_revocation(&mut self, recorder: &mut Recorder) -> Result<(), Failure> {
        if let Some(run) = self.run.as_mut() {
            run.open = false;
            let saved = recorder.paper_summary(run.id)?;
            if saved.control_state == "unresolved" {
                return Ok(());
            }
            let unknown_purchase = recorder.paper_has_unconfirmed_purchase(run.id)?;
            if saved.control_state != "stopped" || unknown_purchase {
                recorder.paper_control(
                    run.id,
                    if unknown_purchase {
                        "unresolved"
                    } else {
                        "stopped"
                    },
                    true,
                    saved.error_code.as_deref().or(Some(if unknown_purchase {
                        "unconfirmed"
                    } else {
                        "unavailable_evidence"
                    })),
                )?;
            }
        }
        Ok(())
    }
    pub(crate) fn stop(
        &mut self,
        store: &Mutex<Recorder>,
        venue: &mut dyn Venue,
    ) -> Result<(), Failure> {
        let stopped = self.save_stop(store, venue);
        if stopped.is_err()
            && let Some(run) = &self.run
        {
            lock(store)?.paper_stop_unsaved(run.id);
        }
        stopped
    }
    fn save_stop(&mut self, store: &Mutex<Recorder>, venue: &mut dyn Venue) -> Result<(), Failure> {
        if let Some(run) = self.run.as_mut() {
            run.open = false;
        }
        // Quit checks in-progress purchases; a conflict is already recorded on its run.
        match reconcile(store, venue, None, "no_outcome") {
            Err(error) if error.code != "report_conflict" => return Err(error),
            _ => (),
        }
        let mut recorder = lock(store)?;
        if let Some(run) = &self.run {
            recorder.paper_finalize_markets(run.id)?;
        }
        recorder.paper_stop_all()
    }
}
impl Run {
    /// Writes `decision` as the current market's evidence and progress.
    fn record(
        &mut self,
        recorder: &mut Recorder,
        decision: &strategy::Decision,
        shape: u64,
        at: u64,
    ) -> Result<(), Failure> {
        self.recorded = Some((shape, at));
        self.refused = None;
        let Some(market) = self.current_market.as_deref() else {
            return Ok(());
        };
        let id = self.id;
        let write = |recorder: &mut Recorder| {
            recorder.paper_decision(id, market, decision)?;
            recorder.paper_market_progress(
                id,
                market,
                decision
                    .leaves
                    .iter()
                    .find(|leaf| {
                        decision
                            .witnesses
                            .first()
                            .and_then(|w| w.option_id.as_ref())
                            == Some(&leaf.option_id)
                    })
                    .map_or("unavailable_evidence", |leaf| {
                        leaf.purchase_block.unwrap_or(leaf.reason)
                    }),
                decision.leaves.iter().any(|l| l.qualified_side.is_some()),
            )
        };
        // Paper evidence may lose its last second in a crash, like the run's input record.
        if self.live {
            write(recorder)
        } else {
            recorder.paper_unsynced(write)
        }
    }
    fn new(
        id: i64,
        start: Start,
        rules: crate::ValidatedStrategy,
        live: bool,
    ) -> Result<Self, Failure> {
        let series = rules.series();
        // Issues #118 and #117: live orders on any other series, and live exits, need separate
        // owner authorization.
        if series.run_refusal().is_some()
            || (live
                && (series != <&strategy::MarketSeries>::default() || rules.exit_bid().is_some()))
            || start
                .markets
                .iter()
                .any(|m| m.series_id != series.record_id)
        {
            return Err(Failure::new("unsupported_input"));
        }
        let discovering = start.markets.is_empty();
        let exit_bid = rules.exit_bid().map(str::to_owned);
        let requirements = rules.source_requirements();
        let mut bindings = scoped_bindings(&requirements, None, 1);
        for market in &start.markets {
            let next = bindings.len() as u32 + 1;
            bindings.extend(scoped_bindings(&requirements, Some(market), next));
        }
        let mut sources =
            sources::SourceState::new(&rules, &start.markets, &bindings, &granted(&bindings))
                .map_err(|_| Failure::new("unsupported_input"))?;
        let mut evaluator = strategy::Evaluator::new(
            rules,
            strategy::RunContext {
                strategy_version: start.strategy_version_id.to_string(),
                run_id: id.to_string(),
                go_time: start.go_utc_ms.to_string(),
                series_id: series.record_id.into(),
                markets: start.markets.clone(),
                bindings: bindings.clone(),
            },
        )
        .map_err(|_| Failure::new("resource_limit"))?;
        if !live && start.scenario_revision == OBSERVED_REVISION {
            sources.wait_for_data_at_open();
            evaluator.wait_for_data_at_open();
        }
        Ok(Self {
            id,
            generation: 1,
            evaluator: Some(evaluator),
            sources,
            start,
            live,
            live_funds: None,
            bindings,
            books: Vec::new(),
            open: true,
            current_market: None,
            participating: false,
            last_value_transaction: 0,
            minimum_book_ms: 0,
            discovering,
            epoch_ms: 0,
            recorded: None,
            refused: None,
            exit_bid,
            resumed: None,
        })
    }
    /// A fresh context for a stopped run's holding: its ordinals, clock and records continue,
    /// but measurements, holds and checkpoints start again. `input` enters the market once the
    /// source owner registers it.
    fn reopen(recorder: &mut Recorder, id: i64, at: u64) -> Result<Self, Failure> {
        let frontier = i64::try_from(at).map_err(|_| Failure::new("range"))?;
        let version = recorder
            .paper_summary(id)?
            .strategy_version_id
            .parse()
            .map_err(|_| Failure::new("storage"))?;
        let rules = saved_rules(recorder, version)?;
        if rules.exit_bid().is_none() {
            return Err(Failure::new("stopped_context"));
        }
        let (start, market, close_ms) = recorder.paper_reopen(id, frontier)?;
        let run = Self::new(id, start, rules, false).and_then(|mut run| {
            run.evaluator()?
                .start_at(at)
                .map_err(|_| Failure::new("unavailable_evidence"))?;
            run.epoch_ms = at;
            run.resumed = Some((market, close_ms));
            Ok(run)
        });
        if run.is_err() {
            recorder.paper_control(id, "stopped", true, None)?;
        }
        run
    }
    /// The bindings its exits sell at.
    fn exit_bindings(&self) -> Vec<u32> {
        self.bindings
            .iter()
            .filter(|b| Some(&b.input_id) == self.exit_bid.as_ref())
            .map(|b| b.binding_id)
            .collect()
    }
    fn evaluator(&mut self) -> Result<&mut strategy::Evaluator, Failure> {
        self.evaluator
            .as_mut()
            .ok_or_else(|| Failure::new("unavailable_evidence"))
    }
    fn context(&self) -> InputContext {
        InputContext {
            run_id: self.id,
            generation: self.generation,
            last_value_transaction: self.last_value_transaction,
            tokens: sources::STREAMS.map(|stream| self.sources.token(stream)),
            epoch_ms: self.epoch_ms,
        }
    }
    /// Scheduled markets no longer retained by source state (all are registered at start).
    fn retired(&self) -> Vec<String> {
        self.start
            .markets
            .iter()
            .filter(|m| !self.sources.market_ids().any(|id| id == m.market_id))
            .map(|m| m.market_id.clone())
            .collect()
    }
    /// Observed paper only: each binding's observation number a quote sent again may keep.
    pub(crate) fn observations(&self) -> Vec<(u32, u64)> {
        if self.live || self.start.scenario_revision != OBSERVED_REVISION {
            return Vec::new();
        }
        self.sources
            .observation_numbers()
            .filter(|(_, number)| *number > 0)
            .collect()
    }
    fn input(
        &mut self,
        input: &std::sync::Arc<Input>,
        canonical: Option<&str>,
        loss: bool,
        store: &Mutex<Recorder>,
        venue: &mut dyn Venue,
        fence: &Arc<Mutex<Fence>>,
    ) -> Result<(), Failure> {
        if input.context.generation != self.generation
            || input.context.tokens[BOOK] != self.sources.token(sources::Stream::Book)
            || input.context.tokens[METADATA] != self.sources.token(sources::Stream::Metadata)
        {
            return Err(Failure::new("stopped_context"));
        }
        let stopped = {
            let f = fence.lock().unwrap();
            f.quit || f.input_stopped
        };
        if stopped {
            return Err(Failure::new("stopped_context"));
        }
        if let Payload::Source(envelope) | Payload::SourceBook { envelope, .. } = &input.payload {
            let supplied = match &envelope.event {
                sources::SourceEvent::Connection {
                    provider, token, ..
                } => Some((
                    match provider {
                        sources::Provider::Kalshi => sources::Stream::Book,
                        sources::Provider::Coinbase => sources::Stream::Coinbase,
                        sources::Provider::Kraken => sources::Stream::Kraken,
                    },
                    *token,
                )),
                sources::SourceEvent::Subscription { stream, token, .. }
                | sources::SourceEvent::Update { stream, token, .. } => Some((*stream, *token)),
                sources::SourceEvent::Metadata { token, .. } => {
                    Some((sources::Stream::Metadata, *token))
                }
                _ => None,
            };
            if supplied.is_some_and(|(stream, token)| token != self.sources.token(stream)) {
                return Err(Failure::new("stopped_context"));
            }
            // A late result for a scheduled market already retired describes nothing current.
            let retired = self.retired();
            let retired_scope = |scope: Option<&strategy::BindingScope>| match scope {
                Some(
                    strategy::BindingScope::Market { market_id }
                    | strategy::BindingScope::Contract { market_id, .. },
                ) => retired.contains(market_id),
                _ => false,
            };
            let stale = match &envelope.event {
                // Every binding it names, in values and coverage, must belong to a retired market.
                sources::SourceEvent::Update {
                    updates, coverage, ..
                } => {
                    updates.len() + coverage.len() > 0
                        // A value counts only if its descriptor is exactly a catalog binding.
                        && updates.iter().all(|u| {
                            self.bindings.contains(&u.binding)
                                && retired_scope(Some(&u.binding.scope))
                        })
                        && coverage.iter().all(|c| {
                            retired_scope(
                                self.bindings
                                    .iter()
                                    .find(|b| b.binding_id == c.binding_id)
                                    .map(|b| &b.scope),
                            )
                        })
                }
                sources::SourceEvent::Metadata { market_id, .. } => retired.contains(market_id),
                _ => false,
            };
            if stale {
                return Err(Failure::new("stale_result"));
            }
        }
        let at = i64::try_from(input.virtual_ms).map_err(|_| Failure::new("range"))?;
        if let Payload::SourceBook { envelope, books } = &input.payload
            && let sources::SourceEvent::Update { updates, .. } = &envelope.event
        {
            if books.len() > 128 || updates.len() > 128 {
                return Err(Failure::new("resource_limit"));
            }
            if updates.iter().any(|update| update.value.is_none()) {
                let completed: i64 = lock(store)?
                    .paper_summary(self.id)?
                    .completed_ordinal
                    .parse()
                    .map_err(|_| Failure::new("storage"))?;
                if input.ordinal <= completed
                    && lock(store)?.paper_begin_input(self.id, input, canonical, at, !self.live)?
                {
                    return Ok(());
                }
            }
            for book in books {
                if updates.iter().any(|update| {
                    update.binding.binding_id == book.binding_id && update.value.is_none()
                }) && !self.books.iter().any(|previous| {
                    previous.binding_id == book.binding_id
                        && previous.source_market_id == book.source_market_id
                        && previous.source_contract_id == book.source_contract_id
                        && previous.side == book.side
                        && previous.source_generation == book.source_generation
                        && previous.value_transaction == book.value_transaction
                        && previous.observation_number == book.observation_number
                        && previous.ask == book.ask
                        && previous.available_millionths == book.available_millionths
                        && previous.accepted_ms == book.accepted_ms
                }) {
                    return Err(Failure::new("unavailable_evidence"));
                }
            }
        }
        let registering = matches!(
            &input.payload,
            Payload::Source(sources::Envelope {
                event: sources::SourceEvent::RegisterMarket { .. },
                ..
            })
        );
        let full = if self.discovering
            && (registering
                || matches!(
                    &input.payload,
                    Payload::Source(sources::Envelope {
                        event: sources::SourceEvent::Boundary { .. },
                        ..
                    })
                )) {
            let bindings = market_bindings(self.sources.requirements());
            !self.evaluator()?.fits_another_market(bindings)
        } else {
            false
        };
        if full
            && !self.live
            && registering
            && self.current_market.as_ref().is_some_and(|id| {
                self.start.markets.iter().any(|m| {
                    &m.market_id == id && i128::from(m.close_ms) > i128::from(input.virtual_ms)
                })
            })
        {
            let saved = lock(store)?.paper_summary(self.id)?;
            let completed: i64 = saved
                .completed_ordinal
                .parse()
                .map_err(|_| Failure::new("storage"))?;
            if saved.pending_ordinal.is_none() && completed.checked_add(1) == Some(input.ordinal) {
                // Keep replay/conflict handling below; a new refusal consumes no ordinal.
                // Rotating during this window would erase its observed checkpoint latches.
                return Err(Failure::new("market_capacity"));
            }
        }
        // Paper keeps its input record in memory until an event or checkpoint (issue #99).
        let replayed = lock(store)?.paper_begin_input(self.id, input, canonical, at, !self.live)?;
        if replayed {
            return Ok(());
        }
        // Monitoring continues while a purchase is checked: consult the venue before deciding.
        reconcile(store, venue, Some(self.id), "no_outcome")?;
        let mut recorder = lock(store)?;
        // An incoming result is compared with any deferred one before either is paid.
        if let Payload::Settlement(entry) = &input.payload {
            recorder.paper_settle(self.id, entry, at)?;
        }
        recorder.paper_apply_deferred(Some(self.id), at)?;
        let mut transition_market = None;
        if let Payload::Settlement(_) = &input.payload {
            self.live_funds = None;
        } else {
            if let Payload::Book(book) = &input.payload {
                if book.accepted_ms > input.virtual_ms
                    || book.source_generation != self.generation
                    || book.available_millionths > i64::MAX as u64
                    || book.valid_until_ms <= book.accepted_ms
                    || !self.bindings.iter().any(|binding| binding.binding_id==book.binding_id && matches!(&binding.scope,strategy::BindingScope::Contract {market_id,contract_id,side} if market_id==&book.source_market_id && contract_id==&book.source_contract_id && side==&book.side))
                { return Err(Failure::new("unavailable_evidence")); }
                self.books.push(book.clone());
            }
            // Decision 10: rotate about every 12 hours, or earlier when the next market's
            // bindings and measurements would not fit the evaluator's catalog.
            // A registration that would not fit rotates too: an opening missed at the capacity
            // edge sends no boundary.
            let rotate = self.discovering
                && match &input.payload {
                    Payload::Source(e) => match e.event {
                        sources::SourceEvent::Boundary { ref market_id } => {
                            self.sources.verified_opening(market_id, input.virtual_ms)
                                && input.virtual_ms > self.epoch_ms
                                && (full
                                    || input.virtual_ms
                                        >= self.epoch_ms.saturating_add(ROTATION_MS))
                        }
                        sources::SourceEvent::RegisterMarket { .. } => full,
                        _ => false,
                    },
                    _ => false,
                };
            if rotate {
                let rules = saved_rules(&recorder, self.start.strategy_version_id)?;
                // Retain known schedules and verification; values/history warm again.
                let retained = self
                    .sources
                    .snapshot(input.virtual_ms)
                    .map_err(|_| Failure::new("unavailable_evidence"))?
                    .markets
                    .into_iter()
                    .filter(|m| i128::from(m.descriptor.close_ms) > i128::from(input.virtual_ms))
                    .collect::<Vec<_>>();
                let mut fresh_start = self.start.clone();
                fresh_start.markets = retained.iter().map(|m| (*m.descriptor).clone()).collect();
                // Release the old evaluator before allocating its replacement.
                self.evaluator = None;
                let mut fresh = Run::new(self.id, fresh_start, rules, self.live)?;
                fresh
                    .evaluator()?
                    .start_at(input.virtual_ms)
                    .map_err(|_| Failure::new("unavailable_evidence"))?;
                for market in retained.iter().filter(|m| m.verified) {
                    fresh
                        .sources
                        .apply(sources::Envelope {
                            clock: sources::Clock {
                                at_ms: input.virtual_ms,
                                receipt_ms: input.virtual_ms,
                                received_through_ms: input.virtual_ms,
                                completed_frontier_ms: input.virtual_ms,
                            },
                            provider_identity: None,
                            provider_time_utc: None,
                            event: sources::SourceEvent::Metadata {
                                token: fresh.sources.token(sources::Stream::Metadata),
                                market_id: market.descriptor.market_id.clone(),
                                verified: true,
                            },
                        })
                        .map_err(|_| Failure::new("unavailable_evidence"))?;
                }
                self.sources = fresh.sources;
                self.evaluator = fresh.evaluator;
                self.start.markets = fresh.start.markets;
                self.bindings = fresh.bindings;
                self.books.clear();
                self.last_value_transaction = 0;
                self.generation = self
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| Failure::new("resource_limit"))?;
                self.epoch_ms = input.virtual_ms;
            }
            let mut envelope = match &input.payload {
                Payload::Source(envelope) | Payload::SourceBook { envelope, .. } => {
                    envelope.clone()
                }
                _ => sources::Envelope {
                    clock: sources::Clock {
                        at_ms: input.virtual_ms,
                        receipt_ms: input.virtual_ms,
                        received_through_ms: input.virtual_ms,
                        completed_frontier_ms: self.evaluator()?.snapshot().evaluated_through_ms,
                    },
                    provider_identity: None,
                    provider_time_utc: None,
                    event: sources::SourceEvent::Advance,
                },
            };
            // The engine numbers a discovered market's bindings from the strategy's requirements.
            let mut registered = None;
            if let sources::SourceEvent::RegisterMarket {
                token,
                descriptor,
                bindings,
                capabilities,
            } = &mut envelope.event
            {
                if rotate {
                    *token = self.sources.token(sources::Stream::Metadata);
                }
                let next = self
                    .bindings
                    .iter()
                    .map(|b| b.binding_id)
                    .max()
                    .unwrap_or(0)
                    + 1;
                *bindings = scoped_bindings(self.sources.requirements(), Some(descriptor), next);
                *capabilities = granted(bindings);
                registered = Some((descriptor.clone(), bindings.clone()));
            }
            let frontier = self
                .evaluator
                .as_ref()
                .unwrap()
                .snapshot()
                .evaluated_through_ms;
            let initial_admission = self.sources.admission(frontier);
            let previous = self.sources.token(sources::Stream::Book);
            // A control-clock jump cannot replay missed opportunities. Only explicit received
            // coverage authorizes purchases at intermediate instants.
            let covered_clock = matches!(&envelope.event, sources::SourceEvent::Update { coverage, .. }
                if coverage.iter().any(|fact| fact.start_ms <= frontier && fact.end_ms == input.virtual_ms));
            let effect = self
                .sources
                .apply(envelope)
                .map_err(|_| Failure::new("unavailable_evidence"))?;
            if let Some((descriptor, bindings)) = registered {
                recorder.paper_register_market(self.id, &descriptor)?;
                self.bindings.extend(bindings);
                self.start.markets.push(descriptor);
            }
            if previous != self.sources.token(sources::Stream::Book) {
                self.generation = self
                    .generation
                    .checked_add(1)
                    .ok_or_else(|| Failure::new("resource_limit"))?;
                self.books.clear();
            }
            if let Some(transaction) = effect.batch.transactions.iter().find(|t| {
                t.changes.iter().any(|c| {
                    matches!(
                        c,
                        strategy::EvidenceChange::Observation { .. }
                            | strategy::EvidenceChange::Resynchronize { .. }
                    )
                })
            }) {
                self.last_value_transaction = transaction.number;
            }
            if let Payload::SourceBook { envelope, books } = &input.payload {
                let sources::SourceEvent::Update { updates, .. } = &envelope.event else {
                    unreachable!()
                };
                for book in books {
                    let mut book = book.clone();
                    book.source_generation = self.generation;
                    if updates.iter().any(|update| {
                        update.binding.binding_id == book.binding_id && update.value.is_some()
                    }) {
                        book.value_transaction = self.last_value_transaction;
                    }
                    self.books.push(book);
                }
            }
            // Only an exact-opening boundary enters a market; a late promotion is display-only.
            let entered = effect.batch.transactions.iter().find_map(|t| {
                t.changes.iter().find_map(|c| match c {
                    strategy::EvidenceChange::MarketBoundary { market_id } => {
                        Some(market_id.clone())
                    }
                    _ => None,
                })
            });
            self.evaluator()?
                .begin_actionable(effect.batch, initial_admission)
                .map_err(|_| Failure::new("unavailable_evidence"))?;
            loop {
                let mut objective = None;
                let mut objective_ready = false;
                let (decision, complete, purchasable) = loop {
                    let market_changed = self.evaluator.as_ref().unwrap().current_market()
                        != self.current_market.as_deref();
                    if market_changed {
                        let market = self.evaluator()?.current_market().map(str::to_owned);
                        if self.current_market.is_some() && fence.lock().unwrap().stop_after_market
                        {
                            self.open = false;
                        }
                        self.current_market = market;
                        self.participating = false;
                    }
                    // The durable record owns confirmed fills; the evaluator sees only this projection.
                    if !objective_ready || market_changed {
                        objective = match &self.current_market {
                            None => None,
                            Some(market) => {
                                let (confirmed, locked_side, attempted, unresolved) =
                                    recorder.paper_objective(self.id, market)?;
                                let mut buying = confirmed < self.start.settings.quantity;
                                let mut position = None;
                                if self.exit_bid.is_some() && confirmed > 0 {
                                    let (cost, exiting, sold) =
                                        recorder.paper_position(self.id, market)?;
                                    // Once an exit is tried the market is only sold.
                                    buying &= !exiting && self.resumed.is_none();
                                    if !sold {
                                        position = Some(strategy::Position {
                                            quantity: confirmed,
                                            entry_price: average_price(cost, confirmed)?,
                                        });
                                    } else if self.resumed.is_some() {
                                        // Nothing is left to watch, so a new run may start.
                                        self.open = false;
                                    }
                                }
                                Some(strategy::ObjectiveView {
                                    market_id: market.clone(),
                                    requested_quantity: self.start.settings.quantity,
                                    confirmed_quantity: confirmed,
                                    locked_side,
                                    attempt_state: if unresolved {
                                        strategy::AttemptState::Unknown
                                    } else if attempted {
                                        strategy::AttemptState::Finished
                                    } else {
                                        strategy::AttemptState::None
                                    },
                                    safeguards: strategy::Safeguards {
                                        allowed: !unresolved && buying,
                                        yes: strategy::PriceRange {
                                            minimum: self.start.settings.minimum_price,
                                            maximum: self.start.settings.maximum_price,
                                        },
                                        no: strategy::PriceRange {
                                            minimum: self.start.settings.minimum_price,
                                            maximum: self.start.settings.maximum_price,
                                        },
                                    },
                                    position,
                                })
                            }
                        };

                        objective_ready = true;
                    }
                    let purchasable = objective.as_ref().is_some_and(|o| o.safeguards.allowed);
                    let progress = self
                        .evaluator()?
                        .process_paper(objective.as_ref(), covered_clock);
                    match progress {
                        strategy::PaperSliceResult::Pending { .. } => {
                            if fence.lock().unwrap().quit {
                                self.open = false;
                                return Err(Failure::new("stopped_context"));
                            }
                        }
                        strategy::PaperSliceResult::Actionable(decision) => {
                            break (decision, false, purchasable);
                        }
                        strategy::PaperSliceResult::Complete(decision) => {
                            break (decision, true, purchasable);
                        }
                        _ => return Err(Failure::new("unavailable_evidence")),
                    }
                };
                // Closing a quiet market can complete in the same slice that clears it.
                let market = self.evaluator()?.current_market().map(str::to_owned);
                if market != self.current_market {
                    if self.current_market.is_some() && fence.lock().unwrap().stop_after_market {
                        self.open = false;
                    }
                    self.current_market = market;
                    self.participating = false;
                }
                let at = i64::try_from(decision.evaluated_through_ms)
                    .map_err(|_| Failure::new("range"))?;
                if !self.participating {
                    let fence = fence.lock().unwrap();
                    if (fence.stop_after_market && self.resumed.is_none())
                        || fence.quit
                        || fence.input_stopped
                    {
                        self.open = false;
                    }
                    if let Some(market) = self.current_market.as_ref()
                        && self.open
                        && self.resumed.is_none()
                        && entered.as_ref() == Some(market)
                        && decision.phase == "Active"
                    {
                        let safe_to_resume = !fence.purchases_blocked()
                            && !recorder.paper_has_unconfirmed_purchase(self.id)?
                            && (!self.live
                                || self
                                    .live_funds
                                    .as_ref()
                                    .is_some_and(|funds| funds.contains(&at)));
                        if recorder.paper_allow_entry(self.id, market, at, safe_to_resume)? {
                            self.participating = true;
                            if self.start.auto_transition
                                && !self.live
                                && safe_to_resume
                                && decision.phase == "Active"
                                && self
                                    .evaluator
                                    .as_ref()
                                    .is_some_and(|e| e.all_inputs_ready())
                            {
                                transition_market = Some(market.clone());
                            }
                        } else if self
                            .start
                            .settings
                            .limits
                            .is_some_and(|limits| !limits.resume_next_day)
                        {
                            self.open = false;
                        }
                    }
                }
                // A paper purchase refused as last time writes nothing; its decision is written
                // below if the attempt ends otherwise.
                let mut deferred = None;
                if let Some(_market) = self
                    .current_market
                    .as_ref()
                    .filter(|_| decision.phase == "Active" && self.open && self.participating)
                {
                    // Rewriting every evidence row on every quote dominated time and disk
                    // writes: any change, latch or purchase candidate is recorded at once, and
                    // only a live run refreshes unchanged statuses once a second.
                    let shape = decision.shape;
                    let fresh = decision.candidate.is_none()
                        && self.recorded.is_some_and(|(old, at)| {
                            old == shape
                                && (!self.live || input.virtual_ms < at + EVIDENCE_REFRESH_MS)
                        });
                    if !self.live
                        && purchasable
                        && decision.candidate.as_ref().is_some_and(|c| !c.exit)
                        && self.refused.is_some()
                        && self.recorded.is_some_and(|(old, _)| old == shape)
                        && !fence.lock().unwrap().purchases_blocked()
                    {
                        deferred = Some(shape);
                    } else if !fresh {
                        let full = self.evaluator()?.materialize_decision(
                            decision.phase,
                            objective.as_ref(),
                            decision.intermediate,
                        );
                        self.record(&mut recorder, &full, shape, input.virtual_ms)?;
                    }
                }
                if self.open
                    && self.participating
                    && purchasable
                    && fence.lock().unwrap().purchases_blocked()
                    && decision
                        .leaves
                        .iter()
                        .any(|leaf| leaf.qualified_side.is_some())
                    && let Some(market) = &self.current_market
                {
                    recorder.paper_market_progress(self.id, market, "purchases_paused", true)?;
                }
                if self.open
                    && self.participating
                    && let Some(candidate) = &decision.candidate
                    && (purchasable || candidate.exit)
                {
                    let leg = if candidate.exit {
                        Leg::Exit
                    } else {
                        Leg::Entry
                    };
                    let descriptor = self
                        .start
                        .markets
                        .iter()
                        .find(|m| m.market_id == candidate.market_id)
                        .ok_or_else(|| Failure::new("unavailable_evidence"))?;
                    let book = self.books.iter().find(|book| {
                        (candidate.exit || book.accepted_ms >= self.minimum_book_ms)
                            && book.matches(
                                &candidate.market_id,
                                &descriptor.contract_id,
                                candidate.side,
                                self.generation,
                                decision.evaluated_through_ms,
                                &candidate.ask,
                            )
                    });
                    if let Some(book) = book {
                        let source_view = self
                            .sources
                            .snapshot(input.virtual_ms)
                            .map_err(|_| Failure::new("unavailable_evidence"))?;
                        let dependencies = source_view
                            .bindings
                            .iter()
                            .map(|b| b.binding.binding_id)
                            .collect::<Vec<_>>();
                        let stamp = self
                            .sources
                            .stamp(&dependencies)
                            .map_err(|_| Failure::new("unavailable_evidence"))?;
                        if self.sources.is_current(&stamp) && !fence.lock().unwrap().blocked(leg) {
                            let have_funds = !self.live
                                || self
                                    .live_funds
                                    .as_ref()
                                    .is_some_and(|funds| funds.contains(&at));
                            let intent = match leg {
                                Leg::Exit => recorder.paper_exit_intent(
                                    self.id,
                                    candidate,
                                    book,
                                    at,
                                    self.epoch_ms as i64,
                                ),
                                Leg::Entry if have_funds => {
                                    recorder.paper_intent(self.id, candidate, book, at)
                                }
                                Leg::Entry => Err(Failure::new("funds_unavailable")),
                            };
                            if let Some(shape) = deferred.take()
                                && intent.as_ref().err().map(|e| e.code) != self.refused
                            {
                                let full = self.evaluator()?.materialize_decision(
                                    decision.phase,
                                    objective.as_ref(),
                                    decision.intermediate,
                                );
                                self.record(&mut recorder, &full, shape, input.virtual_ms)?;
                            }
                            match intent {
                                Err(error)
                                    if matches!(
                                        error.code,
                                        "insufficient_funds"
                                            | "price"
                                            | "daily_budget"
                                            | "funds_unavailable"
                                    ) =>
                                {
                                    if matches!(error.code, "daily_budget" | "funds_unavailable")
                                        || error.code == "insufficient_funds"
                                            && self.start.settings.limits.is_some()
                                    {
                                        recorder.paper_risk_refusal(
                                            self.id,
                                            &candidate.market_id,
                                            error.code,
                                        )?;
                                    }
                                    recorder.paper_market_progress(
                                        self.id,
                                        &candidate.market_id,
                                        error.code,
                                        true,
                                    )?;
                                    self.refused = Some(error.code);
                                }
                                Err(error) => return Err(error),
                                Ok(None) => {}
                                Ok(Some(attempt)) => {
                                    #[cfg(test)]
                                    let barrier = fence.lock().unwrap().dispatch_barrier.take();
                                    #[cfg(test)]
                                    let stop = || {
                                        if let Some((entered, proceed)) = &barrier {
                                            let _ = entered.send(());
                                            let _ = proceed
                                                .recv_timeout(std::time::Duration::from_secs(5));
                                        }
                                    };
                                    #[cfg(test)]
                                    stop();
                                    let f = fence.lock().unwrap();
                                    if !f.blocked(leg) && !f.quit && self.open {
                                        #[cfg(test)]
                                        stop();
                                        // Pause and Quit wait for the marker: either they win, or the order is dispatched.
                                        let order =
                                            recorder.paper_dispatch(self.id, leg, attempt, at)?;
                                        self.live_funds = None;
                                        drop(f);
                                        drop(recorder);
                                        let exchange = venue.is_exchange();
                                        let reply = match leg {
                                            Leg::Entry => venue.submit(&order),
                                            Leg::Exit => venue.sell(&order),
                                        };
                                        recorder = lock(store)?;
                                        match reply {
                                            Some(fill) => {
                                                let result = recorder.paper_finish(
                                                    self.id,
                                                    leg,
                                                    attempt,
                                                    Some(fill),
                                                    exchange,
                                                );
                                                conflict(
                                                    &mut recorder,
                                                    self.id,
                                                    leg,
                                                    attempt,
                                                    result,
                                                )?
                                            }
                                            // Unknown, not zero: the reservation and block remain.
                                            None => recorder.paper_interrupt(
                                                self.id,
                                                leg,
                                                attempt,
                                                "no_outcome",
                                            )?,
                                        }
                                    } else {
                                        drop(f);
                                        recorder
                                            .paper_finish(self.id, leg, attempt, None, false)?;
                                    }
                                }
                            }
                        }
                    } else if !candidate.exit {
                        if let Some(shape) = deferred.take() {
                            let full = self.evaluator()?.materialize_decision(
                                decision.phase,
                                objective.as_ref(),
                                decision.intermediate,
                            );
                            self.record(&mut recorder, &full, shape, input.virtual_ms)?;
                        }
                        recorder.paper_market_progress(
                            self.id,
                            &candidate.market_id,
                            "evidence_mismatch",
                            true,
                        )?;
                    }
                }
                // The purchase was not attempted after all.
                if let Some(shape) = deferred {
                    let full = self.evaluator()?.materialize_decision(
                        decision.phase,
                        objective.as_ref(),
                        decision.intermediate,
                    );
                    self.record(&mut recorder, &full, shape, input.virtual_ms)?;
                }
                if complete {
                    break;
                }
            }
            // Older quotes remain only for the catch-up instants of this input.
            let mut retained = std::collections::BTreeSet::new();
            self.books.reverse();
            self.books.retain(|book| retained.insert(book.binding_id));
            self.books.reverse();
            if let Some((market, close_ms)) = self.resumed.clone() {
                if self.current_market.is_none()
                    && input.virtual_ms < close_ms
                    && self.start.markets.iter().any(|m| m.market_id == market)
                {
                    self.evaluator()?
                        .adopt(&market)
                        .map_err(|_| Failure::new("unavailable_evidence"))?;
                    self.current_market = Some(market);
                    self.participating = true;
                }
                self.open &= input.virtual_ms < close_ms;
            }
        }
        if !self.discovering
            && input.virtual_ms
                >= self
                    .start
                    .markets
                    .last()
                    .map_or(0, |m| m.close_ms.max(0) as u64)
        {
            self.open = false;
        }
        if loss {
            // Source state now blocks purchases itself until fresh verified evidence arrives.
            let mut f = fence.lock().unwrap();
            f.source_losses = f.source_losses.saturating_sub(1);
        }
        if fence.lock().unwrap().input_stopped {
            self.open = false;
        }
        let state = if !self.open {
            "stopped"
        } else if fence.lock().unwrap().purchases_blocked() {
            "paused"
        } else if self.participating {
            "active"
        } else {
            "waiting"
        };
        if !self.open {
            recorder.paper_finalize_markets(self.id)?;
        }
        #[cfg(test)]
        if transition_market.is_some() {
            let barrier = fence.lock().unwrap().transition_barrier.take();
            if let Some((entered, proceed)) = barrier {
                entered.send(()).unwrap();
                proceed
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .unwrap();
            }
        }
        // A Stop, Pause, or source loss admitted before this commit wins the boundary.
        let transition_fence = transition_market.as_ref().map(|_| fence.lock().unwrap());
        let transition_market = transition_market.filter(|_| {
            transition_fence.as_ref().is_some_and(|fence| {
                self.open
                    && !fence.purchases_blocked()
                    && !fence.stop_after_market
                    && !fence.quit
                    && !fence.input_stopped
            })
        });
        recorder.paper_complete_input(
            input,
            canonical,
            self.evaluator
                .as_ref()
                .ok_or_else(|| Failure::new("unavailable_evidence"))?
                .snapshot()
                .evaluated_through_ms as i64,
            state,
            transition_market.as_deref(),
            !self.live,
        )?;
        Ok(())
    }
}

/// What each of `quantity` contracts cost on average, before fees.
fn average_price(cost: i64, quantity: u64) -> Result<Decimal, Failure> {
    strategy::divide_even(cost.into(), quantity.into())
        .and_then(|n| Decimal::parse(&contract_cents(i64::try_from(n).ok()?)).ok())
        .ok_or_else(|| Failure::new("range"))
}

fn saved_rules(recorder: &Recorder, version: i64) -> Result<crate::ValidatedStrategy, Failure> {
    match recorder
        .strategy_detail(version)
        .map_err(|_| Failure::new("storage"))?
    {
        crate::StrategyResponse::Detail { version }
            if version.summary.status == crate::VersionStatus::Supported =>
        {
            crate::ValidatedStrategy::parse(
                version
                    .json
                    .as_deref()
                    .ok_or_else(|| Failure::new("storage"))?,
            )
            .map_err(|_| Failure::new("unsupported_input"))
        }
        _ => Err(Failure::new("unsupported_input")),
    }
}
/// Decision 10: about every 12 hours, earlier if the evaluator's binding catalog requires, a
/// continuous observed run restarts its source state and evaluator at a market boundary.
/// Warm-up restarts there; recorded history, daily results and provenance continue.
const ROTATION_MS: u64 = 12 * 60 * 60 * 1000;
/// How many bindings one discovered market adds to the run's catalog.
fn market_bindings(requirements: &[strategy::SourceRequirement]) -> usize {
    let market = strategy::MarketDescriptor {
        series_id: String::new(),
        market_id: String::new(),
        contract_id: String::new(),
        open_ms: 0,
        close_ms: 0,
    };
    scoped_bindings(requirements, Some(&market), 1).len()
}

/// The run's bindings for one market's contract and market inputs, or (None) its underlying
/// inputs, numbered from `next`. Scope follows the validated instrument, never a strategy name.
fn scoped_bindings(
    requirements: &[strategy::SourceRequirement],
    market: Option<&strategy::MarketDescriptor>,
    next: u32,
) -> Vec<strategy::BindingDescriptor> {
    let mut bindings = Vec::new();
    for requirement in requirements {
        let scopes = match (market, requirement.side) {
            (None, None) if requirement.is_underlying() => {
                vec![strategy::BindingScope::Underlying]
            }
            (Some(m), None) if requirement.instrument == "current_market" => {
                vec![strategy::BindingScope::Market {
                    market_id: m.market_id.clone(),
                }]
            }
            (Some(m), Some(side)) => match side {
                strategy::SourceSide::Fixed(side) => vec![side],
                strategy::SourceSide::Selected => vec![Side::Yes, Side::No],
            }
            .into_iter()
            .map(|side| strategy::BindingScope::Contract {
                market_id: m.market_id.clone(),
                contract_id: m.contract_id.clone(),
                side,
            })
            .collect(),
            _ => vec![],
        };
        for scope in scopes {
            bindings.push(strategy::BindingDescriptor {
                binding_id: next + bindings.len() as u32,
                input_id: requirement.input_id.clone(),
                scope,
            });
        }
    }
    bindings
}
/// Paper trusts its caller's leases and coverage; a source that cannot supply them sends none.
fn granted(bindings: &[strategy::BindingDescriptor]) -> Vec<(u32, sources::Capabilities)> {
    let caps = sources::Capabilities {
        current: None,
        observations: None,
        history: None,
    };
    bindings.iter().map(|b| (b.binding_id, caps)).collect()
}

impl Input {
    /// Whether admission counts this input as a source loss. A late unverified result for a
    /// retired scheduled market is stale, not a loss; an unknown market still counts.
    pub(crate) fn revokes(&self, current: &InputContext, retired: &[String]) -> bool {
        if self.context.run_id != current.run_id
            || self.context.generation != current.generation
            || self.context.tokens[BOOK] != current.tokens[BOOK]
            || self.context.tokens[METADATA] != current.tokens[METADATA]
        {
            return false;
        }
        match &self.payload {
            Payload::Source(sources::Envelope {
                event:
                    sources::SourceEvent::Connection {
                        provider: sources::Provider::Kalshi,
                        token,
                        state,
                    },
                ..
            }) => *token == current.tokens[BOOK] && *state != sources::Connection::Open,
            Payload::Source(sources::Envelope {
                event:
                    sources::SourceEvent::Metadata {
                        token,
                        market_id,
                        verified: false,
                    },
                ..
            }) => *token == current.tokens[METADATA] && !retired.contains(market_id),
            _ => false,
        }
    }
    /// A book initialized with a non-zero observation number must name the number the run holds
    /// for its binding (`Run::observations`): a quote sent again after a loss keeps it.
    pub(crate) fn resent(&self, observations: &[(u32, u64)]) -> Result<(), Failure> {
        if let Payload::SourceBook { envelope, books } = &self.payload
            && let sources::SourceEvent::Update { updates, .. } = &envelope.event
            && books.iter().any(|book| {
                book.observation_number != 0
                    && updates.iter().any(|update| {
                        update.binding.binding_id == book.binding_id
                            && matches!(update.value, Some(sources::ValueUpdate::Initialize(_)))
                    })
                    && !observations.contains(&(book.binding_id, book.observation_number))
            })
        {
            return Err(Failure::new("unavailable_evidence"));
        }
        Ok(())
    }
    /// Validates every constraint enforced by [`Self::canonical`] without allocating the JSON
    /// string for small inputs whose canonical encoding is mathematically guaranteed to fit within
    /// the 65,536-byte limit. Large or settlement inputs are materialized immediately so the exact
    /// byte-length limit is enforced at the same input and time as `canonical()`.
    pub(crate) fn validate_canonical(&self) -> Result<Option<String>, Failure> {
        let invalid = || Failure::new("range");
        if self.ordinal <= 0 || self.virtual_ms > i64::MAX as u64 {
            return Err(invalid());
        }
        let materialized = match &self.payload {
            Payload::Advance => None,
            Payload::Settlement(_) => Some(self.canonical()?),
            Payload::Book(book) => {
                self.validate_book(book, book.source_generation)?;
                None
            }
            Payload::Source(envelope) => {
                let large = self.validate_source(envelope)?;
                if large { Some(self.canonical()?) } else { None }
            }
            Payload::SourceBook { envelope, books } => {
                let sources::SourceEvent::Update {
                    stream: sources::Stream::Book,
                    updates,
                    ..
                } = &envelope.event
                else {
                    return Err(invalid());
                };
                if books.is_empty() || books.len() > 128 || books.capacity() > 128 {
                    return Err(Failure::new("resource_limit"));
                }
                for (i, book) in books.iter().enumerate() {
                    if books[..i].iter().any(|previous| previous.binding_id == book.binding_id)
                        || !updates.iter().any(|update| {
                            update.binding.binding_id == book.binding_id
                                && matches!(&update.binding.scope, strategy::BindingScope::Contract { market_id, contract_id, side }
                                    if market_id == &book.source_market_id && contract_id == &book.source_contract_id && side == &book.side)
                                && update.unit == strategy::RuleUnit::ContractCents
                                && update.valid_until_ms == Some(book.valid_until_ms)
                                && match update.value {
                                    Some(sources::ValueUpdate::Initialize(value)) => book.source_generation == 0 && book.value_transaction == 0 && book.accepted_ms == self.virtual_ms && book.ask == value,
                                    Some(sources::ValueUpdate::Observation { number, value }) => book.source_generation == 0 && book.value_transaction == 0 && book.accepted_ms == self.virtual_ms && book.observation_number == number && book.ask == value,
                                    None => book.source_generation == self.context.generation && book.accepted_ms <= self.virtual_ms,
                                }
                        }) {
                        return Err(Failure::new("unavailable_evidence"));
                    }
                    self.validate_book(book, self.context.generation)?;
                }
                let large = self.validate_source(envelope)?;
                if large || books.len() > 12 {
                    Some(self.canonical()?)
                } else {
                    None
                }
            }
        };
        #[cfg(debug_assertions)]
        if materialized.is_none() {
            assert!(
                self.canonical().is_ok(),
                "validate_canonical accepted an input rejected by canonical()"
            );
        }
        Ok(materialized)
    }
    fn validate_book(&self, book: &Book, generation: u64) -> Result<(), Failure> {
        let invalid = || Failure::new("range");
        if generation < self.context.generation {
            return Err(Failure::new("stale_result"));
        }
        if book.accepted_ms > self.virtual_ms
            || book.valid_until_ms <= book.accepted_ms
            || generation != self.context.generation
            || book.available_millionths > i64::MAX as u64
            || !(0..=100_000_000).contains(&book.ask.millionths())
        {
            return Err(invalid());
        }
        bounded_text(&book.source_market_id)?;
        bounded_text(&book.source_contract_id)?;
        Ok(())
    }
    /// Returns `Ok(true)` if the event could possibly exceed the 65,536-byte canonical limit
    /// (so the caller must materialize `canonical()` to check exact length).
    fn validate_source(&self, envelope: &sources::Envelope) -> Result<bool, Failure> {
        let invalid = || Failure::new("range");
        let clock = envelope.clock;
        if clock.at_ms != self.virtual_ms
            || clock.receipt_ms > clock.at_ms
            || clock.completed_frontier_ms > clock.at_ms
            || clock.at_ms > clock.received_through_ms
            || clock.received_through_ms > i64::MAX as u64
        {
            return Err(invalid());
        }
        if envelope
            .provider_identity
            .as_ref()
            .is_some_and(|s| s.len() > 128 || s.capacity() > 128)
            || envelope
                .provider_time_utc
                .as_ref()
                .is_some_and(|s| s.len() > 128 || s.capacity() > 128)
        {
            return Err(invalid());
        }
        match &envelope.event {
            sources::SourceEvent::Connection { .. }
            | sources::SourceEvent::Subscription { .. }
            | sources::SourceEvent::Advance => Ok(false),
            sources::SourceEvent::Metadata { market_id, .. }
            | sources::SourceEvent::Boundary { market_id } => {
                bounded_text(market_id)?;
                Ok(false)
            }
            sources::SourceEvent::RegisterMarket {
                descriptor: m,
                bindings,
                capabilities,
                ..
            } => {
                if !bindings.is_empty() || !capabilities.is_empty() {
                    return Err(invalid());
                }
                bounded_text(&m.series_id)?;
                bounded_text(&m.market_id)?;
                bounded_text(&m.contract_id)?;
                Ok(false)
            }
            sources::SourceEvent::Update {
                updates, coverage, ..
            } => {
                if updates.len() > 128
                    || coverage.len() > 128
                    || updates.capacity() > 128
                    || coverage.capacity() > 128
                {
                    return Err(Failure::new("resource_limit"));
                }
                for update in updates {
                    bounded_text(&update.binding.input_id)?;
                    match &update.binding.scope {
                        strategy::BindingScope::Underlying => {}
                        strategy::BindingScope::Market { market_id } => {
                            bounded_text(market_id)?;
                        }
                        strategy::BindingScope::Contract {
                            market_id,
                            contract_id,
                            ..
                        } => {
                            bounded_text(market_id)?;
                            bounded_text(contract_id)?;
                        }
                    }
                }
                Ok(updates.len() > 12 || coverage.len() > 32)
            }
            _ => Err(Failure::new("unsupported_input")),
        }
    }
    pub(crate) fn canonical(&self) -> Result<String, Failure> {
        let invalid = || Failure::new("range");
        if self.ordinal <= 0 || self.virtual_ms > i64::MAX as u64 {
            return Err(invalid());
        }
        let mut out = Canonical::default();
        out.open();
        out.item("paper_input_v1");
        out.text(self.context.run_id);
        out.text(self.context.generation);
        out.text(self.ordinal);
        out.text(self.virtual_ms);
        self.canonical_payload(&self.payload, &mut out)?;
        out.close();
        let encoded = out.0;
        if encoded.len() > 65536 {
            return Err(Failure::new("resource_limit"));
        }
        Ok(encoded)
    }
    fn canonical_payload(&self, payload: &Payload, out: &mut Canonical) -> Result<(), Failure> {
        let invalid = || Failure::new("range");
        let text = bounded_text;
        out.open();
        match payload {
            Payload::SourceBook { envelope, books } => {
                let sources::SourceEvent::Update {
                    stream: sources::Stream::Book,
                    updates,
                    ..
                } = &envelope.event
                else {
                    return Err(invalid());
                };
                if books.is_empty() || books.len() > 128 || books.capacity() > 128 {
                    return Err(Failure::new("resource_limit"));
                }
                let mut encoded = Canonical::default();
                encoded.open();
                for (i, book) in books.iter().enumerate() {
                    if books[..i].iter().any(|previous| previous.binding_id == book.binding_id)
                        || !updates.iter().any(|update| {
                            update.binding.binding_id == book.binding_id
                                && matches!(&update.binding.scope, strategy::BindingScope::Contract { market_id, contract_id, side }
                                    if market_id == &book.source_market_id && contract_id == &book.source_contract_id && side == &book.side)
                                && update.unit == strategy::RuleUnit::ContractCents
                                && update.valid_until_ms == Some(book.valid_until_ms)
                                && match update.value {
                                    // A non-zero observation is checked at admission against the numbers the run published.
                                    Some(sources::ValueUpdate::Initialize(value)) => book.source_generation == 0 && book.value_transaction == 0 && book.accepted_ms == self.virtual_ms && book.ask == value,
                                    Some(sources::ValueUpdate::Observation { number, value }) => book.source_generation == 0 && book.value_transaction == 0 && book.accepted_ms == self.virtual_ms && book.observation_number == number && book.ask == value,
                                    None => book.source_generation == self.context.generation && book.accepted_ms <= self.virtual_ms,
                                }
                        }) {
                        return Err(Failure::new("unavailable_evidence"));
                    }
                    encoded.open();
                    self.canonical_book(book, self.context.generation, &mut encoded)?;
                    encoded.close();
                }
                encoded.close();
                out.item("source_book");
                out.open();
                self.canonical_source(envelope, out)?;
                out.close();
                out.next();
                out.0.push_str(&encoded.0);
            }
            Payload::Advance => out.item("advance"),
            Payload::Settlement(entry) => {
                if entry.close_ms > entry.available_ms || entry.available_ms > self.virtual_ms {
                    return Err(invalid());
                }
                text(&entry.source_market_id)?;
                text(&entry.source_contract_id)?;
                text(&entry.outcome_id)?;
                out.item("settlement");
                // Through a value: its keys are sorted.
                out.item(&serde_json::json!(entry));
            }
            Payload::Book(book) => self.canonical_book(book, book.source_generation, out)?,
            Payload::Source(envelope) => self.canonical_source(envelope, out)?,
        }
        out.close();
        Ok(())
    }
    /// `generation` stands in for the book's own.
    fn canonical_book(
        &self,
        book: &Book,
        generation: u64,
        out: &mut Canonical,
    ) -> Result<(), Failure> {
        let invalid = || Failure::new("range");
        let text = bounded_text;
        // A book from an older subscription is late, not malformed.
        if generation < self.context.generation {
            return Err(Failure::new("stale_result"));
        }
        if book.accepted_ms > self.virtual_ms
            || book.valid_until_ms <= book.accepted_ms
            || generation != self.context.generation
            || book.available_millionths > i64::MAX as u64
            || !(0..=100_000_000).contains(&book.ask.millionths())
        {
            return Err(invalid());
        }
        text(&book.source_market_id)?;
        text(&book.source_contract_id)?;
        out.item("book");
        out.item(&book.source_market_id);
        out.item(&book.source_contract_id);
        out.item(&book.side);
        out.item(&book.binding_id);
        out.text(generation);
        out.text(book.value_transaction);
        out.text(book.observation_number);
        out.text(book.ask);
        out.text(book.available_millionths);
        out.text(book.accepted_ms);
        out.text(book.valid_until_ms);
        Ok(())
    }
    fn canonical_source(
        &self,
        envelope: &sources::Envelope,
        out: &mut Canonical,
    ) -> Result<(), Failure> {
        let invalid = || Failure::new("range");
        let text = bounded_text;
        let clock = envelope.clock;
        if clock.at_ms != self.virtual_ms
            || clock.receipt_ms > clock.at_ms
            || clock.completed_frontier_ms > clock.at_ms
            || clock.at_ms > clock.received_through_ms
            || clock.received_through_ms > i64::MAX as u64
        {
            return Err(invalid());
        }
        if envelope
            .provider_identity
            .as_ref()
            .is_some_and(|s| s.len() > 128 || s.capacity() > 128)
            || envelope
                .provider_time_utc
                .as_ref()
                .is_some_and(|s| s.len() > 128 || s.capacity() > 128)
        {
            return Err(invalid());
        }
        out.item("source");
        out.text(clock.at_ms);
        out.text(clock.receipt_ms);
        out.text(clock.received_through_ms);
        out.text(clock.completed_frontier_ms);
        out.item(&envelope.provider_identity);
        out.item(&envelope.provider_time_utc);
        out.open();
        match &envelope.event {
            sources::SourceEvent::Connection {
                provider, state, ..
            } => {
                out.item("connection");
                out.text(format_args!("{provider:?}"));
                out.text(format_args!("{state:?}"));
            }
            sources::SourceEvent::Subscription { stream, state, .. } => {
                out.item("subscription");
                out.text(format_args!("{stream:?}"));
                out.text(format_args!("{state:?}"));
            }
            sources::SourceEvent::Metadata {
                market_id,
                verified,
                ..
            } => {
                text(market_id)?;
                out.item("metadata");
                out.item(market_id);
                out.item(verified);
            }
            sources::SourceEvent::Boundary { market_id } => {
                text(market_id)?;
                out.item("boundary");
                out.item(market_id);
            }
            sources::SourceEvent::Advance => out.item("advance"),
            sources::SourceEvent::RegisterMarket {
                descriptor: m,
                bindings,
                capabilities,
                ..
            } => {
                // The engine assigns bindings, so the receipt is the descriptor alone.
                if !bindings.is_empty() || !capabilities.is_empty() {
                    return Err(invalid());
                }
                text(&m.series_id)?;
                text(&m.market_id)?;
                text(&m.contract_id)?;
                out.item("register");
                out.item(&m.series_id);
                out.item(&m.market_id);
                out.item(&m.contract_id);
                out.text(m.open_ms);
                out.text(m.close_ms);
            }
            sources::SourceEvent::Update {
                stream,
                updates,
                coverage,
                ..
            } => {
                if updates.len() > 128
                    || coverage.len() > 128
                    || updates.capacity() > 128
                    || coverage.capacity() > 128
                {
                    return Err(Failure::new("resource_limit"));
                }
                out.item("update");
                out.text(format_args!("{stream:?}"));
                out.open();
                for update in updates {
                    text(&update.binding.input_id)?;
                    out.open();
                    out.item(&update.binding.binding_id);
                    out.item(&update.binding.input_id);
                    out.open();
                    match &update.binding.scope {
                        strategy::BindingScope::Underlying => out.item("underlying"),
                        strategy::BindingScope::Market { market_id } => {
                            text(market_id)?;
                            out.item("market");
                            out.item(market_id);
                        }
                        strategy::BindingScope::Contract {
                            market_id,
                            contract_id,
                            side,
                        } => {
                            text(market_id)?;
                            text(contract_id)?;
                            out.item("contract");
                            out.item(market_id);
                            out.item(contract_id);
                            out.item(side);
                        }
                    }
                    out.close();
                    out.text(format_args!("{:?}", update.unit));
                    match update.value {
                        None => out.item(&()),
                        Some(sources::ValueUpdate::Initialize(value)) => {
                            out.open();
                            out.item("initialize");
                            out.text(value);
                            out.close();
                        }
                        Some(sources::ValueUpdate::Observation { number, value }) => {
                            out.open();
                            out.item("observation");
                            out.text(number);
                            out.text(value);
                            out.close();
                        }
                    }
                    match update.valid_until_ms {
                        None => out.item(&()),
                        Some(until) => out.text(until),
                    }
                    out.close();
                }
                out.close();
                out.open();
                for c in coverage {
                    out.open();
                    out.item(&c.binding_id);
                    out.text(c.start_ms);
                    out.text(c.end_ms);
                    out.close();
                }
                out.close();
            }
            _ => return Err(Failure::new("unsupported_input")),
        }
        out.close();
        Ok(())
    }
}
/// The bytes `serde_json` gives an array, written without building its values.
#[derive(Default)]
struct Canonical(String);
impl Canonical {
    fn next(&mut self) {
        if !self.0.is_empty() && !self.0.ends_with('[') {
            self.0.push(',');
        }
    }
    fn open(&mut self) {
        self.next();
        self.0.push('[');
    }
    fn close(&mut self) {
        self.0.push(']');
    }
    fn item<T: Serialize + ?Sized>(&mut self, value: &T) {
        self.next();
        // Text, numbers and plain names always serialize.
        self.0
            .push_str(&serde_json::to_string(value).unwrap_or_default());
    }
    /// `value` as JSON text; it must need no escaping, as numbers and variant names do not.
    fn text(&mut self, value: impl std::fmt::Display) {
        use std::fmt::Write;
        self.next();
        let _ = write!(self.0, "\"{value}\"");
    }
}
fn bounded_text(s: &String) -> Result<(), Failure> {
    if s.len() <= 128 && s.capacity() <= 128 {
        Ok(())
    } else {
        Err(Failure::new("range"))
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct MarketReceipt {
    pub run_id: String,
    pub strategy_version_id: String,
    /// The run's immutable data origin (`OBSERVED_REVISION` or a synthetic scenario).
    pub scenario_revision: String,
    pub paper_market_id: String,
    pub source_market_id: String,
    pub source_contract_id: String,
    pub series_id: String,
    pub open_utc_ms: String,
    pub close_utc_ms: String,
    pub close_day: String,
    pub reason: String,
    pub participated: bool,
    pub risk_block: Option<String>,
    pub primary_witness: Option<serde_json::Value>,
    pub purchase_check: Option<serde_json::Value>,
    pub more_evidence: bool,
    pub requested_quantity: String,
    /// Objective-level: an unresolved attempt's state, else `full`/`partial` from confirmed
    /// fills, else the latest attempt's terminal state. Amounts total all confirmed fills;
    /// price, available quantity and time describe the latest attempt.
    pub attempt_state: Option<String>,
    pub attempt_count: String,
    pub side: Option<String>,
    pub price: Option<String>,
    pub available_millionths: Option<String>,
    pub attempt_virtual_ms: Option<String>,
    pub filled_quantity: Option<String>,
    pub cost: Option<String>,
    pub fee: Option<String>,
    pub debit: Option<String>,
    pub payout: Option<String>,
    pub settled_net: Option<String>,
    pub winning_side: Option<String>,
    pub settlement_virtual_ms: Option<String>,
    pub settlement_recorded_at: Option<String>,
    pub recovery: Option<Recovery>,
    /// The market's latest exit attempt. Absent when none was made, as for every strategy
    /// without exits; `settled_net` then covers only the contracts held to settlement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit: Option<ExitReceipt>,
}
/// A sale before settlement: contracts sold, their proceeds, the sale's fee, and the realized
/// `net` after the sold contracts' share of the purchase cost and fees.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct ExitReceipt {
    pub rule_id: String,
    pub state: String,
    pub price: String,
    pub requested_quantity: String,
    pub filled_quantity: String,
    pub proceeds: String,
    pub fee: String,
    pub net: String,
    pub virtual_ms: String,
    pub recorded_at: String,
    pub attempt_count: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct HistoryPage {
    pub markets: Vec<MarketReceipt>,
    pub next_cursor: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct EvidenceRecord {
    pub evidence_id: String,
    pub first_virtual_ms: String,
    pub last_virtual_ms: String,
    pub repetitions: String,
    pub witness: serde_json::Value,
}
#[derive(Clone, Debug, Serialize)]
pub struct EvidencePage {
    pub evidence: Vec<EvidenceRecord>,
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioMarket {
    pub series_id: String,
    pub source_market_id: String,
    pub source_contract_id: String,
    pub open_ms: i64,
    pub close_ms: i64,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioObservation {
    pub at_ms: u64,
    pub source_market_id: String,
    pub yes_ask: String,
    pub no_ask: String,
    pub available_millionths: String,
    pub valid_until_ms: u64,
}
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub format: u8,
    pub revision: String,
    pub origin: String,
    pub markets: Vec<ScenarioMarket>,
    pub observations: Vec<ScenarioObservation>,
    pub settlements: Vec<SettlementManifestEntry>,
}
impl Scenario {
    pub fn parse(json: &str) -> Result<Self, Failure> {
        if json.len() > 16384 {
            return Err(Failure::new("resource_limit"));
        }
        let scenario: Self =
            serde_json::from_str(json).map_err(|_| Failure::new("invalid_request"))?;
        if scenario.format != 1
            || scenario.origin != "synthetic_controlled"
            || scenario.observations.len() > 16
        {
            return Err(Failure::new("unsupported_input"));
        }
        let start = scenario.start(
            "00000000-0000-4000-8000-000000000001".into(),
            1,
            Settings {
                quantity: 1,
                minimum_price: Decimal::parse("0").unwrap(),
                maximum_price: Decimal::parse("100").unwrap(),
                starting_balance: DOLLAR,
                limits: None,
            },
            899000,
        )?;
        start.validate()?;
        let mut last = 0;
        for observation in &scenario.observations {
            if observation.at_ms < last
                || observation.valid_until_ms <= observation.at_ms
                || !scenario
                    .markets
                    .iter()
                    .any(|m| m.source_market_id == observation.source_market_id)
            {
                return Err(Failure::new("range"));
            }
            charge(
                1,
                Decimal::parse(&observation.yes_ask).map_err(|_| Failure::new("range"))?,
            )?;
            charge(
                1,
                Decimal::parse(&observation.no_ask).map_err(|_| Failure::new("range"))?,
            )?;
            observation
                .available_millionths
                .parse::<i64>()
                .ok()
                .filter(|n| *n >= 0)
                .ok_or_else(|| Failure::new("range"))?;
            last = observation.at_ms;
        }
        Ok(scenario)
    }
    pub fn start(
        &self,
        uuid: String,
        version: i64,
        settings: Settings,
        go_utc_ms: i64,
    ) -> Result<Start, Failure> {
        let start = Start {
            start_uuid: uuid,
            strategy_version_id: version,
            auto_transition: false,
            settings,
            scenario_revision: self.revision.clone(),
            markets: self
                .markets
                .iter()
                .map(|m| strategy::MarketDescriptor {
                    series_id: m.series_id.clone(),
                    market_id: m.source_market_id.clone(),
                    contract_id: m.source_contract_id.clone(),
                    open_ms: m.open_ms,
                    close_ms: m.close_ms,
                })
                .collect(),
            settlement_manifest: self.settlements.clone(),
            go_utc_ms,
            continues: None,
        };
        start.validate()?;
        Ok(start)
    }
}

#[derive(Clone, Debug)]
pub enum Request {
    Start {
        start_uuid: String,
        version_id: i64,
        settings: Settings,
        auto_transition: bool,
        /// Observed Kalshi market data at real time; otherwise the labeled built-in example.
        observed: bool,
        /// The stopped run this one continues, as `Start::continues`.
        continues: Option<i64>,
    },
    Pause {
        run_id: i64,
    },
    Resume {
        run_id: i64,
        admitted_generation: Option<u64>,
    },
    StopAfterMarket {
        run_id: i64,
    },
    Snapshot {
        version_id: Option<i64>,
    },
    History {
        run_id: Option<i64>,
        before_paper_market_id: Option<i64>,
    },
    Market {
        run_id: i64,
        paper_market_id: i64,
    },
    Evidence {
        run_id: i64,
        paper_market_id: i64,
        before_evidence_id: Option<i64>,
    },
    CheckSettlement {
        run_id: i64,
    },
}
impl Request {
    pub fn is_read(&self) -> bool {
        matches!(
            self,
            Self::Snapshot { .. }
                | Self::History { .. }
                | Self::Market { .. }
                | Self::Evidence { .. }
        )
    }
}
pub fn decode_request(value: &serde_json::Value) -> Result<Request, Failure> {
    let invalid = || Failure::new("invalid_request");
    let object = value.as_object().ok_or_else(invalid)?;
    let operation = object
        .get("operation")
        .and_then(|v| v.as_str())
        .ok_or_else(invalid)?;
    let allowed: &[&str] = match operation {
        "start" => &[
            "operation",
            "start_uuid",
            "version_id",
            "settings",
            "auto_transition",
            "origin",
            "continues_run_id",
        ],
        "pause" | "resume" | "stop_after_market" | "check_settlement" => &["operation", "run_id"],
        "snapshot" => &["operation", "version_id"],
        "history" => &["operation", "run_id", "before_paper_market_id"],
        "market" => &["operation", "run_id", "paper_market_id"],
        "evidence" => &[
            "operation",
            "run_id",
            "paper_market_id",
            "before_evidence_id",
        ],
        _ => return Err(invalid()),
    };
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid());
    }
    let text = |key: &str| -> Result<&str, Failure> {
        let text = object
            .get(key)
            .and_then(|v| v.as_str())
            .ok_or_else(invalid)?;
        if text.len() > 128 {
            return Err(Failure::new("resource_limit"));
        }
        Ok(text)
    };
    let id = |key: &str| -> Result<i64, Failure> { positive_id(text(key)?) };
    let optional = |key: &str| -> Result<Option<i64>, Failure> {
        if object.contains_key(key) {
            id(key).map(Some)
        } else {
            Ok(None)
        }
    };
    Ok(match operation {
        "start" => {
            let start_uuid = text("start_uuid")?;
            if !valid_uuid(start_uuid) {
                return Err(invalid());
            }
            let settings = object
                .get("settings")
                .and_then(|v| v.as_object())
                .ok_or_else(invalid)?;
            if settings.len() != 7
                || settings.keys().any(|k| {
                    ![
                        "quantity",
                        "minimum_price",
                        "maximum_price",
                        "starting_balance",
                        "maximum_loss",
                        "profit_target",
                        "resume_next_day",
                    ]
                    .contains(&k.as_str())
                })
            {
                return Err(invalid());
            }
            let field = |key| {
                settings
                    .get(key)
                    .and_then(|v| v.as_str())
                    .filter(|s| s.len() <= 32)
                    .ok_or_else(invalid)
            };
            let settings = Settings {
                quantity: u64::try_from(positive_id(field("quantity")?)?).map_err(|_| invalid())?,
                minimum_price: Decimal::parse(field("minimum_price")?)
                    .map_err(|_| Failure::new("range"))?,
                maximum_price: Decimal::parse(field("maximum_price")?)
                    .map_err(|_| Failure::new("range"))?,
                starting_balance: parse_dollars(field("starting_balance")?)?,
                limits: Some(DailyLimits {
                    maximum_loss: parse_dollars(field("maximum_loss")?)?,
                    profit_target: match settings.get("profit_target") {
                        Some(serde_json::Value::Null) => None,
                        _ => Some(parse_dollars(field("profit_target")?)?),
                    },
                    resume_next_day: settings
                        .get("resume_next_day")
                        .and_then(serde_json::Value::as_bool)
                        .ok_or_else(invalid)?,
                }),
            };
            settings.validate()?;
            Request::Start {
                start_uuid: start_uuid.into(),
                version_id: id("version_id")?,
                settings,
                auto_transition: match object.get("auto_transition") {
                    Some(value) => value.as_bool().ok_or_else(invalid)?,
                    None => false,
                },
                observed: match object.get("origin").map(|v| v.as_str()) {
                    None | Some(Some("example")) => false,
                    Some(Some("observed")) => true,
                    _ => return Err(invalid()),
                },
                continues: optional("continues_run_id")?,
            }
        }
        "pause" => Request::Pause {
            run_id: id("run_id")?,
        },
        "resume" => Request::Resume {
            run_id: id("run_id")?,
            admitted_generation: None,
        },
        "stop_after_market" => Request::StopAfterMarket {
            run_id: id("run_id")?,
        },
        "check_settlement" => Request::CheckSettlement {
            run_id: id("run_id")?,
        },
        "snapshot" => Request::Snapshot {
            version_id: optional("version_id")?,
        },
        "history" => Request::History {
            run_id: optional("run_id")?,
            before_paper_market_id: optional("before_paper_market_id")?,
        },
        "market" => Request::Market {
            run_id: id("run_id")?,
            paper_market_id: id("paper_market_id")?,
        },
        "evidence" => Request::Evidence {
            run_id: id("run_id")?,
            paper_market_id: id("paper_market_id")?,
            before_evidence_id: optional("before_evidence_id")?,
        },
        _ => unreachable!(),
    })
}
pub fn positive_id(text: &str) -> Result<i64, Failure> {
    if text.is_empty()
        || text.len() > 19
        || text.starts_with('0')
        || !text.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Failure::new("invalid_request"));
    }
    text.parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| Failure::new("range"))
}
pub fn parse_dollars(text: &str) -> Result<i64, Failure> {
    let mut parts = text.split('.');
    let whole = parts.next().unwrap_or("");
    let fraction = parts.next();
    if parts.next().is_some()
        || whole.is_empty()
        || whole.len() > 7
        || whole.len() > 1 && whole.starts_with('0')
        || !whole.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(Failure::new("range"));
    }
    let fraction = fraction.unwrap_or("");
    if fraction.len() > 8 || text.ends_with('.') || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Failure::new("range"));
    }
    let whole = whole.parse::<i64>().map_err(|_| Failure::new("range"))?;
    let tail = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<i64>().map_err(|_| Failure::new("range"))?
            * 10_i64.pow(8 - fraction.len() as u32)
    };
    whole
        .checked_mul(DOLLAR)
        .and_then(|n| n.checked_add(tail))
        .ok_or_else(|| Failure::new("range"))
}
fn valid_uuid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                b == b'-'
            } else {
                b.is_ascii_digit() || (b'a'..=b'f').contains(&b)
            }
        })
}

pub fn bounded_response(value: &impl Serialize, limit: usize) -> Result<(), Failure> {
    struct Counter {
        bytes: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.bytes = self
                .bytes
                .checked_add(bytes.len())
                .filter(|n| *n <= self.limit)
                .ok_or_else(|| std::io::Error::other("response bound"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter { bytes: 0, limit }, value)
        .map_err(|_| Failure::new("resource_limit"))
}

pub(crate) fn contract_cents(units: i64) -> String {
    let fraction = format!("{:06}", units % 1_000_000);
    let fraction = fraction.trim_end_matches('0');
    format!(
        "{}{}{}",
        units / 1_000_000,
        if fraction.is_empty() { "" } else { "." },
        fraction
    )
}
