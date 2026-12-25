#![no_main]

use libfuzzer_sys::fuzz_target;
use mappy_core::encoding::VarIntEncoder;

// The decoders already accumulate in u128 so an over-long varint is a typed
// error, not a truncation. Fuzz that contract: the decode must either error or
// consume at most the input, and re-encoding the decoded value must reproduce a
// prefix the decoder accepts to the same value (round-trip stability).
fuzz_target!(|data: &[u8]| {
    if let Ok((value, used)) = VarIntEncoder::decode_u64(data) {
        assert!(used <= data.len(), "decode_u64 consumed {used} of {}", data.len());
        let reencoded = VarIntEncoder::encode_u64(value);
        let (again, _) = VarIntEncoder::decode_u64(&reencoded)
            .expect("a value encode_u64 produced must decode");
        assert_eq!(again, value, "varint round-trip drifted");
    }
    let _ = VarIntEncoder::decode_u32(data);
});
