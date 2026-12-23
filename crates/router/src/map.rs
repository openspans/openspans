//! A destination's dialect: `map:` on a destination rewrites each GenAI span into the
//! attribute names one reader understands. A mapping is a pure function of the span (it keeps
//! every attribute it does not convert) plus a filter (`genai_only` drops what is not GenAI).
//! It runs after the route's transforms, so it only reshapes what those left.
//!
//! What a mapping claims, and so keeps: the operation, provider (where the dialect has a
//! place for it), models, token counts, cost, conversation id, each message's role, text, tool
//! calls (id, name, arguments) and tool results, and a tool span's arguments and result.
//! A message's other parts (an image, reasoning, a call in Bedrock's or Gemini's shape) go along
//! as the source's JSON, and an input or output that is not messages moves whole or stays. So does
//! a source that says more than the messages written. What it does not keep: a message's other
//! fields, `name` and `finish_reason` among them (docs/routing.md).
use otlp::{Event, Span, Value};
use serde::{Deserialize, Serialize, de::IgnoredAny};
use serde_json::json;

use crate::normalize::{
    EVENTS, GenAi, Json, Msg, ToolCall, attr, event_msgs, has_more, input_messages, json_text,
    msgs_in, output_messages, sources, to_json,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub enum Mapping {
    /// As received.
    #[default]
    #[serde(rename = "none")]
    None,
    /// GenAI semconv ≥ 1.37: `gen_ai.input.messages` and `gen_ai.output.messages`.
    #[serde(rename = "genai_1_37")]
    Genai137,
    /// GenAI semconv ≤ 1.36: `gen_ai.prompt.N.*`, `gen_ai.completion.N.*` and message events.
    #[serde(rename = "genai_legacy")]
    GenaiLegacy,
    /// Arize OpenInference: `llm.*`, `input.value`, `openinference.span.kind`.
    #[serde(rename = "openinference")]
    OpenInference,
    /// Langfuse's OTel attributes: `langfuse.observation.*` and `langfuse.trace.*`.
    #[serde(rename = "langfuse")]
    Langfuse,
    /// Only the spans that are part of an LLM call or an agent's work.
    #[serde(rename = "genai_only")]
    GenaiOnly,
}

fn put(span: &mut Span, k: &str, v: Value) {
    match span.attributes.iter_mut().find(|(n, _)| n == k) {
        Some((_, old)) => *old = v,
        None => span.attributes.push((k.into(), v)),
    }
}

fn put_new(span: &mut Span, k: &str, v: Value) {
    if !span.attributes.iter().any(|(n, _)| n == k) {
        span.attributes.push((k.into(), v));
    }
}

fn str_attr(span: &mut Span, k: &str, v: &Option<String>) {
    if let Some(v) = v {
        put_new(span, k, Value::Str(v.clone()));
    }
}

fn int_attr(span: &mut Span, k: &str, v: Option<f64>) {
    if let Some(v) = v {
        put_new(span, k, Value::Int(v as i64));
    }
}

/// Whether attribute `k` is `name`, or an item of the list flattened under it (`name.0.role`).
fn holds(k: &str, name: &str) -> bool {
    k.strip_prefix(name).is_some_and(|rest| {
        rest.is_empty()
            || (rest.strip_prefix('.')).is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
    })
}

fn has(span: &Span, name: &str) -> bool {
    span.attributes.iter().any(|(k, _)| holds(k, name))
}

/// Whether `written` says all that `read` does, in order. (The AI SDK has a message's text in one
/// source and its calls in another, so `read` may lack a field.)
fn says(written: &[Msg], read: &[Msg]) -> bool {
    let mut written = written.iter();
    read.iter().all(|r| {
        written.any(|w| {
            w.role == r.role
                && (r.text.is_empty() || w.text == r.text)
                && (r.calls.is_empty() || w.calls == r.calls)
                && (r.answers.is_none() || w.answers == r.answers)
                && (r.other.is_empty() || w.other == r.other)
        })
    })
}

/// Removes the sources that say nothing but the messages `written`, except `keep`.
fn strip(span: &mut Span, input: bool, written: &[Msg], keep: Option<&str>) {
    let mut gone = sources(input).to_vec();
    gone.retain(|n| {
        let read = msgs_in(span, n, input);
        keep != Some(n) && !read.is_empty() && says(written, &read) && !has_more(span, n)
    });
    (span.attributes).retain(|(k, _)| !gone.iter().any(|n| holds(k, n)));
    (span.events).retain(|e| !gone.contains(&EVENTS) || event_msgs(e, input).is_empty());
}

fn json_str(j: Json) -> Value {
    Value::Str(j.to_string())
}

/// Writes one side in the dialect that keeps messages in `name`, unless it is there already.
/// What is not messages (a tool's arguments or result, an agent's input) moves as it is to
/// `raw`, where the dialect has a place for it, or stays.
fn side(
    span: &mut Span,
    input: bool,
    msgs: &[Msg],
    name: &str,
    raw: Option<&str>,
    write: impl FnOnce(&mut Span, &str, &[Msg]),
) {
    if has(span, name) {
        return;
    }
    if !msgs.is_empty() {
        strip(span, input, msgs, raw);
        return write(span, name, msgs);
    }
    let Some(raw) = raw.filter(|r| !has(span, r)) else {
        return;
    };
    let from = if input {
        [
            "gen_ai.tool.call.arguments",
            "ai.toolCall.args",
            "input.value",
            "langfuse.observation.input",
            "traceloop.entity.input",
        ]
    } else {
        [
            "gen_ai.tool.call.result",
            "ai.toolCall.result",
            "output.value",
            "langfuse.observation.output",
            "traceloop.entity.output",
        ]
    };
    let kv = &mut span.attributes;
    if let Some(at) = (from.iter()).find_map(|n| kv.iter().position(|(k, _)| k == n)) {
        let (k, v) = &mut kv[at];
        *k = raw.into();
        if matches!(v, Value::Array(_) | Value::Map(_)) {
            *v = json_str(to_json(v));
        }
        return;
    }
    // (Strands Agents writes them as events, which stay: they also hold the call's id)
    if let [m] = &msgs_in(span, EVENTS, input)[..] {
        put(span, raw, Value::Str(json_text(&content(m))));
    }
}

/// A message's content: its text, or a list of parts when it holds more than text.
fn content(m: &Msg) -> Json {
    if m.other.is_empty() {
        return m.text.as_str().into();
    }
    let text = (!m.text.is_empty()).then(|| json!({"type": "text", "text": m.text}));
    text.into_iter().chain(m.other.iter().cloned()).collect()
}

/// A JSON object without the keys that have no value: to Langfuse, a call whose `id` is null is
/// not a call.
fn object(mut j: Json) -> Json {
    if let Json::Object(o) = &mut j {
        o.retain(|_, v| !v.is_null());
    }
    j
}

/// A message as OpenAI's chat API has it, where Langfuse finds the tool calls.
fn chat(m: &Msg) -> Json {
    let call = |c: &ToolCall| {
        let function = object(json!({"name": c.name, "arguments": c.args}));
        object(json!({"id": c.id, "type": "function", "function": function}))
    };
    let calls = (!m.calls.is_empty()).then(|| m.calls.iter().map(call).collect::<Json>());
    object(json!({
        "role": m.role,
        "content": content(m),
        "tool_calls": calls,
        "tool_call_id": m.answers,
    }))
}

/// A message as GenAI semconv ≥ 1.37 has it.
fn semconv(m: &Msg) -> Json {
    let text = match &m.answers {
        Some(id) => Some(json!({"type": "tool_call_response", "id": id, "response": m.text})),
        None => (!m.text.is_empty()).then(|| json!({"type": "text", "content": m.text})),
    };
    let calls = (m.calls.iter()).map(|c| {
        object(json!({"type": "tool_call", "id": c.id, "name": c.name, "arguments": c.args}))
    });
    let parts = text.into_iter().chain(calls).chain(m.other.iter().cloned());
    json!({"role": m.role, "parts": parts.collect::<Json>()})
}

/// A message as OpenLLMetry flattens it to attributes.
fn traceloop(m: &Msg) -> Json {
    let call = |c: &ToolCall| json!({"id": c.id, "name": c.name, "arguments": c.args});
    json!({
        "role": m.role,
        "content": json_text(&content(m)),
        "tool_calls": m.calls.iter().map(call).collect::<Json>(),
        "tool_call_id": m.answers,
    })
}

/// A message as OpenInference flattens it to attributes; a part it has no name for goes under
/// `contents` as its type and its JSON, which is what its own instrumentations do.
fn arize(m: &Msg) -> Json {
    let call = |c: &ToolCall| json!({"tool_call": {"id": c.id, "function": {"name": c.name, "arguments": c.args}}});
    let other = |p: &Json| {
        let kind = p.get("type").and_then(Json::as_str).unwrap_or("unknown");
        json!({"message_content": {"type": kind, "text": p.to_string()}})
    };
    json!({"message": {
        "role": m.role,
        "content": m.text,
        "contents": m.other.iter().map(other).collect::<Json>(),
        "tool_calls": m.calls.iter().map(call).collect::<Json>(),
        "tool_call_id": m.answers,
    }})
}

/// Writes the texts in `j` as attributes named by their path under `at`.
fn flatten(span: &mut Span, at: &str, j: &Json) {
    match j {
        Json::Array(a) => {
            for (i, v) in a.iter().enumerate() {
                flatten(span, &format!("{at}.{i}"), v);
            }
        }
        Json::Object(o) => {
            for (k, v) in o {
                flatten(span, &format!("{at}.{k}"), v);
            }
        }
        Json::String(s) => span.attributes.push((at.into(), Value::Str(s.clone()))),
        _ => {}
    }
}

fn message_event(name: &str, time_ns: u64, attrs: Vec<(String, Value)>) -> Event {
    Event {
        time_ns,
        name: name.into(),
        attributes: attrs,
    }
}

fn genai_1_37(span: &mut Span, v: &GenAi, inp: &[Msg], out: &[Msg]) {
    let list = |s: &mut Span, name: &str, m: &[Msg]| {
        put(s, name, json_str(m.iter().map(semconv).collect()))
    };
    let tool = v.operation.as_deref() == Some("execute_tool");
    let (input, output) = ("gen_ai.input.messages", "gen_ai.output.messages");
    let args = tool.then_some("gen_ai.tool.call.arguments");
    let result = tool.then_some("gen_ai.tool.call.result");
    side(span, true, inp, input, args, list);
    side(span, false, out, output, result, list);
    str_attr(span, "gen_ai.operation.name", &v.operation);
    str_attr(span, "gen_ai.provider.name", &v.provider);
    // (the name before 1.37, which Raindrop still reads to tell an LLM call)
    str_attr(span, "gen_ai.system", &v.provider);
    str_attr(span, "gen_ai.request.model", &v.request_model);
    str_attr(span, "gen_ai.response.model", &v.response_model);
    int_attr(span, "gen_ai.usage.input_tokens", v.input_tokens);
    int_attr(span, "gen_ai.usage.output_tokens", v.output_tokens);
    int_attr(
        span,
        "gen_ai.usage.cache_read.input_tokens",
        v.cache_read_tokens,
    );
    int_attr(
        span,
        "gen_ai.usage.cache_creation.input_tokens",
        v.cache_write_tokens,
    );
    if let Some(c) = v.cost_usd {
        put_new(span, "gen_ai.usage.cost", Value::Double(c));
    }
    str_attr(span, "gen_ai.conversation.id", &v.conversation_id);
    str_attr(span, "gen_ai.agent.name", &v.agent_name);
    str_attr(span, "gen_ai.tool.name", &v.tool_name);
}

fn genai_legacy(span: &mut Span, v: &GenAi, inp: &[Msg], out: &[Msg]) {
    let (start, end) = (span.start_ns, span.end_ns);
    side(span, true, inp, "gen_ai.prompt", None, |s, name, m| {
        flatten(s, name, &m.iter().map(traceloop).collect());
        for x in m {
            let mut attrs = vec![("content".into(), Value::Str(json_text(&content(x))))];
            if !x.calls.is_empty() {
                attrs.push(("tool_calls".into(), json_str(chat(x)["tool_calls"].take())));
            }
            if let Some(id) = &x.answers {
                attrs.push(("id".into(), Value::Str(id.clone())));
            }
            let name = format!("gen_ai.{}.message", x.role);
            s.events.push(message_event(&name, start, attrs));
        }
    });
    side(span, false, out, "gen_ai.completion", None, |s, name, m| {
        flatten(s, name, &m.iter().map(traceloop).collect());
        for (i, x) in m.iter().enumerate() {
            s.events.push(message_event(
                "gen_ai.choice",
                end,
                vec![
                    ("index".into(), Value::Int(i as i64)),
                    ("message".into(), json_str(chat(x))),
                ],
            ));
        }
    });
    str_attr(span, "gen_ai.operation.name", &v.operation);
    str_attr(span, "gen_ai.system", &v.provider);
    str_attr(span, "gen_ai.request.model", &v.request_model);
    str_attr(span, "gen_ai.response.model", &v.response_model);
    int_attr(span, "gen_ai.usage.input_tokens", v.input_tokens);
    int_attr(span, "gen_ai.usage.output_tokens", v.output_tokens);
    int_attr(span, "gen_ai.usage.prompt_tokens", v.input_tokens);
    int_attr(span, "gen_ai.usage.completion_tokens", v.output_tokens);
    int_attr(
        span,
        "gen_ai.usage.cache_read_input_tokens",
        v.cache_read_tokens,
    );
    int_attr(
        span,
        "gen_ai.usage.cache_creation_input_tokens",
        v.cache_write_tokens,
    );
    if let Some(c) = v.cost_usd {
        put_new(span, "gen_ai.usage.cost", Value::Double(c));
    }
    str_attr(span, "session.id", &v.conversation_id);
    str_attr(span, "gen_ai.agent.name", &v.agent_name);
    str_attr(span, "gen_ai.tool.name", &v.tool_name);
}

fn openinference(span: &mut Span, v: &GenAi, inp: &[Msg], out: &[Msg]) {
    let value = |m: &Msg| match m.calls.is_empty() {
        true => Value::Str(m.text.clone()),
        false => json_str(chat(m)),
    };
    side(
        span,
        true,
        inp,
        "llm.input_messages",
        Some("input.value"),
        |s, name, m| {
            flatten(s, name, &m.iter().map(arize).collect());
            let last = m.iter().rfind(|x| x.role == "user");
            put_new(s, "input.value", value(last.unwrap_or(&m[m.len() - 1])));
        },
    );
    side(
        span,
        false,
        out,
        "llm.output_messages",
        Some("output.value"),
        |s, name, m| {
            flatten(s, name, &m.iter().map(arize).collect());
            put_new(s, "output.value", value(&m[m.len() - 1]));
        },
    );
    for side in ["input", "output"] {
        let value = attr(&span.attributes, &format!("{side}.value"));
        if let Some(Value::Str(v)) = value {
            let json = v.starts_with(['{', '[']) && serde_json::from_str::<IgnoredAny>(v).is_ok();
            let mime = ["text/plain", "application/json"][usize::from(json)];
            put_new(span, &format!("{side}.mime_type"), Value::Str(mime.into()));
        }
    }
    let kind = match v.operation.as_deref() {
        Some("chat" | "text_completion") => "LLM",
        Some("embeddings") => "EMBEDDING",
        Some("execute_tool") => "TOOL",
        Some("invoke_agent") => "AGENT",
        Some("retrieval") => "RETRIEVER",
        _ => "CHAIN",
    };
    put_new(span, "openinference.span.kind", Value::Str(kind.into()));
    str_attr(
        span,
        "llm.model_name",
        &v.request_model.clone().or(v.response_model.clone()),
    );
    str_attr(span, "llm.provider", &v.provider);
    int_attr(span, "llm.token_count.prompt", v.input_tokens);
    int_attr(span, "llm.token_count.completion", v.output_tokens);
    int_attr(
        span,
        "llm.token_count.prompt_details.cache_read",
        v.cache_read_tokens,
    );
    int_attr(
        span,
        "llm.token_count.prompt_details.cache_write",
        v.cache_write_tokens,
    );
    if v.input_tokens.is_some() || v.output_tokens.is_some() {
        int_attr(
            span,
            "llm.token_count.total",
            Some(v.input_tokens.unwrap_or(0.0) + v.output_tokens.unwrap_or(0.0)),
        );
    }
    if let Some(c) = v.cost_usd {
        put_new(span, "llm.cost.total", Value::Double(c));
    }
    str_attr(span, "session.id", &v.conversation_id);
    str_attr(span, "tool.name", &v.tool_name);
    str_attr(span, "agent.name", &v.agent_name);
    let tags: Vec<Value> = v
        .tags
        .iter()
        .filter(|(_, t)| *t == Value::Bool(true))
        .map(|(k, _)| Value::Str(k.clone()))
        .collect();
    if !tags.is_empty() {
        put_new(span, "tag.tags", Value::Array(tags));
    }
}

fn langfuse(span: &mut Span, v: &GenAi, inp: &[Msg], out: &[Msg]) {
    let list =
        |s: &mut Span, name: &str, m: &[Msg]| put(s, name, json_str(m.iter().map(chat).collect()));
    let (input, output) = ("langfuse.observation.input", "langfuse.observation.output");
    side(span, true, inp, input, Some(input), list);
    side(span, false, out, output, Some(output), list);
    let kind = match v.operation.as_deref() {
        Some("chat" | "text_completion") => "generation",
        Some("embeddings") => "embedding",
        Some("execute_tool") => "tool",
        Some("invoke_agent") => "agent",
        Some("retrieval") => "retriever",
        _ if v.request_model.is_some() => "generation",
        _ => "span",
    };
    put_new(span, "langfuse.observation.type", Value::Str(kind.into()));
    str_attr(
        span,
        "langfuse.observation.model.name",
        &v.request_model.clone().or(v.response_model.clone()),
    );
    // Langfuse's buckets do not overlap: its `input` leaves the cached tokens out.
    let cached = v.cache_read_tokens.unwrap_or(0.0) + v.cache_write_tokens.unwrap_or(0.0);
    let usage: serde_json::Map<String, Json> = [
        ("input", v.input_tokens.map(|n| n - cached)),
        ("input_cache_read", v.cache_read_tokens),
        ("input_cache_creation", v.cache_write_tokens),
        ("output", v.output_tokens),
    ]
    .into_iter()
    .filter_map(|(k, n)| Some((k.to_string(), (n? as i64).into())))
    .collect();
    if !usage.is_empty() {
        let total: i64 = usage.values().filter_map(Json::as_i64).sum();
        let mut u = usage;
        u.insert("total".into(), total.into());
        put_new(
            span,
            "langfuse.observation.usage_details",
            json_str(Json::Object(u)),
        );
    }
    if let Some(c) = v.cost_usd {
        put_new(
            span,
            "langfuse.observation.cost_details",
            json_str(serde_json::json!({"total": c})),
        );
    }
    str_attr(span, "langfuse.session.id", &v.conversation_id);
    let user = ["user.id", "enduser.id"]
        .iter()
        .find_map(|k| span.attributes.iter().find(|(n, _)| n == k))
        .cloned();
    if let Some((_, u)) = user {
        put_new(span, "langfuse.user.id", u);
    }
    if span.parent_span_id.is_none() {
        let name = span.name.clone();
        put_new(span, "langfuse.trace.name", Value::Str(name));
    }
    let tags: Vec<Value> = v
        .tags
        .iter()
        .filter(|(_, t)| *t == Value::Bool(true))
        .map(|(k, _)| Value::Str(k.clone()))
        .collect();
    if !tags.is_empty() {
        put_new(span, "langfuse.trace.tags", Value::Array(tags));
    }
    if v.error {
        put_new(
            span,
            "langfuse.observation.level",
            Value::Str("ERROR".into()),
        );
        let msg = span.status_message.clone();
        if !msg.is_empty() {
            put_new(span, "langfuse.observation.status_message", Value::Str(msg));
        }
    }
}

impl Mapping {
    /// `span` in this dialect, or `None` if the mapping filters it out.
    pub fn apply(self, mut span: Span) -> Option<Span> {
        let rewrite: fn(&mut Span, &GenAi, &[Msg], &[Msg]) = match self {
            Mapping::None => return Some(span),
            Mapping::GenaiOnly => return GenAi::of(&span, None).is_genai().then_some(span),
            Mapping::Genai137 => genai_1_37,
            Mapping::GenaiLegacy => genai_legacy,
            Mapping::OpenInference => openinference,
            Mapping::Langfuse => langfuse,
        };
        let v = GenAi::of(&span, None);
        if !v.is_genai() {
            return Some(span);
        }
        // (a tool's arguments and result are data, even where they look like messages)
        let (inp, out) = match v.operation.as_deref() {
            Some("execute_tool") => (vec![], vec![]),
            _ => (input_messages(&span), output_messages(&span)),
        };
        rewrite(&mut span, &v, &inp, &out);
        Some(span)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::Prices;
    use proptest::prelude::*;

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    const TEXT: &str = "[a-z]{1,8}( [a-z]{1,8}){0,2}";
    const DATA: &str = r#"\{"[a-z]{1,4}": ?[0-9]{1,20}\}|[a-z ]{0,9}"#;

    /// What a model says: text, tool calls, or both.
    fn answer() -> impl Strategy<Value = Msg> {
        let call = ("[a-z0-9]{1,6}", "[a-z_]{1,6}", DATA).prop_map(|(id, name, args)| ToolCall {
            id: Some(id),
            name,
            args: Some(args),
        });
        (TEXT, any::<bool>(), proptest::collection::vec(call, 0..3)).prop_map(
            |(t, quiet, calls)| {
                let text = if quiet && !calls.is_empty() { "" } else { &t };
                Msg {
                    calls,
                    ..Msg::new("assistant", text)
                }
            },
        )
    }

    fn msg() -> impl Strategy<Value = Msg> {
        prop_oneof![
            (prop_oneof![Just("system"), Just("user")], TEXT).prop_map(|(r, t)| Msg::new(r, &t)),
            answer(),
            ("[a-z0-9]{1,6}", DATA).prop_map(|(id, t)| Msg {
                answers: Some(id),
                ..Msg::new("tool", &t)
            }),
        ]
    }

    /// One call written in one convention's shape.
    fn source(
        shape: usize,
        model: &str,
        tin: i64,
        tout: i64,
        inp: &[Msg],
        out: &Msg,
        conv: &str,
    ) -> Span {
        let mut a: Vec<(String, Value)> = vec![];
        let mut kv = |k: &str, v: Value| a.push((k.to_string(), v));
        let (mut events, mut flat) = (vec![], vec![]);
        let list = |m: &[Msg]| m.iter().map(chat).collect::<Json>().to_string();
        let outs = std::slice::from_ref(out);
        match shape {
            0 => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.input_tokens", Value::Int(tin));
                kv("gen_ai.usage.output_tokens", Value::Int(tout));
                kv("gen_ai.conversation.id", s(conv));
                kv("gen_ai.input.messages", s(&list(inp)));
                kv("gen_ai.output.messages", s(&list(outs)));
            }
            1 => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.system", s("openai"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.prompt_tokens", Value::Int(tin));
                kv("gen_ai.usage.completion_tokens", Value::Int(tout));
                kv("session.id", s(conv));
                flat.push(("gen_ai.prompt", inp.iter().map(traceloop).collect()));
                flat.push(("gen_ai.completion", outs.iter().map(traceloop).collect()));
            }
            2 => {
                kv("openinference.span.kind", s("LLM"));
                kv("llm.model_name", s(model));
                kv("llm.provider", s("openai"));
                kv("llm.token_count.prompt", Value::Int(tin));
                kv("llm.token_count.completion", Value::Int(tout));
                kv("session.id", s(conv));
                flat.push(("llm.input_messages", inp.iter().map(arize).collect()));
                flat.push(("llm.output_messages", outs.iter().map(arize).collect()));
            }
            3 => {
                kv("ai.operationId", s("ai.generateText.doGenerate"));
                kv("ai.model.id", s(model));
                kv("ai.model.provider", s("openai.chat"));
                kv("ai.usage.promptTokens", Value::Int(tin));
                kv("ai.usage.completionTokens", Value::Int(tout));
                kv("ai.telemetry.metadata.sessionId", s(conv));
                kv("ai.prompt.messages", s(&list(inp)));
                kv("ai.response.text", s(&out.text));
                let calls = (out.calls.iter())
                    .map(|c| json!({"toolCallId": c.id, "toolName": c.name, "input": c.args}));
                kv("ai.response.toolCalls", json_str(calls.collect()));
            }
            4 => {
                kv("langfuse.observation.type", s("generation"));
                kv("langfuse.observation.model.name", s(model));
                kv(
                    "langfuse.observation.usage_details",
                    s(&format!(r#"{{"input":{tin},"output":{tout}}}"#)),
                );
                kv("langfuse.session.id", s(conv));
                kv("langfuse.observation.input", s(&list(inp)));
                kv("langfuse.observation.output", s(&list(outs)));
            }
            _ => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.input_tokens", Value::Int(tin));
                kv("gen_ai.usage.output_tokens", Value::Int(tout));
                kv("gen_ai.conversation.id", s(conv));
                for m in inp {
                    let name = format!("gen_ai.{}.message", m.role);
                    let id = m.answers.as_deref().map(|id| ("id".into(), s(id)));
                    let mut attrs = vec![("content".into(), s(&m.text))];
                    attrs.extend(id);
                    if !m.calls.is_empty() {
                        attrs.push(("tool_calls".into(), json_str(chat(m)["tool_calls"].take())));
                    }
                    events.push(message_event(&name, 1, attrs));
                }
                let body = ("message".into(), json_str(chat(out)));
                events.push(message_event("gen_ai.choice", 2, vec![body]));
            }
        }
        let mut span = Span {
            name: "chat".into(),
            start_ns: 1,
            end_ns: 2,
            attributes: a,
            events,
            ..Span::default()
        };
        for (at, list) in flat {
            flatten(&mut span, at, &list);
        }
        span
    }

    const MAPS: [Mapping; 4] = [
        Mapping::Genai137,
        Mapping::GenaiLegacy,
        Mapping::OpenInference,
        Mapping::Langfuse,
    ];

    proptest! {
        /// Why: a mapping changes a span's dialect, not what it says: whatever shape a call
        /// arrived in and whichever dialect a destination reads, the model, token counts,
        /// operation, conversation and every message (role, text, tool calls with their ids and
        /// arguments, tool results) come out the same when read back, and mapping again changes
        /// nothing.
        #[test]
        fn what_a_mapping_claims_survives_from_any_shape_to_any_dialect(
            shape in 0..6usize, to in 0..4usize, model in "[a-z]{3,6}-[0-9]", tin in 0i64..5000, tout in 0i64..5000,
            inp in proptest::collection::vec(msg(), 1..4), out in answer(), conv in "[a-z0-9]{3,8}",
        ) {
            let src = source(shape, &model, tin, tout, &inp, &out, &conv);
            let mapped = MAPS[to].apply(src.clone()).unwrap();
            let (a, b) = (GenAi::of(&src, None), GenAi::of(&mapped, None));
            prop_assert_eq!((&a.request_model, a.input_tokens, a.output_tokens), (&b.request_model, b.input_tokens, b.output_tokens));
            prop_assert_eq!(&a.conversation_id, &b.conversation_id);
            prop_assert_eq!(&b.operation.as_deref(), &Some("chat"));
            prop_assert_eq!((&input_messages(&src), &output_messages(&src)), (&inp, &vec![out.clone()]));
            prop_assert_eq!((input_messages(&mapped), output_messages(&mapped)), (inp, vec![out]));
            prop_assert_eq!(MAPS[to].apply(mapped.clone()).unwrap(), mapped);
        }

        /// Why: each dialect names the cached tokens its own way, and Langfuse counts them outside
        /// its input. A reader that knows only the mapped dialect, and one after a second mapping,
        /// must count, and so price, the tokens the source reported.
        #[test]
        fn a_mapped_dialect_alone_holds_the_same_tokens_and_cost(
            from in 0..4usize, to in 0..4usize, input in 0i64..5000, read in 0i64..5000, write in 0i64..5000,
        ) {
            let only = |m: usize, span: &Span| {
                let mut out = MAPS[m].apply(span.clone()).unwrap();
                let own = ["gen_ai.", "gen_ai.", "llm.", "langfuse."][m];
                out.attributes.retain(|(k, _)| k.starts_with(own));
                out
            };
            let counts = |span: &Span| {
                let g = GenAi::of(span, Some(Prices::builtin()));
                (g.input_tokens, g.cache_read_tokens, g.cache_write_tokens, g.output_tokens, g.cost_usd)
            };
            let src = Span {
                attributes: vec![
                    ("gen_ai.request.model".into(), s("claude-sonnet-4-5")),
                    ("gen_ai.usage.input_tokens".into(), Value::Int(input)),
                    ("gen_ai.usage.cache_read.input_tokens".into(), Value::Int(read)),
                    ("gen_ai.usage.cache_creation.input_tokens".into(), Value::Int(write)),
                    ("gen_ai.usage.output_tokens".into(), Value::Int(10)),
                ],
                ..Span::default()
            };
            let near = only(from, &src);
            prop_assert!(counts(&src).4.is_some());
            prop_assert_eq!(counts(&near), counts(&src));
            prop_assert_eq!(counts(&only(to, &near)), counts(&src));
        }
    }

    /// Why: a tool's result is tied to its call by the id alone. One that reads as JSON (a number,
    /// `null`, a quoted text) is a name all the same: written another way, it answers no call.
    #[test]
    fn a_tool_call_id_that_reads_as_json_stays_as_it_came() {
        for id in [
            "0e0",
            "1e3",
            "007",
            "1.0",
            "123456789012345678901234567890",
            "null",
            "true",
            "\"a\"",
            "[1, 2]",
        ] {
            let call = Msg {
                calls: vec![ToolCall {
                    id: Some(id.into()),
                    name: "find".into(),
                    args: Some("{}".into()),
                }],
                ..Msg::new("assistant", "")
            };
            let answer = Msg {
                answers: Some(id.into()),
                ..Msg::new("tool", "found")
            };
            let inp = vec![Msg::new("user", "hi"), call.clone(), answer];
            for shape in 0..6 {
                let src = source(shape, "m-1", 1, 1, &inp, &call, "c");
                for map in MAPS {
                    let out = map.apply(src.clone()).unwrap();
                    let at = format!("{id} from shape {shape} to {map:?}");
                    assert_eq!(input_messages(&out), inp, "{at}");
                    assert_eq!(output_messages(&out), std::slice::from_ref(&call), "{at}");
                }
            }
        }
    }

    /// Why: `genai_1_37` writes the ≥1.37 shape (parts) and leaves no other shape's content
    /// beside it; the others write theirs.
    #[test]
    fn each_dialect_writes_its_own_shape() {
        let inp = [Msg::new("user", "hi")];
        let out = Msg::new("assistant", "yo");
        let src = source(1, "gpt-4o", 3, 4, &inp, &out, "c1");
        let get = |sp: &Span, k: &str| {
            sp.attributes
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        let m = Mapping::Genai137.apply(src.clone()).unwrap();
        assert_eq!(
            get(&m, "gen_ai.input.messages"),
            Some(s(
                r#"[{"parts":[{"content":"hi","type":"text"}],"role":"user"}]"#
            ))
        );
        assert!(
            !m.attributes
                .iter()
                .any(|(k, _)| k.starts_with("gen_ai.prompt") || k.starts_with("gen_ai.completion"))
        );
        assert_eq!(get(&m, "gen_ai.provider.name"), Some(s("openai")));
        let m = Mapping::OpenInference.apply(src.clone()).unwrap();
        assert_eq!(get(&m, "openinference.span.kind"), Some(s("LLM")));
        assert_eq!(get(&m, "llm.token_count.total"), Some(Value::Int(7)));
        assert_eq!(get(&m, "input.value"), Some(s("hi")));
        let m = Mapping::Langfuse.apply(src.clone()).unwrap();
        assert_eq!(get(&m, "langfuse.observation.type"), Some(s("generation")));
        assert_eq!(
            get(&m, "langfuse.observation.model.name"),
            Some(s("gpt-4o"))
        );
        assert_eq!(
            get(&m, "langfuse.observation.usage_details"),
            Some(s(r#"{"input":3,"output":4,"total":7}"#))
        );
        assert_eq!(get(&m, "langfuse.trace.name"), Some(s("chat")));
        assert_eq!(get(&m, "langfuse.session.id"), Some(s("c1")));
        let m = Mapping::GenaiLegacy
            .apply(source(0, "gpt-4o", 3, 4, &inp, &out, "c1"))
            .unwrap();
        assert_eq!(get(&m, "gen_ai.prompt.0.content"), Some(s("hi")));
        assert!(
            m.events.iter().any(|e| e.name == "gen_ai.user.message")
                && m.events.iter().any(|e| e.name == "gen_ai.choice")
        );
        assert_eq!(get(&m, "gen_ai.usage.prompt_tokens"), Some(Value::Int(3)));
    }

    /// Why: Raindrop takes a span for an LLM call by `gen_ai.system`, the provider's name before
    /// 1.37 renamed it `gen_ai.provider.name`; `genai_1_37` writes both, so a call from any
    /// convention is one there.
    #[test]
    fn genai_1_37_names_the_provider_by_both_names() {
        let inp = [Msg::new("user", "hi")];
        let out = Msg::new("assistant", "yo");
        for shape in [2, 3] {
            let m = Mapping::Genai137
                .apply(source(shape, "gpt-4o", 3, 4, &inp, &out, "c1"))
                .unwrap();
            for k in ["gen_ai.provider.name", "gen_ai.system"] {
                let v = m.attributes.iter().find(|(n, _)| n == k).map(|(_, v)| v);
                assert_eq!(v, Some(&s("openai")), "shape {shape}: {k}");
            }
        }
    }

    /// Why: a span that is not an LLM call is left alone by a dialect mapping, and `none` is
    /// the identity; `genai_only` drops what is not GenAI and keeps what is, whatever its convention.
    #[test]
    fn non_genai_spans_pass_untouched_and_genai_only_filters() {
        let plain = Span {
            name: "GET /health".into(),
            attributes: vec![("http.method".into(), s("GET"))],
            ..Span::default()
        };
        for m in MAPS.iter().chain([&Mapping::None]) {
            assert_eq!(m.apply(plain.clone()), Some(plain.clone()));
        }
        assert_eq!(Mapping::GenaiOnly.apply(plain), None);
        let call = source(
            2,
            "m-1",
            1,
            1,
            &[Msg::new("user", "x")],
            &Msg::new("assistant", "y"),
            "c",
        );
        assert_eq!(Mapping::GenaiOnly.apply(call.clone()), Some(call));
        let tool = Span {
            attributes: vec![("gen_ai.tool.name".into(), s("search"))],
            ..Span::default()
        };
        assert!(Mapping::GenaiOnly.apply(tool).is_some());
    }

    /// Why: a call already in the destination's dialect is not rewritten (it stays word for
    /// word), and a Langfuse mapping tells errors and users.
    #[test]
    fn a_span_already_in_the_dialect_keeps_its_own_content_and_langfuse_marks_errors() {
        let mut sp = Span {
            name: "chat".into(),
            attributes: vec![
                ("gen_ai.request.model".into(), s("m-1")),
                (
                    "gen_ai.input.messages".into(),
                    s(
                        r#"[{"role":"user","parts":[{"type":"tool_call","id":"1"},{"type":"text","content":"hi"}]}]"#,
                    ),
                ),
                ("user.id".into(), s("u1")),
            ],
            status_code: 2,
            status_message: "boom".into(),
            ..Span::default()
        };
        let same = Mapping::Genai137.apply(sp.clone()).unwrap();
        assert_eq!(same.attributes[1], sp.attributes[1]);
        sp.parent_span_id = Some([1; 8]);
        let lf = Mapping::Langfuse.apply(sp).unwrap();
        let get = |k: &str| {
            lf.attributes
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("langfuse.observation.level"), Some(s("ERROR")));
        assert_eq!(get("langfuse.observation.status_message"), Some(s("boom")));
        assert_eq!(get("langfuse.user.id"), Some(s("u1")));
        assert_eq!(
            get("langfuse.trace.name"),
            None,
            "only a root span names the trace"
        );
    }

    fn get<'a>(sp: &'a Span, k: &str) -> &'a str {
        match attr(&sp.attributes, k) {
            Some(Value::Str(v)) => v,
            other => panic!("{k}: {other:?}"),
        }
    }

    /// Why: an image or the model's reasoning has no field in `Msg`; it goes along in every
    /// dialect as its source had it, beside the text, rather than be deleted with the original.
    #[test]
    fn a_part_the_mapping_does_not_know_goes_along() {
        let image = r#"{"mime_type":"image/png","type":"uri","uri":"https://x.test/a.png"}"#;
        let src = |text: &str| Span {
            attributes: vec![
                ("gen_ai.operation.name".into(), s("chat")),
                (
                    "langfuse.observation.input".into(),
                    s(&format!(r#"[{{"role":"user","content":[{text}{image}]}}]"#)),
                ),
            ],
            ..Span::default()
        };
        let sp = src(r#"{"type":"text","text":"What is it?"},"#);
        let map = |m: Mapping| m.apply(sp.clone()).unwrap();
        let text = r#"{"text":"What is it?","type":"text"}"#;
        assert_eq!(
            get(&map(Mapping::Genai137), "gen_ai.input.messages"),
            format!(
                r#"[{{"parts":[{{"content":"What is it?","type":"text"}},{image}],"role":"user"}}]"#
            )
        );
        assert_eq!(
            get(&map(Mapping::GenaiLegacy), "gen_ai.prompt.0.content"),
            format!("[{text},{image}]")
        );
        let oi = map(Mapping::OpenInference);
        let at = "llm.input_messages.0.message";
        assert_eq!(get(&oi, &format!("{at}.content")), "What is it?");
        let part = format!("{at}.contents.0.message_content");
        assert_eq!(get(&oi, &format!("{part}.type")), "uri");
        assert_eq!(get(&oi, &format!("{part}.text")), image);
        let alone = Mapping::GenaiLegacy.apply(src("")).unwrap();
        assert_eq!(get(&alone, "gen_ai.prompt.0.content"), format!("[{image}]"));
    }

    /// Why: once Langfuse finds one side under its own name it reads no other, so what an agent
    /// or a tool was given moves there even when it is not messages; and what is moved, or has
    /// no place in the dialect, stays word for word.
    #[test]
    fn input_and_output_that_are_not_messages_move_as_they_are() {
        let data = r#"{"order": 12345678901234567890123, "messages": ["a"]}"#;
        let tool = |k: &str, v: Value| Span {
            attributes: vec![("openinference.span.kind".into(), s("TOOL")), (k.into(), v)],
            ..Span::default()
        };
        let lf = Mapping::Langfuse
            .apply(tool("input.value", s(data)))
            .unwrap();
        assert_eq!(get(&lf, "langfuse.observation.input"), data);
        assert!(attr(&lf.attributes, "input.value").is_none());
        let list = Value::Array(vec![s("a"), Value::Int(1)]);
        let lf = Mapping::Langfuse.apply(tool("output.value", list)).unwrap();
        assert_eq!(get(&lf, "langfuse.observation.output"), r#"["a",1]"#);
        let agent = Span {
            attributes: vec![
                ("openinference.span.kind".into(), s("AGENT")),
                (
                    "output.value".into(),
                    s(r#"{"message":"Order confirmed","tool_calls":3}"#),
                ),
            ],
            ..Span::default()
        };
        for (map, k) in [
            (Mapping::Langfuse, "langfuse.observation.output"),
            (Mapping::OpenInference, "output.value"),
            (Mapping::Genai137, "output.value"),
            (Mapping::GenaiLegacy, "output.value"),
        ] {
            let out = map.apply(agent.clone()).unwrap();
            assert_eq!(
                get(&out, k),
                r#"{"message":"Order confirmed","tool_calls":3}"#,
                "{map:?}"
            );
        }
    }

    /// Why: a tool span's arguments and result are under the names of whichever SDK ran it.
    #[test]
    fn a_tool_span_s_arguments_and_result_move_from_every_name() {
        for (input, output) in [
            ("gen_ai.tool.call.arguments", "gen_ai.tool.call.result"),
            ("ai.toolCall.args", "ai.toolCall.result"),
            ("input.value", "output.value"),
            ("langfuse.observation.input", "langfuse.observation.output"),
            ("traceloop.entity.input", "traceloop.entity.output"),
        ] {
            let sp = Span {
                attributes: vec![
                    ("gen_ai.operation.name".into(), s("execute_tool")),
                    (input.into(), s(r#"{"a": 1}"#)),
                    (output.into(), s("sunny")),
                ],
                ..Span::default()
            };
            for (map, to_input, to_output) in [
                (Mapping::OpenInference, "input.value", "output.value"),
                (
                    Mapping::Langfuse,
                    "langfuse.observation.input",
                    "langfuse.observation.output",
                ),
                (
                    Mapping::Genai137,
                    "gen_ai.tool.call.arguments",
                    "gen_ai.tool.call.result",
                ),
            ] {
                let out = map.apply(sp.clone()).unwrap();
                assert_eq!(get(&out, to_input), r#"{"a": 1}"#, "{input} {map:?}");
                assert_eq!(get(&out, to_output), "sunny", "{output} {map:?}");
                assert_eq!(attr(&out.attributes, input).is_some(), input == to_input);
            }
        }
    }

    /// Why: Strands Agents writes what a tool was given and what it returned as events.
    #[test]
    fn a_tool_span_s_events_are_its_input_and_output() {
        let sp = Span {
            attributes: vec![("gen_ai.operation.name".into(), s("execute_tool"))],
            events: vec![
                message_event(
                    "gen_ai.tool.message",
                    1,
                    vec![("content".into(), s(r#"{"a": 1}"#)), ("id".into(), s("c1"))],
                ),
                message_event(
                    "gen_ai.choice",
                    2,
                    vec![
                        ("message".into(), s(r#"[{"text": "sunny"}]"#)),
                        ("id".into(), s("c1")),
                    ],
                ),
            ],
            ..Span::default()
        };
        let out = Mapping::OpenInference.apply(sp.clone()).unwrap();
        assert_eq!(get(&out, "input.value"), r#"{"a": 1}"#);
        assert_eq!(get(&out, "input.mime_type"), "application/json");
        assert_eq!(get(&out, "output.value"), "sunny");
        let out = Mapping::Langfuse.apply(sp).unwrap();
        assert_eq!(get(&out, "langfuse.observation.input"), r#"{"a": 1}"#);
        assert_eq!(get(&out, "langfuse.observation.output"), "sunny");
    }

    /// Why: a mapping may remove only what it wrote again. What it could not read (a list the SDK
    /// cut short, an event whose body has another name, data beside the messages) stays.
    #[test]
    fn what_was_not_read_stays() {
        let cut = r#"[{"toolCallId":"c1","toolName":"find","input":"{\"a\":1"#;
        let mut sp = source(3, "gpt-4o", 3, 4, &[], &Msg::new("assistant", "yo"), "c1");
        put(&mut sp, "ai.response.toolCalls", s(cut));
        put(&mut sp, "output.value", s(r#"{"order_id":"A-17"}"#));
        let azure = (
            "gen_ai.event.content".into(),
            s(r#"{"message":{"content":"yo"}}"#),
        );
        sp.events = vec![message_event("gen_ai.choice", 1, vec![azure])];
        for map in MAPS {
            let out = map.apply(sp.clone()).unwrap();
            assert_eq!(
                output_messages(&out),
                [Msg::new("assistant", "yo")],
                "{map:?}"
            );
            assert!(
                attr(&out.attributes, "ai.response.text").is_none(),
                "{map:?}"
            );
            assert_eq!(get(&out, "ai.response.toolCalls"), cut, "{map:?}");
            assert!(out.events.contains(&sp.events[0]), "{map:?}");
            if map != Mapping::OpenInference {
                assert_eq!(
                    get(&out, "output.value"),
                    r#"{"order_id":"A-17"}"#,
                    "{map:?}"
                );
            }
        }
    }

    /// Why: a mapping writes one list of messages. What only another source says (a list with one
    /// more message) or a wrapper holds beside its messages (LangGraph's state) stays; a source
    /// that says nothing more goes, or a reader would show it twice.
    #[test]
    fn a_source_goes_only_if_all_it_says_was_written() {
        let asked = ("llm.input_messages.0.message.content", "hi");
        let called = "llm.output_messages.0.message.tool_calls.0.tool_call.function.name";
        let hi = r#"{"role":"user","content":"hi"}"#;
        let bare = format!(r#"{{"messages":[{hi}]}}"#);
        let state = format!(r#"{{"messages":[{hi}],"user_info":"EXTRA"}}"#);
        let more = format!(r#"[{hi},{{"role":"user","content":"more"}}]"#);
        for (read, k, v, stays) in [
            (("a", "b"), "input.value", &*bare, false),
            (("a", "b"), "input.value", &state, true),
            (asked, "input.value", "hi", false),
            (asked, "input.value", &bare, false),
            (asked, "input.value", &state, true),
            (asked, "input.value", &more, true),
            (
                (called, "find"),
                "ai.response.toolCalls",
                r#"[{"toolName":"find"}]"#,
                false,
            ),
            (
                (called, "find"),
                "ai.response.toolCalls",
                r#"[{"toolName":"send"}]"#,
                true,
            ),
        ] {
            let sp = Span {
                attributes: [("gen_ai.operation.name", "invoke_agent"), read, (k, v)]
                    .map(|(k, v)| (k.into(), s(v)))
                    .into(),
                ..Span::default()
            };
            for map in [Mapping::Genai137, Mapping::GenaiLegacy, Mapping::Langfuse] {
                let out = map.apply(sp.clone()).unwrap();
                let left = attr(&out.attributes, k);
                assert_eq!(left, stays.then_some(&s(v)), "{map:?}: {read:?}, {v}");
            }
        }
        let event =
            |text| message_event("gen_ai.user.message", 1, vec![("content".into(), s(text))]);
        let mut sp = source(
            2,
            "gpt-4o",
            3,
            4,
            &[Msg::new("user", "hi")],
            &Msg::new("assistant", "yo"),
            "c1",
        );
        for (text, stays) in [("hi", false), ("more", true)] {
            sp.events = vec![event(text)];
            for map in [Mapping::Genai137, Mapping::Langfuse] {
                let out = map.apply(sp.clone()).unwrap();
                assert_eq!(out.events.contains(&event(text)), stays, "{map:?}: {text}");
            }
        }
    }

    /// Why: Langfuse's schema takes a call's id as a string or not at all, so one without an id
    /// or arguments has no such keys, in every dialect.
    #[test]
    fn a_call_without_an_id_is_written_without_one() {
        let now = ToolCall {
            name: "now".into(),
            ..ToolCall::default()
        };
        let out = Msg {
            calls: vec![now],
            ..Msg::new("assistant", "")
        };
        let sp = source(2, "gpt-4o", 3, 4, &[], &out, "c1");
        for map in MAPS {
            let mapped = map.apply(sp.clone()).unwrap();
            assert_eq!(
                output_messages(&mapped),
                std::slice::from_ref(&out),
                "{map:?}"
            );
            assert!(!format!("{mapped:?}").contains("null"), "{mapped:?}");
        }
    }

    /// Why: a mapping removes the messages it rewrote, not what only shares their prefix (the
    /// tools the Vercel AI SDK offered the model), nor the raw request an OpenInference span has.
    #[test]
    fn only_the_messages_are_replaced() {
        let mut sp = source(
            3,
            "gpt-4o",
            3,
            4,
            &[Msg::new("user", "hi")],
            &Msg::new("assistant", "yo"),
            "c1",
        );
        sp.attributes.push(("ai.prompt.tools".into(), s("[1]")));
        for map in MAPS {
            let out = map.apply(sp.clone()).unwrap();
            assert_eq!(get(&out, "ai.prompt.tools"), "[1]", "{map:?}");
            assert!(
                attr(&out.attributes, "ai.prompt.messages").is_none(),
                "{map:?}"
            );
        }
        let request = r#"{"messages":[{"role":"user","content":"hi"}],"temperature":0}"#;
        sp.attributes = vec![
            ("openinference.span.kind".into(), s("LLM")),
            ("input.value".into(), s(request)),
        ];
        let out = Mapping::OpenInference.apply(sp).unwrap();
        assert_eq!(get(&out, "input.value"), request);
        assert_eq!(get(&out, "llm.input_messages.0.message.content"), "hi");
    }

    /// Why: `map` is a destination's setting an operator writes as text.
    #[test]
    fn a_mapping_is_read_from_its_name() {
        let m = |t: &str| serde_json::from_value::<Mapping>(serde_json::json!(t));
        assert_eq!(m("genai_1_37").unwrap(), Mapping::Genai137);
        assert_eq!(m("langfuse").unwrap(), Mapping::Langfuse);
        assert_eq!(m("none").unwrap(), Mapping::None);
        assert!(m("datadog").is_err());
    }
}
