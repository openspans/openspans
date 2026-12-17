// Shape of darkfiber pr979 (482d63b) crates/router/src/lib.rs `Metrics`: counters and gauges by bounded labels, rendered in Prometheus' text format.
//! What the router counts. Labels are bounded (receiver, destination, outcome, code class):
//! never a trace, a conversation or a secret.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::sync::Mutex;

/// The outcomes of `router_spans_total`: where each span a route names for a destination ends.
pub const OUTCOMES: [&str; 10] = [
    "rejected",
    "delivered",
    "sampled_out",
    "filtered",
    "dropped_overflow",
    "dropped_4xx",
    "dropped_retries",
    "dropped_shutdown",
    "dead_lettered",
    "failed_over",
];

type Labels = Vec<(&'static str, String)>;

#[derive(Default)]
pub struct Metrics {
    counters: Mutex<BTreeMap<(&'static str, Labels), u64>>,
    gauges: Mutex<BTreeMap<(&'static str, Labels), i64>>,
    histograms: Mutex<BTreeMap<(&'static str, Labels), Histogram>>,
    /// Per destination: when it last took a send, and how its last failed send went (for the admin API).
    last: Mutex<BTreeMap<String, Last>>,
}

/// Upper bounds of a latency histogram's buckets, in seconds.
const BUCKETS: [f64; 12] = [
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

#[derive(Default)]
struct Histogram {
    buckets: [u64; BUCKETS.len()],
    count: u64,
    sum: f64,
}

/// What the admin API says of a destination's sends.
#[derive(Clone, Debug, Default)]
pub struct Last {
    /// Unix seconds of the last 2xx.
    pub success: Option<u64>,
    /// The last send that was not a 2xx: `HTTP 503` or `no answer`.
    pub error: Option<String>,
}

const HELP: [(&str, &str); 12] = [
    ("router_spans_total", "Spans by destination and outcome"),
    ("router_received_spans_total", "Spans received, by receiver"),
    (
        "router_requests_total",
        "Sends by destination and class of answer",
    ),
    ("router_queue_bytes", "Bytes queued for a destination"),
    (
        "router_spans_unrouted_total",
        "Spans no route sent anywhere",
    ),
    ("router_config_reloads_total", "Config reloads by result"),
    (
        "router_breaker_state",
        "A destination's circuit breaker: 0 closed, 1 open, 2 half-open",
    ),
    (
        "router_send_seconds",
        "Seconds a send to a destination took",
    ),
    (
        "router_split_requests_total",
        "Extra requests a batch over the destination's max_body was split into",
    ),
    (
        "router_ingest_to_send_seconds",
        "Seconds from a span's receipt to its destination's 2xx",
    ),
    (
        "router_received_logs_total",
        "Log records received, by receiver and tenant",
    ),
    (
        "router_logs_total",
        "Log records by destination and outcome",
    ),
];

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Metrics {
    pub fn add(&self, name: &'static str, labels: &[(&'static str, &str)], n: u64) {
        let labels = labels.iter().map(|(k, v)| (*k, v.to_string())).collect();
        *lock(&self.counters).entry((name, labels)).or_default() += n;
    }

    pub fn set(&self, name: &'static str, labels: &[(&'static str, &str)], v: i64) {
        let labels = labels.iter().map(|(k, v)| (*k, v.to_string())).collect();
        lock(&self.gauges).insert((name, labels), v);
    }

    /// `n` spans of `destination` ended as `outcome` (one of `OUTCOMES`).
    pub fn spans(&self, destination: &str, outcome: &'static str, n: u64) {
        debug_assert!(OUTCOMES.contains(&outcome));
        let labels = [("destination", destination), ("outcome", outcome)];
        self.add("router_spans_total", &labels, n);
    }

    /// `n` spans came in on `receiver`, for `tenant` (empty: no tenant).
    pub fn received(&self, receiver: &str, tenant: &str, n: u64) {
        let labels = [("receiver", receiver), ("tenant", tenant)];
        self.add("router_received_spans_total", &labels, n);
    }

    /// `n` log records of `destination` ended as `outcome`.
    pub fn add_logs(&self, destination: &str, outcome: &'static str, n: u64) {
        let labels = [("destination", destination), ("outcome", outcome)];
        self.add("router_logs_total", &labels, n);
    }

    pub fn received_logs(&self, receiver: &str, tenant: &str, n: u64) {
        let labels = [("receiver", receiver), ("tenant", tenant)];
        self.add("router_received_logs_total", &labels, n);
    }

    /// `seconds` into the histogram `name`.
    pub fn observe(&self, name: &'static str, seconds: f64) {
        self.observe_by(name, vec![], seconds);
    }

    /// A destination's breaker: 0 closed, 1 open, 2 half-open.
    pub fn breaker(&self, destination: &str, state: i64) {
        self.set(
            "router_breaker_state",
            &[("destination", destination)],
            state,
        );
    }

    /// A send to `destination` took `seconds`.
    pub fn send_seconds(&self, destination: &str, seconds: f64) {
        let labels = vec![("destination", destination.to_string())];
        self.observe_by("router_send_seconds", labels, seconds);
    }

    fn observe_by(&self, name: &'static str, labels: Labels, seconds: f64) {
        let mut h = lock(&self.histograms);
        let h = h.entry((name, labels)).or_default();
        h.count += 1;
        h.sum += seconds;
        if let Some(i) = BUCKETS.iter().position(|b| seconds <= *b) {
            h.buckets[i] += 1;
        }
    }

    /// A destination's last success and last error, and its counters by outcome.
    pub fn last(&self, destination: &str) -> Last {
        lock(&self.last)
            .get(destination)
            .cloned()
            .unwrap_or_default()
    }

    pub fn outcomes(&self, destination: &str) -> BTreeMap<String, u64> {
        let c = lock(&self.counters);
        (c.iter())
            .filter(|((n, l), _)| {
                *n == "router_spans_total"
                    && l.iter()
                        .any(|(k, v)| *k == "destination" && v == destination)
            })
            .filter_map(|((_, l), v)| {
                Some((l.iter().find(|(k, _)| *k == "outcome")?.1.clone(), *v))
            })
            .collect()
    }

    /// A send to `destination`, answered `status` (none: no answer in time).
    pub fn request(&self, destination: &str, status: Option<u16>) {
        let code = match status {
            Some(100..=199) => "1xx",
            Some(200..=299) => "2xx",
            Some(300..=399) => "3xx",
            Some(429) => "429",
            Some(400..=499) => "4xx",
            Some(_) => "5xx",
            None => "none",
        };
        self.add(
            "router_requests_total",
            &[("destination", destination), ("code", code)],
            1,
        );
        let mut last = lock(&self.last);
        let last = last.entry(destination.to_string()).or_default();
        match status {
            Some(200..=299) => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
                last.success = now.ok().map(|d| d.as_secs());
            }
            Some(s) => last.error = Some(format!("HTTP {s}")),
            None => last.error = Some("no answer".into()),
        }
    }

    pub fn queue_bytes(&self, destination: &str, bytes: u64) {
        self.set(
            "router_queue_bytes",
            &[("destination", destination)],
            bytes as i64,
        );
    }

    /// Forgets a destination's gauges (a reload removed it).
    pub fn forget(&self, destination: &str) {
        lock(&self.last).remove(destination);
        let gone = |l: &Labels| {
            l.iter()
                .any(|(k, v)| *k == "destination" && v == destination)
        };
        lock(&self.gauges).retain(|(_, l), _| !gone(l));
        lock(&self.histograms).retain(|(_, l), _| !gone(l));
    }

    /// The sum of one counter over its labels.
    pub fn total(&self, name: &str, label: (&str, &str)) -> u64 {
        let c = lock(&self.counters);
        (c.iter())
            .filter(|((n, l), _)| *n == name && l.iter().any(|(k, v)| (*k, v.as_str()) == label))
            .map(|(_, v)| *v)
            .sum()
    }

    /// The metrics in Prometheus' text format.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let (counters, gauges) = (lock(&self.counters), lock(&self.gauges));
        for (kind, rows) in [
            (
                "counter",
                counters
                    .iter()
                    .map(|(k, v)| (k, *v as i128))
                    .collect::<Vec<_>>(),
            ),
            (
                "gauge",
                gauges.iter().map(|(k, v)| (k, *v as i128)).collect(),
            ),
        ] {
            let mut last = "";
            for ((name, labels), v) in rows {
                if *name != last {
                    let help = HELP.iter().find(|(n, _)| n == name).map_or("", |h| h.1);
                    let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
                    last = name;
                }
                let l: Vec<String> = labels
                    .iter()
                    .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
                    .collect();
                let _ = match l.is_empty() {
                    true => writeln!(out, "{name} {v}"),
                    false => writeln!(out, "{name}{{{}}} {v}", l.join(",")),
                };
            }
        }
        let mut last = "";
        for ((name, labels), h) in lock(&self.histograms).iter() {
            if *name != last {
                let help = HELP.iter().find(|(n, _)| n == name).map_or("", |h| h.1);
                let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} histogram");
                last = name;
            }
            let l: Vec<String> = labels
                .iter()
                .map(|(k, v)| format!("{k}=\"{}\"", escape(v)))
                .collect();
            let plain = if l.is_empty() {
                String::new()
            } else {
                format!("{{{}}}", l.join(","))
            };
            let le = |b: &str| match l.is_empty() {
                true => format!("{{le=\"{b}\"}}"),
                false => format!("{{{},le=\"{b}\"}}", l.join(",")),
            };
            let mut cumulative = 0;
            for (b, n) in BUCKETS.iter().zip(h.buckets) {
                cumulative += n;
                let _ = writeln!(out, "{name}_bucket{} {cumulative}", le(&b.to_string()));
            }
            let _ = writeln!(out, "{name}_bucket{} {}", le("+Inf"), h.count);
            let _ = writeln!(
                out,
                "{name}_sum{plain} {}\n{name}_count{plain} {}",
                h.sum, h.count
            );
        }
        out
    }
}

/// A label value as Prometheus' text format has it.
fn escape(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: an operator reads each class of answer apart, and every drop by its own outcome.
    #[test]
    fn counters_render_by_label_and_each_class_of_answer_is_apart() {
        let m = Metrics::default();
        m.spans("a", "delivered", 2);
        m.spans("a", "delivered", 1);
        m.spans("a", "dropped_4xx", 1);
        for s in [
            Some(101),
            Some(200),
            Some(204),
            Some(302),
            Some(429),
            Some(400),
            Some(503),
            None,
        ] {
            m.request("a", s);
        }
        m.queue_bytes("a", 10);
        m.received("otlp_http", "acme", 5);
        let t = m.render();
        assert!(
            t.contains("router_spans_total{destination=\"a\",outcome=\"delivered\"} 3"),
            "{t}"
        );
        assert!(t.contains("router_spans_total{destination=\"a\",outcome=\"dropped_4xx\"} 1"));
        assert!(t.contains("router_requests_total{destination=\"a\",code=\"2xx\"} 2"));
        for c in ["1xx", "3xx", "429", "4xx", "5xx", "none"] {
            assert!(t.contains(&format!("code=\"{c}\"}} 1")), "{c}");
        }
        assert!(t.contains("router_queue_bytes{destination=\"a\"} 10"));
        assert!(
            t.contains("router_received_spans_total{receiver=\"otlp_http\",tenant=\"acme\"} 5")
        );
        assert!(t.contains("# TYPE router_queue_bytes gauge"));
        assert_eq!(m.total("router_spans_total", ("destination", "a")), 4);
    }

    /// Why: the "sub-50 ms" claim is read off this histogram, so its buckets are cumulative and complete;
    /// the admin API's last success and error come from the sends counted here.
    #[test]
    fn latency_is_a_cumulative_histogram_and_sends_leave_a_last_state() {
        let m = Metrics::default();
        for s in [0.002, 0.04, 0.04, 30.0] {
            m.observe("router_ingest_to_send_seconds", s);
        }
        let t = m.render();
        assert!(
            t.contains("router_ingest_to_send_seconds_bucket{le=\"0.005\"} 1"),
            "{t}"
        );
        assert!(
            t.contains("router_ingest_to_send_seconds_bucket{le=\"0.05\"} 3"),
            "{t}"
        );
        assert!(
            t.contains("router_ingest_to_send_seconds_bucket{le=\"+Inf\"} 4"),
            "{t}"
        );
        assert!(t.contains("router_ingest_to_send_seconds_count 4"), "{t}");
        assert_eq!(m.last("a").error, None);
        m.request("a", Some(503));
        m.request("a", Some(200));
        let last = m.last("a");
        assert_eq!(last.error.as_deref(), Some("HTTP 503"));
        assert!(last.success.is_some_and(|t| t > 1_700_000_000));
        m.spans("a", "delivered", 2);
        assert_eq!(m.outcomes("a")["delivered"], 2);
    }

    /// Why: an operator reads a destination's send latency and breaker state from `/metrics`.
    #[test]
    fn a_send_histogram_and_the_breaker_state_render() {
        let m = Metrics::default();
        m.send_seconds("a", 0.03);
        m.send_seconds("a", 0.3);
        m.send_seconds("a", 99.0);
        m.breaker("a", 1);
        let t = m.render();
        for want in [
            "# TYPE router_send_seconds histogram",
            "router_send_seconds_bucket{destination=\"a\",le=\"0.05\"} 1",
            "router_send_seconds_bucket{destination=\"a\",le=\"0.5\"} 2",
            "router_send_seconds_bucket{destination=\"a\",le=\"+Inf\"} 3",
            "router_send_seconds_count{destination=\"a\"} 3",
            "router_breaker_state{destination=\"a\"} 1",
        ] {
            assert!(t.contains(want), "{want}\n{t}");
        }
        m.forget("a");
        assert!(!m.render().contains("router_send_seconds"));
    }

    /// Why: a destination's name is the operator's text; it cannot break out of its label.
    #[test]
    fn label_values_are_escaped_and_a_removed_destination_is_forgotten() {
        let m = Metrics::default();
        m.queue_bytes("a\"b\n\\", 1);
        assert!(m.render().contains(r#"destination="a\"b\n\\""#));
        m.forget("a\"b\n\\");
        assert!(!m.render().contains("router_queue_bytes{"));
    }
}
