//! Who may send: keys, tenants, networks and rates, and what the router stamps on a sender's spans.
use crate::support::*;
use otlp::Value;

async fn setup(auth: &str, extra: &str) -> (Router, Destination) {
    let a = Destination::start(Answer::Ok).await;
    let r = Router::spawn(|p| p.config(&format!("ingest:\n{auth}{extra}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    (r, a)
}

async fn send(r: &Router, headers: &[(&str, &str)], n: u8) -> u16 {
    r.post_to(
        "/v1/traces",
        "application/x-protobuf",
        headers,
        otlp::encode_spans(&[span(n, "x")]),
    )
    .await
    .status()
    .as_u16()
}

const BEARER: &str = "  auth:\n    mode: bearer\n    keys:\n      key-acme: {tenant: acme, environment: prod}\n      key-beta: {tenant: beta}\n";

/// No key, a wrong key and a malformed header are 401 (UNAUTHENTICATED over gRPC); a key is let in and nothing else is delivered.
#[tokio::test]
async fn a_request_without_a_known_key_is_unauthenticated() {
    let (router, a) = setup(BEARER, "").await;
    assert_eq!(send(&router, &[], 1).await, 401);
    assert_eq!(
        send(&router, &[("authorization", "Bearer nope")], 2).await,
        401
    );
    assert_eq!(
        send(&router, &[("authorization", "key-acme")], 3).await,
        401
    );
    let r = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[],
        None,
        &otlp::encode_spans(&[span(4, "x")]),
    )
    .await;
    assert_eq!(r.status, "16");
    let r = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[("authorization", "Bearer key-acme")],
        None,
        &otlp::encode_spans(&[span(5, "x")]),
    )
    .await;
    assert_eq!(r.status, "0");
    assert_eq!(
        send(&router, &[("authorization", "Bearer key-beta")], 6).await,
        200
    );
    wait_until("the two good spans", || a.received() == 2).await;
}

/// A key's tenant and environment are stamped on its spans (the span's own environment wins), and the tenant labels the metric.
#[tokio::test]
async fn the_tenant_and_environment_are_stamped_on_the_spans() {
    let (router, a) = setup(BEARER, "").await;
    assert_eq!(
        send(&router, &[("authorization", "Bearer key-acme")], 1).await,
        200
    );
    assert_eq!(
        send(&router, &[("authorization", "Bearer key-beta")], 2).await,
        200
    );
    wait_until("both", || a.received() == 2).await;
    let spans = a.spans.lock().unwrap().clone();
    let res = |n: u8, k: &str| {
        spans
            .iter()
            .find(|s| s.span_id == [n; 8])
            .unwrap()
            .resource
            .iter()
            .find(|(x, _)| x == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(res(1, "router.tenant"), Some(Value::Str("acme".into())));
    assert_eq!(
        res(1, "deployment.environment"),
        Some(Value::Str("prod".into()))
    );
    assert_eq!(res(2, "router.tenant"), Some(Value::Str("beta".into())));
    assert_eq!(res(2, "deployment.environment"), None);
    router
        .wait_metric(
            "router_received_spans_total{receiver=\"otlp_http\",tenant=\"acme\"}",
            1,
        )
        .await;
}

/// A tenant and environment are authenticated metadata: client attributes, resources and
/// `x-router-attr-*` headers cannot spoof them.
#[tokio::test]
async fn a_payload_cannot_spoof_the_tenant_or_environment() {
    let (acme, beta) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "ingest:\n  auth:\n    mode: bearer\n    keys:\n      key-acme: {{tenant: acme, environment: prod}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\n  b: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting:\n  routes:\n    - name: acme-prod\n      when: {{tenant: acme, environment: prod}}\n      to: [a]\n    - name: beta\n      when: {{tenant: beta}}\n      to: [b]\n",
            acme.url(),
            beta.url()
        ))
    })
    .await;
    let mut sp = span(1, "spoof");
    sp.attributes
        .push(("router.tenant".into(), Value::Str("beta".into())));
    sp.attributes.push((
        "deployment.environment".into(),
        Value::Str("staging".into()),
    ));
    sp.resource = vec![
        ("service.name".into(), Value::Str("svc".into())),
        ("router.tenant".into(), Value::Str("beta".into())),
        (
            "deployment.environment".into(),
            Value::Str("staging".into()),
        ),
    ]
    .into();
    let r = router
        .post_to(
            "/v1/traces",
            "application/x-protobuf",
            &[
                ("authorization", "Bearer key-acme"),
                ("x-router-attr-router.tenant", "beta"),
                ("x-router-attr-deployment.environment", "staging"),
                ("x-router-attr-team", "ml"),
            ],
            otlp::encode_spans(&[sp]),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("acme destination", || acme.received() == 1).await;
    assert_eq!(beta.received(), 0, "spoofed tenant routed nowhere else");
    let got = acme.spans.lock().unwrap()[0].clone();
    let res = |k: &str| {
        got.resource
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(res("router.tenant"), Some(Value::Str("acme".into())));
    assert_eq!(
        res("deployment.environment"),
        Some(Value::Str("prod".into()))
    );
    assert!(got.attributes.iter().all(|(k, _)| k != "router.tenant"));
    assert!(
        got.attributes
            .iter()
            .all(|(k, _)| k != "deployment.environment")
    );
    assert!(
        got.attributes
            .iter()
            .any(|(k, v)| k == "team" && *v == Value::Str("ml".into()))
    );
}

/// The same promise over gRPC: the key's tenant and environment win over the payload's and the
/// metadata's (`router.tenant`, `deployment.environment.name`, `x-router-attr-router.tenant`).
#[tokio::test]
async fn a_grpc_payload_cannot_spoof_the_tenant_or_environment() {
    let (acme, beta) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "ingest:\n  auth:\n    mode: bearer\n    keys:\n      key-acme: {{tenant: acme, environment: prod}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\n  b: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting:\n  routes:\n    - name: acme-prod\n      when: {{tenant: acme, environment: prod}}\n      to: [a]\n    - name: beta\n      when: {{tenant: beta}}\n      to: [b]\n",
            acme.url(),
            beta.url()
        ))
    })
    .await;
    let mut sp = span(1, "spoof");
    sp.attributes
        .push(("router.tenant".into(), Value::Str("beta".into())));
    sp.resource = vec![
        ("router.tenant".into(), Value::Str("beta".into())),
        (
            "deployment.environment.name".into(),
            Value::Str("staging".into()),
        ),
    ]
    .into();
    let r = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[
            ("authorization", "Bearer key-acme"),
            ("x-router-attr-router.tenant", "beta"),
        ],
        None,
        &otlp::encode_spans(&[sp]),
    )
    .await;
    assert_eq!(r.status, "0");
    wait_until("acme destination", || acme.received() == 1).await;
    assert_eq!(beta.received(), 0, "spoofed tenant routed nowhere else");
    let got = acme.spans.lock().unwrap()[0].clone();
    let res = |k: &str| {
        got.resource
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(res("router.tenant"), Some(Value::Str("acme".into())));
    assert_eq!(
        res("deployment.environment"),
        Some(Value::Str("prod".into()))
    );
    assert_eq!(res("deployment.environment.name"), None);
    assert!(got.attributes.iter().all(|(k, _)| k != "router.tenant"));
}

/// `header` mode reads `x-router-key` (or the header named), not Authorization.
#[tokio::test]
async fn header_mode_reads_the_router_key_header() {
    let (router, _a) = setup(
        "  auth:\n    mode: header\n    keys: {k1: {tenant: acme}}\n",
        "",
    )
    .await;
    assert_eq!(send(&router, &[("x-router-key", "k1")], 1).await, 200);
    assert_eq!(
        send(&router, &[("authorization", "Bearer k1")], 2).await,
        401
    );
}

/// A key used from an address outside its networks is 403; a rate limit answers 429 with Retry-After.
#[tokio::test]
async fn a_key_is_held_to_its_networks_and_its_rate() {
    let auth = "  auth:\n    mode: bearer\n    keys:\n      far: {tenant: a, allowed_cidrs: ['10.0.0.0/8']}\n      near: {tenant: b, allowed_cidrs: ['127.0.0.0/8', '::1/128']}\n      slow: {tenant: c, rate_limit: {per_second: 1}}\n";
    let (router, _a) = setup(auth, "").await;
    assert_eq!(
        send(&router, &[("authorization", "Bearer far")], 1).await,
        403
    );
    assert_eq!(
        send(&router, &[("authorization", "Bearer near")], 2).await,
        200
    );
    assert_eq!(
        send(&router, &[("authorization", "Bearer slow")], 3).await,
        200
    );
    let r = router
        .post_to(
            "/v1/traces",
            "application/x-protobuf",
            &[("authorization", "Bearer slow")],
            otlp::encode_spans(&[span(4, "x")]),
        )
        .await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "1");
    let g = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[("authorization", "Bearer far")],
        None,
        &otlp::encode_spans(&[span(5, "x")]),
    )
    .await;
    assert_eq!(g.status, "7", "PERMISSION_DENIED");
}

/// `x-router-attr-*` headers become span attributes, and `passthrough_headers` reach the destination with that request's spans only.
#[tokio::test]
async fn request_headers_become_attributes_and_passthrough_headers_reach_the_destination() {
    let (router, a) = setup("  passthrough_headers: [authorization]\n", "").await;
    let h1 = [
        ("authorization", "Bearer vendor-one"),
        ("x-router-attr-team", "ml"),
    ];
    assert_eq!(send(&router, &h1, 1).await, 200);
    wait_until("the first", || a.received() == 1).await;
    assert_eq!(
        send(&router, &[("authorization", "Bearer vendor-two")], 2).await,
        200
    );
    wait_until("the second", || a.received() == 2).await;
    let spans = a.spans.lock().unwrap().clone();
    let first = spans.iter().find(|s| s.span_id == [1; 8]).unwrap();
    assert!(
        first
            .attributes
            .contains(&("team".to_string(), Value::Str("ml".into())))
    );
    let second = spans.iter().find(|s| s.span_id == [2; 8]).unwrap();
    assert!(second.attributes.iter().all(|(k, _)| k != "team"));
    assert_eq!(
        a.header("authorization"),
        ["Bearer vendor-one", "Bearer vendor-two"]
    );
    assert!(
        !router.log().contains("vendor-one"),
        "no header value in the log"
    );
}

/// What a one-click deploy runs: the env-only quick start with `OPENSPANS_KEY`. Spans without
/// the key (HTTP or gRPC) are refused and never reach the destination; each key of the list gets in.
#[tokio::test]
async fn the_quick_start_lets_in_only_openspans_key() {
    let a = Destination::start(Answer::Ok).await;
    let (k1, k2) = ("one-click-key-0123456789", "second-key-0123456789");
    let router = Router::quick_start(&[
        ("OPENSPANS_DESTINATIONS", &format!("a={}", a.url())),
        ("OPENSPANS_KEY", &format!("{k1},{k2}")),
    ])
    .await;
    let (bearer1, bearer2) = (format!("Bearer {k1}"), format!("Bearer {k2}"));
    let body = |n| otlp::encode_spans(&[span(n, "x")]);
    assert_eq!(send(&router, &[], 1).await, 401);
    assert_eq!(
        send(&router, &[("authorization", "Bearer nope")], 2).await,
        401
    );
    let no_key = grpc_call(4317, TRACE_EXPORT, &[], None, &body(3)).await;
    assert_eq!(no_key.status, "16", "UNAUTHENTICATED");
    assert_eq!(send(&router, &[("authorization", &bearer1)], 4).await, 200);
    let keyed = grpc_call(
        4317,
        TRACE_EXPORT,
        &[("authorization", &bearer2)],
        None,
        &body(5),
    )
    .await;
    assert_eq!(keyed.status, "0");
    wait_until("the two good spans", || a.received() == 2).await;
    let got: std::collections::BTreeSet<_> = a
        .spans
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.span_id[0])
        .collect();
    assert_eq!(got, [4, 5].into(), "only the spans sent with a key");
    assert!(!router.log().contains(k1), "no key in the log");
}
