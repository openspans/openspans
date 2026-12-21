//! The `GenAi` view of a span: what it says about an LLM call, whichever convention wrote it.
//! Computed once per span and only read: normalizing never rewrites the span (docs/PLAN.md
//! §4.2). Conventions read: GenAI semconv (the ≤1.36 event and indexed shapes and the ≥1.37
//! `gen_ai.input.messages` shape), OpenInference, OpenLLMetry/Traceloop, Langfuse, the Vercel
//! AI SDK, Logfire/Pydantic AI and Pi (`pi.coding.*` and `pi.durable.*` spans). Claude Code and
//! Gemini CLI write log records, not spans.
use crate::cost::Prices;
use otlp::{Span, Value};

pub type Json = serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Convention {
    #[default]
    Unknown,
    GenAi137,
    GenAiLegacy,
    OpenInference,
    OpenLlmetry,
    Langfuse,
    VercelAi,
    Logfire,
    Pi,
}

impl Convention {
    pub fn name(self) -> &'static str {
        match self {
            Convention::Unknown => "unknown",
            Convention::GenAi137 => "gen_ai",
            Convention::GenAiLegacy => "gen_ai_legacy",
            Convention::OpenInference => "openinference",
            Convention::OpenLlmetry => "openllmetry",
            Convention::Langfuse => "langfuse",
            Convention::VercelAi => "vercel_ai",
            Convention::Logfire => "logfire",
            Convention::Pi => "pi",
        }
    }
}

/// A message of a call, in the terms every convention shares: who said it, the text, and the
/// tools it calls. A tool's result is a message of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Msg {
    pub role: String,
    pub text: String,
    pub calls: Vec<ToolCall>,
    /// The id of the tool call that `text` is the result of.
    pub answers: Option<String>,
    /// Its other parts (an image, reasoning), as the source has them.
    pub other: Vec<Json>,
}

impl Msg {
    pub fn new(role: &str, text: &str) -> Msg {
        Msg {
            role: role.into(),
            text: text.into(),
            ..Msg::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.text.is_empty() && self.calls.is_empty() && self.other.is_empty()
    }
}

/// A tool the model asked for. `args` is the JSON text the model wrote: parsed, a long number
/// would be rounded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCall {
    pub id: Option<String>,
    pub name: String,
    pub args: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GenAi {
    pub convention: Convention,
    pub operation: Option<String>,
    pub provider: Option<String>,
    pub request_model: Option<String>,
    pub response_model: Option<String>,
    pub input_tokens: Option<f64>,
    pub output_tokens: Option<f64>,
    pub cost_usd: Option<f64>,
    pub conversation_id: Option<String>,
    pub agent_name: Option<String>,
    pub tool_name: Option<String>,
    pub has_content: bool,
    pub error: bool,
    pub error_type: Option<String>,
    pub error_code: Option<f64>,
    pub duration_ms: f64,
    /// Tags as key and value; a tag from a list is its name and `true`.
    pub tags: Vec<(String, Value)>,
}

pub(crate) fn attr<'a>(kv: &'a [(String, Value)], k: &str) -> Option<&'a Value> {
    kv.iter().find(|(n, _)| n == k).map(|(_, v)| v)
}

pub(crate) fn text(v: &Value) -> Option<String> {
    match v {
        Value::Str(s) => Some(s.clone()),
        Value::Int(i) => Some(i.to_string()),
        Value::Double(d) => Some(d.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Int(i) => Some(*i as f64),
        Value::Double(d) => Some(*d),
        Value::Str(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn str_of(kv: &[(String, Value)], keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| attr(kv, k))
        .find_map(text)
        .filter(|s| !s.is_empty())
}

fn num_of(kv: &[(String, Value)], keys: &[&str]) -> Option<f64> {
    keys.iter().filter_map(|k| attr(kv, k)).find_map(num)
}

pub fn to_json(v: &Value) -> Json {
    match v {
        Value::Empty => Json::Null,
        Value::Str(s) => Json::String(s.clone()),
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => (*i).into(),
        Value::Double(d) => serde_json::Number::from_f64(*d).map_or(Json::Null, Json::Number),
        Value::Bytes(b) => Json::String(String::from_utf8_lossy(b).into_owned()),
        Value::Array(a) => Json::Array(a.iter().map(to_json).collect()),
        Value::Map(m) => Json::Object(m.iter().map(|(k, v)| (k.clone(), to_json(v))).collect()),
    }
}

/// A JSON attribute: the text of one, or a structured value.
fn json_of(v: &Value) -> Option<Json> {
    match v {
        Value::Str(s) => serde_json::from_str(s).ok(),
        Value::Array(_) | Value::Map(_) => Some(to_json(v)),
        _ => None,
    }
}

/// A JSON value as text: a string as it is, anything else as JSON.
pub(crate) fn json_text(j: &Json) -> String {
    j.as_str().map_or_else(|| j.to_string(), str::to_string)
}

fn first<'a>(j: &'a Json, keys: &[&str]) -> Option<&'a Json> {
    keys.iter().filter_map(|k| j.get(k)).find(|v| !v.is_null())
}

/// What a list holds: an array's items, those of a list flattened to `0`, `1`…, or the one thing
/// that stands in a list's place.
fn items(j: &Json) -> Vec<&Json> {
    match j {
        Json::Null => vec![],
        Json::Array(a) => a.iter().collect(),
        Json::Object(o) => {
            let mut at: Vec<(u32, &Json)> = (o.iter())
                .filter_map(|(k, v)| Some((k.parse().ok()?, v)))
                .collect();
            if at.is_empty() {
                return vec![j];
            }
            at.sort_by_key(|(i, _)| *i);
            at.into_iter().map(|(_, v)| v).collect()
        }
        _ => vec![j],
    }
}

/// The names of the id that ties a tool's result to its call: OpenAI's Responses API, the Vercel
/// AI SDK, Anthropic, and everyone else (last: the Responses API has another `id` too).
const CALL_ID: [&str; 4] = ["call_id", "toolCallId", "tool_use_id", "id"];

/// `{id, name, arguments}`, its last two under `function` (OpenAI) or the whole under `tool_call`
/// (OpenInference).
fn tool_call(j: &Json) -> Option<ToolCall> {
    let j = j.get("tool_call").unwrap_or(j);
    let f = j.get("function").unwrap_or(j);
    Some(ToolCall {
        id: first(j, &CALL_ID).map(json_text),
        name: json_text(first(f, &["name", "toolName"])?),
        args: first(f, &["arguments", "input", "args"]).map(json_text),
    })
}

/// Reads one part of a message's content into `m`; a tool's result ends `m` and is a message of
/// its own.
fn part(p: &Json, m: &mut Msg, out: &mut Vec<Msg>) {
    let said = p.get("message_content").unwrap_or(p);
    let kind = said.get("type").and_then(Json::as_str).unwrap_or("text");
    match kind {
        "tool_call" | "tool-call" | "tool_use" | "function" | "function_call" => {
            if let Some(c) = tool_call(p) {
                // (OpenInference may list a call twice: among the parts and in `tool_calls`)
                if c.id.is_none() || !m.calls.contains(&c) {
                    m.calls.push(c);
                }
                return;
            }
        }
        "tool_call_response" | "tool-result" | "tool_result" | "function_call_output" => {
            let id = first(p, &CALL_ID);
            let body = first(p, &["response", "output", "result", "content"]);
            if id.or(body).is_some() {
                let next = Msg::new(&m.role, "");
                out.extend(Some(std::mem::replace(m, next)).filter(|m| !m.is_empty()));
                out.push(Msg {
                    answers: id.map(json_text),
                    ..Msg::new("tool", &body.map(json_text).unwrap_or_default())
                });
                return;
            }
        }
        "text" | "input_text" | "output_text" => {
            let text = first(said, &["text", "content"]).unwrap_or(said);
            if let Some(t) = text.as_str() {
                if !m.text.is_empty() {
                    m.text.push('\n');
                }
                m.text.push_str(t);
                return;
            }
        }
        _ => {}
    }
    m.other.push(p.clone());
}

/// One message object of any convention, whose tool results are messages of their own; none if
/// it is not a message.
fn message(j: &Json, default_role: &str) -> Vec<Msg> {
    let role = j.get("role").and_then(Json::as_str);
    let mut m = Msg::new(role.unwrap_or(default_role), "");
    let mut out = vec![];
    // (`function_call`: the one call OpenAI's API had before `tool_calls`)
    for c in first(j, &["tool_calls", "function_call"])
        .map(items)
        .unwrap_or_default()
    {
        match tool_call(c) {
            Some(c) => m.calls.push(c),
            None => m.other.push(c.clone()),
        }
    }
    m.answers = first(j, &["tool_call_id"])
        .or_else(|| first(j, &["id"]).filter(|_| m.role == "tool"))
        .map(json_text);
    let mut content = first(j, &["content"]);
    if let (Some(_), Some(c)) = (&m.answers, content) {
        out.push(Msg {
            answers: m.answers.take(),
            ..Msg::new("tool", &json_text(c))
        });
        content = None;
    }
    for p in (["contents", "parts", "text", "message"].iter())
        .filter_map(|k| j.get(k))
        .flat_map(items)
    {
        part(p, &mut m, &mut out);
    }
    // (OpenInference may write a message's text twice: as `content` and among `contents`)
    for p in content.map(items).unwrap_or_default() {
        if p.as_str().is_none_or(|t| t != m.text) {
            part(p, &mut m, &mut out);
        }
    }
    if !m.is_empty() || (out.is_empty() && role.is_some()) {
        out.push(m);
    }
    out
}

/// Messages from any JSON shape: a list of messages (or of what stands for one: a part, a text),
/// one message, a `{messages}` or `{system, prompt}` object, or plain text (a user message, or
/// `default_role`). None if it holds none.
pub fn msgs_from_json(j: &Json, default_role: &str) -> Vec<Msg> {
    match j {
        Json::String(s) => return vec![Msg::new(default_role, s)],
        Json::Array(a) => {
            let mut read: Vec<_> = (a.iter())
                .map(|m| msgs_from_json(m, default_role))
                .collect();
            if read.iter().any(|ms| !ms.is_empty()) {
                // (among messages, what is not one is kept too)
                for (ms, j) in read.iter_mut().zip(a).filter(|(ms, _)| ms.is_empty()) {
                    ms.push(Msg {
                        other: vec![j.clone()],
                        ..Msg::new(default_role, "")
                    });
                }
            }
            return read.concat();
        }
        _ => {}
    }
    if let Some(m) = first(j, &["messages", "prompt"]) {
        let system =
            first(j, &["system"]).map(|s| message(&serde_json::json!({ "content": s }), "system"));
        let mut out = system.unwrap_or_default();
        out.extend(msgs_from_json(m, default_role));
        return out;
    }
    if j.get("type").is_some() && j.get("role").is_none() {
        let read = message(&serde_json::json!({ "parts": [j] }), default_role);
        if read.iter().all(|m| m.other.is_empty()) {
            return read;
        }
    }
    let m = j.get("message").filter(|m| m.is_object());
    message(m.unwrap_or(j), default_role)
}

/// The messages of a list flattened to `prefix.N.…` attributes.
fn indexed(kv: &[(String, Value)], prefix: &str, default_role: &str) -> Vec<Msg> {
    let mut list = Json::Null;
    for (k, v) in kv {
        let path = k.strip_prefix(prefix).and_then(|r| r.strip_prefix('.'));
        let Some(path) = path.filter(|p| p.starts_with(|c: char| c.is_ascii_digit())) else {
            continue;
        };
        // (no convention nests deeper, and a hostile key must not recurse)
        let at = path.splitn(8, '.').fold(&mut list, |j, k| {
            if !j.is_object() {
                *j = Json::Object(Default::default());
            }
            &mut j[k]
        });
        *at = to_json(v);
    }
    items(&list)
        .into_iter()
        // (OpenInference nests each item under `message`)
        .flat_map(|m| message(m.get("message").unwrap_or(m), default_role))
        .collect()
}

fn json_msgs(kv: &[(String, Value)], key: &str, role: &str) -> Vec<Msg> {
    let Some(v) = attr(kv, key) else {
        return vec![];
    };
    msgs_from_json(&json_of(v).unwrap_or_else(|| to_json(v)), role)
}

fn first_non_empty(sources: Vec<Vec<Msg>>) -> Vec<Msg> {
    sources
        .into_iter()
        .find(|m| !m.is_empty())
        .unwrap_or_default()
}

/// A message event: the fields of the message are its attributes, a choice's under `message`.
/// Fields that are not text may come as JSON text.
fn event_msgs(attrs: &[(String, Value)], role: &str) -> Vec<Msg> {
    let mut m = serde_json::json!({ "role": role });
    for (k, v) in attrs {
        let json = match k.as_str() {
            "message" => json_of(v).filter(Json::is_object),
            "tool_calls" | "content" if role != "tool" => json_of(v).filter(Json::is_array),
            _ => None,
        };
        m[k] = json.unwrap_or_else(|| to_json(v));
    }
    message(
        m.get("message").filter(|m| m.is_object()).unwrap_or(&m),
        role,
    )
}

/// Pydantic AI's lists of message events (`events` on a model request, `all_messages_events`
/// on a run): items named by `event.name` (`gen_ai.choice` is the answer), or, unnamed, input
/// messages then the answer (the trailing assistant messages).
fn logfire_split(span: &Span) -> (Vec<Msg>, Vec<Msg>) {
    let kv = &span.attributes;
    let Some(Json::Array(items)) = ["events", "all_messages_events"]
        .iter()
        .find_map(|k| json_of(attr(kv, k)?))
    else {
        return (vec![], vec![]);
    };
    let named = |i: &Json| {
        i.get("event.name")
            .and_then(Json::as_str)
            .map(str::to_string)
    };
    if items.iter().any(|i| named(i).is_some()) {
        let (out, inp): (Vec<&Json>, Vec<&Json>) = items
            .iter()
            .partition(|i| named(i).as_deref() == Some("gen_ai.choice"));
        let msgs = |v: Vec<&Json>, role: &str| {
            v.into_iter()
                .flat_map(|j| msgs_from_json(j, role))
                .collect()
        };
        return (msgs(inp, "user"), msgs(out, "assistant"));
    }
    let all = msgs_from_json(&Json::Array(items), "user");
    let cut = all
        .iter()
        .rposition(|m| m.role != "assistant")
        .map_or(0, |i| i + 1);
    let (i, o) = all.split_at(cut);
    (i.to_vec(), o.to_vec())
}

/// The messages sent to the model, from whichever shape holds them.
pub fn input_messages(span: &Span) -> Vec<Msg> {
    let kv = &span.attributes;
    let events: Vec<Msg> = (span.events.iter())
        .filter_map(|e| {
            let role = e.name.strip_prefix("gen_ai.")?.strip_suffix(".message")?;
            ["system", "user", "assistant", "tool"]
                .contains(&role)
                .then(|| event_msgs(&e.attributes, role))
        })
        .flatten()
        .collect();
    let mut input = first_non_empty(vec![
        json_msgs(kv, "gen_ai.input.messages", "user"),
        indexed(kv, "gen_ai.prompt", "user"),
        indexed(kv, "llm.input_messages", "user"),
        events,
        json_msgs(kv, "langfuse.observation.input", "user"),
        json_msgs(kv, "ai.prompt.messages", "user"),
        json_msgs(kv, "ai.prompt", "user"),
        logfire_split(span).0,
        json_msgs(kv, "input.value", "user"),
        json_msgs(kv, "traceloop.entity.input", "user"),
    ]);
    // GenAI semconv >= 1.37 carries system instructions beside `gen_ai.input.messages`.
    if !input.first().is_some_and(|m| m.role == "system") {
        let mut sys = json_msgs(kv, "gen_ai.system_instructions", "system");
        if !sys.is_empty() {
            sys.extend(input);
            input = sys;
        }
    }
    input
}

/// The model's answer, from whichever shape holds it.
pub fn output_messages(span: &Span) -> Vec<Msg> {
    let kv = &span.attributes;
    let choices: Vec<Msg> = (span.events.iter())
        .filter(|e| e.name == "gen_ai.choice")
        .flat_map(|e| event_msgs(&e.attributes, "assistant"))
        .collect();
    let vercel = serde_json::json!({
        "content": attr(kv, "ai.response.text").or(attr(kv, "ai.response.object")).map(to_json),
        "tool_calls": attr(kv, "ai.response.toolCalls").and_then(json_of),
    });
    first_non_empty(vec![
        json_msgs(kv, "gen_ai.output.messages", "assistant"),
        indexed(kv, "gen_ai.completion", "assistant"),
        indexed(kv, "llm.output_messages", "assistant"),
        choices,
        json_msgs(kv, "langfuse.observation.output", "assistant"),
        message(&vercel, "assistant"),
        logfire_split(span).1,
        json_msgs(kv, "output.value", "assistant"),
        json_msgs(kv, "traceloop.entity.output", "assistant"),
    ])
}

fn operation(kv: &[(String, Value)]) -> Option<String> {
    let lower = |k: &str| str_of(kv, &[k]).map(|s| s.to_lowercase());
    if let Some(o) = str_of(kv, &["gen_ai.operation.name"]) {
        return Some(o);
    }
    let by = |k: &str| match k {
        "llm" | "generation" | "chat" => Some("chat"),
        "completion" | "text_completion" => Some("text_completion"),
        "embedding" | "embeddings" => Some("embeddings"),
        "tool" => Some("execute_tool"),
        "agent" => Some("invoke_agent"),
        "retriever" | "retrieval" => Some("retrieval"),
        _ => None,
    };
    for key in ["openinference.span.kind", "langfuse.observation.type"] {
        if let Some(op) = lower(key).as_deref().and_then(by) {
            return Some(op.into());
        }
    }
    if let Some(t) = lower("llm.request.type") {
        return by(&t).map(Into::into);
    }
    if let Some(op) = lower("traceloop.span.kind").as_deref().and_then(by) {
        return Some(op.into());
    }
    let id = str_of(kv, &["ai.operationId"])?;
    let op = match () {
        () if id.starts_with("ai.embed") => "embeddings",
        () if id.starts_with("ai.toolCall") => "execute_tool",
        () if id.starts_with("ai.generate") || id.starts_with("ai.stream") => "chat",
        () => return None,
    };
    Some(op.into())
}

fn convention(span: &Span) -> Convention {
    let has = |p: &str| span.attributes.iter().any(|(k, _)| k.starts_with(p));
    let ev = |p: &str| span.events.iter().any(|e| e.name.starts_with(p));
    match () {
        () if span.name.starts_with("pi.coding.") || span.name.starts_with("pi.durable.") => {
            Convention::Pi
        }
        () if has("langfuse.") => Convention::Langfuse,
        () if has("openinference.") || has("llm.model_name") || has("llm.input_messages") => {
            Convention::OpenInference
        }
        () if has("ai.") && (has("ai.model.") || has("ai.operationId")) => Convention::VercelAi,
        () if has("traceloop.") || has("llm.usage.") => Convention::OpenLlmetry,
        () if has("logfire.") || has("all_messages_events") => Convention::Logfire,
        () if has("gen_ai.input.messages") || has("gen_ai.output.messages") => Convention::GenAi137,
        () if has("gen_ai.prompt") || has("gen_ai.completion") || ev("gen_ai.") => {
            Convention::GenAiLegacy
        }
        () if has("gen_ai.") => Convention::GenAi137,
        () => Convention::Unknown,
    }
}

fn json_num(kv: &[(String, Value)], key: &str, names: &[&str]) -> Option<f64> {
    let j = json_of(attr(kv, key)?)?;
    names.iter().find_map(|n| j.get(*n)?.as_f64())
}

fn tags(kv: &[(String, Value)]) -> Vec<(String, Value)> {
    let mut out = vec![];
    for (k, v) in kv {
        if let Some(t) = k
            .strip_prefix("untrace.tags.")
            .or_else(|| k.strip_prefix("tag."))
        {
            if t == "tags" {
                list_tags(v, &mut out);
            } else {
                out.push((t.to_string(), v.clone()));
            }
        } else if k == "langfuse.trace.tags" || k == "langfuse.tags" {
            list_tags(v, &mut out);
        }
    }
    out
}

fn list_tags(v: &Value, out: &mut Vec<(String, Value)>) {
    let names: Vec<String> = match v {
        Value::Array(a) => a.iter().filter_map(text).collect(),
        Value::Str(s) => match serde_json::from_str::<Vec<String>>(s) {
            Ok(l) => l,
            Err(_) => vec![s.clone()],
        },
        _ => vec![],
    };
    out.extend(names.into_iter().map(|n| (n, Value::Bool(true))));
}

impl GenAi {
    /// The view of `span`; with `prices`, a cost the span does not state is worked out from its
    /// tokens.
    pub fn of(span: &Span, prices: Option<&Prices>) -> GenAi {
        let kv = &span.attributes[..];
        let convention = convention(span);
        let pi = convention == Convention::Pi;
        // Pi writes bare `provider`, `model`, `stop` and `outcome`: read only on its own spans.
        let pi_attr = |k: &str| if pi { str_of(kv, &[k]) } else { None };
        let provider = str_of(
            kv,
            &[
                "gen_ai.provider.name",
                "gen_ai.system",
                "llm.provider",
                "llm.system",
            ],
        )
        .or_else(|| {
            let p = str_of(kv, &["ai.model.provider"])?;
            Some(p.split('.').next().unwrap_or(&p).to_string())
        })
        .or_else(|| pi_attr("provider"));
        let request_model = str_of(
            kv,
            &[
                "gen_ai.request.model",
                "llm.model_name",
                "langfuse.observation.model.name",
                "ai.model.id",
                "llm.request.model",
            ],
        )
        .or_else(|| pi_attr("model"));
        let response_model = str_of(
            kv,
            &[
                "gen_ai.response.model",
                "ai.response.model",
                "llm.response.model",
            ],
        );
        let usage = |name: &str, otel: &str, oi: &str| {
            num_of(
                kv,
                &[
                    &format!("gen_ai.usage.{otel}_tokens"),
                    &format!("gen_ai.usage.{name}_tokens"),
                    oi,
                    &format!("llm.usage.{name}_tokens"),
                    &format!("ai.usage.{name}Tokens"),
                    &format!("ai.usage.{otel}Tokens"),
                ],
            )
            .or_else(|| {
                json_num(
                    kv,
                    "langfuse.observation.usage_details",
                    &[
                        otel,
                        name,
                        &format!("{name}_tokens"),
                        &format!("{otel}_tokens"),
                    ],
                )
            })
        };
        let input_tokens = usage("prompt", "input", "llm.token_count.prompt");
        let output_tokens = usage("completion", "output", "llm.token_count.completion");
        let model = response_model.as_deref().or(request_model.as_deref());
        let cost_usd = num_of(kv, &["gen_ai.usage.cost", "llm.cost.total"])
            .or_else(|| json_num(kv, "langfuse.observation.cost_details", &["total"]))
            .or_else(|| prices?.cost(model?, input_tokens, output_tokens))
            .or_else(|| prices?.cost(request_model.as_deref()?, input_tokens, output_tokens));
        let tool_or_agent = |op: &str, keys: &[&str]| {
            str_of(kv, keys).or_else(|| {
                (operation(kv).as_deref() == Some(op))
                    .then(|| str_of(kv, &["traceloop.entity.name"]))?
            })
        };
        let exception = |k: &str| {
            span.events
                .iter()
                .filter(|e| e.name == "exception")
                .find_map(|e| str_of(&e.attributes, &[k]))
        };
        let error_type = str_of(kv, &["error.type"]).or_else(|| exception("exception.type"));
        let error_code = num_of(kv, &["error.code"]).or_else(|| {
            num_of(kv, &["http.response.status_code", "http.status_code"]).filter(|c| *c >= 400.0)
        });
        GenAi {
            convention,
            operation: operation(kv).or_else(|| match span.name.as_str() {
                _ if !pi => None,
                "pi.coding.run" => Some("invoke_agent".into()),
                "pi.coding.model" => Some("chat".into()),
                "pi.coding.tool" => Some("execute_tool".into()),
                _ => None,
            }),
            provider,
            request_model,
            response_model,
            input_tokens,
            output_tokens,
            cost_usd,
            conversation_id: str_of(
                kv,
                &[
                    "gen_ai.conversation.id",
                    "session.id",
                    "langfuse.session.id",
                    "ai.telemetry.metadata.sessionId",
                ],
            ),
            agent_name: tool_or_agent("invoke_agent", &["gen_ai.agent.name", "agent.name"])
                .or_else(|| (span.name == "pi.coding.run").then(|| "pi".into())),
            tool_name: tool_or_agent(
                "execute_tool",
                &["gen_ai.tool.name", "tool.name", "ai.toolCall.name"],
            ),
            has_content: !input_messages(span).is_empty() || !output_messages(span).is_empty(),
            error: span.status_code == 2
                || error_type.is_some()
                || (pi
                    && match span.name.as_str() {
                        "pi.coding.tool" => pi_attr("outcome").as_deref() == Some("error"),
                        "pi.coding.model" => pi_attr("stop").as_deref() == Some("error"),
                        _ => false,
                    }),
            error_type,
            error_code,
            duration_ms: span.end_ns.saturating_sub(span.start_ns) as f64 / 1e6,
            tags: tags(kv),
        }
    }

    /// Whether the span is part of an LLM call or an agent's work.
    pub fn is_genai(&self) -> bool {
        self.convention == Convention::Pi
            || self.operation.is_some()
            || self.request_model.is_some()
            || self.provider.is_some()
            || self.agent_name.is_some()
            || self.tool_name.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use otlp::Event;

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    fn span(attrs: Vec<(&str, Value)>) -> Span {
        Span {
            start_ns: 1_000_000,
            end_ns: 251_000_000,
            attributes: attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            ..Span::default()
        }
    }

    /// Why: the same call reads the same whichever convention wrote it; each convention's
    /// names are read (the golden fixtures cover whole exports, these the individual keys).
    #[test]
    fn each_convention_fills_the_view() {
        let oi = GenAi::of(
            &span(vec![
                ("openinference.span.kind", s("LLM")),
                ("llm.model_name", s("gpt-4o")),
                ("llm.provider", s("openai")),
                ("llm.token_count.prompt", Value::Int(10)),
                ("llm.token_count.completion", Value::Int(5)),
            ]),
            None,
        );
        assert_eq!(oi.convention, Convention::OpenInference);
        assert_eq!(
            (oi.operation.as_deref(), oi.request_model.as_deref()),
            (Some("chat"), Some("gpt-4o"))
        );
        assert_eq!((oi.input_tokens, oi.output_tokens), (Some(10.0), Some(5.0)));
        let vercel = GenAi::of(
            &span(vec![
                ("ai.operationId", s("ai.generateText.doGenerate")),
                ("ai.model.id", s("gpt-4o-mini")),
                ("ai.model.provider", s("openai.chat")),
                ("ai.usage.promptTokens", Value::Int(7)),
                ("ai.usage.completionTokens", Value::Int(3)),
            ]),
            None,
        );
        assert_eq!(vercel.convention, Convention::VercelAi);
        assert_eq!(vercel.provider.as_deref(), Some("openai"));
        assert_eq!(
            (vercel.input_tokens, vercel.output_tokens),
            (Some(7.0), Some(3.0))
        );
        let lf = GenAi::of(
            &span(vec![
                ("langfuse.observation.type", s("generation")),
                ("langfuse.observation.model.name", s("claude-3-5-haiku")),
                (
                    "langfuse.observation.usage_details",
                    s(r#"{"input": 4, "output": 2}"#),
                ),
                ("langfuse.observation.cost_details", s(r#"{"total": 0.5}"#)),
                ("langfuse.trace.tags", Value::Array(vec![s("beta")])),
            ]),
            None,
        );
        assert_eq!((lf.input_tokens, lf.cost_usd), (Some(4.0), Some(0.5)));
        assert_eq!(lf.tags, [("beta".to_string(), Value::Bool(true))]);
        let tl = GenAi::of(
            &span(vec![
                ("traceloop.span.kind", s("workflow")),
                ("llm.request.type", s("chat")),
                ("llm.usage.prompt_tokens", Value::Int(2)),
                ("gen_ai.request.model", s("gpt-4")),
            ]),
            None,
        );
        assert_eq!(
            (tl.convention, tl.operation.as_deref(), tl.input_tokens),
            (Convention::OpenLlmetry, Some("chat"), Some(2.0))
        );
    }

    /// Why: a call that states no cost still has one when its model has a price; a stated cost wins.
    #[test]
    fn cost_is_stated_or_priced() {
        let base = vec![
            ("gen_ai.request.model", s("gpt-4o")),
            ("gen_ai.usage.input_tokens", Value::Int(1_000_000)),
            ("gen_ai.usage.output_tokens", Value::Int(0)),
        ];
        let p = Prices::builtin();
        assert_eq!(GenAi::of(&span(base.clone()), Some(p)).cost_usd, Some(2.5));
        assert_eq!(GenAi::of(&span(base.clone()), None).cost_usd, None);
        let mut stated = base;
        stated.push(("gen_ai.usage.cost", Value::Double(9.0)));
        assert_eq!(GenAi::of(&span(stated), Some(p)).cost_usd, Some(9.0));
    }

    /// Why: errors are told by the status or an `error.type`; the type and the code (429) are
    /// what a route on "error" reads; duration is in ms.
    #[test]
    fn errors_codes_and_durations() {
        let mut sp = span(vec![
            ("error.type", s("timeout")),
            ("http.response.status_code", Value::Int(429)),
        ]);
        sp.events.push(Event {
            name: "exception".into(),
            attributes: vec![("exception.type".into(), s("RateLimit"))],
            ..Event::default()
        });
        let g = GenAi::of(&sp, None);
        assert!(g.error);
        assert_eq!(
            (g.error_type.as_deref(), g.error_code, g.duration_ms),
            (Some("timeout"), Some(429.0), 250.0)
        );
        let mut bad = span(vec![]);
        bad.status_code = 2;
        assert!(GenAi::of(&bad, None).error);
        let ok = GenAi::of(
            &span(vec![("http.response.status_code", Value::Int(200))]),
            None,
        );
        assert!(!ok.error && ok.error_code.is_none());
        let by_event = {
            let mut sp = span(vec![]);
            sp.events.push(Event {
                name: "exception".into(),
                attributes: vec![("exception.type".into(), s("Boom"))],
                ..Event::default()
            });
            GenAi::of(&sp, None)
        };
        assert_eq!(by_event.error_type.as_deref(), Some("Boom"));
    }

    /// Why: tags come from three places and a route reads them one way.
    #[test]
    fn tags_are_read_from_untrace_langfuse_and_tag_keys() {
        let g = GenAi::of(
            &span(vec![
                ("untrace.tags.team", s("search")),
                ("tag.tags", Value::Str(r#"["a","b"]"#.into())),
                ("langfuse.trace.tags", Value::Array(vec![s("c")])),
            ]),
            None,
        );
        let names: Vec<&str> = g.tags.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["team", "a", "b", "c"]);
    }

    /// Why: content is found in every shape, so `has_content` and the mappings see a prompt
    /// whoever wrote it (indexed, events, JSON, plain text).
    #[test]
    fn messages_are_read_from_every_shape() {
        let m = Msg::new;
        let sp137 = span(vec![
            (
                "gen_ai.input.messages",
                s(r#"[{"role":"user","parts":[{"type":"text","content":"hi"}]}]"#),
            ),
            (
                "gen_ai.output.messages",
                s(
                    r#"[{"role":"assistant","parts":[{"type":"text","content":"yo"}],"finish_reason":"stop"}]"#,
                ),
            ),
        ]);
        assert_eq!(input_messages(&sp137), [m("user", "hi")]);
        assert_eq!(output_messages(&sp137), [m("assistant", "yo")]);
        let indexed_sp = span(vec![
            ("gen_ai.prompt.0.role", s("system")),
            ("gen_ai.prompt.0.content", s("be brief")),
            ("gen_ai.prompt.1.role", s("user")),
            ("gen_ai.prompt.1.content", s("hi")),
            ("gen_ai.completion.0.content", s("yo")),
        ]);
        assert_eq!(
            input_messages(&indexed_sp),
            [m("system", "be brief"), m("user", "hi")]
        );
        assert_eq!(output_messages(&indexed_sp), [m("assistant", "yo")]);
        let mut events = span(vec![]);
        events.events = vec![
            Event {
                name: "gen_ai.user.message".into(),
                attributes: vec![("content".into(), s("hi"))],
                ..Event::default()
            },
            Event {
                name: "gen_ai.choice".into(),
                attributes: vec![(
                    "message".into(),
                    s(r#"{"role":"assistant","content":"yo"}"#),
                )],
                ..Event::default()
            },
        ];
        assert_eq!(input_messages(&events), [m("user", "hi")]);
        assert_eq!(output_messages(&events), [m("assistant", "yo")]);
        let vercel = span(vec![
            (
                "ai.prompt.messages",
                s(r#"[{"role":"user","content":[{"type":"text","text":"hi"}]}]"#),
            ),
            ("ai.response.text", s("yo")),
        ]);
        assert_eq!(
            (input_messages(&vercel), output_messages(&vercel)),
            (vec![m("user", "hi")], vec![m("assistant", "yo")])
        );
        let plain = span(vec![
            ("input.value", s("hello")),
            ("output.value", s("world")),
        ]);
        assert_eq!(
            (input_messages(&plain), output_messages(&plain)),
            (vec![m("user", "hello")], vec![m("assistant", "world")])
        );
        assert!(input_messages(&span(vec![])).is_empty());
        assert!(!GenAi::of(&span(vec![]), None).has_content && GenAi::of(&plain, None).has_content);
        let sys137 = span(vec![
            (
                "gen_ai.system_instructions",
                s(r#"[{"type":"text","content":"Be brief."}]"#),
            ),
            (
                "gen_ai.input.messages",
                s(r#"[{"role":"user","parts":[{"type":"text","content":"hi"}]}]"#),
            ),
        ]);
        assert_eq!(
            input_messages(&sys137),
            [m("system", "Be brief."), m("user", "hi")]
        );
        let logfire_events = span(vec![
            ("logfire.msg", s("chat")),
            (
                "events",
                s(
                    r#"[{"event.name":"gen_ai.system.message","role":"system","content":"Be brief."},{"event.name":"gen_ai.user.message","role":"user","content":"hi"},{"event.name":"gen_ai.choice","index":0,"message":{"role":"assistant","content":"yo"}}]"#,
                ),
            ),
        ]);
        assert_eq!(
            input_messages(&logfire_events),
            [m("system", "Be brief."), m("user", "hi")]
        );
        assert_eq!(output_messages(&logfire_events), [m("assistant", "yo")]);
        let all_messages = span(vec![("all_messages_events", s("[]"))]);
        assert!(input_messages(&all_messages).is_empty());
        assert_eq!(
            GenAi::of(&all_messages, None).convention,
            Convention::Logfire
        );
    }

    /// Why: each API and SDK has its own shape for a tool call and its result (the captured
    /// traces in `tests/conventions.rs` cover five; these are the others), and what a message
    /// holds besides stays with it.
    #[test]
    fn tool_calls_are_read_from_every_shape() {
        let call = |args: &str| Msg {
            calls: vec![ToolCall {
                id: Some("c1".into()),
                name: "find".into(),
                args: Some(args.into()),
            }],
            ..Msg::new("assistant", "")
        };
        let result = |text: &str| Msg {
            answers: Some("c1".into()),
            ..Msg::new("tool", text)
        };
        let user = Msg::new("user", "hi");
        let read = |j: &str| msgs_from_json(&serde_json::from_str(j).unwrap(), "assistant");
        // Anthropic: a result is a part of the user's message.
        assert_eq!(
            read(
                r#"[{"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"find","input":{"a":1}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"x"},{"type":"text","text":"hi"}]}]"#
            ),
            [call(r#"{"a":1}"#), result("x"), user.clone()]
        );
        // OpenAI's Responses API: calls and results are items beside the messages.
        let reasoning = r#"{"summary":[],"type":"reasoning"}"#;
        assert_eq!(
            read(&format!(
                r#"[{{"role":"user","content":[{{"type":"input_text","text":"hi"}}]}},{reasoning},
                {{"type":"function_call","id":"fc_9","call_id":"c1","name":"find","arguments":"{{}}"}},
                {{"type":"function_call_output","call_id":"c1","output":"x"}}]"#
            )),
            [
                user.clone(),
                Msg {
                    other: vec![serde_json::from_str(reasoning).unwrap()],
                    ..Msg::new("assistant", "")
                },
                call("{}"),
                result("x")
            ]
        );
        // OpenAI's chat API before `tool_calls`.
        let old = read(
            r#"{"role":"assistant","content":null,"function_call":{"name":"find","arguments":"{}"}}"#,
        );
        assert_eq!(
            (&*old[0].calls[0].name, &old[0].calls[0].id),
            ("find", &None)
        );
        // A result that names neither its call nor what it returned is kept whole.
        let odd = read(r#"{"role":"user","content":[{"type":"tool_result","is_error":true}]}"#);
        assert_eq!((odd.len(), odd[0].other.len()), (1, 1));
        // GenAI semconv's events: a result's id is `id`, and its text is not parsed.
        let mut events = span(vec![]);
        let event = |name: &str, kv: Vec<(&str, Value)>| Event {
            name: name.into(),
            attributes: span(kv).attributes,
            ..Event::default()
        };
        let calls =
            r#"[{"id":"c1","type":"function","function":{"name":"find","arguments":"{}"}}]"#;
        events.events = vec![
            event("gen_ai.assistant.message", vec![("tool_calls", s(calls))]),
            event(
                "gen_ai.tool.message",
                vec![("content", s("[1]")), ("id", s("c1"))],
            ),
        ];
        assert_eq!(input_messages(&events), [call("{}"), result("[1]")]);
        // OpenInference's ordered parts repeat the text and the calls.
        let at = "llm.output_messages.0.message";
        let kv = [
            ("role", "assistant"),
            ("content", "Let me see."),
            ("contents.0.message_content.type", "text"),
            ("contents.0.message_content.text", "Let me see."),
            ("contents.1.message_content.type", "tool_use"),
            ("contents.1.tool_call.id", "c1"),
            ("contents.1.tool_call.function.name", "find"),
            ("contents.1.tool_call.function.arguments", "{}"),
            ("tool_calls.0.tool_call.id", "c1"),
            ("tool_calls.0.tool_call.function.name", "find"),
            ("tool_calls.0.tool_call.function.arguments", "{}"),
        ];
        let mut oi = span(vec![]);
        oi.attributes = (kv.iter())
            .map(|(k, v)| (format!("{at}.{k}"), s(v)))
            .collect();
        let want = Msg {
            text: "Let me see.".into(),
            ..call("{}")
        };
        assert_eq!(output_messages(&oi), [want]);
    }

    /// Why: a list flattened to attributes is read in the order of its numbers, and a key made
    /// to nest without end, or data that only looks like a part, breaks nothing.
    #[test]
    fn flattened_lists_and_odd_values_are_read_safely() {
        let mut sp = span(vec![]);
        for i in (0..12).rev() {
            let k = format!("gen_ai.prompt.{i}.content");
            sp.attributes.push((k, s(&i.to_string())));
        }
        let deep = format!("gen_ai.prompt.3{}", ".x".repeat(100_000));
        sp.attributes.push((deep, s("y")));
        let texts: Vec<String> = input_messages(&sp).into_iter().map(|m| m.text).collect();
        assert_eq!(texts, (0..12).map(|i| i.to_string()).collect::<Vec<_>>());
        for data in [r#"{"type":"order","total":3}"#, "[1,null]", "[]", "3", "{}"] {
            let sp = span(vec![("input.value", s(data))]);
            assert!(input_messages(&sp).is_empty(), "{data}");
        }
    }

    fn pi(name: &str, attrs: Vec<(&str, Value)>) -> Span {
        Span {
            name: name.into(),
            ..span(attrs)
        }
    }

    /// Why: a Pi run, model message and tool call read as an agent, a chat and a tool call from
    /// the bare names pi-otel writes, so routing and mappings work on them.
    #[test]
    fn pi_coding_spans_fill_the_view() {
        let run = GenAi::of(&pi("pi.coding.run", vec![("outcome", s("done"))]), None);
        assert_eq!(run.convention, Convention::Pi);
        assert_eq!(run.convention.name(), "pi");
        assert_eq!(run.operation.as_deref(), Some("invoke_agent"));
        assert_eq!(run.agent_name.as_deref(), Some("pi"));
        assert!(!run.error && run.is_genai());
        let model = GenAi::of(
            &pi(
                "pi.coding.model",
                vec![
                    ("provider", s("anthropic")),
                    ("model", s("claude-sonnet-4-5")),
                    ("gen_ai.response.model", s("claude-sonnet-4-5-20250929")),
                    ("stop", s("toolUse")),
                ],
            ),
            None,
        );
        assert_eq!(model.convention, Convention::Pi);
        assert_eq!(model.operation.as_deref(), Some("chat"));
        assert_eq!(model.provider.as_deref(), Some("anthropic"));
        assert_eq!(model.request_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(
            model.response_model.as_deref(),
            Some("claude-sonnet-4-5-20250929")
        );
        assert_eq!(model.agent_name, None);
        assert!(!model.error);
        let tool = GenAi::of(
            &pi(
                "pi.coding.tool",
                vec![
                    ("tool.name", s("bash")),
                    ("tool.call_id", s("call_01")),
                    ("outcome", s("done")),
                ],
            ),
            None,
        );
        assert_eq!(tool.operation.as_deref(), Some("execute_tool"));
        assert_eq!(tool.tool_name.as_deref(), Some("bash"));
        assert!(!tool.error);
    }

    /// Why: a failed model message or tool call is an error to routing, however Pi says so.
    #[test]
    fn pi_errors_are_read_from_stop_and_outcome() {
        let bad = |name, k, v| GenAi::of(&pi(name, vec![(k, s(v))]), None).error;
        assert!(bad("pi.coding.model", "stop", "error"));
        assert!(!bad("pi.coding.model", "stop", "aborted"));
        assert!(bad("pi.coding.tool", "outcome", "error"));
        assert!(!bad("pi.coding.tool", "outcome", "done"));
        assert!(
            !bad("pi.coding.run", "outcome", "error"),
            "only tools and models"
        );
        let mut failed = pi("pi.coding.model", vec![]);
        failed.status_code = 2;
        assert!(GenAi::of(&failed, None).error, "the status still counts");
    }

    /// Why: Pi Durable's control spans have no operation, but they belong to the agent's trace,
    /// so `genai_only` must keep them.
    #[test]
    fn pi_durable_spans_are_genai_without_an_operation() {
        let g = GenAi::of(
            &pi("pi.durable.phase", vec![("resumed", Value::Bool(true))]),
            None,
        );
        assert_eq!(g.convention, Convention::Pi);
        assert_eq!(g.operation, None);
        assert!(g.is_genai());
        let sub = GenAi::of(&pi("pi.durable.submit", vec![]), None);
        assert!(sub.is_genai() && sub.operation.is_none());
    }

    /// Why: bare `model` and `provider` are too common to read outside Pi; another span with
    /// them must not become an LLM call.
    #[test]
    fn bare_model_and_provider_are_read_only_for_pi() {
        let other = GenAi::of(&span(vec![("model", s("m1")), ("provider", s("p1"))]), None);
        assert_eq!(other.convention, Convention::Unknown);
        assert_eq!((&other.request_model, &other.provider), (&None, &None));
        assert!(!other.is_genai());
        let named = GenAi::of(
            &pi("pi.coding.model", vec![("gen_ai.provider.name", s("g"))]),
            None,
        );
        assert_eq!(
            named.provider.as_deref(),
            Some("g"),
            "existing keys come first"
        );
    }
}
