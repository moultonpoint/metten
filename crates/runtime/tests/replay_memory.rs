//! A replay reads its recording as it goes, so a longer tape must not need more memory.

use metten_runtime::replay::replay_path;
use serde_json::Value;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        unsafe { System.dealloc(ptr, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The bundled sample, then its last read again every 100 ms.
fn tape(path: &Path, extra: i64) {
    let sample = include_str!("../../../examples/btc15m-reversal-sample.jsonl");
    let mut text = sample.trim_end().to_owned();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    for n in 1..=extra {
        let mut read = last.clone();
        let later = |at: &mut Value| {
            if let Some(utc) = at.as_i64() {
                *at = (utc + n * 100).into();
            }
        };
        later(&mut read["read_utc"]);
        later(&mut read["now_utc"]);
        (read["heard_utc"].as_array_mut().unwrap().iter_mut()).for_each(later);
        for confirmed in read["confirmations"].as_array_mut().unwrap() {
            later(&mut confirmed[0]);
        }
        text.push('\n');
        text.push_str(&read.to_string());
    }
    fs::write(path, text).unwrap();
}

#[test]
fn a_longer_recording_does_not_need_more_memory() {
    let dir = tempfile::tempdir().unwrap();
    let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
    let peak = |extra| {
        let recording = dir.path().join("tape.jsonl");
        tape(&recording, extra);
        let before = LIVE.load(Relaxed);
        PEAK.store(before, Relaxed);
        let report = replay_path(
            &examples.join("reversal-2tick.json"),
            &examples.join("paper-settings.example.json"),
            &recording,
        )
        .unwrap();
        assert_eq!(report.recording.frames_loaded, 85 + extra as usize);
        assert_eq!(report.strategies[0].error, None);
        assert_eq!(report.strategies[0].frames_replayed, 85 + extra as usize);
        PEAK.load(Relaxed) - before
    };
    let (short, long) = (peak(500), peak(5_000));
    assert!(
        long < short + 1_000_000,
        "{short} bytes for a short tape, {long} for one ten times as long"
    );
}
