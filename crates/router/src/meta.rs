//! What delivery carries alongside a span, never encoded: when it was received, the headers its
//! exporter asked to pass on, and the handle that answers `ack: delivered`. Kept out of `Span` so
//! cloning a span is a pure content copy, and a token is minted only explicitly.
use otlp::Span;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

use crate::map::Mapping;
use crate::transform::{Plan, apply};

/// One span on its way to a destination: its content and the delivery metadata for this copy.
#[derive(Debug, Default)]
pub struct TrackedSpan {
    pub span: Span,
    pub meta: Meta,
}

impl TrackedSpan {
    pub fn new(span: Span) -> TrackedSpan {
        TrackedSpan {
            span,
            meta: Meta::default(),
        }
    }

    /// A copy that takes over responsibility for the same ack (failover), with a token of its
    /// own minted on the same tracker.
    pub fn follow(&self) -> TrackedSpan {
        TrackedSpan {
            span: self.span.clone(),
            meta: self.meta.follow(),
        }
    }

    /// Hides `hides` by the names the span goes out under and by the ones it came with.
    pub fn hide(&mut self, hides: &Plan) {
        if let Some(b) = self.meta.before.take() {
            let before = Before {
                span: apply(hides, b.span.clone()),
                plan: b.plan.clone(),
                map: b.map,
            };
            if let Some(made) = b.map.apply(apply(&b.plan, before.span.clone())) {
                self.span = made;
            }
            self.meta.before = Some(Arc::new(before));
        }
        self.span = apply(hides, std::mem::take(&mut self.span));
    }
}

impl From<Span> for TrackedSpan {
    fn from(span: Span) -> TrackedSpan {
        TrackedSpan::new(span)
    }
}

impl Deref for TrackedSpan {
    type Target = Span;
    fn deref(&self) -> &Span {
        &self.span
    }
}

impl DerefMut for TrackedSpan {
    fn deref_mut(&mut self) -> &mut Span {
        &mut self.span
    }
}

#[derive(Debug, Default)]
pub struct Meta {
    pub received: Option<Instant>,
    /// Headers of the request (by `ingest.passthrough_headers`) sent to every destination.
    pub passthrough: Arc<Vec<(String, String)>>,
    pub ack: Option<Ack>,
    /// What to make this copy again from, where hiding by name from a failover or a dead letter
    /// needs the names the span came with.
    pub before: Option<Arc<Before>>,
}

/// A span as it came, and what `rename` and `map` its destination made of it.
#[derive(Debug)]
pub struct Before {
    pub span: Span,
    pub plan: Plan,
    pub map: Mapping,
}

impl Meta {
    /// The metadata without its ack (a copy is not the delivery).
    pub fn without_ack(&self) -> Meta {
        Meta {
            received: self.received,
            passthrough: self.passthrough.clone(),
            ack: None,
            before: self.before.clone(),
        }
    }

    /// As `without_ack`, with a fresh token on the same tracker for a failover copy.
    pub fn follow(&self) -> Meta {
        Meta {
            ack: self.ack.as_ref().map(Ack::follow),
            ..self.without_ack()
        }
    }
}

/// The spans of one request that a `required` destination must take. Each queued copy holds a
/// token; a token dropped unmarked (the span was dropped, or the batch given up) fails the wait.
#[derive(Default)]
pub struct Tracker {
    pending: AtomicUsize,
    failed: AtomicBool,
    changed: Notify,
}

impl Tracker {
    /// Mints one token: call only when a copy is actually queued for a required destination.
    pub fn token(self: &Arc<Self>) -> Ack {
        self.pending.fetch_add(1, Ordering::AcqRel);
        Ack {
            tracker: self.clone(),
            ok: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }

    /// True once every token was marked delivered; false as soon as one was dropped unmarked, or
    /// after `timeout`.
    pub async fn wait(&self, timeout: Duration) -> bool {
        let end = tokio::time::Instant::now() + timeout;
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self.failed.load(Ordering::Acquire) {
                return false;
            }
            if self.pending.load(Ordering::Acquire) == 0 {
                return true;
            }
            if tokio::time::timeout_at(end, changed).await.is_err() {
                return false;
            }
        }
    }
}

pub struct Ack {
    tracker: Arc<Tracker>,
    ok: AtomicBool,
}

impl Ack {
    /// The destination answered 2xx for this span.
    pub fn delivered(&self) {
        self.ok.store(true, Ordering::Release);
    }

    /// Explicitly mints another token on this tracker (a failover copy).
    pub fn follow(&self) -> Ack {
        self.tracker.token()
    }
}

impl std::fmt::Debug for Ack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ack")
    }
}

impl Drop for Ack {
    fn drop(&mut self) {
        if !self.ok.load(Ordering::Acquire) {
            self.tracker.failed.store(true, Ordering::Release);
        }
        self.tracker.pending.fetch_sub(1, Ordering::AcqRel);
        self.tracker.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otlp::Value;

    /// Why: `ack: delivered` answers 200 only when every token was marked, 503 on the first one dropped.
    #[tokio::test]
    async fn the_wait_is_true_only_when_every_token_was_marked() {
        let t = Arc::new(Tracker::default());
        assert!(
            t.wait(Duration::from_millis(10)).await,
            "no tokens: nothing to wait for"
        );
        let (a, b) = (t.token(), t.token());
        assert!(
            !t.wait(Duration::from_millis(10)).await,
            "pending past the timeout"
        );
        a.delivered();
        drop(a);
        let t2 = t.clone();
        let waiter = tokio::spawn(async move { t2.wait(Duration::from_secs(5)).await });
        tokio::task::yield_now().await;
        b.delivered();
        drop(b);
        assert!(waiter.await.unwrap());
        let t = Arc::new(Tracker::default());
        let c = t.token();
        drop(c);
        assert!(
            !t.wait(Duration::from_secs(5)).await,
            "dropped unmarked fails at once"
        );
    }

    /// Why: a failover copy takes over the ack with its own explicitly minted token; the original
    /// is marked delivered when it is handed over.
    #[tokio::test]
    async fn a_followed_token_is_one_more_to_wait_for() {
        let t = Arc::new(Tracker::default());
        let a = t.token();
        let b = a.follow();
        a.delivered();
        drop(a);
        assert!(!t.wait(Duration::from_millis(10)).await);
        b.delivered();
        drop(b);
        assert!(t.wait(Duration::from_millis(10)).await);
    }

    /// Why: cloning a span's content never touches a tracker; copies for other purposes carry no
    /// token unless `follow` is asked for one explicitly.
    #[tokio::test]
    async fn copying_spans_does_not_mint_tokens() {
        let t = Arc::new(Tracker::default());
        let mut s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            attributes: vec![("k".into(), Value::Str("v".into()))],
            ..Span::default()
        };
        let copy = s.clone();
        s.attributes[0].1 = Value::Str("changed".into());
        assert_ne!(s, copy, "span equality compares content");
        let tracked = TrackedSpan {
            span: copy.clone(),
            meta: Meta {
                ack: Some(t.token()),
                ..Meta::default()
            },
        };
        let bare = tracked.meta.without_ack();
        assert!(bare.ack.is_none());
        assert_eq!(bare.passthrough, tracked.meta.passthrough);
        // (only `tracked`'s token and the follower's are pending)
        let follower = tracked.follow();
        assert_eq!(follower.span, copy);
        tracked.meta.ack.as_ref().unwrap().delivered();
        drop(tracked);
        assert!(!t.wait(Duration::from_millis(10)).await);
        follower.meta.ack.as_ref().unwrap().delivered();
        drop(follower);
        assert!(t.wait(Duration::from_millis(10)).await);
    }
}
