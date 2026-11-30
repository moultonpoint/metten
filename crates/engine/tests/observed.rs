//! Observed-data paper runs (issue #91): markets arrive as the source owner discovers them and
//! settle only from each market's final result, supplied after close.
use metten_engine::paper::*;
use metten_engine::strategy::Decimal;
use metten_engine::{Engine, StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
#[path = "support/paper.rs"]
mod fixture;
use fixture::{Driver, saved, scenario};

fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
const MINUTE: u64 = 60_000;
const WINDOW: u64 = 900_000;

fn observed(engine: &Engine) -> Start {
    let mut start = scenario(saved(engine));
    start.scenario_revision = OBSERVED_REVISION.into();
    start.markets.clear();
    start.settlement_manifest.clear();
    // Desktop Go always carries daily limits.
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 50 * DOLLAR,
        profit_target: None,
        resume_next_day: true,
    });
    start
}
fn market(n: u64) -> String {
    format!("KXBTC15M-OBS-{n}")
}
/// Market `n` opens at `n` windows after Go, plus one second.
fn open(n: u64) -> u64 {
    1000 + n * WINDOW
}
fn register(driver: &mut Driver, at: u64, n: u64) {
    driver.source(
        at,
        src::SourceEvent::RegisterMarket {
            token: driver.context.metadata_token,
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
            token: driver.context.metadata_token,
            market_id: market(n),
            verified: true,
        },
    );
}
/// The run's catalog as its latest reply published it.
fn binding(driver: &Driver, n: u64, side: rules::Side) -> rules::BindingDescriptor {
    driver
        .engine
        .paper_catalog(driver.context.run_id)
        .unwrap()
        .into_iter()
        .find(|b| {
            matches!(&b.scope, rules::BindingScope::Contract { market_id, side: s, .. }
                if *market_id == market(n) && *s == side)
        })
        .unwrap()
}
/// Both asks of market `n`; `number` None initializes.
fn asks(driver: &mut Driver, at: u64, n: u64, yes: &str, no: &str, number: Option<u64>) {
    let updates = [(rules::Side::Yes, yes), (rules::Side::No, no)]
        .map(|(side, value)| src::BindingUpdate {
            binding: binding(driver, n, side),
            unit: rules::RuleUnit::ContractCents,
            value: Some(match number {
                Some(number) => src::ValueUpdate::Observation {
                    number,
                    value: price(value),
                },
                None => src::ValueUpdate::Initialize(price(value)),
            }),
            valid_until_ms: Some(at + 10_000),
        })
        .to_vec();
    driver.source(
        at,
        src::SourceEvent::Update {
            stream: src::Stream::Book,
            token: driver.context.book_token,
            updates,
            coverage: vec![],
        },
    );
}
fn no_book(driver: &Driver, at: u64, n: u64, number: u64) -> Book {
    let b = binding(driver, n, rules::Side::No);
    Book {
        source_market_id: market(n),
        source_contract_id: format!("contract-{n}"),
        side: rules::Side::No,
        binding_id: b.binding_id,
        source_generation: driver.context.generation,
        value_transaction: driver.context.last_value_transaction,
        observation_number: number,
        ask: price("25"),
        available_millionths: 10_000_000,
        accepted_ms: at,
        valid_until_ms: at + 10_000,
    }
}
fn result(n: u64, winner: rules::Side, available: u64) -> SettlementManifestEntry {
    SettlementManifestEntry {
        source_market_id: market(n),
        source_contract_id: format!("contract-{n}"),
        close_ms: open(n) + WINDOW,
        outcome_id: format!(
            "{}:{}",
            market(n),
            if winner == rules::Side::Yes {
                "yes"
            } else {
                "no"
            }
        ),
        winning_side: winner,
        available_ms: available,
    }
}
/// Connects, registers markets 0 and 1 before market 1 opens, enters market 1 and buys NO 25.
fn buy_in_market_one(driver: &mut Driver) {
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.book_token,
            state: src::Connection::Open,
        },
    );
    register(driver, 0, 0);
    asks(driver, 0, 0, "35", "70", None);
    register(driver, open(0) + 1000, 1);
    let t = open(1) - 2000;
    asks(driver, t, 1, "35", "70", None);
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    asks(driver, open(1) + 1000, 1, "35", "70", Some(1));
    let t = open(1) + MINUTE + 1000;
    asks(driver, t, 1, "80", "25", Some(2));
    let book = no_book(driver, t, 1, 2);
    driver.input(t, Payload::Book(book));
}

#[test]
fn observed_run_takes_on_discovered_markets_and_settles_from_final_results() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut driver = Driver::from_start(&engine, observed(&engine));
    assert_eq!(driver.summary.scenario_revision, OBSERVED_REVISION);
    buy_in_market_one(&mut driver);
    let run = driver.context.run_id;
    let history = engine.paper_history(Some(run), None).unwrap();
    let bought = history
        .markets
        .iter()
        .find(|m| m.source_market_id == market(1))
        .unwrap();
    assert_eq!(bought.filled_quantity.as_deref(), Some("10"));
    // The next market is discovered while the first is open; the run keeps going past it.
    register(&mut driver, open(1) + 2 * MINUTE, 2);
    let t = open(2) - 1000;
    asks(&mut driver, t, 2, "50", "50", None);
    driver.source(
        open(2),
        src::SourceEvent::Boundary {
            market_id: market(2),
        },
    );
    // The result has not arrived: the holding stays pending.
    driver.input(open(2) + 1000, Payload::Advance);
    assert!(driver.summary.pending_holdings);
    driver.input(
        open(2) + 5000,
        Payload::Settlement(result(1, rules::Side::No, open(2) + 4000)),
    );
    assert!(!driver.summary.pending_holdings);
    let settled = engine.paper_history(Some(run), None).unwrap();
    let settled = settled
        .markets
        .iter()
        .find(|m| m.source_market_id == market(1))
        .unwrap();
    assert_eq!(settled.payout.as_deref(), Some("1000000000"));
    assert_eq!(settled.winning_side.as_deref(), Some("no"));
    // Past every registered market's close the observed run keeps waiting for the next one.
    driver.input(open(3) + 1000, Payload::Advance);
    assert_ne!(driver.summary.control_state, "stopped");
}

#[test]
fn a_conflicting_final_result_flags_the_run_and_never_pays_twice() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut driver = Driver::from_start(&engine, observed(&engine));
    buy_in_market_one(&mut driver);
    let at = open(2) + 5000;
    driver.input(at, Payload::Settlement(result(1, rules::Side::Yes, at)));
    let cash = driver.summary.cash.clone();
    let conflict = engine.paper_input(Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms: at + 1000,
        payload: Payload::Settlement(result(1, rules::Side::No, at + 1000)),
    });
    assert_eq!(conflict.unwrap_err().code, "report_conflict");
    let summary = engine.paper_summary(driver.context.run_id).unwrap();
    assert_eq!(summary.control_state, "unresolved");
    assert_eq!(summary.cash, cash);
}

#[test]
fn a_result_for_an_unregistered_market_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut driver = Driver::from_start(&engine, observed(&engine));
    buy_in_market_one(&mut driver);
    let cash = driver.summary.cash.clone();
    let mut stranger = result(1, rules::Side::No, open(2));
    stranger.source_contract_id = "other".into();
    driver.input(open(2) + 1000, Payload::Settlement(stranger));
    assert!(driver.summary.pending_holdings);
    assert_eq!(driver.summary.cash, cash);
}

/// A holding still open at quit settles on a later explicit check from a result supplied then,
/// without replaying any input or decision; a missing result keeps it pending.
#[test]
fn a_holding_open_at_quit_settles_on_a_later_explicit_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let run = {
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::from_start(&engine, observed(&engine));
        buy_in_market_one(&mut driver);
        engine.stop_and_save().unwrap();
        driver.context.run_id
    };
    let engine = Engine::open(&path).unwrap();
    let before = engine.paper_summary(run).unwrap();
    let waiting = engine.paper_check_settlement_with(run, vec![]).unwrap();
    assert!(waiting.summary.pending_holdings);
    let reply = engine
        .paper_check_settlement_with(run, vec![result(1, rules::Side::No, open(2) + 4000)])
        .unwrap();
    assert!(!reply.summary.pending_holdings);
    assert_eq!(reply.summary.completed_ordinal, before.completed_ordinal);
    let cash: i64 = reply.summary.cash.parse().unwrap();
    assert_eq!(cash, before.cash.parse::<i64>().unwrap() + 10 * DOLLAR);
}

#[test]
fn synthetic_runs_accept_no_supplied_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let run = {
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::start(&engine);
        driver.prepare();
        driver.input(61000, Payload::Book(driver.book(10_000_000)));
        engine.stop_and_save().unwrap();
        driver.context.run_id
    };
    let engine = Engine::open(&path).unwrap();
    let mut forged = scenario(1).settlement_manifest.remove(0);
    forged.winning_side = rules::Side::Yes;
    forged.outcome_id = "forged".into();
    assert_eq!(
        engine
            .paper_check_settlement_with(run, vec![forged])
            .unwrap_err()
            .code,
        "invalid_request"
    );
}
