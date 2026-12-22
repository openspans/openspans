//! The `GenAi` view of a span: what it says about an LLM call, whichever convention wrote it.
//! Computed once per span and only read: normalizing never rewrites the span (docs/PLAN.md
//! §4.2). Conventions read: GenAI semconv (the ≤1.36 event and indexed shapes and the ≥1.37
//! `gen_ai.input.messages` shape), OpenInference, OpenLLMetry/Traceloop, Langfuse, the Vercel
//! AI SDK, Logfire/Pydantic AI and Pi (`pi.coding.*` and `pi.durable.*` spans). Gemini CLI writes
//! log records, not spans.
use crate::cost::{Prices, Tokens};
use otlp::{Event, Span, Value};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};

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

    /// Whether it holds anything that was said. With content capture off, an SDK still names the
    /// tools that were called.
    fn has_content(&self) -> bool {
        !self.text.is_empty()
            || !self.other.is_empty()
            || self.calls.iter().any(|c| c.args.is_some())
    }
}

/// A tool the model asked for. `args` is the JSON text the model wrote: parsed, a long number
/// would be rounded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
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
    /// Includes the cached tokens below.
    pub input_tokens: Option<f64>,
    pub cache_read_tokens: Option<f64>,
    pub cache_write_tokens: Option<f64>,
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

/// A list's items, or the one thing that stands in a list's place.
fn items(j: &Json) -> &[Json] {
    match j {
        Json::Array(a) => a,
        Json::Null => &[],
        _ => std::slice::from_ref(j),
    }
}

/// Who said message `j`: its `role`, or LangChain's `type`.
fn role_of(j: &Json) -> Option<&str> {
    let named = |k| j.get(k).and_then(Json::as_str);
    named("role").or_else(|| match named("type")? {
        "human" => Some("user"),
        "ai" => Some("assistant"),
        t => ["system", "tool"].into_iter().find(|r| *r == t),
    })
}

/// The object under `j`'s `message`, or `j`.
fn inner(j: &Json) -> &Json {
    j.get("message").filter(|m| m.is_object()).unwrap_or(j)
}

/// The parts of a message that every API has, by the `type` each gives them.
#[derive(PartialEq)]
enum Kind {
    Text,
    Call,
    Result,
}

fn kind(p: &Json) -> Option<Kind> {
    let p = p.get("message_content").unwrap_or(p);
    match p.get("type")?.as_str()? {
        "text" | "input_text" | "output_text" => Some(Kind::Text),
        "tool_call" | "tool-call" | "tool_use" | "function_call" => Some(Kind::Call),
        "tool_call_response" | "tool-result" | "tool_result" | "function_call_output" => {
            Some(Kind::Result)
        }
        _ => None,
    }
}

/// The text of a part that is a string, has the type of a text, or is only `{text}` (Bedrock,
/// Gemini).
fn text_of(p: &Json) -> Option<&str> {
    let said = p.get("message_content").unwrap_or(p);
    let only_text = said.as_object().is_some_and(|o| o.len() == 1);
    let text = match kind(p) {
        Some(Kind::Text) => first(said, &["text", "content", "value"])?,
        None if only_text => said.get("text")?,
        _ => return said.as_str(),
    };
    // (OpenAI's Assistants API: `{text: {value}}`)
    text.get("value").unwrap_or(text).as_str()
}

/// The text of a list that holds only text parts.
fn texts(j: &Json) -> Option<String> {
    let parts = (j.as_array()?.iter()).map(|p| text_of(p).filter(|_| p.is_object()));
    let texts = parts.collect::<Option<Vec<_>>>()?;
    (!texts.is_empty()).then(|| texts.join("\n"))
}

/// A tool's result: its text, or its data as JSON.
fn result(id: Option<&Json>, body: Option<&Json>) -> Msg {
    let text = body.map(|b| texts(b).unwrap_or_else(|| json_text(b)));
    Msg {
        answers: id.map(json_text),
        ..Msg::new("tool", &text.unwrap_or_default())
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
    if let Some(t) = text_of(p) {
        if !m.text.is_empty() {
            m.text.push('\n');
        }
        return m.text.push_str(t);
    }
    if let (Some(Kind::Call), Some(c)) = (kind(p), tool_call(p)) {
        return m.calls.push(c);
    }
    let id = first(p, &CALL_ID);
    let body = first(p, &["response", "output", "result", "content"]);
    if kind(p) == Some(Kind::Result) && id.or(body).is_some() {
        let next = Msg::new(&m.role, "");
        out.extend(Some(std::mem::replace(m, next)).filter(|m| !m.is_empty()));
        return out.push(result(id, body));
    }
    m.other.push(p.clone());
}

/// The message `j` is, in the fields of any convention; a tool's result in it is a message of
/// its own.
fn message(j: &Json, default_role: &str) -> Vec<Msg> {
    let mut m = Msg::new(role_of(j).unwrap_or(default_role), "");
    let mut out = vec![];
    // (`function_call`: the one call OpenAI's API had before `tool_calls`)
    for c in first(j, &["tool_calls", "function_call"]).map_or(&[][..], items) {
        match tool_call(c) {
            Some(c) => m.calls.push(c),
            None => m.other.push(c.clone()),
        }
    }
    let said = first(j, &["content", "text", "prompt", "refusal"]);
    let list = said.filter(|c| c.is_array() || c.is_object());
    let lists = [first(j, &["contents"]), first(j, &["parts"]), list];
    let parts: Vec<&Json> = lists.into_iter().flatten().flat_map(items).collect();
    let tool = |p: &&Json| matches!(kind(p), Some(Kind::Call | Kind::Result));
    let id = first(j, &["tool_call_id"]).or(first(j, &["id"]).filter(|_| m.role == "tool"));
    if id.is_some() && m.is_empty() && !parts.iter().any(tool) {
        return vec![result(id, said.or(lists[0]).or(lists[1]))];
    }
    if let (Some(c), None) = (said, list) {
        m.text = json_text(c);
    }
    // (what has a field of its own may be repeated among the parts: the text by OpenInference
    // and the AI SDK, the calls by OpenInference and LangChain)
    let own = !m.text.is_empty();
    // (a call with an id is known by it and the name: its arguments may be spelled in two ways)
    let known = |c: ToolCall| ToolCall {
        args: c.args.filter(|_| c.id.is_none()),
        ..c
    };
    let called: HashSet<ToolCall> = m.calls.iter().cloned().map(known).collect();
    for p in parts {
        let again = match tool_call(p).filter(|_| kind(p) == Some(Kind::Call)) {
            Some(c) => called.contains(&known(c)),
            None => own && text_of(p).is_some(),
        };
        if !again {
            part(p, &mut m, &mut out);
        }
    }
    if !m.is_empty() || (out.is_empty() && role_of(j).is_some()) {
        out.push(m);
    }
    out
}

/// What holds the messages in a wrapper of them.
fn wrapped(j: &Json) -> Option<&Json> {
    first(j, &["messages"])
        .or(j.get("message").filter(|m| m.is_object()))
        .or(first(j, &["prompt"]))
}

/// The messages in a value that is recognisably messages: text (by `default_role`), a message
/// with a role, a part of a known type, a `{messages}` or `{system, prompt}` wrapper, or a list
/// that holds one of these. Anything else is data, and none.
fn msgs_from_json(j: &Json, default_role: &str) -> Vec<Msg> {
    let whole = |j: &Json| message(&json!({ "role": role_of(j), "content": [j] }), default_role);
    let body = [
        "content",
        "contents",
        "parts",
        "text",
        "tool_calls",
        "refusal",
    ];
    match j {
        Json::String(s) => return vec![Msg::new(default_role, s)],
        Json::Array(a) => {
            let read = a.iter().map(|j| (j, msgs_from_json(j, default_role)));
            let read: Vec<(&Json, Vec<Msg>)> = read.collect();
            // (texts are messages together, and data among data)
            let sure = read.iter().any(|(j, ms)| !j.is_string() && !ms.is_empty());
            if !sure && !a.iter().all(Json::is_string) {
                return vec![];
            }
            let kept = |(j, ms): (&Json, Vec<Msg>)| if ms.is_empty() { whole(j) } else { ms };
            return read.into_iter().flat_map(kept).collect();
        }
        _ if role_of(j).is_some() && body.iter().any(|k| j.get(k).is_some()) => {
            return message(j, default_role);
        }
        _ if kind(j).is_some() => return whole(j),
        _ => {}
    }
    let mut out = wrapped(j).map_or(vec![], |w| msgs_from_json(w, default_role));
    if let (Some(s), false) = (first(j, &["system"]), out.is_empty()) {
        out.splice(0..0, message(&json!({ "content": s }), "system"));
    }
    out
}

/// Turns the maps keyed `0`, `1`… that a flattened list was read into back into lists.
fn listed(j: Json) -> Json {
    match j {
        Json::Object(o) if o.keys().any(|k| k.parse::<u32>().is_ok()) => {
            let at = |(k, v): (String, Json)| Some((k.parse::<u32>().ok()?, listed(v)));
            let by_index: BTreeMap<u32, Json> = o.into_iter().filter_map(at).collect();
            by_index.into_values().collect()
        }
        Json::Object(o) => o.into_iter().map(|(k, v)| (k, listed(v))).collect(),
        _ => j,
    }
}

/// The messages of a list flattened to `prefix.N.…` attributes.
fn indexed(kv: &[(String, Value)], prefix: &str, default_role: &str) -> Vec<Msg> {
    let mut list = json!({});
    for (k, v) in kv {
        let path = k.strip_prefix(prefix).and_then(|r| r.strip_prefix('.'));
        let Some(path) = path.filter(|p| p.starts_with(|c: char| c.is_ascii_digit())) else {
            continue;
        };
        // (no convention nests deeper, and a hostile key must not recurse)
        let at = path.splitn(8, '.').fold(&mut list, |j, k| {
            if !j.is_object() {
                *j = json!({});
            }
            &mut j[k]
        });
        *at = to_json(v);
    }
    // (OpenInference nests each item under `message`)
    let msgs = |m| message(inner(m), default_role);
    items(&listed(list)).iter().flat_map(msgs).collect()
}

/// The messages of a message event, or of a choice, if the span's `input` or output is asked for
/// and its body is one that can be read.
pub(crate) fn event_msgs(e: &Event, input: bool) -> Vec<Msg> {
    let role = match (input, e.name.as_str()) {
        (true, "gen_ai.system.message") => "system",
        (true, "gen_ai.user.message") => "user",
        (true, "gen_ai.assistant.message") => "assistant",
        (true, "gen_ai.tool.message") => "tool",
        (false, "gen_ai.choice") => "assistant",
        _ => return vec![],
    };
    let field = |k: &str| attr(&e.attributes, k);
    let body = field("message").or(field("content"));
    // (a body that is JSON is a message or its parts, or else what someone typed)
    let read = body.and_then(json_of).filter(|j| match j {
        _ if role == "tool" => texts(j).is_some(),
        Json::Array(a) => !a.is_empty() && a.iter().all(Json::is_object),
        _ => role_of(j).is_some() || (j.is_object() && field("message").is_some()),
    });
    let mut m = match read {
        Some(m) if m.is_object() => m,
        parts => json!({ "content": parts.or(body.map(to_json)) }),
    };
    // (GenAI semconv 1.36 has these beside the message)
    for k in ["tool_calls", "id"] {
        if let (None, Some(v)) = (first(&m, &[k]), field(k)) {
            // (the calls are JSON; an id is a name, whatever it reads as)
            let calls = json_of(v).filter(|_| k == "tool_calls");
            m[k] = calls.unwrap_or_else(|| to_json(v));
        }
    }
    let mut msgs = message(&m, role);
    msgs.retain(|m| !m.is_empty() || m.answers.is_some());
    msgs
}

/// One side of Pydantic AI's lists of message events (`events` on a model request,
/// `all_messages_events` on a run): items named by `event.name` (`gen_ai.choice` is the answer),
/// or, unnamed, input messages then the answer (the trailing assistant messages).
fn logfire(j: &Json, input: bool) -> Vec<Msg> {
    let role = if input { "user" } else { "assistant" };
    let list = items(j);
    if !list.iter().all(Json::is_object) {
        return vec![];
    }
    if list.iter().any(|i| i.get("event.name").is_some()) {
        return (list.iter())
            .filter(|i| (i["event.name"] != "gen_ai.choice") == input)
            .flat_map(|i| message(inner(i), role))
            .collect();
    }
    let mut msgs = msgs_from_json(j, "user");
    let answer = msgs.iter().rposition(|m| m.role != "assistant");
    let answer = msgs.split_off(answer.map_or(0, |i| i + 1));
    if input { msgs } else { answer }
}

/// The span's message events, as one of its `sources`.
pub(crate) const EVENTS: &str = "(events)";

/// What may hold a side's messages, best first: the names of attributes, and the events.
pub(crate) fn sources(input: bool) -> &'static [&'static str] {
    match input {
        true => &[
            "gen_ai.input.messages",
            "gen_ai.prompt",
            "llm.input_messages",
            EVENTS,
            "langfuse.observation.input",
            "ai.prompt.messages",
            "ai.prompt",
            "events",
            "all_messages_events",
            "input.value",
            "traceloop.entity.input",
        ],
        false => &[
            "gen_ai.output.messages",
            "gen_ai.completion",
            "llm.output_messages",
            EVENTS,
            "langfuse.observation.output",
            "ai.response.text",
            "ai.response.object",
            "ai.response.toolCalls",
            "events",
            "all_messages_events",
            "output.value",
            "traceloop.entity.output",
        ],
    }
}

/// Whether the span holds anything that was said: messages with content, or data.
fn has_content(span: &Span) -> bool {
    let data = |source: &str| {
        let text = attr(&span.attributes, source).map(|v| json_text(&to_json(v)));
        text.is_some_and(|t| !matches!(t.trim(), "" | "null" | "[]" | "{}"))
    };
    let said = |input: bool| {
        sources(input).iter().any(|source| {
            let msgs = msgs_in(span, source, input);
            msgs.iter().any(Msg::has_content) || (msgs.is_empty() && data(source))
        })
    };
    said(true) || said(false)
}

/// The messages in one of the `sources`; none if it is absent, cut short or holds data.
pub(crate) fn msgs_in(span: &Span, source: &str, input: bool) -> Vec<Msg> {
    let (kv, role) = (&span.attributes, if input { "user" } else { "assistant" });
    if source == EVENTS {
        return (span.events.iter().flat_map(|e| event_msgs(e, input))).collect();
    }
    if source.starts_with("llm.") || source == "gen_ai.prompt" || source == "gen_ai.completion" {
        return indexed(kv, source, role);
    }
    let Some(v) = attr(kv, source) else {
        return vec![];
    };
    let j = json_of(v).unwrap_or_else(|| to_json(v));
    match source {
        "ai.response.text" | "ai.response.object" => vec![Msg::new(role, &json_text(&to_json(v)))],
        "ai.response.toolCalls" => {
            let mut calls = message(&json!({ "tool_calls": json_of(v) }), role);
            calls.retain(|m| m.other.is_empty());
            calls
        }
        "events" | "all_messages_events" => logfire(&j, input),
        _ => {
            let mut msgs = msgs_from_json(&j, role);
            // (the name says what these are, so a role may be missing)
            if msgs.is_empty() && source.ends_with(".messages") {
                msgs = items(&j).iter().flat_map(|m| message(m, role)).collect();
            }
            msgs
        }
    }
}

/// Whether a source is a wrapper with more in it than its messages, such as an agent's state.
pub(crate) fn has_more(span: &Span, source: &str) -> bool {
    let j = attr(&span.attributes, source).and_then(json_of);
    let j = j.unwrap_or_default();
    let read = 1 + usize::from(j.get("system").is_some());
    wrapped(&j).is_some() && j.as_object().is_some_and(|o| o.len() > read)
}

/// A side's messages, from the best source that has any.
fn messages(span: &Span, input: bool) -> Vec<Msg> {
    let mut read = sources(input).iter().map(|n| msgs_in(span, n, input));
    read.find(|m| !m.is_empty()).unwrap_or_default()
}

/// The messages sent to the model, from whichever shape holds them.
pub fn input_messages(span: &Span) -> Vec<Msg> {
    let mut msgs = messages(span, true);
    // GenAI semconv >= 1.37 carries system instructions beside `gen_ai.input.messages`.
    if msgs.first().is_none_or(|m| m.role != "system")
        && let Some(v) = attr(&span.attributes, "gen_ai.system_instructions")
    {
        let j = json_of(v).unwrap_or_else(|| to_json(v));
        msgs.splice(0..0, msgs_from_json(&j, "system"));
    }
    msgs
}

/// The model's answer, from whichever shape holds it.
pub fn output_messages(span: &Span) -> Vec<Msg> {
    let mut msgs = messages(span, false);
    // The Vercel AI SDK carries tool calls beside the text.
    if let [m] = &mut msgs[..]
        && m.calls.is_empty()
        && let Some(c) = msgs_in(span, "ai.response.toolCalls", false).pop()
    {
        m.calls = c.calls;
    }
    msgs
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

/// Where each convention counts cached input tokens inside its input count: the GenAI semconv
/// (current and older names, as OpenLLMetry, Pydantic AI, Claude Code and Strands write them),
/// OpenInference, and the Vercel AI SDK from v6. Its v5 `ai.usage.cachedInputTokens` is left
/// unread: whether `inputTokens` includes it there depends on the provider.
const CACHE_READ: &[&str] = &[
    "gen_ai.usage.cache_read.input_tokens",
    "gen_ai.usage.cache_read_input_tokens",
    "llm.token_count.prompt_details.cache_read",
    "ai.usage.inputTokenDetails.cacheReadTokens",
];
const CACHE_WRITE: &[&str] = &[
    "gen_ai.usage.cache_write.input_tokens",
    "gen_ai.usage.cache_creation.input_tokens",
    "gen_ai.usage.cache_creation_input_tokens",
    "gen_ai.usage.cache_write_input_tokens",
    "llm.token_count.prompt_details.cache_write",
    "ai.usage.inputTokenDetails.cacheWriteTokens",
];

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
        let stated = |name: &str, otel: &str, oi: &str| {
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
        };
        let langfuse = |names: &[&str]| json_num(kv, "langfuse.observation.usage_details", names);
        let bucket = |name: &str, otel: &str| {
            langfuse(&[
                otel,
                name,
                &format!("{name}_tokens"),
                &format!("{otel}_tokens"),
            ])
        };
        let cache_read_tokens = num_of(kv, CACHE_READ).or_else(|| {
            langfuse(&[
                "cache_read_input_tokens",
                "input_cached_tokens",
                "input_cache_read",
            ])
        });
        let cache_write_tokens = num_of(kv, CACHE_WRITE).or_else(|| {
            langfuse(&[
                "cache_creation_input_tokens",
                "input_cache_creation",
                "input_cache_write",
            ])
        });
        let cached = cache_read_tokens.unwrap_or(0.0) + cache_write_tokens.unwrap_or(0.0);
        let input_tokens = match stated("prompt", "input", "llm.token_count.prompt") {
            Some(n) if n >= cached => Some(n),
            // Langfuse's buckets do not overlap, and an input smaller than its cached tokens
            // (Strands, for Anthropic) leaves them out too.
            n => n.or_else(|| bucket("prompt", "input")).map(|n| n + cached),
        };
        let output_tokens = stated("completion", "output", "llm.token_count.completion")
            .or_else(|| bucket("completion", "output"));
        let tokens = Tokens {
            input: input_tokens,
            output: output_tokens,
            cache_read: cache_read_tokens,
            cache_write: cache_write_tokens,
        };
        let model = response_model.as_deref().or(request_model.as_deref());
        let cost_usd = num_of(kv, &["gen_ai.usage.cost", "llm.cost.total"])
            .or_else(|| json_num(kv, "langfuse.observation.cost_details", &["total"]))
            .or_else(|| {
                (span.name == "claude_code.llm_request").then(|| num_of(kv, &["cost_usd"]))?
            })
            .or_else(|| prices?.cost(model?, request_model.as_deref(), tokens));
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
            cache_read_tokens,
            cache_write_tokens,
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
            has_content: has_content(span),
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

    /// Why: LangChain and OpenInference repeat a message's calls among its parts. A call shown
    /// twice did not happen, and a call left out did.
    #[test]
    fn a_call_in_both_places_is_read_once_and_another_is_kept() {
        for (listed, part, want) in [
            (
                r#""id":"c1","name":"find""#,
                r#""id":"c1","name":"find""#,
                1,
            ),
            // (LangChain leaves the part's arguments empty when Anthropic streams them)
            (
                r#""id":"c1","name":"find","args":{"a":1}"#,
                r#""id":"c1","name":"find","input":{}"#,
                1,
            ),
            (
                r#""id":"c1","name":"find""#,
                r#""id":"c1","name":"send""#,
                2,
            ),
            (
                r#""name":"find","args":{"a":1}"#,
                r#""name":"find","input":{"a":1}"#,
                1,
            ),
            (
                r#""name":"find","args":{"a":1}"#,
                r#""name":"find","input":{"a":2}"#,
                2,
            ),
        ] {
            let read = sent(&format!(
                r#"[{{"role":"assistant","content":[{{"type":"tool_use",{part}}}],"tool_calls":[{{{listed}}}]}}]"#
            ));
            assert_eq!(
                (read.len(), read[0].calls.len()),
                (1, want),
                "{listed} {part}"
            );
        }
    }

    fn event(name: &str, kv: Vec<(&str, Value)>) -> Event {
        Event {
            name: name.into(),
            attributes: span(kv).attributes,
            ..Event::default()
        }
    }

    fn sent(json: &str) -> Vec<Msg> {
        input_messages(&span(vec![("langfuse.observation.input", s(json))]))
    }

    /// Why: anyone who can send a span chooses how many calls it holds; the time to read them
    /// must grow with their number and not with its square (that took a minute here).
    #[test]
    fn many_tool_calls_are_read_in_linear_time() {
        let calls = |kind: &str| {
            let one = |i| format!(r#"{{"type":"{kind}","id":"{i:08}","name":"f"}}"#);
            (0..100_000).map(one).collect::<Vec<_>>().join(",")
        };
        let (parts, listed) = (calls("tool_use"), calls("function"));
        let started = std::time::Instant::now();
        let read = sent(&format!(
            r#"[{{"role":"assistant","content":[{parts}]}},{{"role":"assistant","content":[{parts}],"tool_calls":[{listed}]}}]"#
        ));
        let took = started.elapsed();
        assert_eq!(
            (read[0].calls.len(), read[1].calls.len()),
            (100_000, 100_000)
        );
        assert!(took.as_secs() < 10, "{took:?}");
    }

    /// Why: a tool's result is the text its API wrapped in a list of text parts, or else the
    /// tool's own data, which is not ours to take apart; and its id is the call's, not the
    /// message's.
    #[test]
    fn a_tool_result_is_its_text_or_its_data() {
        let result = |text: &str| Msg {
            answers: Some("c1".into()),
            ..Msg::new("tool", text)
        };
        for (content, want) in [
            (
                r#"[{"type":"text","text":"It is"},{"type":"text","text":"sunny"}]"#,
                "It is\nsunny",
            ),
            (r#"[{"text":"sunny"}]"#, "sunny"),
            (
                r#"[{"text":"sunny","temp":20}]"#,
                r#"[{"temp":20,"text":"sunny"}]"#,
            ),
            (r#"["a","b"]"#, r#"["a","b"]"#),
            (
                r#"{"type":"json","value":{"a":1}}"#,
                r#"{"type":"json","value":{"a":1}}"#,
            ),
            (r#"{"0":"a"}"#, r#"{"0":"a"}"#),
            (r#""sunny""#, "sunny"),
        ] {
            let openai = format!(r#"[{{"role":"tool","tool_call_id":"c1","content":{content}}}]"#);
            assert_eq!(sent(&openai), [result(want)], "{openai}");
            let anthropic = format!(
                r#"[{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"c1","content":{content}}}]}}]"#
            );
            assert_eq!(sent(&anthropic), [result(want)], "{anthropic}");
        }
        let vercel = r#"[{"role":"tool","id":"msg-9","content":[{"type":"tool-result","toolCallId":"c1","result":"sunny"}]}]"#;
        assert_eq!(sent(vercel), [result("sunny")]);
    }

    /// Why: SDKs write a message event's body in different ways (Strands a list of parts, others
    /// the whole message), and Azure AI Inference under a name of its own, which is not read.
    #[test]
    fn a_message_event_is_read_from_the_body_it_has() {
        let read = |name: &str, kv: Vec<(&str, Value)>| {
            let mut sp = span(vec![]);
            sp.events = vec![event(name, kv)];
            let has_content = GenAi::of(&sp, None).has_content;
            (
                [input_messages(&sp), output_messages(&sp)].concat(),
                has_content,
            )
        };
        let (user, choice) = ("gen_ai.user.message", "gen_ai.choice");
        let hi = Msg::new("user", "hi");
        for content in [
            "hi",
            r#"[{"text": "hi"}]"#,
            r#"{"role": "user", "content": "hi"}"#,
        ] {
            assert_eq!(
                read(user, vec![("content", s(content))]),
                (vec![hi.clone()], true)
            );
        }
        // (what a user typed is text, though it may be JSON)
        for text in ["42", "[1, 2]", r#"{"a": 1}"#] {
            let want = vec![Msg::new("user", text)];
            assert_eq!(read(user, vec![("content", s(text))]).0, want);
        }
        let strands = r#"[{"text": "Let me look"}, {"toolUse": {"name": "find"}}]"#;
        let want = Msg {
            other: vec![json!({"toolUse": {"name": "find"}})],
            ..Msg::new("assistant", "Let me look")
        };
        assert_eq!(read(choice, vec![("message", s(strands))]).0, [want]);
        let bare = r#"{"content": "yo"}"#;
        let yo = Msg::new("assistant", "yo");
        assert_eq!(read(choice, vec![("message", s(bare))]).0, [yo]);
        let azure = r#"{"message": {"content": "yo"}, "index": 0}"#;
        for (name, kv) in [
            (choice, vec![("gen_ai.event.content", s(azure))]),
            (user, vec![("gen_ai.system", s("openai"))]),
            (choice, vec![("message", s(r#"{"role":"assistant"}"#))]),
        ] {
            assert_eq!(read(name, kv.clone()), (vec![], false), "{kv:?}");
        }
        // (GenAI semconv 1.36 has the calls beside the message)
        let call = r#"[{"id":"c1","type":"function","function":{"name":"find","arguments":"{}"}}]"#;
        let kv = vec![
            ("message", s(r#"{"role":"assistant"}"#)),
            ("tool_calls", s(call)),
        ];
        let (msgs, has_content) = read(choice, kv);
        assert_eq!((&*msgs[0].calls[0].name, has_content), ("find", true));
        // (with content capture off, an event may still name the call)
        let named = r#"{"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"find"}}]}"#;
        let (msgs, has_content) = read(choice, vec![("message", s(named))]);
        assert_eq!((&*msgs[0].calls[0].name, has_content), ("find", false));
        let (msgs, has_content) = read("gen_ai.tool.message", vec![("id", s("c1"))]);
        assert_eq!(
            (msgs[0].answers.as_deref(), has_content),
            (Some("c1"), false)
        );
    }

    /// Why: a span's input and output may be anything. Only a value with a role, a known part
    /// or a wrapper of messages is one; read as one, any other would lose what is not text.
    #[test]
    fn data_is_not_read_as_messages() {
        for data in [
            r#"{"message":"Order confirmed","order_id":"A-17"}"#,
            r#"{"answer":"It ships","tool_calls":3}"#,
            r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}],"systemInstruction":{"parts":[{"text":"Be brief"}]}}"#,
            r#"[{"content":"doc1","score":0.9},{"id":7,"score":0.1}]"#,
            r#"{"system":"prod","messages":[{"subject":"Hi","text":"Dear Ann"}]}"#,
            r#"["A-17",3]"#,
            r#"{"role":"admin","name":"Ann"}"#,
            r#"{"type":"order","total":3}"#,
            "[1,null]",
            "[]",
            "3",
            "{}",
        ] {
            assert_eq!(sent(data), [], "{data}");
        }
    }

    /// Why: a route sends what `has_content` to a destination that may hold it, so data (a
    /// structured answer, messages in a shape we do not know) counts, and capture off does not.
    #[test]
    fn data_is_content_and_an_empty_message_is_not() {
        let has_content =
            |v: &str| GenAi::of(&span(vec![("output.value", s(v))]), None).has_content;
        for said in [
            r#"{"order_id":"A-17"}"#,
            "42",
            r#"[{"content":"doc1","score":0.9}]"#,
            r#"[{"role":"user","blocks":[{"block_type":"text","text":"hi"}]}]"#,
        ] {
            assert!(has_content(said), "{said}");
        }
        for empty in [
            "",
            "{}",
            "[]",
            "null",
            r#"[{"role":"assistant","content":""}]"#,
        ] {
            assert!(!has_content(empty), "{empty}");
        }
    }

    /// Why: a message reads as what was said, once, by whoever said it, in every spelling.
    #[test]
    fn a_message_reads_as_what_was_said() {
        let (user, assistant) = (|t| Msg::new("user", t), |t| Msg::new("assistant", t));
        for (json, want) in [
            // (the AI SDK's UI messages hold the text and its parts)
            (
                r#"[{"role":"assistant","content":"Let me check.It ships.","parts":[{"type":"text","text":"Let me check."},{"type":"text","text":"It ships."}]}]"#,
                assistant("Let me check.It ships."),
            ),
            (
                r#"[{"role":"user","content":[{"type":"text","text":{"value":"hi","annotations":[]}}]}]"#,
                user("hi"),
            ),
            (r#"[{"role":"user","content":42}]"#, user("42")),
            (r#"{"type":"human","content":"hi"}"#, user("hi")),
            (r#"{"type":"ai","content":"yo"}"#, assistant("yo")),
            (r#"{"prompt":"hi"}"#, user("hi")),
            (
                r#"{"role":"assistant","content":null,"refusal":"No"}"#,
                assistant("No"),
            ),
            (
                r#"{"message":{"role":"assistant","content":"yo"}}"#,
                assistant("yo"),
            ),
        ] {
            assert_eq!(sent(json), [want], "{json}");
        }
        // (the name of the attribute says what these are)
        let parts = r#"[{"parts":[{"type":"text","content":"hi"}]}]"#;
        let sp = span(vec![("gen_ai.input.messages", s(parts))]);
        assert_eq!(input_messages(&sp), [user("hi")]);
        let sp = span(vec![("gen_ai.completion.0.content", Value::Int(42))]);
        assert_eq!(output_messages(&sp), [assistant("42")]);
        // What has a role and nothing that can be read goes along whole.
        let blocks = json!({"role": "user", "blocks": [{"block_type": "text", "text": "hi"}]});
        let whole = Msg {
            other: vec![blocks.clone()],
            ..user("")
        };
        let read = sent(&json!([{"role": "user", "content": "hi"}, blocks]).to_string());
        assert_eq!(read, [user("hi"), whole]);
        // Langfuse's LangChain handler lists the tools the model may call as messages.
        let tool = r#"{"function":{"description":"Finds","name":"find"},"type":"function"}"#;
        let read = sent(&format!(r#"[{{"role":"tool","content":{tool}}}]"#));
        let offered = Msg {
            other: vec![serde_json::from_str(tool).unwrap()],
            ..Msg::new("tool", "")
        };
        assert_eq!(read, [offered]);
    }

    /// Why: the Vercel AI SDK lists its calls beside the answer, which another attribute may hold.
    #[test]
    fn calls_beside_an_answer_join_it() {
        let answer = r#"[{"role":"assistant","content":[{"type":"text","text":"yo"},{"type":"image","image":"x"}]}]"#;
        let read = output_messages(&span(vec![
            ("langfuse.observation.output", s(answer)),
            (
                "ai.response.toolCalls",
                s(r#"[{"toolCallId":"c1","toolName":"find"}]"#),
            ),
        ]));
        assert_eq!((&*read[0].text, read[0].other.len()), ("yo", 1));
        assert_eq!(read[0].calls[0].name, "find");
    }

    /// Why: a list flattened to attributes is read in the order of its numbers, and a key made
    /// to nest without end breaks nothing.
    #[test]
    fn flattened_lists_are_read_in_order_and_safely() {
        let mut sp = span(vec![]);
        for i in (0..12).rev() {
            let k = format!("gen_ai.prompt.{i}.content");
            sp.attributes.push((k, s(&i.to_string())));
        }
        let deep = format!("gen_ai.prompt.3{}", ".x".repeat(100_000));
        sp.attributes.push((deep, s("y")));
        let texts: Vec<String> = input_messages(&sp).into_iter().map(|m| m.text).collect();
        assert_eq!(texts, (0..12).map(|i| i.to_string()).collect::<Vec<_>>());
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
