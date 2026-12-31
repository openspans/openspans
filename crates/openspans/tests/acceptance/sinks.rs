//! Where spans go besides OTLP: a webhook, a chat message, ClickHouse, Elasticsearch, PostHog, S3,
//! a file, stdout and the vendors' presets, each as an operator configures it and its receiver sees it.
use crate::support::*;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use sha2::Sha256;
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Statuses to answer, in order, each with a `Retry-After`.
pub type Answers = Arc<Mutex<VecDeque<(u16, Option<u64>)>>>;

/// A request a `Raw` receiver took.
#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub query: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn plain(&self) -> Vec<u8> {
        match self.headers.get("content-encoding").map(String::as_str) {
            Some("gzip") => otlp::gunzip(&self.body, otlp::MAX_REQUEST).unwrap(),
            _ => self.body.clone(),
        }
    }
    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.plain()).unwrap()
    }
    pub fn spans(&self) -> Vec<otlp::Span> {
        let decode = match self.header("content-type") {
            "application/json" => otlp::decode_json,
            _ => otlp::decode_protobuf,
        };
        decode(&self.plain()).unwrap().records
    }
    pub fn header(&self, n: &str) -> &str {
        self.headers.get(n).map_or("", String::as_str)
    }
}

/// A receiver of any HTTP request: it keeps what it is sent and answers as the test says: the
/// statuses queued (then `status`), after `delay`, and only once its `gate` is open.
#[derive(Clone)]
pub struct Raw {
    pub addr: SocketAddr,
    pub got: Arc<Mutex<Vec<Req>>>,
    pub answers: Answers,
    /// Bodies to answer with, in order (then an empty body).
    pub replies: Arc<Mutex<VecDeque<String>>>,
    pub status: Arc<AtomicU64>,
    pub gate: Arc<AtomicBool>,
    pub delay: Arc<AtomicU64>,
    live: Arc<AtomicU64>,
    pub most: Arc<AtomicU64>,
}

impl Raw {
    pub async fn start() -> Raw {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raw = Raw {
            addr: listener.local_addr().unwrap(),
            got: Default::default(),
            answers: Default::default(),
            replies: Default::default(),
            status: Arc::new(AtomicU64::new(200)),
            gate: Arc::new(AtomicBool::new(true)),
            delay: Default::default(),
            live: Default::default(),
            most: Default::default(),
        };
        let state = raw.clone();
        tokio::spawn(async move {
            loop {
                let Ok((s, _)) = listener.accept().await else {
                    return;
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |req: Request<Incoming>| {
                        let state = state.clone();
                        async move {
                            let (parts, body) = req.into_parts();
                            let body = body.collect().await.unwrap().to_bytes().to_vec();
                            let headers = (parts.headers.iter())
                                .map(|(k, v)| {
                                    (k.to_string(), v.to_str().unwrap_or_default().to_string())
                                })
                                .collect();
                            state.got.lock().unwrap().push(Req {
                                method: parts.method.to_string(),
                                path: parts.uri.path().to_string(),
                                query: parts.uri.query().unwrap_or_default().to_string(),
                                headers,
                                body,
                            });
                            let now = state.live.fetch_add(1, Ordering::SeqCst) + 1;
                            state.most.fetch_max(now, Ordering::SeqCst);
                            while !state.gate.load(Ordering::SeqCst) {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                            tokio::time::sleep(Duration::from_millis(
                                state.delay.load(Ordering::SeqCst),
                            ))
                            .await;
                            state.live.fetch_sub(1, Ordering::SeqCst);
                            let (status, after) = state
                                .answers
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or((state.status.load(Ordering::SeqCst) as u16, None));
                            let mut r = Response::builder().status(status);
                            if let Some(a) = after {
                                r = r.header("retry-after", a.to_string());
                            }
                            let reply = state
                                .replies
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_default();
                            Ok::<_, std::convert::Infallible>(
                                r.body(Full::new(Bytes::from(reply))).unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), svc)
                        .await;
                });
            }
        });
        raw
    }

    pub fn base(&self) -> String {
        format!("http://{}", self.addr)
    }
    /// Queue a response body for the next request.
    pub fn reply(&self, body: impl Into<String>) {
        self.replies.lock().unwrap().push_back(body.into());
    }
    pub fn count(&self) -> usize {
        self.got.lock().unwrap().len()
    }
    pub fn all(&self) -> Vec<Req> {
        self.got.lock().unwrap().clone()
    }
    /// The first byte of each span's trace id received, in order (OTLP protobuf).
    pub fn ids(&self) -> Vec<u8> {
        self.all()
            .iter()
            .flat_map(|r| r.spans())
            .map(|s| s.trace_id[0])
            .collect()
    }
}

fn config(p: &Ports, dest: &str) -> String {
    p.config(&format!(
        "destinations:\n  d:\n    allow_private: true\n    batch: {{linger: 20ms}}\n    retry: {{max_attempts: 3, max_backoff: 100ms}}\n{dest}routing: {{default: {{to: [d]}}}}\n"
    ))
}

const DELIVERED: &str = "router_spans_total{destination=\"d\",outcome=\"delivered\"}";

/// A webhook carries a signature its receiver can check, with the method, format and headers asked for.
#[tokio::test]
async fn a_webhook_is_signed_for_its_receiver() {
    let hook = Raw::start().await;
    let url = hook.base();
    let router = Router::spawn(|p| {
        config(p, &format!("    kind: webhook\n    url: {url}/audit\n    method: PUT\n    format: canonical\n    signing_secret: hunter2\n    headers: {{x-team: obs}}\n"))
    })
    .await;
    router.send(&[span(1, "audited")]).await;
    router.wait_metric(DELIVERED, 1).await;
    let r = &hook.all()[0];
    assert_eq!(
        (r.method.as_str(), r.path.as_str(), r.header("x-team")),
        ("PUT", "/audit", "obs")
    );
    assert_eq!(r.json()["spans"][0]["attributes"]["note"], "audited");
    let sig = r.header("x-router-signature");
    let (t, v1) = sig.strip_prefix("t=").unwrap().split_once(",v1=").unwrap();
    let mut mac = Hmac::<Sha256>::new_from_slice(b"hunter2").unwrap();
    mac.update(format!("{t}.").as_bytes());
    mac.update(&r.body);
    let want: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(v1, want);
    assert!(
        !router.log().contains("hunter2"),
        "a secret is never logged"
    );
}

/// A route that matches errors sends a short message per span to chat, not the span.
#[tokio::test]
async fn a_slack_route_gets_a_short_message_per_errored_span() {
    let slack = Raw::start().await;
    let url = slack.base();
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  slack: {{preset: slack, url: '{url}/services/T0/B0/x', allow_private: true, batch: {{linger: 20ms}}}}\nrouting:\n  routes:\n    - {{name: errors, when: {{note: boom}}, to: [slack]}}\n"
        ))
    })
    .await;
    let mut bad = span(2, "boom");
    bad.status_code = 2;
    bad.status_message = "quota exceeded".into();
    router.send(&[span(1, "fine"), bad]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"slack\",outcome=\"delivered\"}",
            1,
        )
        .await;
    let got = slack.all();
    assert_eq!(got.len(), 1, "only the errored span");
    assert_eq!(got[0].path, "/services/T0/B0/x");
    let text = got[0].json()["text"].as_str().unwrap().to_string();
    assert!(
        text.starts_with("ERROR") && text.contains("quota exceeded"),
        "{text}"
    );
}

/// A chat alert behind `content: drop` still says which error it was, by its type, though the
/// message that could quote a prompt is gone.
#[tokio::test]
async fn a_slack_alert_behind_content_drop_names_the_error_type() {
    let slack = Raw::start().await;
    let url = slack.base();
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  slack: {{preset: slack, url: '{url}/services/T0/B0/x', allow_private: true, batch: {{linger: 20ms}}}}\ntransforms:\n  nocontent: {{redact: {{content: drop}}}}\nrouting:\n  routes:\n    - {{name: errors, when: {{error: true}}, to: [slack], transforms: [nocontent]}}\n"
        ))
    })
    .await;
    let mut bad = span(2, "boom");
    bad.status_code = 2;
    bad.status_message = "Invalid arguments for tool refund: SECRET".into();
    bad.events.push(otlp::Event {
        time_ns: 1,
        name: "exception".into(),
        attributes: vec![(
            "exception.type".into(),
            otlp::Value::Str("AI_InvalidToolArgumentsError".into()),
        )],
    });
    router.send(&[bad]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"slack\",outcome=\"delivered\"}",
            1,
        )
        .await;
    let text = slack.all()[0].json()["text"].as_str().unwrap().to_string();
    assert!(
        text.starts_with("ERROR") && text.ends_with("| AI_InvalidToolArgumentsError"),
        "{text}"
    );
    assert!(!text.contains("SECRET"), "{text}");
}

/// ClickHouse takes rows through its HTTP interface into the table the OpenTelemetry collector's exporter makes.
#[tokio::test]
async fn clickhouse_gets_rows_of_the_otel_traces_table() {
    let ch = Raw::start().await;
    let base = ch.base();
    let router = Router::spawn(|p| {
        config(
            p,
            &format!(
                "    kind: clickhouse\n    url: {base}\n    user: default\n    password: pw\n"
            ),
        )
    })
    .await;
    router.send(&[span(1, "a"), span(2, "b")]).await;
    router.wait_metric(DELIVERED, 2).await;
    let r = &ch.all()[0];
    assert_eq!(r.query, "query=INSERT+INTO+otel_traces+FORMAT+JSONEachRow");
    assert_eq!(r.header("x-clickhouse-user"), "default");
    let rows: Vec<serde_json::Value> = String::from_utf8(r.plain())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["ServiceName"], "acceptance");
    assert_eq!(rows[1]["SpanAttributes"]["note"], "b");
}

/// Elasticsearch and OpenSearch take a `_bulk` of NDJSON.
#[tokio::test]
async fn elasticsearch_gets_a_bulk_request() {
    let es = Raw::start().await;
    let base = es.base();
    let router = Router::spawn(|p| config(p, &format!("    kind: elasticsearch\n    url: {base}\n    index: traces-{{date}}\n    api_key: k1\n"))).await;
    router.send(&[span(1, "a")]).await;
    router.wait_metric(DELIVERED, 1).await;
    let r = &es.all()[0];
    assert_eq!(
        (r.path.as_str(), r.header("authorization")),
        ("/_bulk", "ApiKey k1")
    );
    let text = String::from_utf8(r.plain()).unwrap();
    assert_eq!(text.lines().count(), 2);
    assert!(
        text.lines()
            .next()
            .unwrap()
            .contains("\"_index\":\"traces-1970.01.01\""),
        "{text}"
    );
}

/// PostHog takes each LLM call as a `$ai_generation` event.
#[tokio::test]
async fn posthog_gets_ai_generation_events() {
    let ph = Raw::start().await;
    let base = ph.base();
    let router = Router::spawn(|p| {
        config(
            p,
            &format!("    kind: posthog\n    host: {base}\n    api_key: phc_key\n"),
        )
    })
    .await;
    let mut s = span(1, "a");
    s.attributes.push((
        "gen_ai.request.model".into(),
        otlp::Value::Str("gpt-4o".into()),
    ));
    router.send(&[s]).await;
    router.wait_metric(DELIVERED, 1).await;
    let r = &ph.all()[0];
    assert_eq!(r.path, "/batch/");
    let j = r.json();
    assert_eq!(
        (j["api_key"].as_str(), j["batch"][0]["event"].as_str()),
        (Some("phc_key"), Some("$ai_generation"))
    );
    assert_eq!(j["batch"][0]["properties"]["$ai_model"], "gpt-4o");
}

/// An S3-compatible store takes one signed NDJSON object per batch.
#[tokio::test]
async fn s3_gets_an_object_per_batch() {
    let s3 = Raw::start().await;
    let base = s3.base();
    let router = Router::spawn(|p| config(p, &format!("    kind: s3\n    bucket: llm\n    endpoint: {base}\n    prefix: traces\n    access_key: AK\n    secret_key: SK\n"))).await;
    router.send(&[span(1, "a"), span(2, "b")]).await;
    router.wait_metric(DELIVERED, 2).await;
    let r = &s3.all()[0];
    assert_eq!(r.method, "PUT");
    assert!(
        r.path.starts_with("/llm/traces/1970-01-01/00/") && r.path.ends_with(".ndjson"),
        "{}",
        r.path
    );
    assert!(
        r.header("authorization")
            .starts_with("AWS4-HMAC-SHA256 Credential=AK/")
    );
    assert_eq!(String::from_utf8(r.plain()).unwrap().lines().count(), 2);
    assert!(!router.log().contains("SK"), "a secret is never logged");
}

/// S3 rolls up batches arriving within `object_max_age` into one bounded object, answering every
/// batch only when the rolled-up PUT succeeds.
#[tokio::test]
async fn s3_coalesces_batches_into_one_object() {
    let s3 = Raw::start().await;
    let base = s3.base();
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  d:\n    kind: s3\n    bucket: llm\n    endpoint: {base}\n    prefix: traces\n    access_key: AK\n    secret_key: SK\n    allow_private: true\n    object_max_bytes: 1MiB\n    object_max_age: 200ms\n    batch: {{linger: 20ms, max_spans: 1}}\nrouting: {{default: {{to: [d]}}}}\n"
        ))
    })
    .await;
    router.send(&[span(1, "a"), span(2, "b")]).await;
    router.wait_metric(DELIVERED, 2).await;
    let got = s3.all();
    assert_eq!(got.len(), 1, "two delivery batches became one object");
    let body = String::from_utf8(got[0].plain()).unwrap();
    assert_eq!(body.lines().count(), 2, "{body}");
    assert!(body.contains("\"note\":\"a\"") && body.contains("\"note\":\"b\""));
}

/// IRSA: the web identity token is exchanged at STS and the temporary credentials sign the PUT.
#[tokio::test]
async fn s3_web_identity_assumes_the_role_and_puts_with_temporary_credentials() {
    let (sts, s3) = (Raw::start().await, Raw::start().await);
    sts.reply(
        "<AssumeRoleWithWebIdentityResponse><AssumeRoleWithWebIdentityResult><Credentials><AccessKeyId>AKTMP</AccessKeyId><SecretAccessKey>SECRETTMP</SecretAccessKey><SessionToken>TOKENTMP</SessionToken><Expiration>2099-01-01T00:00:00Z</Expiration></Credentials></AssumeRoleWithWebIdentityResult></AssumeRoleWithWebIdentityResponse>",
    );
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    std::fs::write(&token, "jwt-secret").unwrap();
    let (sts_base, s3_base) = (sts.base(), s3.base());
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  d:\n    kind: s3\n    bucket: llm\n    endpoint: {s3_base}\n    prefix: traces\n    region: us-east-1\n    allow_private: true\n    identity: web_identity\n    role_arn: arn:aws:iam::123456789012:role/app\n    token_file: {}\n    sts_endpoint: {sts_base}\n    object_max_bytes: 1\n    batch: {{linger: 20ms}}\nrouting: {{default: {{to: [d]}}}}\n",
            token.display()
        ))
    })
    .await;
    router.send(&[span(1, "archived")]).await;
    router.wait_metric(DELIVERED, 1).await;
    let sts_reqs = sts.all();
    assert_eq!(sts_reqs.len(), 1);
    assert_eq!(sts_reqs[0].method, "POST");
    let body = String::from_utf8_lossy(&sts_reqs[0].body);
    assert!(body.contains("Action=AssumeRoleWithWebIdentity"), "{body}");
    assert!(body.contains("WebIdentityToken=jwt-secret"), "{body}");
    let puts = s3.all();
    assert_eq!(puts.len(), 1);
    assert!(
        puts[0]
            .header("authorization")
            .starts_with("AWS4-HMAC-SHA256 Credential=AKTMP/"),
        "{}",
        puts[0].header("authorization")
    );
    assert_eq!(puts[0].header("x-amz-security-token"), "TOKENTMP");
    assert_eq!(
        String::from_utf8(puts[0].plain()).unwrap().lines().count(),
        1
    );
    let log = router.log();
    assert!(!log.contains("jwt-secret") && !log.contains("SECRETTMP") && !log.contains("TOKENTMP"));
}

/// GKE metadata: the metadata token is fetched with Metadata-Flavor and sent as a Bearer PUT.
#[tokio::test]
async fn s3_gke_metadata_bearer_token_authenticates_the_put() {
    let (meta, s3) = (Raw::start().await, Raw::start().await);
    meta.reply(r#"{"access_token":"gke-token","expires_in":3600}"#);
    let (meta_base, s3_base) = (meta.base(), s3.base());
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  d:\n    kind: s3\n    bucket: llm\n    endpoint: {s3_base}\n    prefix: traces\n    allow_private: true\n    identity: gke_metadata\n    metadata_url: {meta_base}/token\n    object_max_bytes: 1\n    batch: {{linger: 20ms}}\nrouting: {{default: {{to: [d]}}}}\n"
        ))
    })
    .await;
    router.send(&[span(1, "gke")]).await;
    router.wait_metric(DELIVERED, 1).await;
    let metas = meta.all();
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].method, "GET");
    assert_eq!(metas[0].header("metadata-flavor"), "Google");
    let puts = s3.all();
    assert_eq!(puts.len(), 1);
    assert_eq!(puts[0].header("authorization"), "Bearer gke-token");
    assert_eq!(puts[0].header("x-amz-date"), "");
    assert!(!router.log().contains("gke-token"));
}

/// `file` is the one sink that writes disk, where the operator says; `stdout` writes the router's output.
#[tokio::test]
async fn the_file_and_stdout_sinks_write_where_asked() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("spans.ndjson");
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  f: {{kind: file, path: {}, batch: {{linger: 20ms}}}}\n  o: {{kind: stdout, format: ndjson, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [f, o]}}}}\n",
            out.display()
        ))
    })
    .await;
    assert!(
        router.log().contains("stdout writes span content"),
        "{}",
        router.log()
    );
    assert!(
        router.log().contains("file writes span content"),
        "{}",
        router.log()
    );
    router.send(&[span(1, "to disk")]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"f\",outcome=\"delivered\"}",
            1,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"o\",outcome=\"delivered\"}",
            1,
        )
        .await;
    let written = std::fs::read_to_string(&out).unwrap();
    assert!(written.contains("\"note\":\"to disk\""), "{written}");
    assert!(
        router.log().contains("\"note\":\"to disk\""),
        "stdout holds the span"
    );
}

/// Raindrop gets its write key as a Bearer token, the project asked for, and each model span in
/// the GenAI 1.37 shape it makes AI Events of; a span that is no model call reaches it as it was.
#[tokio::test]
async fn raindrop_receives_model_spans_in_genai_1_37_with_its_write_key() {
    let sink = Raw::start().await;
    let base = sink.base();
    let keys = tempfile::tempdir().unwrap();
    let key = write(keys.path(), "raindrop", "rk-secret");
    let router = Router::spawn(|p| {
        config(
            p,
            &format!(
                "    preset: raindrop\n    url: {base}\n    api_key: ${{file:{}}}\n    project: support-prod\n",
                key.display()
            ),
        )
    })
    .await;
    let mut call = span(1, "call");
    call.attributes.extend(
        [
            ("openinference.span.kind", "LLM"),
            ("llm.provider", "anthropic"),
            ("llm.model_name", "claude-sonnet"),
            ("llm.input_messages.0.message.role", "user"),
            ("llm.input_messages.0.message.content", "Where is my order?"),
        ]
        .map(|(k, v)| (k.to_string(), otlp::Value::Str(v.into()))),
    );
    router.send(&[call, span(2, "plain")]).await;
    router.wait_metric(DELIVERED, 2).await;
    let got = sink.all();
    assert_eq!(got[0].path, "/v1/traces");
    assert_eq!(got[0].header("authorization"), "Bearer rk-secret");
    assert_eq!(got[0].header("x-raindrop-project-id"), "support-prod");
    let spans: Vec<_> = got.iter().flat_map(Req::spans).collect();
    let of = |n: u8| spans.iter().find(|s| s.trace_id == [n; 16]).unwrap();
    let attr = |n: u8, k: &str| {
        (of(n).attributes.iter())
            .find(|(a, _)| a == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(
        attr(1, "gen_ai.system"),
        Some(otlp::Value::Str("anthropic".into()))
    );
    assert!(attr(1, "gen_ai.input.messages").is_some());
    assert_eq!(of(2).attributes, span(2, "plain").attributes);
    assert!(!router.log().contains("rk-secret"));
}

/// A vendor preset puts its credentials where the vendor reads them (a `url` stands in for the host).
#[tokio::test]
async fn presets_fill_vendor_headers_and_paths() {
    let sink = Raw::start().await;
    let base = sink.base();
    for (preset, fields, path, header, value) in [
        (
            "langfuse",
            "public_key: pk\n    secret_key: sk",
            "/api/public/otel/v1/traces",
            "authorization",
            "Basic cGs6c2s=",
        ),
        (
            "magpie",
            "api_key: mgp_k",
            "/v1/traces",
            "authorization",
            "Bearer mgp_k",
        ),
        (
            "clawmetry",
            "api_key: cmk_a_b",
            "/v1/traces",
            "x-clawmetry-key",
            "cmk_a_b",
        ),
        (
            "cetra",
            "api_key: sk-cetra-k",
            "/v1/traces",
            "authorization",
            "Bearer sk-cetra-k",
        ),
        (
            "braintrust",
            "api_key: bt\n    project_id: p1",
            "/otel/v1/traces",
            "x-bt-parent",
            "project_id:p1",
        ),
        (
            "honeycomb",
            "api_key: hc",
            "/v1/traces",
            "x-honeycomb-team",
            "hc",
        ),
        ("new_relic", "api_key: nr", "/v1/traces", "api-key", "nr"),
        (
            "datadog_llmobs",
            "api_key: dd",
            "/v1/traces",
            "dd-llmobs-enabled",
            "true",
        ),
        (
            "datadog",
            "api_key: dd",
            "/v1/traces",
            "compute_stats",
            "true",
        ),
        (
            "arize_ax",
            "space_id: sp\n    api_key: az",
            "/v1/traces",
            "arize-space-id",
            "sp",
        ),
        (
            "axiom",
            "api_key: ax\n    dataset: llm",
            "/v1/traces",
            "x-axiom-dataset",
            "llm",
        ),
    ] {
        let before = sink.count();
        let router = Router::spawn(|p| {
            config(
                p,
                &format!("    preset: {preset}\n    url: {base}\n    {fields}\n"),
            )
        })
        .await;
        router.send(&[span(1, preset)]).await;
        router.wait_metric(DELIVERED, 1).await;
        let r = &sink.all()[before];
        assert_eq!(r.path, path, "{preset}");
        assert_eq!(r.header(header), value, "{preset}");
        let json = r.header("content-type") == "application/json";
        assert_eq!(json, preset == "clawmetry", "{preset}");
        assert_eq!(r.spans()[0].trace_id, [1; 16], "{preset}");
    }
}
