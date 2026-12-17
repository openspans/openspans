#![no_main]
use libfuzzer_sys::fuzz_target;
use otlp::{Log, Span};

fuzz_target!(|data: &[u8]| {
    let _ = otlp::decode_json::<Span>(data);
    let _ = otlp::decode_json::<Log>(data);
});
