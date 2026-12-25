//! Portable Linux/container CLI entrypoint for Metten.

use metten_engine::ValidatedStrategy;
use metten_runtime::{
    ContainerSession, SourceFeed, arena, paper, provider_credential::FileEnvStore,
    providers::Environment,
};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

static SHUTDOWN_SIGNAL: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_termination_signal(_sig: libc::c_int) {
    SHUTDOWN_SIGNAL.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    // SAFETY: `handle_termination_signal` only performs an async-signal-safe atomic store.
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

fn usage() -> &'static str {
    "Metten container runtime\n\
\n\
Usage:\n\
  metten paper-run <strategy.json> <settings.json>\n\
  metten --paper-run <strategy.json> <settings.json>\n\
  metten arena <strategies-dir> <settings.json>\n\
  metten validate <strategy.json>\n\
  metten check\n\
  metten --paper-check <empty-workspace-dir>\n\
  metten --version\n\
\n\
Environment:\n\
  METTEN_WORKSPACE              SQLite workspace directory (default: /data if present, else ./data)\n\
  METTEN_ENVIRONMENT            Kalshi environment: production (default) or demo\n\
  KALSHI_KEY_ID                 Kalshi API key ID\n\
  KALSHI_PRIVATE_KEY_PATH       Path to Kalshi PEM private key (default: /run/secrets/kalshi.pem)\n"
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
                .map(|r| format!("{:?}.{}.{}", r.source, r.instrument, r.field))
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

fn paper_run_command(strategy: PathBuf, settings: PathBuf) -> Result<(), String> {
    install_signal_handlers();
    let workspace = workspace_dir();
    let env = environment()?;
    let session = ContainerSession::open(&workspace, env, FileEnvStore::from_env())?;
    let engine_result = Ok(session.engine().clone());
    let files = [strategy, settings];
    let run_result = paper::paper_run_with_stop(
        &workspace,
        &engine_result,
        &files,
        &SHUTDOWN_SIGNAL,
        &mut |source| session.connect_source(source),
        &|| session.access_refused_reason(),
        &mut |request| session.paper_request(request),
    );
    let shutdown_result = session.shutdown();
    match (run_result, shutdown_result) {
        (Ok(report), Ok(())) => {
            println!("{report}");
            Ok(())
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

fn arena_command(strategies_dir: PathBuf, settings: PathBuf) -> Result<(), String> {
    install_signal_handlers();
    let workspace = workspace_dir();
    let env = environment()?;
    let feed = SourceFeed::open(env, FileEnvStore::from_env())?;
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
        &feed,
        stop,
        None,
        None,
    );
    bridge_done.store(true, Ordering::SeqCst);
    let _ = signal_bridge.join();
    let shutdown_result = feed.shutdown();
    match (arena_result, shutdown_result) {
        (Ok(scorecard), Ok(())) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&scorecard).unwrap_or_default()
            );
            Ok(())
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
        Some("paper-run" | "--paper-run") => match args.as_slice() {
            [_, strategy, settings] => {
                paper_run_command(PathBuf::from(strategy), PathBuf::from(settings))
            }
            _ => Err("usage: metten paper-run <strategy.json> <settings.json>".into()),
        },
        Some("arena") => match args.as_slice() {
            [_, strategies_dir, settings] => {
                arena_command(PathBuf::from(strategies_dir), PathBuf::from(settings))
            }
            _ => Err("usage: metten arena <strategies-dir> <settings.json>".into()),
        },
        Some("validate") => match args.as_slice() {
            [_, strategy] => validate_command(Path::new(strategy)),
            _ => Err("usage: metten validate <strategy.json>".into()),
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
