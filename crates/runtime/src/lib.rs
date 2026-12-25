//! Portable Linux/container runtime for Metten: live provider feeds, file/env credentials,
//! and headless observed paper execution without macOS or desktop framework dependencies.

pub mod paper;
pub mod provider_credential;
pub mod providers;

use metten_engine::{Engine, paper as engine_paper, strategy};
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

/// Self-contained container runtime owning the SQLite engine, provider feeds, credentials, and
/// paper playback driver.
pub struct ContainerSession {
    engine: Arc<Engine>,
    coordinator: Mutex<providers::Coordinator>,
    credentials: Mutex<provider_credential::Credentials<provider_credential::FileEnvStore>>,
    source_handle: Arc<Mutex<Option<providers::SourceHandle>>>,
    transport: Arc<providers::transport::Transport>,
    revocation: Mutex<providers::Revocation>,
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
        std::fs::create_dir_all(workspace).map_err(|e| {
            format!(
                "Cannot open workspace {}: check disk space and folder permissions ({e})",
                workspace.display()
            )
        })?;
        let engine = Arc::new(Engine::open(workspace.join("session.sqlite"))?);
        let transport = Arc::new(
            providers::transport::Transport::new(environment)
                .map_err(|_| "Cannot prepare source transport".to_string())?,
        );
        let coordinator = providers::Coordinator::new();
        let revocation = coordinator.revocation();
        let source_handle: Arc<Mutex<Option<providers::SourceHandle>>> = Arc::new(Mutex::new(None));
        let mut native_paper = paper::NativePaper::default();
        let observe_handle = source_handle.clone();
        native_paper.observe = Some(Arc::new(move |wanted| {
            let guard = observe_handle.lock().ok()?;
            let view = guard.as_ref()?.latest.borrow().clone()?;
            view.paper_frame(wanted).ok()
        }));
        let paper_stop = native_paper.stop_signal();
        Ok(Self {
            engine,
            coordinator: Mutex::new(coordinator),
            credentials: Mutex::new(provider_credential::Credentials::new(store)),
            source_handle,
            transport,
            revocation: Mutex::new(revocation),
            paper: Mutex::new(native_paper),
            paper_stop,
            quitting: AtomicBool::new(false),
        })
    }

    pub fn engine(&self) -> &Arc<Engine> {
        &self.engine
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
        let view = self
            .source_handle
            .lock()
            .ok()?
            .as_ref()?
            .latest
            .borrow()
            .clone()?;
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
    }

    pub fn paper_request(
        &self,
        mut request: engine_paper::Request,
    ) -> Result<serde_json::Value, engine_paper::Failure> {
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
        if let Ok(revocation) = self.revocation.lock() {
            revocation.revoke();
        }
        let paper_stopped =
            paper::NativePaper::stop_owner(&self.paper, Instant::now() + providers::SHUTDOWN);
        let provider_result = match self.coordinator.lock() {
            Ok(mut owner) => {
                block_on(owner.shutdown(tokio::time::Instant::now() + providers::SHUTDOWN))
            }
            Err(_) => Err(providers::Failure::Unavailable),
        };
        let save_result = self.engine.stop_and_save();
        if !paper_stopped {
            return Err("Timed out waiting for paper playback to stop.".into());
        }
        if let Err(e) = provider_result {
            return Err(format!("Provider shutdown failed: {e:?}"));
        }
        save_result
    }
}
