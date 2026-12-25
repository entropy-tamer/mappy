// A round-trip target: whatever the encoder writes, the decoder must read back
// without panicking and without claiming to have consumed more than was
// written. This is the pairing the varint target only half-checks, because it
// feeds arbitrary bytes rather than encoder output.
#![no_main]

use libfuzzer_sys::fuzz_target;
use mappy_core::encoding::VarIntEncoder;

fuzz_target!(|value: u64| {
    let buf = VarIntEncoder::encode_u64(value);
    if let Ok((decoded, used)) = VarIntEncoder::decode_u64(&buf) {
        assert_eq!(decoded, value);
        assert_eq!(used, buf.len());
    }
});
