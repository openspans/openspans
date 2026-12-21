//! `/v1/logs` over HTTP and gRPC: log records go to the destinations that opt in, and only those.
use crate::support::*;
use otlp::{Log, Value};

fn log(note: &str) -> Log {
    Log {
        time_ns: 5,
        severity_number: 9,
        body: Value::Str(note.into()),
        resource: vec![("service.name".to_string(), Value::Str("acceptance".into()))].into(),
        ..Log::default()
    }
}

async fn setup() -> (Router, Destination, Destination) {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let r = Router::spawn(|p| p.config(&format!(
        "destinations:\n  a: {{url: {}, allow_private: true, logs: true}}\n  b: {{url: {}, allow_private: true}}\nrouting: {{default: {{to: [a, b]}}}}\n", a.url(), b.url()))).await;
    (r, a, b)
}

/// Log records over OTLP/HTTP (protobuf and JSON) and gRPC reach the opted-in destination, once each, and are counted.
#[tokio::test]
async fn logs_reach_only_the_destinations_that_opt_in() {
    let (router, a, b) = setup().await;
    let r = router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[log("http")]),
        )
        .await;
    assert_eq!(r.status(), 200);
    let json = serde_json::json!({"resourceLogs": [{"scopeLogs": [{"logRecords": [{"timeUnixNano": "7", "body": {"stringValue": "json"}}]}]}]});
    let r = router
        .post_to(
            "/v1/logs",
            "application/json",
            &[],
            serde_json::to_vec(&json).unwrap(),
        )
        .await;
    assert_eq!(
        (r.status().as_u16(), r.text().await.unwrap()),
        (200, "{}".to_string())
    );
    let r = grpc_call(
        router.ports.grpc,
        LOGS_EXPORT,
        &[],
        None,
        &otlp::encode_logs(&[log("grpc")]),
    )
    .await;
    assert_eq!(r.status, "0");
    wait_until("three logs", || a.logs.lock().unwrap().len() == 3).await;
    let mut bodies: Vec<_> = a
        .logs
        .lock()
        .unwrap()
        .iter()
        .map(|l| l.body.clone())
        .collect();
    bodies.sort_by_key(|v| format!("{v:?}"));
    assert_eq!(
        bodies,
        [
            Value::Str("grpc".into()),
            Value::Str("http".into()),
            Value::Str("json".into())
        ]
    );
    assert!(a.seen.lock().unwrap().iter().all(|(p, _)| p == "/v1/logs"));
    assert_eq!(
        b.received() + b.logs.lock().unwrap().len(),
        0,
        "b never opted in"
    );
    assert_eq!(*b.requests.lock().unwrap(), 0);
    router
        .wait_metric(
            "router_logs_total{destination=\"a\",outcome=\"delivered\"}",
            3,
        )
        .await;
    router
        .wait_metric(
            "router_received_logs_total{receiver=\"otlp_http\",tenant=\"default\"}",
            2,
        )
        .await;
    router
        .wait_metric(
            "router_received_logs_total{receiver=\"otlp_grpc\",tenant=\"default\"}",
            1,
        )
        .await;
}

/// Log records get the destination's transforms: PII patterns and content drop apply to the body
/// and attributes, and the destination still receives the transformed records.
#[tokio::test]
async fn logs_get_the_destinations_transforms() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "transforms:\n  safe: {{redact: {{patterns: [email], content: drop, keep: [note]}}}}\ndestinations:\n  a: {{url: {}, allow_private: true, logs: true}}\nrouting: {{default: {{to: [a], transforms: [safe]}}}}\n",
            a.url()
        ))
    })
    .await;
    let mut l = log("nothing");
    l.body = Value::Str("contact me@x.io".into());
    l.attributes = vec![
        ("note".into(), Value::Str("mail me@x.io".into())),
        ("my.prompt".into(), Value::Str("who is Jane?".into())),
    ];
    let r = router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[l]),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("the log", || a.logs.lock().unwrap().len() == 1).await;
    let got = a.logs.lock().unwrap()[0].clone();
    assert_eq!(
        got.body,
        Value::Empty,
        "content drop applies to the log body"
    );
    assert_eq!(
        got.attributes.len(),
        1,
        "an attribute the operator did not list goes"
    );
    let note = got
        .attributes
        .iter()
        .find(|(k, _)| k == "note")
        .map(|(_, v)| v.clone())
        .unwrap();
    assert!(
        matches!(&note, Value::Str(s) if s.contains("[REDACTED]") && !s.contains("me@x.io")),
        "{note:?}"
    );
}

/// Logs are routed by the same rules as spans: a tenant's log records go only to the
/// destinations its routes name.
#[tokio::test]
async fn logs_are_routed_by_rules() {
    let (acme, beta) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "ingest:\n  auth:\n    mode: bearer\n    keys:\n      key-acme: {{tenant: acme}}\n      key-beta: {{tenant: beta}}\ndestinations:\n  a: {{url: {}, allow_private: true, logs: true}}\n  b: {{url: {}, allow_private: true, logs: true}}\nrouting:\n  routes:\n    - name: acme\n      when: {{tenant: acme}}\n      to: [a]\n    - name: beta\n      when: {{tenant: beta}}\n      to: [b]\n",
            acme.url(),
            beta.url()
        ))
    })
    .await;
    for (key, n) in [("key-acme", "from-acme"), ("key-beta", "from-beta")] {
        let r = router
            .post_to(
                "/v1/logs",
                "application/x-protobuf",
                &[("authorization", &format!("Bearer {key}"))],
                otlp::encode_logs(&[log(n)]),
            )
            .await;
        assert_eq!(r.status(), 200);
    }
    wait_until("both logs", || {
        acme.logs.lock().unwrap().len() == 1 && beta.logs.lock().unwrap().len() == 1
    })
    .await;
    assert_eq!(
        acme.logs.lock().unwrap()[0].body,
        Value::Str("from-acme".into())
    );
    assert_eq!(
        beta.logs.lock().unwrap()[0].body,
        Value::Str("from-beta".into())
    );
}

/// A destination that refuses the logs is counted, not retried forever; traces still flow.
#[tokio::test]
async fn a_refused_log_is_counted_and_traces_still_flow() {
    let a = Destination::start(Answer::Status(400)).await;
    let router = Router::spawn(|p| p.config(&format!(
        "destinations:\n  a: {{url: {}, allow_private: true, logs: true}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[log("x")]),
        )
        .await;
    router
        .wait_metric(
            "router_logs_total{destination=\"a\",outcome=\"dropped_4xx\"}",
            1,
        )
        .await;
    assert_eq!(router.send(&[span(1, "t")]).await.status(), 200);
}

#[tokio::test]
async fn unchanged_reload_keeps_the_log_limit() {
    let a = Destination::start(Answer::Slow(2000)).await;
    let r=Router::spawn(|p|p.config(&format!("destinations:\n  a: {{url: {}, allow_private: true, logs: true}}\nrouting: {{default: {{to: [a]}}}}\n",a.url()))).await;
    let send = || {
        r.post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[log("slow")]),
        )
    };
    for _ in 0..8 {
        assert_eq!(send().await.status(), 200);
    }
    wait_until("eight sends", || *a.requests.lock().unwrap() == 8).await;
    r.signal("HUP");
    r.wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    send().await;
    assert_eq!(
        r.metric("router_logs_total{destination=\"a\",outcome=\"dropped_overflow\"}")
            .await,
        Some(1)
    );
    r.wait_metric(
        "router_logs_total{destination=\"a\",outcome=\"delivered\"}",
        8,
    )
    .await;
    send().await;
    wait_until("permit returned", || *a.requests.lock().unwrap() == 9).await;
}

#[tokio::test]
async fn log_deadline_prevents_another_attempt() {
    let a = Destination::start(Answer::RetryAfter).await;
    let r=Router::spawn(|p|p.config(&format!("destinations:\n  a: {{url: {}, allow_private: true, logs: true, retry: {{max_elapsed: 1ms, max_attempts: 2}}}}\nrouting: {{default: {{to: [a]}}}}\n",a.url()))).await;
    r.post_to(
        "/v1/logs",
        "application/x-protobuf",
        &[],
        otlp::encode_logs(&[log("retry")]),
    )
    .await;
    r.wait_metric(
        "router_logs_total{destination=\"a\",outcome=\"dropped_retries\"}",
        1,
    )
    .await;
    assert_eq!(*a.requests.lock().unwrap(), 1);
}
