//! The router: spans in, each routed, transformed per destination and queued for its delivery.
//! Built from a `Config`; `reload` swaps in a new one without a gap (the old destinations drain
//! in the background).
use anyhow::Result;
use bytes::Bytes;
use otlp::{Log, Span, Value};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

use crate::config::{AckMode, Config, public_url};
use crate::delivery::{self, Admit, Delivery, Item, Step};
use crate::map::Mapping;
use crate::meta::{Before, Meta, TrackedSpan, Tracker};
use crate::metrics::Metrics;
use crate::rules::Rules;
use crate::sink::{self, Batch, DestinationConfig, RetryConfig, Sink};
use crate::transform;

type Resource = Arc<Vec<(String, Value)>>;

/// Who sent a request, and what the router adds to its spans: a tenant and environment from the
/// key it came with, `x-router-attr-*` span attributes, and the headers to pass to destinations.
#[derive(Clone, Debug, Default)]
pub struct Origin {
    pub tenant: String,
    pub environment: Option<String>,
    pub attrs: Vec<(String, Value)>,
    pub passthrough: Arc<Vec<(String, String)>>,
}

impl Origin {
    /// `old` with the server-owned `router.*` attributes removed, `router.tenant` set to the
    /// authenticated tenant, and the key's environment put in when it has one. Client values for
    /// these never win.
    fn resource(&self, old: &Resource) -> Resource {
        let mut r: Vec<(String, Value)> = old
            .iter()
            .filter(|(k, _)| {
                !k.starts_with("router.") && (self.environment.is_none() || !is_environment(k))
            })
            .cloned()
            .collect();
        if !self.tenant.is_empty() {
            r.push(("router.tenant".into(), Value::Str(self.tenant.clone())));
        }
        if let Some(env) = &self.environment {
            r.push(("deployment.environment".into(), Value::Str(env.clone())));
        }
        Arc::new(r)
    }
}

impl Origin {
    /// Removes the server-owned attributes a payload may not set: `router.*`, and the
    /// environment when the key has one.
    fn scrub(&self, attrs: &mut Vec<(String, Value)>) {
        attrs.retain(|(k, _)| {
            !k.starts_with("router.") && (self.environment.is_none() || !is_environment(k))
        });
    }

    /// Whether stamping `self` on `span` would change what the span carries (so the original
    /// request bytes are no longer the span as routed).
    fn changes(&self, span: &Span) -> bool {
        if !self.tenant.is_empty() || self.environment.is_some() || !self.attrs.is_empty() {
            return true;
        }
        let reserved = |kv: &[(String, Value)]| kv.iter().any(|(k, _)| k.starts_with("router."));
        reserved(&span.attributes)
            || reserved(&span.scope.attributes)
            || reserved(&span.resource)
            || span.events.iter().any(|e| reserved(&e.attributes))
            || span.links.iter().any(|l| reserved(&l.attributes))
    }
}

/// An OTLP request's decoded records and the request's original bytes, for identity destinations.
#[derive(Clone, Debug)]
pub struct RawInput {
    pub bytes: Bytes,
    pub encoding: sink::Encoding,
}

fn is_environment(k: &str) -> bool {
    k == "deployment.environment" || k == "deployment.environment.name"
}

/// What `ingest` took. With `ack: delivered`, `delivered` waits for the required destinations.
pub struct Ingested {
    tracker: Option<(Arc<Tracker>, Duration)>,
}

impl Ingested {
    /// True when the answer is 200: nothing to wait for (`ack: received`), or every required
    /// destination took its spans; false is a 503.
    pub async fn delivered(self) -> bool {
        match self.tracker {
            Some((t, timeout)) => t.wait(timeout).await,
            None => true,
        }
    }
}

/// How many sends of log records one destination has in flight at most; past it they are dropped, counted.
const LOGS_IN_FLIGHT: usize = 8;

struct LogDest {
    name: String,
    sink: Arc<dyn Sink>,
    retry: RetryConfig,
    permits: Arc<Semaphore>,
}

/// Counts a log send's records as `dropped_shutdown` if it is dropped before it ended.
struct CutOff {
    metrics: Arc<Metrics>,
    name: String,
    remaining: u64,
}

impl Drop for CutOff {
    fn drop(&mut self) {
        if self.remaining > 0 {
            self.metrics
                .add_logs(&self.name, "dropped_shutdown", self.remaining);
        }
    }
}

/// Releases log bytes from the global `queued` counter when the send finishes or is dropped.
struct QueuedBytes {
    queued: Arc<AtomicU64>,
    bytes: u64,
}

impl Drop for QueuedBytes {
    fn drop(&mut self) {
        self.queued.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

struct Job {
    sink: Arc<dyn Sink>,
    name: String,
    retry: RetryConfig,
    logs: Arc<Vec<Log>>,
    bytes: u64,
}

/// Atomically adds `bytes` to `queued` if it stays within `limit`.
fn reserve_queued(queued: &AtomicU64, bytes: u64, limit: u64) -> bool {
    let mut cur = queued.load(Ordering::Acquire);
    loop {
        if cur.saturating_add(bytes) > limit {
            return false;
        }
        match queued.compare_exchange_weak(cur, cur + bytes, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(now) => cur = now,
        }
    }
}

/// A log record's weight in the memory budget.
fn log_bytes(l: &Log) -> usize {
    fn value(v: &Value) -> usize {
        16 + match v {
            Value::Str(s) => s.len(),
            Value::Bytes(b) => b.len(),
            Value::Array(a) => a.iter().map(value).sum(),
            Value::Map(m) => kvs(m),
            _ => 0,
        }
    }
    fn kvs(kv: &[(String, Value)]) -> usize {
        kv.iter().map(|(k, v)| 24 + k.len() + value(v)).sum()
    }
    128 + l.severity_text.len()
        + l.event_name.len()
        + l.scope.schema_url.len()
        + l.scope.resource_schema_url.len()
        + l.scope.name.len()
        + l.scope.version.len()
        + kvs(&l.scope.attributes)
        + value(&l.body)
        + kvs(&l.attributes)
        + kvs(&l.resource)
}

/// What `/v1/admin/destinations` says of a destination that does not change at run time.
struct Info {
    kind: String,
    url: String,
    required: bool,
    logs: bool,
}

/// The router holds as many queued bytes as `limits.memory_bytes` allows: ingest answers 429.
#[derive(Debug, PartialEq, Eq)]
pub struct Full;

/// Why `ingest` took nothing from an export.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The router, or a `block` queue the export is routed to, is full: retry later (429).
    Full,
    /// The export is bigger than a whole empty `block` queue it is routed to: it can never be
    /// taken, so the exporter is not to retry (413, INVALID_ARGUMENT). Counted `dropped_overflow`.
    TooLarge,
}

/// Config values read only at start; a reload that changes any is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
struct StartOnly {
    otlp_http: SocketAddr,
    otlp_grpc: SocketAddr,
    admin: SocketAddr,
    metrics: SocketAddr,
    max_connections: usize,
    max_request_bytes: u64,
}

impl StartOnly {
    fn of(cfg: &Config) -> StartOnly {
        StartOnly {
            otlp_http: cfg.server.otlp_http,
            otlp_grpc: cfg.server.otlp_grpc,
            admin: cfg.server.admin,
            metrics: cfg.server.metrics,
            max_connections: cfg.limits.max_connections,
            max_request_bytes: cfg.limits.max_request_bytes.0,
        }
    }

    fn changed(&self, other: &StartOnly) -> Vec<&'static str> {
        let mut out = vec![];
        if self.otlp_http != other.otlp_http {
            out.push("server.otlp_http");
        }
        if self.otlp_grpc != other.otlp_grpc {
            out.push("server.otlp_grpc");
        }
        if self.admin != other.admin {
            out.push("server.admin");
        }
        if self.metrics != other.metrics {
            out.push("server.metrics");
        }
        if self.max_connections != other.max_connections {
            out.push("limits.max_connections");
        }
        if self.max_request_bytes != other.max_request_bytes {
            out.push("limits.max_request_bytes");
        }
        out
    }
}

struct State {
    rules: Rules,
    maps: BTreeMap<String, Mapping>,
    /// The destinations whose spans may go on to one that hides something from them.
    hidden_behind: BTreeSet<String>,
    deliveries: BTreeMap<String, Arc<Delivery>>,
    sinks: BTreeMap<String, Arc<dyn Sink>>,
    info: BTreeMap<String, Info>,
    logs: Vec<LogDest>,
    dest_cfg: BTreeMap<String, DestinationConfig>,
    start: StartOnly,
    memory_bytes: u64,
    /// With `ack: delivered`: how long a request waits for the required destinations.
    ack: Option<Duration>,
    required: Vec<String>,
    /// True once the state is closed to new spans; ingest holds it shared while it enqueues.
    closed: RwLock<bool>,
}

pub struct Router {
    state: RwLock<Arc<State>>,
    /// The drains of states a reload replaced; shutdown awaits them.
    drains: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Log sends in flight; shutdown awaits them.
    log_sends: Mutex<tokio::task::JoinSet<()>>,
    metrics: Arc<Metrics>,
    /// Bytes queued over every destination, across reloads.
    queued: Arc<AtomicU64>,
    /// The current state's deliveries, swapped under this lock together with the state (a reload's
    /// old drain must not forget a re-added name, and re-asserts the gauges of one that is current).
    current: Arc<RwLock<BTreeMap<String, Arc<Delivery>>>>,
}

impl Router {
    /// Builds the router `cfg` describes; its destinations' senders run on the current runtime.
    pub fn new(cfg: &Config, metrics: Arc<Metrics>) -> Result<Router> {
        Router::with_sinks(cfg, metrics, sinks(cfg)?)
    }

    /// As `new`, with `sinks` (by destination name) in place of those the config describes.
    pub fn with_sinks(
        cfg: &Config,
        metrics: Arc<Metrics>,
        sinks: BTreeMap<String, Arc<dyn Sink>>,
    ) -> Result<Router> {
        let queued = Arc::<AtomicU64>::default();
        let state = build(cfg, &metrics, &queued, sinks, None);
        let current = Arc::new(RwLock::new(state.deliveries.clone()));
        Ok(Router {
            state: RwLock::new(Arc::new(state)),
            drains: Mutex::default(),
            log_sends: Mutex::default(),
            metrics,
            queued,
            current,
        })
    }

    fn state(&self) -> Arc<State> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Routes `spans` and queues each for its destinations. `Refused` (nothing was taken, nothing
    /// counted, no budget spent) when the memory cap or a `block` queue is full: the exporter is
    /// to retry (`Full`), or not (`TooLarge`). A destination's own overflow is not a refusal:
    /// that span is dropped and counted, and no other destination is slowed.
    pub fn ingest_spans(&self, spans: Vec<Span>) -> Result<(), Refused> {
        self.ingest(spans, &Origin::default()).map(|_| ())
    }

    /// As `ingest_spans`, for a request from `origin`; the answer says when to answer the exporter.
    pub fn ingest(&self, spans: Vec<Span>, origin: &Origin) -> Result<Ingested, Refused> {
        self.ingest_with_raw(spans, origin, None)
    }

    /// As `ingest`, with the OTLP request's original bytes: a destination whose pipeline is the
    /// identity (same encoding, no transform, map or filter, and every span goes there) gets
    /// those bytes exactly as sent, preserving the request's resource and scope grouping.
    pub fn ingest_with_raw(
        &self,
        spans: Vec<Span>,
        origin: &Origin,
        raw: Option<RawInput>,
    ) -> Result<Ingested, Refused> {
        self.ingest_in(self.state(), spans, origin, raw)
    }

    /// As `ingest`, on `state`; if a reload closed it meanwhile, on the current one.
    fn ingest_in(
        &self,
        mut state: Arc<State>,
        spans: Vec<Span>,
        origin: &Origin,
        mut raw: Option<RawInput>,
    ) -> Result<Ingested, Refused> {
        let mut open = read(&state.closed);
        if *open {
            // (retry once: a closed current state is the router stopping, and counts the drop)
            drop(open);
            state = self.state();
            open = read(&state.closed);
        }
        if *open {
            // (still closed: the router is stopping; the client is to retry elsewhere, not be told 200)
            return Err(Refused::Full);
        }
        let _open = open;
        if self.queued.load(Ordering::Acquire) >= state.memory_bytes {
            return Err(Refused::Full);
        }
        let tracker = state.ack.map(|t| (Arc::new(Tracker::default()), t));
        let received = Instant::now();
        if spans.is_empty() {
            raw = None;
        }
        let mut resources: Option<(Resource, Resource)> = None;
        let mut prepared: Vec<(Span, crate::rules::Routed)> = Vec::with_capacity(spans.len());
        // (counted only once the export is taken: a refused one counts nothing, its client retries)
        let mut unrouted = 0u64;
        let mut counts: Vec<(String, &'static str)> = Vec::new();
        for mut span in spans {
            if raw.is_some() && origin.changes(&span) {
                raw = None;
            }
            // (server-owned metadata cannot be set by the payload or request headers)
            origin.scrub(&mut span.attributes);
            origin.scrub(&mut span.scope.attributes);
            for e in &mut span.events {
                origin.scrub(&mut e.attributes);
            }
            for l in &mut span.links {
                origin.scrub(&mut l.attributes);
            }
            for (k, v) in &origin.attrs {
                if k.starts_with("router.") || is_environment(k) {
                    continue;
                }
                if !span.attributes.iter().any(|(n, _)| n == k) {
                    span.attributes.push((k.clone(), v.clone()));
                }
            }
            // (the spans of a resource share it: stamp it once)
            span.resource = match &resources {
                Some((old, new)) if Arc::ptr_eq(old, &span.resource) => new.clone(),
                _ => {
                    let new = origin.resource(&span.resource);
                    resources = Some((span.resource.clone(), new.clone()));
                    new
                }
            };
            let routed = state.rules.route_origin(
                &span,
                (!origin.tenant.is_empty()).then_some(origin.tenant.as_str()),
                origin.environment.as_deref(),
            );
            unrouted += u64::from(routed.unrouted);
            counts.extend(
                routed
                    .sampled_out
                    .iter()
                    .map(|d| (d.clone(), "sampled_out")),
            );
            counts.extend(routed.filtered.iter().map(|d| (d.clone(), "filtered")));
            prepared.push((span, routed));
        }
        // Destinations that are the identity for every span of this request can take its bytes.
        let mut raw_dests: BTreeSet<String> = BTreeSet::new();
        if let Some(r) = &raw {
            let mut common: Option<BTreeSet<String>> = None;
            for (_, routed) in &prepared {
                let mine: BTreeSet<String> = (routed.sends.iter())
                    .filter(|(_, p)| p.is_identity())
                    .map(|(d, _)| d.clone())
                    .collect();
                common = Some(match common {
                    Some(mut c) => {
                        c.retain(|d| mine.contains(d));
                        c
                    }
                    None => mine,
                });
            }
            let spans_len = prepared.len();
            let spans_size: usize = prepared.iter().map(|(s, _)| delivery::span_bytes(s)).sum();
            raw_dests = (common.unwrap_or_default().into_iter())
                .filter(|dest| {
                    let batch_ok = state.dest_cfg.get(dest).is_some_and(|c| {
                        spans_len <= c.batch.max_spans
                            && (spans_len <= 1 || spans_size as u64 <= c.batch.max_bytes.0)
                    });
                    state.maps.get(dest).copied().unwrap_or_default() == Mapping::None
                        && batch_ok
                        && state.deliveries.contains_key(dest)
                        && state
                            .sinks
                            .get(dest)
                            .is_some_and(|s| s.raw_ok(r.encoding, r.bytes.len()))
                })
                .collect();
        }
        let mut raw_spans = Vec::new();
        if !raw_dests.is_empty() {
            raw_spans.reserve_exact(prepared.len());
        }
        let stage = prepared.iter().any(|(_, r)| {
            r.sends
                .iter()
                .any(|(name, _)| state.deliveries.get(name).is_some_and(|d| d.blocking()))
        });
        // (the budget this export spent, given back if it is refused)
        let spent: Vec<_> = (prepared.iter_mut())
            .flat_map(|(_, r)| std::mem::take(&mut r.spent))
            .collect();
        let mut pending = BTreeMap::new();
        for (mut span, routed) in prepared {
            let last = routed.sends.len().saturating_sub(1);
            for (i, (dest, plan)) in routed.sends.into_iter().enumerate() {
                if raw_dests.contains(&dest) {
                    continue;
                }
                // (the last destination takes the span itself: one clone fewer)
                let own = if i == last && raw_dests.is_empty() {
                    std::mem::take(&mut span)
                } else {
                    span.clone()
                };
                let map = state.maps.get(&dest).copied().unwrap_or_default();
                let renamed = map != Mapping::None || !plan.rename.is_empty();
                let before = (renamed && state.hidden_behind.contains(&dest)).then(|| {
                    Arc::new(Before {
                        span: own.clone(),
                        plan: plan.clone(),
                        map,
                    })
                });
                let out = if plan.is_identity() {
                    own
                } else {
                    transform::apply(&plan, own)
                };
                let Some(out) = map.apply(out) else {
                    counts.push((dest, "filtered"));
                    continue;
                };
                let mut meta = Meta {
                    received: Some(received),
                    passthrough: origin.passthrough.clone(),
                    ack: None,
                    before,
                };
                if let Some((t, _)) = tracker.as_ref().filter(|_| state.required.contains(&dest)) {
                    meta.ack = Some(t.token());
                }
                if let Some((name, d)) = state.deliveries.get_key_value(&dest) {
                    let tracked = TrackedSpan { span: out, meta };
                    if stage {
                        pending
                            .entry(name.as_str())
                            .or_insert_with(|| (d.as_ref(), Vec::new()))
                            .1
                            .push(Item::Span(tracked));
                    } else {
                        d.enqueue(tracked);
                    }
                }
            }
            // The final passthrough destination owns the original decoded spans.
            if !raw_dests.is_empty() {
                raw_spans.push(span);
            }
        }
        if let Some(r) = raw {
            for (index, dest) in raw_dests.iter().enumerate() {
                if let Some(d) = state.deliveries.get(dest) {
                    let mut tracked = Vec::with_capacity(raw_spans.len());
                    let spans = if index + 1 == raw_dests.len() {
                        std::mem::take(&mut raw_spans)
                    } else {
                        raw_spans.clone()
                    };
                    for span in spans {
                        let mut meta = Meta {
                            received: Some(received),
                            passthrough: origin.passthrough.clone(),
                            ..Meta::default()
                        };
                        if let Some((t, _)) =
                            tracker.as_ref().filter(|_| state.required.contains(dest))
                        {
                            meta.ack = Some(t.token());
                        }
                        tracked.push(TrackedSpan { span, meta });
                    }
                    if stage {
                        pending.insert(
                            dest.as_str(),
                            (
                                d.as_ref(),
                                vec![Item::Raw {
                                    spans: tracked,
                                    body: r.bytes.clone(),
                                }],
                            ),
                        );
                    } else {
                        d.enqueue_raw(tracked, r.bytes.clone());
                    }
                }
            }
        }
        if stage {
            match Delivery::admit(pending) {
                Admit::Admitted => {}
                Admit::Full => {
                    spent.into_iter().for_each(crate::rules::Charge::refund);
                    return Err(Refused::Full);
                }
                Admit::TooLarge(dests) => {
                    spent.into_iter().for_each(crate::rules::Charge::refund);
                    for (dest, n) in dests {
                        self.metrics.spans(&dest, "dropped_overflow", n);
                    }
                    return Err(Refused::TooLarge);
                }
            }
        }
        if unrouted > 0 {
            self.metrics
                .add("router_spans_unrouted_total", &[], unrouted);
        }
        for (dest, outcome) in counts {
            self.metrics.spans(&dest, outcome, 1);
        }
        Ok(Ingested { tracker })
    }

    /// Sends `logs` to every destination with `logs: true`, each in the background (bounded:
    /// past `LOGS_IN_FLIGHT` sends a destination drops them, counted). Each destination's
    /// transforms apply to its copy, and its bytes are charged to the global memory cap until
    /// every piece finishes. `Full` as `ingest`.
    // ponytail: logs are not queued; shutdown awaits the sends in flight. A queue per destination when asked for
    pub fn ingest_logs(&self, mut logs: Vec<Log>, origin: &Origin) -> Result<(), Full> {
        let state = self.state();
        if *read(&state.closed) {
            return Err(Full);
        }
        let mut resources: Option<(Resource, Resource)> = None;
        for l in &mut logs {
            origin.scrub(&mut l.attributes);
            origin.scrub(&mut l.scope.attributes);
            for (k, v) in &origin.attrs {
                if !k.starts_with("router.")
                    && !is_environment(k)
                    && !l.attributes.iter().any(|(n, _)| n == k)
                {
                    l.attributes.push((k.clone(), v.clone()));
                }
            }
            l.resource = match &resources {
                Some((old, new)) if Arc::ptr_eq(old, &l.resource) => new.clone(),
                _ => {
                    let new = origin.resource(&l.resource);
                    resources = Some((l.resource.clone(), new.clone()));
                    new
                }
            };
        }
        let n = logs.len() as u64;
        if state.logs.is_empty() {
            self.metrics.add_logs("none", "unrouted", n);
            return Ok(());
        }
        let routes: Vec<_> = logs
            .iter()
            .map(|l| {
                let span = Span {
                    trace_id: l.trace_id.unwrap_or([0; 16]),
                    span_id: l.span_id.unwrap_or([0; 8]),
                    name: l.event_name.clone(),
                    start_ns: l.time_ns,
                    end_ns: l.observed_ns.max(l.time_ns),
                    attributes: l.attributes.clone(),
                    resource: l.resource.clone(),
                    ..Span::default()
                };
                state.rules.route_log(
                    &span,
                    (!origin.tenant.is_empty()).then_some(origin.tenant.as_str()),
                    origin.environment.as_deref(),
                )
            })
            .collect();
        let mut counts: Vec<(String, &'static str, u64)> = vec![];
        // (a log is "unrouted" when no route matched, or the routes name no `logs: true` destination)
        let unrouted = routes
            .iter()
            .filter(|r| {
                r.unrouted
                    || !state.logs.iter().any(|d| {
                        r.sends.iter().any(|(x, _)| x == &d.name)
                            || r.filtered.iter().any(|x| x == &d.name)
                    })
            })
            .count() as u64;
        if unrouted > 0 {
            counts.push(("none".into(), "unrouted", unrouted));
        }
        let mut jobs = vec![];
        for d in &state.logs {
            let mut selected = vec![];
            let mut filtered = 0u64;
            for (l, routed) in logs.iter().zip(&routes) {
                if let Some((_, plan)) = routed.sends.iter().find(|(dest, _)| dest == &d.name) {
                    selected.push(if plan.is_identity() {
                        l.clone()
                    } else {
                        transform::apply_log(plan, l.clone())
                    });
                } else if routed.filtered.iter().any(|x| x == &d.name) {
                    filtered += 1;
                }
            }
            if filtered > 0 {
                counts.push((d.name.clone(), "filtered", filtered));
            }
            if selected.is_empty() {
                continue;
            }
            let Ok(permit) = d.permits.clone().try_acquire_owned() else {
                counts.push((d.name.clone(), "dropped_overflow", selected.len() as u64));
                continue;
            };
            let bytes = selected.iter().map(log_bytes).sum::<usize>() as u64;
            jobs.push((
                Job {
                    sink: d.sink.clone(),
                    name: d.name.clone(),
                    retry: d.retry,
                    logs: Arc::new(selected),
                    bytes,
                },
                permit,
            ));
        }
        let total: u64 = jobs.iter().map(|(j, _)| j.bytes).sum();
        if !reserve_queued(&self.queued, total, state.memory_bytes) {
            return Err(Full);
        }
        for (dest, outcome, count) in counts {
            self.metrics.add_logs(&dest, outcome, count);
        }
        let mut sends = self
            .log_sends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while sends.try_join_next().is_some() {}
        let key = uuid::Uuid::new_v4().to_string();
        for (job, permit) in jobs {
            // (built here, not in the task: a task that is never polled still gives its bytes back)
            let held = QueuedBytes {
                queued: self.queued.clone(),
                bytes: job.bytes,
            };
            let (key, headers, metrics) = (
                key.clone(),
                origin.passthrough.clone(),
                self.metrics.clone(),
            );
            sends.spawn(async move {
                let _permit = permit;
                let _held = held;
                let mut cut = CutOff {
                    metrics: metrics.clone(),
                    name: job.name.clone(),
                    remaining: job.logs.len() as u64,
                };
                let pieces = job.sink.log_pieces(job.logs.clone());
                let many = pieces.len() > 1;
                for (i, piece) in pieces.into_iter().enumerate() {
                    let piece_key = if many {
                        format!("{key}-{i}")
                    } else {
                        key.clone()
                    };
                    let count = piece.len() as u64;
                    let started = Instant::now();
                    for attempt in 1.. {
                        let out = job
                            .sink
                            .send_logs(piece.clone(), piece_key.clone(), headers.clone())
                            .await;
                        match delivery::retry_step(out, attempt, &job.retry, started.elapsed()) {
                            Step::Done => {
                                let rejected = out.rejected.min(count);
                                if rejected > 0 {
                                    metrics.add_logs(&job.name, "rejected", rejected);
                                }
                                if count > rejected {
                                    metrics.add_logs(&job.name, "delivered", count - rejected);
                                }
                                cut.remaining = cut.remaining.saturating_sub(count);
                                break;
                            }
                            Step::Drop(outcome) => {
                                metrics.add_logs(&job.name, outcome, count);
                                cut.remaining = cut.remaining.saturating_sub(count);
                                break;
                            }
                            Step::Retry(wait) => {
                                tokio::time::sleep(wait).await;
                                continue;
                            }
                        }
                    }
                }
            });
        }
        Ok(())
    }

    /// For each span: the routes it goes by, where it is sampled out, and each destination's
    /// span as it would be sent (OTLP/JSON). Nothing is sent.
    pub fn explain(&self, spans: &[Span]) -> Json {
        let state = self.state();
        explain(&state.rules, &state.maps, spans)
    }

    /// Each destination: what it is, its queue, its last success and error, and its counters.
    pub fn destinations(&self) -> Json {
        let state = self.state();
        let list: Vec<Json> = (state.info.iter())
            .map(|(name, i)| {
                let last = self.metrics.last(name);
                let status = state.deliveries.get(name).map(|d| d.status());
                json!({
                    "name": name,
                    "kind": i.kind,
                    "url": i.url,
                    "required": i.required,
                    "logs": i.logs,
                    "queue_bytes": status.as_ref().map_or(0, |s| s.queue_bytes),
                    "breaker": status.as_ref().map(|s| s.breaker),
                    "last_success_unix": last.success,
                    "last_error": last.error,
                    "spans": self.metrics.outcomes(name),
                })
            })
            .collect();
        json!({ "destinations": list })
    }

    /// An empty export sent to the destination `name`: its status and how long it took. None:
    /// there is no such destination.
    pub async fn probe(&self, name: &str) -> Option<Json> {
        let state = self.state();
        let sink = state.sinks.get(name)?;
        let (status, took) = probe(sink.as_ref()).await;
        Some(
            json!({ "destination": name, "status": status, "latency_ms": took.as_millis() as u64 }),
        )
    }

    /// Whether the router takes spans: its queues are below 90% of the memory cap.
    pub fn ready(&self) -> bool {
        self.queued.load(Ordering::Acquire) < self.state().memory_bytes / 10 * 9
    }

    pub fn queued_bytes(&self) -> u64 {
        self.queued.load(Ordering::Acquire)
    }

    /// Replaces the config. A config that fails to build keeps the running one. Unchanged
    /// destinations keep their queue, breaker, connection and metrics; changed or removed ones
    /// drain in the background. Start-only fields are refused on reload.
    pub fn reload(&self, cfg: &Config) -> Result<()> {
        match self.build_sinks(cfg) {
            Ok(sinks) => self.reload_with(cfg, sinks),
            Err(e) => {
                self.metrics
                    .add("router_config_reloads_total", &[("result", "error")], 1);
                Err(e)
            }
        }
    }

    /// The sinks a reload to `cfg` runs on: the running one for each unchanged destination, a new
    /// one (TLS files read, client built) for the others. Blocking: call it off the runtime, then
    /// pass the result to `reload_with`.
    pub fn build_sinks(&self, cfg: &Config) -> Result<BTreeMap<String, Arc<dyn Sink>>> {
        let old = self.state();
        let mut out = BTreeMap::new();
        for (name, d) in &cfg.destinations {
            let kept = old.unchanged(name, d).then(|| old.sinks.get(name).cloned());
            out.insert(
                name.clone(),
                match kept.flatten() {
                    Some(s) => s,
                    None => sink::build(d)?,
                },
            );
        }
        Ok(out)
    }

    /// As `reload`, on `sinks` from `build_sinks` (for the same `cfg`, with no reload between).
    pub fn reload_with(&self, cfg: &Config, sinks: BTreeMap<String, Arc<dyn Sink>>) -> Result<()> {
        let old = self.state();
        let start = StartOnly::of(cfg);
        let changed = old.start.changed(&start);
        if !changed.is_empty() {
            self.metrics
                .add("router_config_reloads_total", &[("result", "error")], 1);
            anyhow::bail!(
                "start-only config changed on reload ({}): restart the router to apply",
                changed.join(", ")
            );
        }
        let state = build(cfg, &self.metrics, &self.queued, sinks, Some(&old));
        let new = Arc::new(state);
        let reused: BTreeSet<String> = old
            .deliveries
            .iter()
            .filter_map(|(n, d)| {
                new.deliveries
                    .get(n)
                    .filter(|nd| Arc::ptr_eq(d, nd))
                    .map(|_| n.clone())
            })
            .collect();
        // (state and current deliveries swap together, under one lock)
        let mut current = self
            .current
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let old = std::mem::replace(
            &mut *self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            new.clone(),
        );
        *current = new.deliveries.clone();
        drop(current);
        self.metrics
            .add("router_config_reloads_total", &[("result", "ok")], 1);
        let drain = cfg.shutdown.drain.0;
        let metrics = self.metrics.clone();
        let current = self.current.clone();
        let task = tokio::spawn(async move {
            drain_all(&old, drain, &reused).await;
            // (only once the old workers are done: forget a name no longer current, and write the
            // gauges again for one that is, since the old delivery wrote its own over them)
            let current = current
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for name in old.deliveries.keys().filter(|n| !reused.contains(*n)) {
                match current.get(name) {
                    Some(d) => d.reassert_gauges(),
                    None => metrics.forget(name),
                }
            }
        });
        let mut drains = self
            .drains
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        drains.retain(|h| !h.is_finished());
        drains.push(task);
        Ok(())
    }

    /// Stops taking spans and flushes every queue for up to `drain`, destinations in parallel.
    pub async fn shutdown(&self, drain: Duration) {
        let old = std::mem::take(
            &mut *self
                .drains
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut sends = std::mem::take(
            &mut *self
                .log_sends
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let all = async {
            let logs = async { while sends.join_next().await.is_some() {} };
            let state = self.state();
            let old_drains = async {
                for h in old {
                    let _ = h.await;
                }
            };
            let skip = BTreeSet::new();
            tokio::join!(logs, drain_all(&state, drain, &skip), old_drains);
        };
        // (the old drains have their own deadline; this bounds the whole)
        let _ = tokio::time::timeout(drain + Duration::from_secs(1), all).await;
        // (what is still sending is cut off here, and counted by its guard)
        sends.shutdown().await;
    }
}

/// Sends an empty export to `sink`: the status it answers (none: no answer) and how long it took.
pub async fn probe(sink: &dyn Sink) -> (Option<u16>, Duration) {
    let start = Instant::now();
    let batch = Batch {
        spans: Arc::new(vec![]),
        key: uuid::Uuid::new_v4().to_string(),
        raw: None,
        headers: Default::default(),
    };
    (sink.send(batch).await.status, start.elapsed())
}

/// What `rules` do with `spans`, shown as JSON (see `Router::explain`).
pub fn explain(rules: &Rules, maps: &BTreeMap<String, Mapping>, spans: &[Span]) -> Json {
    let each: Vec<Json> = spans
        .iter()
        .map(|span| {
            let routed = rules.peek(span);
            let mut filtered = routed.filtered;
            let mut sends = serde_json::Map::new();
            for (dest, plan) in routed.sends {
                let out = match plan.is_identity() {
                    true => span.clone(),
                    false => transform::apply(&plan, span.clone()),
                };
                match maps.get(&dest).copied().unwrap_or_default().apply(out) {
                    Some(out) => {
                        sends.insert(dest, json!({ "span": otlp::json_out::span_json(&out) }));
                    }
                    None => filtered.push(dest),
                }
            }
            json!({
                "name": span.name,
                "routes": rules.matched(span),
                "unrouted": routed.unrouted,
                "sampled_out": routed.sampled_out,
                "filtered": filtered,
                "destinations": sends,
            })
        })
        .collect();
    json!({ "spans": each })
}

/// Each destination's dialect.
pub fn maps(cfg: &Config) -> BTreeMap<String, Mapping> {
    (cfg.destinations.iter())
        .map(|(n, d)| (n.clone(), d.mapping()))
        .collect()
}

fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn drain_all(state: &State, drain: Duration, skip: &BTreeSet<String>) {
    // (waits for the ingest in flight, which holds the gate shared; later ingest sees it closed)
    *state
        .closed
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = true;
    type Pending<'a> = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;
    // (all at once: each destination has its own `drain`; reused deliveries are not ours to stop)
    let mut pending: Vec<Pending<'_>> = state
        .deliveries
        .iter()
        .filter(|(name, _)| !skip.contains(*name))
        .map(|(_, d)| Box::pin(d.shutdown(drain)) as Pending<'_>)
        .collect();
    std::future::poll_fn(|cx| {
        pending.retain_mut(|f| f.as_mut().poll(cx).is_pending());
        match pending.is_empty() {
            true => std::task::Poll::Ready(()),
            false => std::task::Poll::Pending,
        }
    })
    .await;
}

impl State {
    /// Whether destination `name` is as `d` says, so its sink and delivery carry over a reload.
    fn unchanged(&self, name: &str, d: &sink::DestinationConfig) -> bool {
        self.dest_cfg.get(name) == Some(d) && !d.names_tls_file()
    }
}

fn sinks(cfg: &Config) -> Result<BTreeMap<String, Arc<dyn Sink>>> {
    cfg.destinations
        .iter()
        .map(|(n, d)| Ok((n.clone(), sink::build(d)?)))
        .collect()
}

fn build(
    cfg: &Config,
    metrics: &Arc<Metrics>,
    queued: &Arc<AtomicU64>,
    sinks: BTreeMap<String, Arc<dyn Sink>>,
    old: Option<&State>,
) -> State {
    let deliveries: BTreeMap<String, Arc<Delivery>> = (sinks.iter())
        .filter_map(|(name, sink)| {
            let d = cfg.destinations.get(name)?;
            if let Some(old) = old
                && old.unchanged(name, d)
                && let Some(prev) = old.deliveries.get(name)
            {
                return Some((name.clone(), prev.clone()));
            }
            Some((
                name.clone(),
                Arc::new(Delivery::spawn(
                    name,
                    sink.clone(),
                    d,
                    metrics.clone(),
                    queued.clone(),
                )),
            ))
        })
        .collect();
    // (failover and dead letter name siblings: linked once all exist, and relinked on reload)
    let rules = cfg.routing.compile(&cfg.transforms);
    for (name, d) in &deliveries {
        d.link_arcs(&deliveries, rules.hides(name));
    }
    let logs = (sinks.iter())
        .filter_map(|(name, sink)| {
            let d = cfg.destinations.get(name).filter(|d| d.logs)?;
            Some(LogDest {
                name: name.clone(),
                sink: sink.clone(),
                retry: d.retry,
                permits: old
                    .and_then(|state| state.logs.iter().find(|dest| dest.name == *name))
                    .map(|dest| dest.permits.clone())
                    .unwrap_or_else(|| Arc::new(Semaphore::new(LOGS_IN_FLIGHT))),
            })
        })
        .collect();
    let info = (cfg.destinations.iter())
        .map(|(name, d)| {
            let info = Info {
                kind: d
                    .kind()
                    .map_or_else(|_| String::new(), |k| format!("{k:?}").to_lowercase()),
                url: d
                    .target()
                    .map_or_else(|_| String::new(), |t| public_url(&t.url)),
                required: d.required,
                logs: d.logs,
            };
            (name.clone(), info)
        })
        .collect();
    let hides = |name: &String| !rules.hides(name).is_identity();
    let hidden_behind = (deliveries.keys())
        .filter(|name| sink::behind(&cfg.destinations, name).iter().any(hides))
        .cloned()
        .collect();
    State {
        rules,
        maps: maps(cfg),
        hidden_behind,
        deliveries,
        sinks,
        info,
        logs,
        dest_cfg: cfg.destinations.clone(),
        start: StartOnly::of(cfg),
        memory_bytes: cfg.limits.memory_bytes.0,
        ack: (cfg.ingest.ack.mode == AckMode::Delivered).then_some(cfg.ingest.ack.timeout.0),
        required: (cfg.destinations.iter())
            .filter(|(_, d)| d.required)
            .map(|(n, _)| n.clone())
            .collect(),
        closed: RwLock::new(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::{Batch, SendFuture, SendOutcome};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Record(Mutex<Vec<Span>>, Mutex<Vec<Vec<(String, String)>>>);

    impl Sink for Record {
        fn send(&self, b: Batch) -> SendFuture<'_> {
            self.0.lock().unwrap().extend(b.spans.iter().cloned());
            self.1.lock().unwrap().push(b.headers.to_vec());
            Box::pin(async { SendOutcome::status(200) })
        }
    }

    fn config(extra: &str) -> Config {
        let text = format!(
            "destinations:\n  a: {{url: 'http://x', allow_private: true, batch: {{linger: 10ms}}}}\n  b: {{url: 'http://x', allow_private: true, batch: {{linger: 10ms}}}}\ntransforms:\n  pii: {{redact: {{patterns: [email]}}}}\n{extra}"
        );
        Config::parse(&text, &|_| None).unwrap()
    }

    fn span(text: &str) -> Span {
        Span {
            trace_id: [3; 16],
            span_id: [4; 8],
            attributes: vec![("note".into(), Value::Str(text.into()))],
            ..Span::default()
        }
    }

    fn router(cfg: &Config) -> (Router, Arc<Metrics>, Arc<Record>, Arc<Record>) {
        let (a, b) = (Arc::new(Record::default()), Arc::new(Record::default()));
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [
            ("a".to_string(), a.clone() as Arc<dyn Sink>),
            ("b".into(), b.clone()),
        ]
        .into();
        let m = Arc::new(Metrics::default());
        (Router::with_sinks(cfg, m.clone(), sinks).unwrap(), m, a, b)
    }

    async fn settle(r: &Router) {
        r.shutdown(Duration::from_secs(5)).await;
    }

    /// Why: the authenticated key's environment wins over the payload's (server-owned metadata).
    #[test]
    fn a_key_environment_wins_over_the_spans_own() {
        let origin = Origin {
            tenant: "t".into(),
            environment: Some("staging".into()),
            ..Origin::default()
        };
        let old: Resource = Arc::new(vec![(
            "deployment.environment.name".to_string(),
            Value::Str("prod".into()),
        )]);
        let got = origin.resource(&old);
        assert!(
            got.iter()
                .any(|(k, v)| k == "deployment.environment" && *v == Value::Str("staging".into())),
            "{got:?}"
        );
        assert!(!got.iter().any(|(k, _)| k == "deployment.environment.name"));
        let none: Resource = Arc::default();
        assert!(
            origin
                .resource(&none)
                .iter()
                .any(|(k, v)| k == "deployment.environment" && *v == Value::Str("staging".into()))
        );
    }

    /// Why: a payload cannot set `router.*` on a span, its events, its links or a log record, and
    /// a key's environment wins over the payload's in every spelling; without one the payload's stays.
    #[tokio::test]
    async fn payload_spoofs_of_server_owned_attributes_are_removed() {
        let evil = || vec![("router.tenant".to_string(), Value::Str("evil".into()))];
        let env = |k: &str| vec![(k.to_string(), Value::Str("prod".into()))];
        let mut sp = span("1");
        sp.attributes.extend(evil());
        sp.scope.attributes.extend(evil());
        sp.scope.attributes.extend(env("deployment.environment"));
        sp.events.push(otlp::Event {
            attributes: evil(),
            ..Default::default()
        });
        sp.links.push(otlp::Link {
            attributes: evil(),
            ..Default::default()
        });
        sp.events.push(otlp::Event {
            attributes: env("deployment.environment"),
            ..Default::default()
        });
        let origin = Origin {
            tenant: "acme".into(),
            environment: Some("staging".into()),
            ..Origin::default()
        };
        let (r, _m, a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        r.ingest(vec![sp.clone()], &origin).unwrap();
        settle(&r).await;
        {
            let got = a.0.lock().unwrap();
            let s = &got[0];
            let bad = |v: &[(String, Value)]| v.iter().any(|(k, _)| k.starts_with("router."));
            assert!(!bad(&s.attributes));
            assert!(!bad(&s.scope.attributes));
            assert!(
                !s.scope.attributes.iter().any(|(k, _)| is_environment(k)),
                "the key's environment wins in the scope too: {:?}",
                s.scope.attributes
            );
            assert!(!bad(&s.events[0].attributes) && !bad(&s.links[0].attributes));
            assert!(
                s.events[1].attributes.is_empty(),
                "the key's environment wins"
            );
        }
        // (a log record)
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let seen = Arc::new(LogSeen::default());
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), seen.clone() as Arc<dyn Sink>)].into();
        let r = Router::with_sinks(&cfg, Arc::new(Metrics::default()), sinks).unwrap();
        let l = Log {
            attributes: [
                evil(),
                env("deployment.environment.name"),
                vec![("k".into(), Value::Str("v".into()))],
            ]
            .concat(),
            scope: otlp::Scope {
                attributes: [evil(), env("deployment.environment")].concat(),
                ..Default::default()
            },
            ..Log::default()
        };
        r.ingest_logs(vec![l], &origin).unwrap();
        r.shutdown(Duration::from_secs(2)).await;
        let got = seen.0.lock().unwrap();
        assert_eq!(
            got[0].attributes,
            [("k".to_string(), Value::Str("v".into()))]
        );
        assert!(
            got[0].scope.attributes.is_empty(),
            "scope spoofs are scrubbed from logs too: {:?}",
            got[0].scope.attributes
        );
        assert!(
            got[0]
                .resource
                .iter()
                .any(|(k, v)| k == "router.tenant" && *v == Value::Str("acme".into()))
        );
    }

    /// Why: the tenant and environment come from the key, whatever the payload says: the table
    /// covers an environment in either spelling, a key without one, and `router.tenant` in the
    /// resource.
    #[test]
    fn origin_overwrites_spoofed_tenant_and_environment() {
        let s = |v: &str| Value::Str(v.into());
        let key = |tenant: &str, env: Option<&str>| Origin {
            tenant: tenant.into(),
            environment: env.map(Into::into),
            ..Origin::default()
        };
        // (origin, payload resource, wanted tenant, wanted environment attributes)
        let cases = [
            (
                key("t", Some("staging")),
                vec![("deployment.environment", "prod")],
                Some("t"),
                vec![("deployment.environment", "staging")],
            ),
            (
                key("t", Some("staging")),
                vec![("deployment.environment.name", "prod")],
                Some("t"),
                vec![("deployment.environment", "staging")],
            ),
            (
                key("t", None),
                vec![("deployment.environment", "prod")],
                Some("t"),
                vec![("deployment.environment", "prod")],
            ),
            (
                key("t", None),
                vec![("deployment.environment.name", "prod")],
                Some("t"),
                vec![("deployment.environment.name", "prod")],
            ),
            (
                key("t", None),
                vec![("router.tenant", "evil")],
                Some("t"),
                vec![],
            ),
            (key("", None), vec![("router.tenant", "evil")], None, vec![]),
        ];
        for (origin, payload, tenant, envs) in cases {
            let old: Resource =
                Arc::new(payload.iter().map(|(k, v)| (k.to_string(), s(v))).collect());
            let got = origin.resource(&old);
            let tenants: Vec<_> = got.iter().filter(|(k, _)| k == "router.tenant").collect();
            assert_eq!(tenants.len(), usize::from(tenant.is_some()), "{got:?}");
            if let Some(t) = tenant {
                assert_eq!(tenants[0].1, s(t));
            }
            let env: Vec<_> = got
                .iter()
                .filter(|(k, _)| is_environment(k))
                .map(|(k, v)| (k.as_str(), v.clone()))
                .collect();
            let want: Vec<_> = envs.iter().map(|(k, v)| (*k, s(v))).collect();
            assert_eq!(env, want, "{payload:?}");
        }
    }

    /// Why: a span redacted for one destination reaches another whole, and the router's input is untouched.
    #[tokio::test]
    async fn a_span_is_transformed_per_destination() {
        let cfg = config(
            "routing:\n  routes:\n    - {name: x, to: [a], transforms: [pii]}\n    - {name: y, to: [b]}\n",
        );
        let (r, m, a, b) = router(&cfg);
        r.ingest_spans(vec![span("mail me@x.io")]).unwrap();
        settle(&r).await;
        let note = |s: &Record| s.0.lock().unwrap()[0].attributes[0].1.clone();
        assert_eq!(note(&a), Value::Str("mail [REDACTED]".into()));
        assert_eq!(note(&b), Value::Str("mail me@x.io".into()));
        assert_eq!(m.total("router_spans_total", ("outcome", "delivered")), 2);
    }

    /// Why: a span no route sends anywhere, and one a route sampled out, are counted, not lost silently.
    #[tokio::test]
    async fn unrouted_and_sampled_out_spans_are_counted() {
        let cfg = config(
            "routing:\n  routes:\n    - {name: x, when: {k: v}, to: [a]}\n    - {name: y, when: {note: plain}, sample: {rate: 0}, to: [b]}\n",
        );
        let (r, m, a, b) = router(&cfg);
        r.ingest_spans(vec![span("plain"), span("other")]).unwrap();
        settle(&r).await;
        assert!(a.0.lock().unwrap().is_empty() && b.0.lock().unwrap().is_empty());
        let t = m.render();
        assert!(
            t.contains("router_spans_total{destination=\"b\",outcome=\"sampled_out\"} 1"),
            "{t}"
        );
        assert!(t.contains("router_spans_unrouted_total 1"), "{t}");
    }

    /// Why: past the memory cap ingest says `Full` (so the exporter retries) and takes nothing.
    #[tokio::test]
    async fn ingest_is_full_at_the_memory_cap() {
        let cfg = config("limits: {memory_bytes: 1000}\nrouting: {default: {to: [a]}}\n");
        let hang = Arc::new(Hang);
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [
            ("a".to_string(), hang.clone() as Arc<dyn Sink>),
            ("b".into(), hang),
        ]
        .into();
        let r = Router::with_sinks(&cfg, Arc::default(), sinks).unwrap();
        assert!(r.ready());
        assert_eq!(
            r.ingest_spans(vec![span("a"); 10]),
            Ok(()),
            "the cap is checked before a request, not inside it"
        );
        assert!(!r.ready());
        assert_eq!(r.ingest_spans(vec![span("b")]), Err(Refused::Full));
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Holds every send until a permit is given: a destination that is stuck, then freed.
    struct Gate(Arc<tokio::sync::Semaphore>);
    impl Sink for Gate {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            let gate = self.0.clone();
            Box::pin(async move {
                if let Ok(p) = gate.acquire().await {
                    p.forget();
                }
                SendOutcome::status(200)
            })
        }
    }

    /// Why: a request answered 429 counts nothing and spends nothing: its client retries, so a
    /// refusal that counted `sampled_out` or `filtered`, or spent budget, would count the same
    /// spans again on every retry and could exhaust a daily budget on refused exports alone.
    #[tokio::test]
    async fn a_refused_export_counts_nothing_and_spends_no_budget() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true, batch: {linger: 10ms, max_spans: 1}, queue: {max_bytes: 4000, overflow: block}}\n  b: {url: 'http://x', allow_private: true}\nrouting:\n  routes:\n    - {name: x, to: [a], budget: {cost_usd_per_day: 1.0}}\n    - {name: y, to: [b], sample: {rate: 0}}\n",
            &|_| None,
        )
        .unwrap();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [
            (
                "a".to_string(),
                Arc::new(Gate(gate.clone())) as Arc<dyn Sink>,
            ),
            ("b".into(), Arc::new(Answers(200))),
        ]
        .into();
        let m = Arc::new(Metrics::default());
        let r = Router::with_sinks(&cfg, m.clone(), sinks).unwrap();
        // (a span of over 3600 bytes parks the block queue over 90%)
        r.ingest_spans(vec![span(&"f".repeat(3600))]).unwrap();
        let counted = |name: &str, outcome: &str| m.total(name, ("outcome", outcome));
        let before = (
            counted("router_spans_total", "sampled_out"),
            counted("router_spans_total", "filtered"),
        );
        let mut priced = span("x");
        priced
            .attributes
            .push(("gen_ai.usage.cost".into(), Value::Double(1.0)));
        for _ in 0..3 {
            assert_eq!(r.ingest_spans(vec![priced.clone()]), Err(Refused::Full));
        }
        assert_eq!(
            (
                counted("router_spans_total", "sampled_out"),
                counted("router_spans_total", "filtered"),
            ),
            before,
            "three refusals counted nothing"
        );
        gate.add_permits(100);
        for _ in 0..200 {
            if !r.ready() || r.ingest_spans(vec![priced.clone()]).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            counted("router_spans_total", "sampled_out"),
            before.0 + 1,
            "the accepted retry counted once"
        );
        // the budget was spent by that one export only: the next priced span is filtered
        r.ingest_spans(vec![priced]).unwrap();
        assert_eq!(counted("router_spans_total", "filtered"), before.1 + 1);
        r.shutdown(Duration::from_secs(2)).await;
    }

    struct Hang;
    impl Sink for Hang {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    /// Why: a reload takes effect for new spans, and the old destinations are drained, not cut.
    #[tokio::test]
    async fn a_reload_swaps_the_routes() {
        let (r, _m, a, b) = router(&config("routing: {default: {to: [a]}}\n"));
        r.ingest_spans(vec![span("1")]).unwrap();
        // (the new config's sinks are built from its destinations: point them at a closed port)
        let next = config("routing: {default: {to: [b]}}\n");
        r.reload(&next).unwrap();
        r.ingest_spans(vec![span("2")]).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            a.0.lock().unwrap().len(),
            1,
            "the old state flushed what it held"
        );
        assert_eq!(
            b.0.lock().unwrap().len(),
            1,
            "an unchanged destination keeps its sink (and queue) across a reload"
        );
        assert!(
            r.metrics
                .render()
                .contains("router_config_reloads_total{result=\"ok\"} 1")
        );
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: start-only config (listeners, connection cap, max request) is refused on reload
    /// instead of being silently ignored; the running config stays.
    #[tokio::test]
    async fn a_reload_refuses_start_only_changes() {
        let (r, m, a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        let mut next = config("routing: {default: {to: [a]}}\n");
        next.limits.max_connections = 7;
        let e = r.reload(&next).unwrap_err();
        assert!(format!("{e:#}").contains("start-only"), "{e:#}");
        assert!(format!("{e:#}").contains("limits.max_connections"), "{e:#}");
        assert!(
            m.render()
                .contains("router_config_reloads_total{result=\"error\"} 1")
        );
        r.ingest_spans(vec![span("1")]).unwrap();
        settle(&r).await;
        assert_eq!(a.0.lock().unwrap().len(), 1);
    }

    /// Why: an unchanged destination keeps its queue, breaker and metrics across a reload; it is
    /// not drained into the old state while the new state uses it.
    #[tokio::test]
    async fn a_reload_keeps_an_unchanged_destinations_queue() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true, batch: {linger: 10s}}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let hang = Arc::new(Hang);
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), hang as Arc<dyn Sink>)].into();
        let r = Router::with_sinks(&cfg, Arc::new(Metrics::default()), sinks).unwrap();
        r.ingest_spans(vec![span("1")]).unwrap();
        r.reload(&cfg).unwrap();
        let queued = r.destinations()["destinations"][0]["queue_bytes"]
            .as_u64()
            .unwrap();
        assert!(queued > 0, "the queued span stays with the reused delivery");
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a destination naming a TLS file is rebuilt on every reload (a rotated file at the same
    /// path must be re-read); one without is kept. A bad file shows the rebuild: it refuses the reload.
    #[tokio::test]
    async fn a_destination_with_a_tls_file_is_rebuilt_on_an_identical_reload() {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, TEST_CA).unwrap();
        let text = format!(
            "destinations:\n  a: {{url: 'http://x', allow_private: true}}\n  w: {{kind: webhook, url: 'http://x', allow_private: true, tls: {{ca: {}}}}}\n",
            ca.display()
        );
        let only_a = Config::parse(
            &format!("{text}routing: {{default: {{to: [a]}}}}\n"),
            &|_| None,
        )
        .unwrap();
        let (a, w) = (Arc::new(Record::default()), Arc::new(Record::default()));
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), a as Arc<dyn Sink>), ("w".into(), w)].into();
        let r = Router::with_sinks(&only_a, Arc::new(Metrics::default()), sinks).unwrap();
        // the file is rotated to something unreadable as a certificate, at the same path
        std::fs::write(&ca, "rotated").unwrap();
        let e = r.reload(&only_a).unwrap_err();
        assert!(format!("{e:#}").contains("holds no certificate"), "{e:#}");
        let no_tls = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let r2 = router(&no_tls).0;
        r2.reload(&no_tls).unwrap();
        r.shutdown(Duration::from_millis(10)).await;
        r2.shutdown(Duration::from_millis(10)).await;
    }

    const TEST_CA: &str = concat!(
        "-----BEGIN CERTIFICATE-----\n",
        "MIIBdDCCARugAwIBAgIUCO6QblGCfB5kaYgCXmTrr2SKSEowCgYIKoZIzj0EAwIw\n",
        "DzENMAsGA1UEAwwEdGVzdDAgFw0yNjEyMTYxOTI1NDZaGA8yMTI2MTEyMjE5MjU0\n",
        "NlowDzENMAsGA1UEAwwEdGVzdDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABBuO\n",
        "QSgOK9gr8TVb7jK6Ek38bywFAdr9Ikowfhx42rCBYqx9vE8O9JZY7CUZ+z8WBxjC\n",
        "wPH+J++TmMkcjl2K86qjUzBRMB0GA1UdDgQWBBQoXUO3COScpYG8rn8YSMOQ2Viv\n",
        "xjAfBgNVHSMEGDAWgBQoXUO3COScpYG8rn8YSMOQ2VivxjAPBgNVHRMBAf8EBTAD\n",
        "AQH/MAoGCCqGSM49BAMCA0cAMEQCIFuO4F1gOUi9KW6ORDAYc/EFfgTqh8c1viFZ\n",
        "rgUE+qF/AiAbVvdzKM1lQVqU/FnFWacAxfGowWjflLhCEPS17bvVrg==\n",
        "-----END CERTIFICATE-----\n"
    );

    struct SlowSend;
    impl Sink for SlowSend {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                SendOutcome::status(200)
            })
        }
    }

    /// Why: an old delivery draining slowly writes its own gauges last; once it is done, a name that
    /// is still current shows the current delivery's queue, not the old one's.
    #[tokio::test]
    async fn the_old_drain_does_not_clobber_the_current_queue_gauge() {
        let before = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true, batch: {linger: 10ms}}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let after = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true, batch: {linger: 1h}}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(SlowSend) as Arc<dyn Sink>)].into();
        let m = Arc::new(Metrics::default());
        let r = Router::with_sinks(&before, m.clone(), sinks).unwrap();
        r.ingest(vec![span("old")], &Origin::default()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await; // in flight in the slow send
        r.reload(&after).unwrap();
        r.ingest(vec![span("new")], &Origin::default()).unwrap();
        let handles = std::mem::take(&mut *r.drains.lock().unwrap());
        for h in handles {
            h.await.unwrap();
        }
        let now = r.state().deliveries["a"].queued_bytes();
        assert!(now > 0);
        assert!(
            m.render()
                .contains(&format!("router_queue_bytes{{destination=\"a\"}} {now}")),
            "{}",
            m.render()
        );
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a reload that removed a destination, then a later one re-adding it, must not let the
    /// first old drain forget the new destination's metrics.
    #[tokio::test]
    async fn an_old_reload_drain_does_not_forget_a_readded_destination() {
        let cfg_a = config("routing: {default: {to: [a]}}\n");
        let cfg_b = Config::parse(
            "destinations:\n  b: {url: 'http://x', allow_private: true}\nrouting: {default: {to: [b]}}\n",
            &|_| None,
        )
        .unwrap();
        let (r, m, _a, _b) = router(&cfg_a);
        m.request("a", Some(200));
        r.reload(&cfg_b).unwrap();
        r.reload(&cfg_a).unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            m.last("a").success.is_some(),
            "a re-added destination keeps its metrics"
        );
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a reload that keeps a destination keeps its last success and queue gauge; one that
    /// removes a destination forgets it.
    #[tokio::test]
    async fn a_reload_keeps_the_metrics_of_a_kept_destination() {
        let (r, m, _a, _b) = router(&config("routing: {default: {to: [a, b]}}\n"));
        r.ingest_spans(vec![span("1")]).unwrap();
        m.request("a", Some(200));
        m.request("b", Some(200));
        let only_a = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        r.reload(&only_a).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        let list = r.destinations();
        assert!(
            list["destinations"][0]["last_success_unix"].is_u64(),
            "{list}"
        );
        let text = m.render();
        assert!(
            text.contains("router_queue_bytes{destination=\"a\"}"),
            "{text}"
        );
        assert!(
            !text.contains("router_queue_bytes{destination=\"b\"}"),
            "{text}"
        );
        assert!(m.last("b").success.is_none());
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: ingest that still holds the pre-reload state when it is closed retries on the
    /// current one: its span is not counted as dropped at shutdown while the router runs.
    #[tokio::test]
    async fn ingest_on_a_closed_state_retries_on_the_current_one() {
        let (r, m, _a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        let old = r.state();
        r.reload(&config("routing: {default: {to: [a]}}\n"))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        r.ingest_in(old, vec![span("late")], &Origin::default(), None)
            .unwrap();
        assert_eq!(m.outcomes("a").get("dropped_shutdown"), None);
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: once the router has shut down, a request is refused (the client retries elsewhere), not
    /// answered 200 for spans that are counted as dropped at shutdown.
    #[tokio::test]
    async fn ingest_after_shutdown_is_refused() {
        let (r, m, _a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        r.shutdown(Duration::from_millis(10)).await;
        assert_eq!(r.ingest_spans(vec![span("late")]), Err(Refused::Full));
        assert!(
            r.ingest_logs(vec![Log::default()], &Origin::default())
                .is_err()
        );
        assert_eq!(m.outcomes("a").get("dropped_shutdown"), None);
    }

    /// Why: shutdown waits for the drains a reload started.
    #[tokio::test]
    async fn shutdown_awaits_the_drains_a_reload_started() {
        let (r, m, _a, _b) = router(&config("routing: {default: {to: [a, b]}}\n"));
        r.ingest_spans(vec![span("1")]).unwrap();
        let only_a = Config::parse(
            "destinations:\n  a: {url: 'http://x', allow_private: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        r.reload(&only_a).unwrap();
        r.shutdown(Duration::from_secs(2)).await;
        assert!(!m.render().contains("destination=\"b\"}"), "{}", m.render());
    }

    /// Why: a bad config never replaces a good one.
    #[tokio::test]
    async fn a_reload_that_fails_keeps_the_running_config() {
        let (r, m, a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        let mut bad = config("routing: {default: {to: [a]}}\n");
        bad.destinations.get_mut("a").unwrap().url = None;
        assert!(r.reload(&bad).is_err());
        assert!(
            m.render()
                .contains("router_config_reloads_total{result=\"error\"} 1")
        );
        r.ingest_spans(vec![span("1")]).unwrap();
        settle(&r).await;
        assert_eq!(a.0.lock().unwrap().len(), 1);
    }
    fn required_config() -> Config {
        Config::parse(
            "ingest: {ack: {mode: delivered, timeout: 300ms}}\ndestinations:\n  a: {url: 'http://x', allow_private: true, required: true, batch: {linger: 10ms}, retry: {max_attempts: 1}}\n  b: {url: 'http://x', allow_private: true, batch: {linger: 10ms}}\nrouting: {default: {to: [a, b]}}\n",
            &|_| None,
        )
        .unwrap()
    }

    /// A sink that answers `status`.
    struct Answers(u16);
    impl Sink for Answers {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            let s = self.0;
            Box::pin(async move { SendOutcome::status(s) })
        }
    }

    fn router_of(cfg: &Config, a: Arc<dyn Sink>, b: Arc<dyn Sink>) -> Router {
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [("a".to_string(), a), ("b".into(), b)].into();
        Router::with_sinks(cfg, Arc::default(), sinks).unwrap()
    }

    /// Why: `ack: delivered` answers 200 only after the required destination took the span, and a
    /// best-effort destination that fails does not matter.
    #[tokio::test]
    async fn delivered_waits_for_the_required_destination_only() {
        let r = router_of(
            &required_config(),
            Arc::new(Answers(200)),
            Arc::new(Answers(500)),
        );
        let got = r.ingest(vec![span("x")], &Origin::default()).unwrap();
        assert!(got.delivered().await);
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a required destination that refuses, or does not answer in time, is a 503 and not a 200.
    #[tokio::test]
    async fn delivered_is_false_when_the_required_destination_fails_or_hangs() {
        let r = router_of(
            &required_config(),
            Arc::new(Answers(503)),
            Arc::new(Answers(200)),
        );
        assert!(
            !r.ingest(vec![span("x")], &Origin::default())
                .unwrap()
                .delivered()
                .await
        );
        let r = router_of(&required_config(), Arc::new(Hang), Arc::new(Answers(200)));
        let t = std::time::Instant::now();
        assert!(
            !r.ingest(vec![span("x")], &Origin::default())
                .unwrap()
                .delivered()
                .await
        );
        assert!(
            t.elapsed() >= Duration::from_millis(250),
            "it waited for the timeout"
        );
        r.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a raw request routed to a required identity destination mints an ack token for every
    /// span, so the request waits for the 2xx (and fails on a refusal) and forwards the raw bytes.
    #[tokio::test]
    async fn a_raw_request_acks_every_span_for_a_required_destination() {
        struct RawAnswers(u16, Mutex<Vec<bool>>, usize);
        impl Sink for RawAnswers {
            fn send(&self, b: Batch) -> SendFuture<'_> {
                // Forwarding a raw export needs no deep copy of its decoded strings.
                assert_eq!(b.spans[0].name.as_ptr() as usize, self.2);
                self.1.lock().unwrap().push(b.raw.is_some());
                let s = self.0;
                Box::pin(async move { SendOutcome::status(s) })
            }
            fn raw_ok(&self, _: crate::sink::Encoding, _: usize) -> bool {
                true
            }
        }
        let raw = br#"{"resourceSpans":[{"scopeSpans":[{"spans":[
            {"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"a"},
            {"traceId":"02020202020202020202020202020202","spanId":"0202020202020202","name":"b"}]}]}]}"#;
        let spans = otlp::decode_json::<Span>(raw).unwrap().records;
        let cfg = Config::parse(
            "ingest: {ack: {mode: delivered, timeout: 300ms}}\ndestinations:\n  a: {url: 'http://x', allow_private: true, required: true, batch: {linger: 10ms}, retry: {max_attempts: 1}}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let raw_input = || RawInput {
            bytes: raw.to_vec().into(),
            encoding: crate::sink::Encoding::Json,
        };
        let first = spans.clone();
        let seen = Arc::new(RawAnswers(
            200,
            Mutex::new(vec![]),
            first[0].name.as_ptr() as usize,
        ));
        let sink: Arc<dyn Sink> = seen.clone();
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [("a".to_string(), sink)].into();
        let r = Router::with_sinks(&cfg, Arc::default(), sinks).unwrap();
        assert!(
            r.ingest_with_raw(first, &Origin::default(), Some(raw_input()))
                .unwrap()
                .delivered()
                .await
        );
        r.shutdown(Duration::from_millis(10)).await;
        assert_eq!(
            *seen.1.lock().unwrap(),
            [true],
            "the raw fast path was used"
        );

        let seen = Arc::new(RawAnswers(
            500,
            Mutex::new(vec![]),
            spans[0].name.as_ptr() as usize,
        ));
        let sink: Arc<dyn Sink> = seen.clone();
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [("a".to_string(), sink)].into();
        let r = Router::with_sinks(&cfg, Arc::default(), sinks).unwrap();
        assert!(
            !r.ingest_with_raw(spans, &Origin::default(), Some(raw_input()))
                .unwrap()
                .delivered()
                .await
        );
        r.shutdown(Duration::from_millis(10)).await;
        assert_eq!(*seen.1.lock().unwrap(), [true]);
    }

    /// Why: tenant and environment are stamped on the resource unless the span has its own, and
    /// request attributes land on the span without overwriting its own.
    #[tokio::test]
    async fn an_origin_is_stamped_on_the_spans_where_absent() {
        let (r, _m, a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        let origin = Origin {
            tenant: "acme".into(),
            environment: Some("prod".into()),
            attrs: vec![
                ("team".into(), Value::Str("x".into())),
                ("note".into(), Value::Str("no".into())),
            ],
            passthrough: Arc::new(vec![("authorization".into(), "Bearer k".into())]),
        };
        let mut own = span("1");
        own.resource = vec![(
            "deployment.environment".to_string(),
            Value::Str("dev".into()),
        )]
        .into();
        r.ingest(vec![own, span("2")], &origin).unwrap();
        settle(&r).await;
        let got = a.0.lock().unwrap();
        let res = |i: usize, k: &str| {
            got[i]
                .resource
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(res(0, "router.tenant"), Some(Value::Str("acme".into())));
        assert_eq!(
            res(0, "deployment.environment"),
            Some(Value::Str("prod".into())),
            "the key's wins"
        );
        assert_eq!(
            res(1, "deployment.environment"),
            Some(Value::Str("prod".into()))
        );
        assert_eq!(
            got[1].attributes[1],
            ("team".into(), Value::Str("x".into()))
        );
        assert_eq!(
            got[1]
                .attributes
                .iter()
                .filter(|(k, _)| k == "note")
                .count(),
            1,
            "not overwritten"
        );
        assert_eq!(a.1.lock().unwrap()[0][0].0, "authorization");
    }

    type Seen = Vec<(usize, Vec<(String, String)>)>;
    #[derive(Default)]
    struct Logs(Mutex<Seen>);
    impl Sink for Logs {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(async { SendOutcome::status(200) })
        }
        fn send_logs(
            &self,
            l: Arc<Vec<Log>>,
            _: String,
            h: Arc<Vec<(String, String)>>,
        ) -> SendFuture<'_> {
            self.0.lock().unwrap().push((l.len(), h.to_vec()));
            Box::pin(async { SendOutcome::status(200) })
        }
    }

    /// Why: log records go only to destinations that opted in, once, with the request's headers, and are counted.
    #[tokio::test]
    async fn logs_go_to_the_destinations_that_opt_in() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\n  b: {url: 'http://x/v1/traces', allow_private: true}\nrouting: {default: {to: [a, b]}}\n",
            &|_| None,
        )
        .unwrap();
        let (a, b) = (Arc::new(Logs::default()), Arc::new(Logs::default()));
        let m = Arc::new(Metrics::default());
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [
            ("a".to_string(), a.clone() as Arc<dyn Sink>),
            ("b".into(), b.clone()),
        ]
        .into();
        let r = Router::with_sinks(&cfg, m.clone(), sinks).unwrap();
        let origin = Origin {
            passthrough: Arc::new(vec![("x-k".into(), "v".into())]),
            ..Origin::default()
        };
        r.ingest_logs(vec![Log::default(), Log::default()], &origin)
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *a.0.lock().unwrap(),
            [(2, vec![("x-k".to_string(), "v".to_string())])]
        );
        assert!(b.0.lock().unwrap().is_empty());
        assert_eq!(m.total("router_logs_total", ("outcome", "delivered")), 2);
    }

    #[derive(Default)]
    struct LogSeen(Mutex<Vec<Log>>);
    impl Sink for LogSeen {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(async { SendOutcome::status(200) })
        }
        fn send_logs(
            &self,
            l: Arc<Vec<Log>>,
            _: String,
            _: Arc<Vec<(String, String)>>,
        ) -> SendFuture<'_> {
            self.0.lock().unwrap().extend(l.iter().cloned());
            Box::pin(async { SendOutcome::status(200) })
        }
    }

    struct SlowLogs;
    impl Sink for SlowLogs {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(async { SendOutcome::status(200) })
        }
        fn send_logs(
            &self,
            _: Arc<Vec<Log>>,
            _: String,
            _: Arc<Vec<(String, String)>>,
        ) -> SendFuture<'_> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(150)).await;
                SendOutcome::status(200)
            })
        }
    }

    fn logs_router(routing: &str) -> (Router, Arc<Metrics>, Arc<Logs>) {
        let cfg = Config::parse(
            &format!("destinations:\n  a: {{url: 'http://x/v1/traces', allow_private: true, logs: true}}\n  b: {{url: 'http://x/v1/traces', allow_private: true}}\n{routing}"),
            &|_| None,
        )
        .unwrap();
        let a = Arc::new(Logs::default());
        let sinks: BTreeMap<String, Arc<dyn Sink>> = [
            ("a".to_string(), a.clone() as Arc<dyn Sink>),
            ("b".into(), Arc::new(Logs::default())),
        ]
        .into();
        let m = Arc::new(Metrics::default());
        (Router::with_sinks(&cfg, m.clone(), sinks).unwrap(), m, a)
    }

    /// Why: a log whose matching routes name only destinations without `logs: true` is counted, not lost silently.
    #[tokio::test]
    async fn a_log_routed_only_to_non_log_destinations_is_counted_unrouted() {
        let (r, m, a) = logs_router("routing: {default: {to: [b]}}\n");
        r.ingest_logs(vec![Log::default(); 2], &Origin::default())
            .unwrap();
        r.shutdown(Duration::from_secs(1)).await;
        assert_eq!(m.total("router_logs_total", ("outcome", "unrouted")), 2);
        assert!(a.0.lock().unwrap().is_empty());
    }

    /// Why: `sample` applies to spans only: a route that samples everything out still delivers its
    /// logs, and logs never advance a reservoir.
    #[tokio::test]
    async fn logs_ignore_sampling_and_leave_sampler_state_alone() {
        let (r, m, _a) = logs_router(
            "routing:\n  routes:\n    - {name: x, to: [a], sample: {rate: 0}}\n    - {name: y, to: [a], sample: {mode: reservoir, traces: 1, window: 1h}}\n",
        );
        r.ingest_logs(vec![Log::default(); 3], &Origin::default())
            .unwrap();
        // the reservoir still has its one trace for a span
        r.ingest(vec![span("x")], &Origin::default()).unwrap();
        r.shutdown(Duration::from_secs(1)).await;
        assert_eq!(m.total("router_logs_total", ("outcome", "delivered")), 3);
        assert_eq!(m.total("router_logs_total", ("outcome", "sampled_out")), 0);
        assert_eq!(m.total("router_spans_total", ("outcome", "delivered")), 1);
    }

    /// Why: logs with no destination that takes them are counted, not lost silently; and
    /// shutdown waits for log sends in flight.
    #[tokio::test]
    async fn unrouted_logs_are_counted_and_shutdown_awaits_log_sends() {
        let (r, m, _a, _b) = router(&config("routing: {default: {to: [a]}}\n"));
        r.ingest_logs(vec![Log::default(); 3], &Origin::default())
            .unwrap();
        assert_eq!(m.total("router_logs_total", ("outcome", "unrouted")), 3);
        r.shutdown(Duration::from_millis(10)).await;
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(SlowLogs) as Arc<dyn Sink>)].into();
        let m = Arc::new(Metrics::default());
        let r = Router::with_sinks(&cfg, m.clone(), sinks).unwrap();
        r.ingest_logs(vec![Log::default()], &Origin::default())
            .unwrap();
        r.shutdown(Duration::from_secs(2)).await;
        assert_eq!(m.total("router_logs_total", ("outcome", "delivered")), 1);
    }

    struct HangLogs;
    impl Sink for HangLogs {
        fn send(&self, _: Batch) -> SendFuture<'_> {
            Box::pin(async { SendOutcome::status(200) })
        }
        fn send_logs(
            &self,
            _: Arc<Vec<Log>>,
            _: String,
            _: Arc<Vec<(String, String)>>,
        ) -> SendFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn reload_keeps_in_flight_log_permits() {
        let cfg = Config::parse(
            "destinations:
  a: {url: 'http://127.0.0.1:4318/v1/traces', allow_private: true, logs: true}
routing: {default: {to: [a]}}
",
            &|_| None,
        )
        .unwrap();
        let r = Router::new(&cfg, Arc::new(Metrics::default())).unwrap();
        let state = r.state();
        let held = state.logs[0].permits.try_acquire().unwrap();
        r.reload(&cfg).unwrap();
        assert_eq!(
            r.state().logs[0].permits.available_permits(),
            LOGS_IN_FLIGHT - 1
        );
        drop(held);
        assert_eq!(
            r.state().logs[0].permits.available_permits(),
            LOGS_IN_FLIGHT
        );
        r.shutdown(Duration::from_secs(1)).await;
    }

    /// Why: every log record is counted: those whose send is cut off at the shutdown deadline are
    /// `dropped_shutdown`, not lost silently.
    #[tokio::test]
    async fn log_sends_cut_off_at_shutdown_are_counted() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(HangLogs) as Arc<dyn Sink>)].into();
        let m = Arc::new(Metrics::default());
        let r = Router::with_sinks(&cfg, m.clone(), sinks).unwrap();
        r.ingest_logs(vec![Log::default(); 2], &Origin::default())
            .unwrap();
        r.shutdown(Duration::from_millis(10)).await;
        assert_eq!(
            m.total("router_logs_total", ("outcome", "dropped_shutdown")),
            2
        );
    }

    /// Why: log bytes are charged to the memory cap until their send finishes, and released after.
    #[tokio::test]
    async fn log_bytes_are_charged_and_released() {
        let cfg = Config::parse(
            "limits: {memory_bytes: 400}\ndestinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(HangLogs) as Arc<dyn Sink>)].into();
        let r = Router::with_sinks(&cfg, Arc::default(), sinks).unwrap();
        let l = Log {
            body: Value::Str("x".repeat(100)),
            ..Log::default()
        };
        assert!(r.ingest_logs(vec![l.clone()], &Origin::default()).is_ok());
        assert!(
            r.queued_bytes() >= 200,
            "the log is charged: {}",
            r.queued_bytes()
        );
        assert_eq!(r.ingest_logs(vec![l], &Origin::default()), Err(Full));
        r.shutdown(Duration::from_millis(10)).await;
        assert_eq!(r.queued_bytes(), 0, "released when the send ends");
    }

    /// Why: a request answered 429 is retried by its client; counting its records as dropped for a
    /// destination at its send limit would count them twice.
    #[tokio::test]
    async fn a_refused_log_request_counts_nothing() {
        let cfg = |memory: u64| {
            Config::parse(
                &format!("limits: {{memory_bytes: {memory}}}\ndestinations:\n  a: {{url: 'http://x/v1/traces', allow_private: true, logs: true}}\n  b: {{url: 'http://x/v1/traces', allow_private: true, logs: true}}\nrouting: {{default: {{to: [a, b]}}}}\n"),
                &|_| None,
            )
            .unwrap()
        };
        let l = Log {
            body: Value::Str("x".repeat(100)),
            ..Log::default()
        };
        for (memory, refused) in [(100, true), (1 << 20, false)] {
            let sinks: BTreeMap<String, Arc<dyn Sink>> = [
                ("a".to_string(), Arc::new(HangLogs) as Arc<dyn Sink>),
                ("b".into(), Arc::new(HangLogs)),
            ]
            .into();
            let m = Arc::new(Metrics::default());
            let r = Router::with_sinks(&cfg(memory), m.clone(), sinks).unwrap();
            let a = r
                .state()
                .logs
                .iter()
                .find(|d| d.name == "a")
                .unwrap()
                .permits
                .clone();
            let _full = a.try_acquire_many_owned(LOGS_IN_FLIGHT as u32).unwrap();
            let got = r.ingest_logs(vec![l.clone()], &Origin::default());
            assert_eq!(got.is_err(), refused);
            assert_eq!(
                m.total("router_logs_total", ("outcome", "dropped_overflow")),
                u64::from(!refused),
                "memory {memory}"
            );
            r.shutdown(Duration::from_millis(10)).await;
        }
    }

    /// Why: the bytes of a send task that is aborted before it ever ran are given back.
    #[tokio::test]
    async fn bytes_of_a_log_send_that_never_ran_are_released() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'http://x/v1/traces', allow_private: true, logs: true}\nrouting: {default: {to: [a]}}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(HangLogs) as Arc<dyn Sink>)].into();
        let r = Router::with_sinks(&cfg, Arc::default(), sinks).unwrap();
        r.ingest_logs(vec![Log::default()], &Origin::default())
            .unwrap();
        // (current-thread runtime: the task has not been polled yet)
        assert!(r.queued_bytes() > 0);
        r.log_sends.lock().unwrap().abort_all();
        tokio::task::yield_now().await;
        assert_eq!(r.queued_bytes(), 0);
    }

    /// Why: a route test shows the routes, the sampling and each destination's own span, and sends nothing.
    #[tokio::test]
    async fn explain_shows_routes_and_each_destinations_span() {
        let cfg = config(
            "routing:\n  routes:\n    - {name: x, to: [a], transforms: [pii]}\n    - {name: y, to: [b], sample: {rate: 0}}\n",
        );
        let (r, m, a, _b) = router(&cfg);
        let out = r.explain(&[span("mail me@x.io")]);
        let s = &out["spans"][0];
        assert_eq!(s["routes"], json!(["x", "y"]));
        assert_eq!(s["sampled_out"], json!(["b"]));
        let sent = s["destinations"]["a"]["span"].to_string();
        assert!(
            sent.contains("[REDACTED]") && !sent.contains("me@x.io"),
            "{sent}"
        );
        assert!(s["destinations"].get("b").is_none());
        settle(&r).await;
        assert!(
            a.0.lock().unwrap().is_empty() && !m.render().contains("delivered"),
            "nothing was sent"
        );
    }

    /// Why: a route test shows what each destination would get, its `map` applied; a span the map
    /// drops is listed as filtered (as it is counted), not shown as sent.
    #[tokio::test]
    async fn explain_applies_each_destinations_map() {
        let text = "destinations:\n  a: {url: 'http://x', allow_private: true, map: genai_1_37}\n  b: {url: 'http://x', allow_private: true, map: genai_only}\nrouting: {default: {to: [a, b]}}\n";
        let (r, _, _, _) = router(&Config::parse(text, &|_| None).unwrap());
        let mut call = span("q");
        call.attributes = [
            ("llm.provider", "openai"),
            ("llm.model_name", "gpt-4o"),
            ("llm.input_messages.0.message.role", "user"),
            ("llm.input_messages.0.message.content", "hi"),
        ]
        .map(|(k, v)| (k.to_string(), Value::Str(v.into())))
        .to_vec();
        let out = r.explain(&[call, span("plain")]);
        let sent = out["spans"][0]["destinations"]["a"]["span"].to_string();
        assert!(
            sent.contains("gen_ai.input.messages") && sent.contains("gen_ai.system"),
            "{sent}"
        );
        let plain = &out["spans"][1];
        assert!(plain["destinations"].get("b").is_none(), "{plain}");
        assert_eq!(plain["filtered"], json!(["b"]));
        settle(&r).await;
    }

    /// Why: `/v1/admin/destinations` says what each destination is (not "otlp" for all).
    #[tokio::test]
    async fn destinations_are_listed_with_their_real_kind() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'https://x.example.com/v1/traces'}\n  b: {kind: webhook, url: 'https://y.example.com/h'}\n  c: {kind: stdout}\n  d: {preset: slack, url: 'https://hooks.slack.com/services/T0/B0/x'}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> = ["a", "b", "c", "d"]
            .map(|n| (n.to_string(), Arc::new(Answers(200)) as Arc<dyn Sink>))
            .into();
        let r = Router::with_sinks(&cfg, Arc::new(Metrics::default()), sinks).unwrap();
        let list = r.destinations();
        let kinds: Vec<_> = list["destinations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["otlp", "webhook", "stdout", "webhook"]);
    }

    /// Why: the admin API names a destination without its credentials, and a probe reports its answer.
    #[tokio::test]
    async fn destinations_are_listed_without_credentials_and_probed() {
        let cfg = Config::parse(
            "destinations:\n  a: {url: 'https://x.example.com/v1/traces?token=t', required: true}\n",
            &|_| None,
        )
        .unwrap();
        let sinks: BTreeMap<String, Arc<dyn Sink>> =
            [("a".to_string(), Arc::new(Answers(204)) as Arc<dyn Sink>)].into();
        let m = Arc::new(Metrics::default());
        let r = Router::with_sinks(&cfg, m.clone(), sinks).unwrap();
        m.request("a", Some(503));
        let list = r.destinations();
        let d = &list["destinations"][0];
        assert_eq!(d["url"], "https://x.example.com/v1/traces");
        assert_eq!(
            (d["required"].clone(), d["last_error"].clone()),
            (json!(true), json!("HTTP 503"))
        );
        assert!(!list.to_string().contains("token"));
        let p = r.probe("a").await.unwrap();
        assert_eq!(p["status"], 204);
        assert!(r.probe("nope").await.is_none());
        r.shutdown(Duration::from_millis(10)).await;
    }
}
