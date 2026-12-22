//! A destination's dialect: `map:` on a destination rewrites each GenAI span into the
//! attribute names one reader understands. A mapping is a pure function of the span (it keeps
//! every attribute it does not convert) plus a filter (`genai_only` drops what is not GenAI).
//! It runs after the route's transforms, so it only reshapes what those left.
//!
//! What a mapping claims, and so keeps: the operation, provider (where the dialect has a
//! place for it), models, token counts, cost, conversation id, and the text and role of each
//! message. What it does not: tool-call structure, images and other message parts
//! (docs/routing.md).
use otlp::{Event, Span, Value};
use serde::{Deserialize, Serialize};

use crate::normalize::{GenAi, Json, Msg, input_messages, output_messages};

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

/// The attributes (by prefix) and events that hold messages in some convention: what a
/// mapping removes from one side once it has written that side in its own shape.
fn strip(span: &mut Span, input: bool) {
    let prefixes: &[&str] = if input {
        &[
            "gen_ai.input.messages",
            "gen_ai.prompt",
            "llm.input_messages",
            "input.value",
            "ai.prompt",
            "langfuse.observation.input",
            "traceloop.entity.input",
        ]
    } else {
        &[
            "gen_ai.output.messages",
            "gen_ai.completion",
            "llm.output_messages",
            "output.value",
            "ai.response.text",
            "ai.response.object",
            "langfuse.observation.output",
            "traceloop.entity.output",
        ]
    };
    span.attributes.retain(|(k, _)| {
        !prefixes
            .iter()
            .any(|p| k == p || k.strip_prefix(p).is_some_and(|r| r.starts_with('.')))
    });
    span.events.retain(|e| {
        let is_in = e.name.starts_with("gen_ai.") && e.name.ends_with(".message");
        !(if input {
            is_in
        } else {
            e.name == "gen_ai.choice"
        })
    });
    // (Pydantic AI's lists hold both sides; once either is rewritten they are no longer true)
    let pydantic = |k: &str, v: &Value| {
        matches!(k, "events" | "all_messages_events")
            && matches!(v, Value::Str(s) if s.contains("gen_ai."))
    };
    span.attributes.retain(|(k, v)| !pydantic(k, v));
}

fn has(span: &Span, prefix: &str) -> bool {
    span.attributes
        .iter()
        .any(|(k, _)| k == prefix || k.strip_prefix(prefix).is_some_and(|r| r.starts_with('.')))
}

fn json_str(j: Json) -> Value {
    Value::Str(j.to_string())
}

fn role_json(m: &Msg) -> Json {
    serde_json::json!({"role": m.role, "content": m.text})
}

/// Writes `msgs` as the indexed attributes `prefix.N.<role>`, `prefix.N.<content>`.
fn indexed(span: &mut Span, prefix: &str, role: &str, content: &str, msgs: &[Msg]) {
    for (i, m) in msgs.iter().enumerate() {
        span.attributes
            .push((format!("{prefix}.{i}.{role}"), Value::Str(m.role.clone())));
        span.attributes.push((
            format!("{prefix}.{i}.{content}"),
            Value::Str(m.text.clone()),
        ));
    }
}

/// Rewrites one side of the messages: if the dialect already holds it (`already`), it stays;
/// else the other shapes are removed and `write` puts it in the dialect's.
fn side(
    span: &mut Span,
    input: bool,
    msgs: &[Msg],
    already: &[&str],
    write: impl FnOnce(&mut Span, &[Msg]),
) {
    if msgs.is_empty() || already.iter().any(|p| has(span, p)) {
        return;
    }
    strip(span, input);
    write(span, msgs);
}

fn message_event(name: &str, time_ns: u64, attrs: Vec<(String, Value)>) -> Event {
    Event {
        time_ns,
        name: name.into(),
        attributes: attrs,
    }
}

fn genai_1_37(span: &mut Span, v: &GenAi, inp: &[Msg], out: &[Msg]) {
    let parts = |m: &Msg| serde_json::json!({"role": m.role, "parts": [{"type": "text", "content": m.text}]});
    side(span, true, inp, &["gen_ai.input.messages"], |s, m| {
        put(
            s,
            "gen_ai.input.messages",
            json_str(m.iter().map(parts).collect()),
        )
    });
    side(span, false, out, &["gen_ai.output.messages"], |s, m| {
        put(
            s,
            "gen_ai.output.messages",
            json_str(m.iter().map(parts).collect()),
        )
    });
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
    side(span, true, inp, &["gen_ai.prompt"], |s, m| {
        indexed(s, "gen_ai.prompt", "role", "content", m);
        for x in m {
            let name = format!("gen_ai.{}.message", x.role);
            s.events.push(message_event(
                &name,
                start,
                vec![("content".into(), Value::Str(x.text.clone()))],
            ));
        }
    });
    side(span, false, out, &["gen_ai.completion"], |s, m| {
        indexed(s, "gen_ai.completion", "role", "content", m);
        for (i, x) in m.iter().enumerate() {
            let msg = Value::Str(role_json(x).to_string());
            s.events.push(message_event(
                "gen_ai.choice",
                end,
                vec![
                    ("index".into(), Value::Int(i as i64)),
                    ("message".into(), msg),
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
    side(span, true, inp, &["llm.input_messages"], |s, m| {
        indexed(
            s,
            "llm.input_messages",
            "message.role",
            "message.content",
            m,
        );
        let last = m
            .iter()
            .rev()
            .find(|x| x.role == "user")
            .unwrap_or(&m[m.len() - 1]);
        put(s, "input.value", Value::Str(last.text.clone()));
        put_new(s, "input.mime_type", Value::Str("text/plain".into()));
    });
    side(span, false, out, &["llm.output_messages"], |s, m| {
        indexed(
            s,
            "llm.output_messages",
            "message.role",
            "message.content",
            m,
        );
        put(s, "output.value", Value::Str(m[m.len() - 1].text.clone()));
        put_new(s, "output.mime_type", Value::Str("text/plain".into()));
    });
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
    let list = |m: &[Msg]| json_str(m.iter().map(role_json).collect());
    side(span, true, inp, &["langfuse.observation.input"], |s, m| {
        put(s, "langfuse.observation.input", list(m))
    });
    side(
        span,
        false,
        out,
        &["langfuse.observation.output"],
        |s, m| put(s, "langfuse.observation.output", list(m)),
    );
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
        let (inp, out) = (input_messages(&span), output_messages(&span));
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

    fn msg() -> impl Strategy<Value = Msg> {
        (
            prop_oneof![Just("system"), Just("user"), Just("assistant")],
            "[a-z]{1,8}( [a-z]{1,8}){0,2}",
        )
            .prop_map(|(r, t)| Msg {
                role: r.into(),
                text: t,
            })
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
        let mut events = vec![];
        let list = |m: &[Msg]| Json::Array(m.iter().map(role_json).collect()).to_string();
        match shape {
            0 => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.input_tokens", Value::Int(tin));
                kv("gen_ai.usage.output_tokens", Value::Int(tout));
                kv("gen_ai.conversation.id", s(conv));
                kv("gen_ai.input.messages", s(&list(inp)));
                kv(
                    "gen_ai.output.messages",
                    s(&list(std::slice::from_ref(out))),
                );
            }
            1 => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.system", s("openai"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.prompt_tokens", Value::Int(tin));
                kv("gen_ai.usage.completion_tokens", Value::Int(tout));
                kv("session.id", s(conv));
                for (i, m) in inp.iter().enumerate() {
                    kv(&format!("gen_ai.prompt.{i}.role"), s(&m.role));
                    kv(&format!("gen_ai.prompt.{i}.content"), s(&m.text));
                }
                kv("gen_ai.completion.0.role", s("assistant"));
                kv("gen_ai.completion.0.content", s(&out.text));
            }
            2 => {
                kv("openinference.span.kind", s("LLM"));
                kv("llm.model_name", s(model));
                kv("llm.provider", s("openai"));
                kv("llm.token_count.prompt", Value::Int(tin));
                kv("llm.token_count.completion", Value::Int(tout));
                kv("session.id", s(conv));
                for (i, m) in inp.iter().enumerate() {
                    kv(&format!("llm.input_messages.{i}.message.role"), s(&m.role));
                    kv(
                        &format!("llm.input_messages.{i}.message.content"),
                        s(&m.text),
                    );
                }
                kv("llm.output_messages.0.message.role", s("assistant"));
                kv("llm.output_messages.0.message.content", s(&out.text));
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
                kv("langfuse.observation.output", s(&out.text));
            }
            _ => {
                kv("gen_ai.operation.name", s("chat"));
                kv("gen_ai.request.model", s(model));
                kv("gen_ai.usage.input_tokens", Value::Int(tin));
                kv("gen_ai.usage.output_tokens", Value::Int(tout));
                kv("gen_ai.conversation.id", s(conv));
                for m in inp {
                    events.push(Event {
                        name: format!("gen_ai.{}.message", m.role),
                        attributes: vec![("content".into(), s(&m.text))],
                        ..Event::default()
                    });
                }
                let body = role_json(out).to_string();
                events.push(Event {
                    name: "gen_ai.choice".into(),
                    attributes: vec![
                        ("index".into(), Value::Int(0)),
                        ("message".into(), s(&body)),
                    ],
                    ..Event::default()
                });
            }
        }
        Span {
            name: "chat".into(),
            start_ns: 1,
            end_ns: 2,
            attributes: a,
            events,
            ..Span::default()
        }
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
        /// operation, conversation and the text and role of every message come out the same
        /// when read back, and mapping again changes nothing.
        #[test]
        fn what_a_mapping_claims_survives_from_any_shape_to_any_dialect(
            shape in 0..6usize, to in 0..4usize, model in "[a-z]{3,6}-[0-9]", tin in 0i64..5000, tout in 0i64..5000,
            inp in proptest::collection::vec(msg(), 1..4), out in msg(), conv in "[a-z0-9]{3,8}",
        ) {
            let out = Msg { role: "assistant".into(), ..out };
            let src = source(shape, &model, tin, tout, &inp, &out, &conv);
            let mapped = MAPS[to].apply(src.clone()).unwrap();
            let (a, b) = (GenAi::of(&src, None), GenAi::of(&mapped, None));
            prop_assert_eq!((&a.request_model, a.input_tokens, a.output_tokens), (&b.request_model, b.input_tokens, b.output_tokens));
            prop_assert_eq!(&a.conversation_id, &b.conversation_id);
            prop_assert_eq!(&b.operation.as_deref(), &Some("chat"));
            prop_assert_eq!(input_messages(&src), input_messages(&mapped));
            prop_assert_eq!(output_messages(&src), output_messages(&mapped));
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

    /// Why: `genai_1_37` writes the ≥1.37 shape (parts) and leaves no other shape's content
    /// beside it; the others write theirs.
    #[test]
    fn each_dialect_writes_its_own_shape() {
        let inp = [Msg {
            role: "user".into(),
            text: "hi".into(),
        }];
        let out = Msg {
            role: "assistant".into(),
            text: "yo".into(),
        };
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
        let inp = [Msg {
            role: "user".into(),
            text: "hi".into(),
        }];
        let out = Msg {
            role: "assistant".into(),
            text: "yo".into(),
        };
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
            &[Msg {
                role: "user".into(),
                text: "x".into(),
            }],
            &Msg {
                role: "assistant".into(),
                text: "y".into(),
            },
            "c",
        );
        assert_eq!(Mapping::GenaiOnly.apply(call.clone()), Some(call));
        let tool = Span {
            attributes: vec![("gen_ai.tool.name".into(), s("search"))],
            ..Span::default()
        };
        assert!(Mapping::GenaiOnly.apply(tool).is_some());
    }

    /// Why: a call already in the destination's dialect is not rewritten (tool calls and parts
    /// the mapping does not model stay), and a Langfuse mapping tells errors and users.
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
