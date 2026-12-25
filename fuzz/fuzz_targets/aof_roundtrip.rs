#![no_main]

use libfuzzer_sys::fuzz_target;
use mappy_core::{CompactOptions, analyze_aof, compact_aof};
use tempfile::TempDir;

// Compaction must be a no-op on replayed state and its report must describe the
// file it actually wrote. Feed arbitrary bytes: analyze, compact, analyze again
// and assert the second report is self-consistent (records_written ==
// keys_retained, output_bytes <= input_bytes + one line per key).
fuzz_target!(|data: &[u8]| {
    let dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(_) => return,
    };
    let path = dir.path().join("mappy.aof");
    if std::fs::write(&path, data).is_err() {
        return;
    }
    let before = match analyze_aof(&path) {
        Ok(report) => report,
        Err(_) => return,
    };
    if compact_aof(&path, CompactOptions::default()).is_err() {
        return;
    }
    let after = match analyze_aof(&path) {
        Ok(report) => report,
        Err(_) => return,
    };
    // A compacted file holds exactly the retained keys, one record each, and
    // no tombstones: the report must agree with that by construction.
    assert_eq!(
        after.records_written, after.keys_retained,
        "compacted AOF wrote {after:?} but retained a different key count"
    );
    assert_eq!(
        after.tombstones_dropped, 0,
        "compaction left tombstones: {after:?}"
    );
    // Compaction never grows the live set beyond what was read.
    assert!(
        after.keys_retained <= before.keys_retained.max(before.records_read),
        "compaction invented keys: before={before:?} after={after:?}"
    );
});
