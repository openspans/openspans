//! Where spans go: every destination its routes name, each transformed for it, none slowed by another.
use crate::support::*;
use std::time::{Duration, Instant};

fn dest(name: &str, d: &Destination, extra: &str) -> String {
    format!(
        "  {name}:\n    url: {}\n    allow_private: true\n    batch: {{linger: 20ms}}\n    retry: {{max_attempts: 3, max_backoff: 100ms, timeout: 500ms}}\n{extra}",
        d.url()
    )
}

/// A span sent once reaches both destinations its route names, as sent.
#[tokio::test]
async fn a_span_reaches_two_destinations() {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  routes:\n    - {{name: both, to: [a, b]}}\n",
            dest("a", &a, ""),
            dest("b", &b, "")
        ))
    })
    .await;
    let answer = router.send(&[span(1, "hello")]).await;
    assert_eq!(answer.status(), 200);
    wait_until("both destinations", || {
        a.received() == 1 && b.received() == 1
    })
    .await;
    assert_eq!(a.notes(), ["hello"]);
    assert_eq!(b.notes(), ["hello"]);
    // (counted once the destination's answer is back, which is after it has the span)
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            1,
        )
        .await;
    assert_eq!(
        router
            .metric("router_received_spans_total{receiver=\"otlp_http\",tenant=\"default\"}")
            .await,
        Some(1)
    );
    assert_eq!(a.spans.lock().unwrap()[0].trace_id, [1; 16]);
}

/// What one destination must not receive, another receives whole.
#[tokio::test]
async fn a_span_redacted_for_one_destination_reaches_another_whole() {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}transforms:\n  pii: {{redact: {{patterns: [email]}}}}\nrouting:\n  routes:\n    - {{name: x, to: [a], transforms: [pii]}}\n    - {{name: y, to: [b]}}\n",
            dest("a", &a, ""),
            dest("b", &b, "")
        ))
    })
    .await;
    router.send(&[span(1, "write to me@example.com")]).await;
    wait_until("both destinations", || {
        a.received() == 1 && b.received() == 1
    })
    .await;
    assert_eq!(a.notes(), ["write to [REDACTED]"]);
    assert_eq!(b.notes(), ["write to me@example.com"]);
}

/// A password an agent read, and then repeats where nothing says it is one, is gone from all of the
/// span a shared tool gets, by one label it can be joined on. The team's own copy is whole.
#[tokio::test]
async fn a_password_an_agent_repeats_is_hidden_in_the_whole_span() {
    let (own, vendor) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}transforms:\n  safe: {{redact: {{patterns: [secret, credit_card], with: hash, key: k}}}}\nrouting:\n  routes:\n    - {{name: x, to: [vendor], transforms: [safe]}}\n    - {{name: y, to: [own]}}\n",
            dest("own", &own, ""),
            dest("vendor", &vendor, "")
        ))
    })
    .await;
    let mut s = span(
        1,
        "I will log in with hunter2x-Q, card 4111111111111111 12/27",
    );
    s.name = "psql hunter2x-Q".into();
    let read =
        r#"{"env":[{"name":"DB_PASSWORD","value":"hunter2x-Q"}],"score":0.4111111111111111}"#;
    s.attributes
        .push(("tool.result".into(), otlp::Value::Str(read.into())));
    router.send(&[s.clone()]).await;
    wait_until("both destinations", || {
        own.received() == 1 && vendor.received() == 1
    })
    .await;
    assert_eq!(own.spans.lock().unwrap()[0].attributes, s.attributes);
    let got = vendor.spans.lock().unwrap()[0].clone();
    let all = format!("{got:?}");
    assert!(!all.contains("hunter2x") && !all.contains(" 4111"), "{all}");
    let label = got
        .name
        .strip_prefix("psql ")
        .expect("the name")
        .to_string();
    assert!(label.starts_with("[SECRET:"), "{label}");
    assert_eq!(
        all.matches(&label).count(),
        3,
        "one label everywhere: {all}"
    );
    assert!(
        all.contains("] 12/27") && all.contains("0.4111111111111111"),
        "{all}"
    );
}

/// A dead destination, and one that never answers, fill only their own queues: ingest stays fast,
/// the live destination gets everything, and the drops are counted.
#[tokio::test]
async fn a_dead_destination_does_not_slow_the_others() {
    let (live, hung) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Hang).await,
    );
    let dead = dead_url();
    let router = Router::spawn(|p| {
        let tiny = "    queue: {max_bytes: 4KiB}\n";
        p.config(&format!(
            "destinations:\n{}{}  dead:\n    url: {dead}\n    allow_private: true\n    batch: {{linger: 20ms, max_spans: 4}}\n    retry: {{max_attempts: 50, max_backoff: 100ms}}\n{tiny}routing:\n  routes:\n    - {{name: all, to: [live, hung, dead]}}\n",
            dest("live", &live, ""),
            dest("hung", &hung, tiny)
        ))
    })
    .await;
    let start = Instant::now();
    for i in 0..50u8 {
        let answer = router.send(&[span(i, "x"), span(i, "y")]).await;
        assert_eq!(answer.status(), 200, "ingest never waits for a destination");
    }
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "100 spans took {:?}",
        start.elapsed()
    );
    wait_until("the live destination", || live.received() == 100).await;
    router
        .wait_metrics_contain(&[
            "destination=\"dead\",outcome=\"dropped_overflow\"",
            "destination=\"hung\",outcome=\"dropped_overflow\"",
        ])
        .await;
    assert_eq!(
        router
            .metric("router_spans_total{destination=\"live\",outcome=\"delivered\"}")
            .await,
        Some(100)
    );
    assert!(router.get(router.ports.admin, "/healthz").await.status() == 200);
    assert_eq!(live.received(), 100);
}

/// SIGTERM stops taking spans, flushes what is queued within `shutdown.drain`, and exits 0.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_drains_queued_spans_before_exit() {
    let a = Destination::start(Answer::Ok).await;
    // (a linger of a minute: only the drain can send these. The transform matters: a destination
    // that gets spans as they came is sent the request at once, with no linger.)
    let mut router = Router::spawn(|p| {
        p.config(&format!(
            "shutdown: {{drain: 5s}}\ndestinations:\n  a:\n    url: {}\n    allow_private: true\n    batch: {{linger: 60s}}\ntransforms:\n  mark: {{set: {{app.env: test}}}}\nrouting:\n  default: {{transforms: [mark], to: [a]}}\n",
            a.url()
        ))
    })
    .await;
    assert_eq!(
        router
            .send(&[span(1, "queued"), span(2, "queued")])
            .await
            .status(),
        200
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.received(), 0, "sent before the drain");
    router.signal("TERM");
    let status = router.exit().await;
    assert!(status.success(), "{status:?}\n{}", router.log());
    assert_eq!(a.notes(), ["queued", "queued"]);
}

/// A reload with a bad config keeps the running one and counts the refusal; a good one takes effect.
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_reload_keeps_the_running_config() {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let (ua, ub) = (a.url(), b.url());
    let ports = Ports::new();
    let config = |to: &str| {
        format!(
            "destinations:\n  a: {{url: {ua}, allow_private: true, batch: {{linger: 20ms}}}}\n  b: {{url: {ub}, allow_private: true, batch: {{linger: 20ms}}}}\nrouting: {{default: {{to: [{to}]}}}}\n"
        )
    };
    let router = Router::spawn_on(ports, &config("a")).await;
    let file = router.dir.path().join("config.yaml");
    std::fs::write(&file, "routing: {default: {to: [missing]}}").unwrap();
    router.signal("HUP");
    router
        .wait_metric("router_config_reloads_total{result=\"error\"}", 1)
        .await;
    router.send(&[span(1, "still a")]).await;
    wait_until("a", || a.received() == 1).await;
    std::fs::write(&file, router.ports.config(&config("b"))).unwrap();
    router.signal("HUP");
    router
        .wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    router.send(&[span(2, "now b")]).await;
    wait_until("b", || b.received() == 1).await;
    assert_eq!((a.received(), b.notes()), (1, vec!["now b".to_string()]));
}

/// An identity OTLP destination receives the request bytes exactly as sent, grouping and all,
/// while a destination with a transform or another encoding gets the rewritten spans.
#[tokio::test]
async fn an_identity_otlp_destination_gets_the_original_bytes() {
    let (identity, redacted) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  identity:\n    url: {}\n    allow_private: true\n    encoding: json\n    batch: {{linger: 20ms}}\n  redacted:\n    url: {}\n    allow_private: true\n    encoding: json\n    batch: {{linger: 20ms}}\ntransforms:\n  pii: {{redact: {{patterns: [email]}}}}\nrouting:\n  routes:\n    - {{name: x, to: [identity]}}\n    - {{name: y, to: [redacted], transforms: [pii]}}\n",
            identity.url(),
            redacted.url()
        ))
    })
    .await;
    // Two resource groups with the same resource, sent as separate groups in an order and with
    // whitespace the router's own encoder would not produce.
    let body = br#"{
  "resourceSpans": [
    {"resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "svc"}}]},
     "scopeSpans": [{"spans": [{"traceId": "01010101010101010101010101010101", "spanId": "0101010101010101", "name": "one", "attributes": [{"key": "note", "value": {"stringValue": "mail a@b.io"}}]}]}]},
    {"resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "svc"}}]},
     "scopeSpans": [{"schemaUrl": "https://example.test/s", "scope": {"name": "sc", "version": "2"}, "spans": [{"traceId": "02020202020202020202020202020202", "spanId": "0202020202020202", "name": "two", "attributes": [{"key": "note", "value": {"stringValue": "two"}}]}]}]}
  ]
}"#;
    let answer = router.post("application/json", body.to_vec()).await;
    assert_eq!(answer.status(), 200, "{}", answer.text().await.unwrap());
    wait_until("both destinations", || {
        identity.received() == 2 && redacted.received() == 2
    })
    .await;
    let got = identity.bodies.lock().unwrap().clone();
    assert_eq!(
        got,
        vec![body.to_vec()],
        "the identity destination got the exact bytes"
    );
    let got = redacted.bodies.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert_ne!(got[0], body, "a transformed destination is re-encoded");
    assert_eq!(redacted.notes(), ["mail [REDACTED]", "two"]);
}

/// A destination that refuses the data (4xx) is not retried, and every span is counted dropped.
#[tokio::test]
async fn a_refused_span_is_counted_not_retried() {
    let refusing = Destination::start(Answer::Status(400)).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            dest("a", &refusing, "")
        ))
    })
    .await;
    router.send(&[span(1, "x"), span(2, "y")]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"dropped_4xx\"}",
            2,
        )
        .await;
    assert_eq!(
        *refusing.requests.lock().unwrap(),
        1,
        "a 4xx is not retried"
    );
    assert_eq!(
        router
            .metric("router_requests_total{destination=\"a\",code=\"4xx\"}")
            .await,
        Some(1)
    );
}

// ---- delivery policies: overflow, concurrency, retry, breaker, failover, dead letter, splitting ----
use crate::sinks::Raw;

fn raw_dest(name: &str, d: &Raw, extra: &str) -> String {
    let retry = match extra.contains("retry:") {
        true => "",
        false => "    retry: {max_attempts: 2, max_backoff: 50ms, timeout: 10s}\n",
    };
    format!(
        "  {name}:\n    url: {}/v1/traces\n    allow_private: true\n    batch: {{linger: 20ms, max_spans: 1}}\n{retry}{extra}",
        d.base()
    )
}

/// A destination's 429 with `Retry-After` is waited for, then the same batch (same key) is sent again.
#[tokio::test]
async fn retry_after_is_honoured_and_the_batch_keeps_its_key() {
    let d = Raw::start().await;
    d.answers.lock().unwrap().push_back((429, Some(1)));
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest("a", &d, "    retry: {max_attempts: 3, max_backoff: 5s}\n")
        ))
    })
    .await;
    let start = Instant::now();
    router.send(&[span(1, "slow down")]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            1,
        )
        .await;
    assert!(
        start.elapsed() >= Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
    let got = d.all();
    assert_eq!(got.len(), 2);
    assert_eq!(
        got[0].header("idempotency-key"),
        got[1].header("idempotency-key")
    );
    assert_eq!(
        router
            .metric("router_requests_total{destination=\"a\",code=\"429\"}")
            .await,
        Some(1)
    );
    assert!(
        router
            .metrics()
            .await
            .contains("router_send_seconds_count{destination=\"a\"} 2")
    );
}

/// With `drop_oldest` (the default) a stuck destination loses its oldest queued spans, and the
/// newest are still there when it recovers; every span is counted once.
#[tokio::test]
async fn drop_oldest_keeps_the_newest_spans_of_a_stuck_destination() {
    let d = Raw::start().await;
    d.gate.store(false, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest(
                "a",
                &d,
                "    max_in_flight: 1\n    queue: {max_bytes: 3KiB}\n"
            )
        ))
    })
    .await;
    for i in 1..=30u8 {
        assert_eq!(router.send(&[span(i, "x")]).await.status(), 200);
    }
    // (every send was answered after its span was queued: the counts are final)
    let dropped = router
        .metric("router_spans_total{destination=\"a\",outcome=\"dropped_overflow\"}")
        .await
        .expect("some were dropped");
    let kept = 30 - dropped;
    assert!((5..30).contains(&kept), "{kept}");
    d.gate.store(true, std::sync::atomic::Ordering::SeqCst);
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            kept,
        )
        .await;
    let ids = d.ids();
    assert_eq!(ids[0], 1, "the one in flight was kept");
    assert_eq!(*ids.last().unwrap(), 30, "the newest was kept: {ids:?}");
    assert_eq!(ids.len() as u64, kept);
}

/// With `drop_newest` the oldest are kept and the newest dropped, counted.
#[tokio::test]
async fn drop_newest_keeps_the_oldest_spans_of_a_stuck_destination() {
    let d = Raw::start().await;
    d.gate.store(false, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest(
                "a",
                &d,
                "    max_in_flight: 1\n    queue: {max_bytes: 3KiB, overflow: drop_newest}\n"
            )
        ))
    })
    .await;
    for i in 1..=30u8 {
        router.send(&[span(i, "x")]).await;
    }
    // (every send was answered after its span was queued: the counts are final)
    let dropped = router
        .metric("router_spans_total{destination=\"a\",outcome=\"dropped_overflow\"}")
        .await
        .expect("some were dropped");
    let kept = 30 - dropped;
    assert!((5..30).contains(&kept), "{kept}");
    d.gate.store(true, std::sync::atomic::Ordering::SeqCst);

    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            kept,
        )
        .await;
    assert_eq!(d.ids(), (1..=kept as u8).collect::<Vec<u8>>());
}

/// With `block` ingest answers 429 with `Retry-After` while the queue is nearly full, loses
/// nothing it accepted, and takes spans again once the destination drains.
#[tokio::test]
async fn block_pushes_back_on_the_exporter_and_loses_nothing() {
    let d = Raw::start().await;
    d.gate.store(false, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest(
                "a",
                &d,
                "    max_in_flight: 1\n    queue: {max_bytes: 3KiB, overflow: block}\n"
            )
        ))
    })
    .await;
    let mut accepted = 0;
    let mut refused = None;
    for i in 1..=40u8 {
        let r = router.send(&[span(i, "x")]).await;
        match r.status().as_u16() {
            200 => accepted += 1,
            429 => {
                refused = Some(r.headers().contains_key("retry-after"));
                break;
            }
            s => panic!("{s}"),
        }
    }
    assert_eq!(refused, Some(true), "ingest said 429 with Retry-After");
    assert!(accepted >= 5);
    d.gate.store(true, std::sync::atomic::Ordering::SeqCst);
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            accepted,
        )
        .await;
    assert_eq!(router.send(&[span(99, "again")]).await.status(), 200);
    assert_eq!(
        router
            .metric("router_spans_total{destination=\"a\",outcome=\"dropped_overflow\"}")
            .await,
        None,
        "nothing accepted was dropped"
    );
}

/// `max_in_flight` sends at once, no more.
#[tokio::test]
async fn max_in_flight_bounds_a_destinations_concurrent_sends() {
    let d = Raw::start().await;
    d.delay.store(300, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest("a", &d, "    max_in_flight: 2\n")
        ))
    })
    .await;
    for i in 1..=8u8 {
        router.send(&[span(i, "x")]).await;
    }
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            8,
        )
        .await;
    assert_eq!(d.most.load(std::sync::atomic::Ordering::SeqCst), 2);
}

/// A dead destination's breaker opens (`router_breaker_state` 1) and its spans go to the failover,
/// each counted; once the destination answers again a probe closes the breaker (0).
#[tokio::test]
async fn a_dead_destination_fails_over_and_its_breaker_recovers() {
    let (primary, backup) = (Raw::start().await, Raw::start().await);
    primary
        .status
        .store(503, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing: {{default: {{to: [primary]}}}}\n",
            raw_dest("primary", &primary, "    failover: [backup]\n    breaker: {failures: 2, cooldown: 1s}\n    retry: {max_attempts: 1, max_backoff: 50ms}\n"),
            raw_dest("backup", &backup, "")
        ))
    })
    .await;
    for i in 1..=2u8 {
        router.send(&[span(i, "x")]).await;
    }
    router
        .wait_metric("router_breaker_state{destination=\"primary\"}", 1)
        .await;
    for i in 3..=5u8 {
        router.send(&[span(i, "x")]).await;
    }
    wait_until("the backup", || {
        let mut ids = backup.ids();
        ids.sort_unstable();
        ids == [3, 4, 5]
    })
    .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"primary\",outcome=\"failed_over\"}",
            3,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"backup\",outcome=\"delivered\"}",
            3,
        )
        .await;
    primary
        .status
        .store(200, std::sync::atomic::Ordering::SeqCst);
    // (spans keep coming; the first after the cooldown is the probe, and its answer closes the breaker)
    let start = Instant::now();
    let mut n = 10u8;
    while router
        .metric("router_breaker_state{destination=\"primary\"}")
        .await
        != Some(0)
    {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{}",
            router.metrics().await
        );
        router.send(&[span(n, "x")]).await;
        n += 1;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(primary.count() >= 3, "the probe reached the primary");
}

/// A batch that is dropped (the destination refuses it) goes to the `dead_letter` destination
/// instead: counted `dead_lettered` at the first, delivered at the second.
#[tokio::test]
async fn a_refused_span_goes_to_the_dead_letter() {
    let (refusing, dead_letter) = (Raw::start().await, Raw::start().await);
    refusing
        .status
        .store(400, std::sync::atomic::Ordering::SeqCst);
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing: {{default: {{to: [a]}}}}\n",
            raw_dest("a", &refusing, "    dead_letter: dl\n"),
            raw_dest("dl", &dead_letter, "")
        ))
    })
    .await;
    router.send(&[span(1, "x"), span(2, "y")]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"dead_lettered\"}",
            2,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"dl\",outcome=\"delivered\"}",
            2,
        )
        .await;
    let mut ids = dead_letter.ids();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    assert_eq!(refusing.count(), 2, "not retried");
}

/// A request over the destination's `max_body` is split into requests that each fit; a span that
/// alone is over it is sent alone and, refused, counted.
#[tokio::test]
async fn a_body_over_max_body_is_split_and_a_lone_oversized_span_is_counted() {
    let d = Raw::start().await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n  a:\n    url: {}/v1/traces\n    allow_private: true\n    gzip: false\n    max_body: 2KB\n    batch: {{linger: 300ms}}\n    retry: {{max_attempts: 2, max_backoff: 50ms}}\nrouting: {{default: {{to: [a]}}}}\n",
            d.base()
        ))
    })
    .await;
    let note = "n".repeat(300);
    let spans: Vec<_> = (1..=20u8).map(|i| span(i, &note)).collect();
    router.send(&spans).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"delivered\"}",
            20,
        )
        .await;
    let reqs = d.all();
    assert!(reqs.len() >= 3, "{}", reqs.len());
    assert!(reqs.iter().all(|r| r.body.len() <= 2000));
    let mut ids = d.ids();
    ids.sort_unstable();
    assert_eq!(ids, (1..=20).collect::<Vec<u8>>());
    // (one span over the limit by itself: sent alone, the destination refuses it)
    d.answers.lock().unwrap().push_back((413, None));
    let before = d.count();
    router.send(&[span(50, &"z".repeat(5000))]).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"a\",outcome=\"dropped_4xx\"}",
            1,
        )
        .await;
    assert_eq!(d.count(), before + 1);
}

/// SIGTERM with a destination that never answers exits within `shutdown.drain` plus a small
/// slack, and counts what was left as dropped at shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_with_a_slow_destination_exits_within_the_drain() {
    let a = Destination::start(Answer::Hang).await;
    let mut router = Router::spawn(|p| {
        p.config(&format!(
            "shutdown: {{drain: 1s, grace: 0s}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [a]}}}}\n",
            a.url()
        ))
    })
    .await;
    assert_eq!(
        router.send(&[span(1, "x"), span(2, "y")]).await.status(),
        200
    );
    wait_until("the send began", || *a.requests.lock().unwrap() == 1).await;
    let start = std::time::Instant::now();
    router.signal("TERM");
    let status = router.exit().await;
    assert!(status.success(), "{status:?}\n{}", router.log());
    assert!(
        start.elapsed() < std::time::Duration::from_millis(2500),
        "{:?}",
        start.elapsed()
    );
    assert!(
        router.log().contains("\"dropped_shutdown\":2"),
        "{}",
        router.log()
    );
}

/// For `shutdown.grace` after SIGTERM `/readyz` is false while the listeners still take spans.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_keeps_accepting_for_the_grace_with_readyz_false() {
    let a = Destination::start(Answer::Ok).await;
    let mut router = Router::spawn(|p| {
        p.config(&format!(
            "shutdown: {{drain: 2s, grace: 1500ms}}\ndestinations:\n  a: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [a]}}}}\n",
            a.url()
        ))
    })
    .await;
    router.signal("TERM");
    wait_until("not ready", || {
        std::net::TcpStream::connect(("127.0.0.1", router.ports.admin)).is_ok()
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        503
    );
    assert_eq!(router.send(&[span(1, "late")]).await.status(), 200);
    assert!(router.exit().await.success());
    assert_eq!(a.notes(), ["late"]);
}

/// A client that holds a request open must not eat the whole drain: the listeners get half of
/// `shutdown.drain`, and the queues are flushed in the rest.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_connection_does_not_starve_the_queue_flush() {
    use tokio::io::AsyncWriteExt;
    let a = Destination::start(Answer::Slow(400)).await;
    let mut router = Router::spawn(|p| {
        p.config(&format!(
            "shutdown: {{drain: 2s, grace: 0s}}\ndestinations:\n  a:\n    url: {}\n    allow_private: true\n    batch: {{linger: 60s}}\ntransforms:\n  mark: {{set: {{app.env: test}}}}\nrouting:\n  default: {{transforms: [mark], to: [a]}}\n",
            a.url()
        ))
    })
    .await;
    assert_eq!(router.send(&[span(1, "queued")]).await.status(), 200);
    // (a request whose body never comes)
    let mut held = tokio::net::TcpStream::connect(("127.0.0.1", router.ports.otlp))
        .await
        .unwrap();
    held.write_all(
        b"POST /v1/traces HTTP/1.1\r\nhost: x\r\ncontent-type: application/x-protobuf\r\ncontent-length: 100\r\n\r\n",
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    router.signal("TERM");
    let status = router.exit().await;
    assert!(status.success(), "{status:?}\n{}", router.log());
    assert_eq!(a.notes(), ["queued"], "{}", router.log());
}

/// An export bigger than a whole empty `block` queue can never be taken, so retrying is
/// pointless: it is refused whole with 413 (no `Retry-After`) and INVALID_ARGUMENT, nothing
/// reaches the other destination, and the spans are counted `dropped_overflow` for the queue
/// they were too large for. Exporters treat both answers as non-retryable.
#[tokio::test]
async fn an_export_that_can_never_fit_a_block_queue_is_refused_for_good() {
    let a = Destination::start(Answer::Ok).await;
    let b = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing: {{default: {{to: [a, b]}}}}\n",
            dest("a", &a, ""),
            dest("b", &b, "    queue: {max_bytes: 1KiB, overflow: block}\n")
        ))
    })
    .await;
    let spans = [span(1, &"a".repeat(600)), span(2, &"b".repeat(600))];
    let answer = router.send(&spans).await;
    assert_eq!(answer.status(), 413);
    assert!(!answer.headers().contains_key("retry-after"));
    assert_eq!(
        grpc_call(
            router.ports.grpc,
            TRACE_EXPORT,
            &[],
            None,
            &otlp::encode_spans(&spans)
        )
        .await
        .status,
        "3"
    );
    router
        .wait_metric(
            "router_spans_total{destination=\"b\",outcome=\"dropped_overflow\"}",
            4,
        )
        .await;
    assert_eq!(
        router
            .metric("router_spans_total{destination=\"a\",outcome=\"dropped_overflow\"}")
            .await,
        None,
        "only the destination it was too large for is charged"
    );
    assert_eq!(router.send(&[span(3, "small")]).await.status(), 200);
    wait_until("both destinations", || {
        a.received() >= 1 && b.received() >= 1
    })
    .await;
    assert_eq!(a.notes(), ["small"], "the refused exports reached nobody");
    assert_eq!(b.notes(), ["small"]);
}

/// A span with `lane` set, for routes that `when` on it.
fn kind(mut s: otlp::Span, kind: &str) -> otlp::Span {
    s.attributes
        .push(("lane".into(), otlp::Value::Str(kind.into())));
    s
}

/// A full `block` queue holds back only the exports routed to it: an export that fits is
/// refused whole (429 with `Retry-After`, nothing reaches the other destination), and a span
/// routed only to another destination is accepted.
#[tokio::test]
async fn a_full_block_queue_leaves_unrelated_routes_usable() {
    let (busy, free) = (
        Destination::start(Answer::Hang).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  routes:\n    - {{name: b, when: {{lane: busy}}, to: [busy]}}\n    - {{name: f, when: {{lane: free}}, to: [free]}}\n    - {{name: both, when: {{lane: both}}, to: [busy, free]}}\n",
            dest("busy", &busy, "    queue: {max_bytes: 1KiB, overflow: block}\n"),
            dest("free", &free, "")
        ))
    })
    .await;
    // (the span and its raw body together fill over 90% of the queue and fit in it)
    let fill = kind(span(1, &"f".repeat(200)), "busy");
    assert_eq!(router.send(&[fill]).await.status(), 200);
    let held = router.send(&[kind(span(2, "small"), "busy")]).await;
    assert_eq!(held.status(), 429);
    assert!(held.headers().contains_key("retry-after"));
    let both = router.send(&[kind(span(3, "both"), "both")]).await;
    assert_eq!(both.status(), 429);
    assert_eq!(
        router.send(&[kind(span(4, "ok"), "free")]).await.status(),
        200
    );
    wait_until("the free destination", || free.received() >= 1).await;
    assert_eq!(free.notes(), ["ok"], "the refused export reached nobody");
}

/// A destination that answers 2xx with `partialSuccess.rejectedSpans` (or log records) has those
/// spans counted `rejected`, not `delivered`; a required wait for them fails (503 over HTTP,
/// UNAVAILABLE over gRPC) so the exporter retries, and the router itself never resends.
#[tokio::test]
async fn a_partial_rejection_is_counted_and_fails_required_waits() {
    let a = Destination::start(Answer::Partial).await;
    let router=Router::spawn(|p|p.config(&format!("ingest: {{ack: {{mode: delivered}}}}\ndestinations:\n{}routing: {{default: {{to: [a]}}}}\n", dest("a",&a,"    required: true\n    logs: true\n")))).await;
    assert_eq!(
        router.send(&[span(1, "a"), span(2, "b")]).await.status(),
        503
    );
    let over_grpc = grpc_call(
        router.ports.grpc,
        TRACE_EXPORT,
        &[],
        None,
        &otlp::encode_spans(&[span(3, "c")]),
    )
    .await;
    assert_eq!(over_grpc.status, "14", "UNAVAILABLE");
    router
        .post_to(
            "/v1/logs",
            "application/x-protobuf",
            &[],
            otlp::encode_logs(&[otlp::Log::default(), otlp::Log::default()]),
        )
        .await;
    // (the fake rejects one record of every request: 1 of 2 spans, the 1 span, 1 of 2 logs)
    for (signal, outcome, n) in [
        ("spans", "delivered", 1),
        ("spans", "rejected", 2),
        ("logs", "delivered", 1),
        ("logs", "rejected", 1),
    ] {
        router
            .wait_metric(
                &format!("router_{signal}_total{{destination=\"a\",outcome=\"{outcome}\"}}"),
                n,
            )
            .await;
    }
    assert_eq!(*a.requests.lock().unwrap(), 3, "no request was resent");
}
