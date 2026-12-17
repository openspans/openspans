#![no_main]
use libfuzzer_sys::fuzz_target;
use otlp::{Log, Span};

fuzz_target!(|data: &[u8]| {
    let _ = otlp::decode_protobuf::<Log>(data);
    if let Ok(d) = otlp::decode_protobuf::<Span>(data) {
        // what decodes encodes, and decodes again to the same spans (compared as text: NaN != NaN)
        let again = otlp::decode_protobuf::<Span>(&otlp::encode_spans(&d.records))
            .expect("our own encoding decodes");
        assert_eq!(format!("{:?}", d.records), format!("{:?}", again.records));
    }
});
