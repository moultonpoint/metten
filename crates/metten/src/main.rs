//! Portable Linux/container CLI entrypoint for Metten.

use metten_engine::ValidatedStrategy;
use metten_runtime::{
    ContainerSession, SourceFeed, arena, backup, http, ledger, paper,
    provider_credential::FileEnvStore, providers::Environment, replay,
};
use std::{
    ffi::{CString, OsString},
    io::Write,
    net::SocketAddr,
    os::fd::{AsFd, AsRawFd},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_COUNT: AtomicUsize = AtomicUsize::new(0);
/// The stop file of the bot this process runs, if it runs one.
static STOP_FILE: OnceLock<CString> = OnceLock::new();

extern "C" fn handle_termination_signal(sig: libc::c_int) {
    SHUTDOWN_SIGNAL.store(true, Ordering::SeqCst);
    // At once, so the stop outlives a kill or a second signal: a restart then does not undo it.
    if let Some(path) = STOP_FILE.get() {
        // SAFETY: `open` and `close` are async-signal-safe and `path` is never changed or freed.
        unsafe {
            let errno = libc::__errno_location();
            let before = *errno;
            let file = libc::open(
                path.as_ptr(),
                libc::O_CREAT | libc::O_WRONLY | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            );
            if file >= 0 {
                libc::close(file);
            }
            *errno = before;
        }
    }
    let count = SHUTDOWN_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
    // First signal triggers clean stop-after-market; a second SIGINT/SIGTERM exits immediately.
    if count >= 2 {
        unsafe { libc::_exit(128 + sig) };
    }
}

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` only does what is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_termination_signal as *const () as libc::sighandler_t,
        );
    }
}

/// The signal handlers of a command that runs a bot in `workspace`: a signal leaves the stop file.
fn install_bot_signal_handlers(workspace: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let path = workspace.join(paper::STOP_FILE);
    if let Ok(path) = CString::new(path.as_os_str().as_bytes()) {
        let _ = STOP_FILE.set(path);
    }
    install_signal_handlers();
}

fn usage() -> &'static str {
    "Metten container runtime\n\
\n\
Usage:\n\
  metten paper-run [--record] <strategy.json> <settings.json>\n\
  metten --paper-run [--record] <strategy.json> <settings.json>\n\
  metten arena [--record] [--dashboard <addr>] <strategies-dir> <settings.json>\n\
  metten dashboard [--bind <addr>] [--strategies <dir>] [--allow-save]\n\
  metten replay [--markets|--markets-file <new-file>] <strategy.json|strategies-dir> <settings.json> <recording.jsonl.gz|dir>\n\
  metten validate <strategy.json>\n\
  metten storage\n\
  metten export [--strategy <slug>]\n\
  metten backup [--keep <N>]\n\
  metten restore <backup-dir>\n\
  metten check\n\
  metten --paper-check <empty-workspace-dir>\n\
  metten --version\n\
\n\
Environment:\n\
  METTEN_WORKSPACE              SQLite workspace directory (default: /data if present, else ./data)\n\
  METTEN_ENVIRONMENT            Kalshi environment: production (default) or demo\n\
  METTEN_HTTP_BIND              Bind address for container HTTP API & dashboard (e.g. 127.0.0.1:8080)\n\
  METTEN_HTTP_ALLOW_SAVE        Set to 1/true to allow POST /api/strategies/save writes\n\
  METTEN_RECORD_TICKS           Set to 1/true to record observed ticks into <workspace>/recordings\n\
  METTEN_RECORD_DIR             Override recordings directory\n\
  METTEN_RECORD_MAX_MIB         Rolling recording size cap in MiB (default: 512)\n\
  METTEN_RECORD_MAX_AGE_DAYS    Rolling recording age cap in days (default: 14)\n\
  METTEN_BACKUP_KEEP            Backups kept in <workspace>/backups (default: 5)\n\
  KALSHI_KEY_ID                 Kalshi API key ID\n\
  KALSHI_PRIVATE_KEY_PATH       Path to Kalshi PEM private key (default: /run/secrets/kalshi.pem)\n"
}

fn env_truthy(var: &str) -> bool {
    matches!(
        std::env::var(var)
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

fn env_http_bind() -> Result<Option<SocketAddr>, String> {
    match std::env::var("METTEN_HTTP_BIND")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => Ok(None),
        Some(raw) => raw
            .parse::<SocketAddr>()
            .map(Some)
            .map_err(|e| format!("invalid METTEN_HTTP_BIND '{raw}': {e}")),
    }
}

fn split_record_flag(args: &[OsString]) -> (bool, Vec<PathBuf>) {
    let mut record = env_truthy("METTEN_RECORD_TICKS");
    let mut positionals = Vec::new();
    for arg in args {
        if arg.to_str() == Some("--record") {
            record = true;
        } else {
            positionals.push(PathBuf::from(arg));
        }
    }
    (record, positionals)
}

fn parse_arena_flags(
    args: &[OsString],
) -> Result<(bool, Option<SocketAddr>, Vec<PathBuf>), String> {
    let mut record = env_truthy("METTEN_RECORD_TICKS");
    let mut bind = env_http_bind()?;
    let mut positionals = Vec::new();
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].to_str() {
            Some("--record") => {
                record = true;
                idx += 1;
            }
            Some("--dashboard") => {
                let raw = args
                    .get(idx + 1)
                    .and_then(|v| v.to_str())
                    .ok_or("--dashboard requires a socket address (e.g. 127.0.0.1:8080)")?;
                bind = Some(
                    raw.parse::<SocketAddr>()
                        .map_err(|e| format!("invalid --dashboard address '{raw}': {e}"))?,
                );
                idx += 2;
            }
            _ => {
                positionals.push(PathBuf::from(&args[idx]));
                idx += 1;
            }
        }
    }
    Ok((record, bind, positionals))
}

fn workspace_dir() -> PathBuf {
    for var in ["METTEN_WORKSPACE", "METTEN_TEST_WORKSPACE"] {
        if let Some(path) = std::env::var_os(var)
            && !path.is_empty()
        {
            return PathBuf::from(path);
        }
    }
    let container_default = Path::new("/data");
    if container_default.is_dir() {
        container_default.to_path_buf()
    } else {
        PathBuf::from("data")
    }
}

fn environment() -> Result<Environment, String> {
    match std::env::var("METTEN_ENVIRONMENT")
        .ok()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None | Some("production") => Ok(Environment::Production),
        Some("demo") => Ok(Environment::Demo),
        Some(other) => Err(format!(
            "invalid METTEN_ENVIRONMENT '{other}': expected 'production' or 'demo'"
        )),
    }
}

fn validate_command(path: &Path) -> Result<(), String> {
    let text =
        std::fs::read_to_string(path).map_err(|e| format!("strategy file unreadable: {e}"))?;
    match ValidatedStrategy::parse(&text) {
        Ok(strategy) => {
            let req = strategy.requirements();
            let sources: Vec<_> = strategy
                .source_requirements()
                .iter()
                .map(ledger::format_source_req)
                .collect();
            let out = serde_json::json!({
                "valid": true,
                "name": strategy.name(),
                "support_profile": req.support_profile,
                "planned_bytes": req.planned_bytes,
                "sources": sources,
                "explanation": strategy.explanation(),
            });
            println!("{out}");
            Ok(())
        }
        Err(errors) => {
            let details: Vec<_> = errors
                .iter()
                .map(|e| format!("{}: {} ({})", e.path, e.message, e.code))
                .collect();
            Err(format!(
                "strategy validation failed:\n{}",
                details.join("\n")
            ))
        }
    }
}

fn paper_run_command(strategy: PathBuf, settings: PathBuf, record: bool) -> Result<(), String> {
    let workspace = workspace_dir();
    install_bot_signal_handlers(&workspace);
    let env = environment()?;
    let recorder = if record {
        let cfg = replay::RecorderConfig::for_workspace(&workspace);
        eprintln!(
            "tick recorder enabled: {} (cap {} MiB, max age {} days)",
            cfg.dir.display(),
            cfg.max_total_bytes / (1024 * 1024),
            cfg.max_age.as_secs() / (24 * 60 * 60)
        );
        Some(replay::TickRecorder::start(cfg)?)
    } else {
        None
    };
    let sink = recorder.as_ref().map(|r| r.frame_sink());
    let session =
        ContainerSession::open_with_sink(&workspace, env, FileEnvStore::from_env(), sink)?;
    let engine_result = Ok(session.engine().clone());
    let files = [strategy, settings];
    let run_result = paper::paper_run_with_stop(
        &workspace,
        &engine_result,
        &files,
        &SHUTDOWN_SIGNAL,
        &mut |series, source| session.connect_source(series, source),
        &|| session.access_refused_reason(),
        &mut |request| session.paper_request(request),
    );
    let shutdown_result = session.shutdown();
    drop(session);
    if let Some(rec) = recorder {
        let stats = rec.flush_and_stop();
        eprintln!(
            "tick recorder stopped: {} frames written, {} dropped, {} bytes, {} pruned",
            stats.frames_written, stats.frames_dropped, stats.bytes_written, stats.segments_pruned
        );
    }
    match (run_result, shutdown_result) {
        (Ok(report), Ok(())) => {
            println!("{report}");
            paper::finished(&workspace)
        }
        (Ok(report), Err(shutdown_err)) => {
            println!("{report}");
            Err(format!("shutdown failed: {shutdown_err}"))
        }
        (Err(run_err), Ok(())) => Err(run_err),
        (Err(run_err), Err(shutdown_err)) => {
            Err(format!("{run_err}; shutdown also failed: {shutdown_err}"))
        }
    }
}

fn arena_command(
    strategies_dir: PathBuf,
    settings: PathBuf,
    record: bool,
    dashboard_bind: Option<SocketAddr>,
) -> Result<(), String> {
    let workspace = workspace_dir();
    install_bot_signal_handlers(&workspace);
    let env = environment()?;
    let recorder = if record {
        let cfg = replay::RecorderConfig::for_workspace(&workspace);
        eprintln!(
            "tick recorder enabled: {} (cap {} MiB, max age {} days)",
            cfg.dir.display(),
            cfg.max_total_bytes / (1024 * 1024),
            cfg.max_age.as_secs() / (24 * 60 * 60)
        );
        Some(replay::TickRecorder::start(cfg)?)
    } else {
        None
    };
    let sink = recorder.as_ref().map(|r| r.frame_sink());
    let allow_save = env_truthy("METTEN_HTTP_ALLOW_SAVE");
    let (http_server, on_ready) = if let Some(bind) = dashboard_bind {
        let dash_state =
            http::DashboardState::new(workspace.clone(), Some(strategies_dir.clone()), allow_save);
        if let Some(ref rec) = recorder {
            dash_state.attach_recorder(rec.clone());
        }
        let server = http::HttpServerHandle::start(bind, dash_state.clone())?;
        eprintln!(
            "Metten dashboard listening on http://{}",
            server.local_addr()
        );
        let callback: Box<dyn FnOnce(Arc<arena::ArenaControl>) + Send> =
            Box::new(move |ctrl| dash_state.attach_control(ctrl));
        (Some(server), Some(callback))
    } else {
        (None, None)
    };
    let feed = Arc::new(SourceFeed::open(env, FileEnvStore::from_env())?);
    let stop = Arc::new(AtomicBool::new(false));
    let bridge_stop = stop.clone();
    let bridge_done = Arc::new(AtomicBool::new(false));
    let bridge_done_flag = bridge_done.clone();
    let signal_bridge = std::thread::spawn(move || {
        while !bridge_done_flag.load(Ordering::SeqCst) {
            if SHUTDOWN_SIGNAL.load(Ordering::SeqCst) {
                bridge_stop.store(true, Ordering::SeqCst);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    });
    let arena_result = arena::run_live_arena(
        &workspace,
        &strategies_dir,
        &settings,
        feed.clone(),
        stop,
        sink,
        on_ready,
    );
    bridge_done.store(true, Ordering::SeqCst);
    let _ = signal_bridge.join();
    if let Some(server) = http_server {
        server.shutdown();
    }
    let shutdown_result = feed.shutdown();
    if let Some(rec) = recorder {
        let stats = rec.flush_and_stop();
        eprintln!(
            "tick recorder stopped: {} frames written, {} dropped, {} bytes, {} pruned",
            stats.frames_written, stats.frames_dropped, stats.bytes_written, stats.segments_pruned
        );
    }
    match (arena_result, shutdown_result) {
        (Ok(scorecard), Ok(())) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&scorecard).unwrap_or_default()
            );
            if scorecard.failed() {
                Err("no arena strategy ended cleanly, and at least one with an error".into())
            } else {
                paper::finished(&workspace)
            }
        }
        (Ok(scorecard), Err(shutdown_err)) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&scorecard).unwrap_or_default()
            );
            Err(format!("shutdown failed: {shutdown_err}"))
        }
        (Err(arena_err), Ok(())) => Err(arena_err),
        (Err(arena_err), Err(shutdown_err)) => {
            Err(format!("{arena_err}; shutdown also failed: {shutdown_err}"))
        }
    }
}

fn dashboard_command(args: &[OsString]) -> Result<(), String> {
    install_signal_handlers();
    let mut bind = env_http_bind()?.unwrap_or_else(|| "127.0.0.1:8080".parse().unwrap());
    let mut strategies_dir: Option<PathBuf> = None;
    let mut allow_save = env_truthy("METTEN_HTTP_ALLOW_SAVE");
    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].to_str() {
            Some("--bind") => {
                let raw = args
                    .get(idx + 1)
                    .and_then(|v| v.to_str())
                    .ok_or("--bind requires a socket address (e.g. 127.0.0.1:8080)")?;
                bind = raw
                    .parse::<SocketAddr>()
                    .map_err(|e| format!("invalid --bind address '{raw}': {e}"))?;
                idx += 2;
            }
            Some("--strategies") => {
                let raw = args
                    .get(idx + 1)
                    .ok_or("--strategies requires a directory path")?;
                strategies_dir = Some(PathBuf::from(raw));
                idx += 2;
            }
            Some("--allow-save") => {
                allow_save = true;
                idx += 1;
            }
            Some(other) => {
                return Err(format!(
                    "unknown dashboard flag '{other}'; usage: metten dashboard [--bind <addr>] [--strategies <dir>] [--allow-save]"
                ));
            }
            None => return Err("invalid non-UTF8 argument".into()),
        }
    }
    if strategies_dir.is_none() {
        let default_strats = Path::new("/strategies");
        if default_strats.is_dir() {
            strategies_dir = Some(default_strats.to_path_buf());
        } else if Path::new("/examples").is_dir() {
            strategies_dir = Some(PathBuf::from("/examples"));
        } else if Path::new("examples").is_dir() {
            strategies_dir = Some(PathBuf::from("examples"));
        }
    }
    let workspace = workspace_dir();
    let state = http::DashboardState::new(workspace, strategies_dir, allow_save);
    let server = http::HttpServerHandle::start(bind, state)?;
    eprintln!(
        "Metten standby dashboard listening on http://{} (send SIGINT/SIGTERM to stop)",
        server.local_addr()
    );
    while !SHUTDOWN_SIGNAL.load(Ordering::SeqCst) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    server.shutdown();
    Ok(())
}

fn replay_command(
    strategy_or_dir: PathBuf,
    settings: PathBuf,
    recording: PathBuf,
) -> Result<(), String> {
    let report = replay::replay_path(&strategy_or_dir, &settings, &recording)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).unwrap_or_default()
    );
    let all_errored =
        !report.strategies.is_empty() && report.strategies.iter().all(|s| s.error.is_some());
    if all_errored {
        Err("all replayed strategies failed".into())
    } else {
        Ok(())
    }
}

/// `metten replay` with a row for each market: on the screen, or only in the new file `to`.
fn replay_markets_command(
    strategy_or_dir: &OsString,
    settings: &OsString,
    recording: &OsString,
    to: Option<&OsString>,
) -> Result<(), String> {
    let to = to.map(|to| NewFile::create(Path::new(to))).transpose()?;
    let replay = || {
        replay::replay_markets(
            Path::new(strategy_or_dir),
            Path::new(settings),
            Path::new(recording),
        )
    };
    let report = if to.is_some() {
        without_stderr(replay)?
    } else {
        replay()?
    };
    let to_file = to.is_some();
    match to {
        Some(file) => file.finish(&report)?,
        None => println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        ),
    }
    let errors: Vec<_> = (report.report.strategies.iter())
        .filter_map(|s| Some(format!("{}: {}", s.strategy_file, s.error.as_ref()?)))
        .collect();
    if !errors.is_empty() {
        return Err(format!("strategy failed: {}", errors.join("; ")));
    }
    if to_file {
        println!("done");
    }
    Ok(())
}

/// Runs `work` with this process's stderr discarded: a replay notes there which markets it did not
/// enter and when a feed was lost.
fn without_stderr<T>(
    work: impl FnOnce() -> Result<T, String> + std::panic::UnwindSafe,
) -> Result<T, String> {
    let cannot = |e: std::io::Error| format!("cannot silence the replay: {e}");
    let null = (std::fs::OpenOptions::new().write(true).open("/dev/null")).map_err(cannot)?;
    let stderr = std::io::stderr().as_fd().try_clone_to_owned();
    let stderr = stderr.map_err(cannot)?;
    // SAFETY: each descriptor is open for the whole call.
    if unsafe { libc::dup2(null.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
        return Err(cannot(std::io::Error::last_os_error()));
    }
    // A panic's message is discarded too, so name it here.
    let done = std::panic::catch_unwind(work);
    // SAFETY: as above.
    unsafe { libc::dup2(stderr.as_raw_fd(), libc::STDERR_FILENO) };
    done.unwrap_or_else(|_| {
        Err("the replay crashed; run it without --markets-file to see why".into())
    })
}

/// A file that gets its name only once it is complete, and never in place of another.
struct NewFile {
    path: PathBuf,
    partial: PathBuf,
    file: std::fs::File,
}
impl NewFile {
    /// Before the work, so that a bad name does not cost it.
    fn create(path: &Path) -> Result<Self, String> {
        if path.symlink_metadata().is_ok() {
            return Err(format!("{} already exists", path.display()));
        }
        let name = (path.file_name()).ok_or_else(|| format!("{} names no file", path.display()))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "system clock unavailable".to_string())?;
        let mut partial = name.to_owned();
        partial.push(format!(
            ".{}-{}.partial",
            std::process::id(),
            now.as_nanos()
        ));
        let partial = path.with_file_name(partial);
        let file = std::fs::File::create_new(&partial)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(Self {
            path: path.to_owned(),
            partial,
            file,
        })
    }
    fn finish(self, report: &replay::MarketsReport) -> Result<(), String> {
        let mut out = std::io::BufWriter::new(&self.file);
        serde_json::to_writer_pretty(&mut out, report)
            .map_err(std::io::Error::from)
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush())
            .and_then(|()| self.file.sync_all())
            // Unlike a rename, a link fails if the name was taken meanwhile.
            .and_then(|()| std::fs::hard_link(&self.partial, &self.path))
            .map_err(|e| format!("cannot write {}: {e}", self.path.display()))
    }
}
impl Drop for NewFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.partial);
    }
}

/// The number of backups to keep: `--keep`, else METTEN_BACKUP_KEEP, else the default. A bad value
/// is an error, because a guess here deletes backups.
fn backup_keep(args: &[OsString]) -> Result<usize, String> {
    let (name, raw) = match args {
        [] => match std::env::var("METTEN_BACKUP_KEEP") {
            Ok(raw) if !raw.trim().is_empty() => ("METTEN_BACKUP_KEEP", raw),
            _ => return Ok(backup::DEFAULT_KEEP),
        },
        [flag, raw] if flag == "--keep" => ("--keep", raw.to_string_lossy().into_owned()),
        _ => return Err("usage: metten backup [--keep <N>]".into()),
    };
    raw.trim()
        .parse()
        .ok()
        .filter(|keep| *keep > 0)
        .ok_or_else(|| format!("invalid {name} '{raw}': expected a whole number of 1 or more"))
}

fn print_json(value: &serde_json::Value) {
    println!(
        "{}",
        serde_json::to_string_pretty(value).unwrap_or_default()
    );
}

fn export_command(args: &[OsString]) -> Result<(), String> {
    let strategy = match args {
        [] => None,
        [flag, slug] if flag == "--strategy" => {
            Some(slug.to_str().ok_or("--strategy is not UTF-8")?)
        }
        _ => return Err("usage: metten export [--strategy <slug>]".into()),
    };
    let secrets = FileEnvStore::from_env().secret_texts();
    backup::export(&workspace_dir(), strategy, &secrets).map(|v| print_json(&v))
}

fn self_check_command() -> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "metten-self-check-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "system clock unavailable".to_string())?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create check workspace: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot secure check workspace: {e}"))?;
    }
    let result = paper::run_controlled_check(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    match result {
        Ok(value) => {
            println!("{value}");
            Ok(())
        }
        Err(failure) => Err(format!("controlled paper check failed: {}", failure.code)),
    }
}

fn main() {
    if let Some(code) = paper::check_entry() {
        std::process::exit(code);
    }

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let result = match args.first().and_then(|s| s.to_str()) {
        None | Some("-h" | "--help" | "help") => {
            print!("{}", usage());
            Ok(())
        }
        Some("-V" | "--version" | "version") => {
            println!("metten {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("paper-run" | "--paper-run") => {
            let (record, pos) = split_record_flag(&args[1..]);
            match pos.as_slice() {
                [strategy, settings] => {
                    paper_run_command(strategy.clone(), settings.clone(), record)
                }
                _ => Err("usage: metten paper-run [--record] <strategy.json> <settings.json>".into()),
            }
        }
        Some("arena") => match parse_arena_flags(&args[1..]) {
            Ok((record, dashboard_bind, pos)) => match pos.as_slice() {
                [strategies_dir, settings] => arena_command(
                    strategies_dir.clone(),
                    settings.clone(),
                    record,
                    dashboard_bind,
                ),
                _ => Err(
                    "usage: metten arena [--record] [--dashboard <addr>] <strategies-dir> <settings.json>"
                        .into(),
                ),
            },
            Err(e) => Err(e),
        },
        Some("dashboard") => dashboard_command(&args[1..]),
        Some("replay") => match args.as_slice() {
            [_, flag, strategy_or_dir, settings, recording] if flag == "--markets" => {
                replay_markets_command(strategy_or_dir, settings, recording, None)
            }
            [_, flag, to, strategy_or_dir, settings, recording] if flag == "--markets-file" => {
                replay_markets_command(strategy_or_dir, settings, recording, Some(to))
            }
            [_, strategy_or_dir, settings, recording] => replay_command(
                PathBuf::from(strategy_or_dir),
                PathBuf::from(settings),
                PathBuf::from(recording),
            ),
            _ => Err(
                "usage: metten replay [--markets|--markets-file <new-file>] <strategy.json|strategies-dir> <settings.json> <recording.jsonl.gz|dir>"
                    .into(),
            ),
        },
        Some("validate") => match args.as_slice() {
            [_, strategy] => validate_command(Path::new(strategy)),
            _ => Err("usage: metten validate <strategy.json>".into()),
        },
        Some("storage") => match args.as_slice() {
            [_] => backup::storage(&workspace_dir()).map(|v| print_json(&v)),
            _ => Err("usage: metten storage".into()),
        },
        Some("export") => export_command(&args[1..]),
        Some("backup") => backup_keep(&args[1..])
            .and_then(|keep| backup::backup(&workspace_dir(), keep))
            .map(|v| print_json(&v)),
        Some("restore") => match args.as_slice() {
            [_, dir] => backup::restore(&workspace_dir(), Path::new(dir)).map(|v| print_json(&v)),
            _ => Err("usage: metten restore <backup-dir>".into()),
        },
        Some("check") => match args.as_slice() {
            [_] => self_check_command(),
            _ => Err("usage: metten check".into()),
        },
        Some(other) => Err(format!("unknown command '{other}'\n\n{}", usage())),
    };

    if let Err(error) = result {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    /// A signal leaves the stop file at once, so a kill right after it does not undo the stop.
    #[test]
    fn a_signal_leaves_the_stop_file() {
        let dir = std::env::temp_dir().join(format!("metten-signal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        super::install_bot_signal_handlers(&dir);
        assert!(!dir.join(super::paper::STOP_FILE).exists());
        // SAFETY: the handler installed above takes it.
        unsafe { libc::raise(libc::SIGTERM) };
        assert!(dir.join(super::paper::STOP_FILE).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
