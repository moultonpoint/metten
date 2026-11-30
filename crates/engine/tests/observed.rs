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

fn save(engine: &Engine, text: &str) -> i64 {
    match engine
        .strategies(StrategyRequest::Save {
            json: text.into(),
            reviewed_json: text.into(),
        })
        .unwrap()
    {
        StrategyResponse::Saved { version } => version.id.parse().unwrap(),
        other => panic!("save failed: {other:?}"),
    }
}
/// Buys YES once Coinbase trades at or above both the market's opening reference and its own
/// one-minute average. `extra` adds one more input.
fn underlying_strategy(extra: &str) -> String {
    format!(
        r#"{{"format":2,"name":"Underlying above open","inputs":[
{{"id":"opening","source":"kalshi","instrument":"current_market","field":"opening_reference","unit":"usd_per_btc"}},
{{"id":"coinbase","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}}{extra}],
"measurements":[{{"id":"average","operation":"rolling_average","of":{{"reference":"coinbase"}},"lookback_seconds":60}}],
"purchase_options":[{{"id":"yes_above_open","side":{{"type":"fixed","side":"yes"}},"when":{{"type":"all","conditions":[
{{"type":"compare","left":{{"reference":"coinbase"}},"comparison":"at_least","right":{{"reference":"opening"}}}},
{{"type":"compare","left":{{"reference":"coinbase"}},"comparison":"at_least","right":{{"reference":"average"}}}}]}}}}]}}"#
    )
}
fn go_refusal(extra: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &underlying_strategy(extra));
    engine.paper_start(start).unwrap_err().code.to_string()
}

#[test]
fn go_names_the_input_observed_paper_cannot_supply() {
    assert_eq!(
        go_refusal(
            r#",{"id":"settle","source":"kalshi","instrument":"current_market","field":"settlement_reference","unit":"usd_per_btc"}"#
        ),
        "settlement_reference_unavailable"
    );
    let kraken = underlying_strategy(r#",{"id":"kraken","source":"kraken","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}"#)
        .replace(r#""of":{"reference":"coinbase"}"#, r#""of":{"reference":"kraken"}"#);
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &kraken);
    assert_eq!(
        engine.paper_start(start).unwrap_err().code,
        "kraken_history_unavailable"
    );
    // Kraken's latest price alone is supplied; the synthetic example still refuses both.
    let latest = underlying_strategy(
        r#",{"id":"kraken","source":"kraken","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}"#,
    );
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let version = save(&engine, &latest);
    let mut start = observed(&engine);
    start.strategy_version_id = version;
    assert!(engine.paper_start(start).is_ok());
    let mut synthetic = scenario(version);
    synthetic.start_uuid = "00000000-0000-4000-8000-000000000002".into();
    assert_eq!(
        engine.paper_start(synthetic).unwrap_err().code,
        "unsupported_input"
    );
}

fn find(
    catalog: &[rules::BindingDescriptor],
    input: &str,
    market_id: Option<&str>,
) -> rules::BindingDescriptor {
    catalog
        .iter()
        .find(|b| {
            b.input_id == input
                && match &b.scope {
                    rules::BindingScope::Underlying => market_id.is_none(),
                    rules::BindingScope::Market { market_id: m }
                    | rules::BindingScope::Contract { market_id: m, .. } => {
                        Some(m.as_str()) == market_id
                    }
                }
        })
        .unwrap()
        .clone()
}
fn value(
    binding: rules::BindingDescriptor,
    unit: rules::RuleUnit,
    v: &str,
    number: Option<u64>,
    valid_until: u64,
) -> src::BindingUpdate {
    src::BindingUpdate {
        binding,
        unit,
        value: Some(match number {
            Some(number) => src::ValueUpdate::Observation {
                number,
                value: price(v),
            },
            None => src::ValueUpdate::Initialize(price(v)),
        }),
        valid_until_ms: Some(valid_until),
    }
}

/// Opening reference and Coinbase rolling history reach the evaluator; a market opening during
/// the one-minute warm-up is not entered, and the next prepared one is.
#[test]
fn observed_inputs_warm_up_before_entry() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &underlying_strategy(""));
    let mut driver = Driver::from_start(&engine, start);
    for provider in [src::Provider::Kalshi, src::Provider::Coinbase] {
        let token = if provider == src::Provider::Kalshi {
            driver.context.book_token
        } else {
            driver.context.tokens[src::Stream::Coinbase as usize]
        };
        driver.source(
            0,
            src::SourceEvent::Connection {
                provider,
                token,
                state: src::Connection::Open,
            },
        );
    }
    let coinbase_token = driver.context.tokens[src::Stream::Coinbase as usize];
    let coinbase = |driver: &mut Driver, at: u64, number: Option<u64>, from: u64| {
        let catalog = engine.paper_catalog(driver.context.run_id).unwrap();
        driver.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Coinbase,
                token: coinbase_token,
                updates: vec![value(
                    find(&catalog, "coinbase", None),
                    rules::RuleUnit::UsdPerBtc,
                    "90000",
                    number,
                    at + 10_000,
                )],
                coverage: (at > from)
                    .then(|| rules::CoverageFact {
                        binding_id: find(&catalog, "coinbase", None).binding_id,
                        start_ms: from,
                        end_ms: at,
                    })
                    .into_iter()
                    .collect(),
            },
        );
    };
    let prepare = |driver: &mut Driver, at: u64, n: u64| {
        register(driver, at, n);
        let catalog = engine.paper_catalog(driver.context.run_id).unwrap();
        let m = market(n);
        driver.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Metadata,
                token: driver.context.metadata_token,
                updates: vec![value(
                    find(&catalog, "opening", Some(&m)),
                    rules::RuleUnit::UsdPerBtc,
                    "89000",
                    None,
                    open(n) + WINDOW,
                )],
                coverage: vec![],
            },
        );
        let asks = catalog
            .iter()
            .filter(|b| matches!(&b.scope, rules::BindingScope::Contract { market_id, .. } if *market_id == m))
            .map(|b| value(b.clone(), rules::RuleUnit::ContractCents, "40", None, at + 10_000))
            .collect();
        driver.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Book,
                token: driver.context.book_token,
                updates: asks,
                coverage: vec![],
            },
        );
    };
    // Warm-up starts at 0; market 0 opens at 1000, before a minute of history exists.
    coinbase(&mut driver, 0, None, 0);
    prepare(&mut driver, 0, 0);
    driver.source(
        open(0),
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    coinbase(&mut driver, open(0) + 2 * MINUTE, Some(1), 0);
    let history = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap();
    assert!(
        history.markets.iter().all(|m| !m.participated),
        "warm-up market entered"
    );
    // Market 1 is prepared after warm-up and entered at its exact opening.
    let mut number = 2;
    let mut at = open(0) + 3 * MINUTE;
    while at < open(1) - 5000 {
        coinbase(&mut driver, at, Some(number), 0);
        number += 1;
        at += 5000;
    }
    prepare(&mut driver, open(1) - 5000, 1);
    // Readiness at the opening needs coverage through that instant (decision 7 extends it
    // while the feed is heard within 10 s), proven strictly before it.
    coinbase(&mut driver, open(1) - 1000, Some(number), 0);
    // A quiet interval proof (no new trade) keeps readiness continuous through the opening.
    let quiet = rules::CoverageFact {
        binding_id: find(
            &engine.paper_catalog(driver.context.run_id).unwrap(),
            "coinbase",
            None,
        )
        .binding_id,
        start_ms: 0,
        end_ms: open(1),
    };
    driver.source(
        open(1),
        src::SourceEvent::Update {
            stream: src::Stream::Coinbase,
            token: coinbase_token,
            updates: vec![],
            coverage: vec![quiet],
        },
    );
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    let history = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap();
    let entered = history
        .markets
        .iter()
        .find(|m| m.source_market_id == market(1))
        .unwrap();
    assert!(entered.participated);
}

fn prepared(driver: &mut Driver, n: u64) {
    register(driver, open(n) - 3000, n);
    asks(driver, open(n) - 2000, n, "50", "50", None);
    driver.source(
        open(n),
        src::SourceEvent::Boundary {
            market_id: market(n),
        },
    );
}
fn participated(engine: &Engine, run: i64, n: u64) -> bool {
    engine
        .paper_history(Some(run), None)
        .unwrap()
        .markets
        .iter()
        .any(|m| m.source_market_id == market(n) && m.participated)
}

/// One continuous run: a day-one profit target stops entry until UTC midnight, the next day enters
/// again, and after 12 hours a fresh source state and evaluator start at a market boundary.
/// The market at that boundary falls in the new warm-up and is not entered; history, daily
/// results and provenance carry over.
#[test]
fn a_continuous_run_rolls_over_at_midnight_and_rotates_after_twelve_hours() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.go_utc_ms = 1_795_046_400_000 - 3_600_000; // one hour before a UTC midnight
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 50 * DOLLAR,
        profit_target: Some(5 * DOLLAR),
        resume_next_day: true,
    });
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    buy_in_market_one(&mut driver);
    driver.input(
        open(2) + 5000,
        Payload::Settlement(result(1, rules::Side::No, open(2) + 5000)),
    );
    assert_eq!(
        driver
            .summary
            .daily_risk
            .as_ref()
            .unwrap()
            .stop_reason
            .as_deref(),
        Some("daily_profit")
    );
    prepared(&mut driver, 3);
    assert!(
        !participated(&engine, run, 3),
        "entered after the daily stop"
    );
    // Market 5 opens after midnight: the new UTC day enters again.
    driver.input(open(5) - 10_000, Payload::Advance);
    prepared(&mut driver, 5);
    assert!(participated(&engine, run, 5));
    // Twelve hours after Go the boundary rotates: new tokens and generation, no entry there.
    driver.input(open(48) - 10_000, Payload::Advance);
    let before = driver.context;
    prepared(&mut driver, 48);
    assert_ne!(driver.context.book_token, before.book_token);
    assert!(driver.context.generation > before.generation);
    assert!(!participated(&engine, run, 48));
    // The fresh state connects and prepares again; the next full market is entered.
    driver.source(
        open(48) + 1000,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.book_token,
            state: src::Connection::Open,
        },
    );
    prepared(&mut driver, 49);
    assert!(participated(&engine, run, 49));
    assert_eq!(driver.summary.scenario_revision, OBSERVED_REVISION);
    assert_eq!(driver.context.run_id, run);
    let history = engine.paper_history(Some(run), None).unwrap();
    let first = history
        .markets
        .iter()
        .find(|m| m.source_market_id == market(1))
        .unwrap();
    assert_eq!(first.winning_side.as_deref(), Some("no"));
}
