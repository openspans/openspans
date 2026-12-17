//! Gateway JSON logs as GenAI spans (`POST /ingest/{format}`): LiteLLM's `StandardLoggingPayload`,
//! Kong's `ai-proxy` payload logs, OpenRouter's Broadcast (OTLP JSON), untrace's `TracePayload`,
//! and any JSON object through a field map. Pure: bytes in, spans out, nothing sent.
//! Attributes follow the GenAI semantic conventions (1.37): `gen_ai.operation.name`,
//! `gen_ai.provider.name`, `gen_ai.request.model`, `gen_ai.usage.*_tokens`, `gen_ai.input.messages`.
use otlp::{Span, Value};
use serde_json::Value as Json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const FORMATS: [&str; 5] = ["litellm", "kong", "openrouter", "untrace", "generic"];

/// `body` of `format` as spans: one per record (the body is an object, or an array of them).
/// `fields` is `ingest.json_logs.generic.fields`. The error is the 400's text.
pub fn convert(
    format: &str,
    body: &[u8],
    fields: &BTreeMap<String, String>,
) -> Result<Vec<Span>, String> {
    convert_partial(format, body, fields).map(|(spans, _)| spans)
}

/// As `convert`, and how many spans of the body were refused for a bad id (OpenRouter's body is
/// OTLP/JSON: the others are taken, and the answer names these in `partialSuccess`).
pub fn convert_partial(
    format: &str,
    body: &[u8],
    fields: &BTreeMap<String, String>,
) -> Result<(Vec<Span>, u64), String> {
    if format == "openrouter" {
        return otlp::decode_json::<Span>(body)
            .map(|d| (d.records, d.bad_ids))
            .map_err(str::to_string);
    }
    let one: fn(&Json, &BTreeMap<String, String>) -> Option<Gen> = match format {
        "litellm" => |j, _| litellm(j),
        "kong" => |j, _| kong(j),
        "untrace" => |j, _| untrace(j),
        "generic" => generic,
        f => {
            return Err(format!(
                "no such format {f:?} (one of {})",
                FORMATS.join(", ")
            ));
        }
    };
    let json: Json = serde_json::from_slice(body).map_err(|_| "not JSON".to_string())?;
    let records = match &json {
        Json::Array(a) => a.iter().collect(),
        j => vec![j],
    };
    if records.len() > otlp::MAX_SPANS {
        return Err(otlp::TOO_MANY.into());
    }
    records
        .into_iter()
        .map(|r| {
            one(r, fields)
                .map(Gen::span)
                .ok_or_else(|| format!("a record that is no {format} log"))
        })
        .collect::<Result<Vec<_>, _>>()
        .map(|spans| (spans, 0))
}

/// What every format boils down to.
#[derive(Default)]
struct Gen {
    id: Option<String>,
    trace: Option<String>,
    start_ns: u64,
    end_ns: u64,
    operation: String,
    provider: Option<String>,
    request_model: Option<String>,
    response_model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    input: Option<Json>,
    output: Option<Json>,
    error: Option<(String, String)>,
    service: String,
    attrs: Vec<(String, Value)>,
}

fn id_bytes<const N: usize>(kind: &str, id: Option<&str>) -> [u8; N] {
    let mut out = [0u8; N];
    match id {
        Some(id) => {
            let h = Sha256::digest(format!("{kind}:{id}"));
            out.copy_from_slice(&h[..N]);
        }
        None => out.iter_mut().for_each(|b| *b = rand::random()),
    }
    // (an all-zero id is invalid in OTLP)
    if out == [0; N] {
        out[N - 1] = 1;
    }
    out
}

impl Gen {
    fn span(self) -> Span {
        let model = self.request_model.clone().unwrap_or_default();
        let op = if self.operation.is_empty() {
            "chat"
        } else {
            &self.operation
        };
        let mut a: Vec<(String, Value)> =
            vec![("gen_ai.operation.name".into(), Value::Str(op.into()))];
        let mut put = |k: &str, v: Option<String>| {
            if let Some(v) = v.filter(|v| !v.is_empty()) {
                a.push((k.into(), Value::Str(v)));
            }
        };
        put("gen_ai.provider.name", self.provider);
        put("gen_ai.request.model", self.request_model);
        put("gen_ai.response.model", self.response_model);
        put(
            "gen_ai.input.messages",
            self.input.map(|j| messages(&j, "user")),
        );
        put(
            "gen_ai.output.messages",
            self.output.map(|j| messages(&j, "assistant")),
        );
        if let Some(n) = self.input_tokens {
            a.push(("gen_ai.usage.input_tokens".into(), Value::Int(n)));
        }
        if let Some(n) = self.output_tokens {
            a.push(("gen_ai.usage.output_tokens".into(), Value::Int(n)));
        }
        let (status_code, status_message) = match &self.error {
            Some((ty, msg)) => {
                a.push(("error.type".into(), Value::Str(ty.clone())));
                (2, msg.clone())
            }
            None => (0, String::new()),
        };
        a.extend(self.attrs);
        let (start_ns, end_ns) = match (self.start_ns, self.end_ns) {
            (0, 0) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos() as u64);
                (now, now)
            }
            (s, e) => (s, e.max(s)),
        };
        let id = self.id.as_deref();
        let trace_id = id_bytes::<16>("trace", self.trace.as_deref().or(id));
        Span {
            trace_id,
            span_id: id_bytes::<8>("span", id),
            name: format!("{op} {model}").trim().to_string(),
            kind: 3,
            start_ns,
            end_ns,
            status_code,
            status_message,
            attributes: a,
            resource: vec![("service.name".to_string(), Value::Str(self.service))].into(),
            ..Span::default()
        }
    }
}

// ---- helpers ----

fn s(j: &Json, path: &str) -> Option<String> {
    match at(j, path)? {
        Json::String(s) if !s.is_empty() => Some(s.clone()),
        Json::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn int(j: &Json, path: &str) -> Option<i64> {
    match at(j, path)? {
        Json::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn float(j: &Json, path: &str) -> Option<f64> {
    match at(j, path)? {
        Json::Number(n) => n.as_f64(),
        Json::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `a.b.0.c`: object keys and array indexes; null is none.
fn at<'a>(j: &'a Json, path: &str) -> Option<&'a Json> {
    let mut cur = j;
    for part in path
        .trim_start_matches("$.")
        .split('.')
        .filter(|p| !p.is_empty())
    {
        cur = match cur {
            Json::Object(m) => m.get(part)?,
            Json::Array(a) => a.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    (!cur.is_null()).then_some(cur)
}

/// A time as epoch nanoseconds: seconds (float), milliseconds, microseconds or nanoseconds by its
/// size, or RFC 3339 text.
fn time_ns(j: &Json) -> Option<u64> {
    let from_num = |f: f64| {
        if !f.is_finite() || f < 0.0 {
            return None;
        }
        // (integer arithmetic: a float of nanoseconds holds no more than 53 bits)
        let us = match f {
            // (seconds, milliseconds, microseconds by size; microsecond precision is all a float of seconds has)
            f if f < 1e10 => (f * 1e6).round(),
            f if f < 1e13 => (f * 1e3).round(),
            f if f < 1e16 => f.round(),
            f => return Some(f as u64),
        };
        (us as u64).checked_mul(1000)
    };
    match j {
        Json::Number(n) => from_num(n.as_f64()?),
        Json::String(t) => t
            .trim()
            .parse::<f64>()
            .ok()
            .and_then(from_num)
            .or_else(|| rfc3339_ns(t)),
        _ => None,
    }
}

/// `2025-12-17T10:15:30.5Z` (or with an offset) as epoch nanoseconds.
fn rfc3339_ns(t: &str) -> Option<u64> {
    let t = t.trim();
    // (ASCII only: every slice below is then on a character boundary)
    if !t.is_ascii() {
        return None;
    }
    let num = |x: &str| {
        (!x.is_empty() && x.len() <= 6 && x.bytes().all(|b| b.is_ascii_digit()))
            .then(|| x.parse::<i64>().ok())
            .flatten()
    };
    let (date, rest) = t.split_once(['T', 't', ' '])?;
    let mut d = date.split('-').map(num);
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    if d.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day) || y > 9999 {
        return None;
    }
    let split = rest.find(['Z', 'z', '+', '-']).unwrap_or(rest.len());
    let (clock, zone) = rest.split_at(split);
    let (hms, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut c = hms.split(':').map(num);
    let (h, mi, sec) = (c.next()??, c.next()??, c.next().flatten().unwrap_or(0));
    let offset = match zone {
        "" | "Z" | "z" => 0,
        z => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (oh, om) = z[1..].split_once(':').unwrap_or((&z[1..], "0"));
            sign * (num(oh)? * 3600 + num(om)? * 60)
        }
    };
    // (days from civil, Howard Hinnant's algorithm)
    let (y, mm) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * mm + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset;
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let nanos: u64 = format!("{frac:0<9}")[..9].parse().ok()?;
    u64::try_from(secs)
        .ok()?
        .checked_mul(1_000_000_000)?
        .checked_add(nanos)
}

fn value(j: &Json) -> Option<Value> {
    Some(match j {
        Json::Null => return None,
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Double(n.as_f64().unwrap_or(0.0)), Value::Int),
        Json::String(s) => Value::Str(s.clone()),
        other => Value::Str(other.to_string()),
    })
}

/// The OTel GenAI message form: `[{"role", "parts": [{"type": "text", "content"}]}]` as JSON text.
fn messages(j: &Json, default_role: &str) -> String {
    fn text(c: &Json) -> Vec<Json> {
        match c {
            Json::String(t) => vec![serde_json::json!({"type": "text", "content": t})],
            Json::Array(parts) => parts
                .iter()
                .map(|p| match p.get("text").or_else(|| p.get("content")) {
                    Some(Json::String(t)) => serde_json::json!({"type": "text", "content": t}),
                    _ => p.clone(),
                })
                .collect(),
            Json::Null => vec![],
            other => vec![serde_json::json!({"type": "text", "content": other.to_string()})],
        }
    }
    fn one(m: &Json, default_role: &str) -> Json {
        let role = m.get("role").and_then(Json::as_str).unwrap_or(default_role);
        let mut o = serde_json::json!({"role": role, "parts": text(m.get("content").unwrap_or(&Json::Null))});
        if let Some(f) = m.get("finish_reason").filter(|f| !f.is_null()) {
            o["finish_reason"] = f.clone();
        }
        o
    }
    let list: Vec<Json> = match j {
        Json::String(t) => vec![one(&serde_json::json!({"content": t}), default_role)],
        Json::Array(a) => a
            .iter()
            .map(|m| match m {
                Json::String(_) => one(&serde_json::json!({"content": m}), default_role),
                m => one(m, default_role),
            })
            .collect(),
        Json::Object(o) if o.get("messages").is_some_and(Json::is_array) => {
            return messages(&o["messages"], default_role);
        }
        Json::Object(o) => match o.get("choices").and_then(Json::as_array) {
            Some(cs) => cs
                .iter()
                .map(|c| {
                    let mut m = one(c.get("message").unwrap_or(c), default_role);
                    if let Some(f) = c.get("finish_reason").filter(|f| !f.is_null()) {
                        m["finish_reason"] = f.clone();
                    }
                    m
                })
                .collect(),
            None => vec![one(j, default_role)],
        },
        _ => vec![],
    };
    Json::Array(list).to_string()
}

/// Kong logs a payload as JSON text; others as JSON.
fn parsed(j: &Json) -> Json {
    match j {
        Json::String(t) => serde_json::from_str(t).unwrap_or_else(|_| j.clone()),
        j => j.clone(),
    }
}

fn nonempty(j: Option<&Json>) -> Option<Json> {
    j.filter(|j| {
        !j.is_null()
            && j.as_array().is_none_or(|a| !a.is_empty())
            && j.as_object().is_none_or(|o| !o.is_empty())
    })
    .cloned()
}

// ---- formats ----

fn litellm(j: &Json) -> Option<Gen> {
    j.as_object()?;
    let call = s(j, "call_type").unwrap_or_default();
    let operation = match call.trim_start_matches('a') {
        c if c.contains("embedding") => "embeddings",
        c if c.contains("text_completion") => "text_completion",
        _ => "chat",
    };
    let model = s(j, "model");
    let provider = s(j, "custom_llm_provider").or_else(|| {
        model
            .as_deref()?
            .split_once('/')
            .map(|(p, _)| p.to_string())
    });
    let failed = s(j, "status").is_some_and(|s| s == "failure");
    let error = failed.then(|| {
        (
            s(j, "error_information.error_class").unwrap_or_else(|| "_OTHER".into()),
            s(j, "error_str")
                .or_else(|| s(j, "error_information.error_message"))
                .unwrap_or_default(),
        )
    });
    let mut attrs = vec![];
    let mut put = |k: &str, v: Option<Value>| attrs.extend(v.map(|v| (k.to_string(), v)));
    put(
        "gen_ai.usage.cost",
        float(j, "response_cost").map(Value::Double),
    );
    put(
        "gen_ai.conversation.id",
        s(j, "metadata.session_id").map(Value::Str),
    );
    put("user.id", s(j, "end_user").map(Value::Str));
    put(
        "litellm.call_type",
        (!call.is_empty()).then(|| Value::Str(call.clone())),
    );
    put("litellm.model_group", s(j, "model_group").map(Value::Str));
    put("litellm.cache_hit", at(j, "cache_hit").and_then(value));
    put(
        "litellm.team",
        s(j, "metadata.user_api_key_team_alias").map(Value::Str),
    );
    put(
        "litellm.request_tags",
        nonempty(at(j, "request_tags")).map(|t| Value::Str(t.to_string())),
    );
    Some(Gen {
        id: s(j, "id"),
        trace: s(j, "trace_id"),
        start_ns: at(j, "startTime").and_then(time_ns).unwrap_or(0),
        end_ns: at(j, "endTime").and_then(time_ns).unwrap_or(0),
        operation: operation.into(),
        provider,
        response_model: s(j, "response.model").or_else(|| model.clone()),
        request_model: model,
        input_tokens: int(j, "prompt_tokens"),
        output_tokens: int(j, "completion_tokens"),
        input: nonempty(at(j, "messages")),
        output: nonempty(at(j, "response")),
        error,
        service: "litellm".into(),
        attrs,
    })
}

fn kong(j: &Json) -> Option<Gen> {
    let ai = at(j, "ai")?.as_object()?;
    // (one entry per ai plugin: `proxy`, or the plugin's name)
    let p = ai
        .get("proxy")
        .or_else(|| ai.values().find(|v| v.get("meta").is_some()))?;
    let start = at(j, "started_at").and_then(time_ns).unwrap_or(0);
    let latency_ms = float(j, "latencies.request").unwrap_or(0.0);
    let status = int(j, "response.status").unwrap_or(200);
    let mut attrs = vec![];
    if let Some(c) = float(p, "usage.cost") {
        attrs.push(("gen_ai.usage.cost".to_string(), Value::Double(c)));
    }
    for (k, path) in [
        ("kong.service", "service.name"),
        ("kong.route", "route.name"),
    ] {
        attrs.extend(s(j, path).map(|v| (k.to_string(), Value::Str(v))));
    }
    attrs.push(("http.response.status_code".into(), Value::Int(status)));
    Some(Gen {
        id: s(j, "request.id").or_else(|| s(j, "request_id")),
        start_ns: start,
        end_ns: start.saturating_add((latency_ms * 1e6) as u64),
        operation: "chat".into(),
        provider: s(p, "meta.provider_name"),
        request_model: s(p, "meta.request_model"),
        response_model: s(p, "meta.response_model"),
        input_tokens: int(p, "usage.prompt_tokens"),
        output_tokens: int(p, "usage.completion_tokens"),
        input: nonempty(at(p, "payload.request").map(parsed).as_ref()),
        output: nonempty(at(p, "payload.response").map(parsed).as_ref()),
        error: (status >= 400).then(|| (status.to_string(), format!("HTTP {status}"))),
        service: s(j, "service.name").unwrap_or_else(|| "kong".into()),
        attrs,
        ..Gen::default()
    })
}

fn untrace(j: &Json) -> Option<Gen> {
    let t = at(j, "trace")?;
    let tokens = |keys: [&str; 2]| {
        keys.iter()
            .find_map(|k| int(t, &format!("metrics.tokens.{k}")))
    };
    let latency_ns = (float(t, "metrics.latency").unwrap_or(0.0) * 1e6) as u64;
    let end = at(j, "timestamp").and_then(time_ns).unwrap_or(0);
    let mut attrs = vec![];
    attrs.extend(
        float(t, "metrics.cost").map(|c| ("gen_ai.usage.cost".to_string(), Value::Double(c))),
    );
    if let Some(Json::Object(m)) = at(t, "metadata") {
        attrs.extend(
            m.iter()
                .filter_map(|(k, v)| Some((format!("untrace.metadata.{k}"), value(v)?))),
        );
    }
    let error = at(t, "error").map(|e| match e {
        Json::String(m) => ("_OTHER".to_string(), m.clone()),
        e => (
            s(e, "type")
                .or_else(|| s(e, "name"))
                .unwrap_or_else(|| "_OTHER".into()),
            s(e, "message").unwrap_or_default(),
        ),
    });
    Some(Gen {
        id: s(j, "id"),
        // (the payload's timestamp is when it was sent: after the call)
        start_ns: end.saturating_sub(latency_ns),
        end_ns: end,
        operation: s(t, "operation").unwrap_or_else(|| "chat".into()),
        provider: s(t, "provider"),
        response_model: s(t, "model"),
        request_model: s(t, "model"),
        input_tokens: tokens(["input", "prompt"]),
        output_tokens: tokens(["output", "completion"]),
        input: nonempty(at(t, "input")),
        output: nonempty(at(t, "output")),
        error,
        service: s(j, "service").unwrap_or_else(|| "untrace".into()),
        attrs,
        ..Gen::default()
    })
}

/// `fields` maps a target (`id`, `trace_id`, `timestamp`, `end_timestamp`, `duration_ms`,
/// `operation`, `provider`, `request_model`, `response_model`, `input_tokens`, `output_tokens`,
/// `input`, `output`, `error`, `service`) or any other name (an attribute of that name) to a
/// dotted path in the record.
fn generic(j: &Json, fields: &BTreeMap<String, String>) -> Option<Gen> {
    j.as_object()?;
    let get = |t: &str| fields.get(t).and_then(|p| at(j, p));
    let text = |t: &str| {
        get(t).and_then(|v| match v {
            Json::String(s) if !s.is_empty() => Some(s.clone()),
            Json::Number(n) => Some(n.to_string()),
            _ => None,
        })
    };
    let start = get("timestamp").and_then(time_ns).unwrap_or(0);
    let end = match (
        get("end_timestamp").and_then(time_ns),
        get("duration_ms").and_then(|v| v.as_f64()),
    ) {
        (Some(e), _) => e,
        (None, Some(ms)) => start.saturating_add((ms * 1e6) as u64),
        _ => start,
    };
    const KNOWN: [&str; 15] = [
        "id",
        "trace_id",
        "timestamp",
        "end_timestamp",
        "duration_ms",
        "operation",
        "provider",
        "request_model",
        "response_model",
        "input_tokens",
        "output_tokens",
        "input",
        "output",
        "error",
        "service",
    ];
    let attrs = fields
        .iter()
        .filter(|(k, _)| !KNOWN.contains(&k.as_str()))
        .filter_map(|(k, p)| Some((k.clone(), value(at(j, p)?)?)))
        .collect();
    Some(Gen {
        id: text("id"),
        trace: text("trace_id"),
        start_ns: start,
        end_ns: end,
        operation: text("operation").unwrap_or_else(|| "chat".into()),
        provider: text("provider"),
        request_model: text("request_model"),
        response_model: text("response_model").or_else(|| text("request_model")),
        input_tokens: get("input_tokens").and_then(|v| v.as_i64()),
        output_tokens: get("output_tokens").and_then(|v| v.as_i64()),
        input: get("input").cloned(),
        output: get("output").cloned(),
        error: text("error").map(|m| ("_OTHER".to_string(), m)),
        service: text("service").unwrap_or_else(|| "generic".into()),
        attrs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const LITELLM: &str = include_str!("../../../tests/fixtures/json_logs/litellm.json");
    const LITELLM_FAIL: &str =
        include_str!("../../../tests/fixtures/json_logs/litellm_failure.json");
    const KONG: &str = include_str!("../../../tests/fixtures/json_logs/kong.json");
    const UNTRACE: &str = include_str!("../../../tests/fixtures/json_logs/untrace.json");
    const OPENROUTER: &str = include_str!("../../../tests/fixtures/json_logs/openrouter.json");
    const GENERIC: &str = include_str!("../../../tests/fixtures/json_logs/generic.json");

    fn attr<'a>(s: &'a Span, k: &str) -> Option<&'a Value> {
        s.attributes.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    fn st(s: &Span, k: &str) -> String {
        match attr(s, k) {
            Some(Value::Str(v)) => v.clone(),
            other => panic!("{k}: {other:?}"),
        }
    }
    fn one(format: &str, body: &str) -> Span {
        let mut v = convert(format, body.as_bytes(), &BTreeMap::new()).unwrap();
        assert_eq!(v.len(), 1);
        v.remove(0)
    }

    /// Why: LiteLLM's callback is the most common source; every GenAI attribute lands where a backend reads it.
    #[test]
    fn a_litellm_payload_becomes_a_genai_span() {
        let s = one("litellm", LITELLM);
        assert_eq!(s.name, "chat gpt-4o-mini");
        assert_eq!(st(&s, "gen_ai.operation.name"), "chat");
        assert_eq!(st(&s, "gen_ai.provider.name"), "openai");
        assert_eq!(st(&s, "gen_ai.request.model"), "gpt-4o-mini");
        assert_eq!(st(&s, "gen_ai.response.model"), "gpt-4o-mini-2024-07-18");
        assert_eq!(attr(&s, "gen_ai.usage.input_tokens"), Some(&Value::Int(29)));
        assert_eq!(
            attr(&s, "gen_ai.usage.output_tokens"),
            Some(&Value::Int(12))
        );
        assert_eq!(st(&s, "gen_ai.conversation.id"), "sess-77");
        assert_eq!(
            (s.start_ns, s.end_ns),
            (1_766_000_000_250_000_000, 1_766_000_001_750_000_000)
        );
        assert_eq!(s.status_code, 0);
        let input: Json = serde_json::from_str(&st(&s, "gen_ai.input.messages")).unwrap();
        assert_eq!(input[1]["role"], "user");
        assert!(
            input[1]["parts"][0]["content"]
                .as_str()
                .unwrap()
                .contains("capital of France")
        );
        let output: Json = serde_json::from_str(&st(&s, "gen_ai.output.messages")).unwrap();
        assert_eq!(output[0]["parts"][0]["content"], "Paris.");
        assert_eq!(output[0]["finish_reason"], "stop");
    }

    /// Why: a failed call is an error span with its class, an array is many spans, embeddings are not chat.
    #[test]
    fn litellm_failures_arrays_and_embeddings_are_told_apart() {
        let v = convert("litellm", LITELLM_FAIL.as_bytes(), &BTreeMap::new()).unwrap();
        assert_eq!(v.len(), 2);
        assert_eq!(
            (v[0].status_code, v[0].status_message.as_str()),
            (2, "rate limited")
        );
        assert_eq!(st(&v[0], "error.type"), "RateLimitError");
        assert_eq!(st(&v[1], "gen_ai.operation.name"), "embeddings");
        assert_eq!(v[1].status_code, 0);
    }

    /// Why: a record with an id is the same span every time (a retried webhook upserts), one without gets fresh ids.
    #[test]
    fn ids_follow_the_record_id_when_there_is_one() {
        let (a, b) = (one("litellm", LITELLM), one("litellm", LITELLM));
        assert_eq!((a.trace_id, a.span_id), (b.trace_id, b.span_id));
        assert_ne!(a.trace_id[..8], a.span_id);
        let anon = r#"{"model": "m", "status": "success"}"#;
        let (c, d) = (one("litellm", anon), one("litellm", anon));
        assert_ne!(c.span_id, d.span_id);
        assert!(c.trace_id != [0; 16] && c.span_id != [0; 8]);
    }

    /// Why: Kong logs its payloads as JSON text; the span still carries them as messages, with tokens and cost.
    #[test]
    fn a_kong_ai_proxy_log_becomes_a_genai_span() {
        let s = one("kong", KONG);
        assert_eq!(st(&s, "gen_ai.provider.name"), "openai");
        assert_eq!(st(&s, "gen_ai.request.model"), "gpt-4o");
        assert_eq!(st(&s, "gen_ai.response.model"), "gpt-4o-2024-08-06");
        assert_eq!(
            attr(&s, "gen_ai.usage.input_tokens"),
            Some(&Value::Int(120))
        );
        assert_eq!(attr(&s, "gen_ai.usage.cost"), Some(&Value::Double(0.0021)));
        assert_eq!(
            (s.start_ns, s.end_ns),
            (1_766_000_300_000_000_000, 1_766_000_300_950_000_000)
        );
        assert!(st(&s, "gen_ai.input.messages").contains("refund policy"));
        assert!(st(&s, "gen_ai.output.messages").contains("Refunds within 30 days."));
        assert_eq!(s.resource[0].1, Value::Str("llm-service".into()));
        assert_eq!(
            convert("kong", br#"{"request": {}}"#, &BTreeMap::new()).unwrap_err(),
            "a record that is no kong log"
        );
    }

    /// Why: untrace users move over by pointing the same payload at the router.
    #[test]
    fn an_untrace_payload_becomes_a_genai_span() {
        let s = one("untrace", UNTRACE);
        assert_eq!(st(&s, "gen_ai.request.model"), "claude-3-5-sonnet");
        assert_eq!(st(&s, "gen_ai.provider.name"), "anthropic");
        assert_eq!(attr(&s, "gen_ai.usage.output_tokens"), Some(&Value::Int(7)));
        assert_eq!(s.end_ns, 1_765_966_530_500_000_000);
        assert_eq!(s.end_ns - s.start_ns, 1_200_000_000);
        assert_eq!(
            attr(&s, "untrace.metadata.customer_tier"),
            Some(&Value::Str("gold".into()))
        );
        assert_eq!(s.resource[0].1, Value::Str("support-bot".into()));
        let errored = UNTRACE.replace(
            "\"error\": null",
            "\"error\": {\"type\": \"Timeout\", \"message\": \"slow\"}",
        );
        let e = one("untrace", &errored);
        assert_eq!(
            (e.status_code, st(&e, "error.type").as_str()),
            (2, "Timeout")
        );
    }

    /// Why: OpenRouter's webhook is OTLP JSON already; it is read as such, and damage is a 400.
    #[test]
    fn an_openrouter_broadcast_is_otlp_json() {
        let s = one("openrouter", OPENROUTER);
        assert_eq!(s.name, "chat openai/gpt-4o");
        assert!(convert("openrouter", b"{", &BTreeMap::new()).is_err());
    }

    /// Why: any other gateway maps its fields in config, with no code.
    #[test]
    fn a_generic_record_follows_the_configured_field_map() {
        let fields: BTreeMap<String, String> = [
            ("id", "request_id"),
            ("timestamp", "when"),
            ("duration_ms", "took_ms"),
            ("provider", "llm.vendor"),
            ("request_model", "llm.model"),
            ("input_tokens", "llm.usage.in"),
            ("output_tokens", "llm.usage.out"),
            ("input", "prompt"),
            ("output", "completion"),
            ("team", "team"),
        ]
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .into();
        let s = convert("generic", GENERIC.as_bytes(), &fields)
            .unwrap()
            .remove(0);
        assert_eq!(st(&s, "gen_ai.provider.name"), "mistral");
        assert_eq!(attr(&s, "gen_ai.usage.input_tokens"), Some(&Value::Int(40)));
        assert_eq!(st(&s, "team"), "growth");
        assert_eq!(s.end_ns - s.start_ns, 450_000_000);
        assert_eq!(s.start_ns, 1_765_965_600_000_000_000);
        assert!(st(&s, "gen_ai.output.messages").contains("bonjour"));
    }

    /// Why: an unknown format or a body that is no JSON is a 400 with a reason, not a panic.
    #[test]
    fn unknown_formats_and_damaged_bodies_are_refused() {
        let none = BTreeMap::new();
        assert!(
            convert("nope", b"{}", &none)
                .unwrap_err()
                .contains("one of litellm")
        );
        assert_eq!(convert("litellm", b"[1", &none).unwrap_err(), "not JSON");
        assert!(convert("litellm", b"[1]", &none).is_err());
        assert!(convert("litellm", b"[]", &none).unwrap().is_empty());
    }

    /// Why: RFC 3339 times arrive with offsets and fractions, and epochs in four units.
    #[test]
    fn times_are_read_in_every_form_a_gateway_sends() {
        let want = 1_765_966_530_500_000_000u64;
        for t in [
            serde_json::json!("2025-12-17T10:15:30.5Z"),
            serde_json::json!("2025-12-17T12:15:30.5+02:00"),
            serde_json::json!(1_765_966_530.5),
            serde_json::json!(1_765_966_530_500u64),
            serde_json::json!(1_765_966_530_500_000u64),
            serde_json::json!(want),
            serde_json::json!("1765966530.5"),
        ] {
            assert_eq!(time_ns(&t), Some(want), "{t}");
        }
        assert_eq!(time_ns(&serde_json::json!("yesterday")), None);
        assert_eq!(time_ns(&serde_json::json!("2025-13-01T00:00:00Z")), None);
    }

    #[test]
    fn hostile_times_are_refused_or_clamped() {
        for t in [
            "2025-12-17T10:15:30.\u{0661}Z",
            "2025-12-17T10:15:30\u{20ac}+02:00",
            "9999999999999999-12-17T10:15:30Z",
            "2025-12-17T99999999999999:15:30Z",
            "2025-12-17T10:15:30.5+\u{0661}:00",
        ] {
            assert_eq!(time_ns(&serde_json::json!(t)), None, "{t}");
        }
        let j = serde_json::json!({"timestamp": u64::MAX, "duration_ms": 1e300});
        let _ = convert("generic", j.to_string().as_bytes(), &BTreeMap::new());
    }

    proptest! {
        /// Why: a converter is a trust boundary; no input makes it panic.
        #[test]
        fn no_input_panics(body in proptest::collection::vec(any::<u8>(), 0..300), f in 0usize..5) {
            let _ = convert(FORMATS[f], &body, &BTreeMap::new());
        }

        /// Why: attacker-chosen times and latencies (non-ASCII, huge, signed) never panic.
        #[test]
        fn no_time_or_latency_panics(t in "\\PC{0,40}", n in any::<f64>(), big in any::<u64>(), f in 0usize..4) {
            let _ = time_ns(&serde_json::json!(t));
            let _ = rfc3339_ns(&t);
            let j = serde_json::json!({"timestamp": t, "end_timestamp": big, "duration_ms": n, "started_at": big, "startTime": t,
                "latencies": {"request": n}, "ai": {"proxy": {"meta": {}}}, "trace": {"metrics": {"latency": n}}});
            let _ = convert(FORMATS[f], j.to_string().as_bytes(), &BTreeMap::new());
        }

        #[test]
        fn no_json_value_panics(n in any::<i64>(), t in "[ -~]{0,20}", f in 0usize..4) {
            let j = serde_json::json!({"startTime": n, "model": t, "prompt_tokens": t, "ai": {"proxy": {"meta": {"request_model": t}}}, "trace": {"metrics": {"tokens": n}}, "timestamp": t});
            let _ = convert(FORMATS[f], j.to_string().as_bytes(), &BTreeMap::new());
        }
    }
}
