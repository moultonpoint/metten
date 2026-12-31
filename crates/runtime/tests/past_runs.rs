//! Past runs and all-time totals (issue #173) through the dashboard's own HTTP API, against real
//! engine workspaces with made-up trades, compared with `metten export`.
use metten_engine::paper::*;
use metten_engine::strategy::Decimal;
use metten_engine::{Engine, StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
use metten_runtime::{
    backup,
    http::{DashboardState, HttpServerHandle},
    ledger,
};
use rusqlite::Connection;
use serde_json::Value;
use std::fs;

fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
#[path = "../../engine/tests/support/paper.rs"]
#[allow(dead_code)]
mod fixture;
use fixture::{Driver, saved, scenario};

const DAY_MS: i64 = 86_400_000;

struct Page {
    dir: tempfile::TempDir,
    server: HttpServerHandle,
}
impl Page {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("arena/buyer")).unwrap();
        let state = DashboardState::new(dir.path().to_path_buf(), None, false);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        Self { dir, server }
    }
    fn db(&self) -> std::path::PathBuf {
        self.dir.path().join("arena/buyer/session.sqlite")
    }
    fn open(&self) -> Engine {
        Engine::open(self.db()).unwrap()
    }
    fn get(&self, path: &str) -> (u16, Value) {
        let url = format!("http://{}{path}", self.server.local_addr());
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let reply = reqwest::get(url).await.unwrap();
            let status = reply.status().as_u16();
            let text = reply.text().await.unwrap();
            (status, serde_json::from_str(&text).unwrap())
        })
    }
    fn runs(&self) -> Value {
        let (status, body) = self.get("/api/strategies/buyer/runs");
        assert_eq!(status, 200, "{body}");
        body
    }
    fn edit(&self, sql: &str) {
        Connection::open(self.db())
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }
}

/// Starts the `n`th observed run, a day after the one before it.
fn start(engine: &Engine, n: u8) -> Driver<'_> {
    let mut start = scenario(saved(engine));
    start.start_uuid = format!("00000000-0000-4000-8000-{n:012}");
    start.scenario_revision = OBSERVED_REVISION.into();
    start.go_utc_ms += i64::from(n) * DAY_MS;
    Driver::from_start(engine, start)
}
/// Buys 10 at 25 cents in the run's second market.
fn buy(driver: &mut Driver) {
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
}
fn result(won: bool) -> SettlementManifestEntry {
    let mut result = scenario(1).settlement_manifest.remove(0);
    if !won {
        result.winning_side = match result.winning_side {
            rules::Side::Yes => rules::Side::No,
            rules::Side::No => rules::Side::Yes,
        };
    }
    result
}
/// Plays the `n`th run to its settled result, on an engine that then closes as a restart does.
fn played(page: &Page, n: u8, won: bool) {
    let engine = page.open();
    let mut driver = start(&engine, n);
    buy(&mut driver);
    driver.input(901000, Payload::Settlement(result(won)));
}

/// The totals and every listed run are the same records `metten export` returns, summed.
fn assert_equals_export(page: &Page, shown: &Value) {
    let export = backup::export(page.dir.path(), Some("buyer"), &[]).unwrap();
    let runs = export["databases"][0]["runs"].as_array().unwrap();
    let sum = |field: &str| -> i64 {
        runs.iter()
            .map(|r| r["accounting"][field].as_i64().unwrap())
            .sum()
    };
    let all = &shown["all_time"];
    assert_eq!(all["runs"], runs.len());
    let usd = |raw: i64| Value::from(ledger::format_usd_1e8(raw));
    assert_eq!(all["settled_net_usd"], usd(sum("settled_net_sum")));
    assert_eq!(all["total_fees_usd"], usd(sum("total_fees")));
    assert_eq!(all["wins"], sum("wins"));
    assert_eq!(all["losses"], sum("losses"));
    assert_eq!(all["unsettled_trades"], sum("unsettled_markets"));
    assert_eq!(
        all["settled_trades"],
        sum("markets_traded") - sum("unsettled_markets")
    );
    assert_eq!(
        all["first_started_utc_ms"].to_string(),
        runs[0]["run"]["go_utc_ms"].as_str().unwrap()
    );
    let listed = shown["runs"].as_array().unwrap();
    assert_eq!(listed.len(), runs.len());
    for (row, exported) in listed.iter().rev().zip(runs) {
        let run = &exported["run"];
        assert_eq!(row["run_id"], run["run_id"]);
        assert_eq!(row["strategy_version_id"], run["strategy_version_id"]);
        assert_eq!(row["trades"], exported["accounting"]["markets_traded"]);
        assert_eq!(row["wins"], exported["accounting"]["wins"]);
    }
}

#[test]
fn totals_and_runs_equal_the_export_across_restarts_and_versions() {
    let page = Page::new();
    played(&page, 1, true);
    played(&page, 2, false);
    // A later version of the strategy, whose run is still open with an unsettled holding.
    let engine = page.open();
    let text = include_str!("../../../examples/learning.json").replacen(
        "\"name\": \"",
        "\"name\": \"New ",
        1,
    );
    let reply = engine
        .strategies(StrategyRequest::Save {
            json: text.clone(),
            reviewed_json: text,
        })
        .unwrap();
    let StrategyResponse::Saved { version } = reply else {
        panic!("{reply:?}")
    };
    let mut third = scenario(version.id.parse().unwrap());
    third.start_uuid = format!("00000000-0000-4000-8000-{:012}", 3);
    third.scenario_revision = OBSERVED_REVISION.into();
    third.go_utc_ms += 3 * DAY_MS;
    let mut driver = Driver::from_start(&engine, third);
    buy(&mut driver);

    let shown = page.runs();
    assert_equals_export(&page, &shown);
    assert_eq!(shown["current_run_id"], "3");
    let rows = shown["runs"].as_array().unwrap();
    assert_eq!(rows[0]["ended_utc_ms"], Value::Null, "still running");
    assert_eq!(rows[0]["settled_net_usd"], Value::Null, "nothing settled");
    assert_eq!(rows[0]["unsettled_trades"], 1);
    assert_ne!(
        rows[0]["strategy_version_id"],
        rows[1]["strategy_version_id"]
    );
    assert_eq!(rows[1]["control_state"], "stopped");
    assert!(rows[1]["ended_utc_ms"].as_i64() > rows[1]["started_utc_ms"].as_i64());
    assert_eq!(shown["all_time"]["wins"], 1);
    assert_eq!(shown["all_time"]["losses"], 1);

    // Its result arrives, then Metten restarts and starts another run: each market still counts once.
    driver.input(901000, Payload::Settlement(result(true)));
    let settled = page.runs();
    assert_equals_export(&page, &settled);
    assert_eq!(
        settled["all_time"]["wins"], 2,
        "the open run's result was missed"
    );
    drop(engine);
    // Opening the workspace again is what records that the run stopped.
    drop(page.open());
    let ended = page.runs();
    assert_equals_export(&page, &ended);
    assert_eq!(ended["runs"][0]["control_state"], "stopped");
    played(&page, 4, false);
    let shown = page.runs();
    assert_equals_export(&page, &shown);
    assert_eq!(shown["all_time"]["settled_trades"], 4);
}

/// A result read after its run stopped belongs to that run, once, whichever run is current.
#[test]
fn a_late_result_and_a_reopened_run_count_once_under_their_own_run() {
    let page = Page::new();
    played(&page, 1, true);
    let engine = page.open();
    let mut driver = start(&engine, 2);
    buy(&mut driver);
    drop(engine);
    let engine = page.open();
    let held = page.runs();
    assert_eq!(held["all_time"]["unsettled_trades"], 1);
    assert_eq!(held["all_time"]["settled_trades"], 1);
    engine
        .paper_check_settlement_with(2, vec![result(false)])
        .unwrap();
    let shown = page.runs();
    assert_equals_export(&page, &shown);
    assert_eq!(shown["all_time"]["unsettled_trades"], 0);
    assert_eq!(shown["all_time"]["losses"], 1);
    assert_eq!(shown["runs"][0]["losses"], 1);
    drop(engine);

    // Run 2 as the engine leaves it when it reopens it: the same run, active again.
    page.edit("UPDATE paper_runs SET control_state='active',revision=revision+1 WHERE run_id=2");
    let reopened = page.runs();
    assert_equals_export(&page, &reopened);
    assert_eq!(reopened["all_time"]["runs"], 2);
    assert_eq!(reopened["runs"][0]["control_state"], "active");
    assert_eq!(reopened["runs"][0]["ended_utc_ms"], Value::Null);
}

/// The `n`th run, which a $1 profit ends for good at the next market unless it resumes the next day.
fn start_limited(engine: &Engine, n: u8, resume_next_day: bool) -> Driver<'_> {
    let mut start = scenario(saved(engine));
    start.start_uuid = format!("00000000-0000-4000-8000-{n:012}");
    start.scenario_revision = OBSERVED_REVISION.into();
    start.go_utc_ms += i64::from(n) * DAY_MS;
    start.settings.limits = Some(DailyLimits {
        maximum_loss: 50 * DOLLAR,
        profit_target: Some(DOLLAR),
        resume_next_day,
    });
    Driver::from_start(engine, start)
}
/// Settles the market bought in as won, which reaches the $1 target, and offers the next market.
fn win_and_go_on(driver: &mut Driver) {
    let token = driver.context.tokens[src::Stream::Metadata as usize];
    let next = "KXBTC15M-PAPER-THIRD";
    let descriptor = rules::MarketDescriptor {
        series_id: "btc15m".into(),
        market_id: next.into(),
        contract_id: "paper-third".into(),
        open_ms: 901000,
        close_ms: 1801000,
    };
    let register = src::SourceEvent::RegisterMarket {
        token,
        descriptor,
        bindings: vec![],
        capabilities: vec![],
    };
    driver.source(62000, register);
    let verified = src::SourceEvent::Metadata {
        token,
        market_id: next.into(),
        verified: true,
    };
    driver.source(62000, verified);
    driver.input(901000, Payload::Settlement(result(true)));
    if driver.summary.control_state != "stopped" {
        let market_id = next.into();
        driver.source(901000, src::SourceEvent::Boundary { market_id });
    }
}

/// A reason is shown only where the records prove it ended the run: a limit reached by a result
/// that came after the end, or before a restart that ended the run first, is not one.
#[test]
fn a_reason_is_named_only_when_it_ended_the_run() {
    let page = Page::new();
    let ended = |run: usize| {
        let row = page.runs()["runs"][0].clone();
        assert_eq!(row["run_id"], run.to_string());
        assert!(row["ended_utc_ms"].is_i64(), "{row}");
        (row["control_state"].clone(), row["end_reason"].clone())
    };
    let limit = |engine: &Engine, run| {
        let risk = engine.paper_summary(run).unwrap().daily_risk.unwrap();
        risk.stop_reason
    };

    // Ended by a restart; the result that reaches the target comes later.
    let engine = page.open();
    buy(&mut start_limited(&engine, 1, false));
    drop(engine);
    let engine = page.open();
    assert_eq!(ended(1), ("stopped".into(), Value::Null));
    engine
        .paper_check_settlement_with(1, vec![result(true)])
        .unwrap();
    assert_eq!(limit(&engine, 1).as_deref(), Some("daily_profit"));
    assert_eq!(ended(1), ("stopped".into(), Value::Null));

    // The target was reached while it ran, but a restart ended it before the limit did.
    let mut driver = start_limited(&engine, 2, false);
    buy(&mut driver);
    driver.input(901000, Payload::Settlement(result(true)));
    assert_eq!(limit(&engine, 2).as_deref(), Some("daily_profit"));
    drop(engine);
    let engine = page.open();
    assert_eq!(ended(2), ("stopped".into(), Value::Null));

    // The limit refused the next market, which is how it ends a run.
    let mut driver = start_limited(&engine, 3, false);
    buy(&mut driver);
    win_and_go_on(&mut driver);
    assert_eq!(ended(3), ("stopped".into(), "daily_profit".into()));

    // A conflicting report blocks a run for good whenever it comes, so it proves no ending. This
    // is the engine's own write for one that comes after the end.
    page.edit(
        "UPDATE paper_runs SET control_state='unresolved',error_code='report_conflict',
           revision=revision+1 WHERE run_id=3",
    );
    assert_eq!(ended(3).0, "unresolved");
    assert_ne!(ended(3).1, "report_conflict");
    // An error the engine ended a run with is one.
    page.edit(
        "UPDATE paper_runs SET control_state='stopped',error_code='input_gap',
           revision=revision+1 WHERE run_id=3",
    );
    assert_eq!(ended(3).1, "input_gap");

    // A run that resumes the next day carries on after a refusal, so the limit is not its end.
    let mut driver = start_limited(&engine, 4, true);
    buy(&mut driver);
    win_and_go_on(&mut driver);
    let markets = engine.paper_history(Some(4), None).unwrap().markets;
    assert!(
        (markets.iter()).any(|m| m.risk_block.as_deref() == Some("daily_entry_block")),
        "nothing was refused"
    );
    assert_ne!(driver.summary.control_state, "stopped");
    assert_eq!(limit(&engine, 4).as_deref(), Some("daily_profit"));
    drop(engine);
    drop(page.open());
    assert_eq!(ended(4), ("stopped".into(), Value::Null));
}

#[test]
fn a_past_run_opens_to_its_own_markets() {
    let page = Page::new();
    played(&page, 1, true);
    played(&page, 2, false);
    let export = backup::export(page.dir.path(), Some("buyer"), &[]).unwrap();
    let (status, current) = page.get("/api/strategies/buyer/history");
    assert_eq!((status, &current["run"]["run_id"]), (200, &"2".into()));
    for (index, run) in ["1", "2"].into_iter().enumerate() {
        let (status, opened) = page.get(&format!("/api/strategies/buyer/history?run={run}"));
        assert_eq!(status, 200, "{opened}");
        assert_eq!(opened["run"]["run_id"], run);
        let mut exported = export["databases"][0]["runs"][index]["markets"].clone();
        exported.as_array_mut().unwrap().reverse();
        assert_eq!(opened["markets"], exported);
    }
    assert_eq!(page.get("/api/strategies/buyer/history?run=9").0, 404);
    for bad in [
        "run=x",
        "run=",
        "run=-1",
        "run=99999999999999999999",
        "run",
        "RUN=1",
        "r%75n=1",
        "run=2&run=1",
        "before=9&run",
        "before=x",
        "before=2&before=1",
        "other=1",
    ] {
        // Neither list answers it, so none passes for the run or page that was asked for.
        for list in ["history", "runs"] {
            let path = format!("/api/strategies/buyer/{list}?{bad}");
            assert_eq!(page.get(&path).0, 400, "{path}");
        }
    }
    assert_eq!(page.get("/api/strategies/buyer/runs?run=1").0, 400);
    for good in [
        "history",
        "history?",
        "history?run=1&before=9",
        "runs?before=2",
    ] {
        let path = format!("/api/strategies/buyer/{good}");
        assert_eq!(page.get(&path).0, 200, "{path}");
    }
}

#[test]
fn what_is_missing_is_named_and_never_shown_as_zero() {
    let page = Page::new();
    let (status, body) = page.get("/api/strategies/buyer/runs");
    assert_eq!(status, 404, "{body}");
    assert!(body["error"].as_str().unwrap().contains("no saved records"));
    assert_eq!(page.get("/api/strategies/..%2Fbuyer/runs").0, 400);

    // A database without runs, then one whose only run never traded.
    drop(page.open());
    let none = page.runs();
    assert_eq!(none["all_time"]["runs"], 0);
    assert_eq!(none["all_time"]["first_started_utc_ms"], Value::Null);
    assert_eq!(none["current_run_id"], Value::Null);
    let engine = page.open();
    start(&engine, 1).prepare();
    let idle = page.runs();
    assert_eq!(idle["all_time"]["runs"], 1);
    for shown in [&none["all_time"], &idle["all_time"], &idle["runs"][0]] {
        assert_eq!(shown["settled_net_usd"], Value::Null);
        assert_eq!(shown["total_fees_usd"], Value::Null);
        assert_eq!(shown["settled_trades"], 0);
    }
    drop(engine);

    // An unreadable database says so, without the folder it is in.
    for suffix in ["-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{suffix}", page.db().display()));
    }
    fs::write(
        page.db(),
        "not a database, and long enough to be read as one".repeat(100),
    )
    .unwrap();
    let (status, body) = page.get("/api/strategies/buyer/runs");
    assert_eq!(status, 500, "{body}");
    assert!(body["all_time"].is_null());
    let error = body["error"].as_str().unwrap();
    assert!(error.contains("cannot be read"), "{error}");
    assert!(
        !error.contains(page.dir.path().to_str().unwrap()),
        "{error}"
    );
}

/// Makes one run's traded market unreadable without any engine write, so nothing marks the run changed.
const DAMAGE_RUN_1: &str = "PRAGMA ignore_check_constraints=ON;
     UPDATE paper_markets SET summary='{damaged' WHERE run_id=1 AND participated=1;";

/// The status answer never reads a past run's records, and a finished run is read once until it changes.
#[test]
fn a_damaged_past_run_is_named_and_neither_status_nor_a_kept_figure_reads_it() {
    let page = Page::new();
    played(&page, 1, true);
    played(&page, 2, false);
    let before = page.runs();
    page.edit(DAMAGE_RUN_1);

    // Status shows the current run without noticing: it reads no other.
    let (_, status) = page.get("/api/status");
    let score = &status["scorecard"]["strategies"][0];
    assert_eq!(
        (score["error"].clone(), &score["losses"]),
        (Value::Null, &1.into())
    );
    // Nothing says run 1 changed, so its kept figures are used and its markets not read again.
    assert_eq!(page.runs(), before);

    page.edit("UPDATE paper_runs SET revision=revision+1 WHERE run_id=1");
    let shown = page.runs();
    assert_eq!(
        shown["all_time"]["unreadable_runs"],
        serde_json::json!(["1"])
    );
    assert_eq!(shown["all_time"]["runs"], 2);
    assert_eq!(
        shown["all_time"]["wins"], 0,
        "a lost run must not be guessed"
    );
    assert_eq!(shown["runs"][0], before["runs"][0]);
    assert_eq!(
        shown["all_time"]["first_started_utc_ms"],
        Value::Null,
        "a later run's start is not when the record began"
    );
    let lost = &shown["runs"][1];
    assert_eq!(lost["run_id"], "1");
    assert!(lost["error"].is_string());
    for field in ["trades", "wins", "settled_net_usd", "total_fees_usd"] {
        assert_eq!(lost[field], Value::Null, "{field}");
    }

    // With no run left to count, no count is known either.
    page.edit(&DAMAGE_RUN_1.replace("run_id=1", "run_id=2"));
    page.edit("UPDATE paper_runs SET revision=revision+1 WHERE run_id=2");
    let all = &page.runs()["all_time"];
    assert_eq!(all["unreadable_runs"], serde_json::json!(["1", "2"]));
    for field in [
        "trades",
        "settled_trades",
        "unsettled_trades",
        "wins",
        "losses",
        "settled_net_usd",
        "total_fees_usd",
    ] {
        assert_eq!(all[field], Value::Null, "{field}");
    }
}

/// Copies run 1 with its market, purchase and result until there are `runs` runs of `markets`.
fn multiply(page: &Page, runs: i64, markets: i64) {
    let mut db = Connection::open(page.db()).unwrap();
    let names = |db: &Connection, table: &str, own: &[&str]| -> String {
        let columns: Vec<String> = db
            .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let rest = columns.into_iter().filter(|c| !own.contains(&c.as_str()));
        rest.collect::<Vec<_>>().join(",")
    };
    let run = names(
        &db,
        "paper_runs",
        &["run_id", "start_uuid", "go_utc_ms", "transition_market_id"],
    );
    let own = ["paper_market_id", "run_id", "source_market_id"];
    let market = names(&db, "paper_markets", &own);
    let own = ["attempt_id", "run_id", "paper_market_id", "outcome_id"];
    let attempt = names(&db, "paper_attempts", &own);
    let own = ["settlement_id", "run_id", "paper_market_id"];
    let settlement = names(&db, "paper_settlements", &own);
    let traded: i64 = db
        .query_row("SELECT paper_market_id FROM paper_attempts", [], |r| {
            r.get(0)
        })
        .unwrap();
    let tx = db.transaction().unwrap();
    for n in 2..=runs {
        let sql = format!("INSERT INTO paper_runs(run_id,start_uuid,go_utc_ms,{run})
             SELECT {n},printf('00000000-0000-4000-8000-%012d',{n}),go_utc_ms+{n}*{DAY_MS},{run} FROM paper_runs WHERE run_id=1");
        tx.execute_batch(&sql).unwrap();
    }
    for n in 0..markets - 2 {
        let (id, run) = (1000 + n, n % (runs - 1) + 2);
        let sql = format!("INSERT INTO paper_markets(paper_market_id,run_id,source_market_id,{market})
               SELECT {id},{run},'KXBTC15M-MADE-UP-{n}',{market} FROM paper_markets WHERE paper_market_id={traded};
             INSERT INTO paper_attempts(run_id,paper_market_id,outcome_id,{attempt})
               SELECT {run},{id},'made-up-{n}',{attempt} FROM paper_attempts WHERE paper_market_id={traded};
             INSERT INTO paper_settlements(run_id,paper_market_id,{settlement})
               SELECT {run},{id},{settlement} FROM paper_settlements WHERE paper_market_id={traded};");
        tx.execute_batch(&sql).unwrap();
    }
    // The engine refuses to open a workspace whose balances do not add up.
    tx.execute_batch(
        "UPDATE paper_runs AS r SET cash=starting_balance
           -(SELECT coalesce(sum(cost+fee),0) FROM paper_attempts a WHERE a.run_id=r.run_id)
           +(SELECT coalesce(sum(payout),0) FROM paper_settlements s WHERE s.run_id=r.run_id);",
    )
    .unwrap();
    tx.commit().unwrap();
}

/// Many runs come in pages, their totals always cover every run, and reading them never keeps the
/// trading engine from writing. Prints how long the request takes on 200 runs and 5,000 markets.
#[test]
fn two_hundred_runs_are_paged_and_reading_them_does_not_hold_up_trading() {
    let page = Page::new();
    played(&page, 1, true);
    let other = page.dir.path().join("arena/other");
    fs::create_dir(&other).unwrap();
    fs::copy(page.db(), other.join("session.sqlite")).unwrap();
    multiply(&page, 200, 5000);
    let path = "/api/strategies/buyer/runs";
    let timed = |path: &str| {
        let from = std::time::Instant::now();
        let (status, body) = page.get(path);
        assert_eq!(status, 200, "{body}");
        (body, from.elapsed())
    };
    let engine = page.open();
    let mut alone = std::time::Duration::ZERO;
    for _ in 0..5000 {
        let from = std::time::Instant::now();
        saved(&engine);
        alone = alone.max(from.elapsed());
    }
    println!("slowest of 5000 engine writes with nobody reading: {alone:?}");
    // Whether everything written so far is folded out of the log. A snapshot older than the last
    // write prevents it, so a fold during the read shows the reader let go of its snapshot.
    let log = Connection::open(page.db()).unwrap();
    let folded = || {
        log.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok(r.get::<_, i64>(1)? == r.get::<_, i64>(2)?)
        })
        .unwrap()
    };
    let from = std::time::Instant::now();
    let (first, cold, folds, other) = std::thread::scope(|scope| {
        let reading = scope.spawn(|| timed(path));
        // The engine keeps committing while the page reads the same database.
        let mut slowest = std::time::Duration::ZERO;
        let (mut folds, mut other) = (Vec::new(), None);
        while !reading.is_finished() {
            let write = std::time::Instant::now();
            saved(&engine);
            slowest = slowest.max(write.elapsed());
            while !folded() && !reading.is_finished() {
                // The read is under way: ask for another strategy's runs too.
                other.get_or_insert_with(|| {
                    scope.spawn(|| {
                        let asked = from.elapsed();
                        timed("/api/strategies/other/runs");
                        (asked, from.elapsed())
                    })
                });
                std::thread::sleep(std::time::Duration::from_micros(200));
            }
            folds.push(from.elapsed());
        }
        println!(
            "{} engine writes during the first read, slowest {slowest:?}",
            folds.len()
        );
        let (first, cold) = reading.join().unwrap();
        let other = other.expect("the read held no snapshot").join().unwrap();
        (first, cold, folds, other)
    });
    let during = folds
        .iter()
        .filter(|at| (cold / 4..cold * 3 / 4).contains(at));
    let during = during.count();
    println!("{during} of them folded in the middle half of the read");
    assert!(during > 0, "one snapshot was held for the whole read");
    println!(
        "another strategy's runs, asked at {:?}, came at {:?}",
        other.0, other.1
    );
    assert!(other.0 < cold / 2, "asked too late to tell");
    assert!(other.1 > cold * 3 / 4, "two past-run requests read at once");
    let (again, warm) = timed(path);
    assert_eq!(first, again);
    println!("runs request on 200 runs and 5,000 markets: first {cold:?}, then {warm:?}");
    println!("answer {} bytes", first.to_string().len());

    let mut ids = Vec::new();
    let mut next = path.to_owned();
    loop {
        let body = page.get(&next).1;
        assert_eq!(
            body["all_time"], first["all_time"],
            "every page has the full totals"
        );
        let rows = body["runs"].as_array().unwrap();
        assert!(rows.len() <= 25);
        ids.extend(
            rows.iter()
                .map(|r| r["run_id"].as_str().unwrap().parse::<i64>().unwrap()),
        );
        let Some(cursor) = body["next_cursor"].as_str() else {
            break;
        };
        next = format!("{path}?before={cursor}");
    }
    assert_eq!(ids, (1..=200).rev().collect::<Vec<_>>());
    let export = backup::export(page.dir.path(), Some("buyer"), &[]).unwrap();
    let runs = export["databases"][0]["runs"].as_array().unwrap();
    let net: i64 = runs
        .iter()
        .map(|r| r["accounting"]["settled_net_sum"].as_i64().unwrap())
        .sum();
    assert_eq!(
        first["all_time"]["settled_net_usd"],
        ledger::format_usd_1e8(net)
    );
    assert_eq!(first["all_time"]["settled_trades"], 4999);
}
