//! Portable Linux/container runtime for Metten: live provider feeds, file/env credentials,
//! single-strategy observed paper execution, and parallel multi-strategy Strategy Arena.

pub mod arena;
pub mod http;
pub mod paper;
pub mod provider_credential;
pub mod providers;
pub mod replay;

use metten_engine::{Engine, paper as engine_paper, strategy};
use serde_json::Value;
use std::{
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
pub struct SourceFeed {
    coordinator: Mutex<providers::Coordinator>,
    credentials: Mutex<provider_credential::Credentials<provider_credential::FileEnvStore>>,
    source_handle: Arc<Mutex<Option<providers::SourceHandle>>>,
    transport: Arc<providers::transport::Transport>,
    revocation: Mutex<providers::Revocation>,
    quitting: AtomicBool,
}

impl SourceFeed {
    pub fn open(
        environment: providers::Environment,
        store: provider_credential::FileEnvStore,
    ) -> Result<Self, String> {
        let transport = Arc::new(
            providers::transport::Transport::new(environment)
                .map_err(|_| "Cannot prepare source transport".to_string())?,
        );
        let coordinator = providers::Coordinator::new();
        let revocation = coordinator.revocation();
        Ok(Self {
            coordinator: Mutex::new(coordinator),
            credentials: Mutex::new(provider_credential::Credentials::new(store)),
            source_handle: Arc::new(Mutex::new(None)),
            transport,
            revocation: Mutex::new(revocation),
            quitting: AtomicBool::new(false),
        })
    }

    pub fn observe(&self) -> paper::Observe {
        let handle = self.source_handle.clone();
        Arc::new(move |wanted| {
            let guard = handle.lock().ok()?;
            let view = guard.as_ref()?.latest.borrow().clone()?;
            view.paper_frame(wanted).ok()
        })
    }

    pub fn access_refused_fn(&self) -> Arc<dyn Fn() -> Option<String> + Send + Sync> {
        let handle = self.source_handle.clone();
        Arc::new(move || {
            let view = handle.lock().ok()?.as_ref()?.latest.borrow().clone()?;
            let sources = view.wire_snapshot(0)["sources"].as_array()?.clone();
            sources
                .iter()
                .find(|s| s["connection"] == "access_refused")
                .map(|s| {
                    format!(
                        "{} access refused; check KALSHI_KEY_ID and KALSHI_PRIVATE_KEY_PATH",
                        s["source"].as_str().unwrap_or_default()
                    )
                })
        })
    }

    pub fn snapshot_fn(&self) -> Arc<dyn Fn() -> Value + Send + Sync> {
        let handle = self.source_handle.clone();
        let environment = self.transport.environment().name();
        Arc::new(move || {
            let guard = handle.lock().ok();
            let view = guard
                .as_deref()
                .and_then(|h| h.as_ref())
                .and_then(|h| h.latest.borrow().clone());
            let elapsed = guard
                .as_deref()
                .and_then(|h| h.as_ref())
                .map_or(0, |h| h.elapsed_ms());
            match view {
                Some(view) => {
                    let mut snap = view.wire_snapshot(elapsed);
                    snap["environment"] = serde_json::json!(environment);
                    snap
                }
                None => serde_json::json!({
                    "kind": "snapshot",
                    "environment": environment,
                    "sources": [
                        {"source": "kalshi", "connection": "disconnected", "enabled": false},
                        {"source": "brti", "connection": "disconnected", "enabled": false},
                        {"source": "coinbase", "connection": "disconnected", "enabled": false},
                        {"source": "kraken", "connection": "disconnected", "enabled": false}
                    ]
                }),
            }
        })
    }

    pub fn connect_source(&self, source: strategy::Source) -> Result<(), String> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err("quitting".into());
        }
        let index = source as usize;
        let provider = match index {
            0 | 1 => providers::Provider::Kalshi,
            2 => providers::Provider::Coinbase,
            _ => providers::Provider::Kraken,
        };
        let intent = self
            .source_handle
            .lock()
            .map_err(|_| "source handle poisoned".to_string())?
            .as_ref()
            .map_or(0, |h| h.intent_revision(index));

        let mut owner = self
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
            *self
                .source_handle
                .lock()
                .map_err(|_| "source handle poisoned".to_string())? = None;
            *self
                .revocation
                .lock()
                .map_err(|_| "revocation lock poisoned".to_string())? = owner.revocation();
        }

        let mut handle = {
            let mut slot = self
                .source_handle
                .lock()
                .map_err(|_| "source handle poisoned".to_string())?;
            if slot.is_none() {
                let worker =
                    providers::SourceWorker::prepare_display(self.transport.memory().clone())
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
            match creds.with_signer(self.transport.environment(), |id, key| {
                Ok((id.to_owned(), key.clone()))
            }) {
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
                owner.start_provider(provider, self.transport.clone(), &mut handle, material)
            })
            .map_err(|e| format!("{source:?} unavailable: {e:?}"))?;
        }
        Ok(())
    }

    pub fn access_refused_reason(&self) -> Option<String> {
        (self.access_refused_fn())()
    }

    pub fn shutdown(&self) -> Result<(), String> {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Ok(revocation) = self.revocation.lock() {
            revocation.revoke();
        }
        match self.coordinator.lock() {
            Ok(mut owner) => {
                block_on(owner.shutdown(tokio::time::Instant::now() + providers::SHUTDOWN))
                    .map_err(|e| format!("Provider shutdown failed: {e:?}"))
            }
            Err(_) => Err("Provider shutdown failed: lock poisoned".into()),
        }
    }
}

/// Self-contained container runtime owning one SQLite engine, shared provider feeds, credentials,
/// and paper playback driver.
pub struct ContainerSession {
    engine: Arc<Engine>,
    feed: SourceFeed,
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
        let engine = Arc::new(Engine::open(workspace.join("session.sqlite"))?);
        let feed = SourceFeed::open(environment, store)?;
        let mut native_paper = paper::NativePaper::default();
        let base_observe = feed.observe();
        native_paper.observe = Some(match sink {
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
        let paper_stop = native_paper.stop_signal();
        Ok(Self {
            engine,
            feed,
            paper: Mutex::new(native_paper),
            paper_stop,
            quitting: AtomicBool::new(false),
        })
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
    }

    pub fn connect_source(&self, source: strategy::Source) -> Result<(), String> {
        self.feed.connect_source(source)
    }

    pub fn access_refused_reason(&self) -> Option<String> {
        self.feed.access_refused_reason()
    }

    pub fn paper_request(
        &self,
        mut request: engine_paper::Request,
    ) -> Result<Value, engine_paper::Failure> {
        if self.quitting.load(Ordering::SeqCst) {
            return Err(engine_paper::Failure::new("quitting"));
        }
        if matches!(&request, engine_paper::Request::Resume { .. }) {
            paper::admit_resume(&self.engine, &mut request);
        }
        if let engine_paper::Request::Pause { run_id }
        | engine_paper::Request::StopAfterMarket { run_id } = &request
        {
            self.engine.fence_paper_control(
                *run_id,
                if matches!(&request, engine_paper::Request::Pause { .. }) {
                    engine_paper::Control::Pause
                } else {
                    engine_paper::Control::StopAfterMarket
                },
            )?;
        }
        let mut owner = self
            .paper
            .lock()
            .map_err(|_| engine_paper::Failure::new("unconfirmed"))?;
        paper::dispatch(self.engine.clone(), &mut owner, request)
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
