//! The admin API: what the router says of its destinations and config, route tests, probes, and its token.
use crate::support::*;
use serde_json::Value as Json;

const SPAN_JSON: &str = r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"svc"}}]},"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"chat gpt-4o","attributes":[{"key":"note","value":{"stringValue":"mail me@x.io"}}]}]}]}]}"#;

async fn get_json(r: &Router, path: &str) -> Json {
    serde_json::from_slice(&r.get(r.ports.admin, path).await.bytes().await.unwrap()).unwrap()
}

async fn post_json(r: &Router, path: &str, body: &str) -> (u16, Json) {
    let res = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", r.ports.admin))
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    (
        res.status().as_u16(),
        serde_json::from_slice(&res.bytes().await.unwrap()).unwrap_or(Json::Null),
    )
}

async fn setup(server_extra: &str) -> (Router, Destination) {
    let a = Destination::start(Answer::Ok).await;
    let dead = dead_url();
    let r = Router::spawn(|p| {
        let c = p.config(&format!(
            "destinations:\n  a: {{url: '{}?token=hunter2', allow_private: true, headers: {{authorization: 'Bearer topsecret'}}, batch: {{linger: 10ms}}, required: true}}\n  down: {{url: {dead}, allow_private: true, batch: {{linger: 10ms}}, retry: {{max_attempts: 1, timeout: 200ms}}}}\ntransforms:\n  pii: {{redact: {{patterns: [email]}}}}\nrouting:\n  routes:\n    - {{name: scrub, to: [a], transforms: [pii]}}\n    - {{name: raw, to: [down]}}\n",
            a.url()
        ));
        c.replacen("server:\n", &format!("server:\n{server_extra}"), 1)
    })
    .await;
    (r, a)
}

/// The destinations are listed with their state, without credentials.
#[tokio::test]
async fn destinations_are_listed_with_their_state_and_no_credentials() {
    let (router, a) = setup("").await;
    router.send(&[span(1, "x")]).await;
    wait_until("delivered", || a.received() == 1).await;
    router
        .wait_metric(
            "router_spans_total{destination=\"down\",outcome=\"dropped_retries\"}",
            1,
        )
        .await;
    let list = get_json(&router, "/v1/admin/destinations").await;
    let find = |n: &str| {
        list["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == n)
            .unwrap()
            .clone()
    };
    let (a, down) = (find("a"), find("down"));
    assert_eq!(
        (a["kind"].clone(), a["required"].clone()),
        (Json::from("otlp"), Json::from(true))
    );
    assert!(a["url"].as_str().unwrap().ends_with("/v1/traces"));
    assert!(a["last_success_unix"].as_u64().unwrap() > 1_700_000_000);
    assert_eq!(a["spans"]["delivered"], 1);
    assert_eq!(a["queue_bytes"], 0);
    assert_eq!(down["last_error"], "no answer");
    assert!(down["last_success_unix"].is_null());
    let text = list.to_string();
    assert!(
        !text.contains("hunter2") && !text.contains("topsecret"),
        "{text}"
    );
}

/// The effective config is shown, with credentials redacted.
#[tokio::test]
async fn the_config_is_shown_with_credentials_redacted() {
    let (router, _a) = setup("  admin_token: tok-123\n").await;
    let r = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/admin/config",
            router.ports.admin
        ))
        .bearer_auth("tok-123")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(
        text.contains("destinations") && text.contains("scrub"),
        "{text}"
    );
    for leaked in ["topsecret", "tok-123"] {
        assert!(!text.contains(leaked), "{leaked} in {text}");
    }
    assert!(text.contains("<redacted>"));
}

/// A route test shows the routes, and each destination's transformed span, and sends nothing.
#[tokio::test]
async fn a_route_test_shows_each_destinations_span_and_sends_nothing() {
    let (router, a) = setup("").await;
    let (status, out) = post_json(&router, "/v1/debug/route", SPAN_JSON).await;
    assert_eq!(status, 200);
    let s = &out["spans"][0];
    assert_eq!(s["routes"], serde_json::json!(["scrub", "raw"]));
    let to_a = s["destinations"]["a"]["span"].to_string();
    assert!(
        to_a.contains("[REDACTED]") && !to_a.contains("me@x.io"),
        "{to_a}"
    );
    assert!(
        s["destinations"]["down"]["span"]
            .to_string()
            .contains("me@x.io")
    );
    assert_eq!(post_json(&router, "/v1/debug/route", "{ nope").await.0, 400);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(a.received(), 0, "nothing was sent");
}

/// A probe sends an empty export and reports the status and the time; an unknown name is 404.
#[tokio::test]
async fn a_probe_reports_status_and_latency() {
    let (router, a) = setup("").await;
    let (status, out) = post_json(&router, "/v1/admin/destinations/a/probe", "").await;
    assert_eq!((status, out["status"].clone()), (200, Json::from(200)));
    assert!(out["latency_ms"].is_u64());
    assert_eq!(*a.requests.lock().unwrap(), 1);
    assert!(a.spans.lock().unwrap().is_empty());
    let (status, out) = post_json(&router, "/v1/admin/destinations/down/probe", "").await;
    assert_eq!(
        (status, out["status"].clone()),
        (200, Json::Null),
        "no answer"
    );
    assert_eq!(
        post_json(&router, "/v1/admin/destinations/nope/probe", "")
            .await
            .0,
        404
    );
}

/// With an admin token, the admin endpoints need it; health stays open for the platform's probes.
#[tokio::test]
async fn the_admin_token_guards_the_admin_endpoints_only() {
    let (router, _a) = setup("  admin_token: tok-123\n").await;
    assert_eq!(
        router
            .get(router.ports.admin, "/v1/admin/destinations")
            .await
            .status(),
        401
    );
    assert_eq!(
        post_json(&router, "/v1/debug/route", SPAN_JSON).await.0,
        401
    );
    assert_eq!(
        router.get(router.ports.admin, "/healthz").await.status(),
        200
    );
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
    let r = reqwest::Client::new()
        .get(format!(
            "http://127.0.0.1:{}/v1/admin/destinations",
            router.ports.admin
        ))
        .bearer_auth("wrong")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

/// With the admin port open to the network and no `admin_token`, `/v1/admin/*` and
/// `/v1/debug/*` are refused (403); health and readiness still answer.
#[tokio::test]
async fn debug_and_probe_need_a_token_when_admin_is_not_loopback() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        format!(
            "server:\n  otlp_http: 127.0.0.1:{}\n  otlp_grpc: 127.0.0.1:{}\n  admin: 0.0.0.0:{}\n  metrics: 127.0.0.1:{}\ndestinations:\n  a: {{url: '{}', allow_private: true}}\nrouting: {{default: {{to: [a]}}}}\n",
            p.otlp, p.grpc, p.admin, p.metrics, a.url()
        )
    })
    .await;
    assert_eq!(
        post_json(&router, "/v1/debug/route", SPAN_JSON).await.0,
        403
    );
    assert_eq!(
        post_json(&router, "/v1/admin/destinations/a/probe", "")
            .await
            .0,
        403
    );
    assert_eq!(*a.requests.lock().unwrap(), 0, "nothing was probed");
    assert_eq!(
        router
            .get(router.ports.admin, "/v1/admin/destinations")
            .await
            .status(),
        403
    );
    assert_eq!(
        router
            .get(router.ports.admin, "/v1/admin/config")
            .await
            .status(),
        403
    );
    assert_eq!(
        router.get(router.ports.admin, "/healthz").await.status(),
        200
    );
    assert_eq!(
        router.get(router.ports.admin, "/readyz").await.status(),
        200
    );
}

#[tokio::test]
async fn preview_preserves_schema_levels_and_drop_counts() {
    let (router, _a) = setup("").await;
    let mut body: serde_json::Value = serde_json::from_str(SPAN_JSON).unwrap();
    let rs = &mut body["resourceSpans"][0];
    rs["schemaUrl"] = "resource".into();
    rs["scopeSpans"][0]["schemaUrl"] = "scope".into();
    rs["scopeSpans"][0]["spans"][0]["droppedEventsCount"] = 2.into();
    let (_, out) = post_json(&router, "/v1/debug/route", &body.to_string()).await;
    let got = &out["spans"][0]["destinations"]["a"]["span"]["resourceSpans"][0];
    assert_eq!(got["schemaUrl"], "resource");
    assert_eq!(got["scopeSpans"][0]["schemaUrl"], "scope");
    assert_eq!(got["scopeSpans"][0]["spans"][0]["droppedEventsCount"], 2);
}
