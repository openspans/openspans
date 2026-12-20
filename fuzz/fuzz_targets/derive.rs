#![no_main]
use libfuzzer_sys::fuzz_target;

// A recorded call's request and answer, split where the input says: derived without a panic
// for each provider's path, streamed or not.
fuzz_target!(|data: &[u8]| {
    let (request, body) = match data.split_first() {
        Some((n, rest)) => rest.split_at((*n as usize).min(rest.len())),
        None => (&[][..], &[][..]),
    };
    for path in ["/v1/messages", "/v1/chat/completions", "/v1/responses"] {
        for content in [false, true] {
            let c = router::derive::Call {
                upstream: "anthropic",
                path,
                request,
                status: 200,
                body,
                session: "s",
                call: "c",
                key: b"k",
                done: true,
                content,
                ..Default::default()
            };
            let _ = router::derive::call(&c);
        }
    }
});
