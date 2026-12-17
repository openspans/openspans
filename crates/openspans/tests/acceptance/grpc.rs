//! OTLP/gRPC: unary Export over h2c, as an exporter sends it.
use crate::support::*;
use std::io::Write;

async fn router_with_sink(extra: &str) -> (Router, Destination) {
    let a = Destination::start(Answer::Ok).await;
    let r = Router::spawn(|p| p.config(&format!("{extra}destinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    (r, a)
}

/// A span exported over gRPC, plain or gzip-compressed, reaches the destination, answered OK.
#[tokio::test]
async fn a_span_exported_over_grpc_reaches_a_destination() {
    let (router, a) = router_with_sink("").await;
    let plain = otlp::encode_spans(&[span(1, "plain")]);
    let r = grpc_call(router.ports.grpc, TRACE_EXPORT, &[], None, &plain).await;
    assert_eq!((r.status.as_str(), r.message.len()), ("0", 0));
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&otlp::encode_spans(&[span(2, "gzip")]))
        .unwrap();
    let r = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[],
        Some("gzip"),
        &z.finish().unwrap(),
    )
    .await;
    assert_eq!(r.status, "0");
    wait_until("both spans", || a.received() == 2).await;
    let mut notes = a.notes();
    notes.sort();
    assert_eq!(notes, ["gzip", "plain"]);
    router
        .wait_metric(
            "router_received_spans_total{receiver=\"otlp_grpc\",tenant=\"default\"}",
            2,
        )
        .await;
}

/// Why: a gRPC request's protobuf message is forwarded as the original bytes to an identity
/// OTLP/HTTP destination, without re-encoding its resource groups.
#[tokio::test]
async fn grpc_forwards_original_bytes_to_an_identity_destination() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  a:\n    url: {}\n    allow_private: true\n    gzip: false\n    batch: {{linger: 20ms}}\nrouting: {{default: {{to: [a]}}}}\n",
            a.url()
        ))
    })
    .await;
    // two resourceSpans groups of the same resource: the encoder would merge them
    let raw = [
        otlp::encode_spans(&[span(1, "one")]),
        otlp::encode_spans(&[span(2, "two")]),
    ]
    .concat();
    let r = grpc_call(router.ports.grpc, TRACE_EXPORT, &[], None, &raw).await;
    assert_eq!(r.status, "0");
    wait_until("the destination", || a.received() == 2).await;
    assert_eq!(a.bodies.lock().unwrap().clone(), vec![raw]);
    assert_eq!(a.notes(), ["one", "two"]);
}

/// What gRPC cannot take is refused with the code an exporter acts on, and nothing is delivered.
#[tokio::test]
async fn grpc_refuses_what_it_cannot_take_with_the_right_code() {
    let (router, a) = router_with_sink("").await;
    let port = router.ports.grpc;
    let ok = otlp::encode_spans(&[span(1, "x")]);
    let r = grpc_call(
        port,
        "/opentelemetry.proto.collector.metrics.v1.MetricsService/Export",
        &[],
        None,
        &ok,
    )
    .await;
    assert_eq!(r.status, "12", "UNIMPLEMENTED: no metrics service");
    let r = grpc_call(port, TRACE_EXPORT, &[], None, b"\xff\xff not protobuf").await;
    assert_eq!(r.status, "3", "INVALID_ARGUMENT");
    let r = grpc_call(port, TRACE_EXPORT, &[], Some("snappy-ish"), &ok).await;
    assert_eq!(r.status, "12", "an encoding it does not know");
    let r = grpc_call(port, TRACE_EXPORT, &[], Some("gzip"), b"not gzip").await;
    assert_eq!(r.status, "3");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(a.received(), 0);
}

/// A span with a bad id is named in `partialSuccess` and the others are taken.
#[tokio::test]
async fn grpc_names_the_spans_it_rejected() {
    let (router, a) = router_with_sink("").await;
    // (a span whose trace id is 3 bytes: a request of both is the two requests one after the other)
    let bad = [
        0x0a, 19, 0x12, 17, 0x12, 15, 0x0a, 3, 1, 1, 1, 0x12, 8, 1, 1, 1, 1, 1, 1, 1, 1,
    ];
    let body = [otlp::encode_spans(&[span(1, "good")]), bad.to_vec()].concat();
    let r = grpc_call(router.ports.grpc, TRACE_EXPORT, &[], None, &body).await;
    assert_eq!(r.status, "0");
    wait_until("the good span", || a.received() == 1).await;
    // (partial_success { rejected_spans: 1, error_message } as the response message)
    assert_eq!(&r.message[..4], &[0x0a, r.message.len() as u8 - 2, 0x08, 1]);
}

/// A router at its memory cap answers RESOURCE_EXHAUSTED, so the exporter retries, and is not ready.
#[tokio::test]
async fn a_full_router_answers_resource_exhausted_over_grpc() {
    let a = Destination::start(Answer::Hang).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{memory_bytes: 2000}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let big = otlp::encode_spans(&[span(1, &"x".repeat(3000))]);
    assert_eq!(
        grpc_call(router.ports.grpc, TRACE_EXPORT, &[], None, &big)
            .await
            .status,
        "0"
    );
    let r = grpc_call(router.ports.grpc, TRACE_EXPORT, &[], None, &big).await;
    assert_eq!(r.status, "8", "RESOURCE_EXHAUSTED");
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        503
    );
}
