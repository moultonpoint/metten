//! Container HTTP API and embedded Strategy Arena web dashboard.
//!
//! Serves read-only status/journal views, deterministic strategy JSON validation/saving,
//! one-click in-memory deterministic replay, and immediate pause/resume/stop-after-market
//! controls without ever exposing credentials or private keys.

use crate::{
    arena::{
        ArenaControl, ArenaScorecard, StrategyDocSummary, StrategyEntry, StrategyHistoryResponse,
        score_from_parts,
    },
    ledger,
    replay::{self, Recording, StrategyReplayOutcome, TickRecorder},
};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use metten_engine::{Engine, RunReader, ValidatedStrategy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::oneshot};

const INDEX_HTML: &str = include_str!("dashboard/index.html");
const TOKENS_CSS: &str = include_str!("dashboard/tokens.css");
const APP_CSS: &str = include_str!("dashboard/app.css");
const APP_JS: &str = include_str!("dashboard/app.js");
const INTER_WOFF2: &[u8] = include_bytes!("../../../assets/fonts/InterVariable.woff2");
const SAMPLE_RECORDING_JSONL: &str = include_str!("../../../examples/btc15m-reversal-sample.jsonl");
const DEFAULT_REPLAY_SETTINGS_JSON: &str =
    include_str!("../../../examples/paper-settings.example.json");
const FAVICON_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><style>rect{fill:#F8FAFC}.ink{fill:#15171C}@media(prefers-color-scheme:dark){rect{fill:#15171C}.ink{fill:#F1EFE8}}</style><rect width="24" height="24" rx="5"/><path class="ink" d="M10.1 4.5h6.1c1.2 0 2 .8 2 2v.6c0 1.2-.8 2-2 2h-2.1c-.7 0-1-.2-1.4-.6-.4-.4-.9-.6-1.6-.6H7.9c-.3 0-.4-.2-.2-.5l1.1-2.1c.3-.5.7-.8 1.3-.8Z"/><path fill="#304FFF" d="M5.5 8.5h6c1.2 0 2 1 1.6 2.1l-.9 1.7c-.2.4-.5.6-1.1.6H5.5c-1.2 0-2.1-.9-2.1-2.2 0-1.2.9-2.2 2.1-2.2Z"/><path class="ink" d="M8.3 13.4h3.2c.9 0 1.4-.2 1.7-.8.2-.7.7-1 1.3-1h1.7c1.2 0 2 .9 2 2.2v1c0 1.2-.8 2-2 2H8.3c-1.1 0-1.8-.8-1.8-1.7 0-1 .7-1.7 1.8-1.7Z"/></svg>"##;

const SAMPLE_RECORDING_ID: &str = "sample:btc15m-reversal";
const WORKSPACE_RECORDING_ID: &str = "workspace:all";
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024;
/// The longest recording replayed here, under 6 minutes of both series: a replay takes processor
/// time from the paper bot. `metten replay` has no limit.
const MAX_REPLAY_READS: usize = 250_000;
const _: () = assert!(replay::MAX_SEGMENT_FRAMES < MAX_REPLAY_READS);
const CSP_HEADER: &str = "default-src 'self'; style-src 'self'; font-src 'self'; script-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
const DISCLAIMER: &str = "Paper and replay outcomes never prove live exchange acceptance or fills.";

fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Shared state served by the container HTTP server (live Arena or standalone workspace standby).
pub struct DashboardState {
    workspace: PathBuf,
    strategies_dir: Option<PathBuf>,
    allow_save: bool,
    control: RwLock<Option<Arc<ArenaControl>>>,
    recorder: RwLock<Option<Arc<TickRecorder>>>,
    /// Scored runs by strategy, filled only by requests for past runs. Also makes those requests
    /// take turns, so several open pages never read the same records at once.
    kept_runs: Mutex<BTreeMap<String, ledger::KeptRuns>>,
}

impl DashboardState {
    pub fn new(workspace: PathBuf, strategies_dir: Option<PathBuf>, allow_save: bool) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            strategies_dir,
            allow_save,
            control: RwLock::new(None),
            recorder: RwLock::new(None),
            kept_runs: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn attach_control(&self, control: Arc<ArenaControl>) {
        if let Ok(mut slot) = self.control.write() {
            *slot = Some(control);
        }
    }

    pub fn attach_recorder(&self, recorder: Arc<TickRecorder>) {
        if let Ok(mut slot) = self.recorder.write() {
            *slot = Some(recorder);
        }
    }

    fn control(&self) -> Option<Arc<ArenaControl>> {
        self.control.read().ok().and_then(|g| g.clone())
    }

    fn recorder(&self) -> Option<Arc<TickRecorder>> {
        self.recorder.read().ok().and_then(|g| g.clone())
    }

    fn can_save_strategy(&self) -> bool {
        self.allow_save && self.strategies_dir.as_ref().is_some_and(|d| d.is_dir())
    }

    fn save_disabled_reason(&self) -> Option<&'static str> {
        if self.can_save_strategy() {
            None
        } else if !self.allow_save {
            Some(
                "Saving is disabled (set METTEN_HTTP_ALLOW_SAVE=1 or pass --allow-save with a writable strategies folder).",
            )
        } else {
            Some("No writable strategies directory is mounted.")
        }
    }

    fn standby_catalog(&self) -> Vec<StrategyDocSummary> {
        let Some(dir) = self.strategies_dir.as_ref() else {
            return Vec::new();
        };
        ledger::load_strategy_catalog(dir)
    }

    fn standby_scorecard(&self) -> ArenaScorecard {
        let arena_root = self.workspace.join("arena");
        let Ok(read_dir) = fs::read_dir(&arena_root) else {
            return ArenaScorecard {
                mode: "paper",
                strategy_count: 0,
                strategies: Vec::new(),
            };
        };
        let mut dirs: Vec<(String, PathBuf)> = read_dir
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let p = e.path();
                let slug = e.file_name().to_str()?.to_owned();
                let db = p.join("session.sqlite");
                db.is_file().then_some((slug, db))
            })
            .collect();
        dirs.sort_by(|a, b| a.0.cmp(&b.0));

        // Load catalog once per poll instead of once per strategy.
        let catalog = self.standby_catalog();
        let mut ranked = Vec::new();
        for (slug, db) in dirs {
            let name = catalog
                .iter()
                .find(|s| s.slug == slug)
                .map(|s| s.name.clone())
                .unwrap_or_else(|| slug.clone());
            let entry = StrategyEntry {
                slug: slug.clone(),
                name,
                path: PathBuf::from(format!("{slug}.json")),
                series: Default::default(),
                sources: Vec::new(),
                streams: [false; 6],
            };
            // Strictly read-only SQLite open: zero locks, zero crash recovery, zero writes.
            match Engine::inspect_readonly_run_markets(&db) {
                Ok((latest, rows)) => {
                    ranked.push(score_from_parts(&entry, latest.as_ref(), &rows, None));
                }
                Err(err) => {
                    ranked.push(score_from_parts(&entry, None, &[], Some(err)));
                }
            }
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.slug.cmp(&b.1.slug)));
        ArenaScorecard {
            mode: "paper",
            strategy_count: ranked.len(),
            strategies: ranked.into_iter().map(|(_, s)| s).collect(),
        }
    }

    fn standby_history(
        &self,
        slug: &str,
        before: Option<i64>,
    ) -> Result<Option<StrategyHistoryResponse>, String> {
        if !is_valid_slug(slug) {
            return Ok(None);
        }
        let db = self
            .workspace
            .join("arena")
            .join(slug)
            .join("session.sqlite");
        if !db.is_file() {
            return Ok(None);
        }
        let run = Engine::inspect_readonly_latest(&db)?;
        let (markets, next_cursor) = if let Some(ref latest) = run
            && let Ok(run_id) = latest.run_id.parse::<i64>()
        {
            let page = Engine::inspect_readonly_history(&db, Some(run_id), before)?;
            (page.markets, page.next_cursor)
        } else {
            (Vec::new(), None)
        };
        let name = self
            .standby_catalog()
            .into_iter()
            .find(|s| s.slug == slug)
            .map(|s| s.name)
            .unwrap_or_else(|| slug.to_owned());
        Ok(Some(StrategyHistoryResponse {
            slug: slug.to_owned(),
            name,
            mode: "paper",
            run,
            markets,
            next_cursor,
        }))
    }

    fn arena_database(&self, slug: &str) -> Option<PathBuf> {
        let db = self
            .workspace
            .join("arena")
            .join(slug)
            .join("session.sqlite");
        (is_valid_slug(slug) && db.is_file()).then_some(db)
    }

    /// Every run's record and their totals, from a read-only view of the strategy's database: a
    /// running arena's engine is never asked, so it is never kept waiting.
    fn past_runs(
        &self,
        slug: &str,
        before: Option<i64>,
    ) -> Result<Option<ledger::RunsPage>, String> {
        let Some(db) = self.arena_database(slug) else {
            return Ok(None);
        };
        let mut kept = self
            .kept_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (kept.entry(slug.to_owned()).or_default())
            .read(&db, before)
            .map(Some)
            .map_err(|e| unreadable(slug, &db, &e))
    }

    /// One page of run `run`'s markets, read as `past_runs` reads.
    fn past_run_history(
        &self,
        slug: &str,
        run: i64,
        before: Option<i64>,
    ) -> Result<Option<StrategyHistoryResponse>, String> {
        let Some(db) = self.arena_database(slug) else {
            return Ok(None);
        };
        let read = || {
            let reader = RunReader::open(&db)?;
            if !reader.run_ids()?.contains(&run) {
                return Ok(None);
            }
            reader.at_once(|reader| Ok(Some((reader.run(run)?, reader.history(run, before)?))))?
        };
        let Some((run, page)) = read().map_err(|e: String| unreadable(slug, &db, &e))? else {
            return Ok(None);
        };
        let catalog = match self.control() {
            Some(control) => control.strategies_catalog(),
            None => self.standby_catalog(),
        };
        let name = catalog.into_iter().find(|s| s.slug == slug);
        Ok(Some(StrategyHistoryResponse {
            slug: slug.to_owned(),
            name: name.map_or_else(|| slug.to_owned(), |s| s.name),
            mode: "paper",
            run: Some(run),
            markets: page.markets,
            next_cursor: page.next_cursor,
        }))
    }

    fn recordings_dir(&self) -> PathBuf {
        self.workspace.join("recordings")
    }

    fn list_recordings(&self) -> Vec<Value> {
        let mut out = vec![json!({
            "id": SAMPLE_RECORDING_ID,
            "label": "Bundled 5-Market BTC 15m Reversal Sample (Controlled)",
            "kind": "sample_controlled",
            "bytes": SAMPLE_RECORDING_JSONL.len(),
        })];

        let rec_dir = self.recordings_dir();
        if let Ok(read_dir) = fs::read_dir(&rec_dir) {
            let mut files: Vec<(String, u64)> = read_dir
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let p = e.path();
                    if !p.is_file() {
                        return None;
                    }
                    let name = p.file_name().and_then(|n| n.to_str())?.to_owned();
                    if !replay::is_recording(&name) {
                        return None;
                    }
                    let size = e.metadata().ok().map_or(0, |m| m.len());
                    Some((name, size))
                })
                .collect();
            files.sort_by(|a, b| a.0.cmp(&b.0));
            if !files.is_empty() {
                let total_bytes: u64 = files.iter().map(|(_, s)| *s).sum();
                out.push(json!({
                    "id": WORKSPACE_RECORDING_ID,
                    "label": format!("All Recorded Workspace Segments ({} files)", files.len()),
                    "kind": "observed_recording",
                    "bytes": total_bytes,
                }));
                for (name, bytes) in files {
                    out.push(json!({
                        "id": name,
                        "label": format!("Recorded: {name}"),
                        "kind": "observed_recording",
                        "bytes": bytes,
                    }));
                }
            }
        }
        out
    }

    fn recording_by_id(&self, recording_id: &str) -> Result<Recording, String> {
        if recording_id.is_empty() || recording_id == SAMPLE_RECORDING_ID {
            return Ok(Recording::bundled(
                SAMPLE_RECORDING_ID,
                SAMPLE_RECORDING_JSONL,
            ));
        }
        if recording_id == WORKSPACE_RECORDING_ID {
            return replay::open_recording(&self.recordings_dir());
        }
        if recording_id.contains('/')
            || recording_id.contains('\\')
            || recording_id.contains("..")
            || !replay::is_recording(recording_id)
        {
            return Err("invalid recording identifier".into());
        }
        let target = self.recordings_dir().join(recording_id);
        replay::open_recording(&target)
    }

    fn default_replay_settings(&self) -> Value {
        if let Some(dir) = self.strategies_dir.as_ref() {
            let candidate = dir.join("paper-settings.example.json");
            if let Ok(bytes) = fs::read(candidate)
                && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            {
                return val;
            }
        }
        serde_json::from_str(DEFAULT_REPLAY_SETTINGS_JSON).unwrap_or_else(|_| {
            json!({
                "quantity": "1",
                "minimum_price": "1",
                "maximum_price": "99",
                "starting_balance": "100",
                "maximum_loss": "25",
                "profit_target": null,
                "resume_next_day": true
            })
        })
    }
}

/// Validates a safe strategy slug: lowercase ASCII alphanumeric + internal hyphens, 1..=48 chars.
pub fn is_valid_slug(slug: &str) -> bool {
    ledger::is_valid_slug(slug)
}

/// Names what could not be read, without the host path SQLite puts in its errors.
fn unreadable(slug: &str, db: &Path, error: &str) -> String {
    let error = error.replace(&db.display().to_string(), "session.sqlite");
    format!("the saved records of '{slug}' cannot be read: {error}")
}

/// Handle to a running HTTP server task; stops cleanly on `shutdown()` or `Drop`.
pub struct HttpServerHandle {
    addr: SocketAddr,
    shutdown_tx: RwLock<Option<oneshot::Sender<()>>>,
}

impl HttpServerHandle {
    /// Starts the container HTTP API & dashboard server on `bind` using the shared Tokio runtime.
    pub fn start(bind: SocketAddr, state: Arc<DashboardState>) -> Result<Self, String> {
        let (listener, addr) = crate::block_on(async {
            let listener = TcpListener::bind(bind)
                .await
                .map_err(|e| format!("cannot bind HTTP dashboard on {bind}: {e}"))?;
            let addr = listener
                .local_addr()
                .map_err(|e| format!("cannot read bound HTTP address: {e}"))?;
            Ok::<_, String>((listener, addr))
        })?;

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        crate::runtime().spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, _peer)) = accepted else {
                            continue;
                        };
                        let state = state.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |req: Request<Incoming>| {
                                let state = state.clone();
                                async move { Ok::<_, std::convert::Infallible>(handle_request(state, req).await) }
                            });
                            let _ = http1::Builder::new()
                                .serve_connection(io, service)
                                .await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            shutdown_tx: RwLock::new(Some(shutdown_tx)),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn shutdown(&self) {
        if let Ok(mut tx) = self.shutdown_tx.write()
            && let Some(sender) = tx.take()
        {
            let _ = sender.send(());
        }
    }
}

impl Drop for HttpServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn with_security_headers(builder: http::response::Builder) -> http::response::Builder {
    builder
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::CONTENT_SECURITY_POLICY, CSP_HEADER)
}

fn text_response(
    status: StatusCode,
    content_type: &str,
    body: &'static str,
    head_only: bool,
) -> Response<Full<Bytes>> {
    let payload = if head_only {
        Bytes::new()
    } else {
        Bytes::from_static(body.as_bytes())
    };
    with_security_headers(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, body.len())
        .body(Full::new(payload))
        .unwrap()
}

fn binary_response(
    status: StatusCode,
    content_type: &str,
    cache_control: &str,
    body: &'static [u8],
    head_only: bool,
) -> Response<Full<Bytes>> {
    let payload = if head_only {
        Bytes::new()
    } else {
        Bytes::from_static(body)
    };
    Response::builder()
        .status(status)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::X_FRAME_OPTIONS, "DENY")
        .header(header::REFERRER_POLICY, "no-referrer")
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::CONTENT_SECURITY_POLICY, CSP_HEADER)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, body.len())
        .body(Full::new(payload))
        .unwrap()
}

fn json_response(status: StatusCode, value: &Value, head_only: bool) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let len = bytes.len();
    let payload = if head_only {
        Bytes::new()
    } else {
        Bytes::from(bytes)
    };
    with_security_headers(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CONTENT_LENGTH, len)
        .body(Full::new(payload))
        .unwrap()
}

fn method_not_allowed(allow: &str) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(&json!({ "error": "method not allowed" })).unwrap();
    with_security_headers(Response::builder())
        .status(StatusCode::METHOD_NOT_ALLOWED)
        .header(header::ALLOW, allow)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Full::new(Bytes::from(bytes)))
        .unwrap()
}

fn is_allowed_host(host_header: &str) -> bool {
    let raw = host_header.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return false;
    }
    let host_only = if raw.starts_with('[') {
        raw.split(']')
            .next()
            .map(|s| format!("{s}]"))
            .unwrap_or(raw)
    } else {
        raw.split(':').next().unwrap_or("").to_owned()
    };
    if matches!(
        host_only.as_str(),
        "localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0"
    ) || host_only.ends_with(".localhost")
        || host_only.ends_with(".ts.net")
    {
        return true;
    }
    // Allow RFC1918 container LAN & Tailscale 100.64.0.0/10 IPv4 literals.
    if let Ok(ip) = host_only.parse::<std::net::Ipv4Addr>() {
        let octets = ip.octets();
        return ip.is_loopback()
            || ip.is_private()
            || (octets[0] == 100 && (64..=127).contains(&octets[1]));
    }
    false
}

/// Guards all state-changing and compute POST routes against cross-site form/no-cors CSRF and
/// DNS rebinding attacks.
fn check_post_security(req: &Request<Incoming>) -> Option<Response<Full<Bytes>>> {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if let Some(h) = host
        && !is_allowed_host(h)
    {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            &json!({ "error": "disallowed Host header (local/private dashboard host required)" }),
            false,
        ));
    }

    let content_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    let is_json = content_type
        .split(';')
        .next()
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Some(json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &json!({ "error": "POST requests require Content-Type: application/json" }),
            false,
        ));
    }

    if let Some(origin_raw) = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        let origin = origin_raw.trim();
        let origin_host = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .and_then(|rest| rest.split('/').next());
        let matches_host = match (origin_host, host) {
            (Some(oh), Some(h)) => oh.eq_ignore_ascii_case(h) && is_allowed_host(oh),
            (Some(oh), None) => is_allowed_host(oh),
            _ => false,
        };
        if !matches_host {
            return Some(json_response(
                StatusCode::FORBIDDEN,
                &json!({ "error": "cross-origin POST rejected" }),
                false,
            ));
        }
    }
    None
}

/// The numbers a query gives for `keys`. `None` for anything else in it, a bad number or a key
/// given twice: what was asked for in another form must not be answered as if it was not.
fn page_query<const N: usize>(query: Option<&str>, keys: [&str; N]) -> Option<[Option<i64>; N]> {
    let mut values = [None; N];
    for pair in query
        .filter(|q| !q.is_empty())
        .iter()
        .flat_map(|q| q.split('&'))
    {
        let (key, value) = pair.split_once('=')?;
        let slot = &mut values[keys.iter().position(|k| *k == key)?];
        let number = value.parse::<i64>().ok().filter(|n| *n > 0)?;
        if slot.replace(number).is_some() {
            return None;
        }
    }
    Some(values)
}

async fn read_bounded_body(req: Request<Incoming>) -> Result<Bytes, StatusCode> {
    let limited = Limited::new(req.into_body(), MAX_REQUEST_BODY_BYTES);
    match limited.collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(_) => Err(StatusCode::PAYLOAD_TOO_LARGE),
    }
}

#[derive(Deserialize)]
struct SaveStrategyBody {
    slug: String,
    json: String,
    #[serde(default)]
    overwrite: bool,
}

#[derive(Deserialize)]
struct ReplayRequestBody {
    #[serde(default)]
    json: Option<String>,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    recording: Option<String>,
    #[serde(default)]
    settings: Option<Value>,
    #[serde(default)]
    all: bool,
}

fn extract_strategy_json(bytes: &[u8]) -> Result<String, String> {
    let parsed: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("request body is not valid JSON: {e}"))?;
    if let Some(s) = parsed.get("json").and_then(Value::as_str) {
        return Ok(s.to_owned());
    }
    if parsed.is_object() && parsed.get("format").is_some() {
        return serde_json::to_string(&parsed).map_err(|e| e.to_string());
    }
    Err("expected JSON object with a string 'json' field or a format-2 strategy object".into())
}

fn validate_strategy_response(raw_json: &str) -> Response<Full<Bytes>> {
    match ValidatedStrategy::parse(raw_json) {
        Ok(strategy) => {
            let req = strategy.requirements();
            let sources: Vec<String> = strategy
                .source_requirements()
                .iter()
                .map(ledger::format_source_req)
                .collect();
            json_response(
                StatusCode::OK,
                &json!({
                    "valid": true,
                    "name": strategy.name(),
                    "support_profile": req.support_profile,
                    "planned_bytes": req.planned_bytes,
                    "sources": sources,
                    "explanation": strategy.explanation(),
                }),
                false,
            )
        }
        Err(errors) => {
            let list: Vec<Value> = errors
                .iter()
                .map(|e| {
                    json!({
                        "path": e.path,
                        "code": e.code,
                        "message": e.message,
                    })
                })
                .collect();
            json_response(
                StatusCode::UNPROCESSABLE_ENTITY,
                &json!({
                    "valid": false,
                    "errors": list,
                }),
                false,
            )
        }
    }
}

fn sanitize_scorecard_paths(mut scorecard: ArenaScorecard) -> ArenaScorecard {
    for strat in &mut scorecard.strategies {
        if let Some(name) = Path::new(&strat.strategy_file)
            .file_name()
            .and_then(|n| n.to_str())
        {
            strat.strategy_file = name.to_owned();
        }
    }
    scorecard
}

/// Applies one operator control to the live arena; reports success only once it took effect.
async fn control_response(
    state: &DashboardState,
    req: &Request<Incoming>,
    action: &'static str,
    apply: fn(&ArenaControl) -> Result<(), String>,
) -> Response<Full<Bytes>> {
    if req.method() != Method::POST {
        return method_not_allowed("POST");
    }
    if let Some(resp) = check_post_security(req) {
        return resp;
    }
    let Some(ctrl) = state.control() else {
        return json_response(
            StatusCode::CONFLICT,
            &json!({ "error": "no active arena running (standby mode)" }),
            false,
        );
    };
    let applied = tokio::task::spawn_blocking(move || {
        apply(&ctrl).map(|()| sanitize_scorecard_paths(ctrl.scorecard()))
    })
    .await;
    match applied {
        Ok(Ok(scorecard)) => json_response(
            StatusCode::OK,
            &json!({ "ok": true, "action": action, "scorecard": scorecard }),
            false,
        ),
        Ok(Err(error)) => json_response(StatusCode::CONFLICT, &json!({ "error": error }), false),
        Err(_) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &json!({ "error": format!("{action} was not confirmed; check strategy status") }),
            false,
        ),
    }
}

async fn handle_request(
    state: Arc<DashboardState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let is_head = method == Method::HEAD;
    let is_read = method == Method::GET || is_head;
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);

    match path.as_str() {
        "/" | "/index.html" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            text_response(
                StatusCode::OK,
                "text/html; charset=utf-8",
                INDEX_HTML,
                is_head,
            )
        }
        "/assets/tokens.css" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            text_response(
                StatusCode::OK,
                "text/css; charset=utf-8",
                TOKENS_CSS,
                is_head,
            )
        }
        "/assets/app.css" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            text_response(StatusCode::OK, "text/css; charset=utf-8", APP_CSS, is_head)
        }
        "/assets/app.js" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            text_response(
                StatusCode::OK,
                "application/javascript; charset=utf-8",
                APP_JS,
                is_head,
            )
        }
        "/assets/favicon.svg" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            text_response(StatusCode::OK, "image/svg+xml", FAVICON_SVG, is_head)
        }
        "/assets/inter.woff2" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            binary_response(
                StatusCode::OK,
                "font/woff2",
                "public, max-age=31536000, immutable",
                INTER_WOFF2,
                is_head,
            )
        }
        "/healthz" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let mode = if state.control().is_some() {
                "arena"
            } else {
                "standby"
            };
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "service": "metten",
                    "version": env!("CARGO_PKG_VERSION"),
                    "mode": mode,
                }),
                is_head,
            )
        }
        "/api/status" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let state_bg = state.clone();
            let payload = tokio::task::spawn_blocking(move || {
                let control = state_bg.control();
                let recorder = state_bg.recorder().map(|r| {
                    let mut stats = r.stats();
                    stats.dir = "recordings".into();
                    stats
                });
                let held = control.as_ref().is_some_and(|ctrl| ctrl.held());
                let all_held = control.as_ref().is_some_and(|ctrl| ctrl.all_held());
                let pause_saved = control.as_ref().is_some_and(|ctrl| ctrl.pause_saved());
                let (runtime_state, scorecard, sources, can_control) = match control {
                    Some(ctrl) => (
                        "live_arena",
                        sanitize_scorecard_paths(ctrl.scorecard()),
                        ctrl.source_snapshot(),
                        true,
                    ),
                    None => (
                        "standby",
                        sanitize_scorecard_paths(state_bg.standby_scorecard()),
                        ledger::disconnected_sources_snapshot(None),
                        false,
                    ),
                };
                let any_paused = held
                    || scorecard
                        .strategies
                        .iter()
                        .any(|s| s.control_state == "paused");
                json!({
                    "mode": scorecard.mode,
                    "runtime_state": runtime_state,
                    "server_utc_ms": now_utc_ms(),
                    "scorecard": scorecard,
                    "sources": sources,
                    "recorder": recorder,
                    "controls": {
                        "paused": all_held,
                        "pause_saved": pause_saved,
                        "can_pause": can_control,
                        "can_resume": can_control && any_paused,
                        "can_stop": can_control,
                        "can_save_strategy": state_bg.can_save_strategy(),
                        "save_disabled_reason": state_bg.save_disabled_reason(),
                    },
                    "disclaimer": DISCLAIMER,
                })
            })
            .await
            .unwrap_or_else(|_| json!({ "error": "status snapshot worker failed" }));
            json_response(StatusCode::OK, &payload, is_head)
        }
        "/api/strategies" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let state_bg = state.clone();
            let list = tokio::task::spawn_blocking(move || match state_bg.control() {
                Some(ctrl) => ctrl.strategies_catalog(),
                None => state_bg.standby_catalog(),
            })
            .await
            .unwrap_or_default();
            json_response(StatusCode::OK, &json!({ "strategies": list }), is_head)
        }
        "/api/recordings" => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let state_bg = state.clone();
            let recordings = tokio::task::spawn_blocking(move || state_bg.list_recordings())
                .await
                .unwrap_or_default();
            json_response(
                StatusCode::OK,
                &json!({ "recordings": recordings }),
                is_head,
            )
        }
        p if p.starts_with("/api/strategies/") && p.ends_with("/history") => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let slug = p
                .trim_start_matches("/api/strategies/")
                .trim_end_matches("/history")
                .to_owned();
            if !is_valid_slug(&slug) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "invalid strategy slug" }),
                    is_head,
                );
            }
            let Some([run, before]) = page_query(query.as_deref(), ["run", "before"]) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "expected run=<number> or before=<number> only" }),
                    is_head,
                );
            };
            let state_bg = state.clone();
            let slug_bg = slug.clone();
            let result = tokio::task::spawn_blocking(move || match (run, state_bg.control()) {
                (Some(run), _) => state_bg.past_run_history(&slug_bg, run, before),
                (None, Some(ctrl)) => ctrl.strategy_history(&slug_bg, before),
                (None, None) => state_bg.standby_history(&slug_bg, before),
            })
            .await
            .unwrap_or_else(|_| Err("history worker failed".into()));
            match result {
                Ok(Some(history)) => json_response(StatusCode::OK, &json!(history), is_head),
                Ok(None) => json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": match run {
                        Some(run) => format!("no saved run {run} of strategy '{slug}'"),
                        None => format!("unknown strategy '{slug}'"),
                    } }),
                    is_head,
                ),
                Err(err) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": err }),
                    is_head,
                ),
            }
        }
        p if p.starts_with("/api/strategies/") && p.ends_with("/runs") => {
            if !is_read {
                return method_not_allowed("GET, HEAD");
            }
            let slug = p
                .trim_start_matches("/api/strategies/")
                .trim_end_matches("/runs")
                .to_owned();
            if !is_valid_slug(&slug) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "invalid strategy slug" }),
                    is_head,
                );
            }
            let Some([before]) = page_query(query.as_deref(), ["before"]) else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "expected before=<number> only" }),
                    is_head,
                );
            };
            let state_bg = state.clone();
            let slug_bg = slug.clone();
            let result = tokio::task::spawn_blocking(move || state_bg.past_runs(&slug_bg, before))
                .await
                .unwrap_or_else(|_| Err("past runs worker failed".into()));
            match result {
                Ok(Some(page)) => json_response(StatusCode::OK, &json!(page), is_head),
                Ok(None) => json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": format!("no saved records of strategy '{slug}'") }),
                    is_head,
                ),
                Err(err) => json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": err }),
                    is_head,
                ),
            }
        }
        "/api/strategies/validate" => {
            if method != Method::POST {
                return method_not_allowed("POST");
            }
            if let Some(resp) = check_post_security(&req) {
                return resp;
            }
            let bytes = match read_bounded_body(req).await {
                Ok(b) => b,
                Err(code) => {
                    return json_response(
                        code,
                        &json!({ "valid": false, "error": "request body exceeds 64 KiB limit" }),
                        false,
                    );
                }
            };
            match extract_strategy_json(&bytes) {
                Ok(raw_json) => validate_strategy_response(&raw_json),
                Err(err) => json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "valid": false, "error": err }),
                    false,
                ),
            }
        }
        "/api/strategies/replay" => {
            if method != Method::POST {
                return method_not_allowed("POST");
            }
            if let Some(resp) = check_post_security(&req) {
                return resp;
            }
            let bytes = match read_bounded_body(req).await {
                Ok(b) => b,
                Err(code) => {
                    return json_response(
                        code,
                        &json!({ "error": "request body exceeds 64 KiB limit" }),
                        false,
                    );
                }
            };
            let payload: ReplayRequestBody = match serde_json::from_slice(&bytes) {
                Ok(p) => p,
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("invalid replay payload: {e}") }),
                        false,
                    );
                }
            };
            let recording_id = payload
                .recording
                .as_deref()
                .unwrap_or(SAMPLE_RECORDING_ID)
                .to_owned();

            if !payload.all {
                let Some(raw_json) = payload.json.clone() else {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": "provide 'json' strategy text or set 'all': true" }),
                        false,
                    );
                };
                let parsed = match ValidatedStrategy::parse(&raw_json) {
                    Ok(s) => s,
                    Err(errors) => {
                        let list: Vec<Value> = errors
                            .iter()
                            .map(
                                |e| json!({ "path": e.path, "code": e.code, "message": e.message }),
                            )
                            .collect();
                        return json_response(
                            StatusCode::UNPROCESSABLE_ENTITY,
                            &json!({ "valid": false, "errors": list, "error": "strategy failed engine validation" }),
                            false,
                        );
                    }
                };
                let slug = payload
                    .slug
                    .as_deref()
                    .map(ledger::sanitize_slug)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ledger::sanitize_slug(parsed.name()));
                let name = parsed.name().to_owned();
                let settings_opt = payload.settings;
                let state_bg = state.clone();

                let res = tokio::task::spawn_blocking(move || {
                    let started = Instant::now();
                    let recording = state_bg.recording_by_id(&recording_id)?;
                    let rec_info = recording.info(MAX_REPLAY_READS)?;
                    let settings =
                        settings_opt.unwrap_or_else(|| state_bg.default_replay_settings());
                    let (_, outcome) = replay::replay_strategy_json(
                        &slug,
                        &name,
                        &format!("{slug}.json"),
                        &raw_json,
                        &settings,
                        &recording,
                    );
                    Ok::<Value, String>(json!({
                        "origin": "deterministic_replay",
                        "disclaimer": DISCLAIMER,
                        "recording": rec_info,
                        "total_elapsed_ms": started.elapsed().as_millis() as u64,
                        "result": outcome,
                    }))
                })
                .await
                .unwrap_or_else(|_| Err("replay worker failed".into()));

                return match res {
                    Ok(val) => json_response(StatusCode::OK, &val, false),
                    Err(err) => {
                        json_response(StatusCode::BAD_REQUEST, &json!({ "error": err }), false)
                    }
                };
            }

            // Benchmark all catalog strategies in parallel on the chosen recording.
            let settings_opt = payload.settings;
            let state_bg = state.clone();
            let res = tokio::task::spawn_blocking(move || {
                let started = Instant::now();
                let catalog = match state_bg.control() {
                    Some(ctrl) => ctrl.strategies_catalog(),
                    None => state_bg.standby_catalog(),
                };
                if catalog.is_empty() {
                    return Err("no strategies found in catalog to benchmark".into());
                }
                let recording = state_bg.recording_by_id(&recording_id)?;
                let rec_info = recording.info(MAX_REPLAY_READS)?;
                let settings = settings_opt.unwrap_or_else(|| state_bg.default_replay_settings());
                let mut outcomes: Vec<((i64, i64), StrategyReplayOutcome)> =
                    std::thread::scope(|scope| {
                        let handles: Vec<_> = catalog
                            .iter()
                            .map(|doc| {
                                scope.spawn(|| {
                                    replay::replay_strategy_json(
                                        &doc.slug,
                                        &doc.name,
                                        &format!("{}.json", doc.slug),
                                        &doc.json,
                                        &settings,
                                        &recording,
                                    )
                                })
                            })
                            .collect();
                        handles
                            .into_iter()
                            .map(|h| h.join().expect("benchmark replay thread panicked"))
                            .collect()
                    });
                outcomes.sort_by(|a, b| {
                    b.0.0
                        .cmp(&a.0.0)
                        .then_with(|| a.0.1.cmp(&b.0.1))
                        .then_with(|| a.1.report.slug.cmp(&b.1.report.slug))
                });
                let list: Vec<StrategyReplayOutcome> =
                    outcomes.into_iter().map(|(_, o)| o).collect();
                Ok::<Value, String>(json!({
                    "origin": "deterministic_replay",
                    "disclaimer": DISCLAIMER,
                    "recording": rec_info,
                    "total_elapsed_ms": started.elapsed().as_millis() as u64,
                    "strategy_count": list.len(),
                    "results": list,
                }))
            })
            .await
            .unwrap_or_else(|_| Err("benchmark replay worker failed".into()));

            match res {
                Ok(val) => json_response(StatusCode::OK, &val, false),
                Err(err) => json_response(StatusCode::BAD_REQUEST, &json!({ "error": err }), false),
            }
        }
        "/api/strategies/save" => {
            if method != Method::POST {
                return method_not_allowed("POST");
            }
            if let Some(resp) = check_post_security(&req) {
                return resp;
            }
            if !state.can_save_strategy() {
                return json_response(
                    StatusCode::FORBIDDEN,
                    &json!({
                        "error": state
                            .save_disabled_reason()
                            .unwrap_or("strategy saving is disabled")
                    }),
                    false,
                );
            }
            let bytes = match read_bounded_body(req).await {
                Ok(b) => b,
                Err(code) => {
                    return json_response(
                        code,
                        &json!({ "error": "request body exceeds 64 KiB limit" }),
                        false,
                    );
                }
            };
            let payload: SaveStrategyBody = match serde_json::from_slice(&bytes) {
                Ok(p) => p,
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("invalid save payload: {e}") }),
                        false,
                    );
                }
            };
            if !is_valid_slug(&payload.slug) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "invalid slug: use 1-48 lowercase letters, digits, or internal hyphens (cannot include 'settings' or 'scenario')"
                    }),
                    false,
                );
            }
            let strategy = match ValidatedStrategy::parse(&payload.json) {
                Ok(s) => s,
                Err(errors) => {
                    let list: Vec<Value> = errors
                        .iter()
                        .map(|e| json!({ "path": e.path, "code": e.code, "message": e.message }))
                        .collect();
                    return json_response(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        &json!({ "valid": false, "errors": list, "error": "strategy failed engine validation" }),
                        false,
                    );
                }
            };
            let dir = state.strategies_dir.as_ref().unwrap();
            let target = dir.join(format!("{}.json", payload.slug));
            if target.exists() && !payload.overwrite {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({
                        "error": format!("Strategy '{}.json' already exists. Choose a new slug or confirm overwrite.", payload.slug),
                        "exists": true,
                        "slug": payload.slug,
                    }),
                    false,
                );
            }
            let formatted = serde_json::from_str::<Value>(&payload.json)
                .and_then(|v| serde_json::to_string_pretty(&v))
                .unwrap_or(payload.json);
            let tmp = dir.join(format!(
                ".{}.{}.{}.tmp",
                payload.slug,
                std::process::id(),
                now_utc_ms()
            ));
            let write_res =
                fs::write(&tmp, format!("{formatted}\n")).and_then(|()| fs::rename(&tmp, &target));
            if let Err(err) = write_res {
                let _ = fs::remove_file(&tmp);
                let status = if err.kind() == std::io::ErrorKind::PermissionDenied
                    || err.kind() == std::io::ErrorKind::ReadOnlyFilesystem
                {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                return json_response(
                    status,
                    &json!({
                        "error": format!("cannot write strategy file (directory may be mounted read-only): {err}")
                    }),
                    false,
                );
            }
            json_response(
                StatusCode::CREATED,
                &json!({
                    "saved": true,
                    "slug": payload.slug,
                    "name": strategy.name(),
                    "explanation": strategy.explanation(),
                }),
                false,
            )
        }
        "/api/control/pause" => {
            control_response(&state, &req, "pause", ArenaControl::pause_all).await
        }
        "/api/control/resume" => {
            control_response(&state, &req, "resume", ArenaControl::resume_all).await
        }
        "/api/control/stop" => {
            control_response(&state, &req, "stop_after_market", |ctrl| {
                ctrl.stop_all();
                ctrl.stop_saved()
            })
            .await
        }
        p if p.starts_with("/api/") => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "endpoint not found" }),
            is_head,
        ),
        _ => text_response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            "Not found",
            is_head,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::ArenaControl;
    use metten_engine::paper::{OBSERVED_REVISION, Request as PaperRequest, Start, decode_request};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn unique_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "metten-http-test-{label}-{}-{}",
            std::process::id(),
            now_utc_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn valid_strategy_json(name: &str) -> String {
        serde_json::to_string(&json!({
            "format": 2,
            "name": name,
            "inputs": [{
                "id": "ask",
                "source": "kalshi",
                "instrument": "current_contract",
                "field": "buyable_ask",
                "unit": "contract_cents",
                "side": "selected_side"
            }],
            "purchase_options": [{
                "id": "buy_yes",
                "side": { "type": "fixed", "side": "yes" },
                "when": {
                    "type": "compare",
                    "left": { "reference": "ask" },
                    "comparison": "less_than",
                    "right": { "value": "40", "unit": "contract_cents" }
                }
            }]
        }))
        .unwrap()
    }

    #[test]
    fn an_unreadable_database_is_named_without_its_folder() {
        let db = Path::new("/private/place/arena/buyer/session.sqlite");
        let shown = unreadable("buyer", db, &format!("unable to open: {}", db.display()));
        assert_eq!(
            shown,
            "the saved records of 'buyer' cannot be read: unable to open: session.sqlite"
        );
    }

    #[test]
    fn healthz_head_and_static_assets_serve_with_security_headers() {
        let dir = unique_dir("assets");
        let state = DashboardState::new(dir.clone(), None, false);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();
            for (path, expected_ct) in [
                ("/", "text/html"),
                ("/assets/tokens.css", "text/css"),
                ("/assets/app.css", "text/css"),
                ("/assets/app.js", "application/javascript"),
                ("/assets/favicon.svg", "image/svg+xml"),
                ("/assets/inter.woff2", "font/woff2"),
                ("/healthz", "application/json"),
                ("/api/recordings", "application/json"),
            ] {
                let resp = client.get(format!("{base}{path}")).send().await.unwrap();
                assert_eq!(resp.status(), 200, "path {path}");
                assert!(
                    resp.headers()
                        .get("content-type")
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .contains(expected_ct)
                );
                assert_eq!(
                    resp.headers().get("x-content-type-options").unwrap(),
                    "nosniff"
                );
                assert_eq!(resp.headers().get("x-frame-options").unwrap(), "DENY");
                assert!(resp.headers().get("content-security-policy").is_some());

                // HEAD must return 200 with empty body.
                let head = client.head(format!("{base}{path}")).send().await.unwrap();
                assert_eq!(head.status(), 200, "HEAD {path}");
                assert!(head.bytes().await.unwrap().is_empty());
            }

            // Wrong method on valid endpoint must return 405 Method Not Allowed.
            let wrong = client
                .get(format!("{base}/api/control/pause"))
                .send()
                .await
                .unwrap();
            assert_eq!(wrong.status(), 405);
            assert_eq!(wrong.headers().get("allow").unwrap(), "POST");
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn post_routes_reject_csrf_cross_origin_and_non_json_content_types() {
        let dir = unique_dir("csrf");
        let strats_dir = dir.join("strategies");
        fs::create_dir_all(&strats_dir).unwrap();
        let state = DashboardState::new(dir.clone(), Some(strats_dir), true);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();

            // text/plain no-cors CSRF attempt -> 415 Unsupported Media Type
            let no_cors = client
                .post(format!("{base}/api/control/stop"))
                .header("content-type", "text/plain")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(no_cors.status(), 415);

            // Foreign Origin header -> 403 Forbidden
            let foreign_origin = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .header("origin", "https://evil.example")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "pwned",
                        "json": valid_strategy_json("Pwned")
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(foreign_origin.status(), 403);

            // Foreign Host header (DNS rebinding) -> 403 Forbidden
            let foreign_host = client
                .post(format!("{base}/api/control/pause"))
                .header("content-type", "application/json")
                .header("host", "rebind.evil.example:8080")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(foreign_host.status(), 403);
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_endpoint_accepts_valid_rejects_invalid_and_caps_oversized_body() {
        let dir = unique_dir("validate");
        let state = DashboardState::new(dir.clone(), None, false);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();

            let ok_resp = client
                .post(format!("{base}/api/strategies/validate"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({ "json": valid_strategy_json("Valid Test") }))
                        .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(ok_resp.status(), 200);
            let ok_body: Value = serde_json::from_str(&ok_resp.text().await.unwrap()).unwrap();
            assert_eq!(ok_body["valid"], true);
            assert_eq!(ok_body["name"], "Valid Test");
            assert!(!ok_body["explanation"].as_str().unwrap().is_empty());

            let bad_resp = client
                .post(format!("{base}/api/strategies/validate"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({ "json": "{\"format\":2,\"name\":\"Bad\"}" }))
                        .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(bad_resp.status(), 422);
            let bad_body: Value = serde_json::from_str(&bad_resp.text().await.unwrap()).unwrap();
            assert_eq!(bad_body["valid"], false);
            assert!(!bad_body["errors"].as_array().unwrap().is_empty());

            let big = "x".repeat(MAX_REQUEST_BODY_BYTES + 1024);
            let big_resp = client
                .post(format!("{base}/api/strategies/validate"))
                .header("content-type", "application/json")
                .body(big)
                .send()
                .await
                .unwrap();
            assert_eq!(big_resp.status(), 413);
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_endpoint_runs_reversal_strategy_on_bundled_sample_in_memory() {
        let dir = unique_dir("replay-api");
        let state = DashboardState::new(dir.clone(), None, false);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();
            let reversal_json = include_str!("../../../examples/reversal-2tick.json");
            let resp = client
                .post(format!("{base}/api/strategies/replay"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "reversal-2tick",
                        "json": reversal_json,
                        "recording": SAMPLE_RECORDING_ID,
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200);
            let body: Value = serde_json::from_str(&resp.text().await.unwrap()).unwrap();
            assert_eq!(body["origin"], "deterministic_replay");
            let report = &body["result"]["report"];
            assert_eq!(report["markets_seen"], 5);
            assert_eq!(report["markets_traded"], 4);
            assert_eq!(report["wins"], 3);
            assert_eq!(report["losses"], 1);
            assert_eq!(report["zero_fills"], 0);
            assert_eq!(report["unsettled_markets"], 0);
            assert_eq!(body["result"]["markets"].as_array().unwrap().len(), 5);
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    /// A replay here takes processor time from the bot, so only `metten replay` takes a long one.
    #[test]
    fn only_the_command_line_replays_a_long_recording() {
        let dir = unique_dir("replay-long");
        fs::create_dir_all(dir.join("recordings")).unwrap();
        let sample = SAMPLE_RECORDING_JSONL.lines().next().unwrap();
        let path = dir.join("recordings/frames-1.jsonl");
        let strategies = dir.join("strategies");
        fs::create_dir_all(&strategies).unwrap();
        let strategy = include_str!("../../../examples/reversal-2tick.json");
        fs::write(strategies.join("s.json"), strategy).unwrap();
        let write = |reads: usize| {
            let later = "{\"v\":3,\"n\":1}\n".repeat(reads - 1);
            fs::write(&path, format!("{sample}\n{later}")).unwrap();
        };
        let state = DashboardState::new(dir.clone(), Some(strategies.clone()), false);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let url = format!("http://{}/api/strategies/replay", server.local_addr());
        // Settings no strategy accepts, so a recording that is let in still replays at once.
        let ask = |body: Value| {
            crate::block_on(async {
                let request = reqwest::Client::new().post(&url);
                let request = request.header("content-type", "application/json");
                let reply = request.body(body.to_string()).send().await.unwrap();
                let status = reply.status().as_u16();
                (status, reply.text().await.unwrap())
            })
        };
        let one = json!({ "json": strategy, "recording": WORKSPACE_RECORDING_ID, "settings": {} });
        let all = json!({ "all": true, "recording": "frames-1.jsonl", "settings": {} });

        write(MAX_REPLAY_READS);
        let (status, reply) = ask(one.clone());
        assert_eq!(status, 200, "{reply}");
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["recording"]["frames_loaded"], MAX_REPLAY_READS);

        write(MAX_REPLAY_READS + 1);
        for body in [one, all] {
            let (status, reply) = ask(body);
            assert_eq!(status, 400, "{reply}");
            assert!(reply.contains("use `metten replay`"), "{reply}");
        }
        server.shutdown();

        let settings = dir.join("settings.json");
        fs::write(&settings, "{}").unwrap();
        let report = replay::replay_path(&strategies.join("s.json"), &settings, &path).unwrap();
        assert_eq!(report.recording.frames_loaded, MAX_REPLAY_READS + 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_strategy_prevents_traversal_and_silent_overwrite_unless_confirmed() {
        let dir = unique_dir("save");
        let strats_dir = dir.join("strategies");
        fs::create_dir_all(&strats_dir).unwrap();

        let state = DashboardState::new(dir.clone(), Some(strats_dir.clone()), true);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();

            let trav = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "../escape",
                        "json": valid_strategy_json("Escape Attempt")
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(trav.status(), 400);

            let reserved = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "my-settings",
                        "json": valid_strategy_json("Reserved")
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(reserved.status(), 400);

            // First save -> 201 Created
            let saved = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "cobalt-dip-v1",
                        "json": valid_strategy_json("Cobalt Dip V1")
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(saved.status(), 201);
            assert!(strats_dir.join("cobalt-dip-v1.json").is_file());

            // Second save without overwrite: true -> 409 Conflict (no silent overwrite!)
            let conflict = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "cobalt-dip-v1",
                        "json": valid_strategy_json("Cobalt Dip V2")
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(conflict.status(), 409);

            // Explicit overwrite: true -> 201 Created
            let overwritten = client
                .post(format!("{base}/api/strategies/save"))
                .header("content-type", "application/json")
                .body(
                    serde_json::to_string(&json!({
                        "slug": "cobalt-dip-v1",
                        "json": valid_strategy_json("Cobalt Dip V2"),
                        "overwrite": true
                    }))
                    .unwrap(),
                )
                .send()
                .await
                .unwrap();
            assert_eq!(overwritten.status(), 201);

            let catalog_resp = client
                .get(format!("{base}/api/strategies"))
                .send()
                .await
                .unwrap();
            assert_eq!(catalog_resp.status(), 200);
            let catalog: Value = serde_json::from_str(&catalog_resp.text().await.unwrap()).unwrap();
            let list = catalog["strategies"].as_array().unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0]["slug"], "cobalt-dip-v1");
            assert_eq!(list[0]["name"], "Cobalt Dip V2");
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_pause_resume_and_stop_fence_active_arena_without_leaking_secrets() {
        let dir = unique_dir("control");
        let strat_path = dir.join("buyer.json");
        let strat_text = valid_strategy_json("Live Control Buyer");
        fs::write(&strat_path, &strat_text).unwrap();

        let engine = Arc::new(Engine::open(dir.join("session.sqlite")).unwrap());
        let saved = engine
            .strategies(metten_engine::StrategyRequest::Save {
                json: strat_text.clone(),
                reviewed_json: strat_text,
            })
            .unwrap();
        let version_id: i64 = match saved {
            metten_engine::StrategyResponse::Saved { version } => version.id.parse().unwrap(),
            other => panic!("unexpected strategy response: {other:?}"),
        };
        let req_val = json!({
            "operation": "start",
            "origin": "observed",
            "start_uuid": "00000000-0000-4000-8000-000000000099",
            "version_id": version_id.to_string(),
            "settings": {
                "quantity": "1",
                "minimum_price": "1",
                "maximum_price": "99",
                "starting_balance": "100",
                "maximum_loss": "25",
                "profit_target": null,
                "resume_next_day": true
            }
        });
        let settings = match decode_request(&req_val).unwrap() {
            PaperRequest::Start { settings, .. } => settings,
            _ => unreachable!(),
        };
        engine
            .paper_start(Start {
                start_uuid: "00000000-0000-4000-8000-000000000099".into(),
                strategy_version_id: version_id,
                auto_transition: false,
                settings,
                scenario_revision: OBSERVED_REVISION.into(),
                markets: Vec::new(),
                settlement_manifest: Vec::new(),
                go_utc_ms: now_utc_ms(),
                continues: None,
            })
            .unwrap();

        let stop_signal = Arc::new(AtomicBool::new(false));
        let entry = StrategyEntry {
            slug: "buyer".into(),
            name: "Live Control Buyer".into(),
            path: strat_path,
            series: Default::default(),
            sources: Vec::new(),
            streams: [false; 6],
        };
        let control = Arc::new(ArenaControl::from_parts(
            &dir,
            vec![entry],
            vec![engine.clone()],
            stop_signal.clone(),
            Some(Arc::new(|| {
                json!({
                    "kind": "snapshot",
                    "environment": "demo",
                    "sources": [
                        {"source": "kalshi", "connection": "open", "enabled": true}
                    ],
                    "markets": []
                })
            })),
        ));

        let state = DashboardState::new(dir.clone(), None, false);
        state.attach_control(control);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();

            let status_text = client
                .get(format!("{base}/api/status"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert!(!status_text.contains("PRIVATE KEY"));
            assert!(!status_text.contains("kalshi.pem"));
            assert!(!status_text.contains("KALSHI_KEY_ID"));
            let status_json: Value = serde_json::from_str(&status_text).unwrap();
            assert_eq!(status_json["mode"], "paper");
            assert_eq!(status_json["runtime_state"], "live_arena");
            assert_eq!(
                status_json["scorecard"]["strategies"][0]["control_state"],
                "collecting"
            );

            let hist_resp = client
                .get(format!("{base}/api/strategies/buyer/history"))
                .send()
                .await
                .unwrap();
            assert_eq!(hist_resp.status(), 200);
            let hist: Value = serde_json::from_str(&hist_resp.text().await.unwrap()).unwrap();
            assert_eq!(hist["slug"], "buyer");
            assert_eq!(hist["mode"], "paper");

            // Pause
            let pause_resp = client
                .post(format!("{base}/api/control/pause"))
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(pause_resp.status(), 200);
            assert_eq!(
                engine.paper_latest().unwrap().unwrap().control_state,
                "paused"
            );

            // Resume
            let resume_resp = client
                .post(format!("{base}/api/control/resume"))
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(resume_resp.status(), 200);
            assert_ne!(
                engine.paper_latest().unwrap().unwrap().control_state,
                "paused"
            );

            // Stop After Market
            let stop_resp = client
                .post(format!("{base}/api/control/stop"))
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(stop_resp.status(), 200);
            assert!(stop_signal.load(Ordering::SeqCst));

            // Issue #226: not "ok" while its stop file cannot be written, here through a link that
            // leads nowhere.
            let stop_file = dir.join(crate::paper::STOP_FILE);
            fs::remove_file(&stop_file).unwrap();
            std::os::unix::fs::symlink("missing/file", &stop_file).unwrap();
            let unsaved = client
                .post(format!("{base}/api/control/stop"))
                .header("content-type", "application/json")
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(unsaved.status(), 409);
            assert!(unsaved.text().await.unwrap().contains("may undo it"));
            fs::remove_file(&stop_file).unwrap();

            // With no run open, a pause still holds and Resume stays available to lift it.
            let run_id = engine.paper_latest().unwrap().unwrap().run_id;
            engine
                .paper_control(
                    run_id.parse().unwrap(),
                    metten_engine::paper::Control::StopAfterMarket,
                )
                .unwrap();
            for (action, held) in [("pause", true), ("resume", false)] {
                let resp = client
                    .post(format!("{base}/api/control/{action}"))
                    .header("content-type", "application/json")
                    .body("{}")
                    .send()
                    .await
                    .unwrap();
                assert_eq!(resp.status(), 200, "{action}");
                let text = client
                    .get(format!("{base}/api/status"))
                    .send()
                    .await
                    .unwrap()
                    .text()
                    .await
                    .unwrap();
                let status: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(status["controls"]["can_resume"], held, "{action}");
                assert_eq!(status["controls"]["paused"], held, "{action}");
                assert_eq!(status["controls"]["pause_saved"], held, "{action}");
            }
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
