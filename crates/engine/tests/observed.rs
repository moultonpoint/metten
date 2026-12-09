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
            token: driver.context.tokens[src::Stream::Book as usize],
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
fn atomic_ask(
    driver: &mut Driver,
    at: u64,
    n: u64,
    value: &str,
    number: u64,
    valid_until_ms: u64,
) -> Input {
    let ask = binding(driver, n, rules::Side::Yes);
    driver.input(
        at,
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
                    updates: vec![src::BindingUpdate {
                        binding: ask.clone(),
                        unit: rules::RuleUnit::ContractCents,
                        value: Some(src::ValueUpdate::Observation {
                            number,
                            value: price(value),
                        }),
                        valid_until_ms: Some(valid_until_ms),
                    }],
                    coverage: (at
                        > driver
                            .summary
                            .last_evaluated_through_ms
                            .parse::<u64>()
                            .unwrap())
                    .then(|| rules::CoverageFact {
                        binding_id: ask.binding_id,
                        start_ms: driver.summary.last_evaluated_through_ms.parse().unwrap(),
                        end_ms: at,
                    })
                    .into_iter()
                    .collect(),
                },
            },
            books: vec![Book {
                source_market_id: market(n),
                source_contract_id: format!("contract-{n}"),
                side: rules::Side::Yes,
                binding_id: ask.binding_id,
                source_generation: 0,
                value_transaction: 0,
                observation_number: number,
                ask: price(value),
                available_millionths: 10_000_000,
                accepted_ms: at,
                valid_until_ms,
            }],
        },
    )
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
            token: driver.context.tokens[src::Stream::Book as usize],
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
    // The settlement is labeled by the run's origin, not as a synthetic outcome.
    let db = rusqlite::Connection::open(dir.path().join("paper.sqlite")).unwrap();
    let revision: String = db
        .query_row("SELECT outcome_revision FROM paper_settlements", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(revision, "kalshi_final_v1");
    // Past every registered market's close the observed run keeps waiting for the next one.
    driver.input(open(3) + 1000, Payload::Advance);
    assert_ne!(driver.summary.control_state, "stopped");
}

/// An observed Go names no markets and carries no synthetic manifest: markets arrive only as
/// discovered and results only as inputs supplied after close.
#[test]
fn observed_go_refuses_scripted_markets_or_a_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let scripted = scenario(saved(&engine));
    let mut with_markets = observed(&engine);
    with_markets.markets = scripted.markets.clone();
    assert_eq!(engine.paper_start(with_markets).unwrap_err().code, "range");
    let mut with_manifest = observed(&engine);
    with_manifest.settlement_manifest = scripted.settlement_manifest;
    assert_eq!(engine.paper_start(with_manifest).unwrap_err().code, "range");
    assert!(engine.paper_latest().unwrap().is_none());
}

/// Decision 10 rotates at the actual binding limit without imposing a four-market minimum.
#[test]
fn go_accepts_a_strategy_fitting_fewer_than_four_markets() {
    let go = |asks: usize, field: &str| {
        let inputs: Vec<_> = (0..asks)
            .map(|i| format!(r#"{{"id":"ask_{i}","source":"kalshi","instrument":"current_contract","field":"{field}","unit":"contract_cents","side":"selected_side"}}"#))
            .collect();
        let text = format!(
            r#"{{"format":2,"name":"Wide","inputs":[{}],"purchase_options":[{{"id":"buy","side":{{"type":"fixed","side":"yes"}},"when":{{"type":"compare","left":{{"reference":"ask_0"}},"comparison":"at_most","right":{{"value":"30","unit":"contract_cents"}}}}}}]}}"#,
            inputs.join(",")
        );
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = observed(&engine);
        start.strategy_version_id = save(&engine, &text);
        engine.paper_start(start).map(|_| ()).map_err(|e| e.code)
    };
    // 16 selected-side inputs bind 32 per market: exactly four fit. 17 bind 34.
    assert_eq!(go(16, "buyable_ask"), Ok(()));
    assert_eq!(go(17, "buyable_ask"), Ok(()));
    assert_eq!(go(32, "buyable_ask"), Ok(()));
    // Bids additionally need both implicit execution asks: 31 inputs fit two markets; 32 do not.
    assert_eq!(go(31, "bid"), Ok(()));
    assert_eq!(go(32, "bid"), Err("market_capacity"));
}

/// An ask crossing and its displayed depth are one observed execution event.
#[test]
fn ask_crossing_uses_the_execution_book_that_caused_it() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let text = r#"{"format":2,"name":"Crossing","inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"crossed_below","left":{"reference":"ask"},"right":{"value":"50","unit":"contract_cents"}}}]}"#;
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, text);
    let mut driver = Driver::from_start(&engine, start);
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(&mut driver, 0, 1);
    let ask = binding(&driver, 1, rules::Side::Yes);
    let quote = |driver: &mut Driver, at: u64, value: &str, number| {
        driver.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Book,
                token: driver.context.tokens[src::Stream::Book as usize],
                updates: vec![src::BindingUpdate {
                    binding: ask.clone(),
                    unit: rules::RuleUnit::ContractCents,
                    value: Some(match number {
                        Some(number) => src::ValueUpdate::Observation {
                            number,
                            value: price(value),
                        },
                        None => src::ValueUpdate::Initialize(price(value)),
                    }),
                    valid_until_ms: Some(at + 10_000),
                }],
                coverage: vec![],
            },
        );
    };
    asks(&mut driver, open(1) - 1000, 1, "60", "80", None);
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    quote(&mut driver, open(1) + 1, "60", Some(1));
    let at = open(1) + 2;
    let accepted = atomic_ask(&mut driver, at, 1, "40", 2, at + 10_000);
    engine.paper_input(accepted.clone()).unwrap();
    let history = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap();
    assert!(!history.markets.is_empty(), "{:?}", driver.summary);
    assert_eq!(history.markets[0].filled_quantity.as_deref(), Some("10"));
    assert_eq!(history.markets[0].attempt_count, "1");
    let mut mismatched = accepted;
    if let Payload::SourceBook { books, .. } = &mut mismatched.payload {
        books[0].ask = price("41");
    }
    assert_eq!(
        engine.paper_input(mismatched).unwrap_err().code,
        "unavailable_evidence"
    );
}

/// A one-second hold completes before a later false quote in the same covered interval.
/// Its fill uses the earlier quote and logical instant, not the batch target's ask.
#[test]
fn time_only_purchase_precedes_a_later_ineligible_quote() {
    for later in [1001, 2001] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let text = r#"{"format":2,"name":"Hold","inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"held_for","duration_seconds":1,"condition":{"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"50","unit":"contract_cents"}}}}]}"#;
        let mut start = observed(&engine);
        start.strategy_version_id = save(&engine, text);
        start.settings.quantity = 20;
        let mut driver = Driver::from_start(&engine, start);
        driver.source(
            0,
            src::SourceEvent::Connection {
                provider: src::Provider::Kalshi,
                token: driver.context.tokens[src::Stream::Book as usize],
                state: src::Connection::Open,
            },
        );
        register(&mut driver, 0, 1);
        asks(&mut driver, open(1) - 1000, 1, "60", "80", None);
        driver.source(
            open(1),
            src::SourceEvent::Boundary {
                market_id: market(1),
            },
        );
        atomic_ask(&mut driver, open(1) + 1, 1, "40", 1, open(1) + 10_000);
        atomic_ask(&mut driver, open(1) + later, 1, "60", 2, open(1) + 12_000);
        let history = engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap();
        assert_eq!(
            history.markets[0].filled_quantity.as_deref(),
            if later == 1001 { None } else { Some("10") }
        );
        if later > 1001 {
            assert_eq!(history.markets[0].cost.as_deref(), Some("400000000"));
            assert_eq!(history.markets[0].attempt_count, "1");
            let db = rusqlite::Connection::open(dir.path().join("paper.sqlite")).unwrap();
            let at: i64 = db
                .query_row(
                    "SELECT dispatched_virtual_ms FROM paper_attempts WHERE run_id=?1",
                    [driver.context.run_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(at, (open(1) + 1001) as i64);
        }
    }
}

/// The settlement scan reads the recorder, not the newest history page, 64 holdings at a time
/// after a cursor: holdings newer than 64 older unsettled ones (void or not yet final) are reached.
#[test]
fn the_unsettled_scan_pages_past_sixty_four_older_holdings() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, observed(&engine));
    buy_in_market_one(&mut driver);
    let run = driver.context.run_id;
    // Seventy later holdings, recorded directly as copies of market 1's: stepping them would
    // cost the debug evaluator a step per millisecond.
    let db = rusqlite::Connection::open(&path).unwrap();
    for n in 2..=71 {
        db.execute(
            "INSERT INTO paper_markets(run_id,source_market_id,source_contract_id,series_id,open_utc_ms,close_utc_ms,close_day,participated,reason,summary)
             SELECT ?1,?2,?3,'btc15m',go_utc_ms+?4,go_utc_ms+?4+900000,(go_utc_ms+?4+900000)/86400000,1,'prepared','{}' FROM paper_runs WHERE run_id=?1",
            rusqlite::params![run, market(n), format!("contract-{n}"), open(n) as i64],
        )
        .unwrap();
        db.execute(
            "INSERT INTO paper_attempts(run_id,paper_market_id,proposal_ordinal,side,quantity,price,available_millionths,evidence_identity,intent_virtual_ms,reserved,dispatched_virtual_ms,state,outcome_id,filled_quantity,cost,fee)
             SELECT run_id,(SELECT max(paper_market_id) FROM paper_markets),proposal_ordinal,side,quantity,price,available_millionths,evidence_identity,intent_virtual_ms,reserved,dispatched_virtual_ms,state,outcome_id,filled_quantity,cost,fee
             FROM paper_attempts WHERE run_id=?1 AND state IN ('full','partial') LIMIT 1",
            [run],
        )
        .unwrap();
    }
    let page = engine.paper_history(Some(run), None).unwrap();
    assert!(page.markets.iter().all(|m| m.source_market_id != market(1)));
    let later = (open(72) + WINDOW) as i64;
    let first = engine.paper_unsettled(run, later, None).unwrap();
    assert_eq!(first.len(), 64);
    assert_eq!(
        first[0],
        (market(1), "contract-1".to_string(), open(1) + WINDOW)
    );
    let rest = engine
        .paper_unsettled(run, later, Some(&first[63].0))
        .unwrap();
    let tickers: Vec<_> = rest.into_iter().map(|m| m.0).collect();
    assert_eq!(tickers, (65..=71).map(market).collect::<Vec<_>>());
    // Not yet closed by the scan's time: not listed.
    assert!(
        engine
            .paper_unsettled(run, (open(1) + WINDOW - 1) as i64, None)
            .unwrap()
            .is_empty()
    );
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
fn observed_inputs_warm_up_inside_the_monitored_market() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &underlying_strategy(""));
    let mut driver = Driver::from_start(&engine, start);
    for provider in [src::Provider::Kalshi, src::Provider::Coinbase] {
        let token = if provider == src::Provider::Kalshi {
            driver.context.tokens[src::Stream::Book as usize]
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
                token: driver.context.tokens[src::Stream::Metadata as usize],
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
                token: driver.context.tokens[src::Stream::Book as usize],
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
        history
            .markets
            .iter()
            .any(|m| m.source_market_id == market(0)
                && m.participated
                && m.filled_quantity.is_none()),
        "the opening must remain monitored while required data warms"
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

fn waiting_rules(rolling: bool, checkpoint: bool, deadline: u64) -> String {
    let mut conditions = vec![
        serde_json::json!({"type":"compare","left":{"reference":"opening"},"comparison":"greater_than","right":{"value":"0","unit":"usd_per_btc"}}),
        serde_json::json!({"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"50","unit":"contract_cents"}}),
    ];
    let mut document = serde_json::json!({"format":2,"name":"Wait for actual data","inputs":[
        {"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"},
        {"id":"opening","source":"kalshi","instrument":"current_market","field":"opening_reference","unit":"usd_per_btc"}
    ]});
    if rolling {
        document["measurements"] = serde_json::json!([{"id":"average","operation":"rolling_average","of":{"reference":"ask"},"lookback_seconds":1}]);
        conditions.push(serde_json::json!({"type":"compare","left":{"reference":"average"},"comparison":"less_than","right":{"value":"50","unit":"contract_cents"}}));
    }
    if checkpoint {
        // The checkpoint also reads the opening reference: it waits for that, not only the ask.
        document["checkpoints"] = serde_json::json!([{"id":"seen","remember_side":{"type":"fixed","side":"yes"},"during":{"start_seconds":0,"end_seconds":1},"when":{"type":"all","conditions":[
            {"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"30","unit":"contract_cents"}},
            conditions[0].clone()]}}]);
        conditions.push(serde_json::json!({"type":"checkpoint_reached","checkpoint":"seen"}));
    }
    document["purchase_options"] = serde_json::json!([{"id":"buy","side":{"type":"fixed","side":"yes"},"during":{"start_seconds":0,"end_seconds":deadline},"when":{"type":"all","conditions":conditions}}]);
    document.to_string()
}
fn wait_for_open(driver: &mut Driver, price: &str, exact: bool) {
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(driver, 0, 0);
    asks(driver, open(0) - 1, 0, price, "60", None);
    driver.source(
        open(0) + u64::from(!exact),
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
}
fn opening_reference(driver: &mut Driver, at: u64) {
    let catalog = driver.engine.paper_catalog(driver.context.run_id).unwrap();
    driver.source(
        at,
        src::SourceEvent::Update {
            stream: src::Stream::Metadata,
            token: driver.context.tokens[src::Stream::Metadata as usize],
            updates: vec![value(
                find(&catalog, "opening", Some(&market(0))),
                rules::RuleUnit::UsdPerBtc,
                "60000",
                None,
                open(0) + WINDOW,
            )],
            coverage: vec![],
        },
    );
}
fn quiet_asks(driver: &mut Driver, at: u64, from: u64) {
    let bindings:Vec<_> = driver.engine.paper_catalog(driver.context.run_id).unwrap().into_iter().filter(|b|matches!(&b.scope,rules::BindingScope::Contract {market_id,..} if *market_id==market(0))).collect();
    driver.source(
        at,
        src::SourceEvent::Update {
            stream: src::Stream::Book,
            token: driver.context.tokens[src::Stream::Book as usize],
            updates: bindings
                .iter()
                .map(|b| src::BindingUpdate {
                    binding: b.clone(),
                    unit: rules::RuleUnit::ContractCents,
                    value: None,
                    valid_until_ms: Some(at + 10_000),
                })
                .collect(),
            coverage: bindings
                .iter()
                .map(|b| rules::CoverageFact {
                    binding_id: b.binding_id,
                    start_ms: from,
                    end_ms: at,
                })
                .collect(),
        },
    );
}

#[test]
fn observed_opening_waits_for_actual_inputs_without_replaying_past_rules() {
    for case in [
        "late_reference",
        "rolling",
        "deadline",
        "checkpoint",
        "missed_open",
        "stop",
        "budget",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = observed(&engine);
        start.strategy_version_id = save(
            &engine,
            &waiting_rules(
                case == "rolling",
                case == "checkpoint",
                if case == "deadline" { 1 } else { 900 },
            ),
        );
        if case == "budget" {
            start.settings.limits.as_mut().unwrap().maximum_loss = 1;
        }
        let mut driver = Driver::from_start(&engine, start);
        wait_for_open(
            &mut driver,
            if case == "checkpoint" { "20" } else { "40" },
            case != "missed_open",
        );
        if case != "missed_open" {
            assert!(
                participated(&engine, driver.context.run_id, 0),
                "{case}: exact opening was not monitored"
            );
        }
        if case == "stop" {
            let reply = engine
                .paper_control(driver.context.run_id, Control::StopAfterMarket)
                .unwrap();
            assert_ne!(
                reply.summary.control_state, "stopped",
                "Stop must finish this monitored window"
            );
        }
        let at = if case == "rolling" {
            open(0) + 100
        } else if matches!(case, "deadline" | "checkpoint") {
            open(0) + 1500
        } else {
            open(0) + 500
        };
        quiet_asks(&mut driver, at, open(0) - 1);
        opening_reference(&mut driver, at);
        let buy_at = if case == "rolling" {
            open(0) + 1000
        } else {
            at
        };
        if case == "rolling" {
            quiet_asks(&mut driver, buy_at, at);
        }
        atomic_ask(&mut driver, buy_at, 0, "40", 1, buy_at + 10_000);
        let receipt = engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets
            .into_iter()
            .find(|m| m.source_market_id == market(0));
        let filled = matches!(case, "late_reference" | "rolling" | "stop");
        assert_eq!(
            receipt.as_ref().and_then(|m| m.filled_quantity.as_deref()),
            filled.then_some("10"),
            "{case}"
        );
        if filled {
            assert_eq!(
                receipt.as_ref().unwrap().attempt_virtual_ms.as_deref(),
                Some(buy_at.to_string().as_str()),
                "{case}: a missing input was backdated"
            );
        }
        if case == "stop" {
            driver.input(open(0) + WINDOW, Payload::Advance);
            assert_eq!(driver.summary.control_state, "stopped");
        }
    }
}

#[test]
fn an_unavailable_pointwise_alternative_does_not_block_an_observed_fallback() {
    for historical in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = observed(&engine);
        let mut document: serde_json::Value =
            serde_json::from_str(&waiting_rules(false, false, 900)).unwrap();
        document["measurements"] = serde_json::json!([
            {"id":"zero","operation":"difference","left":{"reference":"ask"},"right":{"value":"30","unit":"contract_cents"}},
            {"id":"percentage","operation":"percentage_difference","left":{"reference":"ask"},"reference":{"reference":"zero"}}
        ]);
        if historical {
            document["measurements"].as_array_mut().unwrap().push(serde_json::json!(
                {"id":"average","operation":"rolling_average","of":{"reference":"percentage"},"lookback_seconds":1}
            ));
        }
        document["purchase_options"].as_array_mut().unwrap().insert(
            0,
            serde_json::json!({"id":"preferred","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":if historical { "average" } else { "percentage" }},"comparison":"greater_than","right":{"value":"100000","unit":"percent"}}}),
        );
        start.strategy_version_id = save(&engine, &document.to_string());
        let mut driver = Driver::from_start(&engine, start);
        wait_for_open(&mut driver, "40", true);
        let reference_at = open(0) + 500;
        opening_reference(&mut driver, reference_at);
        let mut at = if historical {
            open(0) + 1500
        } else {
            reference_at
        };
        if historical {
            quiet_asks(&mut driver, at, open(0) - 1);
            asks(&mut driver, at, 0, "30", "60", Some(1));
            at += 1;
            quiet_asks(&mut driver, at, open(0) - 1);
        }
        // The denominator becomes zero after valid history, while the fallback still qualifies.
        atomic_ask(
            &mut driver,
            at,
            0,
            if historical { "29" } else { "30" },
            2,
            at + 10_000,
        );
        let receipt = engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets
            .into_iter()
            .find(|m| m.source_market_id == market(0))
            .unwrap();
        assert!(receipt.participated);
        assert_eq!(
            receipt.filled_quantity.as_deref(),
            Some("10"),
            "historical {historical}"
        );
        assert_eq!(receipt.attempt_count, "1");
        assert_eq!(receipt.attempt_virtual_ms, Some(at.to_string()));
    }
}

#[test]
fn observed_stop_before_any_opening_remains_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(false, false, 900));
    let mut driver = Driver::from_start(&engine, start);
    register(&mut driver, 0, 0);
    let reply = engine
        .paper_control(driver.context.run_id, Control::StopAfterMarket)
        .unwrap();
    assert_eq!(reply.summary.control_state, "stopped");
    assert!(
        engine
            .paper_input(Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: open(0),
                payload: Payload::Advance
            })
            .is_err()
    );
    assert!(
        engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets
            .iter()
            .all(|m| !m.participated)
    );
}

#[test]
fn late_verification_cannot_recreate_a_missed_observed_opening() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(false, false, 900));
    let mut driver = Driver::from_start(&engine, start);
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    driver.source(
        0,
        src::SourceEvent::RegisterMarket {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            descriptor: rules::MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: market(0),
                contract_id: "contract-0".into(),
                open_ms: open(0) as i64,
                close_ms: (open(0) + WINDOW) as i64,
            },
            bindings: vec![],
            capabilities: vec![],
        },
    );
    driver.source(
        open(0),
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    let at = open(0) + 500;
    driver.source(
        at,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market(0),
            verified: true,
        },
    );
    opening_reference(&mut driver, at);
    asks(&mut driver, at, 0, "40", "60", None);
    driver.source(
        at,
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    atomic_ask(&mut driver, at + 1, 0, "40", 1, at + 10_000);
    assert!(!participated(&engine, driver.context.run_id, 0));
}

#[test]
fn capacity_and_late_boundaries_cannot_reset_a_monitored_window() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let inputs:Vec<_>=(0..32).map(|i|serde_json::json!({"id":format!("ask_{i}"),"source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"})).collect();
    let text=serde_json::json!({"format":2,"name":"Full catalog","inputs":inputs,"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"ask_0"},"comparison":"less_than","right":{"value":"30","unit":"contract_cents"}}}]}).to_string();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &text);
    let mut driver = Driver::from_start(&engine, start);
    register(&mut driver, 0, 0);
    driver.source(
        open(0),
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    let epoch = driver.context.epoch_ms;
    assert_eq!(epoch, 0);
    assert!(participated(&engine, driver.context.run_id, 0));
    let registered = driver.source(
        open(0) + 1,
        src::SourceEvent::RegisterMarket {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            descriptor: rules::MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: market(1),
                contract_id: "contract-1".into(),
                open_ms: open(1) as i64,
                close_ms: (open(1) + WINDOW) as i64,
            },
            bindings: vec![],
            capabilities: vec![],
        },
    );
    let replayed = engine.paper_input(registered).unwrap();
    assert_eq!(
        replayed.summary.completed_ordinal,
        driver.ordinal.to_string()
    );
    assert_eq!(replayed.context.unwrap().epoch_ms, epoch);
    driver.source(
        open(0) + 1,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market(1),
            verified: true,
        },
    );
    driver.source(
        open(0) + 2,
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    assert_eq!(
        driver.context.epoch_ms, epoch,
        "late boundary rotated inside a window"
    );
    let error = engine
        .paper_input(Input {
            context: driver.context,
            ordinal: driver.ordinal + 1,
            virtual_ms: open(0) + 3,
            payload: Payload::Source(src::Envelope {
                clock: src::Clock {
                    at_ms: open(0) + 3,
                    receipt_ms: open(0) + 3,
                    received_through_ms: open(0) + 3,
                    completed_frontier_ms: open(0) + 2,
                },
                provider_identity: None,
                provider_time_utc: None,
                event: src::SourceEvent::RegisterMarket {
                    token: driver.context.tokens[src::Stream::Metadata as usize],
                    descriptor: rules::MarketDescriptor {
                        series_id: "btc15m".into(),
                        market_id: market(2),
                        contract_id: "contract-2".into(),
                        open_ms: open(2) as i64,
                        close_ms: (open(2) + WINDOW) as i64,
                    },
                    bindings: vec![],
                    capabilities: vec![],
                },
            }),
        })
        .unwrap_err();
    assert_eq!(error.code, "market_capacity");
    assert_eq!(
        engine
            .paper_context(driver.context.run_id)
            .unwrap()
            .epoch_ms,
        epoch
    );
    // The refused registration did not consume an ordinal or mutate the current lifecycle.
    driver.input(open(0) + 3, Payload::Advance);
    assert_eq!(driver.summary.control_state, "active");
}

#[test]
fn market_measurements_count_toward_observed_rollover_capacity() {
    let inputs: Vec<_> = (0..21)
        .map(|i| serde_json::json!({"id":format!("ask_{i}"),"source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"}))
        .collect();
    // Three markets need 126 raw bindings, but the six selected-side measurements
    // push the evaluator over its 128 combined catalog entries.
    let text = serde_json::json!({
        "format": 2, "name": "Market measurement rollover", "inputs": inputs,
        "measurements": [{"id":"average","operation":"rolling_average","of":{"reference":"ask_0"},"lookback_seconds":1}],
        "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"average"},"comparison":"less_than","right":{"value":"30","unit":"contract_cents"}}}]
    }).to_string();
    for missed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = observed(&engine);
        start.strategy_version_id = save(&engine, &text);
        let mut driver = Driver::from_start(&engine, start);
        // Discover the market already in progress at Go. It occupies catalog space even
        // though paper cannot join it, and it closes just after Go in this fixture.
        driver.source(
            0,
            src::SourceEvent::RegisterMarket {
                token: driver.context.tokens[src::Stream::Metadata as usize],
                descriptor: rules::MarketDescriptor {
                    series_id: "btc15m".into(),
                    market_id: "KXBTC15M-OBS-before-go".into(),
                    contract_id: "contract-before-go".into(),
                    open_ms: 1 - WINDOW as i64,
                    close_ms: 1,
                },
                bindings: vec![],
                capabilities: vec![],
            },
        );
        register(&mut driver, 0, 0);
        let epoch = driver.context.epoch_ms;
        driver.input(1, Payload::Advance);
        if missed {
            driver.input(open(0) + 1, Payload::Advance);
        } else {
            driver.source(
                open(0),
                src::SourceEvent::Boundary {
                    market_id: market(0),
                },
            );
        }
        register(&mut driver, open(0) + 1, 1);
        assert!(driver.context.epoch_ms > epoch);
        assert_eq!(participated(&engine, driver.context.run_id, 0), !missed);
        assert_eq!(
            driver.summary.control_state,
            if missed { "waiting" } else { "active" }
        );
    }
}

#[test]
fn observed_latch_survives_required_history_warming_again_after_a_gap() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(true, true, 900));
    start.settings.minimum_price = price("40");
    let mut driver = Driver::from_start(&engine, start);
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(&mut driver, 0, 0);
    opening_reference(&mut driver, 0);
    asks(&mut driver, 0, 0, "20", "60", None);
    quiet_asks(&mut driver, open(0), 0);
    driver.source(
        open(0),
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    let before = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap()
        .markets
        .remove(0);
    assert!(before.participated);
    assert!(before.filled_quantity.is_none());
    let run = driver.context.run_id;
    let record = before.paper_market_id.parse().unwrap();
    let latch = |engine: &Engine| {
        engine
            .paper_evidence(run, record, None)
            .unwrap()
            .evidence
            .into_iter()
            .find(|e| {
                e.witness["kind"] == "checkpoint_latch" && e.witness["checkpoint_id"] == "seen"
            })
            .unwrap()
            .witness
    };
    let original_latch = latch(&engine);
    assert_eq!(original_latch["evaluated_at_ms"], open(0).to_string());
    driver.source(
        open(0) + 100,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Disconnected,
        },
    );
    let reconnected = open(0) + 200;
    driver.source(
        reconnected,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    driver.source(
        reconnected,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market(0),
            verified: true,
        },
    );
    opening_reference(&mut driver, reconnected);
    asks(&mut driver, reconnected, 0, "40", "60", None);
    let early = reconnected + 900;
    quiet_asks(&mut driver, early, reconnected);
    atomic_ask(&mut driver, early, 0, "40", 1, early + 10_000);
    assert!(
        engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets[0]
            .filled_quantity
            .is_none(),
        "pre-gap history filled the missing interval"
    );
    let ready = reconnected + 1100;
    quiet_asks(&mut driver, ready, early);
    atomic_ask(&mut driver, ready, 0, "40", 2, ready + 10_000);
    assert_eq!(
        engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets[0]
            .filled_quantity
            .as_deref(),
        Some("10")
    );
    assert_eq!(
        latch(&engine),
        original_latch,
        "a real latch was discarded or recreated during recovery"
    );
}

#[test]
fn late_observed_readiness_never_opens_an_automatic_live_transition() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(false, false, 900));
    let mut first = Driver::from_start(&engine, start.clone());
    wait_for_open(&mut first, "40", true);
    opening_reference(&mut first, open(0) + 500);
    atomic_ask(&mut first, open(0) + 500, 0, "40", 1, open(0) + 10_000);
    engine
        .paper_control(first.context.run_id, Control::StopAfterMarket)
        .unwrap();
    first.input(open(0) + WINDOW, Payload::Advance);
    engine
        .paper_check_settlement_with(
            first.context.run_id,
            vec![result(0, rules::Side::Yes, open(0) + WINDOW + 1)],
        )
        .unwrap();
    assert!(
        engine
            .paper_qualification(start.strategy_version_id)
            .unwrap()
            .is_some()
    );
    start.start_uuid.replace_range(35.., "2");
    start.go_utc_ms += 2 * WINDOW as i64;
    start.auto_transition = true;
    let mut second = Driver::from_start(&engine, start);
    wait_for_open(&mut second, "40", true);
    assert!(second.summary.transition_market.is_none());
    opening_reference(&mut second, open(0) + 500);
    atomic_ask(&mut second, open(0) + 500, 0, "40", 1, open(0) + 10_000);
    assert_eq!(
        engine
            .paper_history(Some(second.context.run_id), None)
            .unwrap()
            .markets[0]
            .filled_quantity
            .as_deref(),
        Some("10")
    );
    assert!(
        second.summary.transition_market.is_none(),
        "late readiness opened a live transition inside an already monitored window"
    );
}

#[test]
fn stale_book_lease_renewal_keeps_the_existing_input_protocol() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(false, false, 900));
    let mut driver = Driver::from_start(&engine, start);
    wait_for_open(&mut driver, "40", true);
    let at = open(0) + 500;
    opening_reference(&mut driver, at);
    let quote = atomic_ask(&mut driver, at, 0, "40", 1, at + 10_000);
    let mut book = match quote.payload {
        Payload::SourceBook { mut books, .. } => books.remove(0),
        _ => unreachable!(),
    };
    book.source_generation = driver.context.generation;
    book.value_transaction = driver.context.last_value_transaction;
    book.valid_until_ms += 1;
    let renewal = driver.input(
        at + 1,
        Payload::SourceBook {
            envelope: src::Envelope {
                clock: src::Clock {
                    at_ms: at + 1,
                    receipt_ms: at + 1,
                    received_through_ms: at + 1,
                    completed_frontier_ms: at,
                },
                provider_identity: None,
                provider_time_utc: None,
                event: src::SourceEvent::Update {
                    stream: src::Stream::Book,
                    token: driver.context.tokens[src::Stream::Book as usize],
                    updates: vec![src::BindingUpdate {
                        binding: binding(&driver, 0, rules::Side::Yes),
                        unit: rules::RuleUnit::ContractCents,
                        value: None,
                        valid_until_ms: Some(book.valid_until_ms),
                    }],
                    coverage: vec![],
                },
            },
            books: vec![book],
        },
    );
    engine.paper_input(renewal.clone()).unwrap();
    atomic_ask(&mut driver, at + 2, 0, "35", 2, at + 10_000);
    let before = engine.paper_summary(driver.context.run_id).unwrap();
    let attempts = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap()
        .markets[0]
        .attempt_count
        .clone();
    let stale = engine.paper_input(renewal.clone()).unwrap_err();
    let after = engine.paper_summary(driver.context.run_id).unwrap();
    assert_eq!(
        after.control_state, before.control_state,
        "a stale renewal stopped the run"
    );
    assert_eq!(stale.code, "stale_input");
    assert_eq!(after.completed_ordinal, before.completed_ordinal);
    assert_eq!(after.cash, before.cash);
    assert_eq!(
        engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets[0]
            .attempt_count,
        attempts
    );
    // The same obsolete quote submitted as a new renewal still fails its immutable-identity check.
    let mut invalid = renewal;
    invalid.context = driver.context;
    invalid.ordinal = driver.ordinal + 1;
    invalid.virtual_ms = at + 3;
    if let Payload::SourceBook { envelope, .. } = &mut invalid.payload {
        envelope.clock = src::Clock {
            at_ms: at + 3,
            receipt_ms: at + 3,
            received_through_ms: at + 3,
            completed_frontier_ms: at + 2,
        };
    }
    assert_eq!(
        engine.paper_input(invalid).unwrap_err().code,
        "unavailable_evidence"
    );
    assert_eq!(
        engine
            .paper_summary(driver.context.run_id)
            .unwrap()
            .completed_ordinal,
        before.completed_ordinal
    );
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

/// A stopped run's holding that closed before UTC midnight settles past its profit target from a
/// result read after midnight: the run still reports that day's stop.
#[test]
fn a_stopped_run_keeps_the_daily_stop_its_late_settlement_latched() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.go_utc_ms = 1_795_046_400_000 - 3_600_000; // one hour before a UTC midnight
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 50 * DOLLAR,
        profit_target: Some(5 * DOLLAR),
        resume_next_day: false,
    });
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    buy_in_market_one(&mut driver);
    engine.paper_control(run, Control::StopAfterMarket).unwrap();
    driver.input(open(2), Payload::Advance);
    assert_eq!(driver.summary.control_state, "stopped");
    assert!(driver.summary.pending_holdings);
    let after_midnight = 3_600_000 + MINUTE;
    let summary = engine
        .paper_check_settlement_with(run, vec![result(1, rules::Side::No, after_midnight)])
        .unwrap()
        .summary;
    let risk = summary.daily_risk.unwrap();
    assert_eq!(risk.utc_day, "20776");
    assert_eq!(risk.stop_reason.as_deref(), Some("daily_profit"));
}

/// One continuous run: a day-one profit target stops entry until UTC midnight, the next day enters
/// again, and after 12 hours a fresh source state and evaluator start at a market boundary.
/// The boundary remains monitored while its fresh data warms; history, daily results and
/// provenance carry over.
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
    // A daily stop blocks entry only: the run keeps going with no error.
    assert_eq!(driver.summary.control_state, "active");
    assert_eq!(driver.summary.error_code, None);
    prepared(&mut driver, 3);
    assert!(
        !participated(&engine, run, 3),
        "entered after the daily stop"
    );
    // Market 5 opens after midnight: the new UTC day enters again.
    driver.input(open(5) - 10_000, Payload::Advance);
    prepared(&mut driver, 5);
    assert!(participated(&engine, run, 5));
    // Twelve hours after Go the boundary rotates: fresh tokens/history, same opening monitored.
    driver.input(open(48) - 10_000, Payload::Advance);
    let before = driver.context;
    prepared(&mut driver, 48);
    assert_ne!(
        driver.context.tokens[src::Stream::Book as usize],
        before.tokens[src::Stream::Book as usize]
    );
    assert!(driver.context.generation > before.generation);
    assert!(participated(&engine, run, 48));
    // The fresh state connects and prepares again; the next full market is entered.
    driver.source(
        open(48) + 1000,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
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

/// Buys YES whenever its ask is at most 50.
const YES_AT_MOST_50: &str = r#"{"format":2,"name":"Blocked","inputs":[{"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"selected_side"}],"purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"ask"},"comparison":"at_most","right":{"value":"50","unit":"contract_cents"}}}]}"#;

/// A paper run writes evidence only when its decision changes, never for a quote that leaves
/// the statuses as they were (issue #99 decision 2). A rule that holds but cannot buy (here the
/// price setting blocks it) is not a purchase candidate.
#[test]
fn unchanged_evidence_is_written_only_when_the_decision_changes() {
    for blocked in [false, true] {
        evidence_written_on_change(blocked);
    }
}
fn evidence_written_on_change(blocked: bool) {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    if blocked {
        start.strategy_version_id = save(&engine, YES_AT_MOST_50);
        start.settings.maximum_price = price("20");
    }
    let mut driver = Driver::from_start(&engine, start);
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(&mut driver, 0, 0);
    asks(&mut driver, 0, 0, "35", "70", None);
    register(&mut driver, open(0) + 1000, 1);
    asks(&mut driver, open(1) - 2000, 1, "35", "70", None);
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    let run = driver.context.run_id;
    let written = |engine: &Engine| written(engine, run);
    asks(&mut driver, open(1) + 1000, 1, "35", "70", Some(1));
    let first = written(&engine);
    assert!(first > 0);
    asks(&mut driver, open(1) + 1100, 1, "36", "70", Some(2));
    assert_eq!(written(&engine), first);
    asks(&mut driver, open(1) + 2000, 1, "35", "70", Some(3));
    assert_eq!(written(&engine), first);
    // The decision changes: the purchase window opens, or YES at 60 stops meeting its rule.
    asks(&mut driver, open(1) + MINUTE + 1000, 1, "60", "70", Some(4));
    assert!(written(&engine) > first);
    let history = engine.paper_history(Some(run), None).unwrap();
    assert!(history.markets.iter().all(|m| m.filled_quantity.is_none()));
}

/// The evidence written for market 1 of `run`: every row's repetitions.
fn written(engine: &Engine, run: i64) -> u64 {
    let history = engine.paper_history(Some(run), None).unwrap();
    let entered = history
        .markets
        .iter()
        .find(|m| m.source_market_id == market(1))
        .unwrap();
    let id = entered.paper_market_id.parse().unwrap();
    let page = engine.paper_evidence(run, id, None).unwrap();
    page.evidence
        .iter()
        .map(|e| e.repetitions.parse::<u64>().unwrap())
        .sum()
}
/// A run of the YES-at-most-50 rule with $1, connected and inside market 1 from `open(1)`.
fn short_of_funds(engine: &Engine, limits: bool) -> Driver<'_> {
    let mut start = observed(engine);
    start.strategy_version_id = save(engine, YES_AT_MOST_50);
    start.settings.starting_balance = DOLLAR;
    if !limits {
        start.settings.limits = None;
    }
    let mut driver = Driver::from_start(engine, start);
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(&mut driver, 0, 1);
    asks(&mut driver, open(1) - 1000, 1, "60", "80", None);
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    driver
}

/// A purchase refused while its rule holds writes nothing more until it can go through, and is
/// bought on the first update that allows it, with that update's decision as its evidence.
#[test]
fn a_refused_purchase_is_bought_on_the_first_allowed_update() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    // Without daily limits the reservation is the debit at the ask: 10 at 39 needs $3.90.
    let mut driver = short_of_funds(&engine, false);
    let run = driver.context.run_id;
    let from = open(1) + 1000;
    atomic_ask(&mut driver, from, 1, "39", 1, from + 10_000);
    let first = written(&engine, run);
    assert!(first > 0);
    let market =
        |engine: &Engine| engine.paper_history(Some(run), None).unwrap().markets[0].clone();
    assert_eq!(market(&engine).reason, "insufficient_funds");
    atomic_ask(&mut driver, from + 100, 1, "38", 2, from + 10_000);
    atomic_ask(&mut driver, from + 200, 1, "37", 3, from + 10_000);
    assert_eq!(written(&engine, run), first);
    let at = from + 300;
    atomic_ask(&mut driver, at, 1, "5", 4, at + 10_000);
    let bought = market(&engine);
    assert_eq!(bought.filled_quantity.as_deref(), Some("10"));
    assert!(written(&engine, run) > first);
    let check = bought.purchase_check.unwrap();
    assert_eq!(check["evaluated_at_ms"], at.to_string());
    assert_eq!(check["offered_price"], price("5").to_string());
}

/// Bytes SQLite appended to the write-ahead log since it was emptied: each page plus its
/// header. Copying the log into the database later writes each logged page at most once more.
fn logged(path: &std::path::Path) -> u64 {
    std::fs::metadata(path.with_extension("sqlite-wal")).map_or(0, |m| m.len())
}
/// The log bytes `updates` appends, with a reader holding the log so every write stays countable.
fn logged_during(path: &std::path::Path, updates: impl FnOnce()) -> u64 {
    let db = rusqlite::Connection::open(path).unwrap();
    db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    })
    .unwrap();
    db.execute_batch("BEGIN; SELECT count(*) FROM paper_runs;")
        .unwrap();
    updates();
    let written = logged(path);
    db.execute_batch("COMMIT").unwrap();
    written
}

/// Issue #99 step 3: a paper run's price updates in the busiest stretch, a market's final three
/// minutes, project to under 1 GB of disk writes a day at the observed 330 inputs a second. A
/// reader holds the log so every write stays countable; a per-update write would fail this.
#[test]
fn busy_price_updates_project_to_under_a_gigabyte_a_day() {
    const RATE: u64 = 330;
    const DAY_S: u64 = 86_400;
    const BUDGET: u64 = 1_000_000_000;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, observed(&engine));
    driver.source(
        0,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state: src::Connection::Open,
        },
    );
    register(&mut driver, 0, 0);
    asks(&mut driver, 0, 0, "50", "50", None);
    register(&mut driver, open(0) + 1000, 1);
    asks(&mut driver, open(1) - 2000, 1, "50", "50", None);
    driver.source(
        open(1),
        src::SourceEvent::Boundary {
            market_id: market(1),
        },
    );
    assert_eq!(driver.summary.control_state, "active");
    let mut number = 0;
    // Log bytes for `count` updates from `from`, `spacing` ms apart, every quote moving.
    let mut stretch = |driver: &mut Driver, from: u64, spacing: u64, count: u64, no: &[&str]| {
        logged_during(&path, || {
            for i in 0..count {
                number += 1;
                let no = no[i as usize % no.len()];
                let yes = (100 - no.parse::<u64>().unwrap()).to_string();
                asks(driver, from + i * spacing, 1, &yes, no, Some(number));
            }
        })
    };
    let busy_from = open(1) + 12 * MINUTE;
    // A decision change: the remembered side's ask drops under the checkpoint's 40.
    let change = stretch(&mut driver, busy_from, 1, 1, &["39"]);
    // 330 a second: 1,000 quotes take about three seconds and leave the decision unchanged.
    let spacing = 1000 / RATE;
    let busy = stretch(
        &mut driver,
        busy_from + 1000,
        spacing,
        1000,
        &["38", "37", "36"],
    );
    let seconds = (1000 * spacing).div_ceil(1000);
    // The rest of the final three minutes, spread out: every update is a checkpoint.
    let sparse_from = busy_from + 5000;
    let sparse = (open(1) + WINDOW - 1000 - sparse_from) / 1000;
    let per_checkpoint = stretch(&mut driver, sparse_from, 1000, sparse, &["38", "37"]) / sparse;
    // Twice the log: the database receives each logged page at most once more. Decision
    // changes and purchase candidates add to this; step 7's acceptance run measures them.
    let per_day = 2 * busy * RATE * DAY_S / 1000;
    println!(
        "write volume: {busy} log bytes per 1,000 updates over {seconds} s; {per_checkpoint} \
         log bytes per checkpoint ({sparse} checkpoints); a decision change {change} log bytes; \
         projected {per_day} bytes a day at {RATE}/s while the decision is unchanged, \
         leaving room for {} decision \
         changes a day",
        (BUDGET - per_day.min(BUDGET)) / (2 * change)
    );
    assert!(per_day < BUDGET, "{per_day} bytes a day");
    assert!(
        2 * per_checkpoint * DAY_S < BUDGET,
        "{per_checkpoint} bytes per checkpoint"
    );
    assert_eq!(driver.summary.control_state, "active");

    // A rule that holds while every purchase is refused, here for funds, as quotes move.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = short_of_funds(&engine, true);
    let from = open(1) + 1000;
    atomic_ask(&mut driver, from, 1, "39", 1, from + 10_000);
    let started = std::time::Instant::now();
    let refused = logged_during(&path, || {
        for i in 0..1000 {
            let at = from + 1 + i * spacing;
            let ask = ["38", "37", "36"][i as usize % 3];
            atomic_ask(&mut driver, at, 1, ask, i + 2, at + 10_000);
        }
    });
    let per_day = 2 * refused * RATE * DAY_S / 1000;
    println!(
        "refused purchases: {refused} log bytes per 1,000 updates in {:?}; projected {per_day} \
         bytes a day at {RATE}/s",
        started.elapsed()
    );
    assert!(per_day < BUDGET, "{per_day} bytes a day while refused");
    let history = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap();
    assert_eq!(history.markets[0].reason, "insufficient_funds");
    assert_eq!(history.markets[0].attempt_count, "0");
}

/// Issue #99 step 4: a rule waits only for the inputs it reads. Coinbase is disconnected from
/// `open + 5500` until it reconnects at `open + 8000`; the YES ask stays current throughout and
/// is buyable from `ask_from`. Each case returns when its rule first bought (ms after open).
fn bought_after_a_coinbase_gap(case: &str) -> Option<u64> {
    let o = open(0);
    let (gap_from, gap_to) = (o + 5500, o + 8000);
    let compare = |reference: &str, value: &str| serde_json::json!({"type":"compare","left":{"reference":reference},"comparison":"at_least","right":{"value":value,"unit":"usd_per_btc"}});
    let ask = serde_json::json!({"type":"compare","left":{"reference":"ask"},"comparison":"less_than","right":{"value":"50","unit":"contract_cents"}});
    let all = |condition: serde_json::Value| serde_json::json!({"type":"all","conditions":[condition, ask]});
    let mut measurements = serde_json::json!([]);
    let options = match case {
        "hold" => vec![all(
            serde_json::json!({"type":"held_for","condition":compare("coinbase","90000"),"duration_seconds":10}),
        )],
        "rolling" => {
            measurements = serde_json::json!([{"id":"average","operation":"rolling_average","of":{"reference":"coinbase"},"lookback_seconds":3}]);
            vec![all(compare("average", "90000"))]
        }
        "crossing" => vec![all(
            serde_json::json!({"type":"crossed_above","left":{"reference":"coinbase"},"right":{"value":"90000","unit":"usd_per_btc"}}),
        )],
        "confirmation" => vec![all(
            serde_json::json!({"type":"confirmed_updates","condition":compare("coinbase","90000"),"count":4,"count_input":"coinbase"}),
        )],
        "current" => vec![all(compare("coinbase", "90000"))],
        // The preferred option reads Coinbase; the fallback reads only the ask.
        _ => vec![all(compare("coinbase", "1000000")), ask.clone()],
    };
    let document = serde_json::json!({"format":2,"name":"Waits only for what it reads","inputs":[
        {"id":"ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"},
        {"id":"coinbase","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}
    ],"measurements":measurements,"purchase_options":options.into_iter().enumerate().map(|(i, when)| serde_json::json!({"id":format!("option{i}"),"side":{"type":"fixed","side":"yes"},"when":when})).collect::<Vec<_>>()});
    let coinbase_at = |t: u64| -> Option<&str> {
        if case == "never" || (gap_from..gap_to).contains(&t) {
            return None;
        }
        Some(match case {
            "crossing" if t <= o + 5000 || t == o + 12_000 => "89000",
            "crossing" => "91000",
            "confirmation" if t <= o + 3000 => "89000",
            "current" if t == gap_to || t == gap_to + 1000 => "89000",
            "current" => "91000",
            _ => "90000",
        })
    };
    let ask_from = match case {
        "rolling" => o + 9000,
        "current" | "unrelated" => o + 6000,
        _ => o + 1000,
    };

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &document.to_string());
    let mut driver = Driver::from_start(&engine, start);
    let connection = |driver: &mut Driver, at: u64, provider, state| {
        let token = driver.context.tokens[if provider == src::Provider::Kalshi {
            src::Stream::Book
        } else {
            src::Stream::Coinbase
        } as usize];
        driver.source(
            at,
            src::SourceEvent::Connection {
                provider,
                token,
                state,
            },
        );
    };
    let mut number = 0;
    let mut coinbase = |driver: &mut Driver, at: u64, v: &str, from: Option<u64>| {
        let binding = find(
            &engine.paper_catalog(driver.context.run_id).unwrap(),
            "coinbase",
            None,
        );
        number += 1;
        driver.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Coinbase,
                token: driver.context.tokens[src::Stream::Coinbase as usize],
                coverage: from
                    .map(|from| rules::CoverageFact {
                        binding_id: binding.binding_id,
                        start_ms: from,
                        end_ms: at,
                    })
                    .into_iter()
                    .collect(),
                updates: vec![value(
                    binding,
                    rules::RuleUnit::UsdPerBtc,
                    v,
                    from.map(|_| number),
                    at + 10_000,
                )],
            },
        );
    };
    connection(&mut driver, 0, src::Provider::Kalshi, src::Connection::Open);
    connection(
        &mut driver,
        0,
        src::Provider::Coinbase,
        src::Connection::Open,
    );
    register(&mut driver, 0, 0);
    if let Some(v) = coinbase_at(0) {
        coinbase(&mut driver, 0, v, None);
    }
    asks(&mut driver, o - 1, 0, "60", "60", None);
    driver.source(
        o,
        src::SourceEvent::Boundary {
            market_id: market(0),
        },
    );
    let mut previous = 0;
    for second in 1..=25 {
        let t = o + second * 1000;
        if t == gap_from + 500 {
            connection(
                &mut driver,
                gap_from,
                src::Provider::Coinbase,
                src::Connection::Disconnected,
            );
        }
        if t == gap_to {
            connection(
                &mut driver,
                t,
                src::Provider::Coinbase,
                src::Connection::Open,
            );
        }
        if let Some(v) = coinbase_at(t) {
            coinbase(&mut driver, t, v, (t != gap_to).then_some(previous));
            previous = t;
        }
        let yes = if t >= ask_from { "40" } else { "60" };
        asks(&mut driver, t, 0, yes, "60", Some(second));
        let book = Book {
            side: rules::Side::Yes,
            binding_id: binding(&driver, 0, rules::Side::Yes).binding_id,
            ask: price(yes),
            ..no_book(&driver, t, 0, second)
        };
        driver.input(t, Payload::Book(book));
        let receipt = engine
            .paper_history(Some(driver.context.run_id), None)
            .unwrap()
            .markets
            .remove(0);
        assert!(receipt.participated, "{case}");
        if let Some(at) = receipt.attempt_virtual_ms {
            assert_eq!(receipt.filled_quantity.as_deref(), Some("10"), "{case}");
            return Some(at.parse::<u64>().unwrap() - o);
        }
    }
    None
}

/// A rule that does not read the missing input fires through the gap, and when that input never
/// arrives at all.
#[test]
fn a_rule_fires_while_an_input_it_does_not_read_is_missing() {
    assert_eq!(bought_after_a_coinbase_gap("unrelated"), Some(6000));
    assert_eq!(bought_after_a_coinbase_gap("never"), Some(1000));
}

/// A gap in a condition's own input resets it: each would have bought earlier had it kept its
/// state across the gap (hold at 10 s, rolling average at 9 s, crossing at 9 s, confirmation at
/// 10 s).
#[test]
fn a_gap_in_its_own_input_resets_holds_crossings_counts_and_rolling_windows() {
    // Ten seconds of fresh evidence after the reconnect at 8 s.
    assert_eq!(bought_after_a_coinbase_gap("hold"), Some(18_000));
    // Unusable until the gap's cells leave the three-second window.
    assert_eq!(bought_after_a_coinbase_gap("rolling"), Some(11_000));
    // 89000 before the gap and 91000 after it is no crossing; 89000 then 91000 at 13 s is.
    assert_eq!(bought_after_a_coinbase_gap("crossing"), Some(13_000));
    // Two confirmations before the gap are lost: four more after it, from 9 s.
    assert_eq!(bought_after_a_coinbase_gap("confirmation"), Some(12_000));
}

/// A rule reading the missing input does not fire during the gap (its last value qualified and
/// the ask did from 6 s), nor on that earlier value once reconnected: only on 91000 at 10 s.
#[test]
fn a_rule_reading_the_missing_input_waits_for_fresh_values() {
    assert_eq!(bought_after_a_coinbase_gap("current"), Some(10_000));
}

/// A YES ask sent again by initializing it: its book may carry 0 or exactly the observation
/// number this run's source state holds for the binding (issue #99 step 4).
fn initialized_ask(driver: &Driver, at: u64, number: u64) -> Input {
    let ask = binding(driver, 0, rules::Side::Yes);
    Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms: at,
        payload: Payload::SourceBook {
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
                    updates: vec![src::BindingUpdate {
                        binding: ask.clone(),
                        unit: rules::RuleUnit::ContractCents,
                        value: Some(src::ValueUpdate::Initialize(price("40"))),
                        valid_until_ms: Some(at + 10_000),
                    }],
                    coverage: vec![],
                },
            },
            books: vec![Book {
                source_market_id: market(0),
                source_contract_id: "contract-0".into(),
                side: rules::Side::Yes,
                binding_id: ask.binding_id,
                source_generation: 0,
                value_transaction: 0,
                observation_number: number,
                ask: price("40"),
                available_millionths: 10_000_000,
                accepted_ms: at,
                valid_until_ms: at + 10_000,
            }],
        },
    }
}

#[test]
fn a_resent_quote_keeps_only_the_observation_number_the_engine_holds() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = observed(&engine);
    start.strategy_version_id = save(&engine, &waiting_rules(false, false, 900));
    let mut driver = Driver::from_start(&engine, start);
    wait_for_open(&mut driver, "60", true);
    opening_reference(&mut driver, open(0) + 500);
    asks(&mut driver, open(0) + 1000, 0, "60", "60", Some(3));
    for wrong in [2, 4] {
        let refused = engine
            .paper_input(initialized_ask(&driver, open(0) + 2000, wrong))
            .unwrap_err();
        assert_eq!(refused.code, "unavailable_evidence", "{wrong}");
    }
    // Refused at admission as before: the run carries on.
    assert_ne!(
        engine
            .paper_summary(driver.context.run_id)
            .unwrap()
            .control_state,
        "stopped"
    );
    let accepted = initialized_ask(&driver, open(0) + 2000, 3);
    driver.input(open(0) + 2000, accepted.payload);
    let receipt = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap()
        .markets
        .remove(0);
    assert_eq!(receipt.filled_quantity.as_deref(), Some("10"));
    assert_eq!(
        receipt.attempt_virtual_ms,
        Some((open(0) + 2000).to_string())
    );
}
