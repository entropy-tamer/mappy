#![no_main]

use libfuzzer_sys::fuzz_target;
use mappy_core::analyze_aof;
use tempfile::TempDir;

// The daemon's startup replay is a line loop over the AOF; analyze_aof runs the
// same parser (apply_entries) plus compacted_line and serde_json on every kept
// line. Arbitrary bytes must never panic it -- a malformed line is skipped, a
// non-UTF-8 line is an error the caller handles, never a crash.
fuzz_target!(|data: &[u8]| {
    let dir = match TempDir::new() {
        Ok(dir) => dir,
        Err(_) => return,
    };
    let path = dir.path().join("mappy.aof");
    if std::fs::write(&path, data).is_err() {
        return;
    }
    let _ = analyze_aof(&path);
});
