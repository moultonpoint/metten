//! Portable Linux/container runtime for Metten: live provider feeds, file/env credentials,
//! single-strategy observed paper execution, and parallel multi-strategy Strategy Arena.

pub mod arena;
pub mod backup;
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
    revocation: Mutex<providers::Revocation>,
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
            revocation: Mutex::new(revocation),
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
            *feed
                .revocation
                .lock()
                .map_err(|_| "revocation lock poisoned".to_string())? = owner.revocation();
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
            if let Ok(revocation) = feed.revocation.lock() {
                revocation.revoke();
            }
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
                if wanted.is_some()
                    && let Some(ref f) = frame
                    && !f.deferred
                {
                    sink(f);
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
}
