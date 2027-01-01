//! Makes chosen saves of a workspace fail inside SQLite, for tests of the engine and the runtime.
//! A forced "disk I/O error" is not a real disk fault: it says nothing about what a disk leaves
//! behind, only what Metten does when SQLite refuses a save.
use rusqlite::{Connection, ffi};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, Once};

/// Saves still to fail, by workspace file.
static LEFT: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);
fn left() -> MutexGuard<'static, Option<HashMap<String, usize>>> {
    LEFT.lock().unwrap_or_else(|e| e.into_inner())
}

unsafe extern "C" fn fault(
    context: *mut ffi::sqlite3_context,
    _: c_int,
    values: *mut *mut ffi::sqlite3_value,
) {
    // A test that holds the write lock for a moment must not depend on how fast the machine is, so
    // a connection that has changed a run's state once waits long for the lock from then on.
    unsafe { ffi::sqlite3_busy_timeout(ffi::sqlite3_context_db_handle(context), 30_000) };
    let key = unsafe { CStr::from_ptr(ffi::sqlite3_value_text(*values).cast()) };
    let mut left = left();
    let n = left
        .get_or_insert_default()
        .entry(key.to_string_lossy().into_owned())
        .or_default();
    if *n > 0 {
        *n = n.saturating_sub(usize::from(*n != usize::MAX));
        unsafe { ffi::sqlite3_result_error_code(context, ffi::SQLITE_IOERR) };
    }
}
unsafe extern "C" fn extend(
    db: *mut ffi::sqlite3,
    _: *mut *mut c_char,
    _: *const ffi::sqlite3_api_routines,
) -> c_int {
    unsafe {
        ffi::sqlite3_create_function_v2(
            db,
            c"fault".as_ptr(),
            1,
            ffi::SQLITE_UTF8 | ffi::SQLITE_INNOCUOUS,
            std::ptr::null_mut(),
            Some(fault),
            None,
            None,
            None,
        )
    }
}

/// The saves of one workspace that change a run's state: an input's completion, a stop, a pause
/// or a reopening. Opening a workspace needs the function its trigger calls, so call
/// `Faults::ready` before the engine opens it.
pub struct Faults(PathBuf);
#[allow(dead_code)] // Each test file uses what it needs.
impl Faults {
    pub fn ready() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            unsafe { rusqlite::auto_extension::register_auto_extension(extend) }.unwrap()
        });
    }
    pub fn on(path: &Path) -> Self {
        let this = Self(path.to_owned());
        Connection::open(path)
            .unwrap()
            .execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS fault BEFORE UPDATE OF control_state ON paper_runs
                 BEGIN SELECT fault('{}'); END",
                path.display()
            ))
            .unwrap();
        this
    }
    /// The next `saves` fail; `usize::MAX` for every one, until this is called again.
    pub fn fail(&self, saves: usize) {
        left()
            .get_or_insert_default()
            .insert(self.0.display().to_string(), saves);
    }
    /// Runs `save` while another connection holds the write lock, as a reader repairing the log's
    /// index does, and lets go of it only once `save` has begun.
    pub fn locked<T>(&self, save: impl FnOnce() -> T) -> T {
        let lock = Connection::open(&self.0).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(50));
                lock.execute_batch("ROLLBACK").unwrap();
            });
            save()
        })
    }
}
