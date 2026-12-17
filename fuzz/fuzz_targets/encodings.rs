#![no_main]
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, header};
use libfuzzer_sys::fuzz_target;

const CODINGS: [&str; 9] = [
    "gzip",
    "deflate",
    "br",
    "zstd",
    "snappy",
    "identity",
    "gzip, zstd",
    "bogus",
    "",
];
const MAX: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    for c in CODINGS {
        let mut h = HeaderMap::new();
        h.insert(header::CONTENT_ENCODING, HeaderValue::from_static(c));
        if let Ok((out, _)) = otlp::encoding::decoded(&h, Bytes::copy_from_slice(data), MAX) {
            // a body never inflates past the bound it was given (kept-as-sent bodies are the input)
            assert!(out.len() <= MAX.max(data.len()));
        }
        let mut g = HeaderMap::new();
        g.insert("grpc-encoding", HeaderValue::from_static(c));
        let _ = otlp::encoding::grpc_decoded(&g, data, MAX);
    }
    let _ = otlp::gunzip(data, MAX);
});
