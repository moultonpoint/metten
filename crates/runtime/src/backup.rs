//! Workspace backup, restore, storage inspection and history export for the container CLI.
//!
//! The engine owns what a database means; this module owns which files make up a workspace and
//! the order they are copied, checked and swapped in.

use crate::{arena::WorkspaceLock, ledger, replay};
use metten_engine::{DatabaseSummary, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

/// Backups kept when the caller names no other number.
pub const DEFAULT_KEEP: usize = 5;
/// Present while a restore is swapping files in: until a restore finishes, databases may be
/// missing, and starting would silently create empty ones.
pub(crate) const RESTORE_INCOMPLETE: &str = "restore-incomplete";

const MANIFEST_FORMAT: u64 = 1;
const MANIFEST: &str = "manifest.json";
const BACKUPS: &str = "backups";
/// Databases a restore replaced, kept for the operator. Never pruned.
const REPLACED: &str = "replaced";
const STAGING: &str = ".restore-staging";
const DATABASE: &str = "session.sqlite";
const AUXILIARY: [&str; 3] = ["-wal", "-shm", "-journal"];
/// Free space a copy must leave, so it cannot stop a live run's own writes.
const SPACE_RESERVE: u64 = 64 * 1024 * 1024;
const REDACTED: &str = "[redacted]";

/// Counts and hashes only: no strategy text, settings or host paths.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    format: u64,
    created_utc_ms: u64,
    databases: Vec<BackedUp>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackedUp {
    /// Relative to the workspace, and to the backup folder.
    path: String,
    /// The arena strategy, or none for a single-strategy workspace.
    strategy: Option<String>,
    bytes: u64,
    sha256: String,
    contents: DatabaseSummary,
}

fn at(path: &Path, what: &str) -> impl Fn(io::Error) -> String {
    let path = path.display().to_string();
    let what = what.to_owned();
    move |e| format!("cannot {what} {path}: {e}")
}

/// The arena strategy a workspace-relative database path belongs to.
fn slug(path: &str) -> Option<&str> {
    path.strip_prefix("arena/")?.strip_suffix("/session.sqlite")
}

/// Accepts only the paths `databases` produces, so a manifest cannot name a file elsewhere.
fn is_database_path(path: &str) -> bool {
    path == DATABASE
        || slug(path)
            .is_some_and(|s| !matches!(s, "" | "." | "..") && !s.contains(['/', '\\', '\0']))
}

/// Every database of a workspace, as sorted relative paths. An unreadable folder is an error: a
/// backup must not silently leave a strategy out.
fn databases(workspace: &Path) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    if workspace.join(DATABASE).is_file() {
        found.push(DATABASE.to_owned());
    }
    let arena = workspace.join("arena");
    let entries = match fs::read_dir(&arena) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(at(&arena, "read")(e)),
    };
    for entry in entries {
        let entry = entry.map_err(at(&arena, "read"))?;
        if entry.path().join(DATABASE).is_file() {
            let name = entry.file_name();
            let name = name
                .to_str()
                .ok_or_else(|| format!("arena folder {} is not UTF-8", name.display()))?;
            found.push(format!("arena/{name}/{DATABASE}"));
        }
    }
    found.sort();
    Ok(found)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn file_bytes(path: &Path) -> Result<u64, String> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(at(path, "inspect")(e)),
    }
}

/// Bytes in regular files below `path`. Files that vanish meanwhile count as gone.
fn tree_bytes(path: &Path) -> Result<u64, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(at(path, "inspect")(e)),
    };
    if !meta.is_dir() {
        return Ok(if meta.is_file() { meta.len() } else { 0 });
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(at(path, "read")(e)),
    };
    let mut total = 0;
    for entry in entries {
        total += tree_bytes(&entry.map_err(at(path, "read"))?.path())?;
    }
    Ok(total)
}

/// Bytes an unprivileged process may still write on the volume holding `path`.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // Field widths differ between Linux and macOS.
fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `path` is NUL-terminated, and `stat` is read only after statvfs filled it.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    (stat.f_bavail as u64).checked_mul(stat.f_frsize as u64)
}
#[cfg(not(unix))]
fn free_bytes(_: &Path) -> Option<u64> {
    None
}

fn ensure_space(dir: &Path, bytes: u64) -> Result<(), String> {
    match free_bytes(dir) {
        Some(free) if free < bytes.saturating_add(SPACE_RESERVE) => Err(format!(
            "not enough free space: {bytes} bytes plus a {SPACE_RESERVE} byte reserve needed, {free} free"
        )),
        _ => Ok(()),
    }
}

/// Makes renames and new entries in `dir` durable.
pub(crate) fn sync_dir(dir: &Path) -> Result<(), String> {
    File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(at(dir, "sync"))
}

pub(crate) fn write_synced(path: &Path, bytes: &[u8]) -> Result<(), String> {
    File::create(path)
        .and_then(|mut f| f.write_all(bytes).and_then(|()| f.sync_all()))
        .map_err(at(path, "write"))
}

/// Hashes `from`, also copying it to `to` when given.
fn hash_file(from: &Path, to: Option<&Path>) -> Result<(u64, String), String> {
    let mut source = File::open(from).map_err(at(from, "read"))?;
    let mut target = to
        .map(|to| File::create(to).map_err(at(to, "write")))
        .transpose()?;
    let mut hash = Sha256::new();
    let mut total = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let n = source.read(&mut buffer).map_err(at(from, "read"))?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        total += n as u64;
        if let Some(target) = &mut target {
            target.write_all(&buffer[..n]).map_err(at(from, "copy"))?;
        }
    }
    let hex = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok((total, hex))
}

/// One backup or restore at a time, so neither removes files the other is using.
fn lock_backups(root: &Path) -> Result<File, String> {
    fs::create_dir_all(root).map_err(at(root, "create"))?;
    let path = root.join(".lock");
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(at(&path, "open"))?;
    file.try_lock()
        .map_err(|_| "another backup or restore is using this workspace".to_string())?;
    Ok(file)
}

/// `<prefix>-<utc_ms>-<seq>`, not used in `root` yet.
fn unused_name(root: &Path, prefix: &str, now: u64) -> String {
    (0u64..)
        .map(|seq| format!("{prefix}-{now}-{seq}"))
        .find(|name| !root.join(name).exists())
        .expect("an unused name")
}

/// The (time, sequence) of a complete or partial backup's folder name.
fn backup_order(name: &str) -> Option<(u64, u64)> {
    let (ms, seq) = name.strip_prefix("backup-")?.split_once('-')?;
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse().ok())
            .flatten()
    };
    Some((number(ms)?, number(seq)?))
}

/// Folders directly in `root`, by name; links and unreadable names are never ours.
fn folders(root: &Path) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(root).map_err(at(root, "read"))? {
        let entry = entry.map_err(at(root, "read"))?;
        if entry.file_type().map_err(at(root, "read"))?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    Ok(names)
}

/// Copies every database of a workspace, running or not, into a new folder under
/// `<workspace>/backups`, then removes the oldest complete backups beyond `keep`.
pub fn backup(workspace: &Path, keep: usize) -> Result<Value, String> {
    if keep == 0 {
        return Err("a backup must keep at least 1".into());
    }
    let paths = databases(workspace)?;
    if paths.is_empty() {
        return Err(format!("no database found in {}", workspace.display()));
    }
    let root = workspace.join(BACKUPS);
    let _lock = lock_backups(&root)?;
    for name in folders(&root)? {
        // Left by a backup that never finished; the lock proves it is not running.
        if name
            .strip_suffix(".partial")
            .and_then(backup_order)
            .is_some()
        {
            let partial = root.join(name);
            fs::remove_dir_all(&partial).map_err(at(&partial, "remove"))?;
        }
    }
    let mut needed = 0;
    for path in &paths {
        let db = workspace.join(path);
        needed += file_bytes(&db)? + file_bytes(&with_suffix(&db, "-wal"))?;
    }
    ensure_space(&root, needed)?;
    let now = replay::unix_now_ms();
    let name = unused_name(&root, "backup", now);
    let partial = root.join(format!("{name}.partial"));
    let written = write_backup(workspace, &partial, &paths, now).and_then(|manifest| {
        let done = root.join(&name);
        fs::rename(&partial, &done).map_err(at(&done, "finish"))?;
        sync_dir(&root)?;
        Ok(manifest)
    });
    if written.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    let manifest = written?;
    // The backup is complete, so a failed cleanup is reported without failing it.
    let (pruned, prune_error) = match prune(&root, &name, keep) {
        Ok(pruned) => (pruned, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    Ok(json!({
        "backup": format!("{BACKUPS}/{name}"),
        "manifest": manifest,
        "pruned": pruned,
        "prune_error": prune_error,
    }))
}

fn write_backup(
    workspace: &Path,
    dir: &Path,
    paths: &[String],
    now: u64,
) -> Result<Manifest, String> {
    let mut databases = Vec::with_capacity(paths.len());
    for path in paths {
        let copy = dir.join(path);
        let parent = copy.parent().unwrap_or(dir);
        fs::create_dir_all(parent).map_err(at(parent, "create"))?;
        let failed = |e| format!("cannot back up {path}: {e}");
        Engine::backup_database(workspace.join(path), &copy).map_err(failed)?;
        let contents = Engine::inspect_readonly_summary(&copy).map_err(failed)?;
        let (bytes, sha256) = hash_file(&copy, None)?;
        sync_dir(parent)?;
        databases.push(BackedUp {
            path: path.clone(),
            strategy: slug(path).map(str::to_owned),
            bytes,
            sha256,
            contents,
        });
    }
    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        created_utc_ms: now,
        databases,
    };
    let text = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    write_synced(&dir.join(MANIFEST), &text)?;
    for sub in [dir.join("arena"), dir.to_path_buf()] {
        if sub.is_dir() {
            sync_dir(&sub)?;
        }
    }
    Ok(manifest)
}

/// Removes the oldest complete backups so at most `keep` remain, always including `newest`, even
/// if the clock moved back since the others.
fn prune(root: &Path, newest: &str, keep: usize) -> Result<Vec<String>, String> {
    let mut others: Vec<_> = folders(root)?
        .into_iter()
        .filter(|name| name != newest && root.join(name).join(MANIFEST).is_file())
        .filter_map(|name| Some((backup_order(&name)?, name)))
        .collect();
    others.sort();
    let excess = (others.len() + 1).saturating_sub(keep);
    let mut pruned = Vec::new();
    for (_, name) in others.into_iter().take(excess) {
        let dir = root.join(&name);
        fs::remove_dir_all(&dir).map_err(at(&dir, "remove"))?;
        pruned.push(name);
    }
    Ok(pruned)
}

/// Reads and fully checks a backup without changing anything.
fn verified_manifest(dir: &Path) -> Result<Manifest, String> {
    let path = dir.join(MANIFEST);
    let bytes = fs::read(&path).map_err(at(&path, "read"))?;
    let invalid = |e: serde_json::Error| format!("backup refused: invalid manifest: {e}");
    let value: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    if value["format"].as_u64() != Some(MANIFEST_FORMAT) {
        return Err(format!(
            "backup refused: manifest format {} is not supported (expected {MANIFEST_FORMAT})",
            value["format"]
        ));
    }
    let manifest: Manifest = serde_json::from_value(value).map_err(invalid)?;
    if manifest.databases.is_empty() {
        return Err("backup refused: it holds no database".into());
    }
    for (i, db) in manifest.databases.iter().enumerate() {
        let refused = |why: String| format!("backup refused: {}: {why}", db.path);
        if !is_database_path(&db.path) || manifest.databases[..i].iter().any(|d| d.path == db.path)
        {
            return Err(refused("unexpected or repeated path".into()));
        }
        let file = dir.join(&db.path);
        if !fs::symlink_metadata(&file).is_ok_and(|m| m.is_file()) {
            return Err(refused("file is missing".into()));
        }
        if hash_file(&file, None)? != (db.bytes, db.sha256.clone()) {
            return Err(refused(
                "contents do not match the recorded checksum".into(),
            ));
        }
        if Engine::inspect_readonly_summary(&file).map_err(refused)? != db.contents {
            return Err(refused("contents do not match the manifest".into()));
        }
    }
    Ok(manifest)
}

/// Replaces a stopped workspace's databases with a backup's. Everything is checked and prepared
/// in private copies first; the replaced files are kept under `<workspace>/replaced`. Restored
/// runs are stopped, unresolved purchases still block, and live starts are refused.
pub fn restore(workspace: &Path, backup: &Path) -> Result<Value, String> {
    let manifest = verified_manifest(backup)?;
    let _workspace = WorkspaceLock::acquire_for_restore(workspace)?;
    let _backups = lock_backups(&workspace.join(BACKUPS))?;
    let staging = workspace.join(STAGING);
    let clear = || match fs::remove_dir_all(&staging) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(at(&staging, "remove")(e)),
        _ => Ok(()),
    };
    clear()?;
    let result = stage(&staging, backup, &manifest)
        .and_then(|restored| Ok((swap_in(workspace, &staging, &manifest)?, restored)));
    let cleared = clear();
    let (replaced, restored) = result?;
    cleared?;
    // Newer strategies the backup never knew keep their own complete records.
    let mut untouched = databases(workspace)?;
    untouched.retain(|path| manifest.databases.iter().all(|db| &db.path != path));
    Ok(json!({
        "restored": restored,
        "created_utc_ms": manifest.created_utc_ms,
        "replaced": replaced,
        "untouched": untouched,
        "live_blocked_by_restore": true,
    }))
}

/// Copies the backup, checking the copied bytes, and has the engine upgrade and fence each copy.
fn stage(staging: &Path, backup: &Path, manifest: &Manifest) -> Result<Vec<Value>, String> {
    fs::create_dir_all(staging).map_err(at(staging, "create"))?;
    ensure_space(staging, manifest.databases.iter().map(|db| db.bytes).sum())?;
    let mut restored = Vec::new();
    for db in &manifest.databases {
        let copy = staging.join(&db.path);
        let parent = copy.parent().unwrap_or(staging);
        fs::create_dir_all(parent).map_err(at(parent, "create"))?;
        if hash_file(&backup.join(&db.path), Some(&copy))? != (db.bytes, db.sha256.clone()) {
            return Err(format!(
                "backup refused: {}: it changed while read",
                db.path
            ));
        }
        let refused = |e| format!("backup refused: {}: {e}", db.path);
        Engine::prepare_restored(&copy).map_err(refused)?;
        let contents = Engine::inspect_readonly_summary(&copy).map_err(refused)?;
        File::open(&copy)
            .and_then(|f| f.sync_all())
            .map_err(at(&copy, "sync"))?;
        restored.push(json!({"path": db.path, "contents": contents}));
    }
    Ok(restored)
}

/// Moves current databases aside and staged ones in. A failure moves everything back; a crash
/// leaves the marker that keeps the workspace closed until a restore completes.
fn swap_in(
    workspace: &Path,
    staging: &Path,
    manifest: &Manifest,
) -> Result<Option<String>, String> {
    let mut locks = Vec::new();
    for db in &manifest.databases {
        let target = workspace.join(&db.path);
        let parent = target.parent().unwrap_or(workspace);
        fs::create_dir_all(parent).map_err(at(parent, "create"))?;
        locks.push(Engine::lock_workspace(&target)?);
    }
    let marker = workspace.join(RESTORE_INCOMPLETE);
    let interrupted_before = marker.exists();
    write_synced(&marker, b"")?;
    sync_dir(workspace)?;
    let aside_root = workspace.join(REPLACED);
    let name = unused_name(&aside_root, "replaced", replay::unix_now_ms());
    let aside = aside_root.join(&name);
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut replaced = false;
    let mut swap = || -> Result<(), String> {
        let mut step = |from: PathBuf, to: PathBuf| {
            fs::rename(&from, &to).map_err(at(&from, "move"))?;
            moved.push((from, to));
            Ok::<_, String>(())
        };
        for db in &manifest.databases {
            let target = workspace.join(&db.path);
            let kept = aside.join(&db.path);
            // The old log must be gone before the new database arrives, or SQLite would apply it.
            for suffix in ["", AUXILIARY[0], AUXILIARY[1], AUXILIARY[2]] {
                let from = with_suffix(&target, suffix);
                if from.exists() {
                    let parent = kept.parent().unwrap_or(&aside);
                    fs::create_dir_all(parent).map_err(at(parent, "create"))?;
                    step(from, with_suffix(&kept, suffix))?;
                    sync_dir(parent)?;
                    replaced = true;
                }
            }
            step(staging.join(&db.path), target.clone())?;
            sync_dir(target.parent().unwrap_or(workspace))?;
        }
        if replaced {
            for dir in [&aside, &aside_root, &workspace.to_path_buf()] {
                sync_dir(dir)?;
            }
        }
        Ok(())
    };
    let swapped = swap();
    if let Err(error) = swapped {
        let undone = moved
            .iter()
            .rev()
            .all(|(from, to)| fs::rename(to, from).is_ok());
        if undone && !interrupted_before {
            let _ = fs::remove_file(&marker);
            return Err(format!("restore failed, workspace unchanged: {error}"));
        }
        return Err(format!(
            "restore failed part way: {error}; the workspace stays closed until a restore completes, and replaced files are in {}",
            aside.display()
        ));
    }
    fs::remove_file(&marker).map_err(at(&marker, "remove"))?;
    sync_dir(workspace)?;
    Ok(replaced.then(|| format!("{REPLACED}/{name}")))
}

/// Sizes of a workspace's databases with their auxiliary files, recordings and backups, and the
/// space left on its volume (null where the platform cannot say).
pub fn storage(workspace: &Path) -> Result<Value, String> {
    if !workspace.is_dir() {
        return Err(format!("no workspace at {}", workspace.display()));
    }
    let mut rows = Vec::new();
    let (mut database_bytes, mut auxiliary_bytes) = (0, 0);
    for path in databases(workspace)? {
        let db = workspace.join(&path);
        let bytes = file_bytes(&db)?;
        let [wal, shm, journal] = AUXILIARY.map(|suffix| file_bytes(&with_suffix(&db, suffix)));
        let (wal, shm, journal) = (wal?, shm?, journal?);
        database_bytes += bytes;
        auxiliary_bytes += wal + shm + journal;
        rows.push(json!({
            "path": path,
            "strategy": slug(&path),
            "database_bytes": bytes,
            "wal_bytes": wal,
            "shm_bytes": shm,
            "journal_bytes": journal,
        }));
    }
    Ok(json!({
        "databases": rows,
        "database_bytes": database_bytes,
        "auxiliary_bytes": auxiliary_bytes,
        "recordings_bytes": tree_bytes(&replay::RecorderConfig::for_workspace(workspace).dir)?,
        "backups_bytes": tree_bytes(&workspace.join(BACKUPS))?,
        "replaced_bytes": tree_bytes(&workspace.join(REPLACED))?,
        "workspace_bytes": tree_bytes(workspace)?,
        "free_volume_bytes": free_bytes(workspace),
    }))
}

/// The complete strategy, run, market and accounting history of a workspace, or of one arena
/// strategy, read without locking or changing it. Any of `secrets` found in recorded text (a
/// strategy name, say) is redacted, as is any text holding a private key.
pub fn export(
    workspace: &Path,
    strategy: Option<&str>,
    secrets: &[String],
) -> Result<Value, String> {
    let mut paths = databases(workspace)?;
    if let Some(wanted) = strategy {
        paths.retain(|path| slug(path) == Some(wanted));
    }
    if paths.is_empty() {
        return Err(match strategy {
            Some(wanted) => format!("no recorded strategy '{wanted}' in {}", workspace.display()),
            None => format!("no database found in {}", workspace.display()),
        });
    }
    let mut databases = Vec::with_capacity(paths.len());
    for path in &paths {
        let history = Engine::inspect_readonly_workspace(workspace.join(path))
            .map_err(|e| format!("cannot export {path}: {e}"))?;
        let runs: Vec<_> = history
            .runs
            .iter()
            .map(|(run, markets)| {
                json!({
                    "run": run,
                    "accounting": ledger::score_markets(Some(run), markets),
                    "markets": markets,
                })
            })
            .collect();
        databases.push(json!({
            "strategy": slug(path),
            "summary": history.summary,
            "strategies": history.strategies,
            "runs": runs,
        }));
    }
    let mut export = json!({"format": 1, "kind": "metten_history", "databases": databases});
    redact(&mut export, secrets);
    Ok(export)
}

fn redact(value: &mut Value, secrets: &[String]) {
    match value {
        Value::String(text) if text.contains("PRIVATE KEY") => *text = REDACTED.into(),
        Value::String(text) => {
            // A short value would match ordinary text such as amounts; real key IDs are UUIDs.
            for secret in secrets.iter().filter(|s| s.len() >= 8) {
                if text.contains(secret.as_str()) {
                    *text = text.replace(secret.as_str(), REDACTED);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact(item, secrets)),
        Value::Object(fields) => fields.values_mut().for_each(|item| redact(item, secrets)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Saved manifests hold this exact text; another spelling would refuse every older backup.
    #[test]
    fn checksums_are_64_lowercase_hex_digits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("abc");
        fs::write(&file, "abc").unwrap();
        let (bytes, sha256) = hash_file(&file, None).unwrap();
        assert_eq!(bytes, 3);
        assert_eq!(
            sha256,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
