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

/// `content: drop` keeps a log record's content from the destination whether the source puts it
/// in the body or in attributes, as Claude Code and Gemini CLI do; which event it was, and which
/// tool, still arrive.
#[tokio::test]
async fn content_drop_removes_content_attributes_from_log_records() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "transforms:\n  nocontent: {{redact: {{content: drop}}}}\ndestinations:\n  a: {{url: {}, allow_private: true, logs: true}}\nrouting: {{default: {{to: [a], transforms: [nocontent]}}}}\n",
            a.url()
        ))
    })
    .await;
    let record = |kvs: &[(&str, &str)]| Log {
        attributes: (kvs.iter())
            .map(|(k, v)| (k.to_string(), Value::Str(v.to_string())))
            .collect(),
        ..log("SECRET-BODY")
    };
    let logs = [
        // Claude Code, with OTEL_LOG_RAW_API_BODIES, OTEL_LOG_USER_PROMPTS, OTEL_LOG_TOOL_DETAILS
        record(&[
            ("event.name", "api_request_body"),
            (
                "body",
                r#"{"system":"SECRET-1","messages":[{"role":"user","content":"SECRET-2"}]}"#,
            ),
        ]),
        record(&[("event.name", "user_prompt"), ("prompt", "SECRET-3")]),
        record(&[
            ("event.name", "tool_result"),
            ("tool_name", "Bash"),
            ("tool_input", "SECRET-4"),
            ("tool_parameters", r#"{"command":"SECRET-5"}"#),
        ]),
        record(&[("event.name", "api_error"), ("error", "SECRET-6")]),
        // Gemini CLI
        record(&[
            ("event.name", "gemini_cli.tool_call"),
            ("function_name", "read_file"),
            ("function_args", "SECRET-7"),
        ]),
        record(&[
            ("event.name", "gemini_cli.api_response"),
            ("request_text", "SECRET-8"),
            ("response_text", "SECRET-9"),
        ]),
        record(&[
            ("event.name", "gemini_cli.api_error"),
            ("error", "SECRET-10"),
            ("error.message", "SECRET-11"),
        ]),
    ];
    let r = router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&logs),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("the logs", || a.logs.lock().unwrap().len() == logs.len()).await;
    let all = format!("{:?}", a.logs.lock().unwrap());
    assert!(
        !all.contains("SECRET"),
        "content reached the destination: {all}"
    );
    for kept in [
        "api_request_body",
        "gemini_cli.api_error",
        "Bash",
        "read_file",
    ] {
        assert!(all.contains(kept), "{kept} is not content: {all}");
    }
}

/// What Claude Code logs (a tool's output as JSON in a string, a tool's arguments as attributes)
/// reaches a shared tool without the credentials it read and with the code around them as it was,
/// while the team's own copy is whole.
#[tokio::test]
async fn an_agents_log_reaches_a_vendor_without_the_credentials_it_read() {
    let (own, vendor) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "transforms:\n  safe: {{redact: {{patterns: [api_key, private_key, secret, url_password, home_path, ip, phone]}}, rename: {{http.request.header.x-api-key: key}}}}\ndestinations:\n  own: {{url: {}, allow_private: true, logs: true}}\n  vendor: {{url: {}, allow_private: true, logs: true}}\nrouting:\n  routes:\n    - {{name: own, when: {{}}, to: [own]}}\n    - {{name: vendor, when: {{}}, to: [vendor], transforms: [safe]}}\n",
            own.url(),
            vendor.url()
        ))
    })
    .await;
    let mut l = log(
        r#"{"cwd":"/home/pnair/app","command":["mysql","--password","hunter2x"],"stdout":"DB_PASSWORD=hunter2x\nglpat-Zz09Zz09Zz09Zz09Zz09\nDATABASE_URL=postgres://app:Tr0ub4dor@db/app\n@@ -656,7 +656,18 @@ StatusCode::FORBIDDEN from 2001:db8::1","input_cost_per_token":0.000003}"#,
    );
    l.attributes = vec![
        ("db.password".into(), Value::Str("plain words".into())),
        (
            "http.request.header.x-api-key".into(),
            Value::Str("plain words".into()),
        ),
    ];
    let r = router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[l.clone()]),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("both logs", || {
        own.logs.lock().unwrap().len() == 1 && vendor.logs.lock().unwrap().len() == 1
    })
    .await;
    let got = own.logs.lock().unwrap()[0].clone();
    assert_eq!((&got.body, &got.attributes), (&l.body, &l.attributes));
    let got = vendor.logs.lock().unwrap()[0].clone();
    assert_eq!(
        got.body,
        Value::Str(
            r#"{"cwd":"/home/[REDACTED]/app","command":["mysql","--password","[REDACTED]"],"stdout":"DB_PASSWORD=[REDACTED]\n[REDACTED]\nDATABASE_URL=postgres://app:[REDACTED]@db/app\n@@ -656,7 +656,18 @@ StatusCode::FORBIDDEN from [REDACTED]","input_cost_per_token":0.000003}"#
                .into()
        )
    );
    assert_eq!(
        got.attributes,
        [
            ("db.password".to_string(), Value::Str("[REDACTED]".into())),
            // (renamed by the same transform: the name that said so is gone, the value too)
            ("key".to_string(), Value::Str("[REDACTED]".into())),
        ]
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
