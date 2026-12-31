//! Each sink against a fake receiver on a real port: what goes on the wire is what the vendor's
//! API reads. Spans go in through a router built from YAML, as an operator would write it.
#[allow(dead_code)]
mod support;

use hmac::{Hmac, Mac};
use otlp::{Span, Value};
use router::{Config, Metrics, Router};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use support::{Fake, Received, wait_until};

fn span(n: u8, note: &str) -> Span {
    Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: format!("span {n}"),
        start_ns: 1_700_000_000_000_000_000,
        end_ns: 1_700_000_001_000_000_000,
        attributes: vec![
            ("note".into(), Value::Str(note.into())),
            ("gen_ai.request.model".into(), Value::Str("gpt-4o".into())),
        ],
        resource: vec![("service.name".to_string(), Value::Str("svc".into()))].into(),
        ..Span::default()
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Spans sent through a router whose only destination `d` is `fields` (indented lines), then
/// flushed; the fake receiver and the metrics.
async fn deliver(fields: impl Fn(SocketAddr) -> String, spans: Vec<Span>) -> (Fake, Arc<Metrics>) {
    let (fake, addr) = Fake::start().await;
    let text = format!(
        "destinations:\n  d:\n    allow_private: true\n    batch: {{linger: 10ms}}\n    retry: {{max_attempts: 2, max_backoff: 20ms}}\n{}routing: {{default: {{to: [d]}}}}\n",
        fields(addr)
    );
    let metrics = Arc::new(Metrics::default());
    let router = Router::new(&Config::parse(&text, &|_| None).unwrap(), metrics.clone()).unwrap();
    router.ingest_spans(spans).unwrap();
    router.shutdown(Duration::from_secs(5)).await;
    (fake, metrics)
}

fn delivered(m: &Metrics, n: u64) {
    let t = m.render();
    assert!(
        t.contains(&format!(
            "router_spans_total{{destination=\"d\",outcome=\"delivered\"}} {n}"
        )),
        "{t}"
    );
}

/// Why: a destination that reads OTLP/JSON only (or a proxy that logs it) gets what protobuf would carry.
#[tokio::test]
async fn otlp_json_encoding_posts_json() {
    let spans = vec![span(1, "a"), span(2, "b")];
    let (fake, m) = deliver(
        |a| format!("    url: http://{a}/v1/traces\n    encoding: json\n"),
        spans.clone(),
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!(r.header("content-type"), "application/json");
    let got = otlp::decode_json::<Span>(&r.plain()).unwrap().records;
    assert_eq!(got, spans);
    delivered(&m, 2);
}

/// Why: a webhook's receiver trusts a request only if its signature is right: HMAC-SHA256 of
/// "t.body" under the shared secret, with the time in the header; the method and headers are the
/// operator's.
#[tokio::test]
async fn a_webhook_is_signed_and_uses_its_method_format_and_headers() {
    let (fake, m) = deliver(
        |a| format!("    kind: webhook\n    url: http://{a}/hook\n    method: PUT\n    format: canonical\n    signing_secret: s3cret\n    headers: {{x-team: obs}}\n"),
        vec![span(1, "a")],
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!((r.method.as_str(), r.path.as_str()), ("PUT", "/hook"));
    assert_eq!(r.header("x-team"), "obs");
    assert_eq!(r.json()["spans"][0]["attributes"]["note"], "a");
    let sig = r.header("x-router-signature");
    let (t, v1) = sig.strip_prefix("t=").unwrap().split_once(",v1=").unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(b"s3cret").unwrap();
    mac.update(format!("{t}.").as_bytes());
    mac.update(&r.body);
    assert_eq!(v1, hex(&mac.finalize().into_bytes()));
    let age = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - t.parse::<u64>().unwrap();
    assert!(age < 30);
    delivered(&m, 1);
    // (the default format is OTLP/JSON, unsigned without a secret)
    let (fake, _) = deliver(
        |a| format!("    kind: webhook\n    url: http://{a}/\n"),
        vec![span(1, "a")],
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!(
        (r.method.as_str(), r.header("x-router-signature")),
        ("POST", "")
    );
    assert_eq!(otlp::decode_json::<Span>(&r.body).unwrap().records.len(), 1);
}

/// Why: with gzip on, the receiver gets compressed bytes: the signature must cover those bytes,
/// not the decompressed body.
#[tokio::test]
async fn a_gzipped_webhook_signature_covers_the_bytes_on_the_wire() {
    let (fake, m) = deliver(
        |a| format!("    kind: webhook\n    url: http://{a}/hook\n    format: canonical\n    signing_secret: s3cret\n    gzip: true\n"),
        vec![span(1, "a")],
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!(r.header("content-encoding"), "gzip");
    let sig = r.header("x-router-signature");
    let (t, v1) = sig.strip_prefix("t=").unwrap().split_once(",v1=").unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(b"s3cret").unwrap();
    mac.update(format!("{t}.").as_bytes());
    mac.update(&r.body);
    assert_eq!(v1, hex(&mac.finalize().into_bytes()));
    delivered(&m, 1);
}

/// Why: Slack, Discord and PagerDuty take one message per request: a span is a request, and each is counted.
#[tokio::test]
async fn chat_and_paging_presets_send_a_message_per_span() {
    let mut bad = span(2, "b");
    bad.status_code = 2;
    bad.status_message = "boom".into();
    let spans = vec![span(1, "a"), bad];
    let (slack, m) = deliver(
        |a| format!("    preset: slack\n    url: http://{a}/services/T/B/x\n"),
        spans.clone(),
    )
    .await;
    let msgs: Vec<_> = slack
        .all()
        .iter()
        .map(|r| r.json()["text"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(msgs.len(), 2);
    assert!(
        msgs.iter()
            .any(|t| t.starts_with("ERROR") && t.contains("boom"))
    );
    assert!(
        slack
            .all()
            .iter()
            .all(|r| r.path == "/services/T/B/x" && r.header("content-encoding").is_empty())
    );
    delivered(&m, 2);
    let (discord, _) = deliver(
        |a| format!("    preset: discord\n    url: http://{a}/api/webhooks/1/x\n"),
        spans.clone(),
    )
    .await;
    assert_eq!(discord.count(), 2);
    assert!(discord.all()[0].json()["content"].is_string());
    let (pd, _) = deliver(
        |a| format!("    preset: pagerduty\n    url: http://{a}\n    routing_key: rk123\n"),
        spans,
    )
    .await;
    let r = &pd.all()[0];
    assert_eq!(r.path, "/v2/enqueue");
    let j = r.json();
    assert_eq!(
        (j["routing_key"].as_str(), j["event_action"].as_str()),
        (Some("rk123"), Some("trigger"))
    );
    assert!(j["payload"]["summary"].is_string());
}

/// Why: the rows must load into the collector's `otel_traces` table through ClickHouse's HTTP interface.
#[tokio::test]
async fn clickhouse_inserts_json_each_row() {
    let (fake, m) = deliver(
        |a| format!("    kind: clickhouse\n    url: http://{a}\n    database: otel\n    user: u\n    password: p\n    gzip: false\n"),
        vec![span(1, "a"), span(2, "b")],
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!(r.method, "POST");
    assert_eq!(
        r.query,
        "query=INSERT+INTO+otel.otel_traces+FORMAT+JSONEachRow"
    );
    assert_eq!(
        (r.header("x-clickhouse-user"), r.header("x-clickhouse-key")),
        ("u", "p")
    );
    let rows: Vec<serde_json::Value> = r
        .text()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["SpanAttributes"]["note"], "a");
    assert_eq!(rows[1]["TraceId"], "02".repeat(16));
    delivered(&m, 2);
}

/// Why: `_bulk` wants an action line before each document, and a newline at the end; OpenSearch is the same.
#[tokio::test]
async fn elasticsearch_and_opensearch_bulk() {
    for kind in ["elasticsearch", "opensearch"] {
        let (fake, m) = deliver(
            |a| format!("    kind: {kind}\n    url: http://{a}/es\n    index: llm-{{date}}\n    api_key: abc\n"),
            vec![span(1, "a"), span(2, "b")],
        )
        .await;
        let r = &fake.all()[0];
        assert_eq!(
            (r.path.as_str(), r.header("authorization")),
            ("/es/_bulk", "ApiKey abc")
        );
        assert_eq!(r.header("content-type"), "application/x-ndjson");
        let text = r.text();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["index"]["_index"], "llm-2023.11.14");
        assert_eq!(lines[3]["attributes"]["note"], "b");
        delivered(&m, 2);
    }
}

/// Why: PostHog's capture API takes `$ai_generation` events in a batch with the project key in the body.
#[tokio::test]
async fn posthog_captures_ai_generation_events() {
    let (fake, m) = deliver(
        |a| format!("    kind: posthog\n    host: http://{a}\n    api_key: phc_x\n"),
        vec![span(1, "a")],
    )
    .await;
    let r = &fake.all()[0];
    assert_eq!(r.path, "/batch/");
    let j = r.json();
    assert_eq!(j["api_key"], "phc_x");
    assert_eq!(j["batch"][0]["event"], "$ai_generation");
    assert_eq!(j["batch"][0]["properties"]["$ai_model"], "gpt-4o");
    delivered(&m, 1);
}

/// Why: an S3-compatible store accepts an object only with a valid SigV4 signature, at the key the
/// template says; the object is NDJSON, gzipped if asked.
#[tokio::test]
async fn s3_puts_a_signed_ndjson_object() {
    for gzip in [false, true] {
        let (fake, m) = deliver(
            |a| format!("    kind: s3\n    bucket: traces\n    endpoint: http://{a}\n    prefix: llm\n    region: auto\n    access_key: AKID\n    secret_key: SECRET\n    gzip: {gzip}\n"),
            vec![span(1, "a"), span(2, "b")],
        )
        .await;
        let r: &Received = &fake.all()[0];
        assert_eq!(r.method, "PUT");
        let ext = if gzip { ".ndjson.gz" } else { ".ndjson" };
        assert!(
            r.path.starts_with("/traces/llm/20") && r.path.ends_with(ext),
            "{}",
            r.path
        );
        assert_eq!(r.path.matches('/').count(), 5, "{}", r.path);
        assert_eq!(
            r.header("x-amz-content-sha256"),
            hex(&Sha256::digest(&r.body))
        );
        let want = router::sink::s3::authorization(
            "PUT",
            &r.path,
            "",
            &[
                ("host", r.header("host")),
                ("x-amz-content-sha256", r.header("x-amz-content-sha256")),
                ("x-amz-date", r.header("x-amz-date")),
            ],
            r.header("x-amz-content-sha256"),
            "auto",
            ("AKID", "SECRET"),
            r.header("x-amz-date"),
        );
        assert_eq!(r.header("authorization"), want);
        assert_eq!(r.header("content-encoding"), if gzip { "gzip" } else { "" });
        let lines: Vec<serde_json::Value> = r
            .text()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[1]["attributes"]["note"], "b");
        delivered(&m, 2);
    }
}

/// Why: an endpoint with a path prefix (a gateway in front of MinIO) must have it in the request
/// path and in the signed canonical URI, or the store answers 403; and the object's day and hour
/// are the batch's (its first span's), so a retry across an hour boundary overwrites one object.
#[tokio::test]
async fn s3_signs_the_endpoints_path_and_keys_by_the_batch() {
    let (fake, _) = deliver(
        |a| format!("    kind: s3\n    bucket: traces\n    endpoint: http://{a}/minio/\n    prefix: llm\n    access_key: AKID\n    secret_key: SECRET\n"),
        vec![span(1, "a")],
    )
    .await;
    let r: &Received = &fake.all()[0];
    assert!(
        r.path.starts_with("/minio/traces/llm/2023-11-14/22/"),
        "{}",
        r.path
    );
    let want = router::sink::s3::authorization(
        "PUT",
        &r.path,
        "",
        &[
            ("host", r.header("host")),
            ("x-amz-content-sha256", r.header("x-amz-content-sha256")),
            ("x-amz-date", r.header("x-amz-date")),
        ],
        r.header("x-amz-content-sha256"),
        "us-east-1",
        ("AKID", "SECRET"),
        r.header("x-amz-date"),
    );
    assert_eq!(r.header("authorization"), want);
}

/// Why: the file sink is where an operator asks for a disk write (a dead letter, a debug trail),
/// and it writes what was routed to it, whole.
#[tokio::test]
async fn the_file_sink_appends_ndjson() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.ndjson");
    let text = format!(
        "destinations:\n  d: {{kind: file, path: {}}}\nrouting: {{default: {{to: [d]}}}}\n",
        path.display()
    );
    let metrics = Arc::new(Metrics::default());
    let router = Router::new(&Config::parse(&text, &|_| None).unwrap(), metrics.clone()).unwrap();
    router
        .ingest_spans(vec![span(1, "a"), span(2, "b")])
        .unwrap();
    router.shutdown(Duration::from_secs(5)).await;
    let written = std::fs::read_to_string(&path).unwrap();
    assert_eq!(written.lines().count(), 2);
    assert!(written.contains("\"note\":\"b\""));
    delivered(&metrics, 2);
}

/// Why: a destination with a body limit (New Relic's 1 MB) gets a big batch as several requests
/// that each fit, and every span arrives once.
#[tokio::test]
async fn a_batch_over_max_body_is_split_into_requests_that_fit() {
    let spans: Vec<Span> = (0..40u8)
        .map(|n| {
            let mut s = span(n, &"x".repeat(300));
            s.name = format!("span {n}");
            s
        })
        .collect();
    let (fake, m) = deliver(
        |a| format!("    url: http://{a}/v1/traces\n    gzip: false\n    max_body: 3000\n    batch: {{linger: 200ms, max_spans: 100}}\n"),
        spans,
    )
    .await;
    let reqs = fake.all();
    assert!(reqs.len() >= 5, "{}", reqs.len());
    let mut ids = vec![];
    for r in &reqs {
        assert!(r.body.len() <= 3000, "{}", r.body.len());
        ids.extend(r.spans().iter().map(|s| s.trace_id[0]));
    }
    ids.sort_unstable();
    assert_eq!(ids, (0..40).collect::<Vec<u8>>());
    delivered(&m, 40);
    assert!(
        m.render()
            .contains("router_split_requests_total{destination=\"d\"}")
    );
}

/// Why: a span over the body limit alone is sent alone; the destination refuses it, and it is counted.
#[tokio::test]
async fn a_single_span_over_the_limit_is_sent_alone_and_counted_if_refused() {
    let (fake, addr) = Fake::start().await;
    fake.answers.lock().unwrap().push_back((413, None));
    let text = format!(
        "destinations:\n  d: {{url: 'http://{addr}/v1/traces', allow_private: true, gzip: false, max_body: 200, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [d]}}}}\n"
    );
    let m = Arc::new(Metrics::default());
    let router = Router::new(&Config::parse(&text, &|_| None).unwrap(), m.clone()).unwrap();
    router
        .ingest_spans(vec![span(1, &"y".repeat(2000))])
        .unwrap();
    router.shutdown(Duration::from_secs(5)).await;
    assert_eq!(fake.count(), 1);
    assert!(
        m.render().contains("outcome=\"dropped_4xx\"} 1"),
        "{}",
        m.render()
    );
}

/// Why: every OTLP preset must put its credentials where its vendor reads them: its path, and each
/// header it names, on the wire; a field's value never in the url.
#[tokio::test]
async fn every_otlp_preset_speaks_on_the_wire() {
    for p in router::sink::presets().iter().filter(|p| p.kind == "otlp") {
        let (fake, addr) = Fake::start().await;
        let mut j = serde_json::json!({"preset": p.name, "url": format!("http://{addr}"), "allow_private": true,
            "batch": {"linger": "10ms"}});
        for f in p.required {
            if *f != "url" {
                j[*f] = format!("{}-v", f.replace('_', "-")).into();
            }
        }
        let text = format!("destinations:\n  d: {j}\nrouting: {{default: {{to: [d]}}}}\n");
        let cfg = Config::parse(&text, &|_| None).unwrap_or_else(|e| panic!("{}: {e:#}", p.name));
        let want = cfg.destinations["d"].target().unwrap();
        let m = Arc::new(Metrics::default());
        let router = Router::new(&cfg, m.clone()).unwrap();
        router.ingest_spans(vec![span(1, "a")]).unwrap();
        router.shutdown(Duration::from_secs(5)).await;
        let r = &fake.all()[0];
        assert!(
            want.url.ends_with(&r.path),
            "{}: {} vs {}",
            p.name,
            want.url,
            r.path
        );
        for (k, v) in &want.headers {
            assert_eq!(r.header(k), v.expose(), "{}: {k}", p.name);
        }
        let content_type = match p.encoding {
            router::sink::Encoding::Json => "application/json",
            router::sink::Encoding::Protobuf => "application/x-protobuf",
        };
        assert_eq!(r.header("content-type"), content_type, "{}", p.name);
        assert_eq!(r.spans().len(), 1, "{}", p.name);
        delivered(&m, 1);
    }
}

/// Why: Raindrop makes AI Events of spans in the GenAI 1.37 shape, so `preset: raindrop` maps an
/// OpenInference call into it without a `map:`, sends the write key from the environment as a
/// Bearer token, and passes a span that is no LLM call as it is.
#[tokio::test]
async fn raindrop_gets_genai_1_37_spans_and_its_write_key() {
    let (fake, addr) = Fake::start().await;
    let text = format!(
        "destinations:\n  d:\n    preset: raindrop\n    api_key: ${{env:RAINDROP_WRITE_KEY}}\n    url: http://{addr}\n    allow_private: true\n    batch: {{linger: 10ms}}\nrouting: {{default: {{to: [d]}}}}\n"
    );
    let env = |n: &str| (n == "RAINDROP_WRITE_KEY").then(|| "rk-test".to_string());
    let m = Arc::new(Metrics::default());
    let router = Router::new(&Config::parse(&text, &env).unwrap(), m.clone()).unwrap();
    let mut call = span(1, "call");
    call.attributes = [
        ("openinference.span.kind", "LLM"),
        ("llm.provider", "openai"),
        ("llm.model_name", "gpt-4o"),
        ("llm.input_messages.0.message.role", "user"),
        ("llm.input_messages.0.message.content", "Where is my order?"),
        ("llm.output_messages.0.message.role", "assistant"),
        ("llm.output_messages.0.message.content", "It ships today."),
    ]
    .map(|(k, v)| (k.to_string(), Value::Str(v.into())))
    .to_vec();
    call.attributes
        .push(("llm.token_count.prompt".into(), Value::Int(12)));
    let plain = span(2, "GET /health");
    router.ingest_spans(vec![call, plain.clone()]).unwrap();
    router.shutdown(Duration::from_secs(5)).await;
    let r = &fake.all()[0];
    assert_eq!(r.path, "/v1/traces");
    assert_eq!(r.header("authorization"), "Bearer rk-test");
    assert_eq!(r.header("content-type"), "application/x-protobuf");
    let spans = r.spans();
    let attr = |k: &str| {
        (spans[0].attributes.iter())
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(attr("gen_ai.system"), Some(Value::Str("openai".into())));
    assert_eq!(attr("gen_ai.usage.input_tokens"), Some(Value::Int(12)));
    assert_eq!(
        attr("gen_ai.input.messages"),
        Some(Value::Str(
            r#"[{"parts":[{"content":"Where is my order?","type":"text"}],"role":"user"}]"#.into()
        ))
    );
    assert_eq!(spans[1].attributes, plain.attributes);
    delivered(&m, 2);
}

/// Why: a destination's 429 with `Retry-After` as an HTTP-date is waited for, then the batch is sent again.
#[tokio::test]
async fn retry_after_in_seconds_is_waited_for() {
    let (fake, addr) = Fake::start().await;
    fake.answers.lock().unwrap().push_back((429, Some(1)));
    let text = format!(
        "destinations:\n  d: {{url: 'http://{addr}/v1/traces', allow_private: true, batch: {{linger: 10ms}}, retry: {{max_backoff: 5s}}}}\nrouting: {{default: {{to: [d]}}}}\n"
    );
    let m = Arc::new(Metrics::default());
    let router = Router::new(&Config::parse(&text, &|_| None).unwrap(), m.clone()).unwrap();
    let start = std::time::Instant::now();
    router.ingest_spans(vec![span(1, "a")]).unwrap();
    wait_until("the retry", || fake.count() == 2).await;
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
    router.shutdown(Duration::from_secs(5)).await;
}

#[cfg(feature = "nats")]
mod nats {
    use super::*;
    use std::sync::Mutex;
    type Published = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    /// A NATS server that takes publishes: (subject, payload) of each.
    async fn fake() -> (SocketAddr, Published) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let got: Published = Arc::default();
        let seen = got.clone();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let (r, mut w) = s.into_split();
            let mut r = BufReader::new(r);
            let info = r#"{"server_id":"x","server_name":"x","version":"2.10.0","proto":1,"host":"127.0.0.1","port":4222,"headers":true,"max_payload":1048576}"#;
            w.write_all(format!("INFO {info}\r\n").as_bytes())
                .await
                .unwrap();
            let mut line = String::new();
            while r.read_line(&mut line).await.unwrap_or(0) > 0 {
                let l = line.trim_end().to_string();
                line.clear();
                if l == "PING" {
                    w.write_all(b"PONG\r\n").await.unwrap();
                } else if let Some(rest) = l.strip_prefix("PUB ") {
                    let parts: Vec<&str> = rest.split(' ').collect();
                    let len: usize = parts.last().unwrap().parse().unwrap();
                    let mut payload = vec![0; len + 2];
                    r.read_exact(&mut payload).await.unwrap();
                    payload.truncate(len);
                    seen.lock().unwrap().push((parts[0].to_string(), payload));
                }
            }
        });
        (addr, got)
    }

    /// Why: a NATS consumer subscribes to a subject of its own and decodes OTLP from the payload.
    #[tokio::test]
    async fn nats_publishes_a_message_per_span_on_the_templated_subject() {
        let (addr, got) = fake().await;
        let text = format!(
            "destinations:\n  d: {{kind: nats, servers: 'nats://{addr}', allow_private: true, subject: 'llm.{{service}}', batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [d]}}}}\n"
        );
        let m = Arc::new(Metrics::default());
        let router = Router::new(&Config::parse(&text, &|_| None).unwrap(), m.clone()).unwrap();
        router
            .ingest_spans(vec![span(1, "a"), span(2, "b")])
            .unwrap();
        router.shutdown(Duration::from_secs(5)).await;
        wait_until("both messages", || got.lock().unwrap().len() == 2).await;
        let got = got.lock().unwrap();
        assert_eq!(got[0].0, "llm.svc");
        assert_eq!(
            otlp::decode_protobuf::<Span>(&got[1].1).unwrap().records,
            [span(2, "b")]
        );
        delivered(&m, 2);
    }
}
