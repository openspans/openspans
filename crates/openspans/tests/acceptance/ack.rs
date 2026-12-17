//! `ack: delivered`: a 200 means every required destination took the spans.
use crate::support::*;
use std::time::{Duration, Instant};

fn config(required: &Destination, other: &Destination, timeout: &str) -> impl Fn(&Ports) -> String {
    let text = format!(
        "ingest: {{ack: {{mode: delivered, timeout: {timeout}}}}}\ndestinations:\n  must: {{url: {}, allow_private: true, required: true, batch: {{linger: 10ms}}, retry: {{max_attempts: 1, timeout: 2s}}}}\n  nice: {{url: {}, allow_private: true, batch: {{linger: 10ms}}, retry: {{max_attempts: 1}}}}\nrouting: {{default: {{to: [must, nice]}}}}\n",
        required.url(),
        other.url()
    );
    move |p| p.config(&text)
}

/// The 200 comes only after the required destination answered 2xx: it waits for a slow one, and a failing best-effort one does not matter.
#[tokio::test]
async fn a_200_waits_for_the_required_destination() {
    let (must, nice) = (
        Destination::start(Answer::Slow(400)).await,
        Destination::start(Answer::Status(500)).await,
    );
    let router = Router::spawn(config(&must, &nice, "5s")).await;
    let t = Instant::now();
    assert_eq!(router.send(&[span(1, "x")]).await.status(), 200);
    assert!(
        t.elapsed() >= Duration::from_millis(400),
        "answered after {:?}",
        t.elapsed()
    );
    assert_eq!(must.received(), 1, "it had the span when 200 came");
    let (t2, ok) = (
        Instant::now(),
        grpc_call(
            router.ports.grpc,
            TRACE_EXPORT,
            &[],
            None,
            &otlp::encode_spans(&[span(2, "y")]),
        )
        .await,
    );
    assert_eq!(ok.status, "0");
    assert!(t2.elapsed() >= Duration::from_millis(400));
}

/// A required destination that refuses is a 503 with Retry-After (UNAVAILABLE over gRPC), at once, so the exporter retries.
#[tokio::test]
async fn a_refusing_required_destination_is_a_503() {
    let (must, nice) = (
        Destination::start(Answer::Status(500)).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(config(&must, &nice, "5s")).await;
    let t = Instant::now();
    let r = router.send(&[span(1, "x")]).await;
    assert_eq!(r.status(), 503);
    assert_eq!(r.headers()["retry-after"], "1");
    assert!(
        t.elapsed() < Duration::from_secs(3),
        "answered at once, not at the timeout"
    );
    let g = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[],
        None,
        &otlp::encode_spans(&[span(2, "y")]),
    )
    .await;
    assert_eq!(g.status, "14");
}

/// A required destination that does not answer is a 503 after `ack.timeout`.
#[tokio::test]
async fn a_hung_required_destination_is_a_503_after_the_timeout() {
    let (must, nice) = (
        Destination::start(Answer::Hang).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(config(&must, &nice, "600ms")).await;
    let t = Instant::now();
    assert_eq!(router.send(&[span(1, "x")]).await.status(), 503);
    assert!(
        t.elapsed() >= Duration::from_millis(550),
        "{:?}",
        t.elapsed()
    );
}

/// Contrast: in `received` mode the same slow destination does not hold the answer.
#[tokio::test]
async fn in_received_mode_the_answer_does_not_wait() {
    let a = Destination::start(Answer::Slow(800)).await;
    let router = Router::spawn(|p| p.config(&format!("destinations:\n  a: {{url: {}, allow_private: true, required: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let t = Instant::now();
    assert_eq!(router.send(&[span(1, "x")]).await.status(), 200);
    assert!(t.elapsed() < Duration::from_millis(500));
}

/// `delivered` with no required destination is a config the router refuses to start on.
#[test]
fn delivered_without_a_required_destination_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        dir.path(),
        "c.yaml",
        "ingest: {ack: {mode: delivered}}\ndestinations: {a: {url: 'https://x.example.com'}}",
    );
    let out = binary()
        .args(["check", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("required"));
}

/// Two exporters with different `authorization` headers batched together are sent as two requests
/// (one per header set); with `ack: delivered` both still get 200, not a spurious 503.
#[tokio::test]
async fn passthrough_groups_do_not_fail_the_ack() {
    let must = Destination::start(Answer::Ok).await;
    let text = format!(
        "ingest: {{passthrough_headers: [authorization], ack: {{mode: delivered, timeout: 5s}}}}\ndestinations:\n  must: {{url: {}, allow_private: true, required: true, batch: {{linger: 400ms}}, retry: {{max_attempts: 1, timeout: 2s}}}}\nrouting: {{default: {{to: [must]}}}}\n",
        must.url()
    );
    let router = Router::spawn(move |p| p.config(&text)).await;
    let post = |n: u8, token: &'static str| {
        let r = &router;
        async move {
            r.post_to(
                "/v1/traces",
                "application/x-protobuf",
                &[("authorization", token)],
                otlp::encode_spans(&[span(n, "x")]),
            )
            .await
            .status()
            .as_u16()
        }
    };
    let (a, b) = tokio::join!(post(1, "Bearer one"), post(2, "Bearer two"));
    assert_eq!((a, b), (200, 200));
    assert_eq!(must.received(), 2);
    let mut seen = must.header("authorization");
    seen.sort();
    assert_eq!(seen, ["Bearer one", "Bearer two"]);
}

/// With `ack: delivered`, an export refused by a full `block` queue is answered 429 at once: it
/// does not wait on the required destination's ack, which the refused spans can never earn.
#[tokio::test]
async fn a_refused_export_does_not_wait_for_the_required_destination() {
    let must = Destination::start(Answer::Hang).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "ingest: {{ack: {{mode: delivered, timeout: 5s}}}}\ndestinations:\n  must: {{url: {}, allow_private: true, required: true, batch: {{linger: 10ms}}, queue: {{max_bytes: 1KiB, overflow: block}}}}\nrouting: {{default: {{to: [must]}}}}\n",
            must.url()
        ))
    })
    .await;
    // (parks the queue over 90%; the required wait for it ends at the 5s timeout, so send it
    // without waiting for the answer)
    let fill = span(1, &"f".repeat(200));
    let body = otlp::encode_spans(&[fill]);
    let pending = tokio::spawn({
        let url = router.traces_url();
        async move {
            let _ = reqwest::Client::new()
                .post(url)
                .header("content-type", "application/x-protobuf")
                .body(body)
                .send()
                .await;
        }
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let t = Instant::now();
    let r = router.send(&[span(2, "x")]).await;
    assert_eq!(r.status(), 429);
    assert!(r.headers().contains_key("retry-after"));
    let g = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[],
        None,
        &otlp::encode_spans(&[span(3, "y")]),
    )
    .await;
    assert_eq!(g.status, "8");
    assert!(
        t.elapsed() < Duration::from_secs(2),
        "refused at once, not after the ack timeout: {:?}",
        t.elapsed()
    );
    pending.abort();
}
