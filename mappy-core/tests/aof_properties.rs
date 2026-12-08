//! Property tests for AOF replay and compaction.
//!
//! The invariants:
//!
//! - Compaction preserves the replayed state: `replay(compact(x))` equals
//!   `replay(x)` for every key, including keys that were set and then deleted
//!   and lines that hold several concatenated records.
//! - A malformed line never aborts either side: replay applies the intact
//!   prefix and skips the rest of that line, and compaction uses the same
//!   parser, so it keeps the same prefix. Later lines still load.
//! - Arbitrary bytes never panic the replay parser.
//!
//! `proptest` was already a dev-dependency; no new dependency is added.

use mappy_core::storage::aof::AOFStorage;
use mappy_core::{AofCompactionReport, CompactOptions, Storage, StorageConfig, compact_aof};
use proptest::prelude::*;
use std::collections::BTreeMap;
use std::path::Path;
use tempfile::TempDir;

/// Cases per property. Kept at the fuzz note's acceptance threshold; the
/// recorded runtime lives in the note's progress section.
const CASES: u32 = 10_000;

/// Replay an AOF exactly like the daemon does at startup: `AOFStorage::new`
/// loads the log into its cache. `Err` means the log could not be loaded at
/// all (for example invalid UTF-8); a malformed line is not an error.
fn replay(path: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let data_dir = path
        .parent()
        .expect("AOF path has a parent")
        .to_string_lossy()
        .to_string();
    let storage = AOFStorage::new(StorageConfig {
        data_dir,
        // The background sync task is not under test; keep its timer dormant.
        sync_interval: 3600,
        ..Default::default()
    })
    .map_err(|error| error.to_string())?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime");
    runtime.block_on(async {
        let mut state = BTreeMap::new();
        for key in storage.keys().await.map_err(|error| error.to_string())? {
            if let Some(value) = storage.get(&key).await.map_err(|error| error.to_string())? {
                state.insert(key, value);
            }
        }
        Ok(state)
    })
}

/// Compact the AOF in place, without the backup hard link.
fn compact(path: &Path) -> Result<AofCompactionReport, String> {
    compact_aof(
        path,
        CompactOptions {
            skip_backup: true,
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())
}

/// One AOF record.
#[derive(Debug, Clone)]
enum Op {
    Set { key: String, value: Vec<u8> },
    Delete { key: String },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        ("[a-d]", prop::collection::vec(any::<u8>(), 0..8))
            .prop_map(|(key, value)| Op::Set { key, value }),
        "[a-d]".prop_map(|key| Op::Delete { key }),
    ]
}

/// The wire form of one record, exactly as the daemon writes it.
fn render(op: &Op) -> String {
    match op {
        Op::Set { key, value } => {
            serde_json::json!({ "Set": { "key": key, "value": value } }).to_string()
        }
        Op::Delete { key } => serde_json::json!({ "Delete": { "key": key } }).to_string(),
    }
}

/// Fold valid records into the state a replay must produce.
fn apply(state: &mut BTreeMap<String, Vec<u8>>, op: &Op) {
    match op {
        Op::Set { key, value } => {
            state.insert(key.clone(), value.clone());
        }
        Op::Delete { key } => {
            state.remove(key);
        }
    }
}

/// A line shape that a real AOF can contain: one record, several concatenated
/// records, a record with a broken tail, a truncated record, pure garbage, a
/// bare `null`, or an empty line.
fn mixed_line() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => op_strategy().prop_map(|op| render(&op)),
        3 => (op_strategy(), op_strategy())
            .prop_map(|(first, second)| format!("{}{}", render(&first), render(&second))),
        2 => (op_strategy(), "[^\n]{0,10}")
            .prop_map(|(op, tail)| format!("{}{}", render(&op), tail)),
        2 => (op_strategy(), 0usize..24).prop_map(|(op, cut)| {
            render(&op).chars().take(cut).collect()
        }),
        1 => "[^\n]{0,16}",
        1 => Just("null".to_string()),
        1 => Just(String::new()),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// Valid record sequences round-trip through compaction: the replayed
    /// state is the model, before and after.
    #[test]
    fn valid_sequences_survive_compaction(
        ops in prop::collection::vec(op_strategy(), 0..24),
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mappy.aof");
        let mut body = String::new();
        let mut model = BTreeMap::new();
        for op in &ops {
            body.push_str(&render(op));
            body.push('\n');
            apply(&mut model, op);
        }
        std::fs::write(&path, &body).unwrap();

        let replayed = replay(&path).unwrap();
        prop_assert_eq!(&replayed, &model, "replay disagrees with the model");

        compact(&path).expect("compaction of valid records failed");
        let compacted = replay(&path).unwrap();
        prop_assert_eq!(&compacted, &model, "replay(compact(x)) drifted from the model");
    }

    /// Every key replay keeps is still there, with the same value, after
    /// compaction. Lines may hold concatenated records, broken tails,
    /// truncated records or garbage.
    #[test]
    fn compaction_preserves_the_replayed_state(
        lines in prop::collection::vec(mixed_line(), 0..12),
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mappy.aof");
        let body = lines.join("\n") + "\n";
        std::fs::write(&path, &body).unwrap();

        let before = replay(&path).expect("a UTF-8 AOF always replays");
        let report =
            compact(&path).expect("compaction must not abort on lines replay accepts");
        let after = replay(&path).unwrap();

        // The report must describe what was actually written: one record per
        // live key and no bytes beyond the new file.
        prop_assert_eq!(report.records_written, before.len() as u64);
        prop_assert_eq!(report.keys_retained, before.len() as u64);
        prop_assert_eq!(
            report.output_bytes,
            std::fs::metadata(&path).unwrap().len()
        );

        for (key, value) in &before {
            prop_assert_eq!(
                after.get(key),
                Some(value),
                "compaction silently dropped live key {:?}",
                key
            );
        }
        prop_assert_eq!(after, before, "compaction changed the replayed state");
    }

    /// The malformed-line policy is explicit: replay applies the intact prefix
    /// of a bad line and skips the rest; compaction does the same and never
    /// abandons the file. Later lines still load on both sides.
    #[test]
    fn malformed_lines_are_skipped_with_the_same_prefix_policy(
        first in op_strategy(),
        tail in "[^\n]{1,16}",
        second in op_strategy(),
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mappy.aof");
        let body = format!(
            "{}{}\nnot json\nnull\n\n{}\n{{\"Set\":{{\"key\":\"truncated\",\"value\":[1",
            render(&first),
            tail,
            render(&second),
        );
        std::fs::write(&path, &body).unwrap();

        let mut expected = BTreeMap::new();
        apply(&mut expected, &first);
        apply(&mut expected, &second);

        let before = replay(&path).unwrap();
        prop_assert_eq!(
            &before,
            &expected,
            "replay must keep the intact prefix and continue past bad lines"
        );

        compact(&path).expect("compaction must not abort on a malformed line");
        let after = replay(&path).unwrap();
        prop_assert_eq!(
            after,
            before,
            "compaction and replay disagree about a malformed line"
        );
    }

    /// Arbitrary bytes never panic replay, and whenever replay accepts them
    /// compaction must accept them too and preserve the replayed state.
    #[test]
    fn arbitrary_bytes_never_panic_replay(
        bytes in prop::collection::vec(any::<u8>(), 0..256),
    ) {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("mappy.aof");
        std::fs::write(&path, &bytes).unwrap();

        if let Ok(before) = replay(&path) {
            compact(&path)
                .expect("compaction must accept every AOF that replay accepts");
            let after = replay(&path).unwrap();
            prop_assert_eq!(after, before, "compaction changed the replayed state");
        }
    }
}
