//! Backup, restore, export and storage inspection through the public runtime, against real
//! engine workspaces driven by the engine's own controlled paper fixture.
use metten_engine::paper::*;
use metten_engine::strategy::Decimal;
use metten_engine::{Engine, StrategyRequest, StrategyResponse};
use metten_engine::{sources as src, strategy as rules};
use metten_runtime::{arena::WorkspaceLock, backup};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

fn price(s: &str) -> Decimal {
    Decimal::parse(s).unwrap()
}
#[path = "../../engine/tests/support/paper.rs"]
#[allow(dead_code)]
mod fixture;
use fixture::{Driver, saved, scenario};

const LEARNING: &str = include_str!("../../../examples/learning.json");

/// An exchange that never answers, so a sent order stays unconfirmed.
struct Silent;
impl Venue for Silent {
    fn submit(&mut self, _: &Order) -> Option<Fill> {
        None
    }
    fn lookup(&mut self, _: &str) -> Option<(Order, Fill)> {
        None
    }
}

fn arena_db(workspace: &Path, slug: &str) -> PathBuf {
    let dir = workspace.join("arena").join(slug);
    fs::create_dir_all(&dir).unwrap();
    dir.join("session.sqlite")
}
/// Buys 10 at 25 and settles for $107.3687, on an observed run so the version qualifies.
fn settled_run(engine: &Engine) {
    let mut start = scenario(saved(engine));
    start.scenario_revision = OBSERVED_REVISION.into();
    let mut driver = Driver::from_start(engine, start);
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    let result = scenario(1).settlement_manifest.remove(0);
    driver.input(901000, Payload::Settlement(result));
    assert_eq!(driver.summary.cash, "10736870000");
}
/// Sends an order whose reply never arrives, and leaves the run open.
fn unconfirmed_run(engine: &Engine) -> i64 {
    let mut driver = Driver::start(engine);
    driver.prepare();
    driver.input(61000, Payload::Book(driver.book(10_000_000)));
    assert_eq!(driver.summary.reserved, "263130000");
    assert_eq!(driver.summary.control_state, "active");
    driver.context.run_id
}
fn save(engine: &Engine, name: &str) {
    let text = LEARNING.replace(
        serde_json::from_str::<Value>(LEARNING).unwrap()["name"]
            .as_str()
            .unwrap(),
        name,
    );
    let reply = engine
        .strategies(StrategyRequest::Save {
            json: text.clone(),
            reviewed_json: text,
        })
        .unwrap();
    assert!(matches!(reply, StrategyResponse::Saved { .. }), "{reply:?}");
}
fn backup_dir(workspace: &Path, report: &Value) -> PathBuf {
    workspace.join(report["backup"].as_str().unwrap())
}
/// Every file below `root` with its bytes.
fn tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(tree(&path));
        } else {
            files.insert(path.clone(), fs::read(&path).unwrap());
        }
    }
    files
}
fn backup_names(workspace: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(workspace.join("backups"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n != ".lock")
        .collect();
    names.sort();
    names
}

#[test]
fn export_of_a_running_workspace_is_exact_read_only_and_secret_free() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(arena_db(dir.path(), "buyer")).unwrap();
    settled_run(&engine);
    let secrets = [
        "a1b2c3d4-key-id".to_owned(),
        "/run/secrets/kalshi.pem".to_owned(),
    ];
    save(&engine, "id a1b2c3d4-key-id at /run/secrets/kalshi.pem");
    save(&engine, "-----BEGIN PRIVATE KEY----- MC4CAQAw");
    let _other = Engine::open(arena_db(dir.path(), "other")).unwrap();
    let events = engine.snapshot().history.len();

    let export = backup::export(dir.path(), Some("buyer"), &secrets).unwrap();
    let text = export.to_string();
    for secret in ["a1b2c3d4", "kalshi.pem", "PRIVATE KEY", "MC4CAQAw"] {
        assert!(!text.contains(secret));
    }
    assert!(!text.contains(dir.path().to_str().unwrap()));
    let databases = export["databases"].as_array().unwrap();
    assert_eq!(databases.len(), 1);
    let db = &databases[0];
    assert_eq!(db["strategy"], "buyer");
    assert_eq!(db["strategies"][0]["version"]["json"], LEARNING);
    assert_eq!(
        db["strategies"][0]["qualification"]["settled_net"],
        "736870000"
    );
    assert_eq!(db["strategies"].as_array().unwrap().len(), 3);
    let run = &db["runs"][0];
    assert_eq!(run["run"]["cash"], "10736870000");
    assert_eq!(run["accounting"]["settled_net_sum"], 736870000);
    assert_eq!(run["accounting"]["wins"], 1);
    assert_eq!(
        run["markets"],
        json!(engine.paper_history(Some(1), None).unwrap().markets)
            .as_array()
            .unwrap()
            .iter()
            .rev()
            .cloned()
            .collect::<Value>()
    );
    assert_eq!(db["summary"]["unconfirmed_purchases"], 0);

    assert_eq!(
        backup::export(dir.path(), None, &secrets).unwrap()["databases"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(backup::export(dir.path(), Some("missing"), &secrets).is_err());
    assert_eq!(engine.snapshot().history.len(), events);

    let report = backup::backup(dir.path(), 5).unwrap();
    let manifest = backup_dir(dir.path(), &report).join("manifest.json");
    let manifest = fs::read_to_string(manifest).unwrap();
    for secret in ["a1b2c3d4", "kalshi.pem", "PRIVATE KEY"] {
        assert!(!manifest.contains(secret));
    }
}

#[test]
fn backups_taken_while_the_workspace_is_writing_are_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(arena_db(dir.path(), "buyer")).unwrap();
    settled_run(&engine);
    let done = AtomicBool::new(false);
    let mut counts = Vec::new();
    let mut last = PathBuf::new();
    let written = std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            let mut written = 0i64;
            while !done.load(Ordering::SeqCst) {
                saved(&engine);
                written += 1;
            }
            written
        });
        for _ in 0..8 {
            let report = backup::backup(dir.path(), 5).unwrap();
            last = backup_dir(dir.path(), &report);
            let contents = &report["manifest"]["databases"][0]["contents"];
            assert_eq!(contents["markets"], 2);
            counts.push(contents["strategy_versions"].as_i64().unwrap());
        }
        done.store(true, Ordering::SeqCst);
        writer.join().unwrap()
    });
    assert!(counts.is_sorted(), "{counts:?}");
    assert!(
        counts.first() < counts.last(),
        "no write landed between backups: {counts:?}"
    );
    assert!(*counts.last().unwrap() <= written + 1);
    // Each copy is one complete file, and the last one restores elsewhere with sound accounts.
    assert_eq!(tree(&last).len(), 2);
    let other = tempfile::tempdir().unwrap();
    backup::restore(other.path(), &last).unwrap();
    let restored = Engine::open(arena_db(other.path(), "buyer")).unwrap();
    assert_eq!(restored.paper_summary(1).unwrap().cash, "10736870000");
}

#[test]
fn restore_keeps_records_and_obligations_and_never_resumes() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let single = Engine::open(workspace.join("session.sqlite")).unwrap();
    settled_run(&single);
    let db = arena_db(workspace, "uncertain");
    let silent = |path: &Path| Engine::open_with_venue(path, |_| Box::new(Silent)).unwrap();
    let engine = silent(&db);
    let run = unconfirmed_run(&engine);
    // Taken mid-run: the copy still says `active`.
    let report = backup::backup(workspace, 5).unwrap();
    let from = backup_dir(workspace, &report);
    let before = backup::export(&from, None, &[]).unwrap();
    assert_eq!(
        before["databases"][0]["runs"][0]["run"]["control_state"],
        "active"
    );

    // A running workspace refuses, whether held by the arena or by one open database.
    let held = WorkspaceLock::acquire(workspace).unwrap();
    assert!(backup::restore(workspace, &from).is_err());
    drop(held);
    assert!(backup::restore(workspace, &from).is_err());
    assert!(!workspace.join("replaced").exists());
    assert!(!workspace.join(".restore-staging").exists());
    WorkspaceLock::acquire(workspace).unwrap();

    save(&engine, "Saved after the backup");
    drop((engine, single));
    drop(Engine::open(arena_db(workspace, "newer")).unwrap());
    // The arena's saved pause belongs to the workspace: a restore must not lift it.
    std::fs::write(workspace.join("arena-paused"), "").unwrap();
    let outcome = backup::restore(workspace, &from).unwrap();
    assert!(workspace.join("arena-paused").exists());
    assert_eq!(outcome["untouched"], json!(["arena/newer/session.sqlite"]));
    let after = backup::export(workspace, None, &[]).unwrap();
    let find = |export: &Value, slug: Value| -> Value {
        let all = export["databases"].as_array().unwrap();
        all.iter().find(|d| d["strategy"] == slug).unwrap().clone()
    };
    for slug in [Value::Null, json!("uncertain")] {
        let (old, new) = (find(&before, slug.clone()), find(&after, slug));
        assert_eq!(old["strategies"], new["strategies"]);
        assert_eq!(old["runs"][0]["markets"], new["runs"][0]["markets"]);
        assert_eq!(new["summary"]["live_blocked_by_restore"], true);
        for field in [
            "start_uuid",
            "strategy_version_id",
            "quantity",
            "minimum_price",
            "maximum_price",
            "starting_balance",
            "cash",
            "reserved",
            "daily_risk",
        ] {
            assert_eq!(
                old["runs"][0]["run"][field], new["runs"][0]["run"][field],
                "{field}"
            );
        }
    }
    let single = find(&after, Value::Null);
    assert_eq!(single["runs"][0]["run"]["control_state"], "stopped");
    assert_eq!(
        single["strategies"][0]["qualification"]["settled_net"],
        "736870000"
    );
    let uncertain = find(&after, json!("uncertain"));
    assert_eq!(uncertain["runs"][0]["run"]["control_state"], "unresolved");
    assert_eq!(uncertain["summary"]["unconfirmed_purchases"], 1);

    // Opening it resumes nothing, and the unconfirmed purchase refuses every new run.
    let engine = silent(&db);
    let latest = engine.paper_latest().unwrap().unwrap();
    assert_eq!(latest.control_state, "unresolved");
    assert_eq!(latest.reserved, "263130000");
    assert!(engine.paper_context(run).is_err());
    assert!(engine.paper_control(run, Control::Resume).is_err());
    let mut next = scenario(1);
    next.start_uuid.replace_range(35.., "2");
    assert_eq!(engine.paper_start(next).unwrap_err().code, "run_active");

    // The replaced database, with what was saved after the backup, is still there and readable.
    let replaced = workspace.join(outcome["replaced"].as_str().unwrap());
    let replaced = backup::export(&replaced, Some("uncertain"), &[]).unwrap();
    assert_eq!(replaced["databases"][0]["summary"]["strategy_versions"], 2);
}

/// Changes the backed-up database's bytes and, when `resign`, records them in the manifest.
fn edit_database(from: &Path, resign: bool, change: impl Fn(&mut Vec<u8>)) {
    let file = from.join("session.sqlite");
    let mut bytes = fs::read(&file).unwrap();
    change(&mut bytes);
    fs::write(&file, &bytes).unwrap();
    if resign {
        edit_manifest(from, |m| {
            let hash = Sha256::digest(&bytes);
            m["databases"][0]["sha256"] =
                json!(hash.iter().map(|b| format!("{b:02x}")).collect::<String>());
        });
    }
}
fn edit_manifest(from: &Path, change: impl Fn(&mut Value)) {
    let file = from.join("manifest.json");
    let mut manifest = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    change(&mut manifest);
    fs::write(&file, manifest.to_string()).unwrap();
}
/// SQLite stores `user_version` big-endian at byte 60.
fn set_schema(bytes: &mut [u8], version: u32) {
    bytes[60..64].copy_from_slice(&version.to_be_bytes());
}

#[test]
fn unusable_backups_are_refused_without_touching_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    settled_run(&Engine::open(workspace.join("session.sqlite")).unwrap());
    type Case = (&'static str, fn(&Path));
    let cases: [Case; 8] = [
        ("checksum", |b| {
            edit_database(b, false, |bytes| *bytes.last_mut().unwrap() ^= 1)
        }),
        ("schema 11 is not supported", |b| {
            edit_database(b, true, |bytes| set_schema(bytes, 11));
            edit_manifest(b, |m| {
                m["databases"][0]["contents"]["schema_version"] = json!(11)
            });
        }),
        // A schema whose upgrade cannot apply: these tables already have schema 9's columns.
        ("migration failed", |b| {
            edit_database(b, true, |bytes| set_schema(bytes, 7));
            edit_manifest(b, |m| {
                m["databases"][0]["contents"]["schema_version"] = json!(7)
            });
        }),
        ("manifest format 2", |b| {
            edit_manifest(b, |m| m["format"] = json!(2))
        }),
        ("do not match the manifest", |b| {
            edit_manifest(b, |m| m["databases"][0]["contents"]["runs"] = json!(5))
        }),
        ("unexpected or repeated path", |b| {
            edit_manifest(b, |m| {
                m["databases"][0]["path"] = json!("arena/../session.sqlite")
            })
        }),
        ("file is missing", |b| {
            fs::remove_file(b.join("session.sqlite")).unwrap()
        }),
        ("cannot read", |b| {
            fs::remove_file(b.join("manifest.json")).unwrap()
        }),
    ];
    for (why, damage) in cases {
        let report = backup::backup(&workspace, 1).unwrap();
        let from = dir.path().join("damaged");
        let _ = fs::remove_dir_all(&from);
        fs::rename(backup_dir(&workspace, &report), &from).unwrap();
        damage(&from);
        let before = tree(&workspace);
        let error = backup::restore(&workspace, &from).unwrap_err();
        assert!(error.contains(why), "{why}: {error}");
        let mut after = tree(&workspace);
        after.retain(|path, bytes| before.contains_key(path) || !bytes.is_empty());
        assert_eq!(after, before, "{why}");
    }
}

#[test]
fn a_failed_swap_is_undone_and_an_interrupted_one_keeps_the_workspace_closed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    for slug in ["a", "b"] {
        drop(Engine::open(arena_db(workspace, slug)).unwrap());
    }
    let report = backup::backup(workspace, 5).unwrap();
    let from = backup_dir(workspace, &report);
    for slug in ["a", "b"] {
        save(
            &Engine::open(arena_db(workspace, slug)).unwrap(),
            "Saved after the backup",
        );
    }
    let versions = || -> Vec<Value> {
        let export = backup::export(workspace, None, &[]).unwrap();
        let all = export["databases"].as_array().unwrap().clone();
        all.iter()
            .map(|d| d["summary"]["strategy_versions"].clone())
            .collect()
    };
    // `a` swaps, then `b` cannot be moved out of its read-only folder.
    let folder = workspace.join("arena/b");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    let error = backup::restore(workspace, &from).unwrap_err();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(error.contains("workspace unchanged"), "{error}");
    assert_eq!(versions(), [1, 1]);
    drop(WorkspaceLock::acquire(workspace).unwrap());

    // A crash part way leaves a database missing: starting must not create an empty one.
    fs::write(workspace.join("restore-incomplete"), "").unwrap();
    fs::remove_file(workspace.join("arena/a/session.sqlite")).unwrap();
    assert!(
        WorkspaceLock::acquire(workspace)
            .err()
            .unwrap()
            .contains("did not finish")
    );
    backup::restore(workspace, &from).unwrap();
    drop(WorkspaceLock::acquire(workspace).unwrap());
    assert_eq!(versions(), [0, 0]);
}

#[test]
fn rotation_removes_only_the_oldest_complete_backups() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    assert!(backup::backup(workspace, 5).is_err(), "nothing to back up");
    drop(Engine::open(workspace.join("session.sqlite")).unwrap());
    assert!(backup::backup(workspace, 0).is_err());
    let made: Vec<String> = (0..4)
        .map(|_| {
            let report = backup::backup(workspace, 3).unwrap();
            assert!(report["prune_error"].is_null());
            report["backup"].as_str().unwrap()["backups/".len()..].to_owned()
        })
        .collect();
    let mut kept = made[1..].to_vec();
    kept.sort();
    assert_eq!(backup_names(workspace), kept);

    // Another tool's folder and an unfinished copy are not backups; a stale partial is ours.
    let root = workspace.join("backups");
    for other in ["backup-notes", "backup-1-0", "backup-2-0.partial"] {
        fs::create_dir(root.join(other)).unwrap();
    }
    // The clock moved back since this one was made: the new backup must still survive.
    fs::rename(root.join(&made[3]), root.join("backup-99999999999999-0")).unwrap();
    let report = backup::backup(workspace, 1).unwrap();
    let newest = report["backup"].as_str().unwrap()["backups/".len()..].to_owned();
    let mut expected = vec!["backup-1-0".to_owned(), newest, "backup-notes".to_owned()];
    expected.sort();
    assert_eq!(backup_names(workspace), expected);
}

#[test]
fn storage_counts_databases_auxiliary_files_and_free_space() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path();
    let db = arena_db(workspace, "buyer");
    let engine = Engine::open(&db).unwrap();
    settled_run(&engine);
    fs::write(db.with_file_name("session.sqlite-journal"), [0; 7]).unwrap();
    fs::create_dir(workspace.join("recordings")).unwrap();
    fs::write(workspace.join("recordings/frames-1-0.jsonl"), [0; 11]).unwrap();
    backup::backup(workspace, 5).unwrap();

    let report = backup::storage(workspace).unwrap();
    let row = &report["databases"][0];
    let size = |suffix: &str| {
        let mut path = db.as_os_str().to_owned();
        path.push(suffix);
        fs::metadata(path).unwrap().len()
    };
    assert_eq!(row["strategy"], "buyer");
    assert_eq!(row["database_bytes"], size(""));
    assert_eq!(row["wal_bytes"], size("-wal"));
    assert_eq!(row["shm_bytes"], size("-shm"));
    assert_eq!(row["journal_bytes"], 7);
    assert!(size("-wal") > 0 && size("-shm") > 0);
    assert_eq!(
        report["auxiliary_bytes"],
        size("-wal") + size("-shm") + size("-journal")
    );
    assert_eq!(report["recordings_bytes"], 11);
    let total: usize = tree(workspace).values().map(Vec::len).sum();
    assert_eq!(report["workspace_bytes"], total);
    assert!(report["backups_bytes"].as_u64().unwrap() > 0);
    assert!(report["free_volume_bytes"].as_u64().unwrap() > 0);
    assert!(backup::storage(&workspace.join("missing")).is_err());
}
