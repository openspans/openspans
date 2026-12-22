//! The receiver answers as OTLP says.
use crate::support::*;

async fn router_with_sink() -> (Router, Destination) {
    let a = Destination::start(Answer::Ok).await;
    let r = Router::spawn(|p| p.config(&format!("destinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    (r, a)
}

/// OTLP/JSON, gzip and protobuf are all taken; the answer is in the request's encoding.
#[tokio::test]
async fn protobuf_json_and_gzip_requests_are_taken() {
    use std::io::Write;
    let (router, a) = router_with_sink().await;
    let r = router.send(&[span(1, "proto")]).await;
    assert_eq!(
        (
            r.status().as_u16(),
            r.headers()["content-type"].to_str().unwrap()
        ),
        (200, "application/x-protobuf")
    );
    assert!(r.bytes().await.unwrap().is_empty());
    let json = serde_json::json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
        "traceId": "02".repeat(16), "spanId": "02".repeat(8), "name": "j",
        "attributes": [{"key": "note", "value": {"stringValue": "json"}}]}]}]}]});
    let r = router
        .post("application/json", serde_json::to_vec(&json).unwrap())
        .await;
    assert_eq!(
        (r.status().as_u16(), r.text().await.unwrap()),
        (200, "{}".to_string())
    );
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    z.write_all(&otlp::encode_spans(&[span(3, "gzip")]))
        .unwrap();
    let r = reqwest::Client::new()
        .post(router.traces_url())
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "gzip")
        .body(z.finish().unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    wait_until("all three", || a.received() == 3).await;
    let mut notes = a.notes();
    notes.sort();
    assert_eq!(notes, ["gzip", "json", "proto"]);
}

/// Bad data is a 400 that is not retried, a span with bad ids is named in partialSuccess and the
/// others are taken, an unknown type is 415, the wrong path or method is refused.
#[tokio::test]
async fn bad_requests_are_refused_as_otlp_says() {
    let (router, a) = router_with_sink().await;
    let r = router
        .post("application/x-protobuf", b"\xff\xff not protobuf".to_vec())
        .await;
    assert_eq!(r.status(), 400);
    let r = router.post("application/json", b"{ nope".to_vec()).await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("message"));
    assert_eq!(router.post("text/plain", vec![]).await.status(), 415);
    let r = reqwest::Client::new()
        .post(router.traces_url())
        .header("content-type", "application/x-protobuf")
        .header("content-encoding", "gzip")
        .body("not gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert_eq!(
        router.get(router.ports.otlp, "/v1/traces").await.status(),
        405
    );
    assert_eq!(router.get(router.ports.otlp, "/nope").await.status(), 404);
    // (an exporter set to send every signal here must learn how to stop, not only that it failed)
    let r = router
        .post_to("/v1/metrics", "application/x-protobuf", &[], vec![])
        .await;
    assert_eq!(r.status(), 404);
    let why = r.text().await.unwrap();
    assert!(why.contains("OTEL_METRICS_EXPORTER=none"), "{why}");
    // one good span and one of a bad id
    let json = serde_json::json!({"resourceSpans": [{"scopeSpans": [{"spans": [
        {"traceId": "01".repeat(16), "spanId": "01".repeat(8), "name": "good"},
        {"traceId": "01".repeat(3), "spanId": "01".repeat(8), "name": "bad"}]}]}]});
    let r = router
        .post("application/json", serde_json::to_vec(&json).unwrap())
        .await;
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(body["partialSuccess"]["rejectedSpans"], "1");
    wait_until("the good span", || a.received() == 1).await;
}

/// A request past the bound is 413 before it is read whole.
#[tokio::test]
async fn a_request_past_its_bound_is_refused() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{max_request_bytes: 1KiB}}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let r = router.post("application/x-protobuf", vec![0u8; 4096]).await;
    assert_eq!(r.status(), 413);
    assert_eq!(router.send(&[span(1, "small")]).await.status(), 200);
}

/// The admin port answers health, and `/metrics` is Prometheus text.
#[tokio::test]
async fn health_and_metrics_are_served() {
    let (router, _a) = router_with_sink().await;
    assert_eq!(
        router.get(router.ports.admin, "/healthz").await.status(),
        200
    );
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
    router.send(&[span(1, "x")]).await;
    let text = router.metrics().await;
    assert!(
        text.contains("# TYPE router_received_spans_total counter"),
        "{text}"
    );
    assert!(!text.contains("allow_private"), "no config in the metrics");
}

/// A request that would overrun the in-flight byte budget (derived from `limits.memory_bytes`)
/// is answered 429 with `Retry-After` before its body is read, not buffered.
#[tokio::test]
async fn an_exhausted_in_flight_budget_answers_429_without_buffering() {
    use tokio::io::AsyncWriteExt;
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{memory_bytes: 8KiB, max_request_bytes: 8KiB}}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    // (one request holds most of the budget: it promises 6000 bytes and sends 10)
    let mut slow = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    slow.write_all(b"POST /v1/traces HTTP/1.1\r\nhost: x\r\ncontent-type: application/x-protobuf\r\ncontent-length: 6000\r\n\r\n0123456789")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let r = router.post("application/x-protobuf", vec![0; 6000]).await;
    assert_eq!(r.status(), 429);
    assert!(r.headers().contains_key("retry-after"));
    drop(slow);
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(router.send(&[span(1, "x")]).await.status(), 200);
}

/// Adversarial JSON (and a gzip bomb of it) is refused when its decoded tree would pass the
/// memory budget, before serde_json builds it; normal requests still work.
#[tokio::test]
async fn adversarial_json_stays_within_the_memory_budget() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "limits: {{memory_bytes: 2KiB, max_request_bytes: 4KiB}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [a]}}}}\n",
            a.url()
        ))
    })
    .await;
    // A tiny raw body whose JSON tree is far larger: thousands of numbers in an ignored field.
    let mut payload = String::from(r#"{"resourceSpans":[],"padding":["#);
    for i in 0..1500 {
        if i > 0 {
            payload.push(',');
        }
        payload.push('0');
    }
    payload.push_str("]}");
    assert!(
        payload.len() < 4096,
        "raw body fits max_request: {}",
        payload.len()
    );
    let r = router.post("application/json", payload.into_bytes()).await;
    assert_eq!(
        r.status().as_u16(),
        429,
        "the decoded tree does not fit the budget"
    );
    assert!(r.headers().contains_key("retry-after"));
    // The same payload gzipped is still refused after inflation, not turned into a big tree.
    let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    use std::io::Write;
    z.write_all(
        format!(
            "{{\"resourceSpans\":[],\"padding\":[{}]}}",
            std::iter::repeat_n("0", 1500).collect::<Vec<_>>().join(",")
        )
        .as_bytes(),
    )
    .unwrap();
    let gz = z.finish().unwrap();
    let r = reqwest::Client::new()
        .post(router.traces_url())
        .header("content-type", "application/json")
        .header("content-encoding", "gzip")
        .body(gz)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(r.status().as_u16(), 413 | 429),
        "the compressed bomb is refused: {}",
        r.status()
    );
    assert_eq!(router.send(&[span(1, "small")]).await.status(), 200);
}

/// A protobuf request whose decoded spans are larger than the wire bytes is charged its decoded
/// size too, so a small wire body of empty attributes cannot exceed `limits.memory_bytes`.
#[tokio::test]
async fn a_protobuf_request_is_charged_its_decoded_size() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "limits: {{memory_bytes: 2KiB, max_request_bytes: 4KiB}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [a]}}}}\n",
            a.url()
        ))
    })
    .await;
    let mut sp = span(1, "x");
    sp.attributes = vec![(String::new(), otlp::Value::Empty); 200];
    let body = otlp::encode_spans(&[sp]);
    assert!(
        body.len() < 4096,
        "raw body fits max_request: {}",
        body.len()
    );
    let r = router.post("application/x-protobuf", body).await;
    assert_eq!(
        r.status().as_u16(),
        429,
        "decoded size does not fit the budget"
    );
    assert_eq!(router.send(&[span(2, "small")]).await.status(), 200);
}

/// Past `limits.max_connections` a new connection is accepted and closed; the open one is served.
#[tokio::test]
async fn connections_past_the_cap_are_closed() {
    use tokio::io::AsyncReadExt;
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{max_connections: 1}}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let _held = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let mut second = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    let mut buf = [0u8; 8];
    let n = tokio::time::timeout(std::time::Duration::from_secs(2), second.read(&mut buf))
        .await
        .expect("closed, not left hanging");
    assert!(matches!(n, Ok(0) | Err(_)));
}

/// Admin and metrics have a connection cap of their own: a flood of ingest connections that fills
/// `limits.max_connections` does not shut the probes out.
#[tokio::test]
async fn probes_survive_an_ingest_connection_flood() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{max_connections: 2}}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let mut held = vec![];
    for _ in 0..4 {
        held.push(
            tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
                .await
                .unwrap(),
        );
    }
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
    assert_eq!(
        router.get(router.ports.metrics, "/metrics").await.status(),
        200
    );
}

fn limits_config(a: &Destination, limits: &str) -> impl Fn(&Ports) -> String {
    let text = format!(
        "limits: {limits}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n",
        a.url()
    );
    move |p| p.config(&text)
}

/// A request that announces more than `max_request_bytes` is a 413 whatever the budget (a 429 would
/// have the exporter retry what can never be taken).
#[tokio::test]
async fn an_announced_size_over_the_maximum_is_413_not_429() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(limits_config(
        &a,
        "{memory_bytes: 1000, max_request_bytes: 2000}",
    ))
    .await;
    let r = router.send(&[span(1, &"x".repeat(5000))]).await;
    assert_eq!(r.status(), 413);
}

/// Requests without a Content-Length (chunked) reserve a small share and grow it: a held one does
/// not use up the budget that other, small requests need.
#[tokio::test]
async fn a_chunked_request_does_not_reserve_the_maximum() {
    use tokio::io::AsyncWriteExt;
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(limits_config(
        &a,
        "{memory_bytes: 1MiB, max_request_bytes: 1MiB}",
    ))
    .await;
    let mut held = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    held.write_all(b"POST /v1/traces HTTP/1.1\r\nhost: x\r\ncontent-type: application/x-protobuf\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(router.send(&[span(1, "x")]).await.status(), 200);
}

/// The budget counts what a body inflates to, not only what was sent: a small gzip body that
/// inflates past what is left is a 429.
#[tokio::test]
async fn a_body_that_inflates_past_the_budget_is_429() {
    use std::io::Write;
    use tokio::io::AsyncWriteExt;
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(limits_config(
        &a,
        "{memory_bytes: 1MiB, max_request_bytes: 1MiB}",
    ))
    .await;
    // (a request of 600 KiB announced, its body never sent)
    let mut held = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    held.write_all(b"POST /v1/traces HTTP/1.1\r\nhost: x\r\ncontent-type: application/x-protobuf\r\ncontent-length: 614400\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let plain = otlp::encode_spans(&[span(1, &"x".repeat(600_000))]);
    let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::best());
    z.write_all(&plain).unwrap();
    let packed = z.finish().unwrap();
    assert!(packed.len() < 10_000 && plain.len() > 590_000);
    let r = router
        .post_to(
            "/v1/traces",
            "application/x-protobuf",
            &[("content-encoding", "gzip")],
            packed,
        )
        .await;
    assert_eq!(r.status(), 429);
}

/// A refusal in OTLP/JSON carries the `google.rpc.Status` code of its HTTP status, as the
/// protobuf answer does: 16 for a missing key, 8 for a rate limit, 3 for a request past its bound.
#[tokio::test]
async fn a_json_refusal_names_the_status_code_of_its_http_status() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("limits: {{max_request_bytes: 1KiB}}\ningest:\n  auth:\n    mode: bearer\n    keys:\n      sekret-key-1: {{tenant: t, rate_limit: {{per_second: 1}}}}\ndestinations:\n  a: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    let code = |r: reqwest::Response| async move {
        let status = r.status().as_u16();
        let body: serde_json::Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
        (status, body["code"].as_i64().unwrap())
    };
    let auth = |k: &str| format!("Bearer {k}");
    let post = |key: Option<&str>, body: Vec<u8>| {
        let header = key.map(auth);
        let router = &router;
        async move {
            let h: Vec<(&str, &str)> = header
                .iter()
                .map(|v| ("authorization", v.as_str()))
                .collect();
            Ok::<_, ()>(
                router
                    .post_to("/v1/traces", "application/json", &h, body)
                    .await,
            )
        }
    };
    assert_eq!(
        code(post(None, b"{}".to_vec()).await.unwrap()).await,
        (401, 16)
    );
    let big = vec![b' '; 4096];
    assert_eq!(
        code(post(Some("sekret-key-1"), big).await.unwrap()).await,
        (413, 3)
    );
    // (the key's one request a second is spent: the next is limited)
    assert_eq!(
        code(post(Some("sekret-key-1"), b"{}".to_vec()).await.unwrap()).await,
        (429, 8)
    );
}
