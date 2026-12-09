//! Uncertain purchase recovery through the public engine, real SQLite and the workspace's paper
//! venue. A probe around the venue observes sends independently of engine accounting and can
//! lose replies, hide records or exit the process around acceptance.
use metten_engine::Engine;
use metten_engine::paper::*;
use metten_engine::strategy::Decimal;
use metten_engine::{StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
#[path = "support/paper.rs"]
mod fixture;
use fixture::{Driver, saved, scenario};

#[derive(Default)]
struct Plan {
    lose_replies: bool,
    hide_records: bool,
    exit_before_accept: bool,
    exit_after_accept: bool,
    contradict_replies: bool,
    malformed_replies: bool,
    /// Another writer holds the workspace write lock for 600 ms as the venue records the order.
    hold_write_lock: bool,
}
#[derive(Clone, Default)]
struct Probe {
    plan: Arc<Mutex<Plan>>,
    sends: Arc<Mutex<Vec<Order>>>,
    lookups: Arc<Mutex<usize>>,
    /// When set, each send and lookup proves another reader can use the recorder meanwhile.
    engine: Arc<OnceLock<Weak<Engine>>>,
}
struct Observed {
    inner: Box<dyn Venue>,
    probe: Probe,
    db: Connection,
}
impl Venue for Observed {
    fn submit(&mut self, order: &Order) -> Option<Fill> {
        // Nothing is sent before the attempt's durable dispatch marker.
        let state: String = self.db.query_row("SELECT state FROM paper_attempts WHERE 'metten-paper-'||run_id||'-'||paper_market_id||'-'||proposal_ordinal=?1", [&order.client_order_id], |r| r.get(0)).unwrap();
        assert_eq!(state, "dispatched");
        self.probe.sends.lock().unwrap().push(order.clone());
        self.probe.readable();
        let plan = self.probe.plan.lock().unwrap();
        if plan.exit_before_accept {
            std::process::exit(86);
        }
        let holder = plan.hold_write_lock.then(|| {
            let writer = Connection::open(self.db.path().unwrap()).unwrap();
            writer.execute_batch("BEGIN IMMEDIATE").unwrap();
            let release = std::time::Instant::now() + std::time::Duration::from_millis(600);
            std::thread::spawn(move || {
                std::thread::sleep(release.saturating_duration_since(std::time::Instant::now()));
                writer.execute_batch("ROLLBACK").unwrap();
            })
        });
        let reply = self.inner.submit(order);
        if let Some(holder) = holder {
            holder.join().unwrap();
        }
        if plan.exit_after_accept {
            std::process::exit(86);
        }
        if plan.malformed_replies {
            let charge = Charge {
                cost: 0,
                fee: 0,
                debit: 0,
            };
            return Some(Fill::Partial {
                quantity: 0,
                charge,
            });
        }
        if plan.contradict_replies {
            return Some(Fill::Zero {
                available_millionths: order.available_millionths,
            });
        }
        if plan.lose_replies { None } else { reply }
    }
    fn lookup(&mut self, id: &str) -> Option<(Order, Fill)> {
        *self.probe.lookups.lock().unwrap() += 1;
        self.probe.readable();
        if self.probe.plan.lock().unwrap().hide_records {
            return None;
        }
        self.inner.lookup(id)
    }
}
impl Probe {
    fn open(&self, path: &Path) -> Engine {
        let probe = self.clone();
        let db_path = path.to_path_buf();
        Engine::open_with_venue(path, move |inner| {
            Box::new(Observed {
                inner,
                probe,
                db: Connection::open(db_path).unwrap(),
            })
        })
        .unwrap()
    }
    fn plan(&self, change: impl FnOnce(&mut Plan)) {
        change(&mut self.plan.lock().unwrap());
    }
    /// When an engine is registered, proves another reader can use the recorder meanwhile.
    fn readable(&self) {
        if let Some(engine) = self.engine.get().and_then(Weak::upgrade) {
            let (done, read) = mpsc::channel();
            std::thread::spawn(move || {
                let read = engine.paper_history(None, None).is_ok();
                // Release this clone before replying, so the test's last drop closes the workspace.
                drop(engine);
                done.send(read)
            });
            assert_eq!(
                read.recv_timeout(std::time::Duration::from_secs(5)),
                Ok(true),
                "recorder lock held during venue I/O"
            );
        }
    }
    fn sends(&self) -> usize {
        self.sends.lock().unwrap().len()
    }
}

fn receipt(engine: &Engine, run: i64) -> MarketReceipt {
    engine
        .paper_history(Some(run), None)
        .unwrap()
        .markets
        .remove(0)
}
fn count(path: &Path, sql: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}
fn attempts(path: &Path) -> Vec<(String, i64, i64)> {
    Connection::open(path)
        .unwrap()
        .prepare("SELECT state,quantity,filled_quantity FROM paper_attempts ORDER BY attempt_id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}
/// Confirms 4 of 10 NO, then loses the reply to the 6-contract retry with records hidden.
fn partial_then_uncertain_retry(driver: &mut Driver, probe: &Probe) {
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(4_000_000)));
    assert_eq!(driver.summary.cash, "9894750000");
    probe.plan(|p| {
        p.lose_replies = true;
        p.hide_records = true;
    });
    driver.observe(62000, 2, "80", "25");
    driver.input(
        62000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 2, 62000, 3_500_000)),
    );
}

#[test]
fn lost_reply_is_checked_then_reconciled_without_a_second_send() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    probe.plan(|p| {
        p.lose_replies = true;
        p.hide_records = true;
    });
    let engine = Arc::new(probe.open(&path));
    probe.engine.set(Arc::downgrade(&engine)).unwrap();
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    // Unknown is not zero: no debit, the whole reservation stays, the venue holds the order.
    assert_eq!(driver.summary.cash, "10000000000");
    assert_eq!(driver.summary.reserved, "263130000");
    let checking = driver.summary.recovery.clone().unwrap();
    assert_eq!(checking.state, "dispatched");
    assert_eq!(checking.interrupted.as_deref(), Some("no_outcome"));
    assert_eq!(checking.requested_quantity, "10");
    assert_eq!(checking.confirmed_quantity, "0");
    assert_eq!(count(&path, "SELECT count(*) FROM paper_venue_orders"), 1);
    let market = receipt(&engine, run);
    assert_eq!(market.attempt_state.as_deref(), Some("dispatched"));
    assert_eq!(market.reason, "checking_purchase");
    // Monitoring continues; a missing record and newer eligible evidence still send nothing.
    driver.input(61500, Payload::Advance);
    driver.observe(62000, 2, "80", "25");
    driver.input(
        62000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 2, 62000, 100_000_000)),
    );
    assert_eq!(
        driver.summary.recovery.as_ref().unwrap().state,
        "dispatched"
    );
    assert_eq!(driver.summary.reserved, "263130000");
    assert_eq!(probe.sends(), 1);
    assert_eq!(attempts(&path).len(), 1);
    assert!(*probe.lookups.lock().unwrap() >= 2);
    probe.plan(|p| p.hide_records = false);
    driver.input(62500, Payload::Advance);
    assert_eq!(driver.summary.cash, "9736870000");
    assert_eq!(driver.summary.reserved, "0");
    let recovered = driver.summary.recovery.clone().unwrap();
    assert_eq!(recovered.state, "full");
    assert_eq!(recovered.filled_quantity, "10");
    assert_eq!(recovered.interrupted.as_deref(), Some("no_outcome"));
    let market = receipt(&engine, run);
    assert_eq!(market.attempt_state.as_deref(), Some("full"));
    assert_eq!(market.reason, "confirmed_full_fill_pending_settlement");
    assert_eq!(market.recovery.as_ref().unwrap().state, "full");
    // Later checks and reopen reuse the identical record: no change, no send.
    driver.input(63000, Payload::Advance);
    assert_eq!(driver.summary.cash, "9736870000");
    driver.input(
        901000,
        Payload::Settlement(scenario(1).settlement_manifest.remove(0)),
    );
    assert_eq!(driver.summary.cash, "10736870000");
    drop(engine);
    let engine = probe.open(&path);
    assert_eq!(engine.paper_summary(run).unwrap().cash, "10736870000");
    assert_eq!(probe.sends(), 1);
    assert_eq!(count(&path, "SELECT count(*) FROM paper_venue_orders"), 1);
}

#[test]
fn brief_write_lock_during_venue_record_still_confirms_the_purchase() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    probe.plan(|p| p.hold_write_lock = true);
    let engine = probe.open(&path);
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    assert_eq!(attempts(&path), [("full".into(), 10, 10)]);
    assert_eq!(driver.summary.cash, "9736870000");
    assert_eq!(driver.summary.reserved, "0");
    assert_eq!(driver.summary.recovery, None);
    driver.input(
        901000,
        Payload::Settlement(scenario(1).settlement_manifest.remove(0)),
    );
    assert_eq!(driver.summary.cash, "10736870000");
    assert_eq!(engine.paper_summary(run).unwrap().control_state, "stopped");
    let mut next = scenario(saved(&engine));
    next.start_uuid = "00000000-0000-4000-8000-000000000002".into();
    assert!(engine.paper_start(next).unwrap().context.is_some());
}

#[test]
fn settlement_waits_for_an_uncertain_retry_and_pays_the_final_holding_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut start = scenario(saved(&engine));
    start.scenario_revision = OBSERVED_REVISION.into();
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    let version = driver.summary.strategy_version_id.parse().unwrap();
    partial_then_uncertain_retry(&mut driver, &probe);
    // The confirmed partial holding stays visible while the 6-contract retry is checked.
    assert_eq!(driver.summary.cash, "9894750000");
    assert_eq!(driver.summary.reserved, "157880000");
    let checking = driver.summary.recovery.clone().unwrap();
    assert_eq!(checking.requested_quantity, "6");
    assert_eq!(checking.confirmed_quantity, "4");
    let market = receipt(&engine, run);
    assert_eq!(market.filled_quantity.as_deref(), Some("4"));
    assert_eq!(market.attempt_state.as_deref(), Some("dispatched"));
    let result = scenario(1).settlement_manifest.remove(0);
    driver.input(901000, Payload::Settlement(result.clone()));
    // Read again later with the same outcome, the waiting result is not a conflict.
    driver.input(
        901500,
        Payload::Settlement(SettlementManifestEntry {
            available_ms: 901500,
            ..result
        }),
    );
    assert_eq!(driver.summary.error_code, None);
    // The observed run continues until stopped; it stops after its market, still checking.
    engine.paper_control(run, Control::StopAfterMarket).unwrap();
    driver.input(901500, Payload::Advance);
    assert_eq!(driver.summary.control_state, "unresolved");
    assert_eq!(driver.summary.cash, "9894750000");
    assert!(driver.summary.pending_holdings);
    assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
    assert!(engine.paper_qualification(version).unwrap().is_none());
    // The explicit check retries the lookup; a miss refuses settlement and changes nothing.
    let before = engine.paper_summary(run).unwrap();
    assert_eq!(
        engine.paper_check_settlement(run).unwrap_err().code,
        "unresolved"
    );
    assert_eq!(engine.paper_summary(run).unwrap(), before);
    probe.plan(|p| p.hide_records = false);
    // 3 of the 6 filled: $0.7894 more debit; NO wins on the combined 7: $7 payout.
    let settled = engine.paper_check_settlement(run).unwrap().summary;
    assert_eq!(settled.control_state, "stopped");
    assert_eq!(settled.cash, "10515810000");
    assert_eq!(settled.reserved, "0");
    assert_eq!(
        count(
            &path,
            "SELECT held_quantity*10+count(*) FROM paper_settlements"
        ),
        71
    );
    assert_eq!(engine.paper_check_settlement(run).unwrap().summary, settled);
    let proof = engine.paper_qualification(version).unwrap().unwrap();
    assert_eq!(proof.filled_quantity, "7");
    assert_eq!(proof.settled_net, "515810000");
    assert_eq!(probe.sends(), 2);
    drop(engine);
    let engine = probe.open(&path);
    assert_eq!(engine.paper_summary(run).unwrap().cash, "10515810000");
    assert_eq!(probe.sends(), 2);
}

/// A result deferred while a purchase was checked, then a contradicting result read after the
/// check finished: the two are compared before either pays, so the conflict is recorded and
/// nothing is paid, whether the second arrives as a run input or at an explicit check.
#[test]
fn a_result_contradicting_a_deferred_one_pays_nothing() {
    for limits in [false, true] {
        for (explicit, hidden) in [(false, false), (true, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("paper.sqlite");
            let probe = Probe::default();
            let engine = probe.open(&path);
            let mut start = scenario(saved(&engine));
            start.scenario_revision = OBSERVED_REVISION.into();
            start.settings.limits = limits.then_some(DailyLimits {
                maximum_loss: 50 * DOLLAR,
                profit_target: None,
                resume_next_day: true,
            });
            let mut driver = Driver::from_start(&engine, start);
            let run = driver.context.run_id;
            partial_then_uncertain_retry(&mut driver, &probe);
            let deferred = scenario(1).settlement_manifest.remove(0);
            let first_report = deferred.clone();
            driver.input(901000, Payload::Settlement(deferred.clone()));
            let cash = driver.summary.cash.clone();
            let contradicting = SettlementManifestEntry {
                outcome_id: format!("{}:other", deferred.source_market_id),
                winning_side: match deferred.winning_side {
                    rules::Side::Yes => rules::Side::No,
                    rules::Side::No => rules::Side::Yes,
                },
                available_ms: 902000,
                ..deferred
            };
            let refused = if explicit {
                engine.paper_control(run, Control::StopAfterMarket).unwrap();
                driver.input(901500, Payload::Advance);
                probe.plan(|p| p.hide_records = hidden);
                engine.paper_check_settlement_with(run, vec![contradicting.clone()])
            } else {
                probe.plan(|p| p.hide_records = hidden);
                engine.paper_input(Input {
                    context: driver.context,
                    ordinal: driver.ordinal + 1,
                    virtual_ms: 902000,
                    payload: Payload::Settlement(contradicting.clone()),
                })
            };
            assert_eq!(
                refused.unwrap_err().code,
                if limits {
                    "report_conflict"
                } else {
                    "input_conflict"
                },
                "explicit {explicit}, limits {limits}"
            );
            let summary = engine.paper_summary(run).unwrap();
            if limits {
                assert_eq!(summary.control_state, "unresolved");
                assert_eq!(summary.error_code.as_deref(), Some("report_conflict"));
            }
            assert!(summary.cash.parse::<i64>().unwrap() <= cash.parse::<i64>().unwrap());
            assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
            let sends = probe.sends();
            drop(driver);
            drop(engine);
            if hidden && (limits || !explicit) {
                // Emulate an identifiable old dispute before restart's lookup changes run errors.
                Connection::open(&path).unwrap().execute(
                    "UPDATE paper_markets SET reason='full' WHERE run_id=?1 AND json_extract(summary,'$.deferred_final_ms') IS NOT NULL",
                    [run],
                ).unwrap();
            }
            probe.plan(|p| p.hide_records = false);
            let reopened = probe.open(&path);
            let receipt = reopened
                .paper_history(Some(run), None)
                .unwrap()
                .markets
                .into_iter()
                .find(|m| m.source_market_id == first_report.source_market_id)
                .unwrap();
            let cash = (summary.starting_balance.parse::<i64>().unwrap()
                - receipt.debit.unwrap().parse::<i64>().unwrap())
            .to_string();
            assert_eq!(
                reopened.paper_summary(run).unwrap().cash,
                cash,
                "reopen paid a disputed deferred result: explicit {explicit}, limits {limits}, hidden {hidden}"
            );
            assert!(reopened.paper_summary(run).unwrap().pending_holdings);
            assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
            for reports in [
                vec![],
                vec![first_report.clone()],
                vec![contradicting.clone()],
            ] {
                let checked = reopened.paper_check_settlement_with(run, reports);
                if limits && hidden {
                    assert_eq!(checked.unwrap_err().code, "report_conflict");
                } else {
                    checked.unwrap();
                }
                assert_eq!(reopened.paper_summary(run).unwrap().cash, cash);
                assert!(reopened.paper_summary(run).unwrap().pending_holdings);
                assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
            }
            assert_eq!(probe.sends(), sends, "recovery submitted another order");
            assert!(
                reopened
                    .paper_qualification(summary.strategy_version_id.parse().unwrap())
                    .unwrap()
                    .is_none()
            );
            if !hidden && (limits || !explicit) {
                // Emulate old persisted records that retained only the run/receipt conflict.
                Connection::open(&path).unwrap().execute(
                    "UPDATE paper_markets SET reason='full' WHERE run_id=?1 AND json_extract(summary,'$.deferred_final_ms') IS NOT NULL",
                    [run],
                ).unwrap();
                drop(reopened);
                let legacy = probe.open(&path);
                assert_eq!(
                    legacy.paper_summary(run).unwrap().cash,
                    cash,
                    "legacy conflict paid on reopen"
                );
                assert!(legacy.paper_summary(run).unwrap().pending_holdings);
                legacy
                    .paper_check_settlement_with(run, vec![first_report])
                    .unwrap();
                assert_eq!(legacy.paper_summary(run).unwrap().cash, cash);
                assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
                assert_eq!(probe.sends(), sends);
            }
        }
    }
}

#[test]
fn a_disputed_deferred_market_does_not_freeze_an_unrelated_holding() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut start = scenario(saved(&engine));
    start.scenario_revision = OBSERVED_REVISION.into();
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 50 * DOLLAR,
        profit_target: None,
        resume_next_day: true,
    });
    let mut driver = Driver::from_start(&engine, start);
    let run = driver.context.run_id;
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    let later = "KXBTC15M-RECOVERY-LATER";
    driver.source(
        900000,
        src::SourceEvent::RegisterMarket {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            descriptor: rules::MarketDescriptor {
                series_id: "btc15m".into(),
                market_id: later.into(),
                contract_id: "later".into(),
                open_ms: 901000,
                close_ms: 1801000,
            },
            bindings: vec![],
            capabilities: vec![],
        },
    );
    driver.source(
        900000,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: later.into(),
            verified: true,
        },
    );
    let bindings: Vec<_> = engine
        .paper_catalog(run)
        .unwrap()
        .into_iter()
        .filter(
            |b| matches!(&b.scope,rules::BindingScope::Contract {market_id,..} if market_id==later),
        )
        .collect();
    let update = |d: &mut Driver, at: u64, number: Option<u64>, yes: &str, no: &str| {
        d.source(
            at,
            src::SourceEvent::Update {
                stream: src::Stream::Book,
                token: d.context.tokens[src::Stream::Book as usize],
                updates: bindings
                    .iter()
                    .map(|b| src::BindingUpdate {
                        binding: b.clone(),
                        unit: rules::RuleUnit::ContractCents,
                        value: Some(match number {
                            Some(number) => src::ValueUpdate::Observation {
                                number,
                                value: price(
                                    if matches!(
                                        b.scope,
                                        rules::BindingScope::Contract {
                                            side: rules::Side::Yes,
                                            ..
                                        }
                                    ) {
                                        yes
                                    } else {
                                        no
                                    },
                                ),
                            },
                            None => src::ValueUpdate::Initialize(price(
                                if matches!(
                                    b.scope,
                                    rules::BindingScope::Contract {
                                        side: rules::Side::Yes,
                                        ..
                                    }
                                ) {
                                    yes
                                } else {
                                    no
                                },
                            )),
                        }),
                        valid_until_ms: Some(at + 10_000),
                    })
                    .collect(),
                coverage: vec![],
            },
        );
    };
    update(&mut driver, 900000, None, "35", "70");
    driver.source(
        901000,
        src::SourceEvent::Boundary {
            market_id: later.into(),
        },
    );
    update(&mut driver, 902000, Some(1), "35", "70");
    let book = |d: &Driver, at, number, available| Book {
        source_market_id: later.into(),
        source_contract_id: "later".into(),
        side: rules::Side::No,
        binding_id: bindings
            .iter()
            .find(|b| {
                matches!(
                    b.scope,
                    rules::BindingScope::Contract {
                        side: rules::Side::No,
                        ..
                    }
                )
            })
            .unwrap()
            .binding_id,
        source_generation: d.context.generation,
        value_transaction: d.context.last_value_transaction,
        observation_number: number,
        ask: price("25"),
        available_millionths: available,
        accepted_ms: at,
        valid_until_ms: at + 10_000,
    };
    update(&mut driver, 961000, Some(2), "80", "25");
    let offered = book(&driver, 961000, 2, 4_000_000);
    driver.input(961000, Payload::Book(offered));
    probe.plan(|p| {
        p.lose_replies = true;
        p.hide_records = true;
    });
    update(&mut driver, 962000, Some(3), "80", "25");
    let offered = book(&driver, 962000, 3, 3_000_000);
    driver.input(962000, Payload::Book(offered));
    let first = SettlementManifestEntry {
        source_market_id: later.into(),
        source_contract_id: "later".into(),
        close_ms: 1801000,
        outcome_id: "later:no".into(),
        winning_side: rules::Side::No,
        available_ms: 1801000,
    };
    driver.input(1801000, Payload::Settlement(first.clone()));
    probe.plan(|p| p.hide_records = false);
    assert_eq!(
        engine
            .paper_input(Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 1802000,
                payload: Payload::Settlement(SettlementManifestEntry {
                    outcome_id: "later:yes".into(),
                    winning_side: rules::Side::Yes,
                    available_ms: 1802000,
                    ..first
                })
            })
            .unwrap_err()
            .code,
        "report_conflict"
    );
    let cash = engine
        .paper_summary(run)
        .unwrap()
        .cash
        .parse::<i64>()
        .unwrap();
    let sends = probe.sends();
    drop(driver);
    drop(engine);
    let reopened = probe.open(&path);
    reopened
        .paper_check_settlement_with(run, vec![scenario(1).settlement_manifest.remove(0)])
        .unwrap();
    assert_eq!(
        reopened
            .paper_summary(run)
            .unwrap()
            .cash
            .parse::<i64>()
            .unwrap(),
        cash + 10 * DOLLAR
    );
    assert!(reopened.paper_summary(run).unwrap().pending_holdings);
    assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 1);
    assert_eq!(probe.sends(), sends);
    let markets = reopened.paper_history(Some(run), None).unwrap().markets;
    assert!(
        markets
            .iter()
            .find(|m| m.source_market_id == later)
            .unwrap()
            .payout
            .is_none()
    );
    assert_eq!(
        markets
            .iter()
            .find(|m| m.source_market_id == "KXBTC15M-PAPER-NEXT")
            .unwrap()
            .payout
            .as_deref(),
        Some("1000000000")
    );
}

#[test]
fn a_wrong_contract_or_close_cannot_replace_a_valid_deferred_result() {
    for wrong_close in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let probe = Probe::default();
        let engine = probe.open(&path);
        let mut start = scenario(saved(&engine));
        start.scenario_revision = OBSERVED_REVISION.into();
        let mut driver = Driver::from_start(&engine, start);
        let run = driver.context.run_id;
        partial_then_uncertain_retry(&mut driver, &probe);
        let deferred = scenario(1).settlement_manifest.remove(0);
        driver.input(901000, Payload::Settlement(deferred.clone()));
        let db = Connection::open(&path).unwrap();
        let saved = || -> String {
            db.query_row(
                "SELECT json_extract(summary,'$.deferred_entry') FROM paper_markets WHERE run_id=?1 AND source_market_id=?2",
                rusqlite::params![run, deferred.source_market_id], |row| row.get(0),
            ).unwrap()
        };
        let before = saved();
        let mut malformed = SettlementManifestEntry {
            available_ms: 902000,
            ..deferred.clone()
        };
        if wrong_close {
            malformed.close_ms += 1;
        } else {
            malformed.source_contract_id = "other".into();
        }
        driver.input(902000, Payload::Settlement(malformed));
        assert_eq!(saved(), before, "wrong close {wrong_close}");
        engine.paper_control(run, Control::StopAfterMarket).unwrap();
        driver.input(902000, Payload::Advance);
        probe.plan(|p| p.hide_records = false);
        let settled = engine.paper_check_settlement(run).unwrap().summary;
        assert_eq!(settled.cash, "10515810000");
        assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 1);
        assert_eq!(engine.paper_check_settlement(run).unwrap().summary, settled);
        assert_eq!(probe.sends(), 2);
    }
}

#[test]
fn recovery_keeps_newer_pause_and_stop_and_resume_waits_for_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    partial_then_uncertain_retry(&mut driver, &probe);
    engine.paper_control(run, Control::Pause).unwrap();
    engine.paper_control(run, Control::StopAfterMarket).unwrap();
    assert_eq!(
        engine.paper_control(run, Control::Resume).unwrap_err().code,
        "checking_purchase"
    );
    assert!(engine.paper_effective().0);
    probe.plan(|p| {
        p.lose_replies = false;
        p.hide_records = false;
    });
    driver.input(62500, Payload::Advance);
    let recovered = driver.summary.recovery.clone().unwrap();
    assert_eq!(recovered.state, "partial");
    assert_eq!(recovered.confirmed_quantity, "7");
    // Recovery establishes facts only; the user's Pause and Stop still apply.
    let (paused, stop_after, _) = engine.paper_effective();
    assert!(paused && stop_after);
    driver.observe(63000, 3, "80", "25");
    driver.input(
        63000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 3, 63000, 100_000_000)),
    );
    assert_eq!(probe.sends(), 2);
    engine.paper_control(run, Control::Resume).unwrap();
    driver.observe(64000, 4, "80", "25");
    driver.input(
        64000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 4, 64000, 100_000_000)),
    );
    assert_eq!(
        attempts(&path),
        vec![
            ("partial".into(), 10, 4),
            ("partial".into(), 6, 3),
            ("full".into(), 3, 3)
        ]
    );
    assert_eq!(probe.sends(), 3);
    assert!(engine.paper_effective().1);
}

#[test]
fn unconfirmed_partial_retry_through_a_reconnect_is_never_resent_then_completes_the_remainder() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let engine = probe.open(&path);
    let mut driver = Driver::start(&engine);
    let run = driver.context.run_id;
    partial_then_uncertain_retry(&mut driver, &probe);
    // The Kalshi feed drops and returns while the 6-contract retry is unconfirmed.
    for (at, state) in [
        (62100, src::Connection::Disconnected),
        (62200, src::Connection::Open),
    ] {
        driver.source(
            at,
            src::SourceEvent::Connection {
                provider: src::Provider::Kalshi,
                token: driver.context.tokens[src::Stream::Book as usize],
                state,
            },
        );
    }
    driver.reinitialize(62300, "80", "25");
    driver.source(
        62300,
        src::SourceEvent::Metadata {
            token: driver.context.tokens[src::Stream::Metadata as usize],
            market_id: "KXBTC15M-PAPER-NEXT".into(),
            verified: true,
        },
    );
    // Fresh qualifying evidence and liquidity: still nothing is sent while the outcome is unknown.
    driver.observe(63000, 3, "80", "25");
    driver.input(
        63000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 3, 63000, 100_000_000)),
    );
    assert_eq!(probe.sends(), 2);
    assert_eq!(receipt(&engine, run).reason, "checking_purchase");
    probe.plan(|p| {
        p.lose_replies = false;
        p.hide_records = false;
    });
    // The next input confirms 3 of 6 (7 held) and, without any Resume, its unspent fresh book
    // buys exactly the 3 still unfilled.
    driver.input(63500, Payload::Advance);
    assert_eq!(
        attempts(&path),
        vec![
            ("partial".into(), 10, 4),
            ("partial".into(), 6, 3),
            ("full".into(), 3, 3)
        ]
    );
    assert_eq!(probe.sends(), 3);
    assert!(!engine.paper_effective().0);
    // The objective is complete: later eligible liquidity is never a second purchase.
    driver.observe(64000, 4, "80", "25");
    driver.input(
        64000,
        Payload::Book(driver.side_book(rules::Side::No, "25", 4, 64000, 100_000_000)),
    );
    assert_eq!(probe.sends(), 3);
}

/// Child process body: one purchase with the configured exit, then an abrupt exit.
#[test]
fn recovery_child() {
    let Ok(point) = std::env::var("METTEN_RECOVERY_CHILD") else {
        return;
    };
    let path = std::env::var("METTEN_RECOVERY_PATH").unwrap();
    let probe = Probe::default();
    probe.plan(|p| match point.as_str() {
        "before_accept" => p.exit_before_accept = true,
        "after_accept" => p.exit_after_accept = true,
        _ => (),
    });
    let engine = probe.open(Path::new(&path));
    let mut driver = Driver::start(&engine);
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    std::process::exit(86);
}

#[test]
fn abrupt_exits_reopen_stopped_from_venue_evidence_without_resending() {
    for (point, accepted, recovered) in [
        ("before_accept", 0, None),
        ("after_accept", 1, Some("restart")),
        ("after_outcome", 1, None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "recovery_child",
                "--exact",
                "--nocapture",
                "--test-threads",
                "1",
            ])
            .env("METTEN_RECOVERY_CHILD", point)
            .env("METTEN_RECOVERY_PATH", &path)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(86), "{point}");
        let venue = "SELECT count(*) FROM paper_venue_orders";
        assert_eq!(count(&path, venue), accepted, "{point}");
        for _ in 0..2 {
            let probe = Probe::default();
            let engine = probe.open(&path);
            let summary = engine.paper_summary(1).unwrap();
            let recovery = summary.recovery.clone();
            if accepted == 0 {
                // A possibly sent order with no venue record stays unknown, never zero.
                assert_eq!(summary.control_state, "unresolved", "{point}");
                assert_eq!(summary.cash, "10000000000");
                assert_eq!(summary.reserved, "263130000");
                assert_eq!(recovery.unwrap().state, "dispatched");
                assert_eq!(
                    engine.paper_check_settlement(1).unwrap_err().code,
                    "unresolved"
                );
                let mut another = scenario(saved(&engine));
                another.start_uuid = "00000000-0000-4000-8000-000000000002".into();
                assert_eq!(engine.paper_start(another).unwrap_err().code, "run_active");
            } else {
                assert_eq!(summary.control_state, "stopped", "{point}");
                assert_eq!(summary.cash, "9736870000");
                assert_eq!(summary.reserved, "0");
                assert_eq!(
                    recovery.as_ref().and_then(|r| r.interrupted.as_deref()),
                    recovered
                );
            }
            // Crash recovery never resumes purchases or source playback.
            assert_eq!(
                engine.paper_control(1, Control::Resume).unwrap_err().code,
                "stale_run"
            );
            assert_eq!(probe.sends(), 0, "{point}");
            assert_eq!(count(&path, venue), accepted);
        }
        if accepted == 1 {
            let engine = Engine::open(&path).unwrap();
            assert_eq!(
                engine.paper_check_settlement(1).unwrap().summary.cash,
                "10736870000"
            );
            drop(engine);
            assert!(Engine::open(&path).is_ok());
        }
    }
}

/// Issue #99 decision 2: a paper run keeps quiet inputs in memory and writes its input record
/// with an event or once a second. A crash at each write boundary loses only unwritten inputs;
/// it reopens stopped, with cash, reservations, holdings and daily results matching exactly
/// what was written, never a fill without its debit or a settlement paid twice. A trigger
/// refuses the first unwritten step and the run's stop, then the engine is dropped without Quit.
/// (`abrupt_exits_reopen_stopped_from_venue_evidence_without_resending` covers a real exit
/// between an order and its fill, and between a fill and its commit.)
#[test]
fn crashes_between_paper_writes_reopen_with_only_written_money() {
    const START: &str = "10000000000";
    const BOUGHT: &str = "9736870000";
    const PAID: &str = "10736870000";
    let refuse = |when: &str| {
        format!(
            "CREATE TRIGGER crash {when} BEGIN SELECT RAISE(ABORT,'crash'); END;
             CREATE TRIGGER no_stop BEFORE UPDATE OF control_state ON paper_runs
             WHEN NEW.control_state IN ('stopped','unresolved')
             BEGIN SELECT RAISE(ABORT,'crash'); END;"
        )
    };
    for case in [
        "quiet",
        "after_checkpoint",
        "before_order",
        "before_settlement",
        "after_settlement",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let probe = Probe::default();
        let (run, checkpoint, written) = {
            let engine = probe.open(&path);
            let mut start = scenario(saved(&engine));
            start.settings.limits = Some(DailyLimits {
                maximum_loss: 50 * DOLLAR,
                profit_target: None,
                resume_next_day: false,
            });
            let mut driver = Driver::from_start(&engine, start);
            let run = driver.context.run_id;
            driver.enter();
            // At least a second after the opening's write: a checkpoint.
            driver.input(2000, Payload::Advance);
            let checkpoint = driver.ordinal;
            // Within the second: held in memory only.
            driver.input(2500, Payload::Advance);
            driver.input(2999, Payload::Advance);
            assert_eq!(
                driver.summary.completed_ordinal,
                (checkpoint + 2).to_string()
            );
            let db = Connection::open(&path).unwrap();
            let mut written = checkpoint;
            let fail = |driver: &mut Driver, at: u64, payload: Payload| {
                let input = Input {
                    context: driver.context,
                    ordinal: driver.ordinal + 1,
                    virtual_ms: at,
                    payload,
                };
                assert!(engine.paper_input(input).is_err(), "{case}");
            };
            match case {
                "quiet" => {}
                "after_checkpoint" => {
                    driver.input(3000, Payload::Advance);
                    written = driver.ordinal;
                }
                "before_order" => {
                    driver.update(61000, false);
                    // The refused input's decision evidence carries no input record.
                    written = driver.ordinal;
                    db.execute_batch(&refuse("BEFORE INSERT ON paper_attempts"))
                        .unwrap();
                    let book = Payload::Book(driver.book(10_000_000));
                    fail(&mut driver, 61000, book);
                }
                _ => {
                    driver.update(61000, false);
                    driver.input(61000, Payload::Book(driver.book(10_000_000)));
                    assert_eq!(driver.summary.cash, BOUGHT);
                    // The purchase's writes carry its input record; a refused settlement adds none.
                    written = driver.ordinal + i64::from(case == "after_settlement");
                    db.execute_batch(&refuse(if case == "before_settlement" {
                        "BEFORE INSERT ON paper_settlements"
                    } else {
                        // The settlement input's completion: its pending receipt is cleared.
                        "BEFORE UPDATE OF pending_ordinal ON paper_runs
                         WHEN NEW.pending_ordinal IS NULL AND OLD.pending_ordinal IS NOT NULL"
                    }))
                    .unwrap();
                    let settlement = scenario(1).settlement_manifest.remove(0);
                    fail(&mut driver, 901000, Payload::Settlement(settlement));
                }
            }
            // A crash: no Quit, nothing more written.
            drop(engine);
            db.execute_batch("DROP TRIGGER IF EXISTS crash; DROP TRIGGER IF EXISTS no_stop;")
                .unwrap();
            (run, checkpoint, written)
        };
        for pass in 0..2 {
            // Opening validates every balance against its attempts and settlements.
            let engine = probe.open(&path);
            let summary = engine.paper_summary(run).unwrap();
            assert_eq!(summary.control_state, "stopped", "{case}");
            assert_eq!(summary.reserved, "0", "{case}");
            assert_eq!(summary.completed_ordinal, written.to_string(), "{case}");
            let risk = summary.daily_risk.clone().unwrap();
            assert_eq!(risk.pending_attempts, "0", "{case}");
            match case {
                "quiet" | "after_checkpoint" | "before_order" => {
                    assert_eq!(summary.cash, START, "{case}");
                    assert!(attempts(&path).is_empty(), "{case}");
                    assert_eq!(risk.settled_net, "0", "{case}");
                    if case == "quiet" {
                        assert_eq!(summary.virtual_frontier_ms, "2000");
                        assert_eq!(written, checkpoint);
                    }
                }
                _ => {
                    assert_eq!(attempts(&path), vec![("full".into(), 10, 10)], "{case}");
                    let first = summary.cash.clone();
                    let checked = engine.paper_check_settlement(run).unwrap().summary;
                    let again = engine.paper_check_settlement(run).unwrap().summary;
                    if case == "before_settlement" && pass == 0 {
                        assert_eq!(first, BOUGHT);
                        assert!(summary.pending_holdings);
                    } else {
                        assert_eq!(first, PAID);
                    }
                    assert_eq!(checked.cash, PAID, "{case}");
                    assert_eq!(again.cash, PAID, "{case}");
                    assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 1);
                    let risk = again.daily_risk.unwrap();
                    assert_eq!(risk.settled_net, "736870000", "{case}");
                }
            }
            let bought = ["before_settlement", "after_settlement"].contains(&case);
            assert_eq!(probe.sends(), usize::from(bought), "{case}");
        }
    }
}

#[test]
fn unsent_intent_is_canceled_on_reopen_and_a_failed_intent_leaves_nothing() {
    for (trigger, attempted) in [
        ("BEFORE INSERT ON paper_attempts", 0),
        (
            "BEFORE UPDATE OF state ON paper_attempts WHEN NEW.state='dispatched'",
            1,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let probe = Probe::default();
        {
            let engine = probe.open(&path);
            let mut driver = Driver::start(&engine);
            driver.prepare();
            let db = Connection::open(&path).unwrap();
            db.execute_batch(&format!(
                "CREATE TRIGGER fail_step {trigger} BEGIN SELECT RAISE(ABORT,'controlled failure'); END"
            ))
            .unwrap();
            let input = Input {
                context: driver.context,
                ordinal: driver.ordinal + 1,
                virtual_ms: 61000,
                payload: Payload::Book(driver.book(10_000_000)),
            };
            assert_eq!(engine.paper_input(input).unwrap_err().code, "storage");
            assert_eq!(attempts(&path).len(), attempted);
            db.execute_batch("DROP TRIGGER fail_step").unwrap();
        }
        let engine = probe.open(&path);
        let summary = engine.paper_summary(1).unwrap();
        assert_eq!(summary.cash, "10000000000");
        assert_eq!(summary.reserved, "0");
        assert_eq!(summary.control_state, "stopped");
        if attempted == 1 {
            // Without its dispatch marker the intent provably never left: cancel and release.
            assert_eq!(attempts(&path), vec![("canceled".into(), 10, 0)]);
            let recovery = summary.recovery.unwrap();
            assert_eq!(recovery.state, "canceled");
            assert_eq!(recovery.interrupted.as_deref(), Some("restart"));
        }
        assert_eq!(probe.sends(), 0);
        let mut another = scenario(saved(&engine));
        another.start_uuid = "00000000-0000-4000-8000-000000000002".into();
        assert!(engine.paper_start(another).is_ok());
    }
}

#[test]
fn missing_unreadable_and_contradicting_venue_records_never_establish_an_outcome() {
    for case in [
        "plain",
        "missing",
        "unreadable",
        "charged_zero",
        "overflow",
        "result",
        "request",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let probe = Probe::default();
        {
            let engine = probe.open(&path);
            let mut driver = Driver::start(&engine);
            partial_then_uncertain_retry(&mut driver, &probe);
            // Quit checks the purchase; with no record it saves the run unresolved.
            engine.stop_and_save().unwrap();
            assert_eq!(engine.paper_summary(1).unwrap().control_state, "unresolved");
        }
        let db = Connection::open(&path).unwrap();
        db.execute_batch("DROP TRIGGER paper_venue_fixed; DROP TRIGGER paper_venue_kept; PRAGMA ignore_check_constraints=ON")
            .unwrap();
        let retry = "WHERE client_order_id LIKE '%-2'";
        match case {
            "missing" => db.execute_batch(&format!("DELETE FROM paper_venue_orders {retry}")),
            "unreadable" => db.execute_batch(&format!(
                "UPDATE paper_venue_orders SET side='maybe' {retry}"
            )),
            "charged_zero" => db.execute_batch(&format!(
                "UPDATE paper_venue_orders SET filled_quantity=0 {retry}"
            )),
            "overflow" => db.execute_batch(&format!(
                "UPDATE paper_venue_orders SET cost=9223372036854775807,fee=1 {retry}"
            )),
            "result" => db.execute_batch(&format!(
                "UPDATE paper_venue_orders SET filled_quantity=6,cost=150000000,fee=7880000 {retry}"
            )),
            "request" => db.execute_batch(&format!(
                "UPDATE paper_venue_orders SET price=24000000 {retry}"
            )),
            _ => Ok(()),
        }
        .unwrap();
        for _ in 0..2 {
            let engine = Probe::default().open(&path);
            let summary = engine.paper_summary(1).unwrap();
            let recovery = summary.recovery.clone().unwrap();
            if case == "plain" {
                assert_eq!(summary.control_state, "stopped");
                assert_eq!(recovery.state, "partial");
                assert_eq!(recovery.confirmed_quantity, "7");
                assert_eq!(summary.cash, "9815810000");
                continue;
            }
            // Established accounting stands; the retry stays reserved and purchases blocked.
            assert_eq!(summary.control_state, "unresolved", "{case}");
            assert_eq!(summary.cash, "9894750000");
            assert_eq!(summary.reserved, "157880000");
            assert_eq!(recovery.state, "dispatched");
            assert_eq!(recovery.confirmed_quantity, "4");
            assert_eq!(
                summary.error_code.as_deref(),
                ["charged_zero", "overflow", "result", "request"]
                    .contains(&case)
                    .then_some("report_conflict")
            );
            assert_eq!(
                engine.paper_check_settlement(1).unwrap_err().code,
                if summary.error_code.is_some() {
                    "report_conflict"
                } else {
                    "unresolved"
                }
            );
            // Restoring the record's matching fill must not lift the block.
            if case == "charged_zero" {
                db.execute_batch(&format!(
                    "UPDATE paper_venue_orders SET filled_quantity=3 {retry}"
                ))
                .unwrap();
            }
        }
    }
}

#[test]
fn contradictory_reply_blocks_purchases_even_after_a_matching_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let run;
    {
        let engine = probe.open(&path);
        let mut driver = Driver::start(&engine);
        run = driver.context.run_id;
        driver.prepare();
        // The reply says nothing filled; the venue's own record says all 10 did.
        probe.plan(|p| p.contradict_replies = true);
        let input = Input {
            context: driver.context,
            ordinal: driver.ordinal + 1,
            virtual_ms: 61000,
            payload: Payload::Book(driver.book(10_000_000)),
        };
        assert_eq!(
            engine.paper_input(input).unwrap_err().code,
            "report_conflict"
        );
        assert_eq!(receipt(&engine, run).reason, "checking_purchase");
        // Quit finds the matching record but must not let it override the contradiction.
        engine.stop_and_save().unwrap();
    }
    for _ in 0..2 {
        let engine = probe.open(&path);
        let summary = engine.paper_summary(run).unwrap();
        assert_eq!(summary.control_state, "unresolved");
        assert_eq!(summary.error_code.as_deref(), Some("report_conflict"));
        assert_eq!(summary.cash, "10000000000");
        assert_eq!(summary.reserved, "263130000");
        assert_eq!(summary.recovery.unwrap().state, "dispatched");
        assert_eq!(
            engine.paper_check_settlement(run).unwrap_err().code,
            "report_conflict"
        );
    }
    assert_eq!(probe.sends(), 1);
}

#[test]
fn malformed_reply_stays_blocked_after_a_matching_zero_lookup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    let run;
    {
        let engine = probe.open(&path);
        let mut driver = Driver::start(&engine);
        run = driver.context.run_id;
        driver.prepare();
        // Under one contract available: the venue records a zero fill, the reply claims "partial 0".
        probe.plan(|p| p.malformed_replies = true);
        let input = Input {
            context: driver.context,
            ordinal: driver.ordinal + 1,
            virtual_ms: 61000,
            payload: Payload::Book(driver.book(999_999)),
        };
        assert_eq!(
            engine.paper_input(input).unwrap_err().code,
            "report_conflict"
        );
        engine.stop_and_save().unwrap();
    }
    let engine = probe.open(&path);
    let summary = engine.paper_summary(run).unwrap();
    assert_eq!(summary.control_state, "unresolved");
    assert_eq!(summary.error_code.as_deref(), Some("report_conflict"));
    assert_ne!(summary.reserved, "0");
    assert_eq!(summary.recovery.unwrap().state, "dispatched");
}

#[test]
fn recovered_zero_fill_advances_its_receipt_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("paper.sqlite");
    let probe = Probe::default();
    probe.plan(|p| {
        p.lose_replies = true;
        p.hide_records = true;
    });
    let run;
    {
        let engine = probe.open(&path);
        let mut driver = Driver::start(&engine);
        run = driver.context.run_id;
        driver.prepare();
        driver.input(61000, Payload::Book(driver.book(999_999)));
        engine.stop_and_save().unwrap();
    }
    let revision = "SELECT sum(evidence_revision) FROM paper_markets";
    let checking = count(&path, revision);
    probe.plan(|p| p.hide_records = false);
    let engine = probe.open(&path);
    let summary = engine.paper_summary(run).unwrap();
    assert_eq!(summary.recovery.unwrap().state, "zero");
    assert_eq!(summary.reserved, "0");
    // The receipt changed with no cash movement, so its own revision must advance for the journal.
    assert!(count(&path, revision) > checking);
    assert_eq!(receipt(&engine, run).attempt_state.as_deref(), Some("zero"));
}

#[test]
fn explicit_check_and_reopen_preserve_a_deferred_final_result_receipt() {
    for reopen in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("paper.sqlite");
        let probe = Probe::default();
        let engine = probe.open(&path);
        let mut driver = Driver::start(&engine);
        let run = driver.context.run_id;
        partial_then_uncertain_retry(&mut driver, &probe);
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER fail_completion BEFORE UPDATE OF completed_ordinal ON paper_runs
        WHEN NEW.completed_ordinal > OLD.completed_ordinal AND NEW.completed_result='complete'
        BEGIN SELECT RAISE(ABORT,'controlled interruption after the settlement receipt'); END;",
        )
        .unwrap();
        let received_at = 1_201_000;
        let result = engine.paper_input(Input {
            context: driver.context,
            ordinal: driver.ordinal + 1,
            virtual_ms: received_at,
            payload: Payload::Settlement(scenario(1).settlement_manifest.remove(0)),
        });
        assert_eq!(result.unwrap_err().code, "storage");
        db.execute_batch("DROP TRIGGER fail_completion").unwrap();
        drop(db);
        assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 0);
        probe.plan(|plan| plan.hide_records = false);
        let settled = if reopen {
            drop(engine);
            probe.open(&path)
        } else {
            engine.paper_check_settlement(run).unwrap();
            engine
        };
        assert_eq!(settled.paper_summary(run).unwrap().cash, "10515810000");
        assert_eq!(count(&path, "SELECT count(*) FROM paper_settlements"), 1);
        assert_eq!(
            receipt(&settled, run).settlement_virtual_ms.as_deref(),
            Some("1201000")
        );
        assert_eq!(probe.sends(), 2);
        assert_eq!(settled.paper_summary(run).unwrap().control_state, "stopped");
    }
}
