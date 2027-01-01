//! `metten replay --markets` and `--markets-file`: one row for each market, checked through the
//! command itself on invented recordings.

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const BASE: i64 = 1_700_000_000_000;
const MARKET_MS: i64 = 900_000;
const DOLLAR: i64 = 100_000_000;

/// What happens in one invented market. It opens at 55c and then offers YES at `ask`.
#[derive(Clone, Copy)]
struct Market {
    ask: &'static str,
    offered: &'static str,
    /// A YES bid of 65c for this many contracts, a minute after the opening.
    bid: Option<&'static str>,
    winner: Option<&'static str>,
}
/// Bought at 40c, in full, and won.
const WON: Market = Market {
    ask: "40",
    offered: "10",
    bid: None,
    winner: Some("yes"),
};
const LOST: Market = Market {
    winner: Some("no"),
    ..WON
};
const UNKNOWN: Market = Market {
    winner: None,
    ..WON
};
const PARTIAL: Market = Market {
    offered: "2",
    ..WON
};
const SOLD: Market = Market {
    bid: Some("10"),
    ..WON
};
const PART_SOLD: Market = Market {
    bid: Some("1"),
    ..WON
};
const NO_TRADE: Market = Market { ask: "55", ..WON };

fn open_utc(n: usize) -> i64 {
    BASE + 2_000 + n as i64 * (MARKET_MS + 10_000)
}
fn ticker(n: usize) -> String {
    format!("KXBTC15M-ROW{n}")
}

fn tape(markets: &[Market]) -> String {
    let values = |n: usize, at: i64, ask: &str, offered: &str, bid: &str, bids: &str| {
        let value = |field: &str, side: &str, value: &str, quantity: &str| {
            json!({
                "source": "kalshi", "field": field, "side": side, "market": ticker(n),
                "value": value, "quantity": quantity, "identity": format!("{field}-{side}-{at}"),
            })
        };
        json!([{ "utc": at, "stream": 0, "values": [
            value("bid", "yes", bid, bids),
            value("buyable_ask", "yes", ask, offered),
            value("bid", "no", "30", "10"),
            value("buyable_ask", "no", "70", "10"),
        ]}])
    };
    let frame = |at: i64, listed: Option<usize>| {
        json!({
            "v": 1, "read_utc": at, "now_utc": at, "open": [true, false, false, false],
            "heard_utc": [at, null, null, null, null, null], "epochs": [1, 1, 1, 1, 1, 1],
            "confirmations": [[at, 0]],
            "markets": listed.map_or(json!([]), |n| json!([{
                "ticker": ticker(n), "contract": format!("{}-C", ticker(n)),
                "open_utc": open_utc(n), "verified": true, "opening": "85000",
            }])),
        })
    };
    let mut frames = vec![];
    for (n, market) in markets.iter().enumerate() {
        let open = open_utc(n);
        for at in [open - 2_000, open - 1_000] {
            let mut listed = frame(at, Some(n));
            listed["seeds"] = values(n, at, "55", "10", "30", "10");
            frames.push(listed);
        }
        let mut offer = frame(open + 500, Some(n));
        offer["changes"] = values(n, open + 500, market.ask, market.offered, "30", "10");
        frames.push(offer);
        if let Some(bids) = market.bid {
            let mut bid = frame(open + 60_000, Some(n));
            bid["changes"] = values(n, open + 60_000, "70", "10", "65", bids);
            frames.push(bid);
        }
        let close = open + MARKET_MS;
        let mut end = frame(close + 2_000, None);
        end["rotated"] = true.into();
        if let Some(winner) = market.winner {
            end["results"] = json!([{
                "market": ticker(n), "winner": winner, "close_utc": close,
                "accepted_utc": close + 1_000,
            }]);
        }
        frames.push(end);
    }
    frames.iter().map(|f| format!("{f}\n")).collect()
}

/// Buys YES below `below` cents; sells at a gain of 20 cents.
fn strategy(name: &str, series: &str, below: &str) -> String {
    let input = |id: &str, field: &str| {
        json!({
            "id": id, "source": "kalshi", "instrument": "current_contract", "field": field,
            "unit": "contract_cents", "side": "selected_side",
        })
    };
    let compare = |left: &str, comparison: &str, right: &str| {
        json!({
            "type": "compare", "left": { "reference": left }, "comparison": comparison,
            "right": { "value": right, "unit": "contract_cents" },
        })
    };
    json!({
        "format": 2, "name": name, "series": series,
        "inputs": [input("ask", "buyable_ask"), input("bid", "bid")],
        "purchase_options": [{
            "id": "buy_yes", "side": { "type": "fixed", "side": "yes" },
            "when": compare("ask", "less_than", below),
        }],
        "exits": [{ "id": "gain", "when": compare("position_gain", "at_least", "20") }],
    })
    .to_string()
}

struct Case {
    dir: PathBuf,
}
impl Case {
    /// A folder with the strategy `buyer.json`, settings for 3 contracts a market, and `tape`.
    fn new(name: &str, tape: &str) -> Self {
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("replay-markets-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("strategies")).unwrap();
        fs::create_dir(dir.join("out")).unwrap();
        fs::write(dir.join("tape.jsonl"), tape).unwrap();
        let case = Self { dir };
        case.strategy("buyer.json", &strategy("Buyer", "KXBTC15M", "45"));
        case.settings(json!({}));
        case
    }
    fn strategy(&self, file: &str, text: &str) {
        fs::write(self.dir.join("strategies").join(file), text).unwrap();
    }
    fn settings(&self, changed: Value) {
        let mut settings = json!({
            "quantity": "3", "minimum_price": "1", "maximum_price": "99",
            "starting_balance": "100", "maximum_loss": "25", "profit_target": null,
            "resume_next_day": true,
        });
        for (key, value) in changed.as_object().unwrap() {
            settings[key] = value.clone();
        }
        fs::write(self.dir.join("settings.json"), settings.to_string()).unwrap();
    }
    fn replay(&self, options: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_metten"))
            .current_dir(&self.dir)
            .arg("replay")
            .args(options)
            .args(["strategies", "settings.json", "tape.jsonl"])
            .output()
            .unwrap()
    }
    /// The report with rows, after checking that they add up to its totals.
    fn markets(&self) -> Value {
        let done = self.replay(&["--markets"]);
        assert!(done.status.success(), "{}", text(&done.stderr));
        let report = serde_json::from_slice(&done.stdout).unwrap();
        adds_up(&report);
        report
    }
    fn out(&self) -> Vec<String> {
        (fs::read_dir(self.dir.join("out")).unwrap())
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect()
    }
}
fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap()
}

/// `1.25` as 125,000,000.
fn e8(usd: &Value) -> i64 {
    let (whole, part) = usd.as_str().unwrap().split_once('.').unwrap();
    format!("{whole}{part:0<8}").parse().unwrap()
}
fn adds_up(report: &Value) {
    for strategy in report["strategies"].as_array().unwrap() {
        let rows: Vec<_> = (report["markets"].as_array().unwrap().iter())
            .filter(|row| row["strategy_file"] == strategy["strategy_file"])
            .collect();
        let sum = |key: &str| -> i64 {
            (rows.iter().filter(|row| !row[key].is_null()))
                .map(|row| row[key].as_i64().unwrap())
                .sum()
        };
        assert_eq!(rows.len() as u64, strategy["markets_seen"]);
        assert_eq!(sum("contracts_bought"), strategy["filled_contracts"]);
        assert_eq!(sum("fee_usd_1e8"), e8(&strategy["total_fees_usd"]));
        assert_eq!(
            sum("realized_net_usd_1e8"),
            e8(&strategy["settled_net_usd"])
        );
        let paid: i64 = (rows.iter().filter(|row| row["winning_side"] == row["side"]))
            .map(|row| {
                let held = |key: &str| row[key].as_i64().unwrap();
                (held("contracts_bought") - held("contracts_sold")) * DOLLAR
            })
            .sum();
        assert_eq!(
            paid + sum("sale_proceeds_usd_1e8") - sum("cost_usd_1e8") - sum("fee_usd_1e8"),
            e8(&strategy["ending_cash_usd"]) - e8(&strategy["starting_balance_usd"]),
        );
    }
}

/// Everything a row says after its strategy, ticker and opening time.
fn told(row: &Value) -> Value {
    json!([
        row["side"],
        row["contracts_bought"],
        row["contracts_sold"],
        row["cost_usd_1e8"],
        row["sale_proceeds_usd_1e8"],
        row["fee_usd_1e8"],
        row["realized_net_usd_1e8"],
        row["winning_side"],
    ])
}

#[test]
fn each_market_gets_one_exact_row() {
    let markets = [WON, LOST, PARTIAL, SOLD, PART_SOLD, NO_TRADE, UNKNOWN];
    let report = Case::new("rows", &tape(&markets)).markets();
    let rows = report["markets"].as_array().unwrap();
    for (n, row) in rows.iter().enumerate() {
        assert_eq!(row["strategy_file"], "strategies/buyer.json");
        assert_eq!(row["ticker"], ticker(n));
        assert_eq!(row["open_utc_ms"], open_utc(n));
        assert_eq!(row.as_object().unwrap().len(), 11);
    }
    // Three contracts at 40c cost $1.20 and a fee of $0.0504.
    assert_eq!(
        rows.iter().map(told).collect::<Vec<_>>(),
        [
            json!(["yes", 3, 0, 120_000_000, 0, 5_040_000, 174_960_000, "yes"]),
            json!(["yes", 3, 0, 120_000_000, 0, 5_040_000, -125_040_000, "no"]),
            json!(["yes", 2, 0, 80_000_000, 0, 3_360_000, 116_640_000, "yes"]),
            // All sold at 65c, for another $0.0478: the result of the market no longer matters.
            json!([
                "yes",
                3,
                3,
                120_000_000,
                195_000_000,
                9_820_000,
                65_180_000,
                "unknown"
            ]),
            // One sold at 65c, the other two paid out.
            json!([
                "yes",
                3,
                1,
                120_000_000,
                65_000_000,
                6_640_000,
                138_360_000,
                "yes"
            ]),
            json!([null, 0, 0, 0, 0, 0, null, "unknown"]),
            json!(["yes", 3, 0, 120_000_000, 0, 5_040_000, null, "unknown"]),
        ]
    );
    assert_eq!(report["metten_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["all_strategies_replayed"], true);
}

#[test]
fn a_part_sold_market_without_a_result_keeps_what_the_sale_realized() {
    let market = Market {
        winner: None,
        ..PART_SOLD
    };
    let report = Case::new("part-sold", &tape(&[market])).markets();
    assert_eq!(
        told(&report["markets"][0]),
        json!([
            "yes",
            3,
            1,
            120_000_000,
            65_000_000,
            6_640_000,
            21_720_000,
            "unknown"
        ])
    );
}

#[test]
fn a_run_that_ends_early_has_rows_only_up_to_its_end() {
    let case = Case::new("early", &tape(&[WON, WON, WON]));
    case.settings(json!({ "profit_target": "1", "resume_next_day": false }));
    let report = case.markets();
    assert_eq!(report["strategies"][0]["control_state"], "stopped");
    assert_eq!(report["strategies"][0]["markets_traded"], 1);
    let rows = report["markets"].as_array().unwrap();
    // The run ended as the second market opened: that one was seen, the third never.
    assert_eq!(
        (rows.iter())
            .map(|row| json!([row["ticker"], row["contracts_bought"]]))
            .collect::<Vec<_>>(),
        [json!([ticker(0), 3]), json!([ticker(1), 0])]
    );
}

#[test]
fn two_strategies_have_their_own_rows() {
    let case = Case::new("two", &tape(&[WON, LOST]));
    case.strategy("strict.json", &strategy("Strict", "KXBTC15M", "20"));
    let report = case.markets();
    let bought: Vec<_> = (report["markets"].as_array().unwrap().iter())
        .map(|row| json!([row["strategy_file"], row["ticker"], row["contracts_bought"]]))
        .collect();
    assert_eq!(
        bought,
        [
            json!(["strategies/buyer.json", ticker(0), 3]),
            json!(["strategies/buyer.json", ticker(1), 3]),
            json!(["strategies/strict.json", ticker(0), 0]),
            json!(["strategies/strict.json", ticker(1), 0]),
        ]
    );
}

#[test]
fn the_plain_report_is_unchanged_by_the_option() {
    let case = Case::new("plain", &tape(&[WON, LOST]));
    let plain = case.replay(&[]);
    assert!(plain.status.success());
    let mut plain: Value = serde_json::from_slice(&plain.stdout).unwrap();
    let mut rows = case.markets();
    for key in [
        "metten_version",
        "all_strategies_replayed",
        "recording_files",
        "markets",
    ] {
        assert!(plain.get(key).is_none(), "{key}");
        assert!(rows.as_object_mut().unwrap().remove(key).is_some(), "{key}");
    }
    for report in [&mut plain, &mut rows] {
        report["total_elapsed_ms"].take();
        report["strategies"][0]["elapsed_ms"].take();
    }
    assert_eq!(plain, rows);
}

#[test]
fn a_file_gets_the_rows_and_the_screen_does_not() {
    let recorded = tape(&[WON, LOST]) + "{\"v\":1,\"read_utc\":17000";
    let case = Case::new("file", &recorded);
    let done = case.replay(&["--markets-file", "out/rows.json"]);
    assert!(done.status.success(), "{}", text(&done.stderr));
    assert_eq!((text(&done.stdout), text(&done.stderr)), ("done\n", ""));
    assert_eq!(case.out(), ["rows.json"]);
    let written = fs::read(case.dir.join("out/rows.json")).unwrap();
    let report: Value = serde_json::from_slice(&written).unwrap();
    adds_up(&report);
    assert_eq!(report["markets"], case.markets()["markets"]);
    assert_eq!(
        report["recording_files"],
        json!([{ "name": "tape.jsonl", "bytes": recorded.len() }])
    );
    assert_eq!(
        report["recording"]["incomplete_files"],
        json!(["tape.jsonl"])
    );
}

#[test]
fn what_a_replay_notes_on_the_way_stays_off_the_screen() {
    // The second market is listed only after it opened, so it is not entered.
    let recorded = tape(&[WON, WON]);
    let late: Vec<_> = (recorded.lines().enumerate())
        .filter_map(|(n, line)| (![4, 5].contains(&n)).then_some(line))
        .collect();
    let case = Case::new("quiet", &late.join("\n"));
    assert!(text(&case.replay(&[]).stderr).contains("not entered"));
    let done = case.replay(&["--markets-file", "out/rows.json"]);
    assert_eq!((text(&done.stdout), text(&done.stderr)), ("done\n", ""));
}

#[test]
fn an_existing_file_is_kept() {
    let case = Case::new("existing", &tape(&[WON]));
    fs::write(case.dir.join("out/rows.json"), "mine").unwrap();
    let done = case.replay(&["--markets-file", "out/rows.json"]);
    assert_eq!((done.status.code(), text(&done.stdout)), (Some(1), ""));
    assert!(text(&done.stderr).contains("already exists"));
    assert_eq!(case.out(), ["rows.json"]);
    let kept = fs::read(case.dir.join("out/rows.json")).unwrap();
    assert_eq!(text(&kept), "mine");
}

#[test]
fn one_failed_strategy_is_named_and_fails_the_command() {
    let case = Case::new("failed", &tape(&[WON]));
    // Nothing of this one's series is in the recording.
    case.strategy("other.json", &strategy("Other", "KXETH15M", "45"));
    let done = case.replay(&["--markets-file", "out/rows.json"]);
    assert_eq!((done.status.code(), text(&done.stdout)), (Some(1), ""));
    let error = text(&done.stderr);
    assert!(error.contains("strategies/other.json"), "{error}");
    assert!(error.contains("series_not_recorded"), "{error}");
    assert!(!error.contains("buyer"), "{error}");
    let written = fs::read(case.dir.join("out/rows.json")).unwrap();
    let report: Value = serde_json::from_slice(&written).unwrap();
    assert_eq!(report["all_strategies_replayed"], false);
    assert_eq!(report["strategies"][0]["error"], Value::Null);
    assert!(report["strategies"][1]["error"].is_string());
    assert_eq!(report["markets"].as_array().unwrap().len(), 1);
    // On the screen the report comes with the same exit code, and the plain one stays a success.
    let shown = case.replay(&["--markets"]);
    assert_eq!(shown.status.code(), Some(1));
    let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(shown["markets"], report["markets"]);
    assert!(case.replay(&[]).status.success());
}

#[test]
fn a_strategy_that_would_be_skipped_is_an_error() {
    let case = Case::new("skipped", &tape(&[WON]));
    case.strategy("broken.json", "{}");
    for hourly in [false, true] {
        if hourly {
            fs::remove_file(case.dir.join("strategies/broken.json")).unwrap();
            case.strategy("broken-hourly.json", &strategy("Hourly", "KXBTCD", "45"));
        }
        let done = case.replay(&["--markets-file", "out/rows.json"]);
        assert_eq!((done.status.code(), text(&done.stdout)), (Some(1), ""));
        assert!(text(&done.stderr).contains("strategies/broken"));
        assert_eq!(case.out(), [""; 0]);
        assert!(case.replay(&[]).status.success());
    }
}

#[test]
fn a_failed_replay_leaves_no_file() {
    let case = Case::new("no-file", "not a recording\n");
    let done = case.replay(&["--markets-file", "out/rows.json"]);
    assert_eq!((done.status.code(), text(&done.stdout)), (Some(1), ""));
    assert!(text(&done.stderr).contains("no valid observed frames"));
    assert_eq!(case.out(), [""; 0]);
}
