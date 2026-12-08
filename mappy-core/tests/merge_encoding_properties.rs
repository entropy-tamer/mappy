//! Property tests for merge operators and varint encoding (W5).
//!
//! Operators are checked against their own claims: a law is asserted only
//! when `is_associative`/`is_commutative` reports it, and a generated
//! counterexample asserts the claim is false. Varints are checked against a
//! `u128` integer model so an out-of-range encoding cannot be silently
//! truncated into a plausible value.

use mappy_core::encoding::{ExponentialEncoder, VarIntEncoder};
use mappy_core::operators::{
    BoolAndOperator, BoolOrOperator, ByteArrayOperator, CounterOperator, MaxOperator,
    MergeOperator, MinOperator, SetOperator, StringConcatOperator, StringOperator,
    VectorConcatOperator, VectorOperator,
};
use proptest::prelude::*;
use std::collections::HashSet;
use std::fmt::Debug;

/// Cases per property, matching the fuzz note's acceptance threshold.
const CASES: u32 = 10_000;

fn any_string() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9 ]{0,16}"
}

fn any_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop::collection::vec(any::<u8>(), 0..=16)
}

fn any_f64() -> impl Strategy<Value = f64> {
    prop_oneof![Just(f64::NAN), prop::num::f64::ANY]
}

fn finite_f64() -> impl Strategy<Value = f64> {
    prop::num::f64::ANY.prop_filter("finite", |value| value.is_finite())
}

/// NaN is not equal to itself, so equality-based laws can only be checked on
/// non-NaN values; the identity properties record the NaN behavior.
fn non_nan_f64() -> impl Strategy<Value = f64> {
    prop::num::f64::ANY.prop_filter("not NaN", |value| !value.is_nan())
}

fn f64_vector_pair() -> impl Strategy<Value = (Vec<f64>, Vec<f64>)> {
    prop::collection::vec(finite_f64(), 1..=4).prop_flat_map(|left| {
        let len = left.len();
        (Just(left), prop::collection::vec(finite_f64(), len))
    })
}

fn f64_vector_triple() -> impl Strategy<Value = (Vec<f64>, Vec<f64>, Vec<f64>)> {
    prop_oneof![
        // (0.1 + 0.2) + 0.3 != 0.1 + (0.2 + 0.3) in binary floating point, so
        // the associativity claim is exercised even if random values round
        // back to equal.
        Just((vec![0.1], vec![0.2], vec![0.3])),
        prop::collection::vec(finite_f64(), 1..=4).prop_flat_map(|a| {
            let len = a.len();
            (
                Just(a),
                prop::collection::vec(finite_f64(), len),
                prop::collection::vec(finite_f64(), len),
            )
        }),
    ]
}

/// Check the two claims every operator makes through the trait, using a
/// generated counterexample to falsify a claim rather than ignoring it.
fn check_claims<T, Op>(op: &Op, a: T, b: T, c: T) -> Result<(), TestCaseError>
where
    T: Clone + Debug + PartialEq,
    Op: MergeOperator<T>,
{
    let ab = op.merge(a.clone(), b.clone()).unwrap();
    let ba = op.merge(b.clone(), a.clone()).unwrap();
    if ab != ba {
        prop_assert!(
            !op.is_commutative(),
            "merge is not commutative ({:?} vs {:?}) but is_commutative() is true",
            ab,
            ba
        );
    }
    if op.is_commutative() {
        prop_assert_eq!(&ab, &ba, "commutativity claim");
    }

    let ab_c = op.merge(ab, c.clone()).unwrap();
    let a_bc = op.merge(a, op.merge(b, c).unwrap()).unwrap();
    if ab_c != a_bc {
        prop_assert!(
            !op.is_associative(),
            "merge is not associative ({:?} vs {:?}) but is_associative() is true",
            ab_c,
            a_bc
        );
    }
    if op.is_associative() {
        prop_assert_eq!(&ab_c, &a_bc, "associativity claim");
    }
    Ok(())
}

/// Claims plus a two-sided identity.
fn check_laws<T, Op>(op: &Op, a: T, b: T, c: T) -> Result<(), TestCaseError>
where
    T: Clone + Debug + PartialEq,
    Op: MergeOperator<T>,
{
    let identity = op.identity();
    let left = op.merge(identity.clone(), a.clone()).unwrap();
    prop_assert_eq!(&left, &a, "left identity");
    let right = op.merge(a.clone(), identity).unwrap();
    prop_assert_eq!(&right, &a, "right identity");
    check_claims(op, a, b, c)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(CASES))]

    /// Counter addition saturates at the type maximum and keeps the semiring
    /// laws despite saturation.
    #[test]
    fn counter_u64_is_saturating_addition(a in any::<u64>(), b in any::<u64>(), c in any::<u64>()) {
        let op = CounterOperator;
        prop_assert_eq!(MergeOperator::<u64>::merge(&op, a, b).unwrap(), a.saturating_add(b));
        check_laws::<u64, _>(&op, a, b, c)?;
    }

    #[test]
    fn counter_u32_is_saturating_addition(a in any::<u32>(), b in any::<u32>(), c in any::<u32>()) {
        let op = CounterOperator;
        prop_assert_eq!(MergeOperator::<u32>::merge(&op, a, b).unwrap(), a.saturating_add(b));
        check_laws::<u32, _>(&op, a, b, c)?;
    }

    #[test]
    fn counter_i64_is_saturating_addition(a in any::<i64>(), b in any::<i64>(), c in any::<i64>()) {
        let op = CounterOperator;
        prop_assert_eq!(MergeOperator::<i64>::merge(&op, a, b).unwrap(), a.saturating_add(b));
        check_laws::<i64, _>(&op, a, b, c)?;
    }

    /// Set union is a join: identity, commutative, associative, idempotent,
    /// and a superset of both operands.
    #[test]
    fn set_union_is_a_join(
        a in prop::collection::hash_set(any::<u64>(), 0..=8),
        b in prop::collection::hash_set(any::<u64>(), 0..=8),
        c in prop::collection::hash_set(any::<u64>(), 0..=8),
    ) {
        let op = SetOperator;
        let union = MergeOperator::<HashSet<u64>>::merge(&op, a.clone(), b.clone()).unwrap();
        prop_assert!(union.is_superset(&a));
        prop_assert!(union.is_superset(&b));
        prop_assert_eq!(union.len(), a.union(&b).count());
        let idempotent = MergeOperator::<HashSet<u64>>::merge(&op, a.clone(), a.clone()).unwrap();
        prop_assert_eq!(&idempotent, &a);
        check_laws::<HashSet<u64>, _>(&op, a, b, c)?;
    }

    /// `max` on `u64` is a join with 0 as identity.
    #[test]
    fn max_u64_is_a_join(a in any::<u64>(), b in any::<u64>(), c in any::<u64>()) {
        let op = MaxOperator;
        prop_assert_eq!(MergeOperator::<u64>::merge(&op, a, b).unwrap(), a.max(b));
        prop_assert_eq!(MergeOperator::<u64>::merge(&op, a, a).unwrap(), a);
        check_laws::<u64, _>(&op, a, b, c)?;
    }

    /// `min` on `u64` is a meet with `u64::MAX` as identity.
    #[test]
    fn min_u64_is_a_meet(a in any::<u64>(), b in any::<u64>(), c in any::<u64>()) {
        let op = MinOperator;
        prop_assert_eq!(MergeOperator::<u64>::merge(&op, a, b).unwrap(), a.min(b));
        prop_assert_eq!(MergeOperator::<u64>::merge(&op, a, a).unwrap(), a);
        check_laws::<u64, _>(&op, a, b, c)?;
    }

    #[test]
    fn bool_or_is_a_join(a in any::<bool>(), b in any::<bool>(), c in any::<bool>()) {
        let op = BoolOrOperator;
        prop_assert_eq!(op.merge(a, b).unwrap(), a || b);
        prop_assert_eq!(op.merge(a, a).unwrap(), a);
        check_laws::<bool, _>(&op, a, b, c)?;
    }

    #[test]
    fn bool_and_is_a_meet(a in any::<bool>(), b in any::<bool>(), c in any::<bool>()) {
        let op = BoolAndOperator;
        prop_assert_eq!(op.merge(a, b).unwrap(), a && b);
        prop_assert_eq!(op.merge(a, a).unwrap(), a);
        check_laws::<bool, _>(&op, a, b, c)?;
    }

    /// `max`/`min` on `f64` never panic, agree with the operands, and keep
    /// their claims for NaN as well (NaN is ignored by `f64::max`/`min`).
    #[test]
    fn max_f64_never_panics_and_agrees_with_the_operands(a in any_f64(), b in any_f64()) {
        let op = MaxOperator;
        let merged = MergeOperator::<f64>::merge(&op, a, b).unwrap();
        if a.is_nan() && b.is_nan() {
            prop_assert!(merged.is_nan());
        } else if a.is_nan() {
            prop_assert_eq!(merged.to_bits(), b.to_bits());
        } else if b.is_nan() {
            prop_assert_eq!(merged.to_bits(), a.to_bits());
        } else {
            prop_assert!(merged >= a);
            prop_assert!(merged >= b);
            prop_assert_eq!(merged.to_bits(), a.max(b).to_bits());
        }
    }

    #[test]
    fn min_f64_never_panics_and_agrees_with_the_operands(a in any_f64(), b in any_f64()) {
        let op = MinOperator;
        let merged = MergeOperator::<f64>::merge(&op, a, b).unwrap();
        if a.is_nan() && b.is_nan() {
            prop_assert!(merged.is_nan());
        } else if a.is_nan() {
            prop_assert_eq!(merged.to_bits(), b.to_bits());
        } else if b.is_nan() {
            prop_assert_eq!(merged.to_bits(), a.to_bits());
        } else {
            prop_assert!(merged <= a);
            prop_assert!(merged <= b);
            prop_assert_eq!(merged.to_bits(), a.min(b).to_bits());
        }
    }

    /// The `f64` identities only work off NaN: `f64::max` ignores NaN, so NaN
    /// itself behaves as the identity of max and `NEG_INFINITY` does not.
    #[test]
    fn max_f64_identity_law_holds_exactly_off_nan(a in any_f64()) {
        let op = MaxOperator;
        let identity = MergeOperator::<f64>::identity(&op);
        let merged = MergeOperator::<f64>::merge(&op, identity, a).unwrap();
        prop_assert_eq!(merged.to_bits() == a.to_bits(), !a.is_nan(), "identity law for {:?}", a);
    }

    #[test]
    fn min_f64_identity_law_holds_exactly_off_nan(a in any_f64()) {
        let op = MinOperator;
        let identity = MergeOperator::<f64>::identity(&op);
        let merged = MergeOperator::<f64>::merge(&op, identity, a).unwrap();
        prop_assert_eq!(merged.to_bits() == a.to_bits(), !a.is_nan(), "identity law for {:?}", a);
    }

    #[test]
    fn max_f64_claims_hold(a in non_nan_f64(), b in non_nan_f64(), c in non_nan_f64()) {
        check_claims(&MaxOperator, a, b, c)?;
    }

    #[test]
    fn min_f64_claims_hold(a in non_nan_f64(), b in non_nan_f64(), c in non_nan_f64()) {
        check_claims(&MinOperator, a, b, c)?;
    }

    /// String replacement is right-biased: empty is a left identity but a
    /// right zero, and only the associativity claim survives.
    #[test]
    fn string_replacement_is_right_biased(a in any_string(), b in any_string()) {
        let op = StringOperator;
        prop_assert_eq!(&op.merge(a.clone(), b.clone()).unwrap(), &b);
        prop_assert_eq!(&op.merge(op.identity(), a.clone()).unwrap(), &a);
        prop_assert_eq!(op.merge(a.clone(), op.identity()).unwrap(), String::new());
        prop_assert_eq!(&op.merge(a.clone(), a.clone()).unwrap(), &a);
        check_claims(&op, a, b, String::from("tail"))?;
    }

    /// Byte-array replacement has the same right-biased shape.
    #[test]
    fn byte_array_replacement_is_right_biased(a in any_bytes(), b in any_bytes()) {
        let op = ByteArrayOperator;
        prop_assert_eq!(&op.merge(a.clone(), b.clone()).unwrap(), &b);
        prop_assert_eq!(&op.merge(op.identity(), a.clone()).unwrap(), &a);
        prop_assert_eq!(op.merge(a.clone(), op.identity()).unwrap(), Vec::<u8>::new());
        prop_assert_eq!(&op.merge(a.clone(), a.clone()).unwrap(), &a);
        check_claims(&op, a, b, vec![0u8, 1, 2])?;
    }

    /// String concatenation is associative with a two-sided identity, but not
    /// commutative; the claim has to say so.
    #[test]
    fn string_concat_is_associative_concatenation(
        a in any_string(),
        b in any_string(),
        c in any_string(),
    ) {
        let op = StringConcatOperator;
        prop_assert_eq!(op.merge(a.clone(), b.clone()).unwrap(), format!("{a}{b}"));
        prop_assert_eq!(&op.merge(op.identity(), a.clone()).unwrap(), &a);
        prop_assert_eq!(&op.merge(a.clone(), op.identity()).unwrap(), &a);
        let left = op.merge(op.merge(a.clone(), b.clone()).unwrap(), c.clone()).unwrap();
        let right = op.merge(a.clone(), op.merge(b.clone(), c.clone()).unwrap()).unwrap();
        prop_assert_eq!(left, right);
        check_claims(&op, a, b, c)?;
    }

    /// Vector concatenation is associative with a two-sided identity, but not
    /// commutative; the claim has to say so.
    #[test]
    fn vector_concat_is_associative_concatenation(
        a in prop::collection::vec(any::<i32>(), 0..=8),
        b in prop::collection::vec(any::<i32>(), 0..=8),
        c in prop::collection::vec(any::<i32>(), 0..=8),
    ) {
        let op = VectorConcatOperator;
        let mut expected = a.clone();
        expected.extend(b.iter().copied());
        prop_assert_eq!(op.merge(a.clone(), b.clone()).unwrap(), expected);
        prop_assert_eq!(&op.merge(op.identity(), a.clone()).unwrap(), &a);
        prop_assert_eq!(&op.merge(a.clone(), op.identity()).unwrap(), &a);
        let left = op.merge(op.merge(a.clone(), b.clone()).unwrap(), c.clone()).unwrap();
        let right = op.merge(a.clone(), op.merge(b.clone(), c.clone()).unwrap()).unwrap();
        prop_assert_eq!(left, right);
        check_claims(&op, a, b, c)?;
    }

    /// Vector addition treats the empty vector as its identity and is
    /// commutative on finite values; float addition is not associative, so the
    /// claim must not say it is.
    #[test]
    fn vector_addition_has_a_two_sided_identity((a, b) in f64_vector_pair()) {
        let op = VectorOperator;
        let identity = MergeOperator::<Vec<f64>>::identity(&op);
        prop_assert_eq!(
            &MergeOperator::<Vec<f64>>::merge(&op, identity.clone(), a.clone()).unwrap(),
            &a
        );
        prop_assert_eq!(
            &MergeOperator::<Vec<f64>>::merge(&op, a.clone(), identity).unwrap(),
            &a
        );
        let ab = MergeOperator::<Vec<f64>>::merge(&op, a.clone(), b.clone()).unwrap();
        let ba = MergeOperator::<Vec<f64>>::merge(&op, b, a).unwrap();
        prop_assert_eq!(ab, ba);
    }

    #[test]
    fn vector_addition_does_not_claim_associativity((a, b, c) in f64_vector_triple()) {
        let op = VectorOperator;
        let ab_c = MergeOperator::<Vec<f64>>::merge(
            &op,
            MergeOperator::<Vec<f64>>::merge(&op, a.clone(), b.clone()).unwrap(),
            c.clone(),
        )
        .unwrap();
        let a_bc = MergeOperator::<Vec<f64>>::merge(
            &op,
            a,
            MergeOperator::<Vec<f64>>::merge(&op, b, c).unwrap(),
        )
        .unwrap();
        if ab_c != a_bc {
            prop_assert!(
                !MergeOperator::<Vec<f64>>::is_associative(&op),
                "float addition is not associative ({:?} vs {:?}) but is_associative() is true",
                ab_c,
                a_bc
            );
        }
    }

    /// A non-empty length mismatch is an error; an empty side is the identity.
    #[test]
    fn vector_addition_rejects_only_non_empty_length_mismatches(
        left in prop::collection::vec(any::<f64>(), 0..=8),
        right in prop::collection::vec(any::<f64>(), 0..=8),
    ) {
        let op = VectorOperator;
        let result = MergeOperator::<Vec<f64>>::merge(&op, left.clone(), right.clone());
        if left.is_empty() {
            prop_assert_eq!(result.unwrap(), right);
        } else if right.is_empty() {
            prop_assert_eq!(result.unwrap(), left);
        } else if left.len() == right.len() {
            prop_assert!(result.is_ok());
        } else {
            prop_assert!(result.is_err());
        }
    }

    /// Every `u64` has a canonical varint encoding that decodes back to it,
    /// and re-encoding the decoded value reproduces the same bytes.
    #[test]
    fn varint_roundtrips_every_u64(value in any::<u64>()) {
        let encoded = VarIntEncoder::encode_u64(value);
        let (decoded, bytes_read) = VarIntEncoder::decode_u64(&encoded).unwrap();
        prop_assert_eq!(decoded, value);
        prop_assert_eq!(bytes_read, encoded.len());
        prop_assert!((1..=10).contains(&encoded.len()));
        prop_assert_eq!(VarIntEncoder::encode_u64(decoded), encoded);
    }

    /// Decoding agrees with the mathematical base-128 value: an accepted
    /// encoding is in range and exact, and a rejected one is either malformed
    /// or genuinely out of `u64` range (never a representable value dropped or
    /// truncated).
    #[test]
    fn varint_decode_matches_the_u128_integer_model(data in varint_bytes()) {
        match VarIntEncoder::decode_u64(&data) {
            Ok((value, bytes_read)) => {
                let (model, model_len) = integer_model(&data)
                    .expect("decoder accepted bytes with no terminator in the first ten bytes");
                prop_assert_eq!(bytes_read, model_len);
                prop_assert!(
                    model <= u128::from(u64::MAX),
                    "decoder accepted out-of-range value {} from {:?} as {}",
                    model,
                    data,
                    value
                );
                prop_assert_eq!(u128::from(value), model);
            }
            Err(_) => {
                if let Some((model, _)) = integer_model(&data) {
                    prop_assert!(
                        model > u128::from(u64::MAX),
                        "decoder rejected representable value {} from {:?}",
                        model,
                        data
                    );
                }
            }
        }
    }

    /// The `u32` decoder is the `u64` decoder plus a range check.
    #[test]
    fn decode_u32_agrees_with_the_u64_decoder(value in any::<u64>()) {
        let encoded = VarIntEncoder::encode_u64(value);
        let as_u32 = VarIntEncoder::decode_u32(&encoded);
        if u32::try_from(value).is_ok() {
            let (decoded, bytes_read) = as_u32.unwrap();
            prop_assert_eq!(decoded, u32::try_from(value).unwrap());
            prop_assert_eq!(bytes_read, encoded.len());
        } else {
            prop_assert!(as_u32.is_err());
        }
    }

    /// The exponential counter encoder is varint-backed and round-trips.
    #[test]
    fn exponential_counter_roundtrips(value in any::<u64>()) {
        let encoder = ExponentialEncoder::new(2.0, 16);
        let encoded = encoder.encode_counter(value);
        let (decoded, bytes_read) = encoder.decode_counter(&encoded).unwrap();
        prop_assert_eq!(decoded, value);
        prop_assert_eq!(bytes_read, encoded.len());
    }
}

/// The mathematical value of a base-128 varint, if the byte string is a
/// syntactically valid encoding (terminator within the first ten bytes). The
/// value may exceed `u64::MAX`; the caller checks that.
fn integer_model(data: &[u8]) -> Option<(u128, usize)> {
    let mut value = 0u128;
    for (index, &byte) in data.iter().enumerate() {
        if index >= 10 {
            return None;
        }
        value |= u128::from(byte & 0x7F) << (7 * index);
        if byte & 0x80 == 0 {
            return Some((value, index + 1));
        }
    }
    None
}

/// Byte strings that stress the decoder: arbitrary bytes, ten-byte encodings
/// whose last byte sits at shift 63, and truncated continuation runs.
fn varint_bytes() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        prop::collection::vec(any::<u8>(), 0..=12),
        (0u8..=0x7F).prop_map(|last| {
            let mut bytes = vec![0x80; 9];
            bytes.push(last);
            bytes
        }),
        prop::collection::vec(0x80..=0xFFu8, 1..=12),
    ]
}
