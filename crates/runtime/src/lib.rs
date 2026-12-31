//! Portable Linux/container runtime for Metten: live provider feeds, file/env credentials,
//! single-strategy observed paper execution, and parallel multi-strategy Strategy Arena.

pub mod arena;
pub mod backup;
#[cfg(test)]
mod bench;
pub mod http;
pub mod ledger;
pub mod paper;
pub mod provider_credential;
pub mod providers;
pub mod replay;
mod tape;

use metten_engine::{
    Engine, paper as engine_paper,
    strategy::{self, MarketSeries},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

/// Shared multi-threaded Tokio runtime for portable provider tasks and synchronous callers.
pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("failed to initialize Metten Tokio runtime")
    })
}

/// Runs an async operation to completion on the current Tokio runtime handle (when invoked from
/// `spawn_blocking`) or falls back to the shared portable runtime.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.block_on(future)
    } else {
        runtime().block_on(future)
    }
}

/// Shared live market-data feed manager owning provider connections, credentials, and source state.
/// Shared by both single-strategy `ContainerSession` and multi-strategy `arena::run_live_arena`.
///
/// Every series has its own connections, market books, schedule and memory, so one series' prices
/// or losses can never reach a strategy on another.
pub struct SourceFeed {
    environment: providers::Environment,
    series: SeriesFeeds,
    credentials: Mutex<provider_credential::Credentials<provider_credential::FileEnvStore>>,
    quitting: AtomicBool,
}

/// By series ticker; a feed is created when a source is first connected for its series.
type SeriesFeeds = Arc<Mutex<BTreeMap<&'static str, Arc<SeriesFeed>>>>;

struct SeriesFeed {
    coordinator: Mutex<providers::Coordinator>,
    source_handle: Mutex<Option<providers::SourceHandle>>,
    transport: Arc<providers::transport::Transport>,
    revocation: providers::Revocation,
}

impl SeriesFeed {
    fn new(
        environment: providers::Environment,
        series: &'static MarketSeries,
    ) -> Result<Self, String> {
        let transport = providers::transport::Transport::for_series(environment, series)
            .map_err(|_| "Cannot prepare source transport".to_string())?;
        let coordinator = providers::Coordinator::new();
        let revocation = coordinator.revocation();
        Ok(Self {
            coordinator: Mutex::new(coordinator),
            source_handle: Mutex::new(None),
            transport: Arc::new(transport),
            revocation,
        })
    }
    /// The latest accepted state and its age, once a source has been connected.
    fn wire_snapshot(&self) -> Option<Value> {
        let guard = self.source_handle.lock().ok()?;
        let handle = guard.as_ref()?;
        let view = handle.latest.borrow().clone()?;
        Some(view.wire_snapshot(handle.elapsed_ms()))
    }
}

/// One series reports exactly its own snapshot. With several, the first keeps that shape, each
/// source row is the first using series' that is not open, else the first using series' own, and
/// `series` holds every full snapshot.
fn combined_snapshot(snapshots: Vec<(&'static str, Value)>) -> Option<Value> {
    let mut combined = snapshots.first()?.1.clone();
    if snapshots.len() > 1 {
        if let Some(rows) = combined["sources"].as_array_mut() {
            for (index, row) in rows.iter_mut().enumerate() {
                let mut used = snapshots
                    .iter()
                    .map(|(_, snapshot)| &snapshot["sources"][index])
                    .filter(|row| row["enabled"] == true);
                let first = used.clone().next();
                if let Some(shown) = used.find(|row| row["connection"] != "open").or(first) {
                    *row = shown.clone();
                }
            }
        }
        combined["series"] = snapshots
            .into_iter()
            .map(|(ticker, snapshot)| (ticker.to_owned(), snapshot))
            .collect::<serde_json::Map<_, _>>()
            .into();
    }
    Some(combined)
}

fn wire_snapshots(series: &SeriesFeeds) -> Vec<(&'static str, Value)> {
    let feeds = match series.lock() {
        Ok(feeds) => feeds.clone(),
        Err(_) => return Vec::new(),
    };
    feeds
        .iter()
        .filter_map(|(ticker, feed)| Some((*ticker, feed.wire_snapshot()?)))
        .collect()
}

/// Which source of one series' snapshot refused access, if any.
fn access_refusal(snapshot: &Value) -> Option<String> {
    let mut sources = snapshot["sources"].as_array()?.iter();
    let refused = sources.find(|s| s["connection"] == "access_refused")?;
    Some(format!(
        "{} access refused; check KALSHI_KEY_ID and KALSHI_PRIVATE_KEY_PATH",
        refused["source"].as_str().unwrap_or_default()
    ))
}

impl SourceFeed {
    pub fn open(
        environment: providers::Environment,
        store: provider_credential::FileEnvStore,
    ) -> Result<Self, String> {
        Ok(Self {
            environment,
            series: Arc::default(),
            credentials: Mutex::new(provider_credential::Credentials::new(store)),
            quitting: AtomicBool::new(false),
        })
    }

    fn series_feed(&self, series: &'static MarketSeries) -> Result<Arc<SeriesFeed>, String> {
        if let Some(reason) = series.run_refusal() {
            return Err(format!("{} unavailable: {reason}", series.ticker));
        }
        let mut feeds = self
            .series
            .lock()
            .map_err(|_| "series feeds poisoned".to_string())?;
        if !feeds.contains_key(series.ticker) {
            let feed = SeriesFeed::new(self.environment, series)?;
            feeds.insert(series.ticker, Arc::new(feed));
        }
        Ok(feeds[series.ticker].clone())
    }

    /// Reads only `series`: its markets, its books and its asset's prices.
    pub fn observe(&self, series: &'static MarketSeries) -> paper::Observe {
        let feeds = self.series.clone();
        Arc::new(move |wanted| {
            let feed = feeds.lock().ok()?.get(series.ticker)?.clone();
            let guard = feed.source_handle.lock().ok()?;
            let view = guard.as_ref()?.latest.borrow().clone()?;
            view.paper_frame(wanted).ok()
        })
    }

    /// Reads only the asked series, so its refusal never ends another series' strategies.
    pub fn access_refused_fn(&self) -> arena::AccessRefusedFn {
        let feeds = self.series.clone();
        Arc::new(move |series| {
            let feed = feeds.lock().ok()?.get(series.ticker)?.clone();
            access_refusal(&feed.wire_snapshot()?)
        })
    }

    pub fn snapshot_fn(&self) -> Arc<dyn Fn() -> Value + Send + Sync> {
        let feeds = self.series.clone();
        let environment = self.environment.name();
        Arc::new(move || match combined_snapshot(wire_snapshots(&feeds)) {
            Some(mut snap) => {
                snap["environment"] = serde_json::json!(environment);
                snap
            }
            None => crate::ledger::disconnected_sources_snapshot(Some(environment)),
        })
    }

    pub fn connect_source(
        &self,
        series: &'static MarketSeries,
        source: strategy::Source,
    ) -> Result<(), String> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("quitting".into());
        }
        let feed = self.series_feed(series)?;
        let index = source as usize;
        let provider = match index {
            0 | 1 => providers::Provider::Kalshi,
            2 => providers::Provider::Coinbase,
            _ => providers::Provider::Kraken,
        };
        let intent = feed
            .source_handle
            .lock()
            .map_err(|_| "source handle poisoned".to_string())?
            .as_ref()
            .map_or(0, |h| h.intent_revision(index));

        let mut owner = feed
            .coordinator
            .lock()
            .map_err(|_| "provider coordinator poisoned".to_string())?;
        let mut creds = self
            .credentials
            .lock()
            .map_err(|_| "credentials lock poisoned".to_string())?;

        if owner.is_stopping() {
            block_on(owner.shutdown(tokio::time::Instant::now() + providers::SHUTDOWN))
                .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
            owner
                .recover(self.quitting.load(Ordering::SeqCst))
                .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
            *feed
                .source_handle
                .lock()
                .map_err(|_| "source handle poisoned".to_string())? = None;
        }

        let mut handle = {
            let mut slot = feed
                .source_handle
                .lock()
                .map_err(|_| "source handle poisoned".to_string())?;
            if slot.is_none() {
                let worker = providers::SourceWorker::prepare_display(
                    feed.transport.memory().clone(),
                    series,
                )
                .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
                let started = block_on(async { owner.start_sources(worker) })
                    .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
                *slot = Some(started);
            }
            slot.as_ref().unwrap().clone()
        };

        if owner.is_stopping() {
            return Err(format!("{source:?} unavailable: still stopping"));
        }

        let material = if index < 2 && !owner.active(provider) {
            match creds.with_signer(self.environment, |id, key| Ok((id.to_owned(), key.clone()))) {
                Ok(material) => Some(material),
                Err(error) => {
                    let _ = handle.enable_if_current(index, intent);
                    let _ = handle.show_connection(
                        provider,
                        if error == providers::Failure::Missing {
                            metten_engine::sources::Connection::MissingConfiguration
                        } else {
                            metten_engine::sources::Connection::Disconnected
                        },
                    );
                    let detail = match error {
                        providers::Failure::Missing => {
                            "missing Kalshi credentials (set KALSHI_KEY_ID and KALSHI_PRIVATE_KEY_PATH)"
                        }
                        providers::Failure::InvalidCredential => {
                            "invalid Kalshi credentials (check KALSHI_KEY_ID and PEM private key)"
                        }
                        _ => "credentials unavailable",
                    };
                    return Err(format!("{source:?} unavailable: {detail}"));
                }
            }
        } else {
            None
        };

        if self.quitting.load(Ordering::SeqCst) {
            return Err("quitting".into());
        }
        handle
            .enable_if_current(index, intent)
            .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;

        if !owner.active(provider) {
            block_on(async {
                owner
                    .stop_provider(provider, tokio::time::Instant::now() + providers::SHUTDOWN)
                    .await?;
                owner.recover_provider(provider, false)?;
                owner.start_provider(provider, feed.transport.clone(), &mut handle, material)
            })
            .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
        }
        Ok(())
    }

    /// Any connected series; a `ContainerSession` only ever connects one.
    pub fn access_refused_reason(&self) -> Option<String> {
        wire_snapshots(&self.series)
            .iter()
            .find_map(|(_, snapshot)| access_refusal(snapshot))
    }

    pub fn shutdown(&self) -> Result<(), String> {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let feeds: Vec<_> = match self.series.lock() {
            Ok(feeds) => feeds.values().cloned().collect(),
            Err(_) => return Err("Provider shutdown failed: lock poisoned".into()),
        };
        // Revoke every series before waiting on any, and try them all before reporting one.
        for feed in &feeds {
            feed.revocation.revoke();
        }
        let deadline = tokio::time::Instant::now() + providers::SHUTDOWN;
        let stop = |feed: &Arc<SeriesFeed>| match feed.coordinator.lock() {
            Ok(mut owner) => block_on(owner.shutdown(deadline))
                .map_err(|e| format!("Provider shutdown failed: {e:?}")),
            Err(_) => Err("Provider shutdown failed: lock poisoned".into()),
        };
        feeds.iter().map(stop).fold(Ok(()), Result::and)
    }
}

/// Self-contained container runtime owning one SQLite engine, shared provider feeds, credentials,
/// and paper playback driver.
pub struct ContainerSession {
    _lock: arena::WorkspaceLock,
    engine: Arc<Engine>,
    feed: SourceFeed,
    sink: Option<arena::FrameSink>,
    paper: Mutex<paper::NativePaper>,
    paper_stop: Arc<AtomicBool>,
    quitting: AtomicBool,
}

impl ContainerSession {
    pub fn open(
        workspace: &Path,
        environment: providers::Environment,
        store: provider_credential::FileEnvStore,
    ) -> Result<Self, String> {
        Self::open_with_sink(workspace, environment, store, None)
    }

    pub fn open_with_sink(
        workspace: &Path,
        environment: providers::Environment,
        store: provider_credential::FileEnvStore,
        sink: Option<arena::FrameSink>,
    ) -> Result<Self, String> {
        std::fs::create_dir_all(workspace).map_err(|e| {
            format!(
                "Cannot open workspace {}: check disk space and folder permissions ({e})",
                workspace.display()
            )
        })?;
        let lock = arena::WorkspaceLock::acquire(workspace)?;
        let engine = Arc::new(Engine::open(workspace.join("session.sqlite"))?);
        let feed = SourceFeed::open(environment, store)?;
        let native_paper = paper::NativePaper::default();
        let paper_stop = native_paper.stop_signal();
        Ok(Self {
            _lock: lock,
            engine,
            feed,
            sink,
            paper: Mutex::new(native_paper),
            paper_stop,
            quitting: AtomicBool::new(false),
        })
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    /// Connects one source of `series`, the one series the session's paper runs then read.
    pub fn connect_source(
        &self,
        series: &'static MarketSeries,
        source: strategy::Source,
    ) -> Result<(), String> {
        let base_observe = self.feed.observe(series);
        self.paper
            .lock()
            .map_err(|_| "paper state poisoned".to_string())?
            .observe = Some(match self.sink.clone() {
            Some(sink) => Arc::new(move |wanted| {
                let frame = base_observe(wanted);
                if let Some(reader) = frame.as_ref().and_then(|f| f.reader.as_ref()) {
                    reader.recorded();
                }
                if wanted.is_some()
                    && let Some(ref f) = frame
                    && !f.deferred
                {
                    // It may wait to be written: it must hold none of the feed's memory.
                    sink(&Arc::new(f.clone_payload()));
                }
                frame
            }),
            None => base_observe,
        });
        self.feed.connect_source(series, source)
    }

    pub fn access_refused_reason(&self) -> Option<String> {
        self.feed.access_refused_reason()
    }

    pub fn paper_request(
        &self,
        request: engine_paper::Request,
    ) -> Result<Value, engine_paper::Failure> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err(engine_paper::Failure::new("quitting"));
        }
        paper::route_request(&self.engine, &self.paper, request)
    }

    /// Gracefully stops playback, shuts down provider feeds, and persists final engine state.
    pub fn shutdown(&self) -> Result<(), String> {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.engine.fence_paper_quit();
        self.paper_stop.store(true, Ordering::SeqCst);
        let paper_stopped =
            paper::NativePaper::stop_owner(&self.paper, Instant::now() + providers::SHUTDOWN);
        let provider_result = self.feed.shutdown();
        let save_result = self.engine.stop_and_save();
        if !paper_stopped {
            return Err("Timed out waiting for paper playback to stop.".into());
        }
        provider_result?;
        save_result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_status_over_several_series_never_hides_a_closed_one() {
        let snapshot = |market: &str, kalshi: &str, coinbase: bool| {
            json!({
                "current_market": market,
                "sources": [
                    {"enabled": true, "connection": kalshi, "market": market},
                    {"enabled": coinbase, "connection": "closed", "market": market},
                ],
            })
        };
        let btc = snapshot("KXBTC15M-A", "open", false);
        let eth = snapshot("KXETH15M-A", "connecting", false);
        assert_eq!(combined_snapshot(vec![]), None);
        assert_eq!(
            combined_snapshot(vec![("KXBTC15M", btc.clone())]),
            Some(btc.clone())
        );
        let both =
            combined_snapshot(vec![("KXBTC15M", btc.clone()), ("KXETH15M", eth.clone())]).unwrap();
        assert_eq!(both["current_market"], "KXBTC15M-A");
        assert_eq!(both["sources"][0], eth["sources"][0]);
        // A source no series uses is not a closed one.
        assert_eq!(both["sources"][1], btc["sources"][1]);
        assert_eq!(both["series"], json!({"KXBTC15M": btc, "KXETH15M": eth}));
        // A source only the second series uses shows that series' connection.
        let mut eth = snapshot("KXETH15M-A", "open", true);
        eth["sources"][1]["connection"] = json!("open");
        let both = combined_snapshot(vec![("KXBTC15M", btc), ("KXETH15M", eth.clone())]).unwrap();
        assert_eq!(both["sources"][1], eth["sources"][1]);
    }

    #[test]
    fn each_series_feed_requests_its_own_markets() {
        for ticker in ["KXBTC15M", "KXETH15M", "KXSOL15M"] {
            let series = MarketSeries::find(ticker).unwrap();
            let feed = SeriesFeed::new(providers::Environment::Demo, series).unwrap();
            assert_eq!(feed.transport.series(), series);
        }
    }

    const COINBASE: providers::Provider = providers::Provider::Coinbase;

    /// The real feed, with each of `tickers` reading Coinbase prices from one local peer.
    fn local_feed(tickers: &[&str]) -> SourceFeed {
        let listener = block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).unwrap();
        let address = listener.local_addr().unwrap();
        runtime().spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                if let Ok(socket) = tokio_tungstenite::accept_async(socket).await {
                    held.push(socket);
                }
            }
        });
        let demo = providers::Environment::Demo;
        let store = provider_credential::FileEnvStore::from_env();
        let feed = SourceFeed::open(demo, store).unwrap();
        for ticker in tickers {
            let series = MarketSeries::find(ticker).unwrap();
            let mut transport = providers::transport::Transport::controlled(address);
            transport.serve_series(series);
            let mut own = SeriesFeed::new(demo, series).unwrap();
            own.transport = Arc::new(transport);
            let mut feeds = feed.series.lock().unwrap();
            feeds.insert(series.ticker, Arc::new(own));
        }
        feed
    }
    fn connect(feed: &SourceFeed, ticker: &str) -> Result<(), String> {
        let series = MarketSeries::find(ticker).unwrap();
        feed.connect_source(series, strategy::Source::Coinbase)
    }
    fn wait_open(feed: &SourceFeed, ticker: &str) {
        let own = feed.series.lock().unwrap()[ticker].clone();
        let deadline = Instant::now() + providers::SHUTDOWN;
        while own.wire_snapshot().unwrap()["sources"][2]["connection"] != "open" {
            assert!(Instant::now() < deadline, "{ticker} did not connect");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    /// What each series' current provider tasks logged about ending.
    fn ends(feed: &SourceFeed) -> Vec<(&'static str, String)> {
        let feeds = feed.series.lock().unwrap().clone();
        let mut ends = Vec::new();
        for (ticker, own) in feeds {
            let Some(handle) = own.source_handle.lock().unwrap().clone() else {
                continue;
            };
            let logged = handle.logged().into_iter();
            ends.extend(
                logged
                    .filter(|line| line.starts_with("task ended"))
                    .map(|line| (ticker, line)),
            );
        }
        ends
    }

    /// Shuts down a feed of two series after `before` ran on each. The app stops series one after
    /// another, so a later one has only the first, shared signal to go by. Holding every
    /// coordinator until the tasks have ended puts both series in that place on every run.
    fn shutdown_reasons(before: impl Fn(&SourceFeed, &str)) -> Vec<(&'static str, String)> {
        let tickers = ["KXBTC15M", "KXETH15M"];
        let feed = local_feed(&tickers);
        for ticker in tickers {
            connect(&feed, ticker).unwrap();
            wait_open(&feed, ticker);
            before(&feed, ticker);
            wait_open(&feed, ticker);
        }
        let series: Vec<_> = feed.series.lock().unwrap().values().cloned().collect();
        let owners: Vec<_> = series
            .iter()
            .map(|own| own.coordinator.lock().unwrap())
            .collect();
        std::thread::scope(|scope| {
            let stopping = scope.spawn(|| feed.shutdown());
            let deadline = Instant::now() + providers::SHUTDOWN;
            while owners.iter().any(|owner| owner.active(COINBASE)) {
                assert!(Instant::now() < deadline, "a task ignored the shutdown");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            drop(owners);
            stopping.join().unwrap().unwrap();
        });
        ends(&feed)
    }
    fn stops(each: usize) -> Vec<(&'static str, String)> {
        ["KXBTC15M", "KXETH15M"]
            .into_iter()
            .flat_map(|ticker| vec![(ticker, "task ended: stop requested".to_owned()); each])
            .collect()
    }
    #[test]
    fn a_shutdown_is_logged_as_a_requested_stop_for_every_series() {
        assert_eq!(shutdown_reasons(|_, _| ()), stops(1));
    }
    #[test]
    fn a_shutdown_after_a_second_connect_is_logged_as_a_requested_stop() {
        let ends = shutdown_reasons(|feed, ticker| {
            let own = feed.series.lock().unwrap()[ticker].clone();
            let deadline = tokio::time::Instant::now() + providers::SHUTDOWN;
            let stopped = block_on(
                own.coordinator
                    .lock()
                    .unwrap()
                    .stop_provider(COINBASE, deadline),
            );
            stopped.unwrap();
            connect(feed, ticker).unwrap();
        });
        // One line for the stop before the second connect, one for the shutdown.
        assert_eq!(ends, stops(2));
    }
    #[test]
    fn a_shutdown_after_the_whole_series_restarted_is_logged_as_a_requested_stop() {
        let ends = shutdown_reasons(|feed, ticker| {
            let own = feed.series.lock().unwrap()[ticker].clone();
            own.coordinator.lock().unwrap().revoke();
            connect(feed, ticker).unwrap();
        });
        assert_eq!(ends, stops(1));
    }

    /// A shutdown at any moment of a running `connect_source`: it still ends every task, none is
    /// logged as anything but a requested stop, and nothing connects afterwards.
    #[test]
    fn a_shutdown_during_a_connect_is_logged_as_a_requested_stop() {
        for step in 0..60 {
            let feed = local_feed(&["KXBTC15M", "KXETH15M"]);
            connect(&feed, "KXBTC15M").unwrap();
            std::thread::scope(|scope| {
                let connecting = scope.spawn(|| connect(&feed, "KXETH15M"));
                std::thread::sleep(std::time::Duration::from_micros(step * 200));
                feed.shutdown().unwrap();
                // Refused or stopped again, depending on the moment.
                let _ = connecting.join().unwrap();
            });
            for own in feed.series.lock().unwrap().values() {
                assert!(!own.coordinator.lock().unwrap().active(COINBASE), "{step}");
            }
            for (ticker, line) in ends(&feed) {
                assert_eq!(line, "task ended: stop requested", "{ticker}, step {step}");
            }
            assert_eq!(connect(&feed, "KXETH15M"), Err("quitting".into()));
        }
    }

    #[test]
    fn two_worker_tokio_runtime_does_not_delay_other_series_while_one_is_busy_or_reconnecting() {
        // Occupy one Tokio worker thread without yielding (simulating a synchronous stall on one
        // coin) and verify another coin's async work still completes promptly on the second worker.
        // With `worker_threads(1)`, this test fails because the second task waits 300 ms.
        let rt = runtime();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocked_coin = rt.spawn(async move {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(std::time::Duration::from_millis(300));
        });
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        let t0 = Instant::now();
        let received = rt.block_on(async {
            let (tx, mut rx) = tokio::sync::mpsc::channel::<u32>(16);
            let producer = tokio::spawn(async move {
                for i in 0..16_u32 {
                    tx.send(i).await.unwrap();
                }
            });
            let mut sum = 0_u32;
            while let Some(v) = rx.recv().await {
                sum += v;
            }
            producer.await.unwrap();
            sum
        });
        let elapsed = t0.elapsed();
        let _ = release_tx.send(());
        let _ = rt.block_on(blocked_coin);

        assert_eq!(received, 120);
        assert!(
            elapsed < std::time::Duration::from_millis(100),
            "second coin was delayed by {elapsed:?} while one worker thread was occupied"
        );
    }
}
