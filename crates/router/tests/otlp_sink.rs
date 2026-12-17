//! The OTLP/HTTP sink and a router built from YAML, against a fake receiver on a real port.
#[allow(dead_code)]
mod support;

use otlp::{Span, Value};
use router::{Config, Metrics, Router};
use std::sync::Arc;
use std::time::Duration;
use support::{Fake, wait_until};

fn span(n: u8, note: &str) -> Span {
    Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: format!("span {n}"),
        attributes: vec![("note".into(), Value::Str(note.into()))],
        resource: vec![("service.name".to_string(), Value::Str("svc".into()))].into(),
        ..Span::default()
    }
}

fn config(url: &str, extra: &str) -> Config {
    let text = format!(
        "destinations:\n  d:\n    url: {url}/v1/traces\n    allow_private: true\n    headers: {{x-api-key: k1}}\n    batch: {{linger: 20ms}}\n    retry: {{max_backoff: 50ms, max_attempts: 4}}\n{extra}"
    );
    Config::parse(&text, &|_| None).unwrap()
}

/// Why: the sink speaks what a collector reads: protobuf, gzip, the operator's headers and an
/// idempotency key, and the spans arrive as they were sent.
#[tokio::test]
async fn the_sink_posts_gzipped_protobuf_with_headers() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(&format!("http://{addr}"), "");
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let spans = vec![span(1, "a"), span(2, "b")];
    let out = sink
        .send(router::sink::Batch {
            spans: Arc::new(spans.clone()),
            key: "k-1".into(),
            raw: None,
            headers: Default::default(),
        })
        .await;
    assert_eq!(out.status, Some(200));
    let got = fake.requests.lock().unwrap()[0].clone();
    assert_eq!(got.path, "/v1/traces");
    assert_eq!(got.headers["content-type"], "application/x-protobuf");
    assert_eq!(got.headers["content-encoding"], "gzip");
    assert_eq!(got.headers["x-api-key"], "k1");
    assert_eq!(got.headers["idempotency-key"], "k-1");
    assert_eq!(got.spans(), spans);
}

/// Why: a destination's `Retry-After` and its status reach the retry logic; no connection is "none".
#[tokio::test]
async fn the_sink_reports_status_retry_after_and_no_answer() {
    let (fake, addr) = Fake::start().await;
    fake.answers.lock().unwrap().push_back((429, Some(3)));
    let cfg = config(&format!("http://{addr}"), "");
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let batch = router::sink::Batch {
        spans: Arc::new(vec![span(1, "a")]),
        key: "k".into(),
        raw: None,
        headers: Default::default(),
    };
    let out = sink.send(batch.clone()).await;
    assert_eq!(
        (out.status, out.retry_after),
        (Some(429), Some(Duration::from_secs(3)))
    );
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let dead =
        router::sink::build(&config(&format!("http://{closed}"), "").destinations["d"]).unwrap();
    assert_eq!(dead.send(batch).await.status, None);
}

/// Why: the whole path from a YAML config: spans in, routed and redacted, a retry after a 503,
/// delivered and counted.
#[tokio::test]
async fn a_router_from_yaml_delivers_redacted_spans_and_retries() {
    let (fake, addr) = Fake::start().await;
    fake.answers.lock().unwrap().push_back((503, None));
    let cfg = config(
        &format!("http://{addr}"),
        "transforms:\n  pii: {redact: {patterns: [email]}}\nrouting:\n  routes:\n    - {name: all, to: [d], transforms: [pii]}\n",
    );
    let metrics = Arc::new(Metrics::default());
    let router = Router::new(&cfg, metrics.clone()).unwrap();
    router
        .ingest_spans(vec![span(1, "write to me@x.io")])
        .unwrap();
    wait_until("the retry", || fake.count() >= 2).await;
    let seen = fake.requests.lock().unwrap().clone();
    assert_eq!(
        seen[1].spans()[0].attributes[0].1,
        Value::Str("write to [REDACTED]".into())
    );
    assert_eq!(
        seen[0].headers["idempotency-key"],
        seen[1].headers["idempotency-key"]
    );
    router.shutdown(Duration::from_secs(2)).await;
    let t = metrics.render();
    assert!(
        t.contains("router_spans_total{destination=\"d\",outcome=\"delivered\"} 1"),
        "{t}"
    );
    assert!(
        t.contains("router_requests_total{destination=\"d\",code=\"5xx\"} 1"),
        "{t}"
    );
}

/// Why: an identity OTLP destination gets the original request bytes, not a re-encoding that
/// regroups spans; a transform or another encoding falls back to rewriting them.
#[tokio::test]
async fn an_identity_destination_gets_the_original_request_bytes() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(&format!("http://{addr}"), "routing: {default: {to: [d]}}\n");
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    // (an export that the encoder would not write: two resources in one scope group order
    // that no re-encoding keeps byte for byte)
    let raw = b"{\"resourceSpans\":[{\"resource\":{\"attributes\":[]},\"scopeSpans\":[{\"spans\":[{\"traceId\":\"01010101010101010101010101010101\",\"spanId\":\"0101010101010101\",\"name\":\"a\"}]}]}]}\n".to_vec();
    let spans = otlp::decode_json::<Span>(&raw).unwrap().records;
    router
        .ingest_with_raw(
            spans,
            &router::pipeline::Origin::default(),
            Some(router::pipeline::RawInput {
                bytes: raw.clone().into(),
                encoding: router::sink::Encoding::Json,
            }),
        )
        .unwrap();
    wait_until("the destination", || fake.count() == 1).await;
    // the destination is configured for protobuf, so this is not the raw path
    assert_ne!(
        fake.all()[0].plain(),
        raw,
        "different encoding is rewritten"
    );

    let (fake2, addr2) = Fake::start().await;
    let cfg = config(
        &format!("http://{addr2}"),
        "    encoding: json\n    gzip: false\nrouting: {default: {to: [d]}}\n",
    );
    let router2 = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    let raw = b"{\"resourceSpans\":[{\"resource\":{\"attributes\":[]},\"scopeSpans\":[{\"spans\":[{\"traceId\":\"01010101010101010101010101010101\",\"spanId\":\"0101010101010101\",\"name\":\"a\"}]}]}]}\n".to_vec();
    let spans = otlp::decode_json::<Span>(&raw).unwrap().records;
    router2
        .ingest_with_raw(
            spans,
            &router::pipeline::Origin::default(),
            Some(router::pipeline::RawInput {
                bytes: raw.clone().into(),
                encoding: router::sink::Encoding::Json,
            }),
        )
        .unwrap();
    wait_until("the identity destination", || fake2.count() == 1).await;
    assert_eq!(fake2.all()[0].body, raw, "exact bytes are forwarded");
    // A second request is its own request (not merged with the first) and keeps its bytes.
    let raw2 = b"{\"resourceSpans\":[{\"scopeSpans\":[{\"spans\":[{\"traceId\":\"02020202020202020202020202020202\",\"spanId\":\"0202020202020202\",\"name\":\"b\"}]}]}]} \n".to_vec();
    router2
        .ingest_with_raw(
            otlp::decode_json::<Span>(&raw2).unwrap().records,
            &router::pipeline::Origin::default(),
            Some(router::pipeline::RawInput {
                bytes: raw2.clone().into(),
                encoding: router::sink::Encoding::Json,
            }),
        )
        .unwrap();
    router2.shutdown(Duration::from_secs(2)).await;
    let got: Vec<Vec<u8>> = fake2.all().into_iter().map(|r| r.body).collect();
    assert_eq!(got.len(), 2, "requests are not merged");
    assert_eq!(got[0], raw);
    assert_eq!(got[1], raw2);
    router.shutdown(Duration::from_secs(2)).await;
}

/// Why: protobuf requests also take the fast path, preserving the request's resource/scope groups
/// instead of re-grouping and re-encoding them.
#[tokio::test]
async fn a_protobuf_identity_destination_gets_the_original_request_bytes() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(
        &format!("http://{addr}"),
        "    gzip: false\nrouting: {default: {to: [d]}}\n",
    );
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    let a = otlp::encode_spans(&[span(1, "a")]);
    let b = otlp::encode_spans(&[span(2, "b")]);
    // Two resourceSpans groups of the same resource: the encoder would merge them into one.
    let raw = [a, b].concat();
    let spans = otlp::decode_protobuf::<Span>(&raw).unwrap().records;
    assert_ne!(
        otlp::encode_spans(&spans),
        raw,
        "the raw body is not a re-encode"
    );
    router
        .ingest_with_raw(
            spans,
            &router::pipeline::Origin::default(),
            Some(router::pipeline::RawInput {
                bytes: raw.clone().into(),
                encoding: router::sink::Encoding::Protobuf,
            }),
        )
        .unwrap();
    router.shutdown(Duration::from_secs(2)).await;
    let reqs = fake.all();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body, raw);
    assert_eq!(reqs[0].spans().len(), 2);
}

/// Two passthrough queues (one blocking) and a transform must each get a complete
/// export, regardless of which queue owns the original decoded spans.
#[tokio::test]
async fn staged_fanout_keeps_both_raw_exports_and_redacts_only_the_third() {
    let (a, first) = Fake::start().await;
    let (b, second) = Fake::start().await;
    let (c, third) = Fake::start().await;
    let cfg = Config::parse(
        &format!(
            r#"
ingest: {{ack: {{mode: delivered, timeout: 3s}}}}
destinations:
  a: {{url: http://{first}, allow_private: true, required: true, queue: {{overflow: block}}}}
  b: {{url: http://{second}, allow_private: true, required: true}}
  c: {{url: http://{third}, allow_private: true, required: true}}
transforms:
  pii: {{redact: {{patterns: [email]}}}}
routing:
  routes:
    - {{name: safe, to: [c], transforms: [pii]}}
    - {{name: raw, to: [a, b]}}
"#
        ),
        &|_| None,
    )
    .unwrap();
    let router = Router::new(&cfg, Arc::default()).unwrap();
    let raw = [
        otlp::encode_spans(&[span(1, "a@b.io")]),
        otlp::encode_spans(&[span(2, "safe")]),
    ]
    .concat();
    let spans = otlp::decode_protobuf::<Span>(&raw).unwrap().records;
    let result = router
        .ingest_with_raw(
            spans,
            &Default::default(),
            Some(router::pipeline::RawInput {
                bytes: raw.clone().into(),
                encoding: router::sink::Encoding::Protobuf,
            }),
        )
        .unwrap();
    assert!(result.delivered().await);
    router.shutdown(Duration::from_secs(2)).await;
    for fake in [a, b] {
        let requests = fake.all();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].plain(), raw);
    }
    assert_eq!(
        c.all().iter().flat_map(|r| r.spans()).collect::<Vec<_>>(),
        [span(1, "[REDACTED]"), span(2, "safe")]
    );
}

/// Why: any change the router or destination makes (tenant/environment, request attributes,
/// scrubbed reserved attributes, transforms, partial routes, maps, batch limits or `max_body`)
/// falls back to rewriting spans; only a true identity forwards the original bytes.
#[tokio::test]
async fn a_request_the_router_changes_is_not_forwarded_raw() {
    let raw = br#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"svc"}}]},"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"a","attributes":[{"key":"note","value":{"stringValue":"one"}}]},{"traceId":"02020202020202020202020202020202","spanId":"0202020202020202","name":"b","attributes":[{"key":"note","value":{"stringValue":"two"}}]}]}]}]}"#.to_vec();
    let run = |extra: String, origin: router::pipeline::Origin, body: Vec<u8>| async move {
        let (fake, addr) = Fake::start().await;
        let cfg = config(
            &format!("http://{addr}"),
            &format!("    encoding: json\n    gzip: false\n{extra}"),
        );
        let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
        let spans = otlp::decode_json::<Span>(&body).unwrap().records;
        router
            .ingest_with_raw(
                spans,
                &origin,
                Some(router::pipeline::RawInput {
                    bytes: body.clone().into(),
                    encoding: router::sink::Encoding::Json,
                }),
            )
            .unwrap();
        router.shutdown(Duration::from_secs(2)).await;
        let reqs: Vec<Vec<u8>> = (fake.all().into_iter()).map(|r| r.plain()).collect();
        (reqs, body)
    };
    // tenant, environment and request-header attributes change the body
    for origin in [
        router::pipeline::Origin {
            tenant: "acme".into(),
            ..Default::default()
        },
        router::pipeline::Origin {
            environment: Some("prod".into()),
            ..Default::default()
        },
        router::pipeline::Origin {
            attrs: vec![("x-tag".into(), Value::Str("v".into()))],
            ..Default::default()
        },
    ] {
        let (reqs, body) = run(
            "routing: {default: {to: [d]}}\n".into(),
            origin,
            raw.clone(),
        )
        .await;
        assert_eq!(reqs.len(), 1);
        assert_ne!(reqs[0], body);
    }
    // a reserved router.* attribute is scrubbed before sending
    let spoof = String::from_utf8(raw.clone())
        .unwrap()
        .replace(
            r#"{"key":"service.name","value":{"stringValue":"svc"}}"#,
            r#"{"key":"service.name","value":{"stringValue":"svc"}},{"key":"router.tenant","value":{"stringValue":"evil"}}"#,
        )
        .into_bytes();
    let (reqs, body) = run(
        "routing: {default: {to: [d]}}\n".into(),
        Default::default(),
        spoof,
    )
    .await;
    assert_eq!(reqs.len(), 1);
    assert_ne!(reqs[0], body);
    assert!(!String::from_utf8_lossy(&reqs[0]).contains("router.tenant"));
    // transforms
    let (reqs, body) = run(
        "transforms: {t: {redact: {attributes: [note]}}}\nrouting: {default: {to: [d], transforms: [t]}}\n".into(),
        Default::default(),
        raw.clone(),
    )
    .await;
    assert_eq!(reqs.len(), 1);
    assert_ne!(reqs[0], body);
    // only one of the two spans routes there
    let (reqs, body) = run(
        "routing: {routes: [{name: one, when: {note: one}, to: [d]}]}\n".into(),
        Default::default(),
        raw.clone(),
    )
    .await;
    assert_eq!(reqs.len(), 1);
    assert_ne!(reqs[0], body);
    assert_eq!(
        otlp::decode_json::<Span>(&reqs[0]).unwrap().records.len(),
        1
    );
    // a mapping that filters non-GenAI spans
    let (reqs, _) = run(
        "    map: genai_only\nrouting: {default: {to: [d]}}\n".into(),
        Default::default(),
        raw.clone(),
    )
    .await;
    assert!(reqs.is_empty(), "both spans are filtered by genai_only");
    // batch limits split/rewrite; max_body splits the encoded body
    let (reqs, body) = run(
        "    batch: {max_spans: 1}\nrouting: {default: {to: [d]}}\n".into(),
        Default::default(),
        raw.clone(),
    )
    .await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r != &body));
    let (reqs, body) = run(
        "    max_body: 100\nrouting: {default: {to: [d]}}\n".into(),
        Default::default(),
        raw,
    )
    .await;
    assert!(!reqs.is_empty() && reqs.iter().all(|r| r != &body));
}

/// Why: a JSON destination gets JSON log records, and `max_body` splits a large log batch.
#[tokio::test]
async fn logs_honour_encoding_json_and_max_body() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(
        &format!("http://{addr}"),
        "    logs: true\n    encoding: json\n    max_body: 1KB\n",
    );
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let logs: Vec<otlp::Log> = (0..5)
        .map(|i| otlp::Log {
            body: Value::Str("x".repeat(300)),
            attributes: vec![("i".into(), Value::Int(i))],
            ..otlp::Log::default()
        })
        .collect();
    let pieces = sink.log_pieces(Arc::new(logs.clone()));
    assert!(pieces.len() > 1, "split over max_body: {}", pieces.len());
    assert_eq!(pieces.iter().map(|p| p.len()).sum::<usize>(), 5);
    let out = sink
        .send_logs(pieces[0].clone(), "k".into(), Arc::new(vec![]))
        .await;
    assert_eq!(out.status, Some(200));
    let req = &fake.all()[0];
    assert_eq!(req.headers["content-type"], "application/json");
    let got = otlp::decode_json::<otlp::Log>(&req.plain())
        .unwrap()
        .records;
    assert_eq!(got, pieces[0].as_ref().clone());
}

/// Why: a batch's passthrough headers reach the request, and the destination's own header stays.
#[tokio::test]
async fn passthrough_headers_go_on_the_request() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(&format!("http://{addr}"), "");
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let out = sink
        .send(router::sink::Batch {
            spans: Arc::new(vec![span(1, "x"), span(2, "y")]),
            key: "k".into(),
            raw: None,
            headers: Arc::new(vec![("authorization".into(), "Bearer one".into())]),
        })
        .await;
    assert_eq!(out.status, Some(200));
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].headers["authorization"], "Bearer one");
    assert_eq!(reqs[0].headers["x-api-key"], "k1");
    assert_eq!(reqs[0].spans().len(), 2);
}

/// Why: spans with different passthrough headers are separate deliveries: a second group failing
/// neither resends the first nor counts the first as dropped.
#[tokio::test]
async fn passthrough_groups_have_their_own_outcome_and_are_not_resent() {
    let (fake, addr) = Fake::start().await;
    // group one is accepted; group two is refused (a 400 is its own outcome)
    fake.answers.lock().unwrap().push_back((200, None));
    fake.answers.lock().unwrap().push_back((400, None));
    let mut cfg = config(&format!("http://{addr}"), "routing: {default: {to: [d]}}\n");
    // one batch holds both groups: a long linger and room for all of them
    cfg.destinations.get_mut("d").unwrap().batch.linger =
        router::config::Dur(Duration::from_millis(500));
    cfg.destinations.get_mut("d").unwrap().batch.max_spans = 100;
    let metrics = Arc::new(Metrics::default());
    let router = Router::new(&cfg, metrics.clone()).unwrap();
    let origin = |auth: &str| router::pipeline::Origin {
        passthrough: Arc::new(vec![("authorization".into(), auth.into())]),
        ..Default::default()
    };
    // two spans in group one, one in group two
    router
        .ingest(vec![span(1, "a"), span(2, "b")], &origin("Bearer one"))
        .unwrap();
    router
        .ingest(vec![span(3, "c")], &origin("Bearer two"))
        .unwrap();
    wait_until("both groups sent", || fake.count() == 2).await;
    wait_until("outcomes settled", || {
        let t = metrics.render();
        t.contains("destination=\"d\",outcome=\"delivered\"} 2")
            && t.contains("destination=\"d\",outcome=\"dropped_4xx\"} 1")
    })
    .await;
    let t = metrics.render();
    assert!(
        t.contains("router_spans_total{destination=\"d\",outcome=\"delivered\"} 2"),
        "{t}"
    );
    assert!(
        t.contains("router_spans_total{destination=\"d\",outcome=\"dropped_4xx\"} 1"),
        "{t}"
    );
    let reqs = fake.requests.lock().unwrap().clone();
    assert_eq!(reqs[0].headers["authorization"], "Bearer one");
    assert_eq!(reqs[0].spans().len(), 2);
    assert_eq!(reqs[1].headers["authorization"], "Bearer two");
    assert_eq!(reqs[1].spans().len(), 1);
    assert_ne!(
        reqs[0].headers["idempotency-key"], reqs[1].headers["idempotency-key"],
        "each passthrough group has its own key"
    );
    // every span sent is counted once
    let total: u64 = t
        .lines()
        .filter(|l| l.starts_with("router_spans_total{"))
        .filter_map(|l| l.rsplit(' ').next()?.parse::<u64>().ok())
        .sum();
    assert_eq!(total, 3, "{t}");
    assert_eq!(fake.count(), 2, "the accepted group is not resent");
    router.shutdown(Duration::from_secs(2)).await;
}

/// Why: a failing passthrough group is retried on its own (same key) without resending an already
/// accepted group.
#[tokio::test]
async fn a_passthrough_group_is_retried_without_resending_the_other() {
    let (fake, addr) = Fake::start().await;
    // group one accepted, group two fails its first send then is accepted
    for (status, after) in [(200, None), (503, None), (200, None)] {
        fake.answers.lock().unwrap().push_back((status, after));
    }
    let cfg = config(&format!("http://{addr}"), "routing: {default: {to: [d]}}\n");
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    let origin = |auth: &str| router::pipeline::Origin {
        passthrough: Arc::new(vec![("authorization".into(), auth.into())]),
        ..Default::default()
    };
    router
        .ingest(vec![span(1, "a"), span(2, "b")], &origin("Bearer one"))
        .unwrap();
    router
        .ingest(vec![span(3, "c")], &origin("Bearer two"))
        .unwrap();
    wait_until("three requests", || fake.count() == 3).await;
    let reqs = fake.requests.lock().unwrap().clone();
    let one: Vec<_> = reqs
        .iter()
        .filter(|r| r.headers["authorization"] == "Bearer one")
        .collect();
    let two: Vec<_> = reqs
        .iter()
        .filter(|r| r.headers["authorization"] == "Bearer two")
        .collect();
    assert_eq!(one.len(), 1, "the accepted group is sent once");
    assert_eq!(two.len(), 2, "only the failing group is retried");
    assert_eq!(one[0].spans().len(), 2);
    assert_eq!(two[0].spans().len(), 1);
    assert_eq!(
        two[0].headers["idempotency-key"], two[1].headers["idempotency-key"],
        "the retry keeps its group's key"
    );
    assert_ne!(
        one[0].headers["idempotency-key"],
        two[0].headers["idempotency-key"]
    );
    router.shutdown(Duration::from_secs(2)).await;
}

/// Why: a destination with `logs: true` receives log records at its logs url; one without gets 501 (never a trace path).
#[tokio::test]
async fn logs_go_to_the_logs_url() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(&format!("http://{addr}"), "    logs: true\n");
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let log = otlp::Log {
        body: Value::Str("hello".into()),
        ..otlp::Log::default()
    };
    let out = sink
        .send_logs(Arc::new(vec![log.clone()]), "k".into(), Arc::new(vec![]))
        .await;
    assert_eq!(out.status, Some(200));
    let got = fake.requests.lock().unwrap()[0].clone();
    assert_eq!(got.path, "/v1/logs");
    let body = otlp::gunzip(&got.body, otlp::MAX_REQUEST).unwrap();
    assert_eq!(
        otlp::decode_protobuf::<otlp::Log>(&body).unwrap().records,
        [log]
    );
    let off = config(&format!("http://{addr}"), "");
    let sink = router::sink::build(&off.destinations["d"]).unwrap();
    assert_eq!(
        sink.send_logs(Arc::new(vec![]), "k".into(), Arc::new(vec![]))
            .await
            .status,
        Some(501)
    );
    let bad = Config::parse(
        "destinations: {d: {url: 'http://x/other', allow_private: true, logs: true}}",
        &|_| None,
    );
    assert!(bad.is_err(), "no way to derive the logs url");
}

/// Why: an empty export is what a probe sends; the destination answers it like any other.
#[tokio::test]
async fn a_probe_is_an_empty_export() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(&format!("http://{addr}"), "");
    let sink = router::sink::build(&cfg.destinations["d"]).unwrap();
    let (status, _) = router::pipeline::probe(sink.as_ref()).await;
    assert_eq!(status, Some(200));
    assert!(fake.requests.lock().unwrap()[0].spans().is_empty());
}

#[tokio::test]
async fn block_refuses_transformed_export_without_partial_enqueue() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(
        &format!("http://{addr}"),
        "    queue: {max_bytes: 1KiB, overflow: block}\nrouting: {default: {to: [d]}}\n",
    );
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    assert!(
        router
            .ingest_spans(vec![span(1, &"a".repeat(600)), span(2, &"b".repeat(600))])
            .is_err()
    );
    router.shutdown(Duration::from_secs(1)).await;
    assert_eq!(fake.count(), 0);
}

#[tokio::test]
async fn fractional_budget_and_json_rejections_are_counted_separately() {
    let (fake, addr) = Fake::start().await;
    *fake.reply.lock().unwrap() = otlp::answer_body(false, 1, "bad", "rejectedSpans");
    let cfg = config(
        &format!("http://{addr}"),
        "    encoding: json\nrouting:\n  routes:\n    - {name: capped, budget: {cost_usd_per_day: 0.000001}, to: [d]}\n",
    );
    let m = Arc::new(Metrics::default());
    let router = Router::new(&cfg, m.clone()).unwrap();
    let mut s = span(1, "tiny");
    s.attributes
        .push(("gen_ai.usage.cost".into(), Value::Double(0.0000005)));
    router.ingest_spans(vec![s.clone(), s.clone(), s]).unwrap();
    router.shutdown(Duration::from_secs(2)).await;
    let counts = m.outcomes("d");
    assert_eq!(
        (counts["filtered"], counts["delivered"], counts["rejected"]),
        (1, 1, 1)
    );
}

#[tokio::test]
async fn logs_respect_the_elapsed_retry_limit() {
    let (fake, addr) = Fake::start().await;
    fake.answers.lock().unwrap().push_back((503, Some(1)));
    let cfg=Config::parse(&format!("destinations:\n  d: {{url: 'http://{addr}/v1/traces', allow_private: true, logs: true, retry: {{max_elapsed: 50ms, max_attempts: 2}}}}\nrouting: {{default: {{to: [d]}}}}"),&|_|None).unwrap();
    let m = Arc::new(Metrics::default());
    let router = Router::new(&cfg, m.clone()).unwrap();
    router
        .ingest_logs(vec![otlp::Log::default()], &Default::default())
        .unwrap();
    router.shutdown(Duration::from_secs(3)).await;
    assert_eq!(fake.count(), 1);
    assert_eq!(
        m.total("router_logs_total", ("outcome", "dropped_retries")),
        1
    );
}

/// Exercise Kafka's real chunk boundaries against a receiver that fails only chunk two.
#[cfg(feature = "kafka")]
#[tokio::test]
async fn kafka_retry_skips_the_confirmed_chunk() {
    use router::sink::{Batch, SendFuture, Sink, kafka::KafkaSink};
    struct Probe(KafkaSink, Arc<dyn Sink>);
    impl Sink for Probe {
        fn pieces(&self, spans: Vec<Span>) -> Vec<Vec<Span>> {
            self.0.pieces(spans)
        }
        fn send(&self, batch: Batch) -> SendFuture<'_> {
            self.1.send(batch)
        }
    }
    let (fake, addr) = Fake::start().await;
    fake.answers
        .lock()
        .unwrap()
        .extend([(200, None), (503, None)]);
    let cfg = config(&format!("http://{addr}"), "routing: {default: {to: [d]}}\n");
    let kafka = KafkaSink::new(
        &serde_json::from_value(serde_json::json!({
            "kind":"kafka", "brokers":"127.0.0.1:9092","allow_private":true,
            "topic":"events","max_message_bytes":"1"
        }))
        .unwrap(),
    )
    .unwrap();
    // (no broker here: pieces group by partition only once the count is known)
    kafka.assume_partitions(1);
    let sink: Arc<dyn Sink> = Arc::new(Probe(
        kafka,
        router::sink::build(&cfg.destinations["d"]).unwrap(),
    ));
    let m = Arc::new(Metrics::default());
    let router = Router::with_sinks(&cfg, m.clone(), [("d".into(), sink)].into()).unwrap();
    router
        .ingest_spans(vec![span(1, "a"), span(2, "b")])
        .unwrap();
    router.shutdown(Duration::from_secs(2)).await;
    let ids: Vec<_> = fake
        .all()
        .iter()
        .flat_map(|r| r.spans())
        .map(|s| s.span_id[0])
        .collect();
    assert_eq!(ids, [1, 2, 2]);
    assert_eq!(m.outcomes("d")["delivered"], 2);
}

#[tokio::test]
async fn different_resource_schemas_stay_separate_on_the_wire() {
    let (fake, addr) = Fake::start().await;
    let cfg = config(
        &format!("http://{addr}"),
        "    encoding: json\n    gzip: false\nrouting: {default: {to: [d]}}\n",
    );
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    let mut a = span(1, "one");
    a.scope.schema_url = "same".into();
    a.scope.resource_schema_url = "a".into();
    a.dropped_attributes = 4;
    let mut b = a.clone();
    b.scope.resource_schema_url = "b".into();
    let sent = vec![a, b];
    router.ingest_spans(sent.clone()).unwrap();
    router.shutdown(Duration::from_secs(2)).await;
    assert_eq!(
        otlp::decode_json::<Span>(&fake.all()[0].body)
            .unwrap()
            .records,
        sent
    );
}

/// Both callers reach the same empty, one-span queue before Tokio can drain it.
#[tokio::test]
async fn competing_exports_share_only_the_matching_block_queue() {
    let (a, addr) = Fake::start().await;
    let (b, other) = Fake::start().await;
    let one = span(1, "block");
    let bytes = router::delivery::span_bytes(&one);
    let cfg = config(
        &format!("http://{addr}"),
        &format!(
            "    queue: {{max_bytes: {bytes}, overflow: block}}\n  b: {{url: 'http://{other}/v1/traces', allow_private: true}}\nrouting:\n  default: {{to: [b]}}\n  routes:\n    - {{name: limited, when: {{note: block}}, to: [d]}}\n"
        ),
    );
    let router = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let send = || {
        barrier.wait();
        router.ingest_spans(vec![one.clone()]).is_ok()
    };
    std::thread::scope(|s| {
        let first = s.spawn(send);
        assert_ne!(send(), first.join().unwrap());
    });
    router.ingest_spans(vec![span(2, "other")]).unwrap();
    router.shutdown(Duration::from_secs(2)).await;
    assert_eq!((a.count(), b.count()), (1, 1));
}
