//! Helpers for scenarios: spawn the router, a fake destination, wait for a condition.
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use otlp::{Log, Span, Value};
use std::net::SocketAddr;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A free local port that no other scenario gets: each is given once, from below the range the
/// system picks from for port 0. (One from port 0 is free for the taking again until it is used: a
/// scenario's "dead" destination came alive as another's receiver.)
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    // (runs side by side start apart)
    let start = std::process::id() as u16 % 200 * 100;
    loop {
        let port = 10_000 + (start + NEXT.fetch_add(1, Ordering::Relaxed)) % 20_000;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub async fn wait_until(what: &str, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "gave up waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A span a test sends, `n` making its ids.
pub fn span(n: u8, note: &str) -> Span {
    Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: format!("span {n}"),
        start_ns: 1,
        end_ns: 2,
        attributes: vec![("note".into(), Value::Str(note.into()))],
        resource: vec![("service.name".to_string(), Value::Str("acceptance".into()))].into(),
        ..Span::default()
    }
}

/// How a fake destination answers.
#[derive(Clone, Copy, PartialEq)]
pub enum Answer {
    Ok,
    /// Takes the request and never answers.
    Hang,
    Partial,
    RetryAfter,
    Status(u16),
    /// Takes the spans after this many milliseconds.
    Slow(u64),
}

/// A destination: a real server on a real port that records the spans it is sent.
#[derive(Clone)]
pub struct Destination {
    pub addr: SocketAddr,
    pub spans: Arc<Mutex<Vec<Span>>>,
    pub requests: Arc<Mutex<u32>>,
    /// The log records it was sent.
    pub logs: Arc<Mutex<Vec<Log>>>,
    /// The decoded request bodies it was sent, as bytes.
    pub bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    /// Each request's path and headers.
    pub seen: Arc<Mutex<Vec<(String, hyper::HeaderMap)>>>,
}

impl Destination {
    pub async fn start(answer: Answer) -> Destination {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let d = Destination {
            addr: listener.local_addr().unwrap(),
            spans: Default::default(),
            requests: Default::default(),
            logs: Default::default(),
            bodies: Default::default(),
            seen: Default::default(),
        };
        let state = d.clone();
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
                            let body = body.collect().await.unwrap().to_bytes();
                            *state.requests.lock().unwrap() += 1;
                            state
                                .seen
                                .lock()
                                .unwrap()
                                .push((parts.uri.path().to_string(), parts.headers.clone()));
                            if answer == Answer::Hang {
                                std::future::pending::<()>().await;
                            }
                            if let Answer::Slow(ms) = answer {
                                tokio::time::sleep(Duration::from_millis(ms)).await;
                            }
                            let status = match answer {
                                Answer::Status(s) => s,
                                Answer::RetryAfter => 503,
                                _ => {
                                    let body = match parts
                                        .headers
                                        .get("content-encoding")
                                        .map(|v| v.as_bytes())
                                    {
                                        Some(b"gzip") => {
                                            otlp::gunzip(&body, otlp::MAX_REQUEST).unwrap()
                                        }
                                        _ => body.to_vec(),
                                    };
                                    if !parts.uri.path().ends_with("/v1/logs") {
                                        state.bodies.lock().unwrap().push(body.clone());
                                    }
                                    let json = parts.headers.get("content-type").is_some_and(|v| {
                                        v.as_bytes().starts_with(b"application/json")
                                    });
                                    if parts.uri.path().ends_with("/v1/logs") {
                                        let got = match json {
                                            true => {
                                                otlp::decode_json::<Log>(&body).unwrap().records
                                            }
                                            false => {
                                                otlp::decode_protobuf::<Log>(&body).unwrap().records
                                            }
                                        };
                                        state.logs.lock().unwrap().extend(got);
                                    } else {
                                        let got = match json {
                                            true => {
                                                otlp::decode_json::<Span>(&body).unwrap().records
                                            }
                                            false => {
                                                otlp::decode_protobuf::<Span>(&body)
                                                    .unwrap()
                                                    .records
                                            }
                                        };
                                        state.spans.lock().unwrap().extend(got);
                                    }
                                    200
                                }
                            };
                            let mut response = Response::builder().status(status);
                            if answer == Answer::RetryAfter {
                                response = response.header("retry-after", "1");
                            }
                            Ok::<_, std::convert::Infallible>(
                                response
                                    .body(Full::new(if answer == Answer::Partial {
                                        Bytes::from_static(&[10, 2, 8, 1])
                                    } else {
                                        Bytes::new()
                                    }))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(s), svc)
                        .await;
                });
            }
        });
        d
    }

    /// The URL to put in a config.
    pub fn url(&self) -> String {
        format!("http://{}/v1/traces", self.addr)
    }

    /// The header `name` of each request it was sent (for the traces path).
    pub fn header(&self, name: &str) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let values = seen
            .iter()
            .filter(|(p, _)| p.ends_with("/v1/traces"))
            .filter_map(|(_, h)| h.get(name));
        values.map(|v| v.to_str().unwrap().to_string()).collect()
    }

    pub fn received(&self) -> usize {
        self.spans.lock().unwrap().len()
    }

    pub fn notes(&self) -> Vec<String> {
        let spans = self.spans.lock().unwrap();
        let notes = spans.iter().filter_map(|s| match &s.attributes[0].1 {
            Value::Str(n) => Some(n.clone()),
            _ => None,
        });
        notes.collect()
    }
}

/// A URL nobody listens on.
pub fn dead_url() -> String {
    format!("http://127.0.0.1:{}/v1/traces", free_port())
}

pub struct Ports {
    pub otlp: u16,
    pub grpc: u16,
    pub admin: u16,
    pub metrics: u16,
}

impl Ports {
    pub fn new() -> Ports {
        Ports {
            otlp: free_port(),
            grpc: free_port(),
            admin: free_port(),
            metrics: free_port(),
        }
    }

    /// The `server:` section of a config on these ports; `rest` is the operator's other sections.
    pub fn config(&self, rest: &str) -> String {
        format!(
            "server:\n  otlp_http: 127.0.0.1:{}\n  otlp_grpc: 127.0.0.1:{}\n  admin: 127.0.0.1:{}\n  metrics: 127.0.0.1:{}\n{rest}",
            self.otlp, self.grpc, self.admin, self.metrics
        )
    }
}

/// The binary, running.
pub struct Router {
    child: Child,
    pub ports: Ports,
    pub dir: tempfile::TempDir,
    http: reqwest::Client,
    /// Held by a quick start for as long as it runs: it uses the default ports.
    turn: Option<tokio::sync::MutexGuard<'static, ()>>,
}

static QUICK_START: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Scenarios that use the quick start's default ports take turns: wait for yours, and hold it
/// while anything else holds those ports.
pub async fn quick_start_turn() -> tokio::sync::MutexGuard<'static, ()> {
    QUICK_START.lock().await
}

/// The binary, with none of the operator's settings from the shell that runs the tests.
pub fn binary() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_openspans"));
    for k in [
        "OPENSPANS_CONFIG",
        "OPENSPANS_DESTINATIONS",
        "OPENSPANS_KEY",
    ] {
        c.env_remove(k);
    }
    c
}

impl Router {
    /// Starts the binary on a config file's text and ports made beforehand.
    pub async fn spawn_on(ports: Ports, rest: &str) -> Router {
        let rest = rest.to_string();
        let mut ports = Some(ports);
        // (ports made beforehand cannot be swapped: no retry)
        Router::spawn_with(
            move || ports.take().unwrap(),
            false,
            move |p| p.config(&rest),
        )
        .await
    }

    /// Starts the binary on `config` (built from the ports) and waits until `/readyz` says ready.
    pub async fn spawn(config: impl Fn(&Ports) -> String) -> Router {
        Router::spawn_with(Ports::new, true, config).await
    }

    async fn spawn_with(
        mut ports: impl FnMut() -> Ports,
        retry: bool,
        config: impl Fn(&Ports) -> String,
    ) -> Router {
        // (free ports are picked, then released, then bound by the child: another test can take
        // one in between. A start that loses that race is retried with fresh ports.)
        for attempt in 1.. {
            let ports = ports();
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("config.yaml"), config(&ports)).unwrap();
            let mut run = binary();
            run.args(["run", "--config"])
                .arg(dir.path().join("config.yaml"));
            match Router::start(run, ports, dir).await {
                Ok(router) => return router,
                Err(why) if retry && attempt < 3 && why.contains("Address already in use") => {}
                Err(why) => panic!("the router did not start: {why}"),
            }
        }
        unreachable!()
    }

    /// Starts the env-only quick start (`env`: its variables) and waits until it is ready. It
    /// listens on the default ports, which it cannot be told to change.
    pub async fn quick_start(env: &[(&str, &str)]) -> Router {
        match Router::try_quick_start(env, quick_start_turn().await).await {
            Ok(router) => router,
            Err(why) => panic!("the quick start did not start: {why}"),
        }
    }

    /// `quick_start` on a `turn` (from `quick_start_turn`), answering why it did not start
    /// instead of panicking. The turn is held until the router drops.
    pub async fn try_quick_start(
        env: &[(&str, &str)],
        turn: tokio::sync::MutexGuard<'static, ()>,
    ) -> Result<Router, String> {
        let mut run = binary();
        run.arg("run").envs(env.iter().copied());
        let ports = Ports {
            otlp: 4318,
            grpc: 4317,
            admin: 8888,
            metrics: 9464,
        };
        let mut router = Router::start(run, ports, tempfile::tempdir().unwrap()).await?;
        router.turn = Some(turn);
        Ok(router)
    }

    /// Spawns `run` and waits until it is ready: `/readyz` answers 200 and the child, still
    /// running, has logged that it started. Err is why not, with the log (a lost port shows as
    /// `Address already in use`).
    async fn start(
        mut run: Command,
        ports: Ports,
        dir: tempfile::TempDir,
    ) -> Result<Router, String> {
        let log = std::fs::File::create(dir.path().join("log.jsonl")).unwrap();
        let child = run
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        let mut router = Router {
            child,
            ports,
            dir,
            http: reqwest::Client::new(),
            turn: None,
        };
        let ready = format!("http://127.0.0.1:{}/readyz", router.ports.admin);
        let http = router.http.clone();
        let start = Instant::now();
        loop {
            // (another server may answer on the admin port: only a child that is still running
            // and has logged "started" (after binding every port) is the one that is ready)
            if let Ok(Some(status)) = router.child.try_wait() {
                return Err(format!("it exited ({status}):\n{}", router.log()));
            }
            if router.log().contains("\"started\"")
                && matches!(http.get(&ready).send().await, Ok(r) if r.status() == 200)
                && matches!(router.child.try_wait(), Ok(None))
            {
                return Ok(router);
            }
            if start.elapsed() >= Duration::from_secs(15) {
                return Err(format!("it did not become ready:\n{}", router.log()));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log.jsonl")).unwrap_or_default()
    }

    pub fn traces_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1/traces", self.ports.otlp)
    }

    /// Sends `spans` as an OTLP/HTTP protobuf request.
    pub async fn send(&self, spans: &[Span]) -> reqwest::Response {
        self.post("application/x-protobuf", otlp::encode_spans(spans))
            .await
    }

    pub async fn post(&self, content_type: &str, body: Vec<u8>) -> reqwest::Response {
        self.http
            .post(self.traces_url())
            .header("content-type", content_type)
            .body(body)
            .send()
            .await
            .unwrap()
    }

    /// A POST of `body` to `path` of the HTTP receiver, with `headers`.
    pub async fn post_to(
        &self,
        path: &str,
        content_type: &str,
        headers: &[(&str, &str)],
        body: Vec<u8>,
    ) -> reqwest::Response {
        let mut r = self
            .http
            .post(format!("http://127.0.0.1:{}{path}", self.ports.otlp))
            .header("content-type", content_type);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        r.body(body).send().await.unwrap()
    }

    pub async fn get(&self, port: u16, path: &str) -> reqwest::Response {
        self.http
            .get(format!("http://127.0.0.1:{port}{path}"))
            .send()
            .await
            .unwrap()
    }

    pub async fn metrics(&self) -> String {
        self.get(self.ports.metrics, "/metrics")
            .await
            .text()
            .await
            .unwrap()
    }

    /// The value of the metric line starting `series`, if there is one.
    pub async fn metric(&self, series: &str) -> Option<u64> {
        let text = self.metrics().await;
        let line = text.lines().find(|l| l.starts_with(series))?;
        line.rsplit(' ').next()?.parse().ok()
    }

    /// Waits until the metric line starting `series` has the value `want`.
    pub async fn wait_metric(&self, series: &str, want: u64) {
        let start = Instant::now();
        while self.metric(series).await != Some(want) {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "gave up waiting for {series} = {want}:\n{}",
                self.metrics().await
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Waits until `/metrics` contains each of `parts`.
    pub async fn wait_metrics_contain(&self, parts: &[&str]) {
        let start = Instant::now();
        while !{
            let text = self.metrics().await;
            parts.iter().all(|p| text.contains(p))
        } {
            assert!(
                start.elapsed() < Duration::from_secs(15),
                "gave up waiting for {parts:?}:\n{}",
                self.metrics().await
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn signal(&self, name: &str) {
        let status = Command::new("kill")
            .arg(format!("-{name}"))
            .arg(self.child.id().to_string())
            .status()
            .unwrap();
        assert!(status.success());
    }

    /// Waits for the process to exit.
    pub async fn exit(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                return s;
            }
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "the router did not exit:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Router {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What a gRPC call came back with: the status in the headers (trailers-only) or the trailers, and the message.
pub struct GrpcAnswer {
    pub status: String,
    pub message: Vec<u8>,
}

/// One unary gRPC call to `127.0.0.1:port` over h2c, written by hand: `body` is the protobuf message.
pub async fn grpc_call(
    port: u16,
    path: &str,
    headers: &[(&str, &str)],
    encoding: Option<&str>,
    body: &[u8],
) -> GrpcAnswer {
    use hyper_util::client::legacy::Client;
    let client = Client::builder(hyper_util::rt::TokioExecutor::new())
        .http2_only(true)
        .build_http::<Full<Bytes>>();
    let mut req = Request::post(format!("http://127.0.0.1:{port}{path}"))
        .header("content-type", "application/grpc")
        .header("te", "trailers");
    if let Some(e) = encoding {
        req = req.header("grpc-encoding", e);
    }
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let flag = u8::from(encoding.is_some());
    let framed = [&[flag][..], &(body.len() as u32).to_be_bytes(), body].concat();
    let res = client
        .request(req.body(Full::new(Bytes::from(framed))).unwrap())
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        200,
        "gRPC answers 200 whatever the call's status"
    );
    let in_headers = res
        .headers()
        .get("grpc-status")
        .map(|v| v.to_str().unwrap().to_string());
    let collected = res.into_body().collect().await.unwrap();
    let in_trailers = collected
        .trailers()
        .and_then(|t| t.get("grpc-status"))
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = collected.to_bytes();
    GrpcAnswer {
        status: in_headers.or(in_trailers).expect("a grpc-status"),
        message: bytes.get(5..).unwrap_or_default().to_vec(),
    }
}

pub const TRACE_EXPORT: &str = "/opentelemetry.proto.collector.trace.v1.TraceService/Export";
pub const LOGS_EXPORT: &str = "/opentelemetry.proto.collector.logs.v1.LogsService/Export";

/// A config file in `dir`, for the `check` and `run` commands that fail.
pub fn write(dir: &Path, name: &str, text: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    p
}
