//! Load tool: sends OTLP/HTTP protobuf batches of GenAI spans to a router at a target rate and
//! reports what came back. It also starts the fake destinations the router is configured with.
//!
//! ```text
//! cargo run --release -p openspans --example load -- \
//!     --url http://127.0.0.1:4318 --metrics http://127.0.0.1:9464 \
//!     --rate 5000 --seconds 20 --clients 4 --sinks 2 --sink-port 19001
//! ```
//!
//! Destination `i` listens on `--sink-port + i` (answers 200, counts spans).
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use otlp::{Span, Value};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const BATCH: usize = 100;
const POOL: usize = 64;

struct Args {
    url: String,
    metrics: String,
    rate: f64,
    seconds: u64,
    clients: usize,
    sinks: u16,
    sink_port: u16,
}

fn args() -> Args {
    let mut a = Args {
        url: "http://127.0.0.1:4318".into(),
        metrics: "http://127.0.0.1:9464".into(),
        rate: 5000.0,
        seconds: 20,
        clients: 4,
        sinks: 2,
        sink_port: 19001,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().unwrap_or_default();
        match k.as_str() {
            "--url" => a.url = v,
            "--metrics" => a.metrics = v,
            "--rate" => a.rate = v.parse().unwrap(),
            "--seconds" => a.seconds = v.parse().unwrap(),
            "--clients" => a.clients = v.parse().unwrap(),
            "--sinks" => a.sinks = v.parse().unwrap(),
            "--sink-port" => a.sink_port = v.parse().unwrap(),
            _ => panic!("unknown flag {k}"),
        }
    }
    a
}

/// A realistic GenAI chat span: ~20 attributes, a ~2 KB JSON `gen_ai.input.messages`.
fn span(n: u64) -> Span {
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&n.to_be_bytes());
    id[8..].copy_from_slice(&(n.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_be_bytes());
    let user = format!("user{n}@example.com");
    let text = format!(
        "Summarise the ticket from {user}, call +1 415 555 2671 if unclear. {}",
        "The quick brown fox jumps over the lazy dog. ".repeat(18)
    );
    let messages = format!(
        r#"[{{"role":"system","parts":[{{"type":"text","content":"You are a helpful assistant."}}]}},{{"role":"user","parts":[{{"type":"text","content":"{text}"}}]}}]"#
    );
    let s = |k: &str, v: &str| (k.to_string(), Value::Str(v.to_string()));
    let i = |k: &str, v: i64| (k.to_string(), Value::Int(v));
    Span {
        trace_id: id,
        span_id: id[..8].try_into().unwrap(),
        name: "chat gpt-4o".into(),
        kind: 3,
        start_ns: 1_700_000_000_000_000_000,
        end_ns: 1_700_000_001_200_000_000,
        attributes: vec![
            s("gen_ai.operation.name", "chat"),
            s("gen_ai.system", "openai"),
            s("gen_ai.provider.name", "openai"),
            s("gen_ai.request.model", "gpt-4o"),
            s("gen_ai.response.model", "gpt-4o-2024-08-06"),
            s("gen_ai.response.id", "chatcmpl-9x8y7z"),
            i("gen_ai.usage.input_tokens", 512),
            i("gen_ai.usage.output_tokens", 128),
            ("gen_ai.request.temperature".into(), Value::Double(0.2)),
            i("gen_ai.request.max_tokens", 1024),
            (
                "gen_ai.response.finish_reasons".into(),
                Value::Array(vec![Value::Str("stop".into())]),
            ),
            s("gen_ai.conversation.id", &format!("conv-{}", n / 10)),
            s("gen_ai.input.messages", &messages),
            s(
                "gen_ai.output.messages",
                r#"[{"role":"assistant","parts":[{"type":"text","content":"Done."}],"finish_reason":"stop"}]"#,
            ),
            s("server.address", "api.openai.com"),
            i("server.port", 443),
            s("user.id", &user),
            s("session.id", &format!("sess-{}", n / 50)),
            s("deployment.environment", "production"),
            s("app.feature", "ticket-summary"),
        ],
        resource: vec![
            s("service.name", "checkout-agent"),
            s("service.version", "1.4.2"),
            s("deployment.environment", "production"),
            s("host.name", "pod-7f9c"),
        ]
        .into(),
        ..Span::default()
    }
}

#[derive(Default)]
struct Hist(Mutex<Vec<f64>>);
impl Hist {
    fn add(&self, d: Duration) {
        self.0.lock().unwrap().push(d.as_secs_f64() * 1e3);
    }
    fn q(&self, q: f64) -> f64 {
        let mut v = self.0.lock().unwrap().clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if v.is_empty() {
            return f64::NAN;
        }
        v[((v.len() as f64 - 1.0) * q).round() as usize]
    }
}

async fn sink(port: u16, count: Arc<AtomicU64>) {
    let l = tokio::net::TcpListener::bind(("127.0.0.1", port))
        .await
        .unwrap();
    loop {
        let Ok((c, _)) = l.accept().await else { return };
        let count = count.clone();
        tokio::spawn(async move {
            let svc = service_fn(move |req: Request<Incoming>| {
                let count = count.clone();
                async move {
                    let gz = req
                        .headers()
                        .get("content-encoding")
                        .is_some_and(|v| v == "gzip");
                    let body = req
                        .into_body()
                        .collect()
                        .await
                        .map(|b| b.to_bytes())
                        .unwrap_or_default();
                    let body = if gz {
                        otlp::gunzip(&body, otlp::MAX_REQUEST).unwrap_or_default()
                    } else {
                        body.to_vec()
                    };
                    if let Ok(d) = otlp::decode_protobuf::<Span>(&body) {
                        count.fetch_add(d.records.len() as u64, Ordering::Relaxed);
                    }
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::new())))
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(c), svc)
                .await;
        });
    }
}

async fn scrape(
    c: &Client<hyper_util::client::legacy::connect::HttpConnector, Full<Bytes>>,
    url: &str,
) -> String {
    let r = c.get(format!("{url}/metrics").parse().unwrap()).await;
    match r {
        Ok(r) => String::from_utf8_lossy(&r.into_body().collect().await.unwrap().to_bytes()).into(),
        Err(e) => format!("scrape failed: {e}"),
    }
}

/// The `q` quantile (seconds) from a Prometheus histogram's cumulative buckets, as the upper
/// bound of the bucket that holds it.
fn histogram_q(text: &str, name: &str, q: f64) -> Option<f64> {
    let mut buckets: Vec<(f64, f64)> = vec![];
    for l in text.lines() {
        let Some(rest) = l.strip_prefix(&format!("{name}_bucket{{le=\"")) else {
            continue;
        };
        let (le, n) = rest.split_once("\"} ")?;
        let le = if le == "+Inf" {
            f64::INFINITY
        } else {
            le.parse().ok()?
        };
        buckets.push((le, n.parse().ok()?));
    }
    let total = buckets.last()?.1;
    buckets
        .iter()
        .find(|(_, n)| *n >= total * q)
        .map(|(le, _)| *le)
}

#[tokio::main]
async fn main() {
    let a = args();
    let counts: Vec<Arc<AtomicU64>> = (0..a.sinks).map(|_| Arc::default()).collect();
    for (i, c) in counts.iter().enumerate() {
        tokio::spawn(sink(a.sink_port + i as u16, c.clone()));
    }
    let bodies: Arc<Vec<Bytes>> = Arc::new(
        (0..POOL as u64)
            .map(|p| {
                let spans: Vec<Span> = (0..BATCH as u64).map(|j| span(p * 1000 + j)).collect();
                Bytes::from(otlp::encode_spans(&spans))
            })
            .collect(),
    );
    println!("batch body: {} bytes for {BATCH} spans", bodies[0].len());
    let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new())
        .pool_max_idle_per_host(a.clients)
        .build_http();
    // Distinct trace ids per batch matter for sampling and grouping, not for this load; the pool is cycled.
    let hist = Arc::new(Hist::default());
    let sent = Arc::new(AtomicU64::new(0));
    let failed = Arc::new(AtomicU64::new(0));
    let per_client_period = Duration::from_secs_f64(a.clients as f64 * BATCH as f64 / a.rate);
    let start = Instant::now();
    let end = start + Duration::from_secs(a.seconds);
    let mut tasks = vec![];
    for k in 0..a.clients {
        let (client, bodies, hist, sent, failed) = (
            client.clone(),
            bodies.clone(),
            hist.clone(),
            sent.clone(),
            failed.clone(),
        );
        let url = format!("{}/v1/traces", a.url);
        let a_clients = a.clients;
        tasks.push(tokio::spawn(async move {
            // (staggered: clients that tick together make bursts, which a steady exporter fleet does not)
            tokio::time::sleep(per_client_period.mul_f64(k as f64 / a_clients as f64)).await;
            let mut tick = tokio::time::interval(per_client_period);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut n = k;
            while Instant::now() < end {
                tick.tick().await;
                let body = bodies[n % POOL].clone();
                n += 1;
                let req = Request::post(&url)
                    .header("content-type", "application/x-protobuf")
                    .body(Full::new(body))
                    .unwrap();
                let t = Instant::now();
                match client.request(req).await {
                    Ok(r) => {
                        let ok = r.status().is_success();
                        let _ = r.into_body().collect().await;
                        hist.add(t.elapsed());
                        if ok {
                            sent.fetch_add(BATCH as u64, Ordering::Relaxed);
                        } else {
                            failed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    let took = start.elapsed().as_secs_f64();
    let sent = sent.load(Ordering::Relaxed);
    // let the router drain before counting what the destinations got
    let want = sent;
    let drain = Instant::now();
    while drain.elapsed() < Duration::from_secs(10)
        && counts.iter().any(|c| c.load(Ordering::Relaxed) < want)
    {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let m = scrape(&client, &a.metrics).await;
    let ms =
        |q: f64| histogram_q(&m, "router_ingest_to_send_seconds", q).map_or(f64::NAN, |s| s * 1e3);
    println!(
        "target rate     : {:.0} spans/s for {}s, {} clients",
        a.rate, a.seconds, a.clients
    );
    println!(
        "achieved rate   : {:.0} spans/s ({} spans accepted, {} failed requests)",
        sent as f64 / took,
        sent,
        failed.load(Ordering::Relaxed)
    );
    println!(
        "ingest answer   : p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms",
        hist.q(0.5),
        hist.q(0.95),
        hist.q(0.99)
    );
    for (i, c) in counts.iter().enumerate() {
        println!(
            "delivered sink{i} : {} of {}",
            c.load(Ordering::Relaxed),
            want
        );
    }
    println!(
        "ingest-to-send  : p50 <= {:.0} ms, p95 <= {:.0} ms, p99 <= {:.0} ms (router histogram bucket bounds)",
        ms(0.5),
        ms(0.95),
        ms(0.99)
    );
}
