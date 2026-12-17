//! Which spans a route keeps. Head sampling is decided from the span alone (a hash of the
//! trace id, or of the conversation), so every replica agrees and a trace is kept whole.
//! Reservoir, adaptive and budget keep a little state in memory, per replica, per route: they
//! are limits, not an exact quota across replicas.
use anyhow::{Result, ensure};
use otlp::Span;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use std::time::Duration;

use crate::config::Dur;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The trace id's random part against the rate.
    #[default]
    Rate,
    /// A hash of the conversation id (else the trace id): a whole session is kept or dropped.
    PerSession,
    /// The first N traces of each window.
    Reservoir,
    /// A rate that follows a target of spans per second.
    Adaptive,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct SampleConfig {
    #[serde(default)]
    pub mode: Mode,
    /// The share kept, 0 to 1 (`rate` and `per_session`).
    #[serde(default = "one")]
    pub rate: f64,
    /// Mixes the hash, so routes with different salts are independent; routes with the same salt
    /// and complementary `offset`s are disjoint (an A/B split).
    #[serde(default)]
    pub salt: String,
    /// Where the kept range starts in the hash's 0 to 1 (with `rate: 0.5`, `offset: 0.5` is the
    /// other half).
    #[serde(default)]
    pub offset: f64,
    /// Reservoir: traces kept per window.
    #[serde(default)]
    pub traces: Option<u32>,
    /// Adaptive: the spans per second to aim for.
    #[serde(default)]
    pub target_spans_per_sec: Option<f64>,
    /// Reservoir (default 1h) and adaptive (default 10s): how often the count starts again.
    #[serde(default)]
    pub window: Option<Dur>,
}

fn one() -> f64 {
    1.0
}

impl SampleConfig {
    pub fn check(&self) -> Result<()> {
        ensure!((0.0..=1.0).contains(&self.rate), "sample.rate: from 0 to 1");
        ensure!(
            (0.0..1.0).contains(&self.offset),
            "sample.offset: from 0 to under 1"
        );
        ensure!(
            self.window.is_none_or(|w| w.0 >= Duration::from_secs(1)),
            "sample.window: at least 1s"
        );
        match self.mode {
            Mode::Reservoir => ensure!(
                self.traces.is_some_and(|n| (1..=1_000_000).contains(&n)),
                "sample.traces: 1 to 1000000 (mode reservoir)"
            ),
            Mode::Adaptive => ensure!(
                self.target_spans_per_sec
                    .is_some_and(|t| t > 0.0 && t.is_finite()),
                "sample.target_spans_per_sec: above 0 (mode adaptive)"
            ),
            _ => {}
        }
        Ok(())
    }
}

/// The position of `key` in 0..2^64: the low 8 bytes of a trace id as they are (W3C's random
/// part), else the first 8 bytes of a SHA-256 of the salt and key.
fn position(key: &[u8], salt: &str, raw: bool) -> u64 {
    if raw && salt.is_empty() {
        return u64::from_be_bytes(key[key.len() - 8..].try_into().expect("8 bytes"));
    }
    let h = Sha256::new()
        .chain_update(salt)
        .chain_update([0])
        .chain_update(key)
        .finalize();
    u64::from_be_bytes(h[..8].try_into().expect("8 bytes"))
}

fn within(pos: u64, rate: f64, offset: f64) -> bool {
    let shifted = pos.wrapping_add((offset * 2f64.powi(64)) as u64);
    rate >= 1.0 || (shifted as f64) < rate * 2f64.powi(64)
}

/// Whether a trace is kept at `rate` (see `rules::kept`).
pub fn keep_trace(trace: &[u8; 16], rate: f64, salt: &str, offset: f64) -> bool {
    within(position(trace, salt, true), rate, offset)
}

/// A route's sampler.
#[derive(Debug)]
pub enum Sampler {
    Rate {
        rate: f64,
        salt: String,
        offset: f64,
    },
    PerSession {
        rate: f64,
        salt: String,
        offset: f64,
    },
    Reservoir(Mutex<Reservoir>),
    Adaptive(Mutex<Adaptive>),
}

/// How long a stateful sampler's first decision for a trace id sticks, so spans of one trace
/// arriving on either side of a window boundary are kept or dropped together.
const TRACE_DECISION_TTL_MS: u64 = 300_000;
/// Decisions remembered per sampler before expired ones are pruned (bounds memory).
const TRACE_DECISIONS_MAX: usize = 65_536;

#[derive(Debug)]
pub struct Reservoir {
    per_window: usize,
    window_ms: u64,
    start: u64,
    kept: HashSet<[u8; 16]>,
    decisions: Decisions,
}

#[derive(Debug)]
pub struct Adaptive {
    target: f64,
    window_ms: u64,
    start: u64,
    seen: u64,
    rate: f64,
    decisions: Decisions,
}

/// Sticky per-trace decisions: a hard-capped map, pruned of expired entries at most once a second.
/// At the cap, new traces are not remembered until a prune frees room; their spans fall back to the
/// stateless per-span decision. Trace-wholeness therefore holds for up to `TRACE_DECISIONS_MAX`
/// traces per `TRACE_DECISION_TTL_MS` per sampler.
#[derive(Debug, Default)]
struct Decisions {
    map: HashMap<[u8; 16], (bool, u64)>,
    last_prune_ms: u64,
    warned: bool,
}

fn remembered(d: &mut Decisions, trace: [u8; 16], now_ms: u64) -> Option<bool> {
    if d.map.len() >= TRACE_DECISIONS_MAX && now_ms.saturating_sub(d.last_prune_ms) >= 1_000 {
        d.map
            .retain(|_, (_, at)| now_ms.saturating_sub(*at) < TRACE_DECISION_TTL_MS);
        d.last_prune_ms = now_ms;
        if d.map.len() < TRACE_DECISIONS_MAX {
            d.warned = false;
        }
    }
    d.map
        .get(&trace)
        .filter(|(_, at)| now_ms.saturating_sub(*at) < TRACE_DECISION_TTL_MS)
        .map(|(kept, _)| *kept)
}

/// Remembers a decision; true when the map has just saturated (the caller logs it, after its
/// lock is released).
fn remember(d: &mut Decisions, trace: [u8; 16], kept: bool, now_ms: u64) -> bool {
    if d.map.len() < TRACE_DECISIONS_MAX || d.map.contains_key(&trace) {
        d.map.insert(trace, (kept, now_ms));
        false
    } else if !d.warned {
        d.warned = true;
        true
    } else {
        false
    }
}

fn warn_saturated() {
    tracing::warn!("sampler decision cache full, new traces can change decisions across windows");
}

impl Sampler {
    pub fn new(c: &SampleConfig) -> Sampler {
        let ms = |d: u64| c.window.map_or(d, |w| w.0.as_millis() as u64);
        match c.mode {
            Mode::Rate => Sampler::Rate {
                rate: c.rate,
                salt: c.salt.clone(),
                offset: c.offset,
            },
            Mode::PerSession => Sampler::PerSession {
                rate: c.rate,
                salt: c.salt.clone(),
                offset: c.offset,
            },
            Mode::Reservoir => Sampler::Reservoir(Mutex::new(Reservoir {
                per_window: c.traces.unwrap_or(1) as usize,
                window_ms: ms(3_600_000),
                start: 0,
                kept: HashSet::new(),
                decisions: Decisions::default(),
            })),
            Mode::Adaptive => Sampler::Adaptive(Mutex::new(Adaptive {
                target: c.target_spans_per_sec.unwrap_or(1.0),
                window_ms: ms(10_000),
                start: 0,
                seen: 0,
                rate: 1.0,
                decisions: Decisions::default(),
            })),
        }
    }

    /// Whether `span` (of `conversation`, if it says one) is kept, at `now_ms` (Unix time).
    pub fn keep(&self, span: &Span, conversation: Option<&str>, now_ms: u64) -> bool {
        self.decide(span, conversation, now_ms, true)
    }

    /// As `keep`, changing nothing: what `keep` would answer now.
    pub fn peek(&self, span: &Span, conversation: Option<&str>, now_ms: u64) -> bool {
        self.decide(span, conversation, now_ms, false)
    }

    fn decide(&self, span: &Span, conversation: Option<&str>, now_ms: u64, commit: bool) -> bool {
        match self {
            Sampler::Rate { rate, salt, offset } => {
                keep_trace(&span.trace_id, *rate, salt, *offset)
            }
            Sampler::PerSession { rate, salt, offset } => {
                let pos = match conversation {
                    Some(c) => position(c.as_bytes(), salt, false),
                    None => position(&span.trace_id, salt, true),
                };
                within(pos, *rate, *offset)
            }
            Sampler::Reservoir(r) => {
                let mut r = r.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(keep) = remembered(&mut r.decisions, span.trace_id, now_ms) {
                    return keep;
                }
                if now_ms >= r.start + r.window_ms {
                    if !commit {
                        return r.per_window > 0;
                    }
                    r.start = now_ms - now_ms % r.window_ms;
                    r.kept.clear();
                }
                let keep = if r.kept.contains(&span.trace_id) {
                    true
                } else {
                    let room = r.kept.len() < r.per_window;
                    if room && commit {
                        r.kept.insert(span.trace_id);
                    }
                    room
                };
                let full = commit && remember(&mut r.decisions, span.trace_id, keep, now_ms);
                drop(r);
                if full {
                    warn_saturated();
                }
                keep
            }
            Sampler::Adaptive(a) => {
                let mut a = a.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if !commit {
                    return match remembered(&mut a.decisions, span.trace_id, now_ms) {
                        Some(keep) => keep,
                        None => keep_trace(&span.trace_id, a.rate, "", 0.0),
                    };
                }
                // (roll the window before the sticky lookup: a trace that is remembered across
                // a boundary must not freeze the window or carry seen spans into the next one)
                if now_ms >= a.start + a.window_ms {
                    if a.start > 0 && a.seen > 0 {
                        let offered = a.seen as f64 / (a.window_ms as f64 / 1000.0);
                        a.rate = (a.target / offered).clamp(0.0001, 1.0);
                    }
                    a.start = now_ms - now_ms % a.window_ms;
                    a.seen = 0;
                }
                a.seen += 1;
                if let Some(keep) = remembered(&mut a.decisions, span.trace_id, now_ms) {
                    return keep;
                }
                let keep = keep_trace(&span.trace_id, a.rate, "", 0.0);
                let full = remember(&mut a.decisions, span.trace_id, keep, now_ms);
                drop(a);
                if full {
                    warn_saturated();
                }
                keep
            }
        }
    }
}

/// `cost_usd_per_day`: a route stops sending once the day's cost passes it; it starts again at
/// 00:00 UTC. Counted in USD, fractions included, per replica.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct BudgetConfig {
    pub cost_usd_per_day: f64,
}

impl BudgetConfig {
    pub fn check(&self) -> Result<()> {
        ensure!(
            self.cost_usd_per_day > 0.0 && self.cost_usd_per_day.is_finite(),
            "budget.cost_usd_per_day: above 0"
        );
        Ok(())
    }
}

#[derive(Debug)]
pub struct Budget {
    limit: f64,
    // UTC day and USD spent move together, including at midnight.
    daily: Mutex<(u64, f64)>,
}

impl Budget {
    pub fn new(c: &BudgetConfig) -> Budget {
        Budget {
            limit: c.cost_usd_per_day,
            daily: Mutex::default(),
        }
    }

    /// Whether the route may still send at `now_ms`; if so, `cost` (USD, if the span has one)
    /// is added to the day's.
    pub fn spend(&self, cost: Option<f64>, now_ms: u64) -> bool {
        self.charge(cost, now_ms).is_some()
    }

    /// As `spend`, saying what was added to the day's (to give back with `refund`).
    pub fn charge(&self, cost: Option<f64>, now_ms: u64) -> Option<f64> {
        self.decide(cost, now_ms, true)
    }

    /// As `spend`, changing nothing: whether the route may still send.
    pub fn peek(&self, now_ms: u64) -> bool {
        self.decide(None, now_ms, false).is_some()
    }

    /// Takes back `cost`, charged at `now_ms`: a request refused after routing spends nothing.
    /// Only the same UTC day's total is touched (a day that rolled over meanwhile started at 0),
    /// and it never goes below 0.
    pub fn refund(&self, cost: f64, now_ms: u64) {
        let mut daily = self
            .daily
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if daily.0 == now_ms / 86_400_000 {
            daily.1 = (daily.1 - cost).max(0.0);
        }
    }

    /// `Some(added)` when the route may send (`added` is 0 unless `commit`).
    fn decide(&self, cost: Option<f64>, now_ms: u64, commit: bool) -> Option<f64> {
        let day = now_ms / 86_400_000;
        let mut daily = self
            .daily
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if day > daily.0 {
            if !commit {
                return Some(0.0);
            }
            *daily = (day, 0.0);
        }
        if daily.1 >= self.limit {
            return None;
        }
        let added = match commit {
            true => cost.unwrap_or_default().max(0.0),
            false => 0.0,
        };
        daily.1 += added;
        Some(added)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn cfg(j: serde_json::Value) -> SampleConfig {
        serde_json::from_value(j).unwrap()
    }

    fn sp(id: u64) -> Span {
        let mut t = [0u8; 16];
        t[8..].copy_from_slice(&id.wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
        Span {
            trace_id: t,
            ..Span::default()
        }
    }

    proptest! {
        /// Why: an A/B split is two halves of the same hash: every trace is in exactly one, and
        /// a trace is kept or dropped whole whatever else its spans say.
        #[test]
        fn complementary_offsets_split_traces_disjointly(trace: [u8; 16], salt in "[a-z]{0,4}", other: [u8; 8]) {
            let a = keep_trace(&trace, 0.5, &salt, 0.0);
            let b = keep_trace(&trace, 0.5, &salt, 0.5);
            prop_assert!(a ^ b, "exactly one half");
            let mut same = trace;
            same[..8].copy_from_slice(&other);
            if salt.is_empty() { prop_assert_eq!(a, keep_trace(&same, 0.5, &salt, 0.0)); }
        }

        /// Why: a session is kept or dropped whole, whatever trace each of its calls is in, and
        /// a lower rate keeps a subset.
        #[test]
        fn a_session_is_kept_whole(conv in "[a-z0-9]{1,8}", t1: [u8; 16], t2: [u8; 16], a in 0.0f64..=1.0, b in 0.0f64..=1.0) {
            let s = Sampler::new(&cfg(serde_json::json!({"mode": "per_session", "rate": a})));
            let (x, y) = (Span { trace_id: t1, ..Span::default() }, Span { trace_id: t2, ..Span::default() });
            prop_assert_eq!(s.keep(&x, Some(&conv), 0), s.keep(&y, Some(&conv), 0));
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            let (l, h) = (cfg(serde_json::json!({"mode": "per_session", "rate": lo})), cfg(serde_json::json!({"mode": "per_session", "rate": hi})));
            prop_assert!(!Sampler::new(&l).keep(&x, Some(&conv), 0) || Sampler::new(&h).keep(&x, Some(&conv), 0));
        }
    }

    /// Why: about the rate of sessions are kept, by hash, not none or all.
    #[test]
    fn per_session_keeps_about_the_rate() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "per_session", "rate": 0.25}),
        ));
        let n = (0..10_000u64)
            .filter(|i| s.keep(&Span::default(), Some(&format!("conv-{i}")), 0))
            .count();
        assert!((2200..2800).contains(&n), "{n}");
    }

    /// Why: a reservoir keeps N traces per window (all spans of each), then none until the next
    /// window.
    #[test]
    fn a_reservoir_keeps_n_traces_per_window() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "reservoir", "traces": 2, "window": "10s"}),
        ));
        let at = |id, t| s.keep(&sp(id), None, t);
        assert!(at(1, 1_000) && at(2, 1_001) && !at(3, 1_002));
        assert!(
            at(1, 5_000) && at(2, 5_000),
            "a kept trace stays kept, every span"
        );
        assert!(!at(3, 9_999));
        assert!(
            !at(3, 10_000),
            "a trace dropped before the boundary stays dropped for its TTL"
        );
        assert!(
            at(4, 10_000) && at(5, 10_001) && !at(6, 10_002),
            "a new window admits new traces"
        );
    }

    /// Why: adaptive aims at a number of spans per second: offered 100/s against a target of
    /// 10/s, the next window keeps about a tenth; offered little, it keeps all again.
    #[test]
    fn adaptive_follows_its_target() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "adaptive", "target_spans_per_sec": 10.0, "window": "10s"}),
        ));
        for i in 0..1000 {
            assert!(
                s.keep(&sp(i), None, 10_000 + i),
                "the first window keeps all"
            );
        }
        let kept = (0..1000u64)
            .filter(|i| s.keep(&sp(*i + 5000), None, 20_000 + i))
            .count();
        assert!((40..200).contains(&kept), "{kept}");
        s.keep(&sp(1), None, 30_000);
        assert!(s.keep(&sp(2), None, 40_000));
    }

    /// Why: a trace that did not fit the capped map is decided afresh per window until an expiry
    /// frees room; the sampler keeps working instead of growing the map.
    #[test]
    fn uncached_trace_can_change_windows_until_expiry_frees_space() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode":"reservoir","traces":1,"window":"1s"}),
        ));
        for i in 1..=TRACE_DECISIONS_MAX as u64 {
            s.keep(&sp(i), None, 1000);
        }
        let overflow = sp(100000);
        assert!(!s.keep(&overflow, None, 1001));
        assert!(s.keep(&overflow, None, 2000));
        assert!(!s.keep(&sp(2), None, 3000));
        assert!(s.keep(&overflow, None, 302000));
        assert!(s.keep(&sp(2), None, 303000));
        assert!(s.keep(&overflow, None, 303001));
    }

    /// Why: the decision map is a hard cap; a flood of distinct traces inside the TTL cannot grow it.
    #[test]
    fn the_decision_map_is_capped() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "reservoir", "traces": 1000000, "window": "1h"}),
        ));
        for i in 0..70_000u64 {
            s.keep(&sp(i), None, 1_000 + i % 100);
        }
        let Sampler::Reservoir(r) = &s else { panic!() };
        assert!(r.lock().unwrap().decisions.map.len() <= TRACE_DECISIONS_MAX);
        // expired entries free room again
        s.keep(&sp(99_999), None, 1_000 + TRACE_DECISION_TTL_MS + 5_000);
        assert!(r.lock().unwrap().decisions.map.len() < 100);
    }

    /// Why: the saturation warning is logged after the sampler's lock is released, so `remember`
    /// only reports it: true once when a new trace first meets a full map, false after.
    #[test]
    fn remember_reports_saturation_once() {
        let mut d = Decisions::default();
        for i in 0..TRACE_DECISIONS_MAX as u64 {
            let mut t = [0u8; 16];
            t[..8].copy_from_slice(&i.to_be_bytes());
            assert!(!remember(&mut d, t, true, 1));
        }
        assert!(remember(&mut d, [255; 16], true, 1));
        assert!(!remember(&mut d, [254; 16], true, 1));
        assert_eq!(d.map.len(), TRACE_DECISIONS_MAX);
    }

    /// Why: adaptive offers are spans, not traces: 10 spans per trace must not read as 10x less load.
    #[test]
    fn adaptive_counts_every_offered_span() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "adaptive", "target_spans_per_sec": 100.0, "window": "1s"}),
        ));
        // window 1: 1000 traces x 10 spans offered in one second
        for t in 0..1000u64 {
            for k in 0..10u64 {
                s.keep(&sp(t), None, 1_000 + (t * 10 + k) / 10);
            }
        }
        // window 2: kept spans should be near the target (100), not 10x
        let mut kept = 0;
        for t in 0..1000u64 {
            for _ in 0..10 {
                if s.keep(&sp(10_000 + t), None, 2_000 + t / 2) {
                    kept += 1;
                }
            }
        }
        assert!(kept < 400, "{kept}");
    }

    /// Why: a trace remembered across window boundaries must not freeze adaptive's window or
    /// carry its old seen spans into the next window (which would drive the rate far too low).
    #[test]
    fn a_remembered_trace_does_not_freeze_adaptive_windows() {
        let s = Sampler::new(&cfg(
            serde_json::json!({"mode": "adaptive", "target_spans_per_sec": 0.5, "window": "1s"}),
        ));
        // one span per second for the same remembered trace, across ten windows
        for t in 1..=10u64 {
            assert!(s.keep(&sp(1), None, t * 1_000));
        }
        let _ = s.keep(&sp(2), None, 11_000);
        let Sampler::Adaptive(a) = &s else { panic!() };
        let a = a.lock().unwrap();
        assert_eq!(a.start, 11_000, "the window rolled at the boundary");
        assert!(
            (a.rate - 0.5).abs() < 1e-9,
            "one offered span in the previous 1s window keeps rate at target/1 = 0.5, got {}",
            a.rate
        );
    }

    /// Why: the first decision for a trace sticks across a window boundary, so one trace is never
    /// split by a reservoir or adaptive window rolling over.
    #[test]
    fn a_stateful_sampler_keeps_a_trace_whole_across_a_window_boundary() {
        let r = Sampler::new(&cfg(
            serde_json::json!({"mode": "reservoir", "traces": 1, "window": "10s"}),
        ));
        assert!(r.keep(&sp(1), None, 1_000));
        assert!(!r.keep(&sp(2), None, 1_001));
        // new window admits trace 3; trace 1's later spans still follow its first decision
        assert!(r.keep(&sp(3), None, 10_000));
        assert!(r.keep(&sp(1), None, 10_001));
        let a = Sampler::new(&cfg(
            serde_json::json!({"mode": "adaptive", "target_spans_per_sec": 1.0, "window": "1s"}),
        ));
        let first = a.keep(&sp(4), None, 1_000);
        for i in 0..1000 {
            let _ = a.keep(&sp(100 + i), None, 1_500);
        }
        // whatever the rate becomes after the window, trace 4 keeps its original decision
        assert_eq!(a.keep(&sp(4), None, 2_500), first);
    }

    /// Why: the limit is one shared total: however many threads spend at once, only the first
    /// to cross it is admitted. (A limit and a cost that are exact in binary, so the test fails
    /// on a lost update and never on rounding.)
    #[test]
    fn simultaneous_spends_admit_exactly_one_over_the_limit() {
        const THREADS: usize = 8;
        for _ in 0..200 {
            let b = Budget::new(&BudgetConfig {
                cost_usd_per_day: 1.0,
            });
            let barrier = std::sync::Barrier::new(THREADS);
            let admitted = std::thread::scope(|s| {
                let handles: Vec<_> = (0..THREADS)
                    .map(|_| {
                        s.spawn(|| {
                            barrier.wait();
                            b.spend(Some(1.0), 1000)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .filter(|ok| *ok)
                    .count()
            });
            assert_eq!(admitted, 1);
        }
    }

    /// Why: a day's total and the day itself move together: threads charging across midnight
    /// lose no charge and carry none over, so the new day holds exactly what was charged on it.
    #[test]
    fn concurrent_charges_across_midnight_lose_none() {
        const THREADS: usize = 8;
        const EACH: usize = 100;
        let day = 86_400_000;
        let b = Budget::new(&BudgetConfig {
            cost_usd_per_day: 1e9,
        });
        for d in 0..3u64 {
            let barrier = std::sync::Barrier::new(THREADS);
            std::thread::scope(|s| {
                for _ in 0..THREADS {
                    s.spawn(|| {
                        barrier.wait();
                        for _ in 0..EACH {
                            assert!(b.spend(Some(1.0), d * day + 5));
                        }
                    });
                }
            });
            let daily = *b.daily.lock().unwrap();
            assert_eq!(daily, (d, (THREADS * EACH) as f64), "day {d}");
        }
    }

    /// Why: a refused request gives its charge back, but never more than the day holds, never
    /// below zero, and never from a day that has since rolled over.
    #[test]
    fn a_refund_gives_back_only_what_the_same_day_holds() {
        let b = Budget::new(&BudgetConfig {
            cost_usd_per_day: 1.0,
        });
        let day = 86_400_000;
        let charged = b.charge(Some(0.75), 1000).unwrap();
        assert_eq!(charged, 0.75);
        b.refund(charged, 1000);
        assert_eq!(*b.daily.lock().unwrap(), (0, 0.0));
        b.refund(5.0, 1000);
        assert_eq!(b.daily.lock().unwrap().1, 0.0, "never below zero");
        let yesterday = b.charge(Some(0.5), 2000).unwrap();
        assert!(b.spend(Some(0.25), day + 1));
        b.refund(yesterday, 2000);
        assert_eq!(
            *b.daily.lock().unwrap(),
            (1, 0.25),
            "yesterday's charge is not taken from today"
        );
    }

    /// Why: a budget stops a route once the day's cost passes it, and starts again at UTC midnight.
    #[test]
    fn a_budget_stops_a_route_for_the_day() {
        let b = Budget::new(&BudgetConfig {
            cost_usd_per_day: 1.0,
        });
        let day = 86_400_000;
        assert!(
            b.spend(Some(0.6), 1000) && b.spend(Some(0.6), 2000),
            "a span that crosses it is sent"
        );
        assert!(!b.spend(Some(0.1), 3000));
        assert!(b.spend(Some(0.1), day + 1), "midnight resets it");
        assert!(b.spend(None, day + 2), "a span with no cost costs nothing");
    }

    /// Why: a huge or infinite cost spends the day's budget and keeps it spent; it never wraps
    /// the counter back to zero.
    #[test]
    fn a_huge_cost_cannot_reopen_a_spent_budget() {
        for cost in [1e300, f64::INFINITY] {
            let b = Budget::new(&BudgetConfig {
                cost_usd_per_day: 1.0,
            });
            assert!(b.spend(Some(0.5), 900));
            assert!(b.spend(Some(cost), 1000));
            assert!(!b.spend(Some(1e300), 1500), "{cost}");
            assert!(!b.spend(Some(0.0), 2000), "{cost}");
        }
    }

    /// Why: a sampler that could not work is refused at load.
    #[test]
    fn samplers_are_checked_at_load() {
        for bad in [
            serde_json::json!({"rate": 2}),
            serde_json::json!({"mode": "reservoir"}),
            serde_json::json!({"mode": "adaptive"}),
            serde_json::json!({"offset": 1.0}),
            serde_json::json!({"window": "100ms"}),
        ] {
            assert!(cfg(bad.clone()).check().is_err(), "{bad}");
        }
        assert!(
            cfg(serde_json::json!({"mode": "reservoir", "traces": 5}))
                .check()
                .is_ok()
        );
        assert!(
            serde_json::from_value::<SampleConfig>(serde_json::json!({"mode": "tail"})).is_err()
        );
        assert!(
            BudgetConfig {
                cost_usd_per_day: 0.0
            }
            .check()
            .is_err()
        );
    }
}
