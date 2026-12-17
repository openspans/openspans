//! Gateway JSON logs posted to `/ingest/{format}` become GenAI spans at the destinations.
use crate::support::*;
use otlp::Value;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/../../tests/fixtures/json_logs/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

fn attr(s: &otlp::Span, k: &str) -> Option<Value> {
    s.attributes
        .iter()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.clone())
}

async fn setup(extra: &str) -> (Router, Destination) {
    let a = Destination::start(Answer::Ok).await;
    let r = Router::spawn(|p| p.config(&format!("{extra}destinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [a]}}}}\n", a.url()))).await;
    (r, a)
}

/// Each gateway's own payload, as it posts it, arrives at a destination as a GenAI span.
#[tokio::test]
async fn each_gateways_payload_arrives_as_a_genai_span() {
    let (router, a) = setup("").await;
    for (format, file) in [
        ("litellm", "litellm.json"),
        ("kong", "kong.json"),
        ("untrace", "untrace.json"),
        ("openrouter", "openrouter.json"),
    ] {
        let r = router
            .post_to(
                &format!("/ingest/{format}"),
                "application/json",
                &[],
                fixture(file),
            )
            .await;
        assert_eq!(r.status(), 200, "{format}");
    }
    wait_until("four spans", || a.received() == 4).await;
    let spans = a.spans.lock().unwrap().clone();
    let by = |model: &str| {
        spans
            .iter()
            .find(|s| attr(s, "gen_ai.request.model") == Some(Value::Str(model.into())))
            .unwrap_or_else(|| panic!("{model}"))
            .clone()
    };
    let litellm = by("gpt-4o-mini");
    assert_eq!(
        attr(&litellm, "gen_ai.provider.name"),
        Some(Value::Str("openai".into()))
    );
    assert_eq!(
        attr(&litellm, "gen_ai.usage.output_tokens"),
        Some(Value::Int(12))
    );
    assert!(
        matches!(attr(&litellm, "gen_ai.input.messages"), Some(Value::Str(m)) if m.contains("capital of France"))
    );
    assert_eq!(
        attr(&by("gpt-4o"), "gen_ai.usage.input_tokens"),
        Some(Value::Int(120))
    );
    assert_eq!(
        attr(&by("claude-3-5-sonnet"), "gen_ai.provider.name"),
        Some(Value::Str("anthropic".into()))
    );
    assert_eq!(by("openai/gpt-4o").name, "chat openai/gpt-4o");
    router
        .wait_metric(
            "router_received_spans_total{receiver=\"json_logs\",tenant=\"default\"}",
            4,
        )
        .await;
}

/// A batch (a JSON array) is one span each; a failed call is an error span.
#[tokio::test]
async fn an_array_of_records_is_many_spans_and_a_failure_is_an_error_span() {
    let (router, a) = setup("").await;
    let r = router
        .post_to(
            "/ingest/litellm",
            "application/json",
            &[],
            fixture("litellm_failure.json"),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("two spans", || a.received() == 2).await;
    let spans = a.spans.lock().unwrap().clone();
    let failed = spans.iter().find(|s| s.status_code == 2).unwrap();
    assert_eq!(
        attr(failed, "error.type"),
        Some(Value::Str("RateLimitError".into()))
    );
}

/// Any other gateway's JSON is mapped by the fields the operator names in config.
#[tokio::test]
async fn a_generic_record_follows_the_operators_field_map() {
    let (router, a) = setup("ingest:\n  json_logs:\n    generic:\n      fields: {id: request_id, timestamp: when, duration_ms: took_ms, provider: llm.vendor, request_model: llm.model, input_tokens: llm.usage.in, output_tokens: llm.usage.out, input: prompt, output: completion, team: team}\n").await;
    let r = router
        .post_to(
            "/ingest/generic",
            "application/json",
            &[],
            fixture("generic.json"),
        )
        .await;
    assert_eq!(r.status(), 200);
    wait_until("the span", || a.received() == 1).await;
    let s = a.spans.lock().unwrap()[0].clone();
    assert_eq!(
        attr(&s, "gen_ai.request.model"),
        Some(Value::Str("mistral-large".into()))
    );
    assert_eq!(attr(&s, "team"), Some(Value::Str("growth".into())));
    assert_eq!(s.end_ns - s.start_ns, 450_000_000);
}

/// Damage is a 400 saying why, nothing is delivered, and the wrong method or path is refused.
#[tokio::test]
async fn a_bad_payload_or_format_is_refused() {
    let (router, a) = setup("").await;
    let r = router
        .post_to(
            "/ingest/litellm",
            "application/json",
            &[],
            b"{ nope".to_vec(),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("not JSON"));
    let r = router
        .post_to("/ingest/nope", "application/json", &[], b"{}".to_vec())
        .await;
    assert_eq!(r.status(), 400);
    assert!(r.text().await.unwrap().contains("litellm"));
    let r = router
        .post_to(
            "/ingest/kong",
            "application/json",
            &[],
            b"{\"request\": {}}".to_vec(),
        )
        .await;
    assert_eq!(r.status(), 400);
    assert_eq!(
        router
            .get(router.ports.otlp, "/ingest/litellm")
            .await
            .status(),
        405
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(a.received(), 0);
}

/// OpenRouter's Broadcast is OTLP/JSON: a span with a bad id is named in `partialSuccess` like at
/// `/v1/traces`, not dropped under a plain `{}`.
#[tokio::test]
async fn a_rejected_openrouter_span_is_named_in_partial_success() {
    let (router, a) = setup("").await;
    let json = serde_json::json!({"resourceSpans": [{"scopeSpans": [{"spans": [
        {"traceId": "01".repeat(16), "spanId": "01".repeat(8), "name": "good"},
        {"traceId": "01".repeat(3), "spanId": "01".repeat(8), "name": "bad"}]}]}]});
    let r = router
        .post_to(
            "/ingest/openrouter",
            "application/json",
            &[],
            serde_json::to_vec(&json).unwrap(),
        )
        .await;
    assert_eq!(r.status(), 200);
    let body: serde_json::Value = serde_json::from_slice(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(body["partialSuccess"]["rejectedSpans"], "1");
    wait_until("the good span", || a.received() == 1).await;
}
