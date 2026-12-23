//! What the JSON sinks make of a span: its canonical JSON, the few GenAI facts a message or an
//! analytics event needs (model, tokens, cost, content), and UTC time as text.
use otlp::{Span, Value};
use serde_json::{Map, Value as Json, json};

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// An attribute's value as plain JSON (ints as numbers, bytes as hex).
pub fn plain(v: &Value) -> Json {
    match v {
        Value::Empty => Json::Null,
        Value::Str(s) => json!(s),
        Value::Bool(b) => json!(b),
        Value::Int(i) => json!(i),
        Value::Double(d) => json!(d),
        Value::Bytes(b) => json!(hex(b)),
        Value::Array(a) => Json::Array(a.iter().map(plain).collect()),
        Value::Map(m) => attrs(m),
    }
}

/// Attributes as a JSON object (the last of a repeated key wins).
pub fn attrs(kv: &[(String, Value)]) -> Json {
    Json::Object(
        kv.iter()
            .map(|(k, v)| (k.clone(), plain(v)))
            .collect::<Map<_, _>>(),
    )
}

/// A span as the canonical JSON the `canonical` webhook, `file`, `stdout` and `s3` write.
pub fn canonical(s: &Span) -> Json {
    let mut j = json!({
        "trace_id": hex(&s.trace_id),
        "span_id": hex(&s.span_id),
        "name": s.name,
        "kind": s.kind,
        "start_time_unix_nano": s.start_ns.to_string(),
        "end_time_unix_nano": s.end_ns.to_string(),
        "duration_ms": s.end_ns.saturating_sub(s.start_ns) as f64 / 1e6,
        "status": { "code": s.status_code, "message": s.status_message },
        "attributes": attrs(&s.attributes),
        "resource": attrs(&s.resource),
        "scope": {
            "name": s.scope.name,
            "version": s.scope.version,
            "attributes": attrs(&s.scope.attributes),
        },
        "trace_state": s.trace_state,
        "flags": s.flags,
        "events": s.events.iter().map(|e| json!({
            "time_unix_nano": e.time_ns.to_string(), "name": e.name, "attributes": attrs(&e.attributes),
        })).collect::<Vec<_>>(),
        "links": s.links.iter().map(|l| json!({
            "trace_id": hex(&l.trace_id), "span_id": hex(&l.span_id), "attributes": attrs(&l.attributes),
        })).collect::<Vec<_>>(),
    });
    if let Some(p) = s.parent_span_id {
        j["parent_span_id"] = hex(&p).into();
    }
    // (set only when present, so plain spans stay as small as before)
    if !s.scope.schema_url.is_empty() {
        j["scope"]["schema_url"] = s.scope.schema_url.clone().into();
    }
    if !s.scope.resource_schema_url.is_empty() {
        j["resource_schema_url"] = s.scope.resource_schema_url.clone().into();
    }
    for (key, n) in [
        ("dropped_attributes_count", s.dropped_attributes),
        ("dropped_events_count", s.dropped_events),
        ("dropped_links_count", s.dropped_links),
    ] {
        if n > 0 {
            j[key] = n.into();
        }
    }
    if s.scope.dropped_attributes > 0 {
        j["scope"]["dropped_attributes_count"] = s.scope.dropped_attributes.into();
    }
    j
}

fn text<'a>(s: &'a Span, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| {
        s.attributes.iter().rev().find_map(|(n, v)| match v {
            Value::Str(t) if n == k && !t.is_empty() => Some(t.as_str()),
            _ => None,
        })
    })
}

fn number(s: &Span, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| {
        s.attributes.iter().rev().find_map(|(n, v)| match v {
            Value::Int(i) if n == k => Some(*i as f64),
            Value::Double(d) if n == k => Some(*d),
            Value::Str(t) if n == k => t.parse().ok(),
            _ => None,
        })
    })
}

/// The GenAI facts of a span, where it has them.
#[derive(Debug, Default, PartialEq)]
pub struct Gen<'a> {
    pub model: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub operation: Option<&'a str>,
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cost: Option<f64>,
    pub input: Option<&'a str>,
    pub output: Option<&'a str>,
    pub user: Option<&'a str>,
}

impl<'a> Gen<'a> {
    pub fn of(s: &'a Span) -> Gen<'a> {
        Gen {
            model: text(
                s,
                &[
                    "gen_ai.response.model",
                    "gen_ai.request.model",
                    "llm.model_name",
                ],
            ),
            provider: text(
                s,
                &["gen_ai.provider.name", "gen_ai.system", "llm.provider"],
            ),
            operation: text(s, &["gen_ai.operation.name"]),
            input_tokens: number(
                s,
                &[
                    "gen_ai.usage.input_tokens",
                    "gen_ai.usage.prompt_tokens",
                    "llm.token_count.prompt",
                ],
            ),
            output_tokens: number(
                s,
                &[
                    "gen_ai.usage.output_tokens",
                    "gen_ai.usage.completion_tokens",
                    "llm.token_count.completion",
                ],
            ),
            cost: number(
                s,
                &[
                    "gen_ai.usage.cost",
                    "gen_ai.usage.cost_usd",
                    "llm.usage.cost",
                    "cost_usd",
                ],
            ),
            input: text(
                s,
                &["gen_ai.prompt", "gen_ai.input.messages", "input.value"],
            ),
            output: text(
                s,
                &[
                    "gen_ai.completion",
                    "gen_ai.output.messages",
                    "output.value",
                ],
            ),
            user: text(s, &["enduser.id", "user.id"]),
        }
    }
}

pub fn is_error(s: &Span) -> bool {
    s.status_code == 2
}

pub fn latency_seconds(s: &Span) -> f64 {
    s.end_ns.saturating_sub(s.start_ns) as f64 / 1e9
}

/// The span in one line, for a chat message: status, operation, model, latency, cost.
pub fn line(s: &Span) -> String {
    let g = Gen::of(s);
    let mut parts = vec![if is_error(s) {
        "ERROR".to_string()
    } else {
        "ok".into()
    }];
    parts.push(g.operation.unwrap_or(&s.name).to_string());
    parts.extend(g.model.map(str::to_string));
    parts.push(format!("{:.2}s", latency_seconds(s)));
    parts.extend(g.cost.map(|c| format!("${c:.4}")));
    if is_error(s) {
        // (a `content: drop` blanks the message: the error's type still says which)
        let exception = || {
            s.events
                .iter()
                .flat_map(|e| &e.attributes)
                .find_map(|(k, v)| match v {
                    Value::Str(t) if k == "exception.type" => Some(t.as_str()),
                    _ => None,
                })
        };
        let why = Some(s.status_message.as_str()).filter(|m| !m.is_empty());
        let why = why.or_else(|| text(s, &["error.type"])).or_else(exception);
        parts.extend(why.map(|w| w.chars().take(200).collect()));
    }
    parts.join(" | ")
}

/// UTC civil time of `secs` since the epoch: (year, month, day, hour, minute, second).
pub fn civil(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400) as u32;
    // (Howard Hinnant's days-to-civil)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `2024-05-01T12:00:00.123456789Z`-style time of `ns` since the epoch; `sep` between date and time.
pub fn timestamp(ns: u64, sep: char, nanos: bool) -> String {
    let (y, mo, d, h, mi, s) = civil((ns / 1_000_000_000) as i64);
    let base = format!("{y:04}-{mo:02}-{d:02}{sep}{h:02}:{mi:02}:{s:02}");
    match (nanos, sep) {
        (true, _) => format!("{base}.{:09}", ns % 1_000_000_000),
        (false, 'T') => format!("{base}.{:03}Z", ns / 1_000_000 % 1000),
        (false, _) => base,
    }
}

pub fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn llm() -> Span {
        Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "chat".into(),
            start_ns: 1_000_000_000,
            end_ns: 2_500_000_000,
            status_code: 2,
            status_message: "rate limited".into(),
            attributes: vec![
                ("gen_ai.request.model".into(), Value::Str("gpt-4o".into())),
                (
                    "gen_ai.response.model".into(),
                    Value::Str("gpt-4o-2024".into()),
                ),
                ("gen_ai.operation.name".into(), Value::Str("chat".into())),
                ("gen_ai.usage.input_tokens".into(), Value::Int(12)),
                ("gen_ai.usage.output_tokens".into(), Value::Double(7.0)),
                ("gen_ai.usage.cost".into(), Value::Double(0.0312)),
                ("enduser.id".into(), Value::Str("u1".into())),
            ],
            ..Span::default()
        }
    }

    /// Why: the GenAI facts a message and an event show come from the attributes an SDK sets.
    #[test]
    fn gen_reads_model_tokens_cost_and_user() {
        let s = llm();
        let g = Gen::of(&s);
        assert_eq!(g.model, Some("gpt-4o-2024"));
        assert_eq!(
            (g.input_tokens, g.output_tokens, g.cost),
            (Some(12.0), Some(7.0), Some(0.0312))
        );
        assert_eq!((g.operation, g.user), (Some("chat"), Some("u1")));
        assert_eq!(Gen::of(&Span::default()), Gen::default());
    }

    #[test]
    fn a_line_says_status_operation_model_latency_cost() {
        assert_eq!(
            line(&llm()),
            "ERROR | chat | gpt-4o-2024 | 1.50s | $0.0312 | rate limited"
        );
        assert_eq!(
            line(&Span {
                name: "x".into(),
                ..Span::default()
            }),
            "ok | x | 0.00s"
        );
    }

    /// Why: an alert says which error even when the destination's transform blanked the status
    /// message (`content: drop`): it falls back to `error.type`, then to the exception's type.
    #[test]
    fn a_line_names_the_error_when_its_message_is_gone() {
        let mut s = llm();
        s.status_message.clear();
        s.events.push(otlp::Event {
            time_ns: 1,
            name: "exception".into(),
            attributes: vec![("exception.type".into(), Value::Str("RateLimitError".into()))],
        });
        assert_eq!(
            line(&s),
            "ERROR | chat | gpt-4o-2024 | 1.50s | $0.0312 | RateLimitError"
        );
        s.attributes
            .push(("error.type".into(), Value::Str("429".into())));
        assert_eq!(
            line(&s),
            "ERROR | chat | gpt-4o-2024 | 1.50s | $0.0312 | 429"
        );
    }

    /// Why: object keys and dates are read by people and by tables: they must be right at the edges.
    #[test]
    fn time_is_civil_utc() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(civil(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(civil(1_709_251_199), (2024, 2, 29, 23, 59, 59));
        assert_eq!(civil(-1), (1969, 12, 31, 23, 59, 59));
        assert_eq!(
            timestamp(1_700_000_000_123_456_789, ' ', true),
            "2023-11-14 22:13:20.123456789"
        );
        assert_eq!(
            timestamp(1_700_000_000_123_456_789, 'T', false),
            "2023-11-14T22:13:20.123Z"
        );
    }

    #[test]
    fn canonical_json_holds_ids_attributes_and_duration() {
        let j = canonical(&llm());
        assert_eq!(j["trace_id"], "01".repeat(16));
        assert_eq!(j["duration_ms"], 1500.0);
        assert_eq!(j["attributes"]["gen_ai.usage.input_tokens"], 12);
        assert!(j.get("parent_span_id").is_none());
    }

    /// Why: the canonical JSON is a destination's whole view of a span, so the scope, trace
    /// state and flags a transform acts on are in it as well.
    #[test]
    fn canonical_json_holds_scope_trace_state_and_flags() {
        let mut sp = llm();
        sp.trace_state = "vendor=1".into();
        sp.flags = 0x101;
        sp.scope.name = "lib".into();
        sp.scope.version = "2.0".into();
        sp.scope.attributes = vec![("k".into(), Value::Str("v".into()))];
        let j = canonical(&sp);
        assert_eq!(j["trace_state"], "vendor=1");
        assert_eq!(j["flags"], 0x101);
        assert_eq!(j["scope"]["name"], "lib");
        assert_eq!(j["scope"]["version"], "2.0");
        assert_eq!(j["scope"]["attributes"]["k"], "v");
    }

    /// Why: the canonical JSON must not lose what the span carried: both schema URLs and the
    /// counts of what the SDK dropped. They appear only when set, so plain spans stay small.
    #[test]
    fn canonical_json_holds_schema_urls_and_drop_counts_when_set() {
        let plain = canonical(&llm());
        for k in [
            "resource_schema_url",
            "dropped_attributes_count",
            "dropped_events_count",
            "dropped_links_count",
        ] {
            assert!(plain.get(k).is_none(), "{k}");
        }
        assert!(plain["scope"].get("schema_url").is_none());
        let mut sp = llm();
        sp.scope.schema_url = "https://s/scope".into();
        sp.scope.resource_schema_url = "https://s/resource".into();
        sp.dropped_attributes = 1;
        sp.dropped_events = 2;
        sp.dropped_links = 3;
        sp.scope.dropped_attributes = 4;
        let j = canonical(&sp);
        assert_eq!(j["scope"]["schema_url"], "https://s/scope");
        assert_eq!(j["resource_schema_url"], "https://s/resource");
        assert_eq!(j["dropped_attributes_count"], 1);
        assert_eq!(j["dropped_events_count"], 2);
        assert_eq!(j["dropped_links_count"], 3);
        assert_eq!(j["scope"]["dropped_attributes_count"], 4);
    }
}
