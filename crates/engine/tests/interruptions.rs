//! Feed interruptions through the public paper interface (issue #9): source loss and reconnect,
//! stale results, bursts, silence and clock jumps. Time comes only from these inputs.
use metten_engine::paper::*;
use metten_engine::strategy::Decimal;
use metten_engine::{Engine, StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
use rules::Side::{No, Yes};
use std::path::Path;
fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
#[path = "support/paper.rs"]
mod fixture;
use fixture::{Driver, go, saved, scenario};

const CURRENT: &str = "KXBTC15M-PAPER-CURRENT";
const NEXT: &str = "KXBTC15M-PAPER-NEXT";

fn attempts(path: &Path) -> Vec<(String, String, i64, i64)> {
    rusqlite::Connection::open(path)
        .unwrap()
        .prepare(
            "SELECT state,side,quantity,filled_quantity FROM paper_attempts ORDER BY attempt_id",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}
/// Every recorded checkpoint latch in the run: (market, side, virtual ms).
fn latches(engine: &Engine, run: i64) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    for market in engine.paper_history(Some(run), None).unwrap().markets {
        let id = market.paper_market_id.parse().unwrap();
        let mut cursor = None;
        loop {
            let page = engine.paper_evidence(run, id, cursor).unwrap();
            for record in page.evidence {
                if record.witness["kind"] == "checkpoint_latch" {
                    found.push((
                        market.source_market_id.clone(),
                        record.witness["side"].as_str().unwrap().to_string(),
                        record.witness["evaluated_at_ms"]
                            .as_str()
                            .unwrap()
                            .to_string(),
                    ));
                }
            }
            cursor = page.next_cursor.map(|c| c.parse().unwrap());
            if cursor.is_none() {
                break;
            }
        }
    }
    found
}
fn participated(engine: &Engine, run: i64) -> Vec<String> {
    engine
        .paper_history(Some(run), None)
        .unwrap()
        .markets
        .into_iter()
        .map(|m| m.source_market_id)
        .collect()
}
fn envelope(at: u64, frontier: u64, event: src::SourceEvent) -> Payload {
    Payload::Source(src::Envelope {
        clock: src::Clock {
            at_ms: at,
            receipt_ms: at,
            received_through_ms: at,
            completed_frontier_ms: frontier,
        },
        provider_identity: None,
        provider_time_utc: None,
        event,
    })
}
/// The next input for this driver, without submitting it.
fn next(driver: &Driver, at: u64, payload: Payload) -> Input {
    Input {
        context: driver.context,
        ordinal: driver.ordinal + 1,
        virtual_ms: at,
        payload,
    }
}
fn frontier(driver: &Driver) -> u64 {
    driver.summary.last_evaluated_through_ms.parse().unwrap()
}
fn kalshi(driver: &mut Driver, at: u64, state: src::Connection) {
    driver.source(
        at,
        src::SourceEvent::Connection {
            provider: src::Provider::Kalshi,
            token: driver.context.tokens[src::Stream::Book as usize],
            state,
        },
    );
}
fn verify(driver: &mut Driver, at: u64, market: &str) {
    driver.source(
        at,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: market.into(),
            verified: true,
        },
    );
}
/// YES/NO asks for one market whose bindings are `yes_id` and `yes_id + 1`.
#[allow(clippy::too_many_arguments)]
fn update(
    market: &str,
    contract: &str,
    yes_id: u32,
    yes: &str,
    no: &str,
    number: Option<u64>,
    valid_until: u64,
) -> Vec<src::BindingUpdate> {
    [(yes_id, Yes, yes), (yes_id + 1, No, no)]
        .map(|(id, side, value)| src::BindingUpdate {
            binding: rules::BindingDescriptor {
                binding_id: id,
                input_id: "selected_side_ask".into(),
                scope: rules::BindingScope::Contract {
                    market_id: market.into(),
                    contract_id: contract.into(),
                    side,
                },
            },
            unit: rules::RuleUnit::ContractCents,
            value: Some(match number {
                Some(number) => src::ValueUpdate::Observation {
                    number,
                    value: price(value),
                },
                None => src::ValueUpdate::Initialize(price(value)),
            }),
            valid_until_ms: Some(valid_until),
        })
        .to_vec()
}
fn coverage(binding_id: u32) -> rules::CoverageFact {
    rules::CoverageFact {
        binding_id,
        start_ms: 0,
        end_ms: 61000,
    }
}
fn send(driver: &mut Driver, at: u64, updates: Vec<src::BindingUpdate>) {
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
/// Kalshi loss at `lost`, then a new connection, fresh asks and reverified metadata at `back`.
fn reconnect(driver: &mut Driver, lost: u64, back: u64, market: &str, contract: &str, yes_id: u32) {
    kalshi(driver, lost, src::Connection::Disconnected);
    kalshi(driver, back, src::Connection::Open);
    send(
        driver,
        back,
        update(market, contract, yes_id, "50", "70", None, 2000000),
    );
    verify(driver, back, market);
}
/// Two consecutive windows that both open after Go, so a run can enter the first one.
fn two_windows(engine: &Engine) -> Start {
    let mut start = scenario(saved(engine));
    start.scenario_revision = OBSERVED_REVISION.into();
    start.markets = ["A", "B"]
        .iter()
        .enumerate()
        .map(|(index, name)| rules::MarketDescriptor {
            series_id: "btc15m".into(),
            market_id: format!("KXBTC15M-PAPER-{name}"),
            contract_id: format!("paper-{}", name.to_lowercase()),
            open_ms: 1000 + 900000 * index as i64,
            close_ms: 901000 + 900000 * index as i64,
        })
        .collect();
    start.settlement_manifest.clear();
    start
}
fn enter_a(driver: &mut Driver) {
    kalshi(driver, 0, src::Connection::Open);
    verify(driver, 0, "KXBTC15M-PAPER-A");
    verify(driver, 0, "KXBTC15M-PAPER-B");
    let mut initial = update("KXBTC15M-PAPER-A", "paper-a", 1, "35", "70", None, 2000000);
    initial.extend(update(
        "KXBTC15M-PAPER-B",
        "paper-b",
        3,
        "50",
        "70",
        None,
        2000000,
    ));
    send(driver, 0, initial);
    driver.source(
        1000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-A".into(),
        },
    );
}
fn book_a(driver: &Driver, number: u64, at: u64) -> Book {
    Book {
        source_market_id: "KXBTC15M-PAPER-A".into(),
        source_contract_id: "paper-a".into(),
        binding_id: 2,
        observation_number: number,
        accepted_ms: at,
        valid_until_ms: 2000000,
        ..driver.side_book(No, "25", number, at, 10_000_000)
    }
}

fn buy_a(driver: &mut Driver, available: u64) {
    send(
        driver,
        61000,
        update(
            "KXBTC15M-PAPER-A",
            "paper-a",
            1,
            "80",
            "25",
            Some(1),
            2000000,
        ),
    );
    let mut book = book_a(driver, 1, 61000);
    book.available_millionths = available;
    driver.input(61000, Payload::Book(book));
}

fn a_settlement(winner: rules::Side, available_ms: u64) -> SettlementManifestEntry {
    SettlementManifestEntry {
        source_market_id: "KXBTC15M-PAPER-A".into(),
        source_contract_id: "paper-a".into(),
        close_ms: 901000,
        outcome_id: "a-final".into(),
        winning_side: winner,
        available_ms,
    }
}

#[test]
fn earlier_qualification_cannot_override_an_unsettled_holding() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut start = two_windows(&engine);
    let mut prior = scenario(start.strategy_version_id);
    prior.scenario_revision = start.scenario_revision.clone();
    let prior_settlement = prior.settlement_manifest[0].clone();
    let mut driver = Driver::from_start(&engine, prior);
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(4_000_000)));
    driver.input(901000, Payload::Settlement(prior_settlement));
    // An observed run continues until stopped; this one stops after its market.
    engine
        .paper_control(driver.context.run_id, Control::StopAfterMarket)
        .unwrap();
    driver.input(901000, Payload::Advance);
    let proof = engine
        .paper_qualification(start.strategy_version_id)
        .unwrap()
        .unwrap();
    assert_eq!(proof.run_id, driver.summary.run_id);

    start.start_uuid.replace_range(35.., "2");
    start.go_utc_ms += 900000;
    start.auto_transition = true;
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 100 * DOLLAR,
        profit_target: None,
        resume_next_day: false,
    });
    let late = a_settlement(Yes, 901001);
    start.settlement_manifest.push(late.clone());
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    engine.paper_control(run, Control::Pause).unwrap();
    enter_a(&mut driver);
    assert!(driver.summary.transition_market.is_none());
    driver.context = engine
        .paper_control(run, Control::Resume)
        .unwrap()
        .context
        .unwrap();
    buy_a(&mut driver, 4_000_000);
    assert!(driver.summary.pending_holdings);
    driver.source(
        901000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        },
    );
    assert_eq!(driver.summary.control_state, "active");
    assert!(driver.summary.transition_market.is_none());
    driver.input(901001, Payload::Settlement(late));
    assert!(!driver.summary.pending_holdings);
    assert!(driver.summary.transition_market.is_none());
}

#[test]
fn conflicting_settlement_revokes_paper_qualification() {
    assert_settlement_conflict(
        Some(DailyLimits {
            maximum_loss: 100 * DOLLAR,
            profit_target: None,
            resume_next_day: false,
        }),
        false,
    );
}

#[test]
fn conflicting_settlement_revokes_qualification_without_daily_limits() {
    assert_settlement_conflict(None, false);
}

#[test]
fn later_settlement_conflict_preserves_earlier_paper_qualification() {
    assert_settlement_conflict(
        Some(DailyLimits {
            maximum_loss: 100 * DOLLAR,
            profit_target: None,
            resume_next_day: false,
        }),
        true,
    );
}

fn assert_settlement_conflict(limits: Option<DailyLimits>, dispute_later: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut start = two_windows(&engine);
    let version = start.strategy_version_id;
    start.settings.limits = limits;
    let settlement = a_settlement(Yes, 901000);
    let disputed = if dispute_later {
        SettlementManifestEntry {
            source_market_id: "KXBTC15M-PAPER-B".into(),
            source_contract_id: "paper-b".into(),
            close_ms: 1801000,
            outcome_id: "b-final".into(),
            available_ms: 1801000,
            ..settlement.clone()
        }
    } else {
        settlement.clone()
    };
    start.settlement_manifest.push(settlement.clone());
    if dispute_later {
        start.settlement_manifest.push(disputed.clone());
    }
    let mut driver = Driver::from_start(&engine, start);
    enter_a(&mut driver);
    buy_a(&mut driver, 4_000_000);
    driver.input(901000, Payload::Settlement(settlement));
    let proof = engine.paper_qualification(version).unwrap().unwrap();
    assert_eq!(proof.market_id, "KXBTC15M-PAPER-A");
    if dispute_later {
        // A supplied result conflicts only with one recorded for a holding: B is entered at its
        // opening, remembers YES, buys NO at 25 and settles with its final result.
        driver.source(
            901000,
            src::SourceEvent::Boundary {
                market_id: "KXBTC15M-PAPER-B".into(),
            },
        );
        send(
            &mut driver,
            911000,
            update(
                "KXBTC15M-PAPER-B",
                "paper-b",
                3,
                "35",
                "70",
                Some(1),
                2000000,
            ),
        );
        send(
            &mut driver,
            962000,
            update(
                "KXBTC15M-PAPER-B",
                "paper-b",
                3,
                "80",
                "25",
                Some(2),
                2000000,
            ),
        );
        let book = Book {
            source_market_id: "KXBTC15M-PAPER-B".into(),
            source_contract_id: "paper-b".into(),
            binding_id: 4,
            ..book_a(&driver, 2, 962000)
        };
        driver.input(962000, Payload::Book(book));
        driver.input(1801000, Payload::Settlement(disputed.clone()));
        assert!(!driver.summary.pending_holdings);
    }

    let conflict = SettlementManifestEntry {
        winning_side: No,
        ..disputed
    };
    let input = next(
        &driver,
        conflict.available_ms,
        Payload::Settlement(conflict),
    );
    let (code, state) = if limits.is_some() {
        ("report_conflict", "unresolved")
    } else {
        ("input_conflict", "stopped")
    };
    assert_eq!(engine.paper_input(input).unwrap_err().code, code);
    let summary = engine.paper_summary(driver.context.run_id).unwrap();
    assert_eq!(summary.control_state, state);
    assert_eq!(summary.error_code.as_deref(), Some(code));
    let expected = dispute_later.then_some(proof);
    assert_eq!(engine.paper_qualification(version).unwrap(), expected);

    drop(engine);
    let engine = Engine::open(&path).unwrap();
    assert_eq!(engine.paper_qualification(version).unwrap(), expected);
}

struct ConflictingFill(Box<dyn Venue>);

impl Venue for ConflictingFill {
    fn submit(&mut self, order: &Order) -> Option<Fill> {
        if order.source_market_id == "KXBTC15M-PAPER-B" {
            Some(Fill::Zero {
                available_millionths: order.available_millionths,
            })
        } else {
            self.0.submit(order)
        }
    }

    fn lookup(&mut self, id: &str) -> Option<(Order, Fill)> {
        if let Some(first) = id.strip_suffix("-2") {
            // For the seeded retry, the venue contradicts its request with the first order.
            return self.0.lookup(&format!("{first}-1"));
        }
        self.0.lookup(id)
    }
}

#[test]
fn later_fill_conflict_preserves_earlier_paper_qualification() {
    assert_fill_conflict(true);
}

#[test]
fn conflicting_fill_revokes_qualification_for_its_own_market() {
    assert_fill_conflict(false);
}

fn assert_fill_conflict(dispute_later: bool) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open_with_venue(&path, |venue| Box::new(ConflictingFill(venue))).unwrap();
    let mut start = two_windows(&engine);
    let version = start.strategy_version_id;
    let settlement = a_settlement(Yes, 901000);
    start.settlement_manifest.push(settlement.clone());
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    enter_a(&mut driver);
    buy_a(&mut driver, 4_000_000);
    driver.input(901000, Payload::Settlement(settlement));
    let proof = engine.paper_qualification(version).unwrap().unwrap();
    assert_eq!(proof.market_id, "KXBTC15M-PAPER-A");

    if dispute_later {
        let market = "KXBTC15M-PAPER-B";
        send(
            &mut driver,
            901000,
            update(market, "paper-b", 3, "35", "70", Some(1), 2000000),
        );
        driver.source(
            901000,
            src::SourceEvent::Boundary {
                market_id: market.into(),
            },
        );
        send(
            &mut driver,
            961000,
            update(market, "paper-b", 3, "80", "25", Some(2), 2000000),
        );
        let error = engine
            .paper_input(next(
                &driver,
                961000,
                Payload::Book(Book {
                    source_market_id: market.into(),
                    source_contract_id: "paper-b".into(),
                    binding_id: 4,
                    valid_until_ms: 2000000,
                    ..driver.side_book(No, "25", 2, 961000, 10_000_000)
                }),
            ))
            .unwrap_err();
        assert_eq!(error.code, "report_conflict");
    } else {
        // Normal settlement waits for a retry. Seed one against the settled market to exercise
        // qualification's fail-closed behavior when the retained facts contradict each other.
        rusqlite::Connection::open(&path).unwrap().execute_batch(
            "INSERT INTO paper_attempts(run_id,paper_market_id,proposal_ordinal,side,quantity,price,
               available_millionths,evidence_identity,intent_virtual_ms,reserved,dispatched_virtual_ms,state)
             SELECT run_id,paper_market_id,2,side,quantity-filled_quantity,price,
               available_millionths,evidence_identity,62000,150000000,62000,'dispatched'
             FROM paper_attempts;
             UPDATE paper_runs SET reserved=150000000;"
        ).unwrap();
        engine.stop_and_save().unwrap();
    }
    let summary = engine.paper_summary(run).unwrap();
    assert_eq!(summary.control_state, "unresolved");
    assert_eq!(summary.error_code.as_deref(), Some("report_conflict"));
    let expected = dispute_later.then_some(proof);
    assert_eq!(engine.paper_qualification(version).unwrap(), expected);
    drop(engine);
    let engine = Engine::open_with_venue(&path, |venue| Box::new(ConflictingFill(venue))).unwrap();
    assert_eq!(engine.paper_qualification(version).unwrap(), expected);
    if dispute_later {
        // Without the disputed attempt's identity the same report conflict blocks the run.
        rusqlite::Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DELETE FROM paper_attempts WHERE state='dispatched';
                 UPDATE paper_runs SET reserved=0;",
            )
            .unwrap();
        assert!(engine.paper_qualification(version).unwrap().is_none());
    }
}

#[test]
fn settled_qualification_survives_an_error_in_a_later_market() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut start = two_windows(&engine);
    let version = start.strategy_version_id;
    let settlement = a_settlement(Yes, 901000);
    start.settlement_manifest.push(settlement.clone());
    let mut driver = Driver::from_start(&engine, start);
    enter_a(&mut driver);
    buy_a(&mut driver, 4_000_000);
    driver.input(901000, Payload::Settlement(settlement));
    let proof = engine.paper_qualification(version).unwrap().unwrap();
    assert_eq!(proof.market_id, "KXBTC15M-PAPER-A");
    driver.source(
        901000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        },
    );
    let invalid_book = Book {
        binding_id: 999,
        ..book_a(&driver, 1, 901001)
    };
    let input = next(&driver, 901001, Payload::Book(invalid_book));
    assert_eq!(
        engine.paper_input(input).unwrap_err().code,
        "unavailable_evidence"
    );
    let stopped = engine.paper_summary(driver.context.run_id).unwrap();
    assert_eq!(stopped.control_state, "stopped");
    assert_eq!(stopped.error_code.as_deref(), Some("unavailable_evidence"));
    assert_eq!(
        engine.paper_qualification(version).unwrap(),
        Some(proof.clone())
    );
    drop(engine);
    let engine = Engine::open(&path).unwrap();
    assert_eq!(engine.paper_qualification(version).unwrap(), Some(proof));
}

/// A paper run that reaches its daily profit target and is then ended by the engine on an error,
/// with its start for the next run and that day's account.
fn profit_then_error(engine: &Engine) -> (Start, i64, DailyRisk) {
    let mut start = two_windows(engine);
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 100 * DOLLAR,
        profit_target: Some(DOLLAR),
        resume_next_day: false,
    });
    let settlement = a_settlement(No, 901000);
    start.settlement_manifest.push(settlement.clone());
    let mut driver = Driver::from_start(engine, start.clone());
    enter_a(&mut driver);
    buy_a(&mut driver, 4_000_000);
    driver.input(901000, Payload::Settlement(settlement));
    let risk = driver.summary.daily_risk.clone().unwrap();
    assert_eq!(risk.stop_reason.as_deref(), Some("daily_profit"));
    fail(&driver, 901001);
    start.settlement_manifest.clear();
    (start, driver.context.run_id, risk)
}
/// The engine ends `driver`'s run on an error: a book for a binding the run does not have.
fn fail(driver: &Driver, at: u64) {
    let invalid_book = Book {
        binding_id: 999,
        ..book_a(driver, 2, at)
    };
    assert!(
        driver
            .engine
            .paper_input(next(driver, at, Payload::Book(invalid_book)))
            .is_err()
    );
    let run = driver.engine.paper_summary(driver.context.run_id).unwrap();
    assert_eq!(run.control_state, "stopped");
}
fn again(mut start: Start, number: u8, continues: Option<i64>) -> Start {
    start.start_uuid = format!("00000000-0000-4000-8000-00000000000{number}");
    start.continues = continues;
    start
}

/// Issue #99 decision 4: a paper run that continues the run the engine stopped, the same UTC
/// day, keeps that day's results and stop instead of a fresh daily limit; so does a run that
/// continues that one in turn.
#[test]
fn a_paper_run_restarted_the_same_utc_day_keeps_the_daily_stop() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let (start, first_run, first) = profit_then_error(&engine);
    let second = Driver::from_start(&engine, again(start.clone(), 2, Some(first_run)));
    assert_ne!(second.context.run_id, first_run);
    let risk = second.summary.daily_risk.clone().unwrap();
    assert_eq!(risk.utc_day, first.utc_day);
    assert_eq!(risk.settled_net, first.settled_net);
    assert_eq!(risk.stop_reason.as_deref(), Some("daily_profit"));
    fail(&second, 1000);
    let third = Driver::from_start(&engine, again(start, 3, Some(second.context.run_id)));
    let risk = third.summary.daily_risk.unwrap();
    assert_eq!(risk.settled_net, first.settled_net);
    assert_eq!(risk.stop_reason.as_deref(), Some("daily_profit"));
}

/// A run that continues none, such as a window run, a `--paper-check` run or a new
/// `--paper-run` command, keeps its own daily account: an earlier run's stop the same UTC day
/// does not block it.
#[test]
fn a_new_paper_run_the_same_utc_day_keeps_its_own_daily_account() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let (start, _, first) = profit_then_error(&engine);
    let risk = Driver::from_start(&engine, again(start, 2, None))
        .summary
        .daily_risk
        .unwrap();
    assert_eq!(risk.utc_day, first.utc_day);
    assert_eq!(risk.settled_net, "0");
    assert_eq!(risk.stop_reason, None);
}

/// The shared account is still a UTC day: a run continuing the stopped one after midnight starts
/// the new day with nothing settled and no stop.
#[test]
fn a_paper_run_restarted_after_midnight_starts_a_fresh_day() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let (mut start, first_run, first) = profit_then_error(&engine);
    let day: i64 = first.utc_day.parse().unwrap();
    start.go_utc_ms = (day + 1) * 86_400_000;
    let risk = Driver::from_start(&engine, again(start, 2, Some(first_run)))
        .summary
        .daily_risk
        .unwrap();
    assert_eq!(risk.utc_day, (day + 1).to_string());
    assert_eq!(risk.settled_net, "0");
    assert_eq!(risk.stop_reason, None);
}

/// A run continues only this workspace's latest paper run, once it has stopped; anything else is
/// refused with its reason and starts nothing.
#[test]
fn a_continued_run_must_be_this_workspaces_latest_stopped_paper_run() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let start = two_windows(&engine);
    let mut start = again(start, 1, None);
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 100 * DOLLAR,
        profit_target: None,
        resume_next_day: false,
    });
    let refused = |start: Start| engine.paper_start(go(start)).unwrap_err().code;
    // A run id this workspace never had, such as one from another workspace.
    assert_eq!(
        refused(again(start.clone(), 2, Some(7))),
        "continued_run_unknown"
    );
    let first = Driver::from_start(&engine, start.clone());
    // An unresolved run is refused the same way (`paper_run_never_restarts_an_unresolved_run`).
    assert_eq!(
        refused(again(start.clone(), 2, Some(first.context.run_id))),
        "continued_run_not_stopped"
    );
    fail(&first, 1000);
    let second = Driver::from_start(&engine, again(start.clone(), 2, None));
    fail(&second, 1000);
    assert_eq!(
        refused(again(start.clone(), 3, Some(first.context.run_id))),
        "continued_run_not_latest"
    );
    // A continued run never moves to live: its live check would read the paper chain's account.
    let mut transition = again(start.clone(), 3, Some(second.context.run_id));
    transition.auto_transition = true;
    assert_eq!(refused(transition), "range");
    // Without daily limits there is no account to continue.
    let mut unlimited = again(start, 3, Some(second.context.run_id));
    unlimited.settings.limits = None;
    assert_eq!(refused(unlimited), "range");
    assert_eq!(
        engine.paper_latest().unwrap().unwrap().run_id,
        second.context.run_id.to_string()
    );
}

/// A schema-8 workspace, from before runs could continue another's daily account, opens as the
/// current schema with its records and daily accounts unchanged, and its runs can then be continued.
#[test]
fn a_schema_eight_workspace_upgrades_and_keeps_its_daily_accounts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let (start, first_run, first) = profit_then_error(&engine);
    let before = engine.paper_summary(first_run).unwrap();
    drop(engine);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("DROP VIEW paper_unconfirmed; DROP TRIGGER paper_attempt_after_exit; DROP TABLE paper_exits;
        ALTER TABLE paper_venue_orders DROP COLUMN action;
        ALTER TABLE run_risk DROP COLUMN account_since; PRAGMA user_version=8;")
        .unwrap();
    drop(db);

    let engine = Engine::open(&path).unwrap();
    let after = engine.paper_summary(first_run).unwrap();
    assert_eq!(after.cash, before.cash);
    assert_eq!(after.history_revision, before.history_revision);
    assert_eq!(after.daily_risk.unwrap().stop_reason, first.stop_reason);
    let risk = Driver::from_start(&engine, again(start, 2, Some(first_run)))
        .summary
        .daily_risk
        .unwrap();
    assert_eq!(risk.settled_net, first.settled_net);
    drop(engine);
    let db = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 10);
}

#[test]
fn daily_stop_resumes_only_at_a_full_opening_next_utc_day() {
    const MIDNIGHT: i64 = 20_779 * 86_400_000;
    for exact in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = two_windows(&engine);
        let version = start.strategy_version_id;
        // In the exact case B opens at midnight. Otherwise B opens a second earlier.
        start.go_utc_ms = MIDNIGHT - 902_000;
        if exact {
            start.markets[1].open_ms += 1000;
            start.markets[1].close_ms += 1000;
        }
        start.auto_transition = true;
        start.settings.limits = Some(DailyLimits {
            maximum_loss: 100 * DOLLAR,
            profit_target: Some(DOLLAR),
            resume_next_day: true,
        });
        let settlement = a_settlement(No, 901000);
        start.settlement_manifest.push(settlement.clone());
        let mut driver = Driver::from_start(&engine, start);
        enter_a(&mut driver);
        buy_a(&mut driver, 4_000_000);
        driver.input(901000, Payload::Settlement(settlement));
        assert!(engine.paper_qualification(version).unwrap().is_some());
        assert!(
            driver
                .summary
                .daily_risk
                .as_ref()
                .unwrap()
                .stop_reason
                .is_some()
        );
        let boundary = || src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        };
        if !exact {
            // A source timestamp at the opening cannot disguise a later input as that opening.
            let mistimed = next(
                &driver,
                902000,
                envelope(901000, frontier(&driver), boundary()),
            );
            assert_eq!(engine.paper_input(mistimed).unwrap_err().code, "range");
        }
        driver.source(902000, boundary());
        assert_eq!(
            driver.summary.transition_market.as_deref(),
            exact.then_some("KXBTC15M-PAPER-B")
        );
        assert_eq!(
            participated(&engine, driver.context.run_id).contains(&"KXBTC15M-PAPER-B".into()),
            exact
        );
    }
}

fn authorize_after_a_purchase(engine: &Engine) -> Start {
    let mut start = two_windows(engine);
    let settlement = a_settlement(Yes, 901000);
    start.settlement_manifest.push(settlement.clone());
    let mut prior = Driver::from_start(engine, start.clone());
    enter_a(&mut prior);
    buy_a(&mut prior, 4_000_000);
    engine
        .paper_control(prior.context.run_id, Control::StopAfterMarket)
        .unwrap();
    prior.input(901000, Payload::Settlement(settlement));
    prior.input(901000, Payload::Advance);
    assert_eq!(prior.summary.control_state, "stopped");
    assert_eq!(
        engine
            .paper_qualification(start.strategy_version_id)
            .unwrap()
            .unwrap()
            .run_id,
        prior.summary.run_id
    );
    start.start_uuid.replace_range(35.., "2");
    start.go_utc_ms += 900000;
    start.settlement_manifest.clear();
    start.auto_transition = true;
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 100 * DOLLAR,
        profit_target: None,
        resume_next_day: false,
    });
    start
}

#[test]
fn qualified_version_cannot_transition_on_the_builtin_example() {
    for builtin in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = authorize_after_a_purchase(&engine);
        if builtin {
            let example = scenario(start.strategy_version_id);
            start.scenario_revision = example.scenario_revision;
            start.markets = example.markets;
            start.settlement_manifest = example.settlement_manifest;
        }
        let mut driver = Driver::from_start(&engine, start);
        if builtin {
            driver.enter();
        } else {
            enter_a(&mut driver);
        }
        assert_eq!(driver.summary.control_state, "active");
        assert_eq!(
            driver.summary.transition_market.as_deref(),
            (!builtin).then_some("KXBTC15M-PAPER-A")
        );
    }
}

#[test]
fn fresh_go_cannot_record_an_opening_before_the_qualifying_settlement() {
    for offset in [-1, 0, 1] {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut start = authorize_after_a_purchase(&engine);
        // At offset zero, the new opening and the already committed settlement share a UTC time.
        start.go_utc_ms += offset;
        let mut driver = Driver::from_start(&engine, start);
        enter_a(&mut driver);
        assert_eq!(driver.summary.control_state, "active");
        assert_eq!(
            driver.summary.transition_market.as_deref(),
            (offset >= 0).then_some("KXBTC15M-PAPER-A")
        );
        if offset < 0 {
            driver.source(
                901000,
                src::SourceEvent::Boundary {
                    market_id: "KXBTC15M-PAPER-B".into(),
                },
            );
            assert_eq!(
                driver.summary.transition_market.as_deref(),
                Some("KXBTC15M-PAPER-B")
            );
        }
    }
}

#[test]
fn transition_after_a_live_daily_stop_requires_next_day_resumption() {
    assert_live_stop_resumption(&[]);
}

#[test]
fn transition_after_reaching_authorized_live_limits_requires_next_day_resumption() {
    assert_live_stop_resumption(&[Yes]);
    assert_live_stop_resumption(&[Yes, No]);
    assert_live_stop_resumption(&[No, Yes]);
}

fn assert_live_stop_resumption(winners: &[rules::Side]) {
    const DAY_MS: i64 = 86_400_000;
    const MIDNIGHT: i64 = 20_779 * DAY_MS;
    for resume_next_day in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut start = authorize_after_a_purchase(&engine);
        start.go_utc_ms = MIDNIGHT - 902000;
        start.markets[1].open_ms += 1000;
        start.markets[1].close_ms += 1000;
        let limits = start.settings.limits.as_mut().unwrap();
        limits.resume_next_day = resume_next_day;
        let db = rusqlite::Connection::open(&path).unwrap();
        if winners.is_empty() {
            db.execute(
                "INSERT INTO daily_stops(scope,utc_day,reason) VALUES(0,?1,'daily_loss')",
                [MIDNIGHT / DAY_MS - 1],
            )
            .unwrap();
        } else if winners[0] == Yes {
            limits.maximum_loss = 10 * DOLLAR;
        } else {
            limits.profit_target = Some(10 * DOLLAR);
        }
        let mut settled_net = 0;
        for (index, &winner) in winners.iter().enumerate() {
            let mut earlier = two_windows(&engine);
            earlier
                .start_uuid
                .replace_range(35.., if index == 0 { "3" } else { "4" });
            let go_lead = 902_000 + 900_000 * (winners.len() - index - 1) as i64;
            earlier.go_utc_ms = start.go_utc_ms - go_lead;
            let quantity = if winner == Yes { 80 } else { 30 };
            earlier.settings.quantity = quantity;
            earlier.settings.limits = Some(DailyLimits {
                maximum_loss: 100 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            // For the recovery cases, both delayed results arrive after Go and before A opens.
            let settled_at = if winners.len() == 1 {
                901_000
            } else {
                go_lead as u64 + 250 * (index as u64 + 1)
            };
            let settlement = a_settlement(winner, settled_at);
            earlier.settlement_manifest.push(settlement.clone());
            let mut live = Driver::from_start(&engine, earlier);
            enter_a(&mut live);
            buy_a(&mut live, quantity * 1_000_000);
            let run = live.context.run_id;
            engine.paper_control(run, Control::StopAfterMarket).unwrap();
            live.input(settled_at, Payload::Settlement(settlement));
            if live.summary.control_state != "stopped" {
                live.input(settled_at, Payload::Advance);
            }
            let net: i64 = live
                .summary
                .daily_risk
                .unwrap()
                .settled_net
                .parse()
                .unwrap();
            let magnitude = if winner == Yes { -net } else { net };
            assert!(magnitude > 10 * DOLLAR && magnitude < 100 * DOLLAR);
            settled_net += net;
            // Seed the workspace live ledger with the controlled settlement.
            db.execute("UPDATE run_risk SET scope=0 WHERE run_id=?1", [run])
                .unwrap();
        }
        if winners.len() > 1 {
            assert!(settled_net.abs() < 10 * DOLLAR);
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM daily_stops WHERE scope=0", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap(),
            i64::from(winners.is_empty())
        );
        let mut driver = Driver::from_start(&engine, start);
        enter_a(&mut driver);
        assert_eq!(driver.summary.control_state, "active");
        assert_eq!(
            driver.summary.transition_market, None,
            "same-day opening after {winners:?}, resumption: {resume_next_day}"
        );
        driver.source(
            902000,
            src::SourceEvent::Boundary {
                market_id: "KXBTC15M-PAPER-B".into(),
            },
        );
        assert_eq!(driver.summary.control_state, "active");
        assert_eq!(
            driver.summary.transition_market.as_deref(),
            resume_next_day.then_some("KXBTC15M-PAPER-B"),
            "next-day opening after {winners:?}, resumption: {resume_next_day}"
        );
    }
}

#[test]
fn automatic_transition_records_only_an_authorized_full_opening_after_qualification() {
    for (case, expected) in [
        ("authorized", true),
        ("paper_only", false),
        ("no_fill", false),
        ("settlement_late", false),
        ("source_gap", false),
        ("manual_stop", false),
        ("paused", false),
        ("daily_stop", false),
        ("reopen", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut start = two_windows(&engine);
        let version = start.strategy_version_id;
        start.auto_transition = case != "paper_only";
        start.settings.limits = Some(DailyLimits {
            maximum_loss: if case == "daily_stop" {
                11 * DOLLAR
            } else {
                100 * DOLLAR
            },
            profit_target: (case == "daily_stop").then_some(DOLLAR),
            resume_next_day: true,
        });
        let settlement_at = if case == "settlement_late" {
            901001
        } else {
            901000
        };
        let settlement = a_settlement(if case == "daily_stop" { No } else { Yes }, settlement_at);
        start.settlement_manifest.push(settlement.clone());
        let mut driver = Driver::from_start(&engine, start.clone());
        enter_a(&mut driver);
        assert!(driver.summary.transition_market.is_none(), "{case}");
        buy_a(&mut driver, if case == "no_fill" { 0 } else { 4_000_000 });
        assert!(
            engine.paper_qualification(version).unwrap().is_none(),
            "{case}"
        );
        if case == "manual_stop" {
            engine
                .paper_control(driver.context.run_id, Control::StopAfterMarket)
                .unwrap();
        }
        if case == "paused" {
            engine
                .paper_control(driver.context.run_id, Control::Pause)
                .unwrap();
        }
        if case == "reopen" {
            let run = driver.context.run_id;
            let old_opening = next(
                &driver,
                901000,
                envelope(
                    901000,
                    frontier(&driver),
                    src::SourceEvent::Boundary {
                        market_id: "KXBTC15M-PAPER-B".into(),
                    },
                ),
            );
            drop(engine);
            let engine = Engine::open(&path).unwrap();
            assert!(
                engine
                    .paper_check_settlement_with(run, vec![settlement.clone()])
                    .unwrap()
                    .summary
                    .transition_market
                    .is_none()
            );
            assert!(engine.paper_qualification(version).unwrap().is_some());
            assert!(
                engine
                    .paper_start(go(start.clone()))
                    .unwrap()
                    .context
                    .is_none()
            );
            assert_eq!(
                engine.paper_input(old_opening).unwrap_err().code,
                "stopped_context"
            );
            start.start_uuid.replace_range(35.., "2");
            let mut fresh = Driver::from_start(&engine, start);
            enter_a(&mut fresh);
            assert!(fresh.summary.transition_market.is_none());
            fresh.source(
                901000,
                src::SourceEvent::Boundary {
                    market_id: "KXBTC15M-PAPER-B".into(),
                },
            );
            assert_eq!(
                fresh.summary.transition_market.as_deref(),
                Some("KXBTC15M-PAPER-B")
            );
            assert!(
                engine
                    .paper_summary(run)
                    .unwrap()
                    .transition_market
                    .is_none()
            );
            continue;
        }
        if case == "source_gap" {
            kalshi(&mut driver, 900999, src::Connection::Disconnected);
        }
        if settlement_at == 901000 {
            driver.input(settlement_at, Payload::Settlement(settlement.clone()));
        }
        assert!(driver.summary.transition_market.is_none(), "{case}");
        driver.source(
            901000,
            src::SourceEvent::Boundary {
                market_id: "KXBTC15M-PAPER-B".into(),
            },
        );
        if case == "settlement_late" {
            driver.input(settlement_at, Payload::Settlement(settlement));
        }
        if case == "source_gap" {
            kalshi(&mut driver, 901002, src::Connection::Open);
            send(
                &mut driver,
                901002,
                update("KXBTC15M-PAPER-B", "paper-b", 3, "50", "70", None, 2000000),
            );
            verify(&mut driver, 901002, "KXBTC15M-PAPER-B");
            driver.source(
                901003,
                src::SourceEvent::Boundary {
                    market_id: "KXBTC15M-PAPER-B".into(),
                },
            );
        }
        assert_eq!(
            driver.summary.transition_market.as_deref(),
            expected.then_some("KXBTC15M-PAPER-B"),
            "{case}"
        );
        let proof = engine.paper_qualification(version).unwrap();
        assert_eq!(proof.is_some(), case != "no_fill", "{case}");
        if let Some(proof) = proof {
            assert_eq!(proof.filled_quantity, "4");
            assert_eq!(
                proof.settled_net,
                if case == "daily_stop" {
                    "294750000"
                } else {
                    "-105250000"
                }
            );
        }
        assert_eq!(driver.summary.daily_risk.unwrap().mode, "paper");
        if case == "authorized" {
            let run = driver.context.run_id;
            drop(engine);
            let engine = Engine::open(&path).unwrap();
            let history = engine.paper_summary(run).unwrap();
            assert!(history.auto_transition);
            assert_eq!(
                history.transition_market.as_deref(),
                Some("KXBTC15M-PAPER-B")
            );
            assert_eq!(history.control_state, "stopped");
            let mut changed = start.clone();
            changed.auto_transition = false;
            assert_eq!(
                engine.paper_start(go(changed)).unwrap_err().code,
                "input_conflict"
            );
            assert!(engine.paper_start(go(start)).unwrap().context.is_none());
        }
    }
}

#[test]
fn revocation_rejected_before_it_is_applied_keeps_purchases_blocked_until_resume() {
    for code in ["range", "stale_input"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::start(&engine);
        driver.prepare();
        let mut loss = next(
            &driver,
            61000,
            envelope(
                61000,
                frontier(&driver),
                src::SourceEvent::Connection {
                    provider: src::Provider::Kalshi,
                    token: driver.context.tokens[src::Stream::Book as usize],
                    state: src::Connection::Disconnected,
                },
            ),
        );
        if code == "range" {
            // A clock behind the run's frontier is refused before the loss reaches source state.
            loss.virtual_ms = 60000;
            if let Payload::Source(envelope) = &mut loss.payload {
                envelope.clock = src::Clock {
                    at_ms: 60000,
                    receipt_ms: 60000,
                    received_through_ms: 60000,
                    completed_frontier_ms: 0,
                };
            }
        } else {
            loss.ordinal = 1;
        }
        assert_eq!(engine.paper_input(loss).unwrap_err().code, code);
        assert!(engine.paper_effective().0);
        // Source state never saw the loss, so only the admitted block stops this qualifying book.
        driver.input(61000, Payload::Book(driver.book(10_000_000)));
        assert!(attempts(&path).is_empty());
        assert_eq!(driver.summary.control_state, "paused");
        assert_eq!(
            engine.paper_history(None, None).unwrap().markets[0].reason,
            "purchases_paused"
        );
        engine
            .paper_control(driver.context.run_id, Control::Resume)
            .unwrap();
        assert!(!engine.paper_effective().0);
        driver.observe(62000, 2, "80", "25");
        driver.input(
            62000,
            Payload::Book(driver.side_book(No, "25", 2, 62000, 10_000_000)),
        );
        assert_eq!(attempts(&path), [("full".into(), "no".into(), 10, 10)]);
    }
}

#[test]
fn applying_a_different_loss_never_clears_a_refused_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    driver.prepare();
    // A disconnect is admitted, then refused before it reaches source state.
    let mut refused = next(
        &driver,
        61000,
        envelope(
            61000,
            frontier(&driver),
            src::SourceEvent::Connection {
                provider: src::Provider::Kalshi,
                token: driver.context.tokens[src::Stream::Book as usize],
                state: src::Connection::Disconnected,
            },
        ),
    );
    refused.ordinal = 1;
    assert_eq!(engine.paper_input(refused).unwrap_err().code, "stale_input");
    // A different loss is admitted and applied; only its own admission is removed.
    driver.source(
        61100,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: NEXT.into(),
            verified: false,
        },
    );
    assert!(engine.paper_effective().0);
    // Reverified metadata and a qualifying fresh book still cannot buy.
    verify(&mut driver, 61200, NEXT);
    driver.reinitialize(61300, "80", "25");
    driver.input(
        61300,
        Payload::Book(driver.side_book(No, "25", 1, 61300, 10_000_000)),
    );
    assert!(attempts(&path).is_empty());
    assert_eq!(driver.summary.control_state, "paused");
    engine
        .paper_control(driver.context.run_id, Control::Resume)
        .unwrap();
    driver.observe(62000, 2, "80", "25");
    driver.input(
        62000,
        Payload::Book(driver.side_book(No, "25", 2, 62000, 10_000_000)),
    );
    assert_eq!(attempts(&path), [("full".into(), "no".into(), 10, 10)]);
}

#[test]
fn a_level_checkpoint_true_in_the_fresh_post_reconnect_snapshot_latches_at_snapshot_time() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    kalshi(&mut driver, 0, src::Connection::Open);
    verify(&mut driver, 0, CURRENT);
    verify(&mut driver, 0, NEXT);
    send(
        &mut driver,
        0,
        update(NEXT, "paper-next", 3, "50", "70", None, 1000000),
    );
    driver.source(
        1000,
        src::SourceEvent::Boundary {
            market_id: NEXT.into(),
        },
    );
    // Unlatched when the feed drops; nothing is assumed for the gap.
    kalshi(&mut driver, 20000, src::Connection::Disconnected);
    kalshi(&mut driver, 30000, src::Connection::Open);
    assert!(latches(&engine, run).is_empty());
    // Known limit: YES 35 in the fresh snapshot is treated as observed now.
    send(
        &mut driver,
        30000,
        update(NEXT, "paper-next", 3, "35", "70", None, 1000000),
    );
    verify(&mut driver, 30000, NEXT);
    assert_eq!(
        latches(&engine, run),
        [(NEXT.into(), "yes".into(), "30000".into())]
    );
}

#[test]
fn checkpoints_reset_when_the_next_market_is_entered_at_its_opening() {
    // Control: the same window-B book buys once B latches its own checkpoint.
    for latch_in_b in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::from_start(&engine, two_windows(&engine));
        let run = driver.context.run_id;
        // A latches YES at its opening; B is prepared with YES 50, which never qualifies.
        enter_a(&mut driver);
        driver.source(
            901000,
            src::SourceEvent::Boundary {
                market_id: "KXBTC15M-PAPER-B".into(),
            },
        );
        let b = "KXBTC15M-PAPER-B";
        if latch_in_b {
            send(
                &mut driver,
                902000,
                update(b, "paper-b", 3, "35", "70", Some(1), 2000000),
            );
        }
        // In B's purchase window NO 25 buys only with a YES latch in B.
        let number = if latch_in_b { 2 } else { 1 };
        send(
            &mut driver,
            962000,
            update(
                "KXBTC15M-PAPER-B",
                "paper-b",
                3,
                "80",
                "25",
                Some(number),
                2000000,
            ),
        );
        driver.input(
            962000,
            Payload::Book(Book {
                source_market_id: "KXBTC15M-PAPER-B".into(),
                source_contract_id: "paper-b".into(),
                valid_until_ms: 2000000,
                ..driver.side_book(No, "25", number, 962000, 10_000_000)
            }),
        );
        let mut entered = participated(&engine, run);
        entered.sort();
        assert_eq!(entered, ["KXBTC15M-PAPER-A", "KXBTC15M-PAPER-B"]);
        let mut found = latches(&engine, run);
        found.sort();
        let mut expected = vec![(
            "KXBTC15M-PAPER-A".to_string(),
            "yes".to_string(),
            "1000".to_string(),
        )];
        if latch_in_b {
            expected.push((b.into(), "yes".into(), "902000".into()));
        }
        assert_eq!(found, expected);
        assert_eq!(attempts(&path).len(), usize::from(latch_in_b));
    }
}

#[test]
fn mid_window_reconnect_keeps_the_latch_and_continues_only_on_fresh_qualifying_evidence() {
    for qualifies in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::start(&engine);
        let run = driver.context.run_id;
        driver.enter();
        let before = latches(&engine, run);
        assert_eq!(before, [(NEXT.into(), "yes".into(), "1000".into())]);
        let old_generation = driver.context.generation;
        // A qualifying NO ask observed before the loss, and its book.
        driver.observe(30000, 1, "80", "25");
        let pre_loss = driver.side_book(No, "25", 1, 30000, 10_000_000);
        kalshi(&mut driver, 40000, src::Connection::Disconnected);
        // Applying the loss lifts the admitted block; source state now blocks on its own.
        assert!(!engine.paper_effective().0);
        assert_ne!(driver.summary.control_state, "paused");
        kalshi(&mut driver, 50000, src::Connection::Open);
        assert_ne!(driver.context.generation, old_generation);
        // The pre-loss book is late, not fatal; nothing from before the loss can buy.
        let late = next(&driver, 50000, Payload::Book(pre_loss.clone()));
        assert_eq!(engine.paper_input(late).unwrap_err().code, "stale_result");
        // Fresh new-generation asks and their book, before metadata is reverified, cannot buy.
        let no = if qualifies { "25" } else { "50" };
        send(
            &mut driver,
            61000,
            update(NEXT, "paper-next", 3, "80", no, None, 1000000),
        );
        driver.input(
            61000,
            // Re-initialization keeps the highest observation number (1, never spent).
            Payload::Book(driver.side_book(No, no, 1, 61000, 10_000_000)),
        );
        assert!(attempts(&path).is_empty());
        if qualifies {
            assert_eq!(
                engine.paper_history(Some(run), None).unwrap().markets[0].reason,
                "objective_blocked"
            );
        }
        // Reverified metadata completes the fresh evidence: no Resume is needed.
        verify(&mut driver, 61500, NEXT);
        assert_eq!(latches(&engine, run), before);
        assert!(!engine.paper_effective().0);
        if qualifies {
            // The remembered YES side still selects its opposite.
            assert_eq!(attempts(&path), [("full".into(), "no".into(), 10, 10)]);
        } else {
            assert!(attempts(&path).is_empty());
        }
    }
}

#[test]
fn reconnect_across_a_market_boundary_never_enters_the_late_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, two_windows(&engine));
    let run = driver.context.run_id;
    enter_a(&mut driver);
    kalshi(&mut driver, 850000, src::Connection::Disconnected);
    // Back after B opened at 901000: its opening was missed.
    kalshi(&mut driver, 902000, src::Connection::Open);
    send(
        &mut driver,
        902000,
        update("KXBTC15M-PAPER-B", "paper-b", 3, "35", "70", None, 2000000),
    );
    verify(&mut driver, 902000, "KXBTC15M-PAPER-B");
    driver.source(
        902000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        },
    );
    // In B's purchase window a qualifying opposite-side ask and its book arrive.
    send(
        &mut driver,
        962000,
        update(
            "KXBTC15M-PAPER-B",
            "paper-b",
            3,
            "80",
            "25",
            Some(1),
            2000000,
        ),
    );
    driver.input(
        962000,
        Payload::Book(Book {
            source_market_id: "KXBTC15M-PAPER-B".into(),
            source_contract_id: "paper-b".into(),
            valid_until_ms: 2000000,
            ..driver.side_book(No, "25", 1, 962000, 10_000_000)
        }),
    );
    assert!(attempts(&path).is_empty());
    assert_eq!(participated(&engine, run), ["KXBTC15M-PAPER-A"]);
    assert_eq!(
        latches(&engine, run),
        [("KXBTC15M-PAPER-A".into(), "yes".into(), "1000".into())]
    );
}

#[test]
fn user_pause_stop_and_quit_win_over_source_recovery() {
    // Pause lands before the loss is applied; applying it must not lift the user's Pause.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    driver.enter();
    engine.paper_control(run, Control::Pause).unwrap();
    reconnect(&mut driver, 30000, 40000, NEXT, "paper-next", 3);
    driver.observe(61000, 1, "80", "25");
    driver.input(
        61000,
        Payload::Book(driver.side_book(No, "25", 1, 61000, 10_000_000)),
    );
    assert!(engine.paper_effective().0);
    assert_eq!(driver.summary.control_state, "paused");
    assert!(attempts(&path).is_empty());
    engine.paper_control(run, Control::Resume).unwrap();
    driver.observe(62000, 2, "80", "25");
    driver.input(
        62000,
        Payload::Book(driver.side_book(No, "25", 2, 62000, 10_000_000)),
    );
    assert_eq!(attempts(&path).len(), 1);

    // Stop-after-market survives recovery: the entered window may finish, the next is refused.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::from_start(&engine, two_windows(&engine));
    let run = driver.context.run_id;
    enter_a(&mut driver);
    engine.paper_control(run, Control::StopAfterMarket).unwrap();
    reconnect(&mut driver, 30000, 40000, "KXBTC15M-PAPER-A", "paper-a", 1);
    assert!(engine.paper_effective().1);
    send(
        &mut driver,
        61000,
        update(
            "KXBTC15M-PAPER-A",
            "paper-a",
            1,
            "80",
            "25",
            Some(1),
            2000000,
        ),
    );
    driver.input(61000, Payload::Book(book_a(&driver, 1, 61000)));
    assert_eq!(attempts(&path).len(), 1);
    driver.source(
        901000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        },
    );
    assert_eq!(driver.summary.control_state, "stopped");
    assert_eq!(participated(&engine, run), ["KXBTC15M-PAPER-A"]);

    // Quit while the loss is being recovered: nothing more is admitted or sent.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    driver.enter();
    kalshi(&mut driver, 30000, src::Connection::Disconnected);
    engine.fence_paper_quit();
    let back = next(
        &driver,
        40000,
        envelope(
            40000,
            frontier(&driver),
            src::SourceEvent::Connection {
                provider: src::Provider::Kalshi,
                token: driver.context.tokens[src::Stream::Book as usize],
                state: src::Connection::Open,
            },
        ),
    );
    assert_eq!(
        engine.paper_input(back).unwrap_err().code,
        "stopped_context"
    );
    assert!(engine.paper_effective().0);
    assert!(attempts(&path).is_empty());
}

#[test]
fn stale_results_are_refused_without_consuming_the_ordinal_and_unknown_or_mixed_stop_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    driver.prepare();
    // CURRENT closed at 1000 and was retired; NEXT is current.
    let retired_update = src::SourceEvent::Update {
        stream: src::Stream::Book,
        token: driver.context.tokens[src::Stream::Book as usize],
        updates: update(CURRENT, "paper-current", 1, "35", "70", Some(1), 1000000),
        coverage: vec![],
    };
    let retired_metadata = src::SourceEvent::Metadata {
        token: driver.context.tokens[src::Stream::Metadata as usize],
        market_id: CURRENT.into(),
        verified: true,
    };
    // Coverage alone for a retired binding is late too.
    let retired_coverage = src::SourceEvent::Update {
        stream: src::Stream::Book,
        token: driver.context.tokens[src::Stream::Book as usize],
        updates: vec![],
        coverage: vec![coverage(1)],
    };
    for event in [retired_update, retired_metadata, retired_coverage] {
        let late = next(&driver, 61000, envelope(61000, 61000, event));
        let completed = driver.summary.completed_ordinal.clone();
        assert_eq!(engine.paper_input(late).unwrap_err().code, "stale_result");
        // The same ordinal then carries a valid input.
        driver.input(61000, Payload::Advance);
        assert_eq!(
            driver.summary.completed_ordinal,
            (completed.parse::<i64>().unwrap() + 1).to_string()
        );
    }
    // A book from before a reconnect is late, and the same ordinal then succeeds.
    let old = driver.book(10_000_000);
    reconnect(&mut driver, 61100, 61200, NEXT, "paper-next", 3);
    let late = next(&driver, 61300, Payload::Book(old.clone()));
    assert_eq!(engine.paper_input(late).unwrap_err().code, "stale_result");
    driver.input(61300, Payload::Advance);
    // A book claiming a newer generation keeps its existing non-fatal range refusal.
    let newer = Book {
        source_generation: driver.context.generation + 1,
        ..driver.book(10_000_000)
    };
    let newer = next(&driver, 61400, Payload::Book(newer));
    assert_eq!(engine.paper_input(newer).unwrap_err().code, "range");
    driver.input(61400, Payload::Advance);
    assert_eq!(driver.summary.control_state, "active");
    assert!(attempts(&path).is_empty());
    // A late unverified result for the retired market is stale, not a source loss.
    let late = src::SourceEvent::Metadata {
        token: driver.context.tokens[src::Stream::Metadata as usize],
        market_id: CURRENT.into(),
        verified: false,
    };
    let late = next(&driver, 61500, envelope(61500, 61400, late));
    assert_eq!(engine.paper_input(late).unwrap_err().code, "stale_result");
    assert!(!engine.paper_effective().0);
    driver.input(61500, Payload::Advance);
    assert_eq!(driver.summary.control_state, "active");

    // An unknown market, or a batch mixing a retired and a current or unknown binding (in values
    // or coverage), still stops the run.
    let unknown = |driver: &Driver| src::SourceEvent::Metadata {
        token: driver.context.tokens[src::Stream::Metadata as usize],
        market_id: "KXBTC15M-PAPER-UNKNOWN".into(),
        verified: true,
    };
    let unknown_loss = |driver: &Driver| src::SourceEvent::Metadata {
        token: driver.context.tokens[src::Stream::Metadata as usize],
        market_id: "KXBTC15M-PAPER-UNKNOWN".into(),
        verified: false,
    };
    let retired_values = |driver: &Driver, binding: u32| src::SourceEvent::Update {
        stream: src::Stream::Book,
        token: driver.context.tokens[src::Stream::Book as usize],
        updates: update(CURRENT, "paper-current", 1, "35", "70", Some(1), 1000000),
        coverage: vec![coverage(binding)],
    };
    let current_coverage = |driver: &Driver| retired_values(driver, 3);
    let unknown_coverage = |driver: &Driver| retired_values(driver, 99);
    // A descriptor naming the retired market on a current (3) or unknown (99) binding id.
    let mislabelled = |driver: &Driver, yes_id: u32| src::SourceEvent::Update {
        stream: src::Stream::Book,
        token: driver.context.tokens[src::Stream::Book as usize],
        updates: update(
            CURRENT,
            "paper-current",
            yes_id,
            "35",
            "70",
            Some(1),
            1000000,
        ),
        coverage: vec![],
    };
    let current_id = |driver: &Driver| mislabelled(driver, 3);
    let unknown_id = |driver: &Driver| mislabelled(driver, 99);
    let unknown_update = |driver: &Driver| src::SourceEvent::Update {
        stream: src::Stream::Book,
        token: driver.context.tokens[src::Stream::Book as usize],
        updates: update(
            "KXBTC15M-PAPER-UNKNOWN",
            "paper-unknown",
            7,
            "35",
            "70",
            Some(1),
            1000000,
        ),
        coverage: vec![],
    };
    let mixed = |driver: &Driver| {
        let mut updates = update(CURRENT, "paper-current", 1, "35", "70", Some(1), 1000000);
        updates.extend(update(NEXT, "paper-next", 3, "80", "25", Some(2), 1000000));
        src::SourceEvent::Update {
            stream: src::Stream::Book,
            token: driver.context.tokens[src::Stream::Book as usize],
            updates,
            coverage: vec![],
        }
    };
    let cases: [&dyn Fn(&Driver) -> src::SourceEvent; 8] = [
        &unknown,
        &unknown_loss,
        &unknown_update,
        &mixed,
        &current_coverage,
        &unknown_coverage,
        &current_id,
        &unknown_id,
    ];
    for event in cases {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::open(dir.path().join("paper.sqlite")).unwrap();
        let mut driver = Driver::start(&engine);
        driver.prepare();
        let input = next(&driver, 61000, envelope(61000, 61000, event(&driver)));
        assert_eq!(
            engine.paper_input(input).unwrap_err().code,
            "unavailable_evidence"
        );
        let summary = engine.paper_summary(driver.context.run_id).unwrap();
        assert_eq!(summary.control_state, "stopped");
        assert_eq!(summary.error_code.as_deref(), Some("unavailable_evidence"));
    }
}

#[test]
fn burst_in_one_millisecond_latches_a_transient_crossing_and_keeps_its_side() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    kalshi(&mut driver, 0, src::Connection::Open);
    verify(&mut driver, 0, CURRENT);
    verify(&mut driver, 0, NEXT);
    send(
        &mut driver,
        0,
        update(NEXT, "paper-next", 3, "50", "70", None, 1000000),
    );
    driver.source(
        1000,
        src::SourceEvent::Boundary {
            market_id: NEXT.into(),
        },
    );
    assert!(latches(&engine, run).is_empty());
    // Three observations in the same millisecond; YES crosses below 40 only in the middle one.
    for (number, yes) in [(1, "50"), (2, "35"), (3, "50")] {
        driver.observe(5000, number, yes, "70");
    }
    assert_eq!(
        latches(&engine, run),
        [(NEXT.into(), "yes".into(), "5000".into())]
    );
    driver.observe(61000, 4, "80", "25");
    driver.input(
        61000,
        Payload::Book(driver.side_book(No, "25", 4, 61000, 10_000_000)),
    );
    assert_eq!(attempts(&path), [("full".into(), "no".into(), 10, 10)]);
}

#[test]
fn silence_expires_data_passes_the_deadline_and_closes_the_market_from_advance_alone() {
    // The quote is valid when accepted at 40000; the short lease ends at 50000, during silence.
    for (lease, expected) in [(50000, 0), (1000000, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::start(&engine);
        let run = driver.context.run_id;
        driver.enter();
        // The last quote: NO 25 would qualify for the opposite side once its window opens.
        send(
            &mut driver,
            40000,
            update(NEXT, "paper-next", 3, "80", "25", Some(1), lease),
        );
        let book = driver.side_book(No, "25", 1, 40000, 10_000_000);
        // Advance-only inputs carry time into the purchase window; no book has been sent yet.
        for at in [45000, 55000, 61000] {
            driver.input(at, Payload::Advance);
        }
        let receipt = engine
            .paper_history(Some(run), None)
            .unwrap()
            .markets
            .remove(0);
        let witness = receipt.primary_witness.unwrap();
        assert_eq!(witness["evaluated_at_ms"], "61000");
        assert_eq!(witness["observation_number"], "1");
        // The accepted NO 25 expired under Advance alone (unavailable, not the older NO 70's false).
        assert_eq!(
            witness["status"],
            if expected == 0 { "unavailable" } else { "true" }
        );
        assert!(attempts(&path).is_empty());
        driver.input(61500, Payload::Book(book));
        assert_eq!(attempts(&path).len(), expected);
        for at in [121000, 900999] {
            driver.input(at, Payload::Advance);
        }
        assert_eq!(driver.summary.control_state, "active");
        driver.input(901000, Payload::Advance);
        assert_eq!(driver.summary.control_state, "stopped");
        assert_eq!(attempts(&path).len(), expected);
        assert_eq!(participated(&engine, run), [NEXT]);
        if expected == 0 {
            assert_ne!(
                engine.paper_history(Some(run), None).unwrap().markets[0].reason,
                "purchases_paused"
            );
        }
    }
}

#[test]
fn clock_jumps_never_replay_missed_purchase_ticks_or_enter_late() {
    // A stored qualifying book, then one jump: the decision is made only at the target time.
    for (target, expected) in [(90000, 1), (150000, 0)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let engine = Engine::open(&path).unwrap();
        let mut driver = Driver::start(&engine);
        driver.enter();
        driver.observe(30000, 1, "80", "25");
        driver.input(
            30000,
            Payload::Book(driver.side_book(No, "25", 1, 30000, 10_000_000)),
        );
        assert!(attempts(&path).is_empty());
        driver.input(target, Payload::Advance);
        assert_eq!(attempts(&path).len(), expected);
    }
    // A jump over the opening: the market is never entered, even with qualifying evidence.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    kalshi(&mut driver, 0, src::Connection::Open);
    verify(&mut driver, 0, CURRENT);
    verify(&mut driver, 0, NEXT);
    driver.update(0, true);
    driver.input(62000, Payload::Advance);
    driver.source(
        62000,
        src::SourceEvent::Boundary {
            market_id: NEXT.into(),
        },
    );
    driver.observe(62000, 1, "80", "25");
    driver.input(
        62000,
        Payload::Book(driver.side_book(No, "25", 1, 62000, 10_000_000)),
    );
    assert!(attempts(&path).is_empty());
    assert!(participated(&engine, run).is_empty());
    assert!(latches(&engine, run).is_empty());
}

#[test]
fn delayed_settlement_releases_pending_risk_but_keeps_the_market_close_day() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("workspace.sqlite");
    let engine = Engine::open(&path).unwrap();
    let mut start = two_windows(&engine);
    start.go_utc_ms = 20_779 * 86_400_000 - 901_001;
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 100 * DOLLAR,
        profit_target: Some(DOLLAR),
        resume_next_day: false,
    });
    let final_result = SettlementManifestEntry {
        source_market_id: start.markets[0].market_id.clone(),
        source_contract_id: start.markets[0].contract_id.clone(),
        close_ms: 901000,
        outcome_id: "final-a".into(),
        winning_side: No,
        available_ms: 902000,
    };
    start.settlement_manifest.push(final_result.clone());
    let mut driver = Driver::from_start(&engine, start);
    enter_a(&mut driver);
    send(
        &mut driver,
        61000,
        update(
            "KXBTC15M-PAPER-A",
            "paper-a",
            1,
            "80",
            "25",
            Some(1),
            2000000,
        ),
    );
    driver.input(61000, Payload::Book(book_a(&driver, 1, 61000)));
    driver.source(
        901000,
        src::SourceEvent::Boundary {
            market_id: "KXBTC15M-PAPER-B".into(),
        },
    );
    driver.input(901001, Payload::Advance);
    let daily = driver.summary.daily_risk.as_ref().unwrap();
    assert_eq!(daily.utc_day, "20779");
    assert_eq!(daily.pending_holdings, "263130000");
    let first = driver.input(902000, Payload::Settlement(final_result.clone()));
    // A replay with a new ordinal also has no financial effect.
    driver.input(first.virtual_ms, Payload::Settlement(final_result.clone()));
    let daily = driver.summary.daily_risk.as_ref().unwrap();
    assert_eq!(daily.settled_net, "0");
    assert_eq!(daily.pending_holdings, "0");
    assert_eq!(daily.stop_reason, None);
    let history = engine
        .paper_history(Some(driver.context.run_id), None)
        .unwrap();
    let market = history
        .markets
        .iter()
        .find(|m| m.source_market_id == final_result.source_market_id)
        .unwrap();
    assert_eq!(market.close_day, "20778");
    assert_eq!(market.settled_net.as_deref(), Some("736870000"));
    assert_eq!(driver.summary.control_state, "active");

    let mut conflict = final_result;
    conflict.winning_side = Yes;
    let failure = engine
        .paper_input(next(&driver, 902000, Payload::Settlement(conflict)))
        .unwrap_err();
    assert_eq!(failure.code, "report_conflict");
    let run = driver.context.run_id;
    drop(engine);
    let engine = Engine::open(&path).unwrap();
    assert_eq!(
        engine.paper_summary(run).unwrap().error_code.as_deref(),
        Some("report_conflict")
    );
}
