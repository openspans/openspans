//! The listeners (OTLP/HTTP, OTLP/gRPC, metrics, admin), reload on SIGHUP or when the config file
//! changes, and a graceful stop on SIGTERM or Ctrl-C: stop accepting, let requests finish, flush
//! the queues for `shutdown.drain`.
use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::server::graceful::GracefulShutdown;
use router::config::ShutdownConfig;
use router::{Config, Metrics, Router};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::auth::Auth;
use crate::{admin, grpc, receiver};

pub type Answer = Response<BoxBody<Bytes, Infallible>>;

pub fn plain(status: StatusCode, body: &'static str) -> Answer {
    let mut r = Response::new(Full::new(Bytes::from_static(body.as_bytes())).boxed());
    *r.status_mut() = status;
    r.headers_mut().insert(
        "content-type",
        "text/plain".parse().expect("a header value"),
    );
    r
}

/// What a reload swaps (listeners and `limits.max_request_bytes` are read at start).
pub struct Live {
    pub auth: Auth,
    /// `ingest.json_logs.generic.fields`.
    pub generic: BTreeMap<String, String>,
    pub admin_token: Option<String>,
    /// `shutdown.grace` and `shutdown.drain`, read when a stop begins (and applied live on reload).
    pub shutdown: ShutdownConfig,
    /// The config as an operator wrote it, credentials redacted (`/v1/admin/config`).
    pub shown: Json,
}

impl Live {
    fn new(cfg: &Config, text: &str) -> Result<Live> {
        Ok(Live {
            auth: Auth::new(cfg),
            generic: cfg.ingest.json_logs.generic.fields.clone(),
            admin_token: cfg
                .server
                .admin_token
                .as_ref()
                .map(|t| t.expose().to_string()),
            shutdown: cfg.shutdown,
            shown: router::config::redacted(text)?,
        })
    }
}

pub struct Ctx {
    pub router: Arc<Router>,
    pub metrics: Arc<Metrics>,
    pub max_request: usize,
    /// False once a stop begins: `/readyz` says so, so a balancer stops sending.
    pub accepting: AtomicBool,
    /// `server.admin` is a loopback address (read at start).
    pub admin_loopback: bool,
    /// Open connections, over the ingest listeners (`limits.max_connections`).
    conns: Arc<Semaphore>,
    /// Open connections to admin and metrics: a cap of their own, so probes outlive an ingest flood.
    ops_conns: Arc<Semaphore>,
    /// Bytes of requests being read or handled, in KiB: `limits.memory_bytes`, or one largest request.
    /// Replaced on reload when `limits.memory_bytes` changes.
    inflight: RwLock<Arc<Semaphore>>,
    /// The bytes `inflight` was sized from (a reload that leaves them alone keeps the semaphore).
    inflight_bytes: AtomicU64,
    live: RwLock<Arc<Live>>,
}

/// The most open connections to admin and metrics together.
const OPS_CONNECTIONS: usize = 64;
/// How long a request body may take to arrive.
pub const BODY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a client may take to send a request's headers (also bounds an idle connection).
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a request's bytes are not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// More than `limits.max_request_bytes`: 413, never worth a retry.
    TooLarge,
    /// The in-flight budget is spent: 429, retry.
    Busy,
    /// The body did not arrive in `BODY_TIMEOUT`.
    Timeout,
    Unreadable,
}

/// A request's share of the in-flight byte budget (in KiB permits), grown as its body is read and
/// again once it is decoded. Released when dropped.
pub struct Budget {
    sem: Arc<Semaphore>,
    held: Option<OwnedSemaphorePermit>,
    kib: usize,
}

impl Budget {
    /// Makes room for `bytes` in all; false if the budget cannot (nothing is waited for).
    pub fn grow_to(&mut self, bytes: usize) -> bool {
        let want = bytes.div_ceil(1024).min(Semaphore::MAX_PERMITS);
        if want <= self.kib {
            return true;
        }
        let Ok(more) = self
            .sem
            .clone()
            .try_acquire_many_owned((want - self.kib) as u32)
        else {
            return false;
        };
        match &mut self.held {
            Some(h) => h.merge(more),
            None => self.held = Some(more),
        }
        self.kib = want;
        true
    }
}

/// What a request with no `Content-Length` reserves before its body is read.
const UNKNOWN_LENGTH_RESERVE: usize = 64 << 10;

impl Ctx {
    /// Room in the in-flight byte budget for the request `headers` announce: its `Content-Length`
    /// (more than `max_request` plus `slack` is `TooLarge` at once), else a small share that grows
    /// as the body is read. `Busy`: the budget is spent, so the request is answered 429 before its
    /// body is read.
    pub fn reserve(&self, headers: &hyper::HeaderMap, slack: usize) -> Result<Budget, Refused> {
        let announced = (headers.get("content-length").and_then(|v| v.to_str().ok()))
            .and_then(|v| v.parse::<usize>().ok());
        if announced.is_some_and(|n| n > self.max_request + slack) {
            return Err(Refused::TooLarge);
        }
        let mut budget = Budget {
            sem: self
                .inflight
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone(),
            held: None,
            kib: 0,
        };
        let first = announced.unwrap_or(UNKNOWN_LENGTH_RESERVE).max(1);
        budget.grow_to(first).then_some(budget).ok_or(Refused::Busy)
    }

    /// The body, at most `limit` bytes, within `BODY_TIMEOUT`; `budget` grows with what has
    /// arrived.
    pub async fn read_body(
        &self,
        budget: &mut Budget,
        mut body: Incoming,
        limit: usize,
    ) -> Result<Bytes, Refused> {
        let read = async {
            let mut chunks: Vec<Bytes> = vec![];
            let mut total = 0usize;
            while let Some(frame) = body.frame().await {
                let Ok(frame) = frame else {
                    return Err(Refused::Unreadable);
                };
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                total += data.len();
                if total > limit {
                    return Err(Refused::TooLarge);
                }
                if !budget.grow_to(total) {
                    return Err(Refused::Busy);
                }
                chunks.push(data);
            }
            Ok(match chunks.len() {
                0 => Bytes::new(),
                1 => chunks.pop().unwrap_or_default(),
                _ => chunks.concat().into(),
            })
        };
        tokio::time::timeout(BODY_TIMEOUT, read)
            .await
            .unwrap_or(Err(Refused::Timeout))
    }

    pub fn live(&self) -> Arc<Live> {
        self.live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Applies a reloaded `limits.memory_bytes` to the in-flight request budget.
    fn resize_inflight(&self, bytes: u64) {
        if self.inflight_bytes.swap(bytes, Ordering::AcqRel) == bytes {
            return;
        }
        let permits = (bytes / 1024).clamp(1, Semaphore::MAX_PERMITS as u64) as usize;
        *self
            .inflight
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(Semaphore::new(permits));
    }
}

async fn metrics(ctx: Arc<Ctx>, _: SocketAddr, req: Request<Incoming>) -> Answer {
    match req.uri().path() {
        "/metrics" => {
            let mut r = Response::new(Full::new(Bytes::from(ctx.metrics.render())).boxed());
            r.headers_mut().insert(
                "content-type",
                "text/plain; version=0.0.4".parse().expect("a header value"),
            );
            r
        }
        _ => plain(StatusCode::NOT_FOUND, "/metrics\n"),
    }
}

/// Serves `handler` on `listener` until `stop` changes, then lets open connections finish.
/// (HTTP/1 and HTTP/2 without TLS are told apart by the first bytes: gRPC is h2c.)
async fn serve<F, Fut>(
    listener: TcpListener,
    ctx: Arc<Ctx>,
    conns: Arc<Semaphore>,
    handler: F,
    mut stop: watch::Receiver<bool>,
) where
    F: Fn(Arc<Ctx>, SocketAddr, Request<Incoming>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Answer> + Send + 'static,
{
    let graceful = GracefulShutdown::new();
    loop {
        let (stream, peer) = tokio::select! {
            _ = stop.changed() => break,
            a = listener.accept() => match a {
                Ok(a) => a,
                Err(_) => {
                    // (out of file descriptors, say: do not spin)
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
        };
        let Ok(permit) = conns.clone().try_acquire_owned() else {
            // (past `limits.max_connections`: accepted, then closed)
            continue;
        };
        let (ctx, handler) = (ctx.clone(), handler.clone());
        let svc = service_fn(move |req| {
            let (ctx, handler) = (ctx.clone(), handler.clone());
            async move { Ok::<_, Infallible>(handler(ctx, peer, req).await) }
        });
        let mut builder = auto::Builder::new(TokioExecutor::new());
        builder
            .http1()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT);
        builder
            .http2()
            .timer(TokioTimer::new())
            .keep_alive_interval(Duration::from_secs(30))
            .keep_alive_timeout(Duration::from_secs(10));
        let conn = builder
            .serve_connection(TokioIo::new(stream), svc)
            .into_owned();
        let conn = graceful.watch(conn);
        tokio::spawn(async move {
            let _permit = permit;
            let _ = conn.await;
        });
    }
    drop(listener);
    graceful.shutdown().await;
}

/// The config in `path`: parsed, and as text (for `/v1/admin/config`).
pub fn load(path: &Path) -> Result<(Config, String)> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok((Config::parse(&text, &|n| std::env::var(n).ok())?, text))
}

/// Runs the router on `cfg`; `source` is the file it came from (reloaded when it changes), if any.
/// `stdout` and `file` carry span content outside the redacted destinations: say so at start.
pub fn warn_payload_sinks(cfg: &Config) {
    for (name, d) in &cfg.destinations {
        match d.kind() {
            Ok(router::sink::Kind::Stdout) => tracing::warn!(
                destination = %name,
                "kind stdout writes span content to standard output (the container log): payload logging is on for this destination"
            ),
            Ok(router::sink::Kind::File) => tracing::warn!(
                destination = %name,
                "kind file writes span content to disk: payload logging is on for this destination"
            ),
            _ => {}
        }
    }
}

/// `router` builds the router once every listener is bound.
pub async fn run(
    cfg: Config,
    text: String,
    source: Option<PathBuf>,
    router: impl FnOnce(&Config, Arc<Metrics>) -> Result<Router>,
) -> Result<()> {
    let bind = |addr, what| async move {
        TcpListener::bind(addr)
            .await
            .with_context(|| format!("server.{what}: cannot listen on {addr}"))
    };
    let (ingest, grpc_l, admin_l, metrics_l) = (
        bind(cfg.server.otlp_http, "otlp_http").await?,
        bind(cfg.server.otlp_grpc, "otlp_grpc").await?,
        bind(cfg.server.admin, "admin").await?,
        bind(cfg.server.metrics, "metrics").await?,
    );
    let metrics_registry = Arc::new(Metrics::default());
    let inflight_bytes = cfg
        .limits
        .memory_bytes
        .0
        .max(cfg.limits.max_request_bytes.0);
    let inflight = Arc::new(Semaphore::new(
        (inflight_bytes / 1024).clamp(1, Semaphore::MAX_PERMITS as u64) as usize,
    ));
    let ctx = Arc::new(Ctx {
        router: Arc::new(router(&cfg, metrics_registry.clone())?),
        metrics: metrics_registry,
        max_request: cfg.limits.max_request_bytes.0 as usize,
        accepting: AtomicBool::new(true),
        admin_loopback: cfg.server.admin.ip().is_loopback(),
        conns: Arc::new(Semaphore::new(cfg.limits.max_connections)),
        ops_conns: Arc::new(Semaphore::new(OPS_CONNECTIONS)),
        inflight: RwLock::new(inflight),
        inflight_bytes: AtomicU64::new(inflight_bytes),
        live: RwLock::new(Arc::new(Live::new(&cfg, &text)?)),
    });
    if !cfg.server.admin.ip().is_loopback() && cfg.server.admin_token.is_none() {
        tracing::warn!(
            admin = %cfg.server.admin,
            "server.admin is off loopback and server.admin_token is not set: only /healthz and /readyz answer; /v1/admin/* and /v1/debug/* are refused"
        );
    }
    warn_payload_sinks(&cfg);
    tracing::info!(
        otlp_http = %cfg.server.otlp_http, otlp_grpc = %cfg.server.otlp_grpc,
        admin = %cfg.server.admin, metrics = %cfg.server.metrics,
        destinations = cfg.destinations.len(), "started"
    );
    let (stop, stopped) = watch::channel(false);
    let servers = [
        tokio::spawn(serve(
            ingest,
            ctx.clone(),
            ctx.conns.clone(),
            receiver::handle,
            stopped.clone(),
        )),
        tokio::spawn(serve(
            grpc_l,
            ctx.clone(),
            ctx.conns.clone(),
            grpc::handle,
            stopped.clone(),
        )),
        tokio::spawn(serve(
            admin_l,
            ctx.clone(),
            ctx.ops_conns.clone(),
            admin::handle,
            stopped.clone(),
        )),
        tokio::spawn(serve(
            metrics_l,
            ctx.clone(),
            ctx.ops_conns.clone(),
            metrics,
            stopped,
        )),
    ];

    let (mut term, mut hup) = (
        signal(SignalKind::terminate())?,
        signal(SignalKind::hangup())?,
    );
    let mut poll = tokio::time::interval(Duration::from_secs(2));
    let mut seen = source.as_deref().and_then(stamp);
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = hup.recv() => {
                if let Some(p) = &source {
                    if !reload_unless_stopped(&ctx, p, &mut term).await { break }
                    seen = stamp(p);
                }
            }
            // (also when the file changes: an editor, or a Kubernetes ConfigMap's symlink swap)
            _ = poll.tick() => {
                if let Some(p) = &source {
                    let now = stamp(p);
                    if now != seen {
                        seen = now;
                        if !reload_unless_stopped(&ctx, p, &mut term).await { break }
                    }
                }
            }
        }
    }
    tracing::info!("stopping");
    // (not ready, but still listening: a balancer stops sending before the listeners close)
    ctx.accepting.store(false, Ordering::Release);
    let shutdown = ctx.live().shutdown;
    tokio::time::sleep(shutdown.grace.0).await;
    // (one deadline for the listeners' requests in flight, the queues and the reload drains;
    // the listeners get half of it at most, so a held connection cannot starve the flush)
    let now = tokio::time::Instant::now();
    let deadline = now + shutdown.drain.0;
    let listeners = now + shutdown.drain.0 / 2;
    let _ = stop.send(true);
    for s in servers {
        let _ = tokio::time::timeout_at(listeners, s).await;
    }
    ctx.router
        .shutdown(deadline.saturating_duration_since(tokio::time::Instant::now()))
        .await;
    tracing::info!(
        dropped_shutdown = ctx
            .metrics
            .total("router_spans_total", ("outcome", "dropped_shutdown")),
        "stopped"
    );
    Ok(())
}

/// When and how big the file is (following a symlink to its target).
fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Runs a reload, abandoned if a stop signal comes first (a slow reload must not delay SIGTERM).
/// False: stop.
async fn reload_unless_stopped(
    ctx: &Arc<Ctx>,
    path: &Path,
    term: &mut tokio::signal::unix::Signal,
) -> bool {
    tokio::select! {
        () = reload(ctx, path) => true,
        _ = term.recv() => false,
        _ = tokio::signal::ctrl_c() => false,
    }
}

/// A bad config never replaces a good one: the running config stays, and why is logged. The
/// config file is read, parsed and redacted off the runtime (file reads and DNS checks can block).
async fn reload(ctx: &Arc<Ctx>, path: &Path) {
    let refused = |e: anyhow::Error, counted: bool| {
        if !counted {
            ctx.metrics
                .add("router_config_reloads_total", &[("result", "error")], 1);
        }
        tracing::error!(error = %format!("{e:#}"), "config reload refused; the running config stays");
    };
    let path = path.to_path_buf();
    let router = ctx.router.clone();
    let loaded = tokio::task::spawn_blocking(move || -> Result<_> {
        let (cfg, text) = load(&path)?;
        let live = Live::new(&cfg, &text)?;
        // (TLS files are read and clients built here, off the runtime)
        let sinks = router.build_sinks(&cfg)?;
        Ok((cfg, live, sinks))
    })
    .await;
    let (cfg, live, sinks) = match loaded {
        Ok(Ok(x)) => x,
        Ok(Err(e)) => return refused(e, false),
        Err(e) => return refused(anyhow::anyhow!("config reload task failed: {e}"), false),
    };
    // (the router counts its own refusal)
    match ctx.router.reload_with(&cfg, sinks) {
        Ok(()) => {
            *ctx.live
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::new(live);
            ctx.resize_inflight(
                cfg.limits
                    .memory_bytes
                    .0
                    .max(cfg.limits.max_request_bytes.0),
            );
            warn_payload_sinks(&cfg);
            tracing::info!("config reloaded");
        }
        Err(e) => refused(e, true),
    }
}
