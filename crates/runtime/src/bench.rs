//! What the paper arena costs on a live-rate feed, and proof that its records do not change.
//!
//! `arena_cpu` runs the whole live path (sockets, decoding, source state, fan-out, tick recorder,
//! playback, engines, SQLite) against an invented exchange on this machine and prints CPU and the
//! delay from the exchange's write to each strategy's saved decision:
//!
//! ```text
//! cargo test --release --locked -p metten-runtime --lib -- \
//!   --ignored --exact bench::arena_cpu --nocapture
//! ```
//!
//! `METTEN_BENCH_SECS` sets the measured seconds (default 60) and `METTEN_BENCH_SCALE` multiplies
//! the message rate (default 1, a busy live hour). `same_updates_leave_the_same_records` checks a
//! fixed input against digests taken before any speed work; `METTEN_BENCH_TAPE=<file or folder>`
//! with the ignored `tape_records` prints the same digests for a recorded tape.

use crate::{
    ContainerSession, SeriesFeed, SourceFeed, arena,
    paper::{self, Frame, FrameMarket, FrameValue},
    provider_credential::{EnvFileSource, FileEnvStore},
    providers::{Environment, transport::Transport},
    replay::{RecorderConfig, TickRecorder, open_recording},
};
use futures_util::{SinkExt, StreamExt};
use metten_engine::{
    Engine,
    paper::{Input, Payload, Request, decode_request},
    sources::Stream,
    strategy::{Decimal, MarketSeries, Side, Source},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::{BTreeMap, HashMap},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::tungstenite::Message;

const WINDOW_MS: i64 = 900_000;
const EXCHANGE: &str = "bench-exchange";
/// The strategies of the measured live arena.
const STRATEGIES: [(&str, &str); 4] = [
    ("learning", include_str!("../../../examples/learning.json")),
    (
        "learning-tight-cap",
        include_str!("../../../examples/learning-tight-cap.json"),
    ),
    (
        "reversal-2tick",
        include_str!("../../../examples/reversal-2tick.json"),
    ),
    (
        "eth15m-reversal-2tick",
        include_str!("../../../examples/eth15m-reversal-2tick.json"),
    ),
];
const EXITS: (&str, &str) = (
    "reversal-2tick-exits",
    include_str!("../../../examples/reversal-2tick-exits.json"),
);
const SETTINGS: &str = include_str!("../../../examples/paper-settings.example.json");

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        (self.next() >> 11) % n
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1_u64 << 53) as f64
    }
}

/// The YES bid, in tenths of a cent, `secs` into a market: an early leader, its collapse, a
/// cheap spell and then a slow drift, so every strategy's rules are reached.
fn target(secs: f64) -> i64 {
    let points = [
        (0.0, 500.0),
        (10.0, 720.0),
        (30.0, 420.0),
        (65.0, 230.0),
        (85.0, 260.0),
        (120.0, 450.0),
        (300.0, 600.0),
        (900.0, 900.0),
    ];
    let next = points.iter().position(|(t, _)| *t > secs).unwrap_or(7);
    let ((t0, p0), (t1, p1)) = (points[next.max(1) - 1], points[next.max(1)]);
    (p0 + (p1 - p0) * ((secs - t0) / (t1 - t0)).clamp(0.0, 1.0)) as i64
}

/// One market's resting orders: price in tenths of a cent to contracts, per side (YES, NO).
struct Book {
    sides: [BTreeMap<i64, i64>; 2],
}
/// Gives the exchange's every new best quantity its own number, so a decision names the message it
/// answers.
static QUANTITY: AtomicU64 = AtomicU64::new(1_000);
impl Book {
    fn new(yes: i64) -> Self {
        let level = |best: i64| (1..=best / 4).map(|n| (n * 4, 500 + n)).collect();
        Self {
            sides: [level(yes), level(990 - yes)],
        }
    }
    fn best(&self, side: usize) -> i64 {
        *self.sides[side].last_key_value().unwrap().0
    }
    fn add(&mut self, side: usize, price: i64, delta: i64) -> (usize, i64, i64) {
        let quantity = self.sides[side].entry(price).or_default();
        *quantity += delta;
        if *quantity == 0 {
            self.sides[side].remove(&price);
        }
        (side, price, delta)
    }
    /// Deltas that change a best price or its size, to the new size `number`.
    fn change(&mut self, rng: &mut Rng, target: i64, number: u64) -> Vec<(usize, i64, i64)> {
        let mut deltas = vec![];
        let up = self.best(0) < target;
        // The side whose bid improves; the other side must first leave the crossing price.
        let side = usize::from(!up);
        if (self.best(0) - target).abs() > 8 && rng.below(4) == 0 {
            let price = self.best(side) + 1 + rng.below(3) as i64;
            while self.best(1 - side) + price > 999 {
                let (best, quantity) = self.sides[1 - side].pop_last().unwrap();
                deltas.push((1 - side, best, -quantity));
            }
            deltas.push(self.add(side, price, number as i64));
        } else {
            let side = rng.below(2) as usize;
            let (&best, &old) = self.sides[side].last_key_value().unwrap();
            deltas.push(self.add(side, best, number as i64 - old));
        }
        deltas
    }
    /// A delta below the best price: it confirms the stream without changing a quote.
    fn quiet(&mut self, rng: &mut Rng) -> (usize, i64, i64) {
        let side = rng.below(2) as usize;
        let price = (self.best(side) - 1 - rng.below(80) as i64).max(1);
        let held = self.sides[side].get(&price).copied().unwrap_or(0);
        let delta = if held > 50 { -held } else { 25 };
        self.add(side, price, delta)
    }
}

// ---- The live-rate measurement ----

/// When the exchange wrote each numbered quote, while a measurement runs.
static SENT: Mutex<Option<HashMap<u64, Instant>>> = Mutex::new(None);
static DELAYS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// Each quote written while measuring, once for every strategy that reads its series.
static EXPECTED: AtomicU64 = AtomicU64::new(0);
static INPUTS: AtomicU64 = AtomicU64::new(0);
static MESSAGES: AtomicU64 = AtomicU64::new(0);
static LATE_US: AtomicU64 = AtomicU64::new(0);
static MEASURING: AtomicBool = AtomicBool::new(false);
static RUNNING: AtomicBool = AtomicBool::new(false);
thread_local!(static LAST: Cell<u64> = const { Cell::new(0) });

/// Called by the playback driver once an input is saved. True while a measurement runs.
pub(crate) fn decided(input: &Input) -> bool {
    if !RUNNING.load(Ordering::Relaxed) {
        return false;
    }
    let measuring = MEASURING.load(Ordering::Relaxed);
    INPUTS.fetch_add(u64::from(measuring), Ordering::Relaxed);
    if let Payload::SourceBook { books, .. } = &input.payload {
        for book in books {
            let number = book.available_millionths / 1_000_000;
            // A renewed quote was answered when it first arrived.
            if number <= LAST.get() {
                continue;
            }
            LAST.set(number);
            let sent = SENT.lock().unwrap();
            if let Some(at) = sent.as_ref().and_then(|sent| sent.get(&number))
                && measuring
            {
                DELAYS.lock().unwrap().push(at.elapsed().as_micros() as u32);
            }
        }
    }
    true
}

fn utc_now() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    now.as_millis() as i64
}
fn iso(ms: i64) -> String {
    let (days, secs) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000) / 1000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{:02}T{:02}:{:02}:{:02}Z",
        doy - (153 * mp + 2) / 5 + 1,
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    )
}

/// Messages per second one series receives.
#[derive(Clone, Copy)]
struct Rates {
    /// Groups of Kalshi messages that arrive together, and their mean size.
    bursts: f64,
    burst: f64,
    /// Of 1,000 Kalshi messages: best-quote changes and trades. The rest are quiet.
    changes: u64,
    trades: u64,
    coinbase: u64,
}

/// An invented Kalshi, Coinbase and Kraken for one series, on one local address.
#[derive(Clone, Copy)]
struct Exchange {
    series: &'static MarketSeries,
    /// When market 0 opened (UTC ms, whole seconds); each next one opens as the last closes.
    start: i64,
    rates: Rates,
    seed: u64,
    /// How many of the strategies read this series.
    readers: usize,
}
impl Exchange {
    fn ticker(&self, n: i64) -> String {
        format!("{}-26DEC29{n:04}-15", self.series.ticker)
    }
    fn row(&self, n: i64) -> String {
        let (open, now) = (self.start + n * WINDOW_MS, utc_now());
        let status = match now {
            _ if now < open => "initialized",
            _ if now < open + WINDOW_MS => "active",
            _ => "finalized",
        };
        let ticker = self.ticker(n);
        format!(
            r#"{{"ticker":"{ticker}","event_ticker":"{ticker}","open_time":"{}","close_time":"{}","status":"{status}","result":"yes","floor_strike":97000.5}}"#,
            iso(open),
            iso(open + WINDOW_MS)
        )
    }
    fn body(&self, path: &str) -> String {
        if path.ends_with("/exchange/status") {
            r#"{"exchange_active":true}"#.into()
        } else if path.contains("/series/") {
            format!(r#"{{"series":{{"ticker":"{}"}}}}"#, self.series.ticker)
        } else if path.contains("/markets?") {
            let current = (utc_now() - self.start).div_euclid(WINDOW_MS);
            let rows: Vec<_> = (current..current + 3).map(|n| self.row(n)).collect();
            format!(r#"{{"markets":[{}]}}"#, rows.join(","))
        } else {
            let n = (0..8).find(|n| path.ends_with(&self.ticker(*n))).unwrap();
            format!(r#"{{"market":{}}}"#, self.row(n))
        }
    }
    async fn listen(self, listener: tokio::net::TcpListener) {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut head = [0; 4096];
                let n = socket.peek(&mut head).await.unwrap();
                let text = String::from_utf8_lossy(&head[..n]).into_owned();
                let path = text.split_whitespace().nth(1).unwrap_or_default();
                if path == "/trade-api/ws/v2" {
                    return self.serve(socket).await;
                }
                let _ = socket.read(&mut head).await;
                let body = self.body(path);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            });
        }
    }
    async fn serve(self, socket: tokio::net::TcpStream) {
        socket.set_nodelay(true).unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut rng = Rng(self.seed);
        let mut seq = [0_u64; 5];
        let mut live = [false; 5];
        let mut books: BTreeMap<String, Book> = BTreeMap::new();
        let (mut coinbase, mut kraken) = (None, None);
        let mut second = tokio::time::interval(Duration::from_secs(1));
        let mut due = Instant::now();
        let mut trade = 5_000_000_u64;
        loop {
            let mut out: Vec<String> = Vec::new();
            let mut numbers = Vec::new();
            tokio::select! {
                message = socket.next() => {
                    let Some(Ok(message)) = message else { return };
                    let Ok(value) = serde_json::from_slice::<Value>(&message.into_data()) else { continue };
                    if value["type"] == "subscribe" {
                        let product = value["product_ids"][0].as_str().unwrap().to_owned();
                        out.push(json!({"type":"subscriptions","channels":[{"name":"matches","product_ids":[product]},{"name":"heartbeat","product_ids":[product]}]}).to_string());
                        out.push(json!({"type":"last_match","trade_id":trade,"product_id":product,"price":"47855.33","size":"0.01","side":"buy","sequence":1,"time":iso(utc_now())}).to_string());
                        coinbase = Some(product);
                    } else if value["method"] == "subscribe" {
                        let symbol = value["params"]["symbol"][0].as_str().unwrap().to_owned();
                        out.push(json!({"method":"subscribe","success":true,"result":{"channel":"trade","symbol":symbol,"snapshot":true}}).to_string());
                        out.push(json!({"channel":"trade","type":"snapshot","data":[{"symbol":symbol,"price":47856.1,"qty":0.1,"side":"buy","trade_id":trade,"timestamp":iso(utc_now())}]}).to_string());
                        kraken = Some(symbol);
                    } else {
                        self.command(&value, &mut seq, &mut live, &mut books, &mut out);
                    }
                }
                _ = second.tick() => {
                    let at = utc_now();
                    if let Some(product) = &coinbase {
                        out.push(json!({"type":"heartbeat","last_trade_id":trade,"product_id":product,"sequence":1,"time":iso(at)}).to_string());
                    }
                    if kraken.is_some() {
                        out.push(r#"{"channel":"heartbeat"}"#.into());
                    }
                    if live[3] {
                        seq[3] += 1;
                        let id = self.series.asset.index_id;
                        out.push(format!(r#"{{"type":"cfbenchmarks_value","sid":3,"seq":{},"msg":{{"index_id":"{id}","data":"{{\"id\":\"{id}\",\"time\":{at},\"value\":\"{}.12\"}}"}}}}"#, seq[3], 47_800 + rng.below(90)));
                    }
                }
                _ = tokio::time::sleep_until(due.into()), if live[1] || coinbase.is_some() || kraken.is_some() => {
                    if MEASURING.load(Ordering::Relaxed) {
                        LATE_US.fetch_max(due.elapsed().as_micros() as u64, Ordering::Relaxed);
                    }
                    let gap = |rng: &mut Rng, rate: f64| Duration::from_secs_f64(-(1.0 - rng.unit()).ln() / rate);
                    if let Some(product) = &coinbase {
                        trade += 1;
                        due += gap(&mut rng, self.rates.coinbase as f64);
                        out.push(json!({"type":"match","trade_id":trade,"product_id":product,"price":format!("478{:02}.33", rng.below(90)),"size":"0.01","side":"buy","sequence":trade,"time":iso(utc_now())}).to_string());
                    } else if let Some(symbol) = &kraken {
                        trade += 1;
                        due += gap(&mut rng, 2.0);
                        out.push(json!({"channel":"trade","type":"update","data":[{"symbol":symbol,"price":47_800 + rng.below(90),"qty":0.1,"side":"buy","trade_id":trade,"timestamp":iso(utc_now())}]}).to_string());
                    } else {
                        due += gap(&mut rng, self.rates.bursts);
                        while rng.unit() < 1.0 - 1.0 / self.rates.burst {
                            self.event(&mut rng, &mut seq, &live, &mut books, &mut out, &mut numbers);
                        }
                        self.event(&mut rng, &mut seq, &live, &mut books, &mut out, &mut numbers);
                    }
                }
            }
            if out.is_empty() {
                continue;
            }
            if MEASURING.load(Ordering::Relaxed) {
                MESSAGES.fetch_add(out.len() as u64, Ordering::Relaxed);
                let quotes = numbers.len() * self.readers;
                EXPECTED.fetch_add(quotes as u64, Ordering::Relaxed);
            }
            if let Some(sent) = SENT.lock().unwrap().as_mut() {
                let now = Instant::now();
                sent.extend(numbers.into_iter().map(|n| (n, now)));
            }
            for text in out {
                if socket.feed(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
            if socket.flush().await.is_err() {
                return;
            }
        }
    }
    fn command(
        &self,
        value: &Value,
        seq: &mut [u64; 5],
        live: &mut [bool; 5],
        books: &mut BTreeMap<String, Book>,
        out: &mut Vec<String>,
    ) {
        let params = &value["params"];
        let id = &value["id"];
        let mut snapshots = &Value::Null;
        if value["cmd"] == "subscribe" {
            let channel = params["channels"][0].as_str().unwrap();
            let sid = match channel {
                "orderbook_delta" => 1,
                "trade" => 2,
                "cfbenchmarks_value" => 3,
                _ => 4,
            };
            out.push(format!(
                r#"{{"type":"subscribed","id":{id},"msg":{{"sid":{sid},"channel":"{channel}"}}}}"#
            ));
            live[sid] = sid != 3;
            if sid == 1 {
                snapshots = &params["market_tickers"];
            }
        } else if params["action"] == "indexlist" {
            seq[3] += 1;
            out.push(format!(
                r#"{{"type":"cfbenchmarks_value_indexlist","id":{id},"sid":3,"seq":{},"msg":{{"index_ids":["{}"]}}}}"#,
                seq[3], self.series.asset.index_id
            ));
            live[3] = true;
        } else if let Some(sid) = params["sid"].as_u64().filter(|sid| *sid < 5) {
            seq[sid as usize] += 1;
            out.push(format!(
                r#"{{"type":"ok","id":{id},"sid":{sid},"seq":{},"msg":{{}}}}"#,
                seq[sid as usize]
            ));
            if sid == 1 {
                if params["action"] == "delete_markets" {
                    for ticker in params["market_tickers"].as_array().unwrap() {
                        books.remove(ticker.as_str().unwrap());
                    }
                } else {
                    snapshots = &params["market_tickers"];
                }
            }
        }
        for ticker in snapshots.as_array().into_iter().flatten() {
            let ticker = ticker.as_str().unwrap();
            let book = books
                .entry(ticker.to_owned())
                .or_insert_with(|| Book::new(500));
            let levels = |side: usize| {
                let rows: Vec<_> = (book.sides[side].iter())
                    .map(|(p, q)| format!(r#"["{:.4}","{q}.00"]"#, *p as f64 / 1000.0))
                    .collect();
                rows.join(",")
            };
            seq[1] += 1;
            out.push(format!(
                r#"{{"type":"orderbook_snapshot","sid":1,"seq":{},"msg":{{"market_ticker":"{ticker}","yes_dollars_fp":[{}],"no_dollars_fp":[{}]}}}}"#,
                seq[1], levels(0), levels(1)
            ));
        }
    }
    /// One Kalshi message or, when a price moves, the few that move it.
    fn event(
        &self,
        rng: &mut Rng,
        seq: &mut [u64; 5],
        live: &[bool; 5],
        books: &mut BTreeMap<String, Book>,
        out: &mut Vec<String>,
        numbers: &mut Vec<u64>,
    ) {
        let now = utc_now();
        let current = (now - self.start).div_euclid(WINDOW_MS);
        let n = current + i64::from(rng.below(50) == 0);
        let ticker = self.ticker(n);
        let Some(book) = books.get_mut(&ticker) else {
            return;
        };
        let kind = rng.below(1000);
        let id = format!("{:08x}-4529-bc39-0144-ac79b86ee25a", rng.next() as u32);
        if kind < self.rates.trades {
            if live[2] {
                seq[2] += 1;
                let yes = book.best(0) as f64 / 1000.0;
                out.push(format!(
                    r#"{{"type":"trade","sid":2,"seq":{},"msg":{{"trade_id":"{id}-{}","market_ticker":"{ticker}","yes_price_dollars":"{yes:.4}","no_price_dollars":"{:.4}","count_fp":"3.00","taker_side":"yes","ts":{},"ts_ms":{now}}}}}"#,
                    seq[2], seq[2], 1.0 - yes, now / 1000
                ));
            }
            return;
        }
        let deltas = if kind < self.rates.trades + self.rates.changes {
            let secs = (now - self.start - n * WINDOW_MS) as f64 / 1000.0;
            let number = QUANTITY.fetch_add(1, Ordering::Relaxed);
            let deltas = book.change(rng, target(secs), number);
            numbers.push(number);
            deltas
        } else {
            vec![book.quiet(rng)]
        };
        for (side, price, delta) in deltas {
            seq[1] += 1;
            out.push(format!(
                r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{ticker}","market_id":"{id}","price_dollars":"{:.4}","delta_fp":"{delta}.00","side":"{}","ts":"{}","ts_ms":{now}}}}}"#,
                seq[1],
                price as f64 / 1000.0,
                ["yes", "no"][side],
                iso(now)
            ));
        }
    }
}

/// CPU nanoseconds used by each live thread: (name, id) to time.
fn threads() -> BTreeMap<(String, String), u64> {
    let read = |path: String| std::fs::read_to_string(path).ok();
    let tasks = std::fs::read_dir("/proc/self/task").unwrap();
    tasks
        .filter_map(|task| {
            let id = task.ok()?.file_name().into_string().ok()?;
            let name = read(format!("/proc/self/task/{id}/comm"))?;
            let spent = read(format!("/proc/self/task/{id}/schedstat"))?;
            let spent = spent.split_whitespace().next()?.parse().ok()?;
            Some(((name.trim().to_owned(), id), spent))
        })
        .collect()
}
/// This process' CPU nanoseconds and context switches, with every ended thread's.
fn process() -> (u64, u64) {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) }, 0);
    let ns = |t: libc::timeval| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1000;
    (
        ns(usage.ru_utime) + ns(usage.ru_stime),
        (usage.ru_nvcsw + usage.ru_nivcsw) as u64,
    )
}

#[test]
#[ignore = "a measurement of a minute or more, not a check"]
fn arena_cpu() {
    let env = |name: &str, default: f64| {
        std::env::var(name).map_or(default, |v| v.parse().expect("a number"))
    };
    let secs = env("METTEN_BENCH_SECS", 60.0);
    let scale = env("METTEN_BENCH_SCALE", 1.0);
    let root = tempfile::tempdir().unwrap();
    let strategies = root.path().join("strategies");
    std::fs::create_dir_all(&strategies).unwrap();
    for (slug, json) in STRATEGIES {
        std::fs::write(strategies.join(format!("{slug}.json")), json).unwrap();
    }
    let settings = strategies.join("paper-settings.example.json");
    std::fs::write(&settings, SETTINGS).unwrap();
    let pem = root.path().join("key.pem");
    std::fs::write(&pem, crate::providers::tests::ed_pem()).unwrap();

    let exchange = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name(EXCHANGE)
        .enable_all()
        .build()
        .unwrap();
    let store = FileEnvStore::with_sources(
        EnvFileSource::default(),
        EnvFileSource {
            key_id: Some("bench".into()),
            private_key_path: Some(pem),
        },
    );
    let feed = Arc::new(SourceFeed::open(Environment::Demo, store).unwrap());
    // Market 1 opens 15 s from now, so every strategy is waiting for it.
    let opens = (utc_now() / 1000 + 15) * 1000;
    let busy_spell = std::env::var("METTEN_BENCH_BUSY")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let (busy, calm) = if busy_spell {
        // Live busy-spell shape (30 Dec 06:00-06:15Z / 08:00Z / 09:15Z spikes):
        // ~1,500 BTC msg/s + ~260 ETH msg/s with ~80% quiet orderbook deltas.
        (
            Rates {
                bursts: 450.0 * scale,
                burst: 3.3,
                changes: 170,
                trades: 30,
                coinbase: 20,
            },
            Rates {
                bursts: 95.0 * scale,
                burst: 2.7,
                changes: 180,
                trades: 20,
                coinbase: 5,
            },
        )
    } else {
        (
            Rates {
                bursts: 260.0 * scale,
                burst: 3.0,
                changes: 330,
                trades: 80,
                coinbase: 13,
            },
            Rates {
                bursts: 65.0 * scale,
                burst: 2.7,
                changes: 340,
                trades: 17,
                coinbase: 3,
            },
        )
    };
    for (ticker, rates, seed, readers) in [("KXBTC15M", busy, 11, 3), ("KXETH15M", calm, 12, 1)] {
        let series = MarketSeries::find(ticker).unwrap();
        let listener = exchange
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let mut transport = Transport::controlled(listener.local_addr().unwrap());
        transport.serve_series(series);
        let peer = Exchange {
            series,
            start: opens - WINDOW_MS,
            rates,
            seed,
            readers,
        };
        exchange.spawn(peer.listen(listener));
        let mut own = SeriesFeed::new(Environment::Demo, series).unwrap();
        own.transport = Arc::new(transport);
        feed.series
            .lock()
            .unwrap()
            .insert(series.ticker, Arc::new(own));
    }
    // A test build waits only 1 s for a feed at the start, a real one 60 s: connect them first.
    for ticker in ["KXBTC15M", "KXETH15M"] {
        let series = MarketSeries::find(ticker).unwrap();
        for source in [
            Source::Kalshi,
            Source::Brti,
            Source::Coinbase,
            Source::Kraken,
        ] {
            feed.connect_source(series, source).unwrap();
        }
    }
    std::thread::sleep(Duration::from_secs(3));
    *SENT.lock().unwrap() = Some(HashMap::new());
    RUNNING.store(true, Ordering::Relaxed);

    let recorder =
        TickRecorder::start(RecorderConfig::for_workspace(&root.path().join("data"))).unwrap();
    let (ready, control) = std::sync::mpsc::channel();
    let arena = {
        let (workspace, sink) = (root.path().join("data"), recorder.frame_sink());
        let feed = feed.clone();
        std::thread::Builder::new()
            .name("metten".into())
            .spawn(move || {
                arena::run_live_arena(
                    &workspace,
                    &strategies,
                    &settings,
                    feed,
                    Arc::new(AtomicBool::new(false)),
                    Some(sink),
                    Some(Box::new(move |control| ready.send(control).unwrap())),
                )
            })
            .unwrap()
    };
    let control = control.recv_timeout(Duration::from_secs(30)).unwrap();
    std::thread::sleep(Duration::from_millis((opens + 5_000 - utc_now()) as u64));
    assert!(!arena.is_finished(), "the arena ended: {:?}", arena.join());

    MEASURING.store(true, Ordering::Relaxed);
    let (began, before, total, frames) = (Instant::now(), threads(), process(), recorder.stats());
    std::thread::sleep(Duration::from_secs_f64(secs));
    let (after, end, stats) = (threads(), process(), recorder.stats());
    let took = began.elapsed().as_secs_f64();
    MEASURING.store(false, Ordering::Relaxed);

    let mut named: BTreeMap<&str, (f64, usize)> = BTreeMap::new();
    for (thread, spent) in &after {
        let spent = spent - before.get(thread).copied().unwrap_or(0);
        let entry = named.entry(&thread.0).or_default();
        entry.0 += spent as f64 / 1e7 / took;
        entry.1 += 1;
    }
    let invented = named.remove(EXCHANGE).unwrap().0;
    let all = (end.0 - total.0) as f64 / 1e7 / took;
    let mut delays = std::mem::take(&mut *DELAYS.lock().unwrap());
    delays.sort_unstable();
    let delay = |part: f64| delays[((delays.len() - 1) as f64 * part) as usize] as f64 / 1000.0;
    let rate = |n: u64| (n as f64 / took).round();
    println!(
        "arena CPU: {:.1}% of one core ({:.2} CPU s per minute of feed) over {took:.0} s",
        all - invented,
        (all - invented) * 0.6
    );
    let mut rows: Vec<_> = named.into_iter().collect();
    rows.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
    for (name, (percent, count)) in rows.iter().filter(|r| r.1.0 >= 0.05) {
        println!("  {percent:6.1}%  {name} x{count}");
    }
    println!(
        "feed: {} messages/s sent (at most {:.1} ms late), {} frames/s recorded, {} dropped; {} engine inputs/s; {} context switches/s",
        rate(MESSAGES.load(Ordering::Relaxed)),
        LATE_US.load(Ordering::Relaxed) as f64 / 1000.0,
        rate(stats.frames_written - frames.frames_written),
        stats.frames_dropped - frames.frames_dropped,
        rate(INPUTS.load(Ordering::Relaxed)),
        rate(end.1 - total.1),
    );
    println!(
        "write to saved decision, ms: p50 {:.3}, p90 {:.3}, p99 {:.3}, p99.9 {:.3}, max {:.3} over {} decisions of {} expected",
        delay(0.5),
        delay(0.9),
        delay(0.99),
        delay(0.999),
        delay(1.0),
        delays.len(),
        EXPECTED.load(Ordering::Relaxed)
    );
    for s in control.scorecard().strategies {
        println!(
            "  {}: {}, seen {}, attempts {}, filled {}, error {:?}",
            s.slug, s.control_state, s.markets_seen, s.attempts, s.filled_contracts, s.error
        );
    }
    // A run ends only with its market, up to 15 minutes away; what it measured is printed.
    recorder.flush_and_stop();
    drop(root);
    std::process::exit(0);
}

// ---- Frames that wait to be recorded ----

/// `paper-run --record`: frames waiting for a slow disk hold none of the feed's own memory, so the
/// feed keeps every stream however many wait.
#[test]
fn frames_waiting_to_be_recorded_leave_a_paper_run_its_feed() {
    let root = tempfile::tempdir().unwrap();
    let file = |name: &str, text: &str| {
        let path = root.path().join(name);
        std::fs::write(&path, text).unwrap();
        path
    };
    let files = [
        file("strategy.json", STRATEGIES[0].1),
        file("settings.json", SETTINGS),
    ];
    let key = EnvFileSource {
        key_id: Some("bench".into()),
        private_key_path: Some(file("key.pem", &crate::providers::tests::ed_pem())),
    };
    let store = FileEnvStore::with_sources(EnvFileSource::default(), key);
    let workspace = root.path().join("data");
    let recorder = TickRecorder::start(RecorderConfig::for_workspace(&workspace)).unwrap();
    // The slowest disk there is: every frame given to the recorder is still waiting at the end.
    let waiting: Arc<Mutex<Vec<Arc<Frame>>>> = Arc::default();
    let sink: arena::FrameSink = {
        let (waiting, record) = (waiting.clone(), recorder.frame_sink());
        Arc::new(move |frame| {
            waiting.lock().unwrap().push(frame.clone());
            record(frame);
        })
    };
    let session =
        ContainerSession::open_with_sink(&workspace, Environment::Demo, store, Some(sink)).unwrap();

    let exchange = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let series = MarketSeries::find("KXBTC15M").unwrap();
    let listener = exchange
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let mut transport = Transport::controlled(listener.local_addr().unwrap());
    transport.serve_series(series);
    let peer = Exchange {
        series,
        start: (utc_now() / 1000 - 300) * 1000,
        rates: Rates {
            bursts: 100.0,
            burst: 2.0,
            changes: 330,
            trades: 80,
            coinbase: 1,
        },
        seed: 11,
        readers: 1,
    };
    exchange.spawn(peer.listen(listener));
    let mut own = SeriesFeed::new(Environment::Demo, series).unwrap();
    own.transport = Arc::new(transport);
    let feeds = &session.feed.series;
    feeds.lock().unwrap().insert(series.ticker, Arc::new(own));

    // A test build waits only 1 s for a feed's prices at the start: connect it first.
    let deadline = Instant::now() + Duration::from_secs(30);
    session.connect_source(series, Source::Kalshi).unwrap();
    let peek = session.feed.observe(series);
    let priced = |frame: Frame| {
        let values = || frame.seeds.iter().flat_map(|(_, _, values)| values);
        let asked = |side| values().any(|v| v.field == "buyable_ask" && v.side == Some(side));
        let heard = frame.heard_utc[Stream::Book as usize].is_some();
        frame.open[0] && heard && asked(Side::Yes) && asked(Side::No)
    };
    while !peek(None).is_some_and(priced) {
        assert!(Instant::now() < deadline, "the feed did not connect");
        std::thread::sleep(Duration::from_millis(5));
    }

    // The feed's allowance covers fewer than ten frames that each hold a share of it.
    const FRAMES: usize = 100;
    let lost = |f: &Frame| f.lost != [false; 6];
    let enough = || {
        let waiting = waiting.lock().unwrap();
        waiting.len() >= FRAMES || waiting.iter().any(|f| lost(f))
    };
    let (ended, result) = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            paper::paper_run_with_stop(
                &workspace,
                &Ok(session.engine().clone()),
                &files,
                &AtomicBool::new(false),
                &mut |series, source| session.connect_source(series, source),
                &|| session.access_refused_reason(),
                &mut |request| session.paper_request(request),
            )
        });
        while !enough() && !run.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        let ended = run.is_finished();
        // A run ends only with its market: closing the session is what ends this one.
        session.shutdown().unwrap();
        (ended, run.join().unwrap())
    });
    assert!(!ended, "the paper run ended early: {result:?}");

    let stats = recorder.flush_and_stop();
    assert_eq!(stats.frames_dropped, 0);
    let tape = open_recording(&workspace.join("recordings")).unwrap();
    let tape: Vec<Frame> = tape.lines.frames().collect();
    assert_eq!(tape.len(), waiting.lock().unwrap().len());
    // Closing the session ends the streams, which the frames after these may say.
    let first = tape.iter().take(FRAMES).position(lost);
    assert_eq!(first, None, "the feed lost its streams at this frame");
    assert!(tape.len() >= FRAMES, "only {} frames were read", tape.len());
}

// ---- The same input leaves the same records ----

fn quote(book: &Book, ticker: &str) -> Vec<FrameValue> {
    let decimal = |n: i64| Decimal::parse(&n.to_string()).unwrap();
    let price = |tenths: i64| Decimal::parse(&format!("{}.{}", tenths / 10, tenths % 10)).unwrap();
    let best = |side: usize| book.sides[side].last_key_value().unwrap();
    [
        ("bid", Side::Yes, 0, false),
        ("bid", Side::No, 1, false),
        ("buyable_ask", Side::Yes, 1, true),
        ("buyable_ask", Side::No, 0, true),
    ]
    .map(|(field, side, from, mirrored)| {
        let (&bid, &quantity) = best(from);
        FrameValue {
            source: Source::Kalshi,
            field,
            side: Some(side),
            market: Some(ticker.into()),
            value: Some(price(if mirrored { 1000 - bid } else { bid })),
            quantity: Some(decimal(quantity)),
            identity: Default::default(),
        }
    })
    .into()
}

/// Two series over three markets each: bursts, empty reads, reads held back behind their
/// receipts, a feed loss with its recovery, and every closed market's result.
fn invented_frames() -> Vec<Frame> {
    let base = 1_798_574_400_000_i64;
    let mut all: Vec<(i64, usize, Frame)> = Vec::new();
    // Its own count: another test's exchange must not change this input.
    let mut number = 1_000;
    for (which, ticker) in ["KXBTC15M", "KXETH15M"].into_iter().enumerate() {
        let series = MarketSeries::find(ticker).unwrap();
        let mut rng = Rng(77 + which as u64);
        let mut books: Vec<Book> = (0..5).map(|_| Book::new(500)).collect();
        let name = |n: i64| format!("{ticker}-26DEC29{n:04}-15");
        let market = |n: i64| FrameMarket {
            ticker: name(n),
            contract: name(n),
            open_utc: base + n * WINDOW_MS,
            verified: true,
            opening: Some(Decimal::parse("47785.04").unwrap()),
        };
        let mut results = vec![];
        let (mut now, end) = (base + WINDOW_MS - 20_000, base + 3 * WINDOW_MS + 20_000);
        let (mut epochs, mut heard) = ([1_u64; 6], now);
        while now < end {
            let current = (now - base).div_euclid(WINDOW_MS);
            let into = (now - base).rem_euclid(WINDOW_MS);
            let mut frame = Frame {
                series,
                read_utc: now + 3,
                now_utc: now,
                open: [true, true, true, false],
                markets: vec![market(current), market(current + 1)],
                results: results.clone(),
                ..Default::default()
            };
            if current >= 2 && into > 3_000 && results.len() < current as usize - 1 {
                let side = [Side::Yes, Side::No][rng.below(2) as usize];
                let close = base + current * WINDOW_MS;
                results.push((name(current - 1), side, close, now));
                frame.results = results.clone();
                frame.rotated = true;
            }
            // One feed loss, 40 s into the second market.
            if current == 2 && into > 40_000 && epochs[0] == 1 {
                epochs = [2; 6];
                frame.lost[0] = true;
            }
            for _ in 0..rng.below(4) {
                let at = now - rng.below(3) as i64;
                let n = (current + i64::from(rng.below(30) == 0)) as usize;
                let secs = (now - base - n as i64 * WINDOW_MS) as f64 / 1000.0;
                books[n].change(&mut rng, target(secs), number);
                number += 1;
                let stream = Stream::Book as usize;
                frame.confirmations.push((at, stream));
                let values = quote(&books[n], &name(n as i64));
                frame.changes.push((at, stream, values));
            }
            if rng.below(3) == 0 {
                frame.confirmations.push((now, Stream::Book as usize));
            }
            frame.changes.sort_by_key(|(at, ..)| *at);
            heard = (frame.confirmations.iter())
                .map(|(at, _)| *at)
                .fold(heard, i64::max);
            frame.heard_utc[Stream::Book as usize] = Some(heard);
            frame.epochs = epochs;
            let shown = [current, current + 1].map(|n| quote(&books[n as usize], &name(n)));
            frame.seeds = vec![(now, Stream::Book as usize, shown.concat())];
            all.push((now, which, frame));
            now += match rng.below(20) {
                0..8 => 0,
                8..16 => 1 + rng.below(4) as i64,
                16..19 => 40 + rng.below(400) as i64,
                _ if into > 130_000 => 5_000 + rng.below(4_000) as i64,
                _ => 250,
            };
        }
    }
    all.sort_by_key(|(now, which, _)| (*now, *which));
    all.into_iter().map(|(_, _, frame)| frame).collect()
}

fn hex(hash: Sha256) -> String {
    let bytes = hash.finalize();
    bytes[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Every saved row of every table, but for the wall-clock time it was saved at.
fn rows(path: &Path) -> String {
    let db = rusqlite::Connection::open(path).unwrap();
    let text = |sql: &str| -> Vec<String> {
        let mut query = db.prepare(sql).unwrap();
        let rows = query.query_map([], |r| r.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    };
    let mut hash = Sha256::new();
    for table in text("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name") {
        hash.update(&table);
        let columns = text(&format!("SELECT name FROM pragma_table_info('{table}')"));
        let kept: Vec<_> = (columns.iter())
            .filter(|c| !matches!(c.as_str(), "recorded_at" | "accepted_at"))
            .map(|c| format!("quote(\"{c}\")"))
            .collect();
        for row in text(&format!(
            "SELECT {} FROM \"{table}\" ORDER BY rowid",
            kept.join("||'|'||")
        )) {
            hash.update(row);
        }
    }
    hex(hash)
}

/// Replays `frames` into a new workspace on disk. Digests: what a crash right after the last
/// frame leaves on disk, what the next start recovers from it, and the finished workspace.
fn records(slug: &str, json: &str, frames: &[Frame]) -> (String, [String; 3]) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.sqlite");
    let engine = Arc::new(Engine::open(&path).unwrap());
    let save = metten_engine::StrategyRequest::Save {
        json: json.to_owned(),
        reviewed_json: json.to_owned(),
    };
    assert!(matches!(
        engine.strategies(save),
        Ok(metten_engine::StrategyResponse::Saved { .. })
    ));
    let start = json!({
        "operation": "start",
        "origin": "observed",
        "start_uuid": "00000000-0000-4000-8000-000000000001",
        "version_id": "1",
        "settings": serde_json::from_str::<Value>(SETTINGS).unwrap(),
    });
    let Ok(Request::Start { settings, .. }) = decode_request(&start) else {
        panic!("settings");
    };
    let (summary, replayed) =
        paper::replay_observed_frames(&engine, 1, settings, frames.iter().cloned())
            .unwrap_or_else(|e| panic!("{slug}: {}", e.code));
    let crashed = dir.path().join("crashed.sqlite");
    for part in ["", "-wal"] {
        let file = |name: &Path| format!("{}{part}", name.display());
        std::fs::copy(file(&path), file(&crashed)).unwrap();
    }
    let look = dir.path().join("look.sqlite");
    for part in ["", "-wal"] {
        let file = |name: &Path| format!("{}{part}", name.display());
        std::fs::copy(file(&path), file(&look)).unwrap();
    }
    let on_disk = rows(&look);
    drop(Engine::open(&crashed).unwrap());
    let recovered = rows(&crashed);
    engine.stop_and_save().unwrap();
    drop(engine);
    let line = format!(
        "{slug}: {replayed} frames, {} inputs, {}, cash {}",
        summary.completed_ordinal, summary.control_state, summary.cash
    );
    (line, [on_disk, recovered, rows(&path)])
}

fn tape_digest(frames: &[Frame]) -> String {
    let mut encoder = crate::tape::Encoder::default();
    let mut hash = Sha256::new();
    for frame in frames {
        hash.update(encoder.line(frame).unwrap());
    }
    hex(hash)
}

fn digests(frames: &[Frame], cuts: &[usize]) -> Vec<String> {
    let mut lines = vec![format!(
        "tape of {} frames: {}",
        frames.len(),
        tape_digest(frames)
    )];
    // Each replay has its own workspace, so they can run together.
    std::thread::scope(|scope| {
        let replays: Vec<_> = (STRATEGIES.into_iter().chain([EXITS]))
            .flat_map(|(slug, json)| cuts.iter().map(move |&cut| (slug, json, cut)))
            .map(|(slug, json, cut)| scope.spawn(move || records(slug, json, &frames[..cut])))
            .collect();
        for replay in replays {
            let (line, digests) = replay.join().unwrap();
            lines.push(format!("{line}: {}", digests.join(" ")));
        }
    });
    lines
}

/// The digests were taken at e427878, before any speed work: the same updates must leave the same
/// decisions, money, saved records, crash recovery and tape.
#[test]
fn same_updates_leave_the_same_records() {
    let frames = invented_frames();
    let all = frames.len();
    let found = digests(&frames, &[all / 9, all / 2, all]).join("\n") + "\n";
    println!("{found}");
    assert_eq!(found, include_str!("bench_digests.txt"));
}

#[test]
#[ignore = "needs a recorded tape in METTEN_BENCH_TAPE"]
fn tape_records() {
    let path = std::env::var_os("METTEN_BENCH_TAPE").expect("METTEN_BENCH_TAPE");
    let tape = open_recording(Path::new(&path)).unwrap();
    let info = tape.info(usize::MAX).unwrap();
    let frames: Vec<Frame> = tape.lines.frames().collect();
    println!("{} files, {} ms", info.files_read, info.span_ms);
    let all = frames.len();
    for line in digests(&frames, &[all / 3, all]) {
        println!("{line}");
    }
}
