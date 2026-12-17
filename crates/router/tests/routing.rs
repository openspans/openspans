//! Routing, transforms and mappings through a `Router` built from YAML, delivering over real
//! HTTP to fake receivers.
#[allow(dead_code)]
mod support;

use otlp::{Span, Value};
use router::{Config, Metrics, Router};
use std::sync::Arc;
use std::time::Duration;
use support::{Fake, wait_until};

fn llm(n: u8, model: &str, env: &str, note: &str) -> Span {
    let s = |v: &str| Value::Str(v.into());
    Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: "chat".into(),
        start_ns: 1,
        end_ns: 2_000_000,
        attributes: vec![
            ("gen_ai.operation.name".into(), s("chat")),
            ("gen_ai.request.model".into(), s(model)),
            ("gen_ai.usage.input_tokens".into(), Value::Int(1_000_000)),
            ("gen_ai.usage.output_tokens".into(), Value::Int(0)),
            ("gen_ai.prompt.0.role".into(), s("user")),
            ("gen_ai.prompt.0.content".into(), s(note)),
        ],
        resource: vec![("deployment.environment".to_string(), s(env))].into(),
        ..Span::default()
    }
}

async fn setup(map: &str, rest: &str) -> (Router, Arc<Metrics>, Fake, Fake) {
    let ((a, aa), (b, bb)) = (Fake::start().await, Fake::start().await);
    let text = format!(
        "destinations:\n  a: {{url: 'http://{aa}/v1/traces', allow_private: true, batch: {{linger: 10ms}}, map: {map}}}\n  b: {{url: 'http://{bb}/v1/traces', allow_private: true, batch: {{linger: 10ms}}}}\n{rest}"
    );
    let cfg = Config::parse(&text, &|_| None).unwrap();
    let m = Arc::new(Metrics::default());
    (Router::new(&cfg, m.clone()).unwrap(), m, a, b)
}

fn attr(s: &Span, k: &str) -> Option<Value> {
    s.attributes
        .iter()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.clone())
}

/// Why: the whole feature set from YAML at once: a condition on the normalized model and the
/// environment picks the route, the destination's `map` reshapes the span for it, an enriching
/// and redacting transform acts only on its own route, and the counters say where each span went.
#[tokio::test]
async fn conditions_transforms_and_maps_act_per_route_and_destination() {
    let (r, m, a, b) = setup(
        "langfuse",
        "transforms:\n  safe: {redact: {patterns: [email]}, enrich: {cost: true, tenant: acme}}\nrouting:\n  routes:\n    - {name: gpt-prod, when: {model: 'gpt-*', environment: production}, transforms: [safe], to: [a]}\n    - {name: everything, to: [b]}\n",
    )
    .await;
    r.ingest_spans(vec![
        llm(1, "gpt-4o", "production", "mail me@x.io"),
        llm(2, "gpt-4o", "staging", "plain"),
    ])
    .unwrap();
    wait_until("delivery", || a.count() >= 1 && b.count() >= 1).await;
    r.shutdown(Duration::from_secs(2)).await;
    let (got_a, got_b) = (
        a.requests.lock().unwrap()[0].spans(),
        b.requests.lock().unwrap()[0].spans(),
    );
    assert_eq!(got_a.len(), 1, "staging does not match the route");
    let s = &got_a[0];
    assert_eq!(attr(s, "gen_ai.usage.cost"), Some(Value::Double(2.5)));
    assert_eq!(attr(s, "router.tenant"), Some(Value::Str("acme".into())));
    assert_eq!(
        attr(s, "langfuse.observation.type"),
        Some(Value::Str("generation".into())),
        "a's map"
    );
    assert_eq!(
        attr(s, "langfuse.observation.input"),
        Some(Value::Str(
            r#"[{"content":"mail [REDACTED]","role":"user"}]"#.into()
        )),
        "redacted before mapped"
    );
    assert!(attr(s, "gen_ai.prompt.0.content").is_none());
    assert_eq!(got_b.len(), 2);
    assert_eq!(
        attr(&got_b[0], "gen_ai.prompt.0.content"),
        Some(Value::Str("mail me@x.io".into())),
        "b gets the span as sent"
    );
    assert!(attr(&got_b[0], "langfuse.observation.type").is_none());
    let t = m.render();
    assert!(
        t.contains("router_spans_total{destination=\"a\",outcome=\"delivered\"} 1"),
        "{t}"
    );
    assert!(
        t.contains("router_spans_total{destination=\"b\",outcome=\"delivered\"} 2"),
        "{t}"
    );
}

/// Why: a destination whose mapping filters a span counts it as filtered, and a route whose
/// budget is spent counts the rest: nothing is lost silently.
#[tokio::test]
async fn filtered_and_over_budget_spans_are_counted() {
    let (r, m, a, b) = setup(
        "genai_only",
        "routing:\n  routes:\n    - {name: capped, budget: {cost_usd_per_day: 2.0}, to: [b]}\n    - {name: only-genai, to: [a]}\n",
    )
    .await;
    let plain = Span {
        trace_id: [9; 16],
        name: "GET /".into(),
        ..Span::default()
    };
    // (1M gpt-4o input tokens are 2.5 USD: the first span spends the budget, so the other two
    // are over it)
    r.ingest_spans(vec![
        llm(1, "gpt-4o", "p", "x"),
        llm(2, "gpt-4o", "p", "y"),
        plain,
    ])
    .unwrap();
    wait_until("delivery", || a.count() >= 1 && b.count() >= 1).await;
    r.shutdown(Duration::from_secs(2)).await;
    let t = m.render();
    assert!(
        t.contains("router_spans_total{destination=\"b\",outcome=\"delivered\"} 1"),
        "{t}"
    );
    assert!(
        t.contains("router_spans_total{destination=\"b\",outcome=\"filtered\"} 2"),
        "{t}"
    );
    assert!(
        t.contains("router_spans_total{destination=\"a\",outcome=\"delivered\"} 2"),
        "{t}"
    );
    assert!(
        t.contains("router_spans_total{destination=\"a\",outcome=\"filtered\"} 1"),
        "{t}"
    );
}

/// Why: a config that would hash with two keys to one destination is refused at load.
#[test]
fn a_config_with_two_hash_keys_for_one_destination_is_refused() {
    let text = "destinations:\n  a: {url: 'https://x.example.com'}\ntransforms:\n  h1: {redact: {patterns: [email], with: hash, key: k1}}\n  h2: {redact: {patterns: [phone], with: hash, key: k2}}\nrouting:\n  routes:\n    - {name: x, to: [a], transforms: [h1, h2]}\n";
    let e = Config::parse(text, &|_| None).unwrap_err();
    assert!(format!("{e:#}").contains("different keys"), "{e:#}");
}

/// Why: a route can pick out Pi's tool calls by convention and tool name, and nothing else of
/// the trace.
#[tokio::test]
async fn a_route_matches_pi_tool_spans_by_convention_and_tool_name() {
    let (r, _m, a, b) = setup(
        "none",
        "routing:\n  mode: first\n  routes:\n    - {name: pi-bash, when: {genai.convention: pi, genai.tool_name: bash}, to: [a]}\n    - {name: rest, to: [b]}\n",
    )
    .await;
    let pi = |n: u8, name: &str, k: &str, v: &str| Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: name.into(),
        attributes: vec![(k.into(), Value::Str(v.into()))],
        ..Span::default()
    };
    r.ingest_spans(vec![
        pi(1, "pi.coding.tool", "tool.name", "bash"),
        pi(2, "pi.coding.tool", "tool.name", "read"),
        pi(3, "pi.coding.model", "model", "claude-sonnet-4-5"),
    ])
    .unwrap();
    wait_until("delivery", || a.count() >= 1 && b.count() >= 1).await;
    r.shutdown(Duration::from_secs(2)).await;
    let got_a = a.requests.lock().unwrap()[0].spans();
    assert_eq!(got_a.len(), 1);
    assert_eq!(got_a[0].name, "pi.coding.tool");
    assert_eq!(
        attr(&got_a[0], "tool.name"),
        Some(Value::Str("bash".into()))
    );
    let n: usize = b
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.spans().len())
        .sum();
    assert_eq!(n, 2, "the other tool and the model span go to rest");
}
