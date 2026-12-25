//! Container HTTP API and embedded Strategy Arena web dashboard.
//!
//! Serves read-only status/journal views, deterministic strategy JSON validation/saving, and
//! immediate pause/stop-after-market fencing without ever exposing credentials or private keys.

use crate::{
    arena::{
        ArenaControl, ArenaScorecard, StrategyDocSummary, StrategyEntry, StrategyHistoryResponse,
        score_engine,
    },
    replay::TickRecorder,
};
use bytes::Bytes;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use metten_engine::{Engine, ValidatedStrategy};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{net::TcpListener, sync::oneshot};

const INDEX_HTML: &str = include_str!("dashboard/index.html");
const TOKENS_CSS: &str = include_str!("dashboard/tokens.css");
const APP_CSS: &str = include_str!("dashboard/app.css");
const APP_JS: &str = include_str!("dashboard/app.js");
const FAVICON_SVG: &str =
    include_str!("../../../assets/brand/exports/svg/metten-b-micro-primary.svg");

const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024;
const CSP_HEADER: &str = "default-src 'self'; style-src 'self'; script-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'self'";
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
}

impl DashboardState {
    pub fn new(workspace: PathBuf, strategies_dir: Option<PathBuf>, allow_save: bool) -> Arc<Self> {
        Arc::new(Self {
            workspace,
            strategies_dir,
            allow_save,
            control: RwLock::new(None),
            recorder: RwLock::new(None),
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

        let mut ranked = Vec::new();
        for (slug, db) in dirs {
            let Ok(engine) = Engine::open(&db) else {
                continue;
            };
            let name = self
                .find_strategy_name(&slug)
                .unwrap_or_else(|| slug.clone());
            let entry = StrategyEntry {
                slug: slug.clone(),
                name,
                path: PathBuf::from(format!("{slug}.json")),
                sources: Vec::new(),
                streams: [false; 6],
            };
            ranked.push(score_engine(&entry, &engine, None));
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.slug.cmp(&b.1.slug)));
        ArenaScorecard {
            mode: "paper",
            strategy_count: ranked.len(),
            strategies: ranked.into_iter().map(|(_, s)| s).collect(),
        }
    }

    fn standby_catalog(&self) -> Vec<StrategyDocSummary> {
        let Some(dir) = self.strategies_dir.as_ref() else {
            return Vec::new();
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut paths: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            })
            .collect();
        paths.sort();

        let mut out = Vec::new();
        for path in paths {
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            if file_name.contains("settings") || file_name.contains("scenario") {
                continue;
            }
            let Ok(json) = fs::read_to_string(&path) else {
                continue;
            };
            let Ok(parsed) = ValidatedStrategy::parse(&json) else {
                continue;
            };
            let slug = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("strategy")
                .to_ascii_lowercase();
            let sources = parsed
                .source_requirements()
                .iter()
                .map(|r| format!("{:?}.{}.{}", r.source, r.instrument, r.field))
                .collect();
            out.push(StrategyDocSummary {
                slug,
                name: parsed.name().to_owned(),
                sources,
                explanation: parsed.explanation().to_owned(),
                json,
            });
        }
        out
    }

    fn find_strategy_name(&self, slug: &str) -> Option<String> {
        self.standby_catalog()
            .into_iter()
            .find(|s| s.slug == slug)
            .map(|s| s.name)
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
        let engine = Engine::open(&db)?;
        let run = engine
            .paper_latest()
            .map_err(|e| format!("failed to read strategy run: {}", e.code))?;
        let (markets, next_cursor) = if let Some(ref latest) = run
            && let Ok(run_id) = latest.run_id.parse::<i64>()
        {
            let page = engine
                .paper_history(Some(run_id), before)
                .map_err(|e| format!("failed to read strategy history: {}", e.code))?;
            (page.markets, page.next_cursor)
        } else {
            (Vec::new(), None)
        };
        let name = self
            .find_strategy_name(slug)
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
}

/// Validates a safe strategy slug: lowercase ASCII alphanumeric + internal hyphens, 1..=48 chars.
pub fn is_valid_slug(slug: &str) -> bool {
    if slug.is_empty() || slug.len() > 48 {
        return false;
    }
    let bytes = slug.as_bytes();
    if !bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        || !bytes.last().is_some_and(u8::is_ascii_alphanumeric)
    {
        return false;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
    {
        return false;
    }
    !slug.contains("settings") && !slug.contains("scenario")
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
) -> Response<Full<Bytes>> {
    with_security_headers(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .unwrap()
}

fn json_response(status: StatusCode, value: &Value) -> Response<Full<Bytes>> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    with_security_headers(Response::builder())
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Full::new(Bytes::from(bytes)))
        .unwrap()
}

fn parse_query_i64(query: Option<&str>, key: &str) -> Option<i64> {
    let query = query?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=')?;
        if k == key {
            return v.parse::<i64>().ok();
        }
    }
    None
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
                .map(|r| format!("{:?}.{}.{}", r.source, r.instrument, r.field))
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
            )
        }
    }
}

fn sanitize_scorecard_paths(mut scorecard: ArenaScorecard) -> ArenaScorecard {
    // Strip absolute host paths down to basename so responses never leak host directory layout.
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

async fn handle_request(
    state: Arc<DashboardState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(str::to_owned);

    match (method, path.as_str()) {
        (Method::GET, "/") | (Method::GET, "/index.html") => {
            text_response(StatusCode::OK, "text/html; charset=utf-8", INDEX_HTML)
        }
        (Method::GET, "/assets/tokens.css") => {
            text_response(StatusCode::OK, "text/css; charset=utf-8", TOKENS_CSS)
        }
        (Method::GET, "/assets/app.css") => {
            text_response(StatusCode::OK, "text/css; charset=utf-8", APP_CSS)
        }
        (Method::GET, "/assets/app.js") => text_response(
            StatusCode::OK,
            "application/javascript; charset=utf-8",
            APP_JS,
        ),
        (Method::GET, "/assets/favicon.svg") => {
            text_response(StatusCode::OK, "image/svg+xml", FAVICON_SVG)
        }
        (Method::GET, "/healthz") => {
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
            )
        }
        (Method::GET, "/api/status") => {
            let control = state.control();
            let recorder = state.recorder().map(|r| {
                let mut stats = r.stats();
                stats.dir = "recordings".into();
                stats
            });
            let (runtime_state, scorecard, sources, can_control) = match control {
                Some(ctrl) => (
                    "live_arena",
                    sanitize_scorecard_paths(ctrl.scorecard()),
                    ctrl.source_snapshot(),
                    true,
                ),
                None => (
                    "standby",
                    sanitize_scorecard_paths(state.standby_scorecard()),
                    json!({
                        "kind": "snapshot",
                        "sources": [
                            {"source": "kalshi", "connection": "disconnected", "enabled": false},
                            {"source": "brti", "connection": "disconnected", "enabled": false},
                            {"source": "coinbase", "connection": "disconnected", "enabled": false},
                            {"source": "kraken", "connection": "disconnected", "enabled": false}
                        ],
                        "markets": []
                    }),
                    false,
                ),
            };
            json_response(
                StatusCode::OK,
                &json!({
                    "mode": scorecard.mode,
                    "runtime_state": runtime_state,
                    "server_utc_ms": now_utc_ms(),
                    "scorecard": scorecard,
                    "sources": sources,
                    "recorder": recorder,
                    "controls": {
                        "can_pause": can_control,
                        "can_stop": can_control,
                        "can_save_strategy": state.can_save_strategy(),
                    },
                    "disclaimer": DISCLAIMER,
                }),
            )
        }
        (Method::GET, "/api/strategies") => {
            let list = match state.control() {
                Some(ctrl) => ctrl.strategies_catalog(),
                None => state.standby_catalog(),
            };
            json_response(StatusCode::OK, &json!({ "strategies": list }))
        }
        (Method::GET, p) if p.starts_with("/api/strategies/") && p.ends_with("/history") => {
            let slug = p
                .trim_start_matches("/api/strategies/")
                .trim_end_matches("/history");
            if !is_valid_slug(slug) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "error": "invalid strategy slug" }),
                );
            }
            let before = parse_query_i64(query.as_deref(), "before");
            let result = match state.control() {
                Some(ctrl) => ctrl.strategy_history(slug, before),
                None => state.standby_history(slug, before),
            };
            match result {
                Ok(Some(history)) => json_response(StatusCode::OK, &json!(history)),
                Ok(None) => json_response(
                    StatusCode::NOT_FOUND,
                    &json!({ "error": format!("unknown strategy '{slug}'") }),
                ),
                Err(err) => {
                    json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({ "error": err }))
                }
            }
        }
        (Method::POST, "/api/strategies/validate") => {
            let bytes = match read_bounded_body(req).await {
                Ok(b) => b,
                Err(code) => {
                    return json_response(
                        code,
                        &json!({ "valid": false, "error": "request body exceeds 32 KiB limit" }),
                    );
                }
            };
            match extract_strategy_json(&bytes) {
                Ok(raw_json) => validate_strategy_response(&raw_json),
                Err(err) => json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({ "valid": false, "error": err }),
                ),
            }
        }
        (Method::POST, "/api/strategies/save") => {
            if !state.can_save_strategy() {
                return json_response(
                    StatusCode::FORBIDDEN,
                    &json!({ "error": "strategy saving is disabled or strategies directory is not configured" }),
                );
            }
            let bytes = match read_bounded_body(req).await {
                Ok(b) => b,
                Err(code) => {
                    return json_response(
                        code,
                        &json!({ "error": "request body exceeds 32 KiB limit" }),
                    );
                }
            };
            let payload: SaveStrategyBody = match serde_json::from_slice(&bytes) {
                Ok(p) => p,
                Err(e) => {
                    return json_response(
                        StatusCode::BAD_REQUEST,
                        &json!({ "error": format!("invalid save payload: {e}") }),
                    );
                }
            };
            if !is_valid_slug(&payload.slug) {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({
                        "error": "invalid slug: use 1-48 lowercase letters, digits, or internal hyphens (cannot include 'settings' or 'scenario')"
                    }),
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
                    );
                }
            };
            let dir = state.strategies_dir.as_ref().unwrap();
            let target = dir.join(format!("{}.json", payload.slug));
            let formatted = serde_json::from_str::<Value>(&payload.json)
                .and_then(|v| serde_json::to_string_pretty(&v))
                .unwrap_or(payload.json);
            if let Err(err) = fs::write(&target, format!("{formatted}\n")) {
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
            )
        }
        (Method::POST, "/api/control/pause") => {
            let Some(ctrl) = state.control() else {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({ "error": "no active arena running (standby mode)" }),
                );
            };
            ctrl.pause_all();
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "action": "pause",
                    "scorecard": sanitize_scorecard_paths(ctrl.scorecard()),
                }),
            )
        }
        (Method::POST, "/api/control/stop") => {
            let Some(ctrl) = state.control() else {
                return json_response(
                    StatusCode::CONFLICT,
                    &json!({ "error": "no active arena running (standby mode)" }),
                );
            };
            ctrl.stop_all();
            json_response(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "action": "stop_after_market",
                    "scorecard": sanitize_scorecard_paths(ctrl.scorecard()),
                }),
            )
        }
        (_, p) if p.starts_with("/api/") => json_response(
            StatusCode::NOT_FOUND,
            &json!({ "error": "endpoint not found or method not allowed" }),
        ),
        _ => text_response(
            StatusCode::NOT_FOUND,
            "text/plain; charset=utf-8",
            "Not found",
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
    fn healthz_and_static_assets_serve_with_security_headers() {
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
                ("/healthz", "application/json"),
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
            }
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

            // Valid strategy JSON
            let ok_resp = client
                .post(format!("{base}/api/strategies/validate"))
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

            // Invalid strategy JSON -> 422 with structured rule errors
            let bad_resp = client
                .post(format!("{base}/api/strategies/validate"))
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

            // Oversized request body (> 32 KiB) -> 413 Payload Too Large
            let big = "x".repeat(MAX_REQUEST_BODY_BYTES + 1024);
            let big_resp = client
                .post(format!("{base}/api/strategies/validate"))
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
    fn save_strategy_validates_slug_prevents_traversal_and_writes_valid_json() {
        let dir = unique_dir("save");
        let strats_dir = dir.join("strategies");
        fs::create_dir_all(&strats_dir).unwrap();

        let state = DashboardState::new(dir.clone(), Some(strats_dir.clone()), true);
        let server = HttpServerHandle::start("127.0.0.1:0".parse().unwrap(), state).unwrap();
        let base = format!("http://{}", server.local_addr());

        crate::block_on(async {
            let client = reqwest::Client::new();

            // Traversal attempt must be rejected with 400
            let trav = client
                .post(format!("{base}/api/strategies/save"))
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

            // Reserved filename ('settings') rejected with 400
            let reserved = client
                .post(format!("{base}/api/strategies/save"))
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

            // Valid slug + valid strategy -> 201 Created and persisted on disk
            let saved = client
                .post(format!("{base}/api/strategies/save"))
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

            // Appears in GET /api/strategies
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
            assert_eq!(list[0]["name"], "Cobalt Dip V1");
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_pause_and_stop_fence_active_arena_immediately_without_leaking_secrets() {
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
            sources: Vec::new(),
            streams: [false; 6],
        };
        let control = Arc::new(ArenaControl::from_parts(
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

            // Check GET /api/status and verify no secrets or raw key paths appear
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

            // Check GET /api/strategies/buyer/history
            let hist_resp = client
                .get(format!("{base}/api/strategies/buyer/history"))
                .send()
                .await
                .unwrap();
            assert_eq!(hist_resp.status(), 200);
            let hist: Value = serde_json::from_str(&hist_resp.text().await.unwrap()).unwrap();
            assert_eq!(hist["slug"], "buyer");
            assert_eq!(hist["mode"], "paper");

            // POST /api/control/pause immediately fences and pauses the engine run
            let pause_resp = client
                .post(format!("{base}/api/control/pause"))
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(pause_resp.status(), 200);
            let latest_after_pause = engine.paper_latest().unwrap().unwrap();
            assert_eq!(latest_after_pause.control_state, "paused");

            // POST /api/control/stop sets stop_signal and fences StopAfterMarket
            let stop_resp = client
                .post(format!("{base}/api/control/stop"))
                .body("{}")
                .send()
                .await
                .unwrap();
            assert_eq!(stop_resp.status(), 200);
            assert!(stop_signal.load(Ordering::SeqCst));
        });

        server.shutdown();
        let _ = fs::remove_dir_all(&dir);
    }
}
