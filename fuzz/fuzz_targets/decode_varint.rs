// The varint and compact decoders read untrusted bytes: a shift or length bug
// there is a panic or an out-of-bounds read, not a wrong answer. Every decode
// is asserted to consume no more than the input it was given, which is the
// invariant a reader depends on when it advances by the returned offset.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mappy_core::encoding::{CompactEncoder, ExponentialEncoder, VarIntEncoder};

fuzz_target!(|data: &[u8]| {
    if let Ok((_, used)) = VarIntEncoder::decode_u64(data) {
        assert!(used <= data.len());
    }
    if let Ok((_, used)) = VarIntEncoder::decode_u32(data) {
        assert!(used <= data.len());
    }
    if let Ok((_, used)) = ExponentialEncoder::new(2.0, 8).decode_counter(data) {
        assert!(used <= data.len());
    }
    if data.len() >= 8 {
        let mut word = [0u8; 8];
        word.copy_from_slice(&data[..8]);
        let _ = CompactEncoder::decode_inline::<u64>(&word);
    }
});
