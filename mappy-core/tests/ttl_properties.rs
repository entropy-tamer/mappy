//! Property tests for TTL timestamp arithmetic (W4).
//!
//! Everything is modeled against plain integers: a key expires exactly when
//! `now >= expiry`, an expiry never wraps into the past, and the remaining TTL
//! never flips sign just because a timestamp crossed `i64::MAX`. No property
//! sleeps or waits on wall-clock progress.

use mappy_core::ttl::{TTLConfig, TTLEntry, TTLManager};
use proptest::prelude::*;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Cases per property, matching the fuzz note's acceptance threshold.
const CASES: u32 = 10_000;

/// Timestamps worth trying explicitly: the epoch, the `u64`/`i64` boundaries,
/// leap-day and non-leap-century values, plus the whole range.
fn timestamp() -> impl Strategy<Value = u64> {
    prop_oneof![
        Just(0u64),
        Just(1),
        Just(951_782_400),   // 2000-02-29, a leap day in a leap century
        Just(1_709_164_800), // 2024-02-29
        Just(4_102_444_800), // 2100-01-01, not a leap year
        Just(i64::MAX as u64 - 1),
        Just(i64::MAX as u64),
        Just(i64::MAX as u64 + 1),
        Just(u64::MAX - 1),
        Just(u64::MAX),
        any::<u64>(),
    ]
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Run an async body on a fresh current-thread runtime.
fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("current-thread runtime")
        .block_on(future)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// Expiry is exactly the integer sum, saturated at `u64::MAX`, so it can
    /// never land before `now` or before the TTL itself.
    #[test]
    fn expiry_matches_the_saturating_integer_model(now in timestamp(), ttl in timestamp()) {
        let expiry = TTLEntry::expiry_from(now, ttl);
        let exact = u128::from(now) + u128::from(ttl);
        let expected = u64::try_from(exact.min(u128::from(u64::MAX))).unwrap();

        prop_assert_eq!(expiry, expected, "expiry_from({}, {})", now, ttl);
        prop_assert!(expiry >= now, "expiry {} wrapped before now {}", expiry, now);
        prop_assert!(expiry >= ttl, "expiry {} wrapped before ttl {}", expiry, ttl);
        prop_assert_eq!(TTLEntry::expired_at(expiry, now), now >= expiry);
    }

    /// A key is expired exactly when the clock reaches its expiry, on both
    /// sides of every boundary.
    #[test]
    fn expired_exactly_when_now_reaches_expiry(expires_at in timestamp(), now in timestamp()) {
        prop_assert_eq!(TTLEntry::expired_at(expires_at, now), now >= expires_at);
        prop_assert!(TTLEntry::expired_at(expires_at, expires_at), "expiry is not expired at itself");
        if expires_at > 0 {
            prop_assert!(
                !TTLEntry::expired_at(expires_at, expires_at - 1),
                "expired one second early"
            );
        }
        if expires_at < u64::MAX {
            prop_assert!(
                TTLEntry::expired_at(expires_at, expires_at + 1),
                "not expired one second late"
            );
        }
    }

    /// Remaining TTL is the exact signed difference where it fits in `i64`,
    /// clamped at both ends otherwise; its sign always matches the difference.
    #[test]
    fn remaining_matches_the_clamped_signed_model(expires_at in timestamp(), now in timestamp()) {
        let remaining = TTLEntry::remaining_at(expires_at, now);
        let exact = i128::from(expires_at) - i128::from(now);
        let expected = exact.clamp(i128::from(i64::MIN), i128::from(i64::MAX));

        prop_assert_eq!(i128::from(remaining), expected);
        prop_assert_eq!(remaining.is_negative(), exact.is_negative());
        prop_assert_eq!(remaining == 0, exact == 0);
        prop_assert_eq!(remaining > 0, exact > 0);
    }

    /// An entry with an arbitrary expiry timestamp agrees with the clock:
    /// expired exactly when now has reached it, and the remaining TTL only
    /// changes sign when the exact difference does.
    #[test]
    fn entry_timestamps_agree_with_the_clock(expires_at in timestamp()) {
        let before = now_secs();
        let entry = TTLEntry {
            key: "key".to_string(),
            expires_at,
            db_id: 0,
        };
        let expired = entry.is_expired();
        let remaining = entry.remaining_ttl();
        let after = now_secs();

        if expires_at > after {
            prop_assert!(!expired, "expiry {} is in the future at {}", expires_at, after);
            prop_assert!(
                remaining > 0,
                "expiry {} is in the future but remaining TTL is {}",
                expires_at,
                remaining
            );
        }
        if expires_at <= before {
            prop_assert!(expired, "expiry {} is in the past at {}", expires_at, before);
            prop_assert!(
                remaining <= 0,
                "expiry {} is in the past but remaining TTL is {}",
                expires_at,
                remaining
            );
        }
    }

    /// Creating an entry with any TTL, including `u64::MAX`, never panics,
    /// never puts the expiry in the past, and never gives a negative remaining
    /// TTL beyond the seconds that actually elapsed.
    #[test]
    fn new_entry_never_expires_in_the_past(ttl in timestamp()) {
        let before = now_secs();
        let entry = TTLEntry::new("key".to_string(), 0, ttl);
        let remaining = entry.remaining_ttl();
        let after = now_secs();
        let elapsed = after - before;

        prop_assert!(
            entry.expires_at >= before,
            "expiry {} is before now {}",
            entry.expires_at,
            before
        );
        prop_assert!(
            entry.expires_at >= ttl,
            "expiry {} is before the TTL {}",
            entry.expires_at,
            ttl
        );
        // The internal clock read is between `before` and `after`.
        prop_assert!(entry.expires_at >= TTLEntry::expiry_from(before, ttl));
        prop_assert!(entry.expires_at <= TTLEntry::expiry_from(after, ttl));
        prop_assert!(
            remaining >= -i64::try_from(elapsed).unwrap_or(i64::MAX),
            "remaining TTL {} went negative by more than the {}s that elapsed",
            remaining,
            elapsed
        );
    }

    /// Cleanup removes a zero-TTL key and keeps a long-TTL one, whatever the
    /// long TTL is; the live key's reported TTL stays positive.
    #[test]
    fn cleanup_removes_only_expired_keys(ttl in 3600u64..=u64::MAX) {
        let result: Result<(), TestCaseError> = block_on(async {
            let manager = Arc::new(TTLManager::new(TTLConfig::default()));
            Arc::clone(&manager)
                .set_ttl("expired".to_string(), 0, 0)
                .await
                .unwrap();
            Arc::clone(&manager)
                .set_ttl("live".to_string(), 0, ttl)
                .await
                .unwrap();

            let stats = Arc::clone(&manager).get_stats().await.unwrap();
            prop_assert_eq!(stats.total_keys_with_ttl, 2);
            prop_assert_eq!(stats.expired_keys, 1);

            let live_ttl = Arc::clone(&manager)
                .get_ttl("live".to_string())
                .await
                .unwrap();
            prop_assert!(
                live_ttl.is_some_and(|seconds| seconds > 0),
                "live key with ttl {} reports {:?}",
                ttl,
                live_ttl
            );

            let expired = Arc::clone(&manager).get_expired_keys().await.unwrap();
            prop_assert_eq!(expired.len(), 1);
            prop_assert_eq!(expired[0].key.as_str(), "expired");
            prop_assert!(
                Arc::clone(&manager)
                    .get_ttl("expired".to_string())
                    .await
                    .unwrap()
                    .is_none()
            );
            prop_assert!(
                Arc::clone(&manager)
                    .get_ttl("live".to_string())
                    .await
                    .unwrap()
                    .is_some()
            );
            Ok(())
        });
        result?;
    }
}
