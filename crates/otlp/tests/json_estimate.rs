//! Why: the JSON pre-scan's estimate is charged to the memory budget before `serde_json` builds
//! the tree, so it must bound what the tree really costs. A counting allocator measures the peak
//! live bytes of `from_slice::<Value>` for adversarial shapes of about 1 MiB each.
#![allow(unsafe_code)]
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(by: usize) {
    let now = LIVE.fetch_add(by, SeqCst) + by;
    PEAK.fetch_max(now, SeqCst);
}

// SAFETY: forwards every call to `System`, only counting sizes.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grow(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        LIVE.fetch_sub(l.size(), SeqCst);
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(l) };
        if !p.is_null() {
            grow(l.size());
        }
        p
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        // (a realloc may hold the old and the new block at once: count both, then drop the old)
        grow(new);
        let q = unsafe { System.realloc(p, l, new) };
        if q.is_null() {
            LIVE.fetch_sub(new, SeqCst);
        } else {
            LIVE.fetch_sub(l.size(), SeqCst);
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

/// Peak live bytes while `serde_json` builds the tree of `body`, and the pre-scan's estimate.
fn measure(body: &[u8]) -> (usize, usize) {
    let estimate = otlp::json_estimate(body).expect("an estimate");
    let base = LIVE.load(SeqCst);
    PEAK.store(base, SeqCst);
    let v: serde_json::Value = serde_json::from_slice(body).expect("JSON");
    let peak = PEAK.load(SeqCst) - base;
    drop(v);
    (estimate, peak)
}

fn repeat(unit: &str, n: usize, open: &str, close: &str) -> Vec<u8> {
    let mut s = String::from(open);
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(unit);
    }
    s.push_str(close);
    s.into_bytes()
}

#[test]
fn the_estimate_bounds_the_measured_peak() {
    const MIB: usize = 1 << 20;
    let nested = |d: usize| format!("{}{}", "[".repeat(d), "]".repeat(d)).into_bytes();
    let keys = |order: &dyn Fn(usize) -> usize| {
        let mut s = String::from("{");
        for i in 0..40_000 {
            if i > 0 {
                s.push(',');
            }
            s.push_str(&format!("\"key{:05}\":1", order(i)));
        }
        s.push('}');
        s.into_bytes()
    };
    let shapes: Vec<(&str, Vec<u8>)> = vec![
        ("zeros", repeat("0", MIB / 2, "[", "]")),
        ("objects", repeat("{\"a\":1}", MIB / 8, "[", "]")),
        ("empty objects", repeat("{}", MIB / 3, "[", "]")),
        ("empty arrays", repeat("[]", MIB / 3, "[", "]")),
        ("depth 100", nested(100)),
        (
            "many nested arrays",
            repeat(
                std::str::from_utf8(&nested(100)).unwrap(),
                MIB / 200,
                "[",
                "]",
            ),
        ),
        (
            "long string",
            format!("[\"{}\"]", "x".repeat(MIB)).into_bytes(),
        ),
        ("short strings", repeat("\"ab\"", MIB / 5, "[", "]")),
        ("many keys, sorted", keys(&|i| i)),
        ("many keys, reversed", keys(&|i| 39_999 - i)),
        ("many keys, scattered", keys(&|i| i * 7919 % 40_000)),
        (
            "escapes",
            format!("[\"{}\"]", "\\n".repeat(MIB / 2)).into_bytes(),
        ),
    ];
    for (name, body) in shapes {
        let (estimate, peak) = measure(&body);
        eprintln!(
            "{name}: body {} estimate {estimate} peak {peak}",
            body.len()
        );
        assert!(
            estimate >= peak,
            "{name}: estimate {estimate} < measured peak {peak}"
        );
    }
}
