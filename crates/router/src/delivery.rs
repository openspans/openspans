// `step` and `backoff` are imported from darkfiber pr979 (482d63b) crates/router/src/lib.rs; the queue, batcher and sender replace its leases and streams.
//! One destination's delivery: a queue bounded in bytes (with an overflow policy), a batcher
//! (`max_spans`, `max_bytes`, `linger`) and up to `max_in_flight` senders that retry (`step`: full
//! jitter backoff, `Retry-After`, `max_attempts`, `max_elapsed`), a circuit breaker with failover,
//! a dead letter, and a count of every span's end (`router_spans_total{outcome}`). Nothing here
//! touches another destination's queue but by the operator's `failover` and `dead_letter`: a slow
//! or dead one fills only its own.
use bytes::Bytes;
use otlp::{Span, Value};

use crate::meta::{Ack, Meta, TrackedSpan};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Notify, Semaphore, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::metrics::Metrics;
use crate::sink::{
    Batch, BreakerConfig, DestinationConfig, Overflow, RetryConfig, SendOutcome, Sink,
};
use crate::transform::Plan;

/// What to do after the `attempt`th send of a batch (from 1) was answered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Done,
    /// Send it again after this wait.
    Retry(Duration),
    /// Give it up, counted as this outcome.
    Drop(&'static str),
}

/// A 4xx (but 408 and 429) is the data's fault and dropped at once; anything else is the
/// destination's and retried, until `max_attempts`. `jitter` in [0, 1).
pub fn step(out: SendOutcome, attempt: u32, retry: &RetryConfig, jitter: f64) -> Step {
    match out.status {
        Some(200..=299) => return Step::Done,
        Some(s @ 400..=499) if s != 408 && s != 429 => return Step::Drop("dropped_4xx"),
        _ => {}
    }
    if attempt >= retry.max_attempts {
        return Step::Drop("dropped_retries");
    }
    let max = retry.max_backoff.0;
    let wait = backoff(attempt, max, jitter);
    // (a destination's own `Retry-After` is honoured, held to `max_backoff`)
    Step::Retry(out.retry_after.map_or(wait, |a| wait.max(a.min(max))))
}

pub(crate) fn retry_step(
    out: SendOutcome,
    attempt: u32,
    retry: &RetryConfig,
    elapsed: Duration,
) -> Step {
    match step(out, attempt, retry, rand::random()) {
        Step::Retry(wait)
            if retry
                .max_elapsed
                .is_some_and(|max| elapsed.saturating_add(wait) > max.0) =>
        {
            Step::Drop("dropped_retries")
        }
        next => next,
    }
}

/// The wait after the `attempt`th failed send: full jitter (anywhere from none to the ceiling,
/// chosen by `jitter`), the ceiling being 100 ms doubling, at most `max`.
pub fn backoff(attempt: u32, max: Duration, jitter: f64) -> Duration {
    let max_ms = max.as_millis().min(u128::from(u64::MAX)) as u64;
    let ceiling = (100u64 << attempt.saturating_sub(1).min(20)).min(max_ms);
    Duration::from_millis((ceiling as f64 * jitter) as u64)
}

/// What a queued copy holds: its span, and the span it was made from where that is kept.
fn held_bytes(span: &Span, meta: &Meta) -> usize {
    span_bytes(span) + meta.before.as_ref().map_or(0, |b| span_bytes(&b.span))
}

fn piece_bytes(spans: &[Span], metas: &[Meta]) -> usize {
    (spans.iter().zip(metas))
        .map(|(s, m)| held_bytes(s, m))
        .sum()
}

/// A span's weight in a queue: what its strings and values come to, and a fixed share for the rest.
pub fn span_bytes(s: &Span) -> usize {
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
    let events: usize = s
        .events
        .iter()
        .map(|e| 32 + e.name.len() + kvs(&e.attributes))
        .sum();
    let links: usize = s.links.iter().map(|l| 48 + kvs(&l.attributes)).sum();
    160 + s.name.len()
        + s.status_message.len()
        + s.trace_state.len()
        + s.scope.name.len()
        + s.scope.version.len()
        + s.scope.schema_url.len()
        + s.scope.resource_schema_url.len()
        + kvs(&s.scope.attributes)
        + kvs(&s.attributes)
        + kvs(&s.resource)
        + events
        + links
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A destination as an admin's `GET /v1/admin/destinations` shows it. Never a secret or a span.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DestinationStatus {
    pub queue_bytes: u64,
    /// `closed`, `open` or `half_open`.
    pub breaker: &'static str,
    /// How the last failed send went (a status, or no answer), never the destination's words.
    pub last_error: Option<String>,
    pub last_success_unix_ms: Option<u64>,
    /// Spans delivered.
    pub sent: u64,
    /// Spans this destination did not deliver (dropped, dead-lettered or failed over).
    pub dropped: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Closed,
    Open(Instant),
    /// One probe send is let through; `true` while it is out.
    HalfOpen(bool),
}

/// Opens after `failures` sends in a row that failed (no answer, 408, 5xx); after `cooldown` lets
/// one probe through; the probe's answer closes it or opens it again.
struct Breaker {
    cfg: BreakerConfig,
    state: State,
    fails: u32,
}

impl Breaker {
    fn code(&self) -> i64 {
        match self.state {
            State::Closed => 0,
            State::Open(_) => 1,
            State::HalfOpen(_) => 2,
        }
    }

    /// None: send. Some: wait this long (the breaker is open, or a probe is out).
    fn admit(&mut self, now: Instant) -> Option<Duration> {
        match self.state {
            State::Closed => None,
            State::Open(since) => match (since + self.cfg.cooldown.0).checked_duration_since(now) {
                Some(left) if !left.is_zero() => Some(left),
                _ => {
                    self.state = State::HalfOpen(true);
                    None
                }
            },
            State::HalfOpen(_) => Some(Duration::from_millis(25)),
        }
    }

    fn success(&mut self) {
        self.fails = 0;
        self.state = State::Closed;
    }

    fn failure(&mut self, now: Instant) {
        self.fails += 1;
        match self.state {
            State::Closed if self.fails >= self.cfg.failures => self.state = State::Open(now),
            State::HalfOpen(_) => self.state = State::Open(now),
            _ => {}
        }
    }
}

#[allow(clippy::large_enum_variant)] // (boxing every span would add an allocation to the common path)
pub(crate) enum Item {
    Span(TrackedSpan),
    /// One original OTLP request, forwarded as sent to an identity destination.
    Raw {
        spans: Vec<TrackedSpan>,
        body: Bytes,
    },
}

impl Item {
    fn size(&self) -> usize {
        match self {
            Self::Span(s) => held_bytes(s, &s.meta),
            Self::Raw { spans, body } => {
                spans.iter().map(|s| span_bytes(s)).sum::<usize>() + body.len()
            }
        }
    }

    fn spans_len(&self) -> u64 {
        match self {
            Item::Span(_) => 1,
            Item::Raw { spans, .. } => spans.len() as u64,
        }
    }
}

/// How `Delivery::admit` answered an export staged for block queues.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Admit {
    Admitted,
    /// A queue is too full for it now: the exporter is to retry.
    Full,
    /// It is bigger than a whole empty queue of these destinations (each with its spans' count):
    /// it can never be taken.
    TooLarge(Vec<(String, u64)>),
}

struct Queue {
    items: VecDeque<(Item, usize)>,
    /// The bytes of `items` alone (`Inner::bytes` also holds what is in flight).
    bytes: u64,
    closed: bool,
}

/// Where this destination's spans go when its breaker is open (`failover`) and when they are
/// dropped (`dead_letter`): other destinations' queues, linked once all are built.
#[derive(Default)]
struct Links {
    failover: Vec<Arc<Inner>>,
    dead_letter: Option<Arc<Inner>>,
    /// What this destination's own routes hide from it, in what others hand it too.
    hides: Plan,
}

struct Inner {
    name: String,
    queue: Mutex<Queue>,
    wake: Notify,
    /// Bytes queued or in flight.
    bytes: AtomicU64,
    global: Arc<AtomicU64>,
    max_bytes: u64,
    overflow: Overflow,
    metrics: Arc<Metrics>,
    breaker: Mutex<Breaker>,
    sent: AtomicU64,
    dropped: AtomicU64,
    last_error: Mutex<Option<String>>,
    last_success_ms: AtomicU64,
    links: Mutex<Links>,
    failover_names: Vec<String>,
    dead_letter_name: Option<String>,
}

impl Inner {
    /// `n` spans ended as `outcome`.
    fn count(&self, outcome: &'static str, n: u64) {
        if n == 0 {
            return;
        }
        self.metrics.spans(&self.name, outcome, n);
        let side = if outcome == "delivered" {
            &self.sent
        } else {
            &self.dropped
        };
        side.fetch_add(n, Ordering::Relaxed);
    }

    fn release(&self, bytes: u64) {
        let left = self.bytes.fetch_sub(bytes, Ordering::AcqRel) - bytes;
        self.global.fetch_sub(bytes, Ordering::AcqRel);
        self.metrics.queue_bytes(&self.name, left);
    }

    fn take_bytes(&self, bytes: u64) {
        let now = self.bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
        self.global.fetch_add(bytes, Ordering::AcqRel);
        self.metrics.queue_bytes(&self.name, now);
    }

    fn enqueue(&self, span: TrackedSpan) -> bool {
        self.enqueue_item(Item::Span(span))
    }

    fn enqueue_raw(&self, spans: Vec<TrackedSpan>, body: Bytes) -> bool {
        self.enqueue_item(Item::Raw { spans, body })
    }

    fn enqueue_item(&self, item: Item) -> bool {
        let size = item.size();
        let mut q = lock(&self.queue);
        if q.closed {
            let n = item.spans_len();
            drop(q);
            self.count("dropped_shutdown", n);
            return false;
        }
        let mut evicted = 0;
        // (no eviction makes room for a span that is too big even with the queue empty)
        let over =
            (self.bytes.load(Ordering::Acquire) + size as u64).saturating_sub(self.max_bytes);
        let evictable = self.overflow == Overflow::DropOldest && over <= q.bytes;
        let fits = loop {
            if self.bytes.load(Ordering::Acquire) + size as u64 <= self.max_bytes {
                break true;
            }
            let oldest = match evictable {
                true => q.items.pop_front(),
                false => None,
            };
            match oldest {
                Some((old, n)) => {
                    q.bytes -= n as u64;
                    self.release(n as u64);
                    evicted += old.spans_len();
                }
                None => break false,
            }
        };
        if fits {
            self.take_bytes(size as u64);
            q.bytes += size as u64;
            q.items.push_back((item, size));
        } else {
            evicted += item.spans_len();
        }
        drop(q);
        self.count("dropped_overflow", evicted);
        if fits {
            self.wake.notify_one();
        }
        fits
    }

    fn breaker_open(&self) -> bool {
        matches!(lock(&self.breaker).state, State::Open(_))
    }

    fn breaker_event(&self, f: impl FnOnce(&mut Breaker)) {
        let mut b = lock(&self.breaker);
        let before = b.code();
        f(&mut b);
        if b.code() != before {
            self.metrics.breaker(&self.name, b.code());
        }
    }

    /// Hands `spans` to the first of `to` whose breaker is not open (else the first), counting
    /// them here as `outcome`.
    fn forward(&self, spans: Vec<TrackedSpan>, to: &[Arc<Inner>], outcome: &'static str) {
        self.count(outcome, spans.len() as u64);
        let Some(target) = to.iter().find(|t| !t.breaker_open()).or(to.first()) else {
            return;
        };
        let hides = lock(&target.links).hides.clone();
        for mut s in spans {
            if !hides.is_identity() {
                s.hide(&hides);
            }
            target.enqueue(s);
        }
    }

    fn failover(&self) -> Vec<Arc<Inner>> {
        lock(&self.links).failover.clone()
    }

    /// Ends `spans` as `outcome`: to the dead letter if there is one (counted `dead_lettered`),
    /// else counted as `outcome`.
    /// The dead letter's copies carry no ack token (it is a copy for the operator, not a delivery);
    /// `spans` themselves are left to fail their requests' `ack: delivered`.
    fn give_up(&self, spans: &[Span], metas: &[Meta], outcome: &'static str) {
        match lock(&self.links).dead_letter.clone() {
            Some(dl) => {
                let copies = (spans.iter().zip(metas))
                    .map(|(span, meta)| TrackedSpan {
                        span: span.clone(),
                        meta: meta.without_ack(),
                    })
                    .collect();
                self.forward(copies, &[dl], "dead_lettered");
            }
            None => self.count(outcome, spans.len() as u64),
        }
    }

    /// Hands `spans` (with their metadata) to the failover. The copies take new ack tokens
    /// explicitly: whether the failover delivers them is what answers `ack: delivered`, so these
    /// originals count as delivered.
    fn fail_over(&self, spans: &[Span], metas: &[Meta], to: &[Arc<Inner>]) {
        let copies = (spans.iter().zip(metas))
            .map(|(span, meta)| TrackedSpan {
                span: span.clone(),
                meta: meta.follow(),
            })
            .collect();
        self.forward(copies, to, "failed_over");
        metas
            .iter()
            .filter_map(|m| m.ack.as_ref())
            .for_each(Ack::delivered);
    }

    /// As `fail_over`, for tracked spans still in hand (the breaker gate).
    fn fail_over_tracked(&self, tracked: &[TrackedSpan], to: &[Arc<Inner>]) {
        let copies = tracked.iter().map(TrackedSpan::follow).collect();
        self.forward(copies, to, "failed_over");
        tracked
            .iter()
            .filter_map(|t| t.meta.ack.as_ref())
            .for_each(Ack::delivered);
    }
}

pub struct Delivery {
    inner: Arc<Inner>,
    stop: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Delivery {
    pub(crate) fn blocking(&self) -> bool {
        self.inner.overflow == Overflow::Block
    }

    /// Lock only matching block queues, always in destination order. No worker can take
    /// part of this request or race the capacity check before every queue has room.
    /// An export bigger than a whole empty block queue is `TooLarge` (it can never be taken, so
    /// retrying is pointless), whatever the other queues hold.
    pub(crate) fn admit(pending: BTreeMap<&str, (&Delivery, Vec<Item>)>) -> Admit {
        let mut blocked = Vec::new();
        let mut normal = Vec::new();
        let mut too_large = Vec::new();
        for (name, (d, items)) in pending {
            if !d.blocking() {
                normal.push((d, items));
                continue;
            }
            let spans = items.iter().map(Item::spans_len).sum::<u64>();
            let items: Vec<_> = items
                .into_iter()
                .map(|item| {
                    let size = item.size();
                    (item, size)
                })
                .collect();
            let bytes = items.iter().map(|(_, n)| *n as u64).sum::<u64>();
            if bytes > d.inner.max_bytes {
                too_large.push((name.to_string(), spans));
            }
            blocked.push((d, items, bytes));
        }
        if !too_large.is_empty() {
            return Admit::TooLarge(too_large);
        }
        let mut locked = Vec::new();
        for (d, items, bytes) in blocked {
            let i = &d.inner;
            let q = lock(&i.queue);
            if q.closed || d.blocks_ingest() || bytes > i.max_bytes.saturating_sub(d.queued_bytes())
            {
                return Admit::Full;
            }
            locked.push((i, q, items, bytes));
        }
        for (i, mut q, items, bytes) in locked {
            i.take_bytes(bytes);
            q.bytes += bytes;
            q.items.extend(items);
            drop(q);
            i.wake.notify_one();
        }
        for (d, items) in normal {
            for item in items {
                d.inner.enqueue_item(item);
            }
        }
        Admit::Admitted
    }

    /// Starts `name`'s batcher and senders. `global` counts the bytes queued over all destinations.
    pub fn spawn(
        name: &str,
        sink: Arc<dyn Sink>,
        cfg: &DestinationConfig,
        metrics: Arc<Metrics>,
        global: Arc<AtomicU64>,
    ) -> Delivery {
        let (stop, stopped) = watch::channel(false);
        let inner = Arc::new(Inner {
            name: name.to_string(),
            queue: Mutex::new(Queue {
                items: VecDeque::new(),
                bytes: 0,
                closed: false,
            }),
            wake: Notify::new(),
            bytes: AtomicU64::new(0),
            global,
            max_bytes: cfg.queue.max_bytes.0,
            overflow: cfg.queue.overflow,
            breaker: Mutex::new(Breaker {
                cfg: cfg.breaker,
                state: State::Closed,
                fails: 0,
            }),
            metrics: metrics.clone(),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            last_error: Mutex::new(None),
            last_success_ms: AtomicU64::new(0),
            links: Mutex::new(Links::default()),
            failover_names: cfg.failover.clone(),
            dead_letter_name: cfg.dead_letter.clone(),
        });
        metrics.breaker(name, 0);
        let worker = Arc::new(Worker {
            inner: inner.clone(),
            sink,
            batch: cfg.batch,
            retry: cfg.retry,
            in_flight: cfg.max_in_flight.max(1),
            stopped,
        });
        let task = tokio::spawn(worker.run());
        Delivery {
            inner,
            stop,
            task: Mutex::new(Some(task)),
        }
    }

    /// Connects `failover` and `dead_letter` to the destinations they name (of `all`, this one's
    /// siblings): called once they are all built. A name that is none is skipped (config checks it).
    pub fn link(&self, all: &BTreeMap<String, Delivery>) {
        let pick = |n: &String| all.get(n).map(|d| d.inner.clone());
        self.set_links(pick, Plan::default());
    }

    /// As `link`, for a state whose deliveries are behind `Arc`; `hides` is `Rules::hides`.
    pub fn link_arcs(&self, all: &BTreeMap<String, Arc<Delivery>>, hides: Plan) {
        let pick = |n: &String| all.get(n).map(|d| d.inner.clone());
        self.set_links(pick, hides);
    }

    fn set_links(&self, pick: impl Fn(&String) -> Option<Arc<Inner>>, hides: Plan) {
        let links = Links {
            failover: self.inner.failover_names.iter().filter_map(&pick).collect(),
            dead_letter: self.inner.dead_letter_name.as_ref().and_then(&pick),
            hides,
        };
        *lock(&self.inner.links) = links;
    }

    /// Queues `span`; past the queue's cap the overflow policy decides (`drop_oldest` makes room,
    /// `drop_newest` and `block` drop this one; each counted `dropped_overflow`), so a slow
    /// destination never slows ingest. Returns whether it was queued.
    pub fn enqueue(&self, span: impl Into<TrackedSpan>) -> bool {
        self.inner.enqueue(span.into())
    }

    /// Queues one original OTLP request `body` with the `spans` it holds (for an identity
    /// destination): it is sent as one piece, preserving the request's grouping and bytes.
    pub fn enqueue_raw(&self, spans: Vec<TrackedSpan>, body: Bytes) -> bool {
        self.inner.enqueue_raw(spans, body)
    }

    /// Whether this destination's policy is `block` and its queue is nearly full: ingest answers
    /// 429 and the exporter retries, instead of spans dropping.
    pub fn blocks_ingest(&self) -> bool {
        self.inner.overflow == Overflow::Block
            && self.queued_bytes() >= self.inner.max_bytes - self.inner.max_bytes / 10
    }

    pub fn queued_bytes(&self) -> u64 {
        self.inner.bytes.load(Ordering::Acquire)
    }

    /// Writes this delivery's gauges again (queue bytes, breaker): after an old delivery of the
    /// same name drained, which wrote its own last values over them.
    pub fn reassert_gauges(&self) {
        let i = &self.inner;
        self.inner.metrics.queue_bytes(&i.name, self.queued_bytes());
        self.inner.metrics.breaker(&i.name, lock(&i.breaker).code());
    }

    pub fn status(&self) -> DestinationStatus {
        let i = &self.inner;
        let ok = i.last_success_ms.load(Ordering::Relaxed);
        DestinationStatus {
            queue_bytes: self.queued_bytes(),
            breaker: match lock(&i.breaker).state {
                State::Closed => "closed",
                State::Open(_) => "open",
                State::HalfOpen(_) => "half_open",
            },
            last_error: lock(&i.last_error).clone(),
            last_success_unix_ms: (ok > 0).then_some(ok),
            sent: i.sent.load(Ordering::Relaxed),
            dropped: i.dropped.load(Ordering::Relaxed),
        }
    }

    /// Stops taking spans and flushes what is queued for up to `drain`; what is left is counted
    /// as `dropped_shutdown`.
    pub async fn shutdown(&self, drain: Duration) {
        lock(&self.inner.queue).closed = true;
        self.inner.wake.notify_one();
        let Some(mut task) = lock(&self.task).take() else {
            return;
        };
        if tokio::time::timeout(drain, &mut task).await.is_err() {
            let _ = self.stop.send(true);
            let _ = task.await;
        }
    }
}

struct Worker {
    inner: Arc<Inner>,
    sink: Arc<dyn Sink>,
    batch: crate::sink::BatchConfig,
    retry: RetryConfig,
    in_flight: usize,
    stopped: watch::Receiver<bool>,
}

enum Take {
    Batch(Vec<TrackedSpan>, Option<Bytes>, usize),
    /// Closed and empty.
    Done,
    /// Shutdown gave up on the drain: what was in hand.
    Stopped(Vec<TrackedSpan>, usize),
}

impl Worker {
    fn stopped(&self) -> impl Future<Output = ()> {
        let mut rx = self.stopped.clone();
        async move {
            let _ = rx.wait_for(|s| *s).await;
        }
    }

    /// The next batch: up to `max_spans` or `max_bytes`, or what came within `linger` of its
    /// first span, or what is queued once the queue is closed.
    async fn take(&self) -> Take {
        let q = &self.inner.queue;
        let (mut spans, mut size) = (vec![], 0usize);
        let mut deadline: Option<Instant> = None;
        let stopped = self.stopped();
        tokio::pin!(stopped);
        loop {
            let woken = self.inner.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let mut from_raw = None;
            let closed = {
                let mut q = lock(q);
                if spans.is_empty() && matches!(q.items.front(), Some((Item::Raw { .. }, _))) {
                    let Some((Item::Raw { spans, body }, n)) = q.items.pop_front() else {
                        unreachable!()
                    };
                    q.bytes -= n as u64;
                    from_raw = Some((spans, Some(body), n));
                } else {
                    while spans.len() < self.batch.max_spans
                        && (size as u64) < self.batch.max_bytes.0
                    {
                        match q.items.front() {
                            Some((Item::Span(_), _)) => {}
                            _ => break,
                        }
                        let Some((Item::Span(s), n)) = q.items.pop_front() else {
                            break;
                        };
                        q.bytes -= n as u64;
                        spans.push(s);
                        size += n;
                    }
                }
                q.closed
            };
            if let Some((s, r, n)) = from_raw {
                return Take::Batch(s, r, n);
            }
            // (a batch ends once it holds max_bytes, so it can pass it by one span)
            let full = spans.len() >= self.batch.max_spans || size as u64 >= self.batch.max_bytes.0;
            if !spans.is_empty() && (full || closed) {
                return Take::Batch(spans, None, size);
            }
            if closed {
                return Take::Done;
            }
            if !spans.is_empty() {
                deadline.get_or_insert_with(|| Instant::now() + self.batch.linger.0);
            }
            let linger = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                () = &mut stopped => return Take::Stopped(spans, size),
                () = &mut woken => {}
                () = linger => return Take::Batch(spans, None, size),
            }
        }
    }

    async fn run(self: Arc<Self>) {
        let slots = Arc::new(Semaphore::new(self.in_flight));
        let mut sends = JoinSet::new();
        loop {
            let (spans, raw, size) = match self.take().await {
                Take::Batch(s, r, n) => (s, r, n),
                Take::Done => break,
                Take::Stopped(s, n) => {
                    self.abandon(s.len() as u64, n as u64);
                    break;
                }
            };
            let permit = tokio::select! {
                biased;
                () = self.stopped() => None,
                p = slots.clone().acquire_owned() => p.ok(),
            };
            let Some(permit) = permit else {
                self.abandon(spans.len() as u64, size as u64);
                break;
            };
            if !self.gate(&spans, size).await {
                // (forwarded to the failover, or shutdown stopped it)
                continue;
            }
            let me = self.clone();
            sends.spawn(async move {
                me.send_batch(spans, raw, size).await;
                drop(permit);
            });
            while sends.try_join_next().is_some() {}
        }
        while sends.join_next().await.is_some() {}
        // (anything left behind a stop)
        let rest: Vec<_> = {
            let mut q = lock(&self.inner.queue);
            q.bytes = 0;
            q.items.drain(..).collect()
        };
        let bytes = rest.iter().map(|r| r.1 as u64).sum();
        let spans = rest.iter().map(|r| r.0.spans_len()).sum();
        self.abandon(spans, bytes);
    }

    /// Counts what was in hand as dropped at shutdown.
    fn abandon(&self, spans: u64, bytes: u64) {
        self.inner.count("dropped_shutdown", spans);
        self.inner.release(bytes);
    }

    /// Whether `spans` may be sent now. With the breaker open they go to the failover, if
    /// there is one, else wait (the queue fills under its policy) until the cooldown lets a
    /// probe through. False: they went to the failover, or shutdown stopped the wait (counted).
    async fn gate(&self, spans: &[TrackedSpan], size: usize) -> bool {
        loop {
            let wait = lock(&self.inner.breaker).admit(Instant::now());
            let Some(wait) = wait else { return true };
            let failover = self.inner.failover();
            if !failover.is_empty() && self.inner.breaker_open() {
                self.inner.fail_over_tracked(spans, &failover);
                self.inner.release(size as u64);
                return false;
            }
            tokio::select! {
                biased;
                () = self.stopped() => {
                    self.abandon(spans.len() as u64, size as u64);
                    return false;
                }
                () = tokio::time::sleep(wait) => {}
            }
        }
    }

    /// Sends a batch in the pieces the sink says fit its destination, each retried on its own.
    /// Requests with different passthrough headers are separate batches with their own outcome,
    /// retry and idempotency key.
    async fn send_batch(&self, tracked: Vec<TrackedSpan>, raw: Option<Bytes>, size: usize) {
        if let Some(raw) = raw {
            let headers = tracked
                .first()
                .map(|t| t.meta.passthrough.clone())
                .unwrap_or_default();
            let (spans, metas) = tracked.into_iter().map(|t| (t.span, t.meta)).unzip();
            let batch = Batch {
                spans: Arc::new(spans),
                key: uuid::Uuid::new_v4().to_string(),
                raw: Some(raw),
                headers,
            };
            self.deliver_batch(batch, metas, size).await;
            return;
        }
        type Headers = Arc<Vec<(String, String)>>;
        type HeaderGroup = (Headers, Vec<TrackedSpan>);
        type Piece = (Headers, Vec<Span>, Vec<Meta>);
        let mut groups: Vec<HeaderGroup> = vec![];
        if self.sink.uses_headers() {
            for t in tracked {
                let h = &t.meta.passthrough;
                match groups.iter_mut().find(|(gh, _)| gh == h) {
                    Some((_, group)) => group.push(t),
                    None => groups.push((h.clone(), vec![t])),
                }
            }
        } else {
            // (sinks that do not carry the exporter's headers keep one batch, in order)
            let headers = tracked
                .first()
                .map(|t| t.meta.passthrough.clone())
                .unwrap_or_default();
            groups.push((headers, tracked));
        }
        let mut all: Vec<Piece> = vec![];
        for (headers, group) in groups {
            let (spans, metas): (Vec<Span>, Vec<Meta>) =
                group.into_iter().map(|t| (t.span, t.meta)).unzip();
            let pieces = self.sink.pieces(spans);
            if pieces.len() > 1 {
                let extra = pieces.len() as u64 - 1;
                let labels = [("destination", self.inner.name.as_str())];
                self.inner
                    .metrics
                    .add("router_split_requests_total", &labels, extra);
            }
            let mut metas = metas.into_iter();
            for piece in pieces {
                let n = piece.len();
                let piece_metas: Vec<Meta> = metas.by_ref().take(n).collect();
                debug_assert_eq!(piece_metas.len(), n, "pieces partition the spans in order");
                all.push((headers.clone(), piece, piece_metas));
            }
        }
        let mut all = all.into_iter();
        while let Some((headers, piece, metas)) = all.next() {
            let size = piece_bytes(&piece, &metas);
            let batch = Batch {
                spans: Arc::new(piece),
                key: uuid::Uuid::new_v4().to_string(),
                raw: None,
                headers,
            };
            if !self.deliver_batch(batch, metas, size).await {
                for (_, rest, metas) in all {
                    self.abandon(rest.len() as u64, piece_bytes(&rest, &metas) as u64);
                }
                return;
            }
        }
    }

    fn failed(&self, why: String) {
        *lock(&self.inner.last_error) = Some(why);
    }

    /// Sends a piece until it is taken, refused or spent. False: shutdown stopped it (counted).
    async fn deliver_batch(&self, batch: Batch, metas: Vec<Meta>, size: usize) -> bool {
        let n = batch.spans.len() as u64;
        let i = &self.inner;
        let started = Instant::now();
        for attempt in 1.. {
            if attempt > 1 && i.breaker_open() {
                let failover = i.failover();
                if !failover.is_empty() {
                    i.fail_over(&batch.spans, &metas, &failover);
                    break;
                }
            }
            let t = Instant::now();
            let sent = tokio::select! {
                biased;
                () = self.stopped() => None,
                o = self.sink.send(batch.clone()) => Some(o),
            };
            let Some(out) = sent else {
                self.abandon(n, size as u64);
                return false;
            };
            i.metrics.send_seconds(&i.name, t.elapsed().as_secs_f64());
            i.metrics.request(&i.name, out.status);
            // (a 2xx, a 4xx or a 429 is an answer: the destination is up; a 3xx is none, redirects are off)
            match out.status {
                None | Some(..=199 | 300..=399 | 408 | 500..) => {
                    i.breaker_event(|b| b.failure(Instant::now()));
                }
                Some(_) => i.breaker_event(Breaker::success),
            }
            let next = retry_step(out, attempt, &self.retry, started.elapsed());
            match next {
                Step::Done => {
                    let rejected = out.rejected.min(n);
                    i.count("delivered", n - rejected);
                    if rejected > 0 {
                        // OTLP gives no IDs. Fail all required waits for this piece without replay.
                        i.count("rejected", rejected);
                        self.failed("OTLP partial rejection".into());
                        break;
                    }
                    i.last_success_ms.store(unix_ms(), Ordering::Relaxed);
                    // (what answers `ack: delivered`, and the ingest-to-send latency)
                    for meta in &metas {
                        meta.ack.as_ref().inspect(|a| a.delivered());
                        if let Some(t) = meta.received {
                            i.metrics.observe(
                                "router_ingest_to_send_seconds",
                                t.elapsed().as_secs_f64(),
                            );
                        }
                    }
                }
                Step::Drop(outcome) => {
                    self.failed(describe(out));
                    i.give_up(&batch.spans, &metas, outcome);
                }
                Step::Retry(wait) => {
                    self.failed(describe(out));
                    let slept = tokio::select! {
                        biased;
                        () = self.stopped() => false,
                        () = tokio::time::sleep(wait) => true,
                    };
                    if !slept {
                        self.abandon(n, size as u64);
                        return false;
                    }
                    continue;
                }
            }
            break;
        }
        i.release(size as u64);
        true
    }
}

/// How a failed send went, for the status: the status, or that nothing answered.
fn describe(out: SendOutcome) -> String {
    match out.status {
        Some(s) => format!("HTTP {s}"),
        None => "no answer (connection failed or timed out)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sink::{SendFuture, SendOutcome};
    use proptest::prelude::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tokio::sync::Semaphore;

    /// A sink that answers as a test says and records what it was sent.
    #[derive(Default)]
    struct Fake {
        answers: Mutex<Vec<SendOutcome>>,
        seen: Mutex<Vec<(usize, String)>>,
        hang: bool,
        /// The first byte of each sent span's id, in the order sent.
        ids: Mutex<Vec<u8>>,
        /// Answers after this long, to see sends overlap.
        delay: Duration,
        /// Sends now, and the most there were at once.
        live: AtomicU64,
        most: AtomicU64,
        /// Spans per piece (0: one piece).
        piece: usize,
        /// Whether this sink sends the batch's headers (splits passthrough groups).
        uses_headers: bool,
        /// The headers of each send, in order.
        headers: Mutex<Vec<Vec<(String, String)>>>,
        /// Answers 200 only once this has permits (a test opens it).
        gate: Option<Arc<Semaphore>>,
    }

    impl Sink for Fake {
        fn send(&self, b: Batch) -> SendFuture<'_> {
            self.seen
                .lock()
                .unwrap()
                .push((b.spans.len(), b.key.clone()));
            self.ids
                .lock()
                .unwrap()
                .extend(b.spans.iter().map(|s| s.span_id[0]));
            self.headers.lock().unwrap().push(b.headers.to_vec());
            let a = (self.answers.lock().unwrap().pop()).unwrap_or(SendOutcome::status(200));
            let hang = self.hang;
            Box::pin(async move {
                let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                if hang {
                    std::future::pending::<()>().await;
                }
                if let Some(g) = &self.gate {
                    g.acquire().await.unwrap().forget();
                }
                tokio::time::sleep(self.delay).await;
                self.live.fetch_sub(1, Ordering::SeqCst);
                a
            })
        }

        fn uses_headers(&self) -> bool {
            self.uses_headers
        }

        fn pieces(&self, spans: Vec<Span>) -> Vec<Vec<Span>> {
            match self.piece {
                0 => vec![spans],
                n => spans.chunks(n).map(<[Span]>::to_vec).collect(),
            }
        }
    }

    fn cfg(j: serde_json::Value) -> DestinationConfig {
        let mut base = serde_json::json!({"url": "http://x", "allow_private": true,
            "batch": {"linger": "10ms"}, "retry": {"max_backoff": "20ms", "max_attempts": 3}});
        base.as_object_mut()
            .unwrap()
            .extend(j.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    fn span(n: u8) -> Span {
        Span {
            trace_id: [n; 16],
            span_id: [n; 8],
            name: "s".into(),
            ..Span::default()
        }
    }

    async fn until(m: &Metrics, outcome: &str, n: u64) {
        for _ in 0..500 {
            let c = m.render();
            if c.contains(&format!("outcome=\"{outcome}\"}} {n}")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {n} of {outcome}:\n{}", m.render());
    }

    fn start(fake: Arc<Fake>, c: serde_json::Value) -> (Delivery, Arc<Metrics>) {
        let m = Arc::new(Metrics::default());
        (
            Delivery::spawn("d", fake, &cfg(c), m.clone(), Arc::default()),
            m,
        )
    }

    /// Why: a send holds at most `max_spans`; the rest go in the next, and each span is counted once.
    #[tokio::test]
    async fn spans_are_batched_by_count_and_counted_delivered() {
        let fake = Arc::new(Fake::default());
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"batch": {"max_spans": 2, "linger": "30ms"}}),
        );
        for i in 0..5 {
            assert!(d.enqueue(span(i)));
        }
        until(&m, "delivered", 5).await;
        let sizes: Vec<usize> = fake.seen.lock().unwrap().iter().map(|s| s.0).collect();
        assert_eq!(sizes.iter().sum::<usize>(), 5);
        assert!(sizes.iter().all(|n| *n <= 2), "{sizes:?}");
        assert_eq!(d.queued_bytes(), 0, "what was sent is not queued");
        assert!(
            m.render()
                .contains("router_requests_total{destination=\"d\",code=\"2xx\"}")
        );
    }

    /// Why: a destination's 503 is its own trouble, retried with the same batch under the same
    /// key, and the spans are delivered once it takes them.
    #[tokio::test]
    async fn a_failing_destination_is_retried_with_the_same_key() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![
            SendOutcome::status(200),
            SendOutcome::status(503),
            SendOutcome::none(),
        ];
        let (d, m) = start(fake.clone(), serde_json::json!({}));
        d.enqueue(span(1));
        until(&m, "delivered", 1).await;
        let seen = fake.seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(seen.iter().all(|s| s.1 == seen[0].1));
        let t = m.render();
        assert!(
            t.contains("code=\"none\"} 1") && t.contains("code=\"5xx\"} 1"),
            "{t}"
        );
    }

    /// Why: a 4xx is the data's fault: no retry, counted `dropped_4xx`; a destination that
    /// never answers 2xx costs the spans after `max_attempts`, counted `dropped_retries`.
    #[tokio::test]
    async fn refused_and_spent_batches_are_dropped_and_counted() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(400)];
        let (d, m) = start(fake.clone(), serde_json::json!({}));
        d.enqueue(span(1));
        until(&m, "dropped_4xx", 1).await;
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(500); 3];
        d.enqueue(span(2));
        until(&m, "dropped_retries", 1).await;
        assert_eq!(fake.seen.lock().unwrap().len(), 4);
    }

    /// Why: a destination can claim more rejections than the batch held; the claim is cut to the
    /// batch, so `rejected` never counts spans that were not sent and `delivered` never goes
    /// below zero.
    #[tokio::test]
    async fn a_rejection_claim_is_cut_to_the_batch() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![SendOutcome {
            status: Some(200),
            retry_after: None,
            rejected: 99,
        }];
        let (d, m) = start(
            fake,
            serde_json::json!({"batch": {"max_spans": 2, "linger": "200ms"}}),
        );
        d.enqueue(span(1));
        d.enqueue(span(2));
        until(&m, "rejected", 2).await;
        assert_eq!(m.total("router_spans_total", ("outcome", "delivered")), 0);
    }

    /// Why: a destination that never answers fills only its own queue; past the cap spans are
    /// dropped and counted, and `enqueue` never waits.
    #[tokio::test]
    async fn a_stuck_destination_overflows_its_own_queue_and_counts_it() {
        let fake = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let one = span_bytes(&span(1)) as u64;
        let (d, m) = start(
            fake,
            serde_json::json!({"queue": {"max_bytes": one * 3, "overflow": "drop_newest"}, "batch": {"max_spans": 1}}),
        );
        let queued = (0..10).filter(|i| d.enqueue(span(*i))).count();
        assert_eq!(queued, 3);
        until(&m, "dropped_overflow", 7).await;
        assert_eq!(d.queued_bytes(), one * 3);
        assert!(m.render().contains(&format!(
            "router_queue_bytes{{destination=\"d\"}} {}",
            one * 3
        )));
    }

    /// Why: SIGTERM flushes what is queued within `drain`, and what is left is counted, never lost silently.
    #[tokio::test]
    async fn shutdown_flushes_then_counts_what_is_left() {
        let fake = Arc::new(Fake::default());
        let (d, m) = start(fake, serde_json::json!({"batch": {"linger": "10s"}}));
        for i in 0..3 {
            d.enqueue(span(i));
        }
        d.shutdown(Duration::from_secs(5)).await;
        let t = m.render();
        assert!(
            t.contains("outcome=\"delivered\"} 3"),
            "flushed at close, not after the linger: {t}"
        );
        assert!(!d.enqueue(span(9)), "closed");
        assert!(m.render().contains("outcome=\"dropped_shutdown\"} 1"));

        let hung = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let (d, m) = start(hung, serde_json::json!({"batch": {"max_spans": 1}}));
        for i in 0..4 {
            d.enqueue(span(i));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        d.shutdown(Duration::from_millis(50)).await;
        assert!(
            m.render().contains("outcome=\"dropped_shutdown\"} 4"),
            "{}",
            m.render()
        );
        assert_eq!(d.queued_bytes(), 0);
    }

    fn start_two(
        a: Arc<Fake>,
        b: Arc<Fake>,
        ca: serde_json::Value,
    ) -> (Delivery, Delivery, Arc<Metrics>) {
        let m = Arc::new(Metrics::default());
        let global = Arc::<AtomicU64>::default();
        let da = Delivery::spawn("a", a, &cfg(ca), m.clone(), global.clone());
        let db = Delivery::spawn("b", b, &cfg(serde_json::json!({})), m.clone(), global);
        let all = BTreeMap::from([("a".to_string(), da), ("b".to_string(), db)]);
        for d in all.values() {
            d.link(&all);
        }
        let mut all = all.into_iter();
        (all.next().unwrap().1, all.next().unwrap().1, m)
    }

    async fn until_total(m: &Metrics, dest: &str, outcome: &str, n: u64) {
        let want = format!("destination=\"{dest}\",outcome=\"{outcome}\"}} {n}");
        for _ in 0..500 {
            if m.render().contains(&want) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {want}:\n{}", m.render());
    }

    /// Why: `drop_oldest` keeps the newest data: a full queue makes room by dropping its oldest
    /// spans, each counted, and what was in flight is not touched.
    #[tokio::test]
    async fn drop_oldest_keeps_the_newest_spans() {
        let gate = Arc::new(Semaphore::new(0));
        let fake = Arc::new(Fake {
            gate: Some(gate.clone()),
            ..Fake::default()
        });
        let one = span_bytes(&span(1)) as u64;
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "queue": {"max_bytes": one * 3}, "batch": {"max_spans": 1}}),
        );
        d.enqueue(span(0));
        tokio::time::sleep(Duration::from_millis(50)).await; // (span 0 is in flight, held by the gate)
        for i in 1..10 {
            assert!(d.enqueue(span(i)), "drop_oldest takes the newest");
        }
        until_total(&m, "d", "dropped_overflow", 7).await;
        assert!(d.queued_bytes() <= one * 3);
        gate.add_permits(100);
        until(&m, "delivered", 3).await;
        assert_eq!(
            *fake.ids.lock().unwrap(),
            [0, 8, 9],
            "the oldest of the rest were dropped"
        );
        assert_eq!(d.status().dropped, 7);
    }

    /// Why: a span that cannot fit even in an empty queue is dropped alone; `drop_oldest` does not
    /// throw away every queued span to make room that is never enough.
    #[tokio::test]
    async fn an_oversize_span_does_not_evict_the_queue() {
        let gate = Arc::new(Semaphore::new(0));
        let fake = Arc::new(Fake {
            gate: Some(gate.clone()),
            ..Fake::default()
        });
        let one = span_bytes(&span(1)) as u64;
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "queue": {"max_bytes": one * 3}, "batch": {"max_spans": 1}}),
        );
        d.enqueue(span(0));
        tokio::time::sleep(Duration::from_millis(50)).await; // (span 0 is in flight, held by the gate)
        assert!(d.enqueue(span(1)) && d.enqueue(span(2)));
        let mut huge = span(9);
        huge.name = "x".repeat(one as usize * 4);
        assert!(!d.enqueue(huge), "it can never fit");
        gate.add_permits(100);
        until(&m, "delivered", 3).await;
        assert_eq!(*fake.ids.lock().unwrap(), [0, 1, 2], "the queue is kept");
        assert_eq!(d.status().dropped, 1, "only the oversize span");
    }

    /// Why: `drop_newest` drops the new span only: what is queued is still sent once the destination answers
    /// (it once discarded a queued span for each one refused).
    #[tokio::test]
    async fn drop_newest_loses_only_the_new_span() {
        let gate = Arc::new(Semaphore::new(0));
        let fake = Arc::new(Fake {
            gate: Some(gate.clone()),
            ..Fake::default()
        });
        let one = span_bytes(&span(1)) as u64;
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "queue": {"max_bytes": one * 3, "overflow": "drop_newest"}, "batch": {"max_spans": 1}}),
        );
        d.enqueue(span(0));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let queued = (1..10).filter(|i| d.enqueue(span(*i))).count();
        assert_eq!(queued, 2);
        gate.add_permits(100);
        until(&m, "delivered", 3).await;
        assert_eq!(*fake.ids.lock().unwrap(), [0, 1, 2]);
        assert_eq!(d.queued_bytes(), 0);
    }

    /// Why: `block` is for exporters that must not lose spans: ingest is told to wait (429) while
    /// the queue is nearly full, and the queue is never cut.
    #[tokio::test]
    async fn block_reports_a_nearly_full_queue_to_ingest() {
        let fake = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let one = span_bytes(&span(1)) as u64;
        let (d, _m) = start(
            fake,
            serde_json::json!({"max_in_flight": 1, "queue": {"max_bytes": one * 10, "overflow": "block"}, "batch": {"max_spans": 1}}),
        );
        assert!(!d.blocks_ingest());
        let items = (0..11).map(|i| Item::Span(span(i).into())).collect();
        assert_eq!(
            Delivery::admit(BTreeMap::from([("d", (&d, items))])),
            Admit::TooLarge(vec![("d".into(), 11)]),
            "more than a whole empty queue can never be taken"
        );
        assert_eq!(d.queued_bytes(), 0);
        for i in 0..9 {
            d.enqueue(span(i));
        }
        assert!(d.blocks_ingest());
        let (d2, _) = start(
            Arc::new(Fake {
                hang: true,
                ..Fake::default()
            }),
            serde_json::json!({"queue": {"max_bytes": one * 10, "overflow": "drop_newest"}}),
        );
        for i in 0..9 {
            d2.enqueue(span(i));
        }
        assert!(!d2.blocks_ingest(), "only `block` pushes back");
    }

    /// Why: `max_in_flight` bounds a destination's concurrent sends, and uses them.
    #[tokio::test]
    async fn sends_overlap_up_to_max_in_flight() {
        let fake = Arc::new(Fake {
            delay: Duration::from_millis(80),
            ..Fake::default()
        });
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 3, "batch": {"max_spans": 1}}),
        );
        for i in 0..9 {
            d.enqueue(span(i));
        }
        until(&m, "delivered", 9).await;
        assert_eq!(fake.most.load(Ordering::SeqCst), 3);
    }

    /// Why: `max_elapsed` bounds how long a batch is retried, whatever `max_attempts` says.
    #[tokio::test]
    async fn retries_stop_at_max_elapsed() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(503); 1000];
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"retry": {"max_attempts": 1000, "max_backoff": "20ms", "max_elapsed": "150ms"}}),
        );
        d.enqueue(span(1));
        until(&m, "dropped_retries", 1).await;
        assert!(fake.seen.lock().unwrap().len() < 100);
        assert_eq!(d.status().last_error.as_deref(), Some("HTTP 503"));
    }

    /// Why: a dead destination must stop costing sends: the breaker opens after N failures in a row
    /// (gauge 1), holds the queue, lets one probe through after the cooldown (2), and closes (0) when
    /// the probe is answered.
    #[tokio::test]
    async fn the_breaker_opens_probes_and_closes() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(500); 2];
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "retry": {"max_attempts": 1}, "batch": {"max_spans": 1},
                "breaker": {"failures": 2, "cooldown": "300ms"}}),
        );
        d.enqueue(span(1));
        d.enqueue(span(2));
        until(&m, "dropped_retries", 2).await;
        assert!(
            m.render()
                .contains("router_breaker_state{destination=\"d\"} 1"),
            "{}",
            m.render()
        );
        assert_eq!(d.status().breaker, "open");
        d.enqueue(span(3));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            fake.seen.lock().unwrap().len(),
            2,
            "nothing is sent while it is open"
        );
        until(&m, "delivered", 1).await;
        assert!(
            m.render()
                .contains("router_breaker_state{destination=\"d\"} 0")
        );
        assert_eq!(d.status().breaker, "closed");
        assert_eq!(*fake.ids.lock().unwrap(), [1, 2, 3]);
    }

    /// Why: redirects are off, so a 3xx is no answer from the destination's API: only a 2xx (or a
    /// refusal that shows it is up) closes the breaker; a destination that only redirects is down.
    #[tokio::test]
    async fn a_redirect_counts_as_a_failure_for_the_breaker() {
        let fake = Arc::new(Fake::default());
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(302); 2];
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "retry": {"max_attempts": 1}, "batch": {"max_spans": 1},
                "breaker": {"failures": 2, "cooldown": "5s"}}),
        );
        d.enqueue(span(1));
        d.enqueue(span(2));
        until(&m, "dropped_retries", 2).await;
        assert_eq!(d.status().breaker, "open");
    }

    /// Why: with `failover` the batches of a dead destination go to another while its breaker is
    /// open, each span counted once at each.
    #[tokio::test]
    async fn an_open_breaker_fails_over() {
        let dead = Arc::new(Fake::default());
        *dead.answers.lock().unwrap() = vec![SendOutcome::status(503); 1000];
        let backup = Arc::new(Fake::default());
        let (a, _b, m) = start_two(
            dead.clone(),
            backup.clone(),
            serde_json::json!({"failover": ["b"], "max_in_flight": 1, "retry": {"max_attempts": 1}, "batch": {"max_spans": 1},
                "breaker": {"failures": 1, "cooldown": "10s"}}),
        );
        a.enqueue(span(1));
        until_total(&m, "a", "dropped_retries", 1).await;
        for i in 2..5 {
            a.enqueue(span(i));
        }
        until_total(&m, "a", "failed_over", 3).await;
        until_total(&m, "b", "delivered", 3).await;
        assert_eq!(*backup.ids.lock().unwrap(), [2, 3, 4]);
        assert_eq!(dead.seen.lock().unwrap().len(), 1);
    }

    /// Why: a copy that keeps the span it was made from holds both, so the queue's memory limit
    /// must count both, and give both back once the copy is sent, dropped or handed on.
    #[tokio::test]
    async fn a_copy_that_keeps_its_original_weighs_both_until_it_is_gone() {
        let (dead, backup) = (Arc::new(Fake::default()), Arc::new(Fake::default()));
        *dead.answers.lock().unwrap() = vec![SendOutcome::status(400)];
        let (a, b, m) = start_two(dead, backup, serde_json::json!({"dead_letter": "b"}));
        let copy = || {
            let mut copy = TrackedSpan::new(span(1));
            copy.meta.before = Some(Arc::new(crate::meta::Before {
                span: span(1),
                plan: Plan::default(),
                map: Default::default(),
            }));
            copy
        };
        a.enqueue(copy());
        assert_eq!(a.queued_bytes(), 2 * span_bytes(&span(1)) as u64);
        until_total(&m, "b", "delivered", 1).await;
        a.enqueue(copy());
        until_total(&m, "a", "delivered", 1).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!((a.queued_bytes(), b.queued_bytes()), (0, 0));
    }

    /// Why: `ack: delivered` follows the required destination: when a failover takes the span and
    /// delivers it, the request is answered 200, not 503 (the original token is resolved, the copy's
    /// outcome decides).
    #[tokio::test]
    async fn a_successful_failover_counts_as_delivered_for_the_ack() {
        let dead = Arc::new(Fake::default());
        *dead.answers.lock().unwrap() = vec![SendOutcome::status(503); 1000];
        let backup = Arc::new(Fake::default());
        let (a, _b, m) = start_two(
            dead,
            backup.clone(),
            serde_json::json!({"failover": ["b"], "max_in_flight": 1, "retry": {"max_attempts": 1}, "batch": {"max_spans": 1},
                "breaker": {"failures": 1, "cooldown": "10s"}}),
        );
        a.enqueue(span(1));
        until_total(&m, "a", "dropped_retries", 1).await;
        let tracker = Arc::new(crate::meta::Tracker::default());
        a.enqueue(TrackedSpan {
            span: span(2),
            meta: Meta {
                ack: Some(tracker.token()),
                ..Meta::default()
            },
        });
        until_total(&m, "b", "delivered", 1).await;
        assert!(tracker.wait(Duration::from_secs(2)).await);
    }

    /// Why: a dead letter is a copy for the operator, not a delivery: it carries no ack token, and
    /// the request whose span the required destination dropped is answered 503 at once.
    #[tokio::test]
    async fn a_dead_letter_copy_has_no_ack_and_the_original_fails() {
        let refusing = Arc::new(Fake::default());
        *refusing.answers.lock().unwrap() = vec![SendOutcome::status(400)];
        // (the dead letter holds the copy: a token minted for it would stay pending)
        let dead_letter = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let (a, _b, m) = start_two(
            refusing,
            dead_letter,
            serde_json::json!({"dead_letter": "b"}),
        );
        let tracker = Arc::new(crate::meta::Tracker::default());
        a.enqueue(TrackedSpan {
            span: span(7),
            meta: Meta {
                ack: Some(tracker.token()),
                ..Meta::default()
            },
        });
        until_total(&m, "a", "dead_lettered", 1).await;
        for _ in 0..100 {
            if tracker.pending() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            tracker.pending(),
            0,
            "the dead-letter copy carries no ack token"
        );
        assert!(!tracker.wait(Duration::from_secs(2)).await);
    }

    /// Why: a batch that is dropped (a 4xx) goes to the dead letter instead, counted `dead_lettered`
    /// here and delivered there.
    #[tokio::test]
    async fn a_dropped_batch_goes_to_the_dead_letter() {
        let refusing = Arc::new(Fake::default());
        *refusing.answers.lock().unwrap() = vec![SendOutcome::status(400)];
        let dead_letter = Arc::new(Fake::default());
        let (a, _b, m) = start_two(
            refusing,
            dead_letter.clone(),
            serde_json::json!({"dead_letter": "b"}),
        );
        a.enqueue(span(7));
        until_total(&m, "a", "dead_lettered", 1).await;
        until_total(&m, "b", "delivered", 1).await;
        assert_eq!(*dead_letter.ids.lock().unwrap(), [7]);
        assert!(!m.render().contains("outcome=\"dropped_4xx\""));
    }

    /// Why: a batch the sink splits is sent in pieces, each retried and counted on its own.
    #[tokio::test]
    async fn a_batch_is_sent_in_the_pieces_the_sink_says() {
        let fake = Arc::new(Fake {
            piece: 2,
            ..Fake::default()
        });
        // (answers pop from the end: the second piece's first send fails, then is retried)
        *fake.answers.lock().unwrap() = vec![
            SendOutcome::status(200),
            SendOutcome::status(503),
            SendOutcome::status(200),
        ];
        let (d, m) = start(fake.clone(), serde_json::json!({"batch": {"max_spans": 5}}));
        for i in 0..5 {
            d.enqueue(span(i));
        }
        until(&m, "delivered", 5).await;
        let sizes: Vec<usize> = fake.seen.lock().unwrap().iter().map(|s| s.0).collect();
        assert_eq!(sizes, [2, 2, 2, 1], "three pieces, one sent twice");
        assert!(
            m.render()
                .contains("router_split_requests_total{destination=\"d\"} 2")
        );
        assert_eq!(d.queued_bytes(), 0);
    }

    /// Why: requests with different passthrough headers are separate batches with their own
    /// headers and idempotency keys, grouped in first-seen order.
    #[tokio::test]
    async fn passthrough_groups_are_separate_batches_with_their_headers() {
        let fake = Arc::new(Fake {
            uses_headers: true,
            ..Fake::default()
        });
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"batch": {"max_spans": 100, "linger": "100ms"}}),
        );
        let with = |n: u8, auth: &str| TrackedSpan {
            span: span(n),
            meta: Meta {
                passthrough: Arc::new(vec![("authorization".into(), auth.into())]),
                ..Meta::default()
            },
        };
        for (n, auth) in [(1, "one"), (2, "two"), (3, "one")] {
            assert!(d.enqueue(with(n, auth)));
        }
        until(&m, "delivered", 3).await;
        let headers = fake.headers.lock().unwrap().clone();
        assert_eq!(
            headers,
            [
                vec![("authorization".to_string(), "one".to_string())],
                vec![("authorization".to_string(), "two".to_string())],
            ]
        );
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].0, 2);
        assert_eq!(seen[1].0, 1);
        assert_ne!(seen[0].1, seen[1].1, "each group has its own key");
        assert_eq!(*fake.ids.lock().unwrap(), [1, 3, 2]);
    }

    /// Why: a sink that does not carry the request's headers keeps one batch, in order.
    #[tokio::test]
    async fn a_sink_without_headers_keeps_one_batch_in_order() {
        let fake = Arc::new(Fake::default());
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"batch": {"max_spans": 100, "linger": "100ms"}}),
        );
        let with = |n: u8, auth: &str| TrackedSpan {
            span: span(n),
            meta: Meta {
                passthrough: Arc::new(vec![("authorization".into(), auth.into())]),
                ..Meta::default()
            },
        };
        for (n, auth) in [(1, "one"), (2, "two"), (3, "one")] {
            assert!(d.enqueue(with(n, auth)));
        }
        until(&m, "delivered", 3).await;
        assert_eq!(fake.seen.lock().unwrap().len(), 1);
        assert_eq!(*fake.ids.lock().unwrap(), [1, 2, 3]);
    }

    /// Why: when a sink splits a batch into pieces, each piece keeps each span's own metadata:
    /// a refused piece fails exactly those spans' acks, and later pieces still deliver theirs.
    #[tokio::test]
    async fn split_pieces_keep_each_spans_metadata_for_acks() {
        let fake = Arc::new(Fake {
            piece: 2,
            ..Fake::default()
        });
        // (answers pop from the end: the first piece is taken, the second refused, the third taken)
        *fake.answers.lock().unwrap() = vec![SendOutcome::status(400), SendOutcome::status(200)];
        let (d, m) = start(
            fake,
            serde_json::json!({"retry": {"max_attempts": 1}, "batch": {"max_spans": 10}}),
        );
        let trackers: Vec<_> = (0..5)
            .map(|_| Arc::new(crate::meta::Tracker::default()))
            .collect();
        for (n, t) in (0..5u8).zip(&trackers) {
            d.enqueue(TrackedSpan {
                span: span(n),
                meta: Meta {
                    ack: Some(t.token()),
                    ..Meta::default()
                },
            });
        }
        until(&m, "delivered", 3).await;
        until(&m, "dropped_4xx", 2).await;
        for (i, t) in trackers.iter().enumerate() {
            let ok = t.wait(Duration::from_millis(10)).await;
            assert_eq!(ok, i < 2 || i == 4, "span {i}");
        }
    }

    /// Why: a raw request holds several spans; shutdown counts every span left behind, not
    /// queue items, and an identity request delivered marks every span's ack token.
    #[tokio::test]
    async fn a_raw_request_counts_all_its_spans_on_delivery_and_shutdown() {
        let fake = Arc::new(Fake::default());
        let (d, m) = start(
            fake.clone(),
            serde_json::json!({"max_in_flight": 1, "batch": {"max_spans": 1}}),
        );
        let tracker = Arc::new(crate::meta::Tracker::default());
        let spans: Vec<TrackedSpan> = (1..=3)
            .map(|n| TrackedSpan {
                span: span(n),
                meta: Meta {
                    ack: Some(tracker.token()),
                    ..Meta::default()
                },
            })
            .collect();
        assert!(d.enqueue_raw(spans, bytes::Bytes::from_static(b"{\"resourceSpans\":[]}")));
        until(&m, "delivered", 3).await;
        assert!(tracker.wait(Duration::from_secs(2)).await);

        let hanging = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let (d, m) = start(
            hanging,
            serde_json::json!({"max_in_flight": 1, "batch": {"max_spans": 1}}),
        );
        for n in [1u8, 2, 3] {
            let spans: Vec<TrackedSpan> = [span(n), span(n), span(n)]
                .into_iter()
                .map(TrackedSpan::from)
                .collect();
            assert!(d.enqueue_raw(spans, bytes::Bytes::from_static(b"{}")));
        }
        d.shutdown(Duration::from_millis(10)).await;
        assert!(
            m.render()
                .contains("router_spans_total{destination=\"d\",outcome=\"dropped_shutdown\"} 9"),
            "{}",
            m.render()
        );
    }

    /// Why: an operator sees a send's latency and the destination's state.
    #[tokio::test]
    async fn status_and_the_send_histogram_report_a_delivery() {
        let fake = Arc::new(Fake::default());
        let (d, m) = start(fake, serde_json::json!({}));
        assert_eq!(d.status().last_success_unix_ms, None);
        d.enqueue(span(1));
        until(&m, "delivered", 1).await;
        let s = d.status();
        assert_eq!(
            (s.sent, s.dropped, s.breaker, s.queue_bytes),
            (1, 0, "closed", 0)
        );
        assert!(s.last_success_unix_ms.unwrap() > 1_600_000_000_000);
        assert!(
            m.render()
                .contains("router_send_seconds_count{destination=\"d\"} 1")
        );
    }

    /// Why: a raw request rejected by a full queue or a closed one counts all its spans, not one item.
    #[tokio::test]
    async fn a_rejected_or_closed_raw_request_counts_all_its_spans() {
        let hanging = Arc::new(Fake {
            hang: true,
            ..Fake::default()
        });
        let (d, m) = start(
            hanging,
            serde_json::json!({"queue": {"max_bytes": 1, "overflow": "drop_newest"}, "batch": {"max_spans": 1}}),
        );
        assert!(!d.enqueue_raw(
            vec![span(1).into(), span(2).into(), span(3).into()],
            bytes::Bytes::from_static(b"x")
        ));
        until(&m, "dropped_overflow", 3).await;
        lock(&d.inner.queue).closed = true;
        assert!(!d.enqueue_raw(
            vec![span(4).into(), span(5).into(), span(6).into()],
            bytes::Bytes::from_static(b"y")
        ));
        // (the close is only seen by the worker's own take when it checks; enqueue itself counts)
        assert!(
            m.render()
                .contains("router_spans_total{destination=\"d\",outcome=\"dropped_shutdown\"} 3"),
            "{}",
            m.render()
        );
        d.shutdown(Duration::from_millis(10)).await;
    }

    /// Why: a destination's `Retry-After` is honoured (held to `max_backoff`), never shortened.
    /// Why: a span's scope and trace state are held and sent with it, so the queue's byte cap
    /// counts them.
    #[test]
    fn a_spans_weight_counts_its_scope_and_trace_state() {
        let base = span_bytes(&span(1));
        let mut sp = span(1);
        sp.trace_state = "t".repeat(10);
        sp.scope.name = "n".repeat(20);
        sp.scope.version = "v".repeat(30);
        sp.scope.attributes = vec![("k".into(), Value::Str("x".repeat(40)))];
        assert_eq!(span_bytes(&sp), base + 10 + 20 + 30 + (24 + 1 + 16 + 40));
    }

    #[test]
    fn elapsed_budget_allows_only_a_retry_that_fits() {
        let retry = RetryConfig {
            max_elapsed: Some(crate::config::Dur(Duration::from_secs(2))),
            ..RetryConfig::default()
        };
        let out = SendOutcome {
            retry_after: Some(Duration::from_secs(1)),
            ..SendOutcome::status(503)
        };
        assert_eq!(
            retry_step(out, 1, &retry, Duration::from_millis(900)),
            Step::Retry(Duration::from_secs(1))
        );
        assert_eq!(
            retry_step(out, 1, &retry, Duration::from_millis(1100)),
            Step::Drop("dropped_retries")
        );
    }

    #[test]
    fn retry_after_is_honoured_up_to_the_cap() {
        let retry = RetryConfig {
            max_attempts: 5,
            max_backoff: crate::config::Dur(Duration::from_secs(10)),
            ..RetryConfig::default()
        };
        let out = |s: u16, a: Option<u64>| SendOutcome {
            status: Some(s),
            retry_after: a.map(Duration::from_secs),
            rejected: 0,
        };
        assert_eq!(
            step(out(429, Some(7)), 1, &retry, 0.0),
            Step::Retry(Duration::from_secs(7))
        );
        assert_eq!(
            step(out(503, Some(99)), 1, &retry, 0.0),
            Step::Retry(Duration::from_secs(10))
        );
        assert_eq!(
            step(out(503, Some(0)), 1, &retry, 0.0),
            Step::Retry(backoff(1, Duration::from_secs(10), 0.0))
        );
        assert_eq!(step(out(200, Some(9)), 1, &retry, 0.0), Step::Done);
    }

    proptest! {
        /// Why: a batch is done only once taken, dropped once refused for its data (a 4xx but 408
        /// and 429) or once `max_attempts` sends failed, and sent again otherwise, never more than
        /// `max_attempts` times, after a wait (full jitter) of at most a ceiling that grows to `max_backoff`.
        #[test]
        fn a_batch_is_taken_refused_or_spent_and_else_sent_again(
            answers in proptest::collection::vec(proptest::option::of(100u16..600), 1..12),
            max_attempts in 1u32..6,
            max_backoff_ms in 1u64..5000,
            jitter in 0.0f64..1.0,
        ) {
            let retry = RetryConfig { max_attempts, max_backoff: crate::config::Dur(Duration::from_millis(max_backoff_ms)), ..RetryConfig::default() };
            let mut sends = 0;
            let mut last_wait = Duration::ZERO;
            for (i, &a) in answers.iter().enumerate() {
                let attempt = i as u32 + 1;
                sends += 1;
                let taken = matches!(a, Some(200..=299));
                let refused = matches!(a, Some(400..=499)) && a != Some(408) && a != Some(429);
                let out = SendOutcome { status: a, retry_after: None,rejected:0 };
                match step(out, attempt, &retry, jitter) {
                    Step::Done => {
                        prop_assert!(taken);
                        break;
                    }
                    Step::Drop(outcome) => {
                        prop_assert!(!taken && (refused || attempt == max_attempts));
                        prop_assert_eq!(outcome, if refused { "dropped_4xx" } else { "dropped_retries" });
                        break;
                    }
                    Step::Retry(wait) => {
                        prop_assert!(!taken && !refused && attempt < max_attempts);
                        prop_assert!(wait <= Duration::from_millis(max_backoff_ms));
                        // (full jitter: anywhere up to the ceiling, which only grows)
                        let ceiling = backoff(attempt, Duration::from_millis(max_backoff_ms), 1.0);
                        prop_assert!(wait <= ceiling && ceiling >= last_wait);
                        last_wait = ceiling;
                    }
                }
            }
            prop_assert!(sends <= max_attempts);
        }
    }
}
