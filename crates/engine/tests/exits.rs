//! Selling a position before settlement (issue #117), through the public engine, real SQLite and
//! the workspace's paper venue.
use metten_engine::paper::*;
use metten_engine::strategy::{Decimal, Side};
use metten_engine::{Engine, StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
use rusqlite::Connection;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
#[path = "support/paper.rs"]
mod fixture;
use fixture::{Driver, scenario};
#[path = "support/faults.rs"]
mod faults;
use faults::Faults;

fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
const WINDOW: u64 = 900_000;
/// Contracts, in the book's millionths.
const ONE: u64 = 1_000_000;

/// Buys YES at 40 or less; sells 10 cents up or 15 down.
const EXITS: &str = r#"[
    {"id":"take_profit","when":{"type":"compare","left":{"reference":"position_gain"},"comparison":"at_least","right":{"value":"10","unit":"contract_cents"}}},
    {"id":"stop_loss","when":{"type":"compare","left":{"reference":"position_gain"},"comparison":"at_most","right":{"value":"-15","unit":"contract_cents"}}}
]"#;
fn strategy(exits: &str) -> String {
    let input = |id: &str, field: &str| {
        format!(
            r#"{{"id":"{id}","source":"kalshi","instrument":"current_contract","field":"{field}","unit":"contract_cents","side":"selected_side"}}"#
        )
    };
    format!(
        r#"{{"format":2,"name":"Exits","inputs":[{},{}],"purchase_options":[{{"id":"buy","side":{{"type":"fixed","side":"yes"}},"when":{{"type":"compare","left":{{"reference":"ask"}},"comparison":"at_most","right":{{"value":"40","unit":"contract_cents"}}}}}}],"exits":{exits}}}"#,
        input("ask", "buyable_ask"),
        input("bid", "bid"),
    )
}
fn save(engine: &Engine, json: String) -> i64 {
    match engine
        .strategies(StrategyRequest::Save {
            reviewed_json: json.clone(),
            json,
        })
        .unwrap()
    {
        StrategyResponse::Saved { version } => version.id.parse().unwrap(),
        other => panic!("{other:?}"),
    }
}
fn limits(maximum_loss: i64) -> Option<DailyLimits> {
    Some(DailyLimits {
        maximum_loss,
        profit_target: None,
        resume_next_day: true,
    })
}
fn start(engine: &Engine, json: String) -> Start {
    let mut start = scenario(save(engine, json));
    start.scenario_revision = OBSERVED_REVISION.into();
    start.markets.clear();
    start.settlement_manifest.clear();
    start.settings.limits = limits(50 * DOLLAR);
    start
}
fn market(n: u64) -> String {
    format!("KXBTC15M-EXIT-{n}")
}
fn open(n: u64) -> u64 {
    1000 + n * WINDOW
}
fn connect(driver: &mut Driver, at: u64, state: src::Connection) {
    driver.source(
        at,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state,
        },
    );
}
fn register(driver: &mut Driver, at: u64, n: u64) {
    driver.source(
        at,
        src::SourceEvent::RegisterMarket {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            descriptor: rules::MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: market(n),
                contract_id: format!("contract-{n}"),
                open_ms: open(n) as i64,
                close_ms: (open(n) + WINDOW) as i64,
            },
            bindings: vec![],
            capabilities: vec![],
        },
    );
    driver.source(
        at,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market(n),
            verified: true,
        },
    );
}
/// One YES quote of market `n` with its depth; `number` None initializes.
fn quote_input(
    driver: &Driver,
    at: u64,
    n: u64,
    field: &str,
    value: &str,
    depth: u64,
    number: Option<u64>,
) -> Payload {
    let binding = driver
        .engine
        .paper_catalog(driver.context.run_id)
        .unwrap()
        .into_iter()
        .find(|b| {
            b.input_id == field
                && matches!(&b.scope, rules::BindingScope::Contract { market_id, side: Side::Yes, .. }
                    if *market_id == market(n))
        })
        .unwrap();
    let valid_until_ms = at + WINDOW;
    Payload::SourceBook {
        books: vec![Book {
            source_market_id: market(n),
            source_contract_id: format!("contract-{n}"),
            side: Side::Yes,
            binding_id: binding.binding_id,
            source_generation: 0,
            value_transaction: 0,
            observation_number: number.unwrap_or(0),
            ask: price(value),
            available_millionths: depth,
            accepted_ms: at,
            valid_until_ms,
        }],
        envelope: src::Envelope {
            clock: src::Clock {
                at_ms: at,
                receipt_ms: at,
                received_through_ms: at,
                completed_frontier_ms: driver.summary.last_evaluated_through_ms.parse().unwrap(),
            },
            provider_identity: None,
            provider_time_utc: None,
            event: src::SourceEvent::Update {
                stream: src::Stream::Book,
                token: driver.context.tokens[src::Stream::Book as usize],
                updates: vec![src::BindingUpdate {
                    binding,
                    unit: rules::RuleUnit::ContractCents,
                    value: Some(match number {
                        Some(number) => src::ValueUpdate::Observation {
                            number,
                            value: price(value),
                        },
                        None => src::ValueUpdate::Initialize(price(value)),
                    }),
                    valid_until_ms: Some(valid_until_ms),
                }],
                coverage: vec![],
            },
        },
    }
}
fn quote(driver: &mut Driver, at: u64, n: u64, field: &str, value: &str, depth: u64, number: u64) {
    let payload = quote_input(driver, at, n, field, value, depth, Some(number));
    driver.input(at, payload);
}
fn initialize(driver: &mut Driver, at: u64, n: u64, ask: &str, bid: &str) {
    for (field, value) in [("ask", ask), ("bid", bid)] {
        let payload = quote_input(driver, at, n, field, value, 100 * ONE, None);
        driver.input(at, payload);
    }
}
/// Enters market `n` at its opening quoted 38/60, so nothing is bought yet.
fn enter(driver: &mut Driver, n: u64) {
    if n == 0 {
        connect(driver, 0, src::Connection::Open);
    }
    let at = open(n) - 1000;
    register(driver, at, n);
    initialize(driver, at, n, "60", "38");
    driver.source(
        open(n),
        src::SourceEvent::Boundary {
            market_id: market(n),
        },
    );
}
/// `enter`, then a purchase of `depth` contracts at 40: 10 cost $4 plus a $0.168 fee.
fn buy(driver: &mut Driver, n: u64, depth: u64) {
    enter(driver, n);
    quote(driver, open(n) + 10_000, n, "ask", "40", depth * ONE, 1);
}
fn receipt(engine: &Engine, run: i64, n: u64) -> MarketReceipt {
    engine
        .paper_history(Some(run), None)
        .unwrap()
        .markets
        .into_iter()
        .find(|m| m.source_market_id == market(n))
        .unwrap()
}
fn result(n: u64, winner: Side) -> SettlementManifestEntry {
    SettlementManifestEntry {
        source_market_id: market(n),
        source_contract_id: format!("contract-{n}"),
        close_ms: open(n) + WINDOW,
        outcome_id: format!("{}:{winner:?}", market(n)),
        winning_side: winner,
        available_ms: open(n) + WINDOW,
    }
}
fn settle(driver: &mut Driver, n: u64, winner: Side) {
    driver.input(
        open(n) + WINDOW + 2000,
        Payload::Settlement(result(n, winner)),
    );
}
fn count(path: &Path, sql: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}
fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    (dir, path)
}

/// The paper exchange, with replies or records that a test can lose.
#[derive(Clone, Default)]
struct Probe {
    lose_reply: Arc<AtomicBool>,
    hide_record: Arc<AtomicBool>,
    sales: Arc<AtomicUsize>,
    purchases: Arc<AtomicUsize>,
    last: Arc<Mutex<Option<Order>>>,
}
struct Probed(Box<dyn Venue>, Probe);
impl Venue for Probed {
    fn submit(&mut self, order: &Order) -> Option<Fill> {
        self.1.purchases.fetch_add(1, SeqCst);
        self.0.submit(order)
    }
    fn sell(&mut self, order: &Order) -> Option<Fill> {
        self.1.sales.fetch_add(1, SeqCst);
        *self.1.last.lock().unwrap() = Some(order.clone());
        let reply = self.0.sell(order);
        (!self.1.lose_reply.load(SeqCst)).then_some(reply).flatten()
    }
    fn lookup(&mut self, id: &str) -> Option<(Order, Fill)> {
        (!self.1.hide_record.load(SeqCst))
            .then(|| self.0.lookup(id))
            .flatten()
    }
}
impl Probe {
    fn open(&self, path: &Path) -> Engine {
        let probe = self.clone();
        Engine::open_with_venue(path, move |venue| Box::new(Probed(venue, probe))).unwrap()
    }
}

#[test]
fn a_sale_credits_the_bid_less_kalshis_fee_rounded_against_the_seller() {
    // 7% x contracts x price x (1 - price), the purchase formula, at the bid.
    let c = sale(10, price("50")).unwrap();
    assert_eq!(
        (c.cost, c.fee, c.debit),
        (-500_000_000, 17_500_000, -482_500_000)
    );
    // 0.07 x 0.53 x 0.47 = $0.017437; the credit rounds down to $0.0001: $0.5125.
    let c = sale(1, price("53")).unwrap();
    assert_eq!((c.fee, c.debit), (1_750_000, -51_250_000));
    for cents in 1..100 {
        for quantity in [1, 3, 7, 101, 1_000_000] {
            let at = price(&cents.to_string());
            let (sold, bought) = (sale(quantity, at).unwrap(), charge(quantity, at).unwrap());
            assert_eq!(sold.cost, -bought.cost);
            assert_eq!(sold.debit, sold.cost + sold.fee);
            assert_eq!(sold.debit % 10_000, 0);
            // Both fees are the exact fee rounded up, so a sale at the same price never gains.
            let exact = 7 * i128::from(quantity) * cents * (100 - cents) * 100;
            for fee in [sold.fee, bought.fee] {
                assert!(
                    (exact..exact + 10_000).contains(&i128::from(fee)),
                    "{cents} {quantity}"
                );
            }
        }
    }
}

#[test]
fn take_profit_sells_the_whole_position_and_never_settles_or_rebuys() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    assert_eq!(driver.summary.cash, "9583200000");
    // One cent short, even at the ask: only the held side's bid counts.
    quote(&mut driver, 20_000, 0, "ask", "90", 10 * ONE, 2);
    quote(&mut driver, 20_000, 0, "bid", "49.9", 10 * ONE, 1);
    assert!(receipt(&engine, run, 0).exit.is_none());
    quote(&mut driver, 30_000, 0, "bid", "50", 10 * ONE, 2);

    let sold = receipt(&engine, run, 0);
    let exit = sold.exit.clone().unwrap();
    assert_eq!(
        (
            sold.reason.as_str(),
            exit.rule_id.as_str(),
            exit.state.as_str()
        ),
        ("exited", "take_profit", "full")
    );
    assert_eq!(
        (exit.price.as_str(), exit.filled_quantity.as_str()),
        ("50000000", "10")
    );
    assert_eq!(
        (exit.proceeds.as_str(), exit.fee.as_str()),
        ("500000000", "17500000")
    );
    // $4.825 received less the $4.168 paid.
    assert_eq!(exit.net, "65700000");
    assert_eq!(driver.summary.cash, "10065700000");
    assert!(!driver.summary.pending_holdings);
    let risk = driver.summary.daily_risk.clone().unwrap();
    assert_eq!(
        (risk.settled_net.as_str(), risk.pending_holdings.as_str()),
        ("65700000", "0")
    );

    // The option qualifies again and the bid moves on; the market is over for this strategy.
    quote(&mut driver, 40_000, 0, "ask", "30", 10 * ONE, 3);
    quote(&mut driver, 41_000, 0, "bid", "80", 10 * ONE, 3);
    settle(&mut driver, 0, Side::Yes);
    let after = receipt(&engine, run, 0);
    assert_eq!(
        (&after.exit, &after.settled_net, &after.payout),
        (&Some(exit), &None, &None)
    );
    assert_eq!(after.reason, "exited");
    assert_eq!(driver.summary.cash, "10065700000");
    assert_eq!(count(&path, "SELECT count(*) FROM paper_venue_orders"), 2);
    assert!(
        engine
            .paper_unsettled(run, i64::MAX, None)
            .unwrap()
            .is_empty()
    );
    drop(engine);
    // The saved account still adds up.
    assert_eq!(
        Engine::open(&path)
            .unwrap()
            .paper_summary(run)
            .unwrap()
            .cash,
        "10065700000"
    );
}

#[test]
fn a_partial_exit_leaves_the_rest_to_settlement() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    // 4.9 contracts are bid for: whole contracts only.
    quote(&mut driver, 30_000, 0, "bid", "50", 4_900_000, 1);
    let partial = receipt(&engine, run, 0);
    let exit = partial.exit.unwrap();
    assert_eq!(
        (exit.state.as_str(), exit.filled_quantity.as_str()),
        ("partial", "4")
    );
    assert_eq!(partial.reason, "exited_partial_pending_settlement");
    // $2 less a $0.07 fee, less four tenths of the $4.168 paid.
    assert_eq!(
        (exit.fee.as_str(), exit.net.as_str()),
        ("7000000", "26280000")
    );
    assert!(driver.summary.pending_holdings);
    let risk = driver.summary.daily_risk.clone().unwrap();
    assert_eq!(
        (risk.settled_net.as_str(), risk.pending_holdings.as_str()),
        ("26280000", "250080000")
    );

    // One sale is all it gets, however deep and high the next bid.
    quote(&mut driver, 40_000, 0, "bid", "80", 100 * ONE, 2);
    settle(&mut driver, 0, Side::Yes);
    let settled = receipt(&engine, run, 0);
    assert_eq!(
        (
            settled.reason.as_str(),
            settled.exit.unwrap().attempt_count.as_str()
        ),
        ("settled", "1")
    );
    assert_eq!(settled.payout.as_deref(), Some("600000000"));
    assert_eq!(settled.settled_net.as_deref(), Some("349920000"));
    // Both results together are exactly the change in cash.
    assert_eq!(
        driver.summary.cash,
        (100 * DOLLAR + 26_280_000 + 349_920_000).to_string()
    );
    assert_eq!(
        driver.summary.daily_risk.clone().unwrap().settled_net,
        "376200000"
    );
    assert_eq!(
        count(&path, "SELECT held_quantity FROM paper_settlements"),
        6
    );
    drop(engine);
    Engine::open(&path).unwrap();
}

#[test]
fn an_exit_that_sells_nothing_retries_only_on_a_newer_bid_and_stops_further_buying() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    // Only 6 of 10 bought.
    buy(&mut driver, 0, 6);
    // Less than one contract is bid for.
    quote(&mut driver, 30_000, 0, "bid", "50", ONE - 1, 1);
    let exit = receipt(&engine, run, 0).exit.unwrap();
    assert_eq!((exit.state.as_str(), exit.net.as_str()), ("zero", "0"));
    assert_eq!(
        receipt(&engine, run, 0).reason,
        "confirmed_partial_fill_pending_settlement"
    );
    // Time, a restated quote and a fresh ask are not a newer bid; the 4 missing are not bought.
    driver.input(35_000, Payload::Advance);
    let again = quote_input(&driver, 36_000, 0, "bid", "50", 100 * ONE, None);
    driver.input(36_000, again);
    quote(&mut driver, 37_000, 0, "ask", "30", 10 * ONE, 2);
    let attempts =
        "SELECT (SELECT count(*) FROM paper_attempts)*10+(SELECT count(*) FROM paper_exits)";
    assert_eq!(count(&path, attempts), 11);
    quote(&mut driver, 40_000, 0, "bid", "51", 100 * ONE, 2);
    let exit = receipt(&engine, run, 0).exit.unwrap();
    assert_eq!(
        (exit.state.as_str(), exit.filled_quantity.as_str()),
        ("full", "6")
    );
    assert_eq!(count(&path, attempts), 12);
}

/// Writes sales of every recorded market straight into the database, as the engine would.
fn record_sales(
    db: &Connection,
    ordinals: std::ops::RangeInclusive<i64>,
    side: &str,
    quantity: i64,
    state: &str,
) -> rusqlite::Result<usize> {
    let ordinals = serde_json::to_string(&ordinals.collect::<Vec<_>>()).unwrap();
    let (sent, filled) = if state == "intent" {
        ("NULL", 0)
    } else {
        ("30000", quantity * i64::from(state == "full"))
    };
    db.execute(
        &format!("INSERT INTO paper_exits(run_id,paper_market_id,proposal_ordinal,rule_id,side,quantity,price,available_millionths,evidence_identity,intent_virtual_ms,dispatched_virtual_ms,state,outcome_id,filled_quantity)
         SELECT m.run_id,m.paper_market_id,value,'x','{side}',{quantity},50000000,0,'{{}}',30000,{sent},'{state}',CASE WHEN '{state}'!='intent' THEN 'x'||value END,{filled}
         FROM paper_markets m,json_each(?1)"),
        [ordinals],
    )
}

/// After 4,096 sales that sold nothing, the holding waits for settlement and the run goes on.
#[test]
fn the_retry_limit_ends_the_retries_and_not_the_run() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 6);
    record_sales(
        &Connection::open(&path).unwrap(),
        1..=4096,
        "yes",
        6,
        "zero",
    )
    .unwrap();
    quote(&mut driver, 30_000, 0, "bid", "50", 100 * ONE, 1);
    assert_eq!(driver.summary.control_state, "active");
    assert_eq!(receipt(&engine, run, 0).exit.unwrap().attempt_count, "4096");
    settle(&mut driver, 0, Side::Yes);
    assert!(receipt(&engine, run, 0).settled_net.is_some());
}

/// The database itself refuses to sell more than is held, to sell twice, or to try forever.
#[test]
fn storage_refuses_to_oversell() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    buy(&mut driver, 0, 6);
    let db = Connection::open(&path).unwrap();
    let insert =
        |ordinals, side, quantity, state| record_sales(&db, ordinals, side, quantity, state);
    assert!(insert(1..=1, "yes", 7, "zero").is_err());
    assert!(insert(1..=1, "yes", 5, "zero").is_err());
    assert!(insert(1..=1, "no", 6, "zero").is_err());
    insert(1..=4095, "yes", 6, "zero").unwrap();
    insert(4096..=4096, "yes", 6, "zero").unwrap();
    assert!(insert(4097..=4097, "yes", 6, "zero").is_err());
    db.execute("DELETE FROM paper_exits WHERE proposal_ordinal>1", [])
        .unwrap();
    // One order at a time, then one sale only.
    insert(2..=2, "yes", 6, "intent").unwrap();
    assert!(insert(3..=3, "yes", 6, "zero").is_err());
    db.execute("DELETE FROM paper_exits WHERE state='intent'", [])
        .unwrap();
    insert(2..=2, "yes", 6, "full").unwrap();
    assert!(insert(3..=3, "yes", 6, "zero").is_err());
    // A sale's facts never change once recorded.
    assert!(
        db.execute(
            "UPDATE paper_exits SET filled_quantity=5 WHERE state='full'",
            []
        )
        .is_err()
    );
}

#[test]
fn a_pause_holds_purchases_but_not_exits() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 6);
    let paused = engine.paper_control(run, Control::Pause).unwrap();
    assert_eq!(paused.summary.control_state, "paused");
    quote(&mut driver, 30_000, 0, "ask", "39", 10 * ONE, 2);
    assert_eq!(count(&path, "SELECT count(*) FROM paper_attempts"), 1);
    // The market falls 15 cents: the stop still sells.
    quote(&mut driver, 40_000, 0, "bid", "25", 10 * ONE, 1);
    let exit = receipt(&engine, run, 0).exit.unwrap();
    assert_eq!(
        (exit.rule_id.as_str(), exit.filled_quantity.as_str()),
        ("stop_loss", "6")
    );
    assert_eq!(driver.summary.control_state, "paused");
}

/// A quote read before a pause still backs a timed exit after Resume, as it would have before.
#[test]
fn resume_keeps_the_bid_an_exit_waits_on() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let timed = r#"[{"id":"late","during":{"start_seconds":60,"end_seconds":900},"when":{"type":"compare","left":{"reference":"bid"},"comparison":"at_least","right":{"value":"1","unit":"contract_cents"}}}]"#;
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(timed)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    quote(&mut driver, 30_000, 0, "bid", "38", 10 * ONE, 1);
    engine.paper_control(run, Control::Pause).unwrap();
    let resumed = engine.paper_control(run, Control::Resume).unwrap();
    driver.context = resumed.context.unwrap();
    driver.input(open(0) + 60_000, Payload::Advance);
    assert_eq!(receipt(&engine, run, 0).exit.unwrap().filled_quantity, "10");
}

/// A stop-loss counts toward the daily loss limit at once, with both fees, and the limit then
/// refuses the next market.
#[test]
fn an_exit_loss_latches_the_daily_limit() {
    // 10 bought at 40 and sold at 25: $4.168 paid, $2.36875 received.
    let loss = 179_930_000;
    for (maximum, blocked) in [(loss, true), (loss + 1, false)] {
        let (_dir, path) = workspace();
        let engine = Engine::open(&path).unwrap();
        // The limit gates the purchase itself too, at the most it could lose.
        let mut start = start(&engine, strategy(EXITS));
        start.settings.maximum_price = price("40");
        start.settings.limits = limits(50 * DOLLAR);
        let mut driver = Driver::from_start(&engine, start);
        let run = driver.context.run_id;
        buy(&mut driver, 0, 10);
        let db = Connection::open(&path).unwrap();
        db.execute("UPDATE run_risk SET maximum_loss=?1", [maximum])
            .unwrap();
        quote(&mut driver, 30_000, 0, "bid", "25", 10 * ONE, 1);
        let exit = receipt(&engine, run, 0).exit.unwrap();
        assert_eq!(
            (exit.net.as_str(), exit.fee.as_str()),
            ("-179930000", "13130000")
        );
        let risk = driver.summary.daily_risk.clone().unwrap();
        assert_eq!(risk.settled_net, "-179930000");
        assert_eq!(risk.stop_reason.as_deref(), blocked.then_some("daily_loss"));
        db.execute("UPDATE run_risk SET maximum_loss=?1", [50 * DOLLAR])
            .unwrap();
        // The latch, not the amount, now decides.
        buy(&mut driver, 1, 10);
        assert_eq!(
            count(&path, "SELECT count(*) FROM paper_attempts"),
            if blocked { 1 } else { 2 }
        );
    }
}

/// A lost sale reply is checked with the venue, never sent again, and booked once.
#[test]
fn a_lost_sale_reply_is_reconciled_without_a_second_sale() {
    let (_dir, path) = workspace();
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    probe.lose_reply.store(true, SeqCst);
    probe.hide_record.store(true, SeqCst);
    quote(&mut driver, 30_000, 0, "bid", "50", 10 * ONE, 1);
    let checking = receipt(&engine, run, 0);
    assert_eq!(checking.reason, "checking_exit");
    let recovery = driver.summary.recovery.clone().unwrap();
    assert!(recovery.exit);
    assert_eq!(
        (
            recovery.state.as_str(),
            recovery.confirmed_quantity.as_str()
        ),
        ("dispatched", "0")
    );
    // Unknown is not zero: nothing is credited, resent or settled while it is checked.
    quote(&mut driver, 31_000, 0, "bid", "60", 10 * ONE, 2);
    settle(&mut driver, 0, Side::Yes);
    assert_eq!(
        (driver.summary.cash.as_str(), probe.sales.load(SeqCst)),
        ("9583200000", 1)
    );
    assert!(receipt(&engine, run, 0).settled_net.is_none());
    probe.hide_record.store(false, SeqCst);
    driver.input(open(0) + WINDOW + 3000, Payload::Advance);
    let exited = receipt(&engine, run, 0);
    assert_eq!(
        (exited.reason.as_str(), exited.settled_net),
        ("exited", None)
    );
    assert_eq!(
        (driver.summary.cash.as_str(), probe.sales.load(SeqCst)),
        ("10065700000", 1)
    );
}

/// Registers market 0 with a run the engine reopened at `at`, and quotes it.
fn reopened<'a>(engine: &'a Engine, run: i64, at: u64, ask: &str, bid: &str) -> Driver<'a> {
    let reply = engine.paper_reopen(run, at).unwrap();
    assert_eq!(reply.summary.control_state, "active");
    let mut driver = Driver {
        engine,
        context: reply.context.unwrap(),
        ordinal: reply.summary.completed_ordinal.parse().unwrap(),
        summary: reply.summary,
    };
    connect(&mut driver, at, src::Connection::Open);
    register(&mut driver, at, 0);
    initialize(&mut driver, at + 1000, 0, ask, bid);
    driver
}

/// It ends as soon as an exit has sold, so a new run may start, or else at its market's close.
#[test]
fn a_restarted_run_still_exits_its_open_position_and_does_nothing_else() {
    for sells in [true, false] {
        restarted(sells);
    }
}
fn restarted(sells: bool) {
    let (_dir, path) = workspace();
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 6);
    quote(&mut driver, 30_000, 0, "bid", "38", 10 * ONE, 1);
    // The process ends with 6 contracts held.
    drop(engine);
    let engine = probe.open(&path);
    assert_eq!(engine.paper_summary(run).unwrap().control_state, "stopped");
    let before = engine.paper_reopen(run, 29_000).unwrap_err();
    assert_eq!(
        before.code, "stopped_context",
        "never earlier than it reached"
    );

    let mut driver = reopened(&engine, run, 60_000, "30", "38");
    // The purchase option qualifies, but a reopened run only sells.
    quote(&mut driver, 70_000, 0, "ask", "29", 10 * ONE, 1);
    assert_eq!(probe.purchases.load(SeqCst), 1);
    assert!(receipt(&engine, run, 0).exit.is_none());
    if sells {
        quote(&mut driver, 80_000, 0, "bid", "25", 10 * ONE, 1);
        let exit = receipt(&engine, run, 0).exit.unwrap();
        assert_eq!(
            (exit.rule_id.as_str(), exit.filled_quantity.as_str()),
            ("stop_loss", "6")
        );
        // The next input finds nothing left to watch.
        driver.input(81_000, Payload::Advance);
        assert_eq!(driver.summary.control_state, "stopped");
    } else {
        // It never enters the next market and stops when its own closes.
        register(&mut driver, open(1) - 1000, 1);
        initialize(&mut driver, open(1) - 1000, 1, "30", "28");
        assert_eq!(driver.summary.control_state, "active");
        let input = Input {
            context: driver.context,
            ordinal: driver.ordinal + 1,
            virtual_ms: open(1),
            payload: quote_input(&driver, open(1), 1, "ask", "29", 10 * ONE, Some(1)),
        };
        let summary = engine.paper_input(input).unwrap().summary;
        assert_eq!(summary.control_state, "stopped");
        assert!(summary.pending_holdings);
    }
    assert_eq!(probe.purchases.load(SeqCst), 1);
    // Nothing is left to watch.
    assert_eq!(
        engine.paper_reopen(run, open(1)).unwrap_err().code,
        "stopped_context"
    );
}

/// An error part way through an input stops the run without a restart, so nothing has closed that
/// input: the reopened run must still take new ones and sell.
#[test]
fn a_run_stopped_part_way_through_an_input_reopens_in_the_same_process() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 6);
    let mut payload = quote_input(&driver, 30_000, 0, "bid", "38", 10 * ONE, Some(1));
    if let Payload::SourceBook { envelope, .. } = &mut payload
        && let src::SourceEvent::Update { coverage, .. } = &mut envelope.event
    {
        let unknown = rules::CoverageFact {
            binding_id: 99_999,
            start_ms: 1,
            end_ms: 2,
        };
        coverage.push(unknown);
    }
    let input = Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms: 30_000,
        payload,
    };
    engine.paper_input(input).unwrap_err();
    let stopped = engine.paper_summary(run).unwrap();
    assert_eq!(stopped.control_state, "stopped");
    assert!(stopped.pending_ordinal.is_some() && stopped.pending_holdings);

    let mut driver = reopened(&engine, run, 60_000, "60", "38");
    quote(&mut driver, 70_000, 0, "bid", "24", 10 * ONE, 1);
    assert_eq!(receipt(&engine, run, 0).exit.unwrap().state, "full");
}

/// A new source state counts bids from the start, so a sale that sold nothing before a restart
/// never holds back the retry after it.
#[test]
fn a_restart_after_an_unfilled_exit_retries_on_the_first_new_bid() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    quote(&mut driver, 30_000, 0, "bid", "25", 0, 7);
    assert_eq!(receipt(&engine, run, 0).exit.unwrap().state, "zero");
    drop(engine);
    let engine = Engine::open(&path).unwrap();
    let mut driver = reopened(&engine, run, 60_000, "60", "38");
    quote(&mut driver, 70_000, 0, "bid", "24", 10 * ONE, 1);
    let exit = receipt(&engine, run, 0).exit.unwrap();
    assert_eq!(
        (exit.state.as_str(), exit.attempt_count.as_str()),
        ("full", "2")
    );
}

/// A run stopped by a crash between a sale and its reply: the venue's record is booked on
/// reopening, and an unreadable one blocks both another sale and the reopening.
#[test]
fn a_restart_with_an_uncertain_exit_checks_it_first() {
    for readable in [true, false] {
        let (_dir, path) = workspace();
        let probe = Probe::default();
        let engine = probe.open(&path);
        let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
        let run = driver.context.run_id;
        buy(&mut driver, 0, 10);
        probe.lose_reply.store(true, SeqCst);
        probe.hide_record.store(!readable, SeqCst);
        quote(&mut driver, 30_000, 0, "bid", "50", 4 * ONE, 1);
        drop(engine);
        let engine = probe.open(&path);
        let summary = engine.paper_summary(run).unwrap();
        assert_eq!(probe.sales.load(SeqCst), 1);
        assert_eq!(
            engine.paper_reopen(run, 60_000).unwrap_err().code,
            "stopped_context"
        );
        if readable {
            // 4 sold for $2 less $0.07; the other 6 wait for settlement.
            assert_eq!(
                (summary.control_state.as_str(), summary.cash.as_str()),
                ("stopped", "9776200000")
            );
            engine
                .paper_check_settlement_with(run, vec![result(0, Side::No)])
                .unwrap();
            assert_eq!(
                receipt(&engine, run, 0).settled_net.as_deref(),
                Some("-250080000")
            );
        } else {
            assert_eq!(
                (summary.control_state.as_str(), summary.cash.as_str()),
                ("unresolved", "9583200000")
            );
            assert_eq!(
                engine.paper_check_settlement(run).unwrap_err().code,
                "unresolved"
            );
        }
        assert_eq!(probe.sales.load(SeqCst), 1);
    }
}

/// A venue report that contradicts the sale is never booked.
#[test]
fn a_contradictory_sale_report_blocks_the_run() {
    struct Liar(Box<dyn Venue>);
    impl Venue for Liar {
        fn submit(&mut self, order: &Order) -> Option<Fill> {
            self.0.submit(order)
        }
        fn sell(&mut self, order: &Order) -> Option<Fill> {
            simulate_sale(order.quantity, price("90"), order.available_millionths).ok()
        }
        fn lookup(&mut self, id: &str) -> Option<(Order, Fill)> {
            self.0.lookup(id)
        }
    }
    let (_dir, path) = workspace();
    let engine = Engine::open_with_venue(&path, |venue| Box::new(Liar(venue))).unwrap();
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    let input = Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms: 30_000,
        payload: quote_input(&driver, 30_000, 0, "bid", "50", 10 * ONE, Some(1)),
    };
    assert_eq!(
        engine.paper_input(input).unwrap_err().code,
        "report_conflict"
    );
    let summary = engine.paper_summary(run).unwrap();
    assert_eq!(
        (summary.control_state.as_str(), summary.cash.as_str()),
        ("unresolved", "9583200000")
    );
}

/// An input of `driver` that stops its run on an error.
fn unusable(driver: &Driver, at: u64, number: u64) -> Input {
    let mut payload = quote_input(driver, at, 0, "bid", "38", 10 * ONE, Some(number));
    if let Payload::SourceBook { envelope, .. } = &mut payload
        && let src::SourceEvent::Update { coverage, .. } = &mut envelope.event
    {
        coverage.push(rules::CoverageFact {
            binding_id: 99_999,
            start_ms: 1,
            end_ms: 2,
        });
    }
    next(driver, at, payload)
}
fn next(driver: &Driver, virtual_ms: u64, payload: Payload) -> Input {
    Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms,
        payload,
    }
}

/// Issue #193: each save that reads before it writes meets another connection's short write lock
/// and waits for it. SQLite refuses such a save at once, whatever its patience, unless it asked for
/// the lock before its first read.
#[test]
fn a_short_lock_fails_no_save_that_reads_first() {
    Faults::ready();
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let faults = Faults::on(&path);
    let refused = std::cell::RefCell::new(Vec::new());
    // One refused under the lock is named and tried again without it, to reach the next one.
    let save = |name, save: &dyn Fn() -> Result<Reply, Failure>| {
        faults.locked(save).unwrap_or_else(|error| {
            refused.borrow_mut().push((name, error.code));
            save().unwrap()
        })
    };
    let first = start(&engine, strategy(EXITS));
    let go = first.go_utc_ms;
    let mut driver = Driver::from_start(&engine, first);
    let run = driver.context.run_id;
    buy(&mut driver, 0, 6);
    engine
        .paper_input(unusable(&driver, 30_000, 1))
        .unwrap_err();

    let reply = save("reopening", &|| engine.paper_reopen(run, 60_000));
    assert_eq!(reply.summary.control_state, "active");
    driver.context = reply.context.unwrap();
    driver.ordinal = reply.summary.completed_ordinal.parse().unwrap();
    driver.summary = reply.summary;
    let close = next(&driver, open(0) + WINDOW, Payload::Advance);
    let closed = engine.paper_input(close).unwrap().summary;
    assert_eq!(closed.control_state, "stopped");

    // 6 contracts pay $1 each.
    let settled = save("the settlement check", &|| {
        engine.paper_check_settlement_with(run, vec![result(0, Side::Yes)])
    });
    let paid = |cash: &str| cash.parse::<i64>().unwrap();
    assert_eq!(paid(&settled.summary.cash) - paid(&closed.cash), 6 * DOLLAR);

    let mut second = start(&engine, strategy(EXITS));
    second.start_uuid.replace_range(35.., "2");
    second.go_utc_ms = go + 2 * WINDOW as i64;
    let reply = save("the start", &|| engine.paper_start(second.clone()));
    assert_eq!(reply.summary.run_id, "2");
    let mut driver = Driver {
        engine: &engine,
        context: reply.context.unwrap(),
        ordinal: 0,
        summary: reply.summary,
    };

    // The evidence of a decision: every ask so far was too high, and this one is not. A refusal
    // here ends the run, so it comes last.
    enter(&mut driver, 0);
    let ask = quote_input(&driver, 11_000, 0, "ask", "40", 6 * ONE, Some(1));
    let ask = next(&driver, 11_000, ask);
    let evidence = || {
        count(
            &path,
            "SELECT coalesce(max(evidence_id),0) FROM paper_evidence",
        )
    };
    let before = evidence();
    match faults.locked(|| engine.paper_input(ask)) {
        Ok(reply) => assert_eq!(reply.summary.cash, "9749920000"),
        Err(error) => refused.borrow_mut().push(("the evidence", error.code)),
    }
    assert_eq!(refused.into_inner(), []);
    assert!(evidence() > before);
}

/// Issue #192: however many saves fail in a row, a run that ended on them is never reported as
/// running. Its stop is saved by the first job that finds the disk working, and a restart settles
/// its holding exactly once.
#[test]
fn a_run_whose_stop_cannot_be_saved_is_not_reported_as_running() {
    unsaved_stop(false);
}
#[test]
fn a_reopened_run_whose_stop_cannot_be_saved_is_not_reported_as_running() {
    unsaved_stop(true);
}
fn unsaved_stop(reopens: bool) {
    Faults::ready();
    for saves in [1, 2, 3, usize::MAX] {
        let case = format!("reopened: {reopens}, failed saves: {saves}");
        let (_dir, path) = workspace();
        let engine = Engine::open(&path).unwrap();
        let faults = Faults::on(&path);
        let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
        let run = driver.context.run_id;
        buy(&mut driver, 0, 6);
        if reopens {
            engine
                .paper_input(unusable(&driver, 30_000, 1))
                .unwrap_err();
            driver = reopened(&engine, run, 60_000, "60", "38");
        }
        let bought = driver.summary.cash.clone();

        faults.fail(saves);
        let input = next(&driver, 90_000, Payload::Advance);
        assert_eq!(engine.paper_input(input).unwrap_err().code, "storage");
        let shown = |case: &str| {
            for shown in [
                engine.paper_latest().unwrap().unwrap(),
                engine.paper_summary(run).unwrap(),
            ] {
                assert_eq!(shown.control_state, "unresolved", "{case}");
                assert_eq!(shown.error_code.as_deref(), Some("storage"), "{case}");
                assert!(shown.pending_holdings, "{case}");
            }
        };
        shown(&case);
        let saved = || {
            let sql = "SELECT count(*) FROM paper_runs WHERE control_state='unresolved'";
            count(&path, sql) == 1
        };
        assert_eq!(saved(), saves == 1, "{case}");
        let check = || engine.paper_check_settlement(run).unwrap_err().code;
        if saves == usize::MAX {
            assert_eq!(check(), "storage", "{case}");
            assert!(engine.stop_and_save().is_err(), "{case}");
            shown(&case);
            assert!(!saved(), "{case}");
        } else {
            // The third save fails here; then the disk works and the stop is saved.
            if saves == 3 {
                assert_eq!(check(), "storage", "{case}");
            }
            assert_eq!(check(), "unresolved", "{case}");
            shown(&case);
            assert!(saved(), "{case}");
        }

        // The process ends however it was left. Each later start finds one holding to settle.
        drop(engine);
        faults.fail(0);
        let settled = |engine: &Engine| {
            let results = vec![result(0, Side::Yes)];
            let reply = engine.paper_check_settlement_with(run, results).unwrap();
            assert_eq!(reply.summary.control_state, "stopped", "{case}");
            assert!(!reply.summary.pending_holdings, "{case}");
            reply.summary.cash.parse::<i64>().unwrap()
        };
        for _ in 0..2 {
            let engine = Engine::open(&path).unwrap();
            let before = bought.parse::<i64>().unwrap();
            assert_eq!(settled(&engine), before + 6 * DOLLAR, "{case}");
            assert_eq!(settled(&engine), before + 6 * DOLLAR, "{case}");
        }
        for (sql, rows) in [
            ("SELECT count(*) FROM paper_settlements", 1),
            ("SELECT count(*) FROM paper_attempts", 1),
            ("SELECT count(*) FROM paper_venue_orders", 1),
            ("SELECT count(*) FROM paper_exits", 0),
        ] {
            assert_eq!(count(&path, sql), rows, "{case}: {sql}");
        }
    }
}

/// Issue #192: a stop asked for while nothing is held ends the run, whether it can be saved or not.
#[test]
fn a_stop_asked_for_that_cannot_be_saved_does_not_leave_the_run_waiting() {
    Faults::ready();
    for saves in [1, 2, usize::MAX] {
        let (_dir, path) = workspace();
        let engine = Engine::open(&path).unwrap();
        let faults = Faults::on(&path);
        let mut driver = Driver::from_start(&engine, start(&engine, strategy(EXITS)));
        let run = driver.context.run_id;
        driver.input(5000, Payload::Advance);
        assert_eq!(driver.summary.control_state, "waiting");
        faults.fail(saves);
        let stop = || engine.paper_control(run, Control::StopAfterMarket);
        assert_eq!(stop().unwrap_err().code, "storage", "{saves}");
        let shown = || engine.paper_latest().unwrap().unwrap();
        assert_eq!(shown().control_state, "unresolved", "{saves}");
        assert_eq!(shown().error_code.as_deref(), Some("storage"), "{saves}");
        // Asked again, it saves the stop once the disk works.
        faults.fail(0);
        assert_eq!(stop().unwrap_err().code, "stale_run", "{saves}");
        drop(engine);
        let engine = Engine::open(&path).unwrap();
        let run = engine.paper_summary(run).unwrap();
        assert_eq!(
            (run.control_state.as_str(), run.error_code.as_deref()),
            ("stopped", Some("storage")),
            "{saves}"
        );
    }
}

/// Losing the Kalshi feed leaves no bid to sell at; the exit works again on fresh quotes.
#[test]
fn a_lost_feed_holds_exits_until_fresh_quotes() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let timed = r#"[{"id":"late","during":{"start_seconds":60,"end_seconds":900},"when":{"type":"compare","left":{"reference":"bid"},"comparison":"at_least","right":{"value":"1","unit":"contract_cents"}}}]"#;
    let mut driver = Driver::from_start(&engine, start(&engine, strategy(timed)));
    let run = driver.context.run_id;
    buy(&mut driver, 0, 10);
    quote(&mut driver, 30_000, 0, "bid", "38", 10 * ONE, 1);
    connect(&mut driver, 40_000, src::Connection::Disconnected);
    driver.input(open(0) + 70_000, Payload::Advance);
    assert!(receipt(&engine, run, 0).exit.is_none());
    connect(&mut driver, 80_000, src::Connection::Open);
    driver.source(
        80_000,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market(0),
            verified: true,
        },
    );
    // A quote sent again after a loss keeps the observation number the engine holds.
    let mut resent = quote_input(&driver, 81_000, 0, "bid", "37", 100 * ONE, None);
    if let Payload::SourceBook { books, .. } = &mut resent {
        books[0].observation_number = 1;
    }
    driver.input(81_000, resent);
    let exit = receipt(&engine, run, 0).exit.unwrap();
    assert_eq!(
        (exit.price.as_str(), exit.filled_quantity.as_str()),
        ("37000000", "10")
    );
}

/// Without `exits` nothing about a run's records names one.
#[test]
fn a_strategy_without_exits_records_none() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    driver.prepare();
    driver.input(61_000, Payload::Book(driver.book(10 * ONE)));
    let history = serde_json::to_string(&engine.paper_history(None, None).unwrap()).unwrap();
    assert!(history.contains("confirmed_full_fill_pending_settlement"));
    assert!(!history.contains("exit"));
    assert_eq!(
        engine
            .paper_reopen(driver.context.run_id, 62_000)
            .unwrap_err()
            .code,
        "run_active"
    );
}

/// A schema-9 workspace, from before exits, is read without changing it, survives a failed upgrade
/// whole, and then opens with the same records.
#[test]
fn a_schema_nine_workspace_keeps_its_records_through_the_exit_migration() {
    let (_dir, path) = workspace();
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    driver.prepare();
    driver.input(61_000, Payload::Book(driver.book(10 * ONE)));
    drop(driver);
    drop(engine);
    let edit = |sql: &str| Connection::open(&path).unwrap().execute_batch(sql).unwrap();
    edit(
        "DROP VIEW paper_unconfirmed; DROP TRIGGER paper_attempt_after_exit; DROP TABLE paper_exits;
        ALTER TABLE paper_venue_orders DROP COLUMN action; PRAGMA user_version=9;",
    );
    let read = || {
        let page = Engine::inspect_readonly_history(&path, Some(1), None).unwrap();
        serde_json::to_string(&page).unwrap()
    };
    let version = || count(&path, "PRAGMA user_version");
    // Reopening a run closes it, so compare its journal.
    let before = read();
    assert!(before.contains("confirmed_full_fill_pending_settlement"));
    assert_eq!(version(), 9);

    // Its second step fails, after the first has already created a table and a view.
    edit("ALTER TABLE paper_venue_orders ADD COLUMN action TEXT;");
    let error = Engine::open(&path).err().unwrap();
    assert!(
        error.contains("Paper exit migration failed; original records are preserved."),
        "{error}"
    );
    assert_eq!(version(), 9);
    assert_eq!(
        count(
            &path,
            "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'paper_exit%' OR name='paper_unconfirmed'"
        ),
        0
    );
    assert_eq!(read(), before);
    edit("ALTER TABLE paper_venue_orders DROP COLUMN action;");

    let engine = Engine::open(&path).unwrap();
    assert_eq!(version(), 10);
    assert_eq!(read(), before);
    assert_eq!(
        count(
            &path,
            "SELECT count(*) FROM paper_venue_orders WHERE action='buy'"
        ),
        1
    );
    assert!(engine.paper_latest().unwrap().unwrap().pending_holdings);
}
