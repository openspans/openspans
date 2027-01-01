//! Running it: readiness, metrics, and reloading the config (on SIGHUP and when the file changes).
use crate::support::*;

fn config(dest: &Destination, name: &str) -> String {
    format!(
        "destinations:\n  {name}: {{url: {}, allow_private: true, batch: {{linger: 10ms}}}}\nrouting: {{default: {{to: [{name}]}}}}\n",
        dest.url()
    )
}

/// `/readyz` goes false when the queues pass 90% of the memory cap, before ingest is refused.
#[tokio::test]
async fn readiness_goes_false_above_ninety_percent_of_the_memory_cap() {
    let a = Destination::start(Answer::Hang).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "limits: {{memory_bytes: 3000}}\n{}",
            config(&a, "a")
        ))
    })
    .await;
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
    assert_eq!(
        router.send(&[span(1, &"x".repeat(2500))]).await.status(),
        200
    );
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        503
    );
    assert_eq!(
        router.get(router.ports.admin, "/healthz").await.status(),
        200,
        "alive, only not ready"
    );
}

/// The latency from receipt to a 2xx is a histogram an operator can read the P95 from.
#[tokio::test]
async fn the_ingest_to_send_latency_is_a_histogram() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&config(&a, "a"))).await;
    router.send(&[span(1, "x"), span(2, "y")]).await;
    router
        .wait_metric("router_ingest_to_send_seconds_count", 2)
        .await;
    let text = router.metrics().await;
    assert!(
        text.contains("# TYPE router_ingest_to_send_seconds histogram"),
        "{text}"
    );
    assert!(
        text.contains("router_ingest_to_send_seconds_bucket{le=\"+Inf\"} 2"),
        "{text}"
    );
}

/// Editing the config file reloads it without a signal (a ConfigMap swap does the same): new spans go to the new destination.
#[tokio::test]
async fn a_changed_config_file_is_reloaded_without_a_signal() {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| p.config(&config(&a, "a"))).await;
    router.send(&[span(1, "to a")]).await;
    wait_until("a", || a.received() == 1).await;
    std::fs::write(
        router.dir.path().join("config.yaml"),
        router.ports.config(&config(&b, "b")),
    )
    .unwrap();
    router
        .wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    router.send(&[span(2, "to b")]).await;
    wait_until("b", || b.received() == 1).await;
    assert_eq!((a.received(), b.notes()), (1, vec!["to b".to_string()]));
}

/// An empty secret file is named in the log at start, and one that empties later at the reload: the
/// destination would refuse every span, and the 401s do not say why.
#[tokio::test]
async fn an_empty_secret_is_named_in_the_log() {
    let a = Destination::start(Answer::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let key = |name| write(dir.path(), name, "\n").display().to_string();
    let (old, new) = (key("old"), key("new"));
    let config = |key: &str| {
        format!(
            "destinations: {{a: {{url: {}, allow_private: true, headers: {{authorization: 'Bearer ${{file:{key}}}'}}}}}}",
            a.url()
        )
    };
    let named = |key: &str| format!("${{file:{key}}}: its value is empty");
    let router = Router::spawn(|p| p.config(&config(&old))).await;
    assert!(router.log().contains(&named(&old)), "{}", router.log());
    std::fs::write(
        router.dir.path().join("config.yaml"),
        router.ports.config(&config(&new)),
    )
    .unwrap();
    router
        .wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    wait_until("the new name", || router.log().contains(&named(&new))).await;
}

/// A reload that fails validation is counted and logged, and the running config keeps serving.
#[tokio::test]
async fn a_bad_config_file_never_replaces_a_good_one() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&config(&a, "a"))).await;
    std::fs::write(
        router.dir.path().join("config.yaml"),
        "destinations: {a: {url: 'http://x.example.com', retries: 3}}",
    )
    .unwrap();
    router
        .wait_metric("router_config_reloads_total{result=\"error\"}", 1)
        .await;
    assert_eq!(router.send(&[span(1, "still a")]).await.status(), 200);
    wait_until("a", || a.received() == 1).await;
    assert!(router.log().contains("reload refused"), "{}", router.log());
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
}

/// SIGHUP reloads too.
#[tokio::test]
async fn sighup_reloads_the_config() {
    let (a, b) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| p.config(&config(&a, "a"))).await;
    std::fs::write(
        router.dir.path().join("config.yaml"),
        router.ports.config(&config(&b, "b")),
    )
    .unwrap();
    router.signal("HUP");
    router
        .wait_metrics_contain(&["router_config_reloads_total{result=\"ok\"}"])
        .await;
    router.send(&[span(1, "to b")]).await;
    wait_until("b", || b.received() == 1).await;
}

/// What the old config had queued when a reload swapped it is still delivered, to the old
/// destination, and none of it is counted dropped: a reload loses nothing silently.
#[tokio::test]
async fn a_reload_delivers_what_the_old_config_had_queued() {
    let (a, b) = (
        Destination::start(Answer::Slow(300)).await,
        Destination::start(Answer::Ok).await,
    );
    let slow = |d: &Destination| {
        format!(
            "destinations:\n  a: {{url: {}, allow_private: true, max_in_flight: 1, batch: {{max_spans: 1, linger: 5ms}}}}\nrouting: {{default: {{to: [a]}}}}\n",
            d.url()
        )
    };
    let router = Router::spawn(|p| p.config(&slow(&a))).await;
    for i in 0..4 {
        assert_eq!(router.send(&[span(i + 1, "old")]).await.status(), 200);
    }
    std::fs::write(
        router.dir.path().join("config.yaml"),
        router.ports.config(&slow(&b)),
    )
    .unwrap();
    router.signal("HUP");
    router
        .wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    router.send(&[span(9, "new")]).await;
    wait_until("the old queue is delivered to a", || a.received() == 4).await;
    wait_until("the new span reaches b", || b.received() == 1).await;
    let m = router.metrics().await;
    assert!(!m.contains("dropped"), "{m}");
}

/// SIGTERM right after a reload still flushes and counts the old state's queued spans (the old
/// drain and the current drain share the one shutdown deadline). The old destination is slow
/// enough that the deadline expires: every span is then delivered or counted `dropped_shutdown`,
/// none lost.
#[tokio::test(flavor = "multi_thread")]
async fn sigterm_right_after_a_reload_flushes_the_old_state() {
    let (a, b) = (
        Destination::start(Answer::Slow(150)).await,
        Destination::start(Answer::Ok).await,
    );
    let cfg = |d: &Destination, name: &str| {
        format!(
            "shutdown: {{drain: 375ms, grace: 0s}}\ndestinations:\n  {name}: {{url: {}, allow_private: true, max_in_flight: 1, batch: {{max_spans: 1, linger: 5ms}}}}\nrouting: {{default: {{to: [{name}]}}}}\n",
            d.url()
        )
    };
    let mut router = Router::spawn(|p| p.config(&cfg(&a, "a"))).await;
    for i in 1..=4 {
        assert_eq!(router.send(&[span(i, "old")]).await.status(), 200);
    }
    std::fs::write(
        router.dir.path().join("config.yaml"),
        router.ports.config(&cfg(&b, "b")),
    )
    .unwrap();
    router.signal("HUP");
    router
        .wait_metric("router_config_reloads_total{result=\"ok\"}", 1)
        .await;
    router.signal("TERM");
    let status = router.exit().await;
    assert!(status.success(), "{status:?}\n{}", router.log());
    // (the destination records a span once it has answered it; the router logs what it counted)
    let log = router.log();
    let dropped: usize = log
        .lines()
        .filter(|l| l.contains("\"stopped\""))
        .find_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            v.pointer("/fields/dropped_shutdown")?.as_u64()
        })
        .expect("the stopped line carries dropped_shutdown") as usize;
    assert!(dropped >= 1, "the drain deadline did not expire\n{log}");
    assert_eq!(a.received() + dropped, 4, "{log}");
}
