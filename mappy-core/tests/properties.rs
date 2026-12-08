//! Model-based property tests for the quotient filter, the maplet, and the
//! fingerprint/config arithmetic they depend on.
//!
//! `proptest` was already a dev-dependency; these are the first properties in
//! the workspace. Every property asserts the model's count next to the query
//! result, so a false-negative check cannot pass vacuously on an empty model.

use mappy_core::{
    MapletConfig, MapletError,
    hash::{FingerprintHasher, HashFunction},
    maplet::Maplet,
    operators::CounterOperator,
    quotient_filter::QuotientFilter,
};
use proptest::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

/// Cases per property. The fuzz note asks for 10,000; the whole file runs in
/// about four seconds in a debug build, so every property gets the full count.
const CASES: u32 = 10_000;

/// One operation against a multiset-backed structure.
#[derive(Debug, Clone)]
enum Op {
    Insert(u64),
    Remove(u64),
    Contains(u64),
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        any::<u64>().prop_map(Op::Insert),
        any::<u64>().prop_map(Op::Remove),
        any::<u64>().prop_map(Op::Contains),
    ]
}

fn hash_function() -> impl Strategy<Value = HashFunction> {
    prop_oneof![
        Just(HashFunction::AHash),
        Just(HashFunction::TwoX),
        Just(HashFunction::Fnv),
    ]
}

/// One operation against a maplet and its `HashMap` model.
#[derive(Debug, Clone)]
enum MapOp {
    Insert(String),
    Remove(String),
    Contains(String),
    Resize(usize),
}

fn map_op_strategy() -> impl Strategy<Value = MapOp> {
    prop_oneof![
        "[a-d]".prop_map(MapOp::Insert),
        "[a-d]".prop_map(MapOp::Remove),
        "[a-d]".prop_map(MapOp::Contains),
        (1usize..=64).prop_map(MapOp::Resize),
    ]
}

/// Run an async body on a fresh current-thread runtime.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
        .block_on(future)
}

/// Pairs of false-positive rates with `a <= b`, both strictly inside `(0, 1)`.
fn ordered_rates() -> impl Strategy<Value = (f64, f64)> {
    (f64::MIN_POSITIVE..0.5).prop_flat_map(|a| (Just(a), a..1.0))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// No false negative and exact multiset bookkeeping for any interleaving of
    /// inserts, removes and contains over the whole parameter boundary:
    /// capacity 1..=64, fingerprint width 1..=64, all three hash functions.
    #[test]
    fn quotient_filter_never_loses_a_multiset_member(
        capacity in 1usize..=64,
        fingerprint_bits in 1u32..=64,
        hash_fn in hash_function(),
        seed in any::<u64>(),
        ops in prop::collection::vec(op_strategy(), 0..48),
    ) {
        let mut filter = QuotientFilter::new(capacity, fingerprint_bits, hash_fn).unwrap();
        let mut model: HashMap<u64, usize> = HashMap::new();
        let mut total = 0usize;

        // Seed one member so the per-step assertions below always start from a
        // non-empty model: a vacuous pass cannot hide a false negative.
        filter.insert(seed).expect("first insert must succeed");
        model.insert(seed, 1);
        total += 1;
        prop_assert!(filter.query(seed), "first insert is not queryable");

        for op in ops {
            match op {
                Op::Insert(fp) => match filter.insert(fp) {
                    Ok(()) => {
                        *model.entry(fp).or_insert(0) += 1;
                        total += 1;
                    }
                    // The filter only refuses at capacity; the model never
                    // records an instance the filter rejected.
                    Err(MapletError::CapacityExceeded) => {}
                    Err(err) => prop_assert!(false, "insert({fp}) failed: {err:?}"),
                },
                Op::Remove(fp) => {
                    let expected = model.get(&fp).copied().unwrap_or(0);
                    let removed = filter.delete(fp).expect("delete must not fail");
                    prop_assert_eq!(
                        removed,
                        expected > 0,
                        "delete({}) disagrees with the model (count {})",
                        fp,
                        expected
                    );
                    if expected > 0 {
                        let count = model.get_mut(&fp).unwrap();
                        *count -= 1;
                        if *count == 0 {
                            model.remove(&fp);
                        }
                        total -= 1;
                    }
                }
                Op::Contains(fp) => {
                    let expected = model.get(&fp).copied().unwrap_or(0);
                    if expected > 0 {
                        prop_assert!(filter.query(fp), "false negative for {fp}");
                    }
                    prop_assert_eq!(
                        filter.count(fp),
                        expected,
                        "multiset count drifted for {}",
                        fp
                    );
                }
            }

            prop_assert_eq!(filter.len(), total, "len drifted from the model");
            for (&fp, &count) in &model {
                prop_assert!(filter.query(fp), "false negative for {fp}");
                prop_assert_eq!(
                    filter.count(fp),
                    count,
                    "multiset count drifted for {}",
                    fp
                );
            }

            let stats = filter.stats();
            prop_assert!(
                stats.load_factor.is_finite(),
                "load factor must be finite, got {}",
                stats.load_factor
            );
            prop_assert!((0.0..=1.0).contains(&stats.load_factor));
        }
    }

    /// Construction and the full public surface never panic across the same
    /// boundary space, including a drain back to empty.
    #[test]
    fn quotient_filter_boundaries_never_panic(
        capacity in 1usize..=64,
        fingerprint_bits in 1u32..=64,
        hash_fn in hash_function(),
        fingerprints in prop::collection::vec(any::<u64>(), 0..32),
    ) {
        let mut filter = QuotientFilter::new(capacity, fingerprint_bits, hash_fn).unwrap();
        let mut accepted = Vec::new();

        for fp in fingerprints {
            if filter.insert(fp).is_ok() {
                prop_assert!(filter.query(fp), "inserted {fp} is not queryable");
                accepted.push(fp);
            }
            let _ = filter.get_slot_for_fingerprint(fp);
            let _ = filter.get_actual_slot_for_fingerprint(fp);
            let stats = filter.stats();
            prop_assert!(stats.load_factor.is_finite());
        }

        // Every accepted instance must also be removable, down to empty.
        let mut remaining = accepted.len();
        for fp in accepted {
            prop_assert!(filter.delete(fp).unwrap(), "present {fp} not deletable");
            remaining -= 1;
            prop_assert_eq!(filter.len(), remaining);
        }
        prop_assert!(filter.is_empty(), "filter not empty after draining");

        filter.clear();
        prop_assert!(filter.is_empty());
        prop_assert!(filter.stats().load_factor.is_finite());
    }

    /// The maplet agrees with a `HashMap` model over the full operation set:
    /// no false negative, removal never goes below zero, resize preserves
    /// every key, and stats stay finite.
    #[test]
    fn maplet_matches_its_key_model(
        capacity in 1usize..=8,
        ops in prop::collection::vec(map_op_strategy(), 0..24),
    ) {
        let result: Result<(), TestCaseError> = block_on(async {
            let maplet =
                Arc::new(Maplet::<String, u64, CounterOperator>::new(capacity, 0.01).unwrap());
            let mut model: HashMap<String, u64> = HashMap::new();
            // Lower bound on the filter's real capacity: `resize` compares
            // against it, and an insert may grow the filter past any requested
            // size, so a rejected resize above this floor is still legitimate.
            let mut capacity_floor = capacity;

            // Seed one key so the per-step assertions start non-empty.
            let seed = "seed".to_string();
            Arc::clone(&maplet).insert(seed.clone(), 1).await.unwrap();
            model.insert(seed.clone(), 1);
            prop_assert!(Arc::clone(&maplet).contains(seed.clone()).await);

            for op in ops {
                match op {
                    MapOp::Insert(key) => {
                        Arc::clone(&maplet).insert(key.clone(), 1).await.unwrap();
                        let count = model.entry(key.clone()).or_insert(0);
                        *count = count.saturating_add(1);
                        prop_assert!(Arc::clone(&maplet).contains(key.clone()).await);
                        prop_assert!(Arc::clone(&maplet).query(key.clone()).await.is_some());
                    }
                    MapOp::Remove(key) => {
                        let expected = model.get(&key).copied().unwrap_or(0);
                        let removed = Arc::clone(&maplet)
                            .delete(key.clone(), expected)
                            .await
                            .unwrap();
                        prop_assert_eq!(
                            removed,
                            expected > 0,
                            "delete({}) disagreed",
                            key
                        );
                        if expected > 0 {
                            model.remove(&key);
                            prop_assert!(
                                Arc::clone(&maplet).query(key.clone()).await.is_none(),
                                "query({key}) still answers after removal"
                            );
                        }
                    }
                    MapOp::Contains(key) => {
                        let present = model.contains_key(&key);
                        let found = Arc::clone(&maplet).contains(key.clone()).await;
                        if present {
                            prop_assert!(found, "false negative for {key}");
                        }
                    }
                    MapOp::Resize(new_capacity) => {
                        let resized = Arc::clone(&maplet).resize(new_capacity).await;
                        if new_capacity <= capacity_floor {
                            prop_assert!(
                                resized.is_err(),
                                "resize({new_capacity}) must be rejected at capacity >= {capacity_floor}"
                            );
                        } else if resized.is_ok() {
                            capacity_floor = new_capacity;
                        }
                        // Whatever the outcome, a resize must not lose a key
                        // (an error must leave the old filter intact).
                        for key in model.keys() {
                            prop_assert!(
                                Arc::clone(&maplet).contains(key.clone()).await,
                                "resize({new_capacity}) lost {key} (result {resized:?})"
                            );
                        }
                    }
                }

                prop_assert_eq!(
                    Arc::clone(&maplet).len().await,
                    model.len(),
                    "unique-key count drifted from the model"
                );
                for key in model.keys() {
                    prop_assert!(
                        Arc::clone(&maplet).contains(key.clone()).await,
                        "false negative for {key}"
                    );
                }

                let stats = Arc::clone(&maplet).stats().await;
                prop_assert!(stats.load_factor.is_finite());
                prop_assert!(stats.avg_chain_length.is_finite());
            }

            Ok(())
        });
        result?;
    }

    /// `validate` accepts exactly the finite, in-range rates and load factors.
    #[test]
    fn validate_rejects_every_non_finite_rate(
        capacity in 1usize..=1000,
        rate in prop::num::f64::ANY,
        max_load in prop::num::f64::ANY,
    ) {
        let mut config = MapletConfig::new(capacity, rate);
        config.max_load_factor = max_load;

        let expected = rate.is_finite()
            && rate > 0.0
            && rate < 1.0
            && max_load.is_finite()
            && max_load > 0.0
            && max_load <= 1.0;
        prop_assert_eq!(
            config.validate().is_ok(),
            expected,
            "validate disagreed for rate {:?}, max_load {:?}",
            rate,
            max_load
        );
    }

    /// The fingerprint width is always a legal width, whatever the rate.
    #[test]
    fn optimal_fingerprint_size_is_bounded(rate in prop::num::f64::ANY) {
        let bits = FingerprintHasher::optimal_fingerprint_size(rate);
        prop_assert!(
            (4..=64).contains(&bits),
            "rate {rate:?} produced {bits} bits"
        );
    }

    /// A larger false-positive rate never asks for more fingerprint bits.
    #[test]
    fn optimal_fingerprint_size_is_monotone((a, b) in ordered_rates()) {
        let bits_a = FingerprintHasher::optimal_fingerprint_size(a);
        let bits_b = FingerprintHasher::optimal_fingerprint_size(b);
        prop_assert!(
            bits_a >= bits_b,
            "rate {a:?} -> {bits_a} bits but larger rate {b:?} -> {bits_b} bits"
        );
    }
}
