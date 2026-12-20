//! GenAI spans derived from a recorded model call: what a recording proxy saw (the request, the
//! answer's head and body, and when each went), as the spans an instrumented agent would have
//! exported. A `chat` span a call, and an `execute_tool` span for each tool result the call's
//! request carries back to the model. Pure: bytes in, spans out, nothing sent and nothing kept.
//!
//! - **Providers.** Anthropic Messages (`/v1/messages`), OpenAI Chat Completions
//!   (`/chat/completions`) and OpenAI Responses (`/responses`), streamed (server-sent events) or
//!   not. A call to another path is no model call: no spans.
//! - **Tokens are what the provider reported**, its last cumulative count, never estimated. An
//!   OpenAI Chat stream sent without `stream_options.include_usage` has none.
//!   `gen_ai.usage.input_tokens` counts cached tokens too (Anthropic reports them apart, and they
//!   are added), and the cached share is `gen_ai.usage.cache_read.input_tokens` (and
//!   `.cache_creation.`).
//! - **Tool calls come back in the next request.** Agents send the whole conversation each call,
//!   so a request holds the assistant message that asked for tools and the results after it. Each
//!   result is a span, named by the call that asked for it. Its time runs from the previous
//!   call's end (`Call::prev_end_ns`, which the proxy keeps) to this request: an upper bound on
//!   the tool's run, and `openspans.tool.timing` says so (`between_calls`, or `unknown` with no
//!   previous end).
//! - **Ids are keyed hashes** of the session and the call, so deriving a call again gives the same
//!   spans. With no `traceparent`, a session is one trace, under a root span (`root`).
//! - **Content** (messages, system instructions, tool definitions, arguments, results) only with
//!   `Call::content`. Sizes and names always.
use hmac::{Hmac, Mac};
use otlp::{Span, Value};
use serde_json::{Value as Json, json};
use sha2::Sha256;

/// What a recording proxy holds of one call.
#[derive(Clone, Debug, Default)]
pub struct Call<'a> {
    /// The upstream's name: `anthropic`, `openai`, ... (`gen_ai.provider.name`).
    pub upstream: &'a str,
    /// The request's path at the upstream, with its query.
    pub path: &'a str,
    /// The request's body as sent.
    pub request: &'a [u8],
    /// The answer's status; 0 when the provider could not be reached.
    pub status: u16,
    /// The answer's kept headers, names in lower case.
    pub headers: &'a [(String, String)],
    /// The answer's body: JSON, or server-sent events.
    pub body: &'a [u8],
    /// The session (`gen_ai.conversation.id`).
    pub session: &'a str,
    /// The call's id within its session.
    pub call: &'a str,
    /// The request's `traceparent`, if it sent one.
    pub traceparent: Option<&'a str>,
    /// The key of the ids' hashes.
    pub key: &'a [u8],
    /// When the request went to the provider, the answer's first byte came, and the answer ended.
    pub sent_ns: u64,
    pub first_byte_ns: Option<u64>,
    pub end_ns: u64,
    /// When the session's previous call ended, if known.
    pub prev_end_ns: Option<u64>,
    /// The answer ended as the provider ends one.
    pub done: bool,
    /// Why the call failed before an answer (the provider unreachable).
    pub error: Option<&'a str>,
    /// Put messages, instructions, tool definitions, arguments and results on the spans.
    pub content: bool,
}

/// The spans of `c`: its `chat` span first, then one `execute_tool` span per tool result its
/// request carries. None for a call that is no model call.
pub fn call(c: &Call) -> Vec<Span> {
    let Some(api) = api_of(c.path) else {
        return vec![];
    };
    let req = serde_json::from_slice::<Json>(c.request)
        .map(|j| request(api, &j))
        .unwrap_or_default();
    let ans = answer(api, &events(c.body));
    let (trace, parent) = c.traceparent.and_then(traceparent).unwrap_or_else(|| {
        (
            id(c.key, &["trace", c.session]),
            id(c.key, &["root", c.session]),
        )
    });
    let mut spans = vec![chat(c, &req, &ans, trace, parent)];
    spans.extend(tools(c, &req, trace, parent));
    spans
}

/// The root span of a session with no `traceparent`: `invoke_agent`, the parent of its calls'
/// spans, with no end (`end_ns` as its start) until its session's end is known.
pub fn root(key: &[u8], session: &str, agent: &str, start_ns: u64) -> Span {
    let mut a = Attrs::default();
    a.str("gen_ai.operation.name", "invoke_agent");
    a.str("gen_ai.agent.name", agent);
    a.str("gen_ai.conversation.id", session);
    a.str("openspans.source", "proxy");
    Span {
        trace_id: id(key, &["trace", session]),
        span_id: id(key, &["root", session]),
        name: format!("invoke_agent {agent}").trim().to_string(),
        kind: 1,
        start_ns,
        end_ns: start_ns,
        attributes: a.0,
        ..Span::default()
    }
}

/// The trace id and the parent span id of a W3C `traceparent` (`00-<trace>-<span>-<flags>`).
pub fn traceparent(v: &str) -> Option<([u8; 16], [u8; 8])> {
    let p: Vec<&str> = v.trim().split('-').collect();
    if p.len() < 4 || p[0].len() != 2 || p[0] == "ff" || p[3].len() != 2 {
        return None;
    }
    let trace = hex::<16>(p[1])?;
    let span = hex::<8>(p[2])?;
    (trace != [0; 16] && span != [0; 8]).then_some((trace, span))
}

fn hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}

/// A keyed hash of `parts`, each length-prefixed, as an id of `N` bytes (never all zero).
fn id<const N: usize>(key: &[u8], parts: &[&str]) -> [u8; N] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    for p in parts {
        mac.update(&(p.len() as u64).to_be_bytes());
        mac.update(p.as_bytes());
    }
    let h = mac.finalize().into_bytes();
    let mut out = [0u8; N];
    out.copy_from_slice(&h[..N]);
    if out == [0; N] {
        out[N - 1] = 1;
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Api {
    Anthropic,
    Chat,
    Responses,
}

fn api_of(path: &str) -> Option<Api> {
    let p = path.split('?').next().unwrap_or("").trim_end_matches('/');
    match () {
        () if p.ends_with("/messages") => Some(Api::Anthropic),
        () if p.ends_with("/chat/completions") => Some(Api::Chat),
        () if p.ends_with("/responses") => Some(Api::Responses),
        () => None,
    }
}

/// A part of a message, whatever the provider's shape.
#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Call {
        id: String,
        name: String,
        args: Json,
    },
    Result {
        id: String,
        out: Json,
        error: bool,
    },
    Other(String),
}

impl Part {
    /// As the GenAI semconv's `parts` (1.37).
    fn json(&self) -> Json {
        match self {
            Part::Text(t) => json!({"type": "text", "content": t}),
            Part::Call { id, name, args } => {
                json!({"type": "tool_call", "id": id, "name": name, "arguments": args})
            }
            Part::Result { id, out, .. } => {
                json!({"type": "tool_call_response", "id": id, "response": out})
            }
            Part::Other(t) => json!({"type": t}),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Msg {
    role: String,
    parts: Vec<Part>,
}

#[derive(Debug, Default)]
struct Req {
    model: Option<String>,
    max_tokens: Option<i64>,
    temperature: Option<f64>,
    system: Vec<String>,
    messages: Vec<Msg>,
    tools: Option<Json>,
}

fn string(j: Option<&Json>) -> Option<String> {
    j.and_then(Json::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Arguments sent as a JSON string, as their JSON; as the string if they are not JSON.
fn args(j: Option<&Json>) -> Json {
    match j {
        Some(Json::String(s)) => {
            serde_json::from_str(s).unwrap_or_else(|_| Json::String(s.clone()))
        }
        Some(j) => j.clone(),
        None => json!({}),
    }
}

/// Text blocks' text (`text`, `input_text`, `output_text`), joined.
fn texts(j: &Json) -> String {
    match j {
        Json::String(s) => s.clone(),
        Json::Array(a) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(Json::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn push(msgs: &mut Vec<Msg>, role: &str, parts: Vec<Part>) {
    match msgs.last_mut() {
        Some(m) if m.role == role => m.parts.extend(parts),
        _ => msgs.push(Msg {
            role: role.into(),
            parts,
        }),
    }
}

fn request(api: Api, j: &Json) -> Req {
    let mut r = Req {
        model: string(j.get("model")),
        temperature: j.get("temperature").and_then(Json::as_f64),
        tools: j.get("tools").filter(|t| !t.is_null()).cloned(),
        ..Req::default()
    };
    match api {
        Api::Anthropic => {
            r.max_tokens = j.get("max_tokens").and_then(Json::as_i64);
            if let Some(s) = j.get("system").map(texts).filter(|s| !s.is_empty()) {
                r.system.push(s);
            }
            for m in j
                .get("messages")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
            {
                let role = m.get("role").and_then(Json::as_str).unwrap_or("user");
                let parts = match m.get("content") {
                    Some(Json::String(s)) => vec![Part::Text(s.clone())],
                    Some(Json::Array(blocks)) => blocks.iter().map(anthropic_block).collect(),
                    _ => vec![],
                };
                r.messages.push(Msg {
                    role: role.into(),
                    parts,
                });
            }
        }
        Api::Chat => {
            r.max_tokens = (j.get("max_completion_tokens"))
                .or_else(|| j.get("max_tokens"))
                .and_then(Json::as_i64);
            for m in j
                .get("messages")
                .and_then(Json::as_array)
                .into_iter()
                .flatten()
            {
                let role = m.get("role").and_then(Json::as_str).unwrap_or("user");
                let content = m.get("content").map(texts).unwrap_or_default();
                if role == "tool" {
                    let id = string(m.get("tool_call_id")).unwrap_or_default();
                    let out = Json::String(content);
                    r.messages.push(Msg {
                        role: "tool".into(),
                        parts: vec![Part::Result {
                            id,
                            out,
                            error: false,
                        }],
                    });
                    continue;
                }
                let mut parts = vec![];
                if !content.is_empty() {
                    parts.push(Part::Text(content));
                }
                for t in m
                    .get("tool_calls")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                {
                    parts.push(Part::Call {
                        id: string(t.get("id")).unwrap_or_default(),
                        name: string(t.pointer("/function/name")).unwrap_or_default(),
                        args: args(t.pointer("/function/arguments")),
                    });
                }
                r.messages.push(Msg {
                    role: role.into(),
                    parts,
                });
            }
        }
        Api::Responses => {
            r.max_tokens = j.get("max_output_tokens").and_then(Json::as_i64);
            if let Some(s) = string(j.get("instructions")) {
                r.system.push(s);
            }
            match j.get("input") {
                Some(Json::String(s)) => push(&mut r.messages, "user", vec![Part::Text(s.clone())]),
                Some(Json::Array(items)) => {
                    for it in items {
                        let ty = it.get("type").and_then(Json::as_str);
                        let call_id = || string(it.get("call_id")).unwrap_or_default();
                        match ty {
                            Some("function_call") => push(
                                &mut r.messages,
                                "assistant",
                                vec![Part::Call {
                                    id: call_id(),
                                    name: string(it.get("name")).unwrap_or_default(),
                                    args: args(it.get("arguments")),
                                }],
                            ),
                            Some("function_call_output") => {
                                let out = it.get("output").cloned().unwrap_or(Json::Null);
                                let out = match out {
                                    Json::Array(_) => Json::String(texts(&out)),
                                    o => o,
                                };
                                push(
                                    &mut r.messages,
                                    "tool",
                                    vec![Part::Result {
                                        id: call_id(),
                                        out,
                                        error: false,
                                    }],
                                )
                            }
                            None | Some("message") if it.get("role").is_some() => {
                                let role = it.get("role").and_then(Json::as_str).unwrap_or("user");
                                let t = it.get("content").map(texts).unwrap_or_default();
                                push(&mut r.messages, role, vec![Part::Text(t)]);
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
    r
}

fn anthropic_block(b: &Json) -> Part {
    match b.get("type").and_then(Json::as_str) {
        Some("text") => Part::Text(string(b.get("text")).unwrap_or_default()),
        Some("tool_use") | Some("server_tool_use") => Part::Call {
            id: string(b.get("id")).unwrap_or_default(),
            name: string(b.get("name")).unwrap_or_default(),
            args: b.get("input").cloned().unwrap_or(json!({})),
        },
        Some("tool_result") => {
            let out = match b.get("content") {
                Some(c @ Json::Array(_)) => Json::String(texts(c)),
                Some(c) => c.clone(),
                None => Json::Null,
            };
            Part::Result {
                id: string(b.get("tool_use_id")).unwrap_or_default(),
                out,
                error: b.get("is_error").and_then(Json::as_bool).unwrap_or(false),
            }
        }
        Some("thinking") | Some("redacted_thinking") => Part::Other("reasoning".into()),
        Some(t) => Part::Other(t.into()),
        None => Part::Other("unknown".into()),
    }
}

/// The answer's JSON objects: the body's one, or each server-sent event's data.
fn events(body: &[u8]) -> Vec<Json> {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim_start();
    if trimmed.starts_with('{') {
        return serde_json::from_str(trimmed).into_iter().collect();
    }
    let mut out = vec![];
    let mut data = String::new();
    let mut flush = |data: &mut String| {
        if !data.is_empty()
            && data != "[DONE]"
            && let Ok(j) = serde_json::from_str::<Json>(data)
        {
            out.push(j);
        }
        data.clear();
    };
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            flush(&mut data);
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(d.strip_prefix(' ').unwrap_or(d));
        }
    }
    flush(&mut data);
    out
}

#[derive(Debug, Default)]
struct Ans {
    id: Option<String>,
    model: Option<String>,
    finish: Vec<String>,
    parts: Vec<Part>,
    input: Option<i64>,
    cache_read: Option<i64>,
    cache_creation: Option<i64>,
    output: Option<i64>,
    error: Option<(String, String)>,
}

fn int(j: &Json, ptr: &str) -> Option<i64> {
    j.pointer(ptr).and_then(Json::as_i64)
}

fn error_of(e: &Json) -> Option<(String, String)> {
    let e = e.as_object()?;
    let ty = (e.get("type").or_else(|| e.get("code")))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| Some(v.to_string()))
        })
        .filter(|t| t != "null")
        .unwrap_or_else(|| "error".into());
    Some((ty, string(e.get("message")).unwrap_or_default()))
}

/// A tool call assembled from a stream's pieces.
#[derive(Default)]
struct Piece {
    kind: String,
    text: String,
    id: String,
    name: String,
    input: Option<Json>,
    partial: String,
}

impl Piece {
    fn part(self) -> Option<Part> {
        match self.kind.as_str() {
            "text" => (!self.text.is_empty()).then_some(Part::Text(self.text)),
            "tool_use" | "server_tool_use" | "function" => Some(Part::Call {
                id: self.id,
                name: self.name,
                args: if self.partial.trim().is_empty() {
                    self.input.unwrap_or(json!({}))
                } else {
                    args(Some(&Json::String(self.partial)))
                },
            }),
            "thinking" | "redacted_thinking" => Some(Part::Other("reasoning".into())),
            "" => None,
            k => Some(Part::Other(k.into())),
        }
    }
}

fn answer(api: Api, evs: &[Json]) -> Ans {
    let mut a = Ans::default();
    match api {
        Api::Anthropic => {
            let mut base: Option<i64> = None;
            let mut usage = |a: &mut Ans, u: Option<&Json>| {
                let Some(u) = u else { return };
                if let Some(n) = int(u, "/input_tokens") {
                    base = Some(n);
                }
                if let Some(n) = int(u, "/cache_read_input_tokens") {
                    a.cache_read = Some(n);
                }
                if let Some(n) = int(u, "/cache_creation_input_tokens") {
                    a.cache_creation = Some(n);
                }
                if let Some(n) = int(u, "/output_tokens") {
                    a.output = Some(n);
                }
                a.input =
                    base.map(|b| b + a.cache_read.unwrap_or(0) + a.cache_creation.unwrap_or(0));
            };
            let mut blocks: std::collections::BTreeMap<i64, Piece> = Default::default();
            for e in evs {
                match e.get("type").and_then(Json::as_str) {
                    Some("message_start") => {
                        let m = &e["message"];
                        a.id = string(m.get("id"));
                        a.model = string(m.get("model"));
                        usage(&mut a, m.get("usage"));
                    }
                    Some("content_block_start") => {
                        let b = &e["content_block"];
                        blocks.insert(
                            int(e, "/index").unwrap_or(0),
                            Piece {
                                kind: string(b.get("type")).unwrap_or_default(),
                                text: string(b.get("text")).unwrap_or_default(),
                                id: string(b.get("id")).unwrap_or_default(),
                                name: string(b.get("name")).unwrap_or_default(),
                                input: b.get("input").cloned(),
                                partial: String::new(),
                            },
                        );
                    }
                    Some("content_block_delta") => {
                        let b = blocks.entry(int(e, "/index").unwrap_or(0)).or_default();
                        let d = &e["delta"];
                        match d.get("type").and_then(Json::as_str) {
                            Some("text_delta") => b.text.push_str(d["text"].as_str().unwrap_or("")),
                            Some("input_json_delta") => {
                                b.partial.push_str(d["partial_json"].as_str().unwrap_or(""))
                            }
                            _ => {}
                        }
                    }
                    Some("message_delta") => {
                        if let Some(r) = string(e.pointer("/delta/stop_reason")) {
                            a.finish = vec![r];
                        }
                        usage(&mut a, e.get("usage"));
                    }
                    Some("message") => {
                        a.id = string(e.get("id"));
                        a.model = string(e.get("model"));
                        a.finish = string(e.get("stop_reason")).into_iter().collect();
                        usage(&mut a, e.get("usage"));
                        a.parts = (e
                            .get("content")
                            .and_then(Json::as_array)
                            .into_iter()
                            .flatten())
                        .map(anthropic_block)
                        .collect();
                    }
                    Some("error") => a.error = e.get("error").and_then(error_of),
                    _ => {}
                }
            }
            if a.parts.is_empty() {
                a.parts = blocks.into_values().filter_map(Piece::part).collect();
            }
        }
        Api::Chat => {
            let mut text = String::new();
            let mut calls: std::collections::BTreeMap<i64, Piece> = Default::default();
            for e in evs {
                if let Some(err) = e.get("error").and_then(error_of) {
                    a.error = Some(err);
                }
                a.id = string(e.get("id")).or(a.id.take());
                a.model = string(e.get("model")).or(a.model.take());
                if let Some(u) = e.get("usage").filter(|u| u.is_object()) {
                    a.input = int(u, "/prompt_tokens").or(a.input);
                    a.output = int(u, "/completion_tokens").or(a.output);
                    a.cache_read = int(u, "/prompt_tokens_details/cached_tokens").or(a.cache_read);
                }
                let Some(ch) = e.pointer("/choices/0") else {
                    continue;
                };
                if let Some(r) = string(ch.get("finish_reason")) {
                    a.finish = vec![r];
                }
                let d = ch.get("delta").or_else(|| ch.get("message"));
                let Some(d) = d else { continue };
                text.push_str(d.get("content").and_then(Json::as_str).unwrap_or(""));
                for (i, t) in d
                    .get("tool_calls")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let p = calls
                        .entry(int(t, "/index").unwrap_or(i as i64))
                        .or_default();
                    p.kind = "function".into();
                    if let Some(id) = string(t.get("id")) {
                        p.id = id;
                    }
                    if let Some(n) = string(t.pointer("/function/name")) {
                        p.name = n;
                    }
                    p.partial.push_str(
                        t.pointer("/function/arguments")
                            .and_then(Json::as_str)
                            .unwrap_or(""),
                    );
                }
            }
            if !text.is_empty() {
                a.parts.push(Part::Text(text));
            }
            a.parts.extend(calls.into_values().filter_map(Piece::part));
        }
        Api::Responses => {
            let mut text = String::new();
            let mut last: Option<&Json> = None;
            for e in evs {
                match e.get("type").and_then(Json::as_str) {
                    Some("response.output_text.delta") => {
                        text.push_str(e.get("delta").and_then(Json::as_str).unwrap_or(""))
                    }
                    Some("error") => a.error = error_of(e),
                    _ => {}
                }
                if let Some(r) = e.get("response").filter(|r| r.is_object()) {
                    last = Some(r);
                } else if e.get("output").is_some()
                    || e.get("object").and_then(Json::as_str) == Some("response")
                {
                    last = Some(e);
                }
            }
            if let Some(r) = last {
                a.id = string(r.get("id"));
                a.model = string(r.get("model"));
                if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
                    a.input = int(u, "/input_tokens");
                    a.output = int(u, "/output_tokens");
                    a.cache_read = int(u, "/input_tokens_details/cached_tokens");
                }
                if let Some(why) = string(r.pointer("/incomplete_details/reason")) {
                    a.finish = vec![why];
                }
                if let Some(err) = r.get("error").and_then(error_of) {
                    a.error = Some(err);
                }
                for it in r
                    .get("output")
                    .and_then(Json::as_array)
                    .into_iter()
                    .flatten()
                {
                    match it.get("type").and_then(Json::as_str) {
                        Some("message") => {
                            let t = it.get("content").map(texts).unwrap_or_default();
                            if !t.is_empty() {
                                a.parts.push(Part::Text(t));
                            }
                        }
                        Some("function_call") => a.parts.push(Part::Call {
                            id: string(it.get("call_id")).unwrap_or_default(),
                            name: string(it.get("name")).unwrap_or_default(),
                            args: args(it.get("arguments")),
                        }),
                        Some(t) => a.parts.push(Part::Other(t.into())),
                        None => {}
                    }
                }
            }
            if a.parts.is_empty() && !text.is_empty() {
                a.parts.push(Part::Text(text));
            }
        }
    }
    a
}

/// Attributes, in the order put.
#[derive(Default)]
struct Attrs(Vec<(String, Value)>);

impl Attrs {
    fn str(&mut self, k: &str, v: &str) {
        if !v.is_empty() {
            self.0.push((k.into(), Value::Str(v.into())));
        }
    }
    fn opt(&mut self, k: &str, v: Option<&str>) {
        if let Some(v) = v {
            self.str(k, v);
        }
    }
    fn int(&mut self, k: &str, v: Option<i64>) {
        if let Some(v) = v {
            self.0.push((k.into(), Value::Int(v)));
        }
    }
    fn json(&mut self, k: &str, v: &Json) {
        self.0.push((k.into(), Value::Str(v.to_string())));
    }
}

fn chat(c: &Call, req: &Req, ans: &Ans, trace: [u8; 16], parent: [u8; 8]) -> Span {
    let mut a = Attrs::default();
    a.str("gen_ai.operation.name", "chat");
    a.str("gen_ai.provider.name", c.upstream);
    a.opt("gen_ai.request.model", req.model.as_deref());
    a.int("gen_ai.request.max_tokens", req.max_tokens);
    if let Some(t) = req.temperature {
        a.0.push(("gen_ai.request.temperature".into(), Value::Double(t)));
    }
    a.opt("gen_ai.response.model", ans.model.as_deref());
    a.opt("gen_ai.response.id", ans.id.as_deref());
    if !ans.finish.is_empty() {
        let f = ans.finish.iter().map(|f| Value::Str(f.clone())).collect();
        a.0.push(("gen_ai.response.finish_reasons".into(), Value::Array(f)));
    }
    a.int("gen_ai.usage.input_tokens", ans.input);
    a.int("gen_ai.usage.output_tokens", ans.output);
    a.int("gen_ai.usage.cache_read.input_tokens", ans.cache_read);
    a.int(
        "gen_ai.usage.cache_creation.input_tokens",
        ans.cache_creation,
    );
    a.str("gen_ai.conversation.id", c.session);
    if let Some(f) = c.first_byte_ns.filter(|f| *f >= c.sent_ns) {
        a.int(
            "openspans.time_to_first_token_ms",
            Some(((f - c.sent_ns) / 1_000_000) as i64),
        );
    }
    for (k, v) in c.headers {
        if k == "request-id" || k == "x-request-id" {
            a.str("openspans.request_id", v);
        } else if k.starts_with("anthropic-ratelimit-") || k.starts_with("x-ratelimit-") {
            a.str(&format!("openspans.ratelimit.{k}"), v);
        }
    }
    a.str("openspans.source", "proxy");
    if c.content {
        let msgs: Vec<Json> = (req.messages.iter())
            .map(|m| json!({"role": m.role, "parts": m.parts.iter().map(Part::json).collect::<Vec<_>>()}))
            .collect();
        a.json("gen_ai.input.messages", &Json::Array(msgs));
        if !req.system.is_empty() {
            let sys: Vec<Json> = (req.system.iter())
                .map(|s| json!({"type": "text", "content": s}))
                .collect();
            a.json("gen_ai.system_instructions", &Json::Array(sys));
        }
        if let Some(t) = &req.tools {
            a.json("gen_ai.tool.definitions", t);
        }
        if !ans.parts.is_empty() {
            let mut m = json!({"role": "assistant", "parts": ans.parts.iter().map(Part::json).collect::<Vec<_>>()});
            if let Some(f) = ans.finish.first() {
                m["finish_reason"] = json!(f);
            }
            a.json("gen_ai.output.messages", &json!([m]));
        }
    }
    let error = match () {
        () if c.error.is_some() => {
            Some(("unreachable".to_string(), c.error.unwrap_or("").to_string()))
        }
        () if ans.error.is_some() => ans.error.clone(),
        () if c.status != 0 && !(200..300).contains(&c.status) => {
            Some((c.status.to_string(), String::new()))
        }
        () if !c.done => Some(("incomplete".into(), "the answer did not end".into())),
        () => None,
    };
    let (status_code, status_message) = match error {
        Some((ty, msg)) => {
            a.str("error.type", &ty);
            (2, msg)
        }
        None => (0, String::new()),
    };
    let model = req.model.as_deref().or(ans.model.as_deref()).unwrap_or("");
    Span {
        trace_id: trace,
        span_id: id(c.key, &["chat", c.session, c.call]),
        parent_span_id: Some(parent),
        name: format!("chat {model}").trim().to_string(),
        kind: 3,
        start_ns: c.sent_ns,
        end_ns: c.end_ns.max(c.sent_ns),
        status_code,
        status_message,
        attributes: a.0,
        ..Span::default()
    }
}

/// The `execute_tool` spans of the tool results after the request's last assistant turn.
fn tools(c: &Call, req: &Req, trace: [u8; 16], parent: [u8; 8]) -> Vec<Span> {
    let msgs = &req.messages;
    let after = msgs
        .iter()
        .rposition(|m| m.role == "assistant")
        .map_or(0, |i| i + 1);
    let asked = |want: &str| {
        msgs.iter()
            .rev()
            .flat_map(|m| m.parts.iter())
            .find_map(|p| match p {
                Part::Call { id, name, args } if id == want => Some((name.clone(), args.clone())),
                _ => None,
            })
    };
    let (start, timing) = match c.prev_end_ns.filter(|p| *p <= c.sent_ns) {
        Some(p) => (p, "between_calls"),
        None => (c.sent_ns, "unknown"),
    };
    let mut out = vec![];
    for p in msgs[after..].iter().flat_map(|m| m.parts.iter()) {
        let Part::Result {
            id: tool_id,
            out: res,
            error,
        } = p
        else {
            continue;
        };
        let found = asked(tool_id);
        let full = found.as_ref().map_or("unknown", |(n, _)| n.as_str());
        let (server, name) = match full.strip_prefix("mcp__").and_then(|r| r.split_once("__")) {
            Some((s, n)) => (Some(s), n),
            None => (None, full),
        };
        let text = match res {
            Json::String(s) => s.clone(),
            Json::Null => String::new(),
            j => j.to_string(),
        };
        let mut a = Attrs::default();
        a.str("gen_ai.operation.name", "execute_tool");
        a.str("gen_ai.tool.name", name);
        a.str("gen_ai.tool.call.id", tool_id);
        a.str("gen_ai.tool.type", "function");
        a.opt("openspans.mcp.server", server);
        a.str("gen_ai.conversation.id", c.session);
        a.int("openspans.tool.result_bytes", Some(text.len() as i64));
        a.str("openspans.tool.timing", timing);
        a.str("openspans.source", "proxy");
        if c.content {
            if let Some((_, args)) = &found {
                a.str("gen_ai.tool.call.arguments", &args.to_string());
            }
            a.str("gen_ai.tool.call.result", &text);
        }
        let err = match () {
            () if found.is_none() => Some("unmatched_tool_result"),
            () if *error => Some("tool_error"),
            () => None,
        };
        let status_code = match err {
            Some(e) => {
                a.str("error.type", e);
                2
            }
            None => 0,
        };
        out.push(Span {
            trace_id: trace,
            span_id: id(c.key, &["tool", c.session, c.call, tool_id]),
            parent_span_id: Some(parent),
            name: format!("execute_tool {name}"),
            kind: 1,
            start_ns: start,
            end_ns: c.sent_ns,
            status_code,
            attributes: a.0,
            ..Span::default()
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize::GenAi;

    pub(super) fn attr<'a>(s: &'a Span, k: &str) -> Option<&'a Value> {
        s.attributes.iter().find(|(n, _)| n == k).map(|(_, v)| v)
    }
    pub(super) fn int(s: &Span, k: &str) -> Option<i64> {
        match attr(s, k)? {
            Value::Int(i) => Some(*i),
            _ => None,
        }
    }
    pub(super) fn str<'a>(s: &'a Span, k: &str) -> Option<&'a str> {
        match attr(s, k)? {
            Value::Str(v) => Some(v),
            _ => None,
        }
    }

    pub(super) fn sse(events: &[(&str, Json)]) -> String {
        events
            .iter()
            .map(|(e, d)| format!("event: {e}\ndata: {d}\n\n"))
            .collect()
    }

    /// An Anthropic request that returns two tool results, the second an error.
    fn anthropic_request() -> Json {
        json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 1024,
            "system": [{"type": "text", "text": "You are terse."}],
            "tools": [{"name": "bash", "input_schema": {"type": "object"}}],
            "messages": [
                {"role": "user", "content": "list files and read the readme"},
                {"role": "assistant", "content": [
                    {"type": "text", "text": "Sure."},
                    {"type": "tool_use", "id": "tu_1", "name": "bash", "input": {"cmd": "ls"}},
                    {"type": "tool_use", "id": "tu_2", "name": "mcp__files__read", "input": {"path": "README"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "tu_1", "content": "a\nb"},
                    {"type": "tool_result", "tool_use_id": "tu_2", "content": [{"type": "text", "text": "no such file"}], "is_error": true}
                ]}
            ]
        })
    }

    fn anthropic_stream() -> String {
        sse(&[
            (
                "message_start",
                json!({"type": "message_start", "message": {"id": "msg_1", "model": "claude-sonnet-4-5-20250929", "usage": {"input_tokens": 10, "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 50, "output_tokens": 1}}}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Two "}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "files."}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            (
                "content_block_start",
                json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "tu_3", "name": "bash", "input": {}}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"cmd\": "}}),
            ),
            (
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "\"cat a\"}"}}),
            ),
            (
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 1}),
            ),
            (
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 42}}),
            ),
            ("message_stop", json!({"type": "message_stop"})),
        ])
    }

    pub(super) fn anthropic<'a>(req: &'a [u8], body: &'a [u8]) -> Call<'a> {
        Call {
            upstream: "anthropic",
            path: "/v1/messages",
            request: req,
            status: 200,
            body,
            session: "acme/claude-1",
            call: "c1",
            key: b"k",
            sent_ns: 2_000_000_000,
            first_byte_ns: Some(2_300_000_000),
            end_ns: 3_000_000_000,
            prev_end_ns: Some(1_000_000_000),
            done: true,
            content: true,
            ..Call::default()
        }
    }

    /// Why: a proxied Anthropic call is a span the router reads as any instrumented one, its
    /// tokens counting the cached share, so cost and token routes see the whole input.
    #[test]
    fn an_anthropic_stream_is_a_chat_span_with_its_tokens() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
        let chat = &spans[0];
        assert_eq!(chat.name, "chat claude-sonnet-4-5");
        assert_eq!(str(chat, "gen_ai.operation.name"), Some("chat"));
        assert_eq!(str(chat, "gen_ai.provider.name"), Some("anthropic"));
        assert_eq!(
            str(chat, "gen_ai.response.model"),
            Some("claude-sonnet-4-5-20250929")
        );
        assert_eq!(str(chat, "gen_ai.response.id"), Some("msg_1"));
        assert_eq!(int(chat, "gen_ai.usage.input_tokens"), Some(1060));
        assert_eq!(
            int(chat, "gen_ai.usage.cache_read.input_tokens"),
            Some(1000)
        );
        assert_eq!(
            int(chat, "gen_ai.usage.cache_creation.input_tokens"),
            Some(50)
        );
        assert_eq!(int(chat, "gen_ai.usage.output_tokens"), Some(42));
        assert_eq!(int(chat, "gen_ai.request.max_tokens"), Some(1024));
        assert_eq!(str(chat, "gen_ai.conversation.id"), Some("acme/claude-1"));
        assert_eq!(int(chat, "openspans.time_to_first_token_ms"), Some(300));
        assert_eq!((chat.start_ns, chat.end_ns), (2_000_000_000, 3_000_000_000));
        assert_eq!(chat.status_code, 0);
        let out: Json = serde_json::from_str(str(chat, "gen_ai.output.messages").unwrap()).unwrap();
        assert_eq!(
            out,
            json!([{"role": "assistant", "finish_reason": "tool_use", "parts": [
                {"type": "text", "content": "Two files."},
                {"type": "tool_call", "id": "tu_3", "name": "bash", "arguments": {"cmd": "cat a"}}
            ]}])
        );
        assert_eq!(
            attr(chat, "gen_ai.response.finish_reasons"),
            Some(&Value::Array(vec![Value::Str("tool_use".into())]))
        );
        // and the router's own view of it
        let g = GenAi::of(chat, None);
        assert_eq!(g.input_tokens, Some(1060.0));
        assert_eq!(g.output_tokens, Some(42.0));
        assert_eq!(g.request_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(g.conversation_id.as_deref(), Some("acme/claude-1"));
    }

    /// Why: tool calls are what an agent's traces are mostly about, and an agent with no
    /// telemetry still sends each tool's result back to the model in its next request.
    #[test]
    fn each_tool_result_in_the_request_is_an_execute_tool_span() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
        assert_eq!(spans.len(), 3);
        let (bash, read) = (&spans[1], &spans[2]);
        assert_eq!(bash.name, "execute_tool bash");
        assert_eq!(str(bash, "gen_ai.operation.name"), Some("execute_tool"));
        assert_eq!(str(bash, "gen_ai.tool.call.id"), Some("tu_1"));
        assert_eq!(
            str(bash, "gen_ai.tool.call.arguments"),
            Some(r#"{"cmd":"ls"}"#)
        );
        assert_eq!(str(bash, "gen_ai.tool.call.result"), Some("a\nb"));
        assert_eq!(int(bash, "openspans.tool.result_bytes"), Some(3));
        assert_eq!(str(bash, "openspans.tool.timing"), Some("between_calls"));
        assert_eq!((bash.start_ns, bash.end_ns), (1_000_000_000, 2_000_000_000));
        assert_eq!(bash.status_code, 0);
        // an MCP tool, named as Claude Code names them, and its error
        assert_eq!(read.name, "execute_tool read");
        assert_eq!(str(read, "gen_ai.tool.name"), Some("read"));
        assert_eq!(str(read, "openspans.mcp.server"), Some("files"));
        assert_eq!(read.status_code, 2);
        assert_eq!(str(read, "error.type"), Some("tool_error"));
        // siblings of the call, in its trace
        assert!(spans.iter().all(|s| s.trace_id == spans[0].trace_id));
        assert!(
            spans
                .iter()
                .all(|s| s.parent_span_id == spans[0].parent_span_id)
        );
        assert_eq!(GenAi::of(bash, None).tool_name.as_deref(), Some("bash"));
    }

    /// Why: a session with no `traceparent` is one trace under one root, so sampling by trace
    /// keeps or drops it whole and Langfuse finds its root.
    #[test]
    fn a_session_is_one_trace_under_its_root() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let a = call(&anthropic(req.as_bytes(), body.as_bytes()));
        let b = call(&Call {
            call: "c2",
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        let r = root(b"k", "acme/claude-1", "claude", 5);
        assert_eq!(a[0].trace_id, b[0].trace_id);
        assert_ne!(a[0].span_id, b[0].span_id);
        assert_eq!(r.trace_id, a[0].trace_id);
        assert_eq!(a[0].parent_span_id, Some(r.span_id));
        assert_eq!(r.parent_span_id, None);
        assert_eq!(str(&r, "gen_ai.operation.name"), Some("invoke_agent"));
        assert_eq!(str(&r, "gen_ai.agent.name"), Some("claude"));
        // another key, another trace: the id is not the session's name's alone
        let other = call(&Call {
            key: b"other",
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        assert_ne!(other[0].trace_id, a[0].trace_id);
    }

    /// Why: an agent that does propagate a trace keeps its calls in it.
    #[test]
    fn a_traceparent_is_kept() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let spans = call(&Call {
            traceparent: Some(tp),
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        let (t, p) = traceparent(tp).unwrap();
        assert_eq!(t[0], 0x4b);
        assert_eq!(p[7], 0xb7);
        assert!(
            spans
                .iter()
                .all(|s| s.trace_id == t && s.parent_span_id == Some(p))
        );
        assert_eq!(
            traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01"),
            None
        );
        assert_eq!(traceparent("nonsense"), None);
    }

    /// Why: content is opt-in, as in every GenAI SDK; without it the spans keep names, sizes
    /// and tokens.
    #[test]
    fn without_content_no_message_argument_or_result_is_on_a_span() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let spans = call(&Call {
            content: false,
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        for s in &spans {
            for k in [
                "gen_ai.input.messages",
                "gen_ai.output.messages",
                "gen_ai.system_instructions",
                "gen_ai.tool.definitions",
                "gen_ai.tool.call.arguments",
                "gen_ai.tool.call.result",
            ] {
                assert_eq!(attr(s, k), None, "{k} on {}", s.name);
            }
        }
        assert_eq!(int(&spans[1], "openspans.tool.result_bytes"), Some(3));
        assert_eq!(int(&spans[0], "gen_ai.usage.output_tokens"), Some(42));
        let with = call(&anthropic(req.as_bytes(), body.as_bytes()));
        assert!(str(&with[0], "gen_ai.input.messages").is_some());
        assert!(str(&with[0], "gen_ai.system_instructions").is_some());
        assert!(str(&with[0], "gen_ai.tool.definitions").is_some());
    }

    /// Why: a tool's time is only known from the previous call's end; with none it says so.
    #[test]
    fn a_tool_with_no_previous_end_says_its_timing_is_unknown() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let spans = call(&Call {
            prev_end_ns: None,
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        assert_eq!(str(&spans[1], "openspans.tool.timing"), Some("unknown"));
        assert_eq!(
            (spans[1].start_ns, spans[1].end_ns),
            (2_000_000_000, 2_000_000_000)
        );
    }

    /// Why: a result with no call before it is still a tool's run, never dropped.
    #[test]
    fn a_tool_result_with_no_call_is_an_unknown_tool() {
        let req = json!({"model": "m", "messages": [
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "x", "content": "ok"}]}
        ]})
        .to_string();
        let body = anthropic_stream();
        let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
        assert_eq!(spans.len(), 2);
        assert_eq!(str(&spans[1], "gen_ai.tool.name"), Some("unknown"));
        assert_eq!(str(&spans[1], "error.type"), Some("unmatched_tool_result"));
    }

    /// Why: only the results after the last assistant turn are new; older ones were derived
    /// from the call that carried them.
    #[test]
    fn results_of_earlier_turns_are_not_derived_again() {
        let mut r = anthropic_request();
        let m = r["messages"].as_array_mut().unwrap();
        m.push(json!({"role": "assistant", "content": "Done."}));
        m.push(json!({"role": "user", "content": "thanks"}));
        let (req, body) = (r.to_string(), anthropic_stream());
        assert_eq!(call(&anthropic(req.as_bytes(), body.as_bytes())).len(), 1);
    }

    /// Why: a non-streamed answer is the same call.
    #[test]
    fn an_anthropic_json_answer_is_the_same_span() {
        let req =
            json!({"model": "claude-haiku-4-5", "messages": [{"role": "user", "content": "hi"}]})
                .to_string();
        let body = json!({"id": "msg_2", "type": "message", "model": "claude-haiku-4-5", "role": "assistant",
            "content": [{"type": "text", "text": "hello"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 7, "output_tokens": 3}})
        .to_string();
        let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
        assert_eq!(spans.len(), 1);
        assert_eq!(int(&spans[0], "gen_ai.usage.input_tokens"), Some(7));
        assert_eq!(int(&spans[0], "gen_ai.usage.output_tokens"), Some(3));
        assert_eq!(
            attr(&spans[0], "gen_ai.usage.cache_read.input_tokens"),
            None
        );
        assert_eq!(str(&spans[0], "gen_ai.response.id"), Some("msg_2"));
    }

    /// Why: a failed call is an error span the router's `status: error` route sends on.
    #[test]
    fn a_refused_call_is_an_error_span() {
        let req = json!({"model": "m", "messages": []}).to_string();
        let body = json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}).to_string();
        let spans = call(&Call {
            status: 529,
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        assert_eq!(spans[0].status_code, 2);
        assert_eq!(str(&spans[0], "error.type"), Some("overloaded_error"));
        assert_eq!(spans[0].status_message, "Overloaded");
        // an error mid-stream
        let body = sse(&[
            (
                "message_start",
                json!({"type": "message_start", "message": {"id": "m", "model": "m", "usage": {"input_tokens": 1, "output_tokens": 0}}}),
            ),
            (
                "error",
                json!({"type": "error", "error": {"type": "api_error", "message": "boom"}}),
            ),
        ]);
        let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
        assert_eq!(str(&spans[0], "error.type"), Some("api_error"));
        // the provider not reached
        let spans = call(&Call {
            status: 0,
            done: false,
            error: Some("connect refused"),
            ..anthropic(req.as_bytes(), b"")
        });
        assert_eq!(str(&spans[0], "error.type"), Some("unreachable"));
        assert_eq!(spans[0].status_message, "connect refused");
        // an answer cut off
        let body = anthropic_stream();
        let cut = &body.as_bytes()[..body.len() / 2];
        let spans = call(&Call {
            done: false,
            ..anthropic(req.as_bytes(), cut)
        });
        assert_eq!(str(&spans[0], "error.type"), Some("incomplete"));
    }

    /// Why: the answer's rate limits and request id are what an operator looks up a failed or
    /// slow call by.
    #[test]
    fn the_request_id_and_rate_limits_are_kept() {
        let (req, body) = (anthropic_request().to_string(), anthropic_stream());
        let headers = vec![
            ("request-id".to_string(), "req_9".to_string()),
            (
                "anthropic-ratelimit-tokens-remaining".to_string(),
                "900".to_string(),
            ),
            ("content-type".to_string(), "text/event-stream".to_string()),
        ];
        let spans = call(&Call {
            headers: &headers,
            ..anthropic(req.as_bytes(), body.as_bytes())
        });
        assert_eq!(str(&spans[0], "openspans.request_id"), Some("req_9"));
        assert_eq!(
            str(
                &spans[0],
                "openspans.ratelimit.anthropic-ratelimit-tokens-remaining"
            ),
            Some("900")
        );
        assert_eq!(attr(&spans[0], "openspans.ratelimit.content-type"), None);
    }

    /// Why: a path that is no model call (a model list, a token count) makes no span.
    #[test]
    fn a_call_that_is_no_model_call_has_no_spans() {
        for path in ["/v1/models", "/v1/messages/count_tokens", "/v1/embeddings"] {
            let c = Call {
                path,
                ..anthropic(b"{}", b"{}")
            };
            assert!(call(&c).is_empty(), "{path}");
        }
    }

    fn openai<'a>(path: &'a str, req: &'a [u8], body: &'a [u8]) -> Call<'a> {
        Call {
            upstream: "openai",
            path,
            ..anthropic(req, body)
        }
    }

    /// Why: OpenAI Chat agents (Codex's older builds, Cline, Aider) are the same calls.
    #[test]
    fn an_openai_chat_stream_is_a_chat_span_and_its_tool_results_tool_spans() {
        let req = json!({"model": "gpt-5", "stream": true, "stream_options": {"include_usage": true},
            "messages": [
                {"role": "system", "content": "be brief"},
                {"role": "user", "content": "weather?"},
                {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Oslo\"}"}}]},
                {"role": "tool", "tool_call_id": "call_1", "content": "rain"}
            ]})
        .to_string();
        let chunk = |d: Json| format!("data: {d}\n\n");
        let body = [
            chunk(json!({"id": "chatcmpl-1", "model": "gpt-5-2025", "choices": [{"index": 0, "delta": {"role": "assistant", "content": "It "}}]})),
            chunk(json!({"id": "chatcmpl-1", "model": "gpt-5-2025", "choices": [{"index": 0, "delta": {"content": "rains."}}]})),
            chunk(json!({"id": "chatcmpl-1", "model": "gpt-5-2025", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]})),
            chunk(json!({"id": "chatcmpl-1", "model": "gpt-5-2025", "choices": [], "usage": {"prompt_tokens": 120, "completion_tokens": 4, "prompt_tokens_details": {"cached_tokens": 100}}})),
            "data: [DONE]\n\n".to_string(),
        ]
        .concat();
        let spans = call(&openai(
            "/v1/chat/completions",
            req.as_bytes(),
            body.as_bytes(),
        ));
        assert_eq!(spans.len(), 2);
        let chat = &spans[0];
        assert_eq!(str(chat, "gen_ai.provider.name"), Some("openai"));
        assert_eq!(str(chat, "gen_ai.response.model"), Some("gpt-5-2025"));
        assert_eq!(int(chat, "gen_ai.usage.input_tokens"), Some(120));
        assert_eq!(int(chat, "gen_ai.usage.cache_read.input_tokens"), Some(100));
        assert_eq!(int(chat, "gen_ai.usage.output_tokens"), Some(4));
        let out: Json = serde_json::from_str(str(chat, "gen_ai.output.messages").unwrap()).unwrap();
        assert_eq!(
            out[0]["parts"],
            json!([{"type": "text", "content": "It rains."}])
        );
        assert_eq!(out[0]["finish_reason"], "stop");
        assert_eq!(str(&spans[1], "gen_ai.tool.name"), Some("get_weather"));
        assert_eq!(
            str(&spans[1], "gen_ai.tool.call.arguments"),
            Some(r#"{"city":"Oslo"}"#)
        );
        assert_eq!(str(&spans[1], "gen_ai.tool.call.result"), Some("rain"));
    }

    /// Why: a stream sent without `include_usage` has no tokens, and none are made up.
    #[test]
    fn an_openai_stream_without_usage_has_no_tokens() {
        let req = json!({"model": "gpt-5", "stream": true, "messages": [{"role": "user", "content": "hi"}]}).to_string();
        let body = "data: {\"id\":\"x\",\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"yo\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let spans = call(&openai(
            "/v1/chat/completions",
            req.as_bytes(),
            body.as_bytes(),
        ));
        assert_eq!(attr(&spans[0], "gen_ai.usage.input_tokens"), None);
        assert_eq!(attr(&spans[0], "gen_ai.usage.output_tokens"), None);
    }

    /// Why: an OpenAI Chat tool call streamed in pieces is assembled as the model meant it.
    #[test]
    fn an_openai_streamed_tool_call_is_assembled() {
        let req =
            json!({"model": "gpt-5", "messages": [{"role": "user", "content": "hi"}]}).to_string();
        let chunk = |d: Json| format!("data: {d}\n\n");
        let body = [
            chunk(json!({"id": "x", "model": "gpt-5", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "call_9", "type": "function", "function": {"name": "ls", "arguments": "{\"di"}}]}}]})),
            chunk(json!({"id": "x", "model": "gpt-5", "choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "r\":\"/\"}"}}]}, "finish_reason": "tool_calls"}]})),
        ]
        .concat();
        let spans = call(&openai(
            "/v1/chat/completions",
            req.as_bytes(),
            body.as_bytes(),
        ));
        let out: Json =
            serde_json::from_str(str(&spans[0], "gen_ai.output.messages").unwrap()).unwrap();
        assert_eq!(
            out[0]["parts"],
            json!([{"type": "tool_call", "id": "call_9", "name": "ls", "arguments": {"dir": "/"}}])
        );
    }

    /// Why: Codex CLI speaks the Responses API.
    #[test]
    fn an_openai_responses_stream_is_a_chat_span_and_its_tool_results_tool_spans() {
        let req = json!({"model": "gpt-5-codex", "instructions": "You are Codex.", "stream": true,
            "input": [
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "run tests"}]},
                {"type": "function_call", "call_id": "fc_1", "name": "shell", "arguments": "{\"command\":[\"cargo\",\"test\"]}"},
                {"type": "function_call_output", "call_id": "fc_1", "output": "ok. 12 passed"}
            ]})
        .to_string();
        let done = json!({"type": "response.completed", "response": {"id": "resp_1", "model": "gpt-5-codex", "status": "completed",
            "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "All pass."}]}],
            "usage": {"input_tokens": 900, "input_tokens_details": {"cached_tokens": 800}, "output_tokens": 5}}});
        let body = format!(
            "event: response.created\ndata: {}\n\nevent: response.output_text.delta\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
            json!({"type": "response.created", "response": {"id": "resp_1", "model": "gpt-5-codex"}}),
            json!({"type": "response.output_text.delta", "delta": "All pass."}),
            done
        );
        let spans = call(&openai("/v1/responses", req.as_bytes(), body.as_bytes()));
        assert_eq!(spans.len(), 2);
        assert_eq!(str(&spans[0], "gen_ai.response.id"), Some("resp_1"));
        assert_eq!(int(&spans[0], "gen_ai.usage.input_tokens"), Some(900));
        assert_eq!(
            int(&spans[0], "gen_ai.usage.cache_read.input_tokens"),
            Some(800)
        );
        assert_eq!(int(&spans[0], "gen_ai.usage.output_tokens"), Some(5));
        let sys: Json =
            serde_json::from_str(str(&spans[0], "gen_ai.system_instructions").unwrap()).unwrap();
        assert_eq!(sys, json!([{"type": "text", "content": "You are Codex."}]));
        assert_eq!(str(&spans[1], "gen_ai.tool.name"), Some("shell"));
        assert_eq!(
            str(&spans[1], "gen_ai.tool.call.result"),
            Some("ok. 12 passed")
        );
    }

    /// Why: a body that is not the provider's format still records the call: its request's
    /// model and no tokens.
    #[test]
    fn an_unreadable_answer_is_a_chat_span_without_tokens() {
        let req =
            json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]}).to_string();
        let spans = call(&anthropic(req.as_bytes(), b"<html>bad gateway</html>"));
        assert_eq!(spans.len(), 1);
        assert_eq!(str(&spans[0], "gen_ai.request.model"), Some("m"));
        assert_eq!(attr(&spans[0], "gen_ai.usage.output_tokens"), None);
    }
}

#[cfg(test)]
mod props {
    use super::tests::{anthropic, int, sse};
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Why: whatever a provider or a client sends, deriving never panics.
        #[test]
        fn any_bytes_derive_without_a_panic(
            req in proptest::collection::vec(any::<u8>(), 0..512),
            body in proptest::collection::vec(any::<u8>(), 0..512),
            path in prop_oneof![Just("/v1/messages"), Just("/v1/chat/completions"), Just("/v1/responses")],
            status in any::<u16>(),
        ) {
            let c = Call { path, status, ..anthropic(&req, &body) };
            let _ = call(&c);
        }

        /// Why: a call derived again (a gateway restarted, history derived over) is the same
        /// spans, so a destination's dedup by id holds.
        #[test]
        fn deriving_a_call_twice_gives_the_same_spans(n in 0usize..6, content: bool) {
            let (req, body) = (tool_request(n).to_string(), sse(&[]));
            let c = Call { content, ..anthropic(req.as_bytes(), body.as_bytes()) };
            prop_assert_eq!(call(&c), call(&c));
        }

        /// Why: every tool result is one span, named by the call that asked for it.
        #[test]
        fn every_tool_result_is_one_span_named_by_its_call(n in 0usize..12) {
            let (req, body) = (tool_request(n).to_string(), sse(&[]));
            let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
            prop_assert_eq!(spans.len(), n + 1);
            for (i, s) in spans[1..].iter().enumerate() {
                prop_assert_eq!(s.name.clone(), format!("execute_tool tool{i}"));
            }
            let ids: std::collections::BTreeSet<_> = spans.iter().map(|s| s.span_id).collect();
            prop_assert_eq!(ids.len(), spans.len());
        }

        /// Why: the answer's usage is cumulative: the tokens are its last count, never a sum.
        #[test]
        fn the_output_tokens_are_the_last_count(counts in proptest::collection::vec(0i64..100_000, 1..8)) {
            let mut ev = vec![("message_start", json!({"type": "message_start", "message": {"id": "m", "model": "m", "usage": {"input_tokens": 3, "output_tokens": 1}}}))];
            ev.extend(counts.iter().map(|c| ("message_delta", json!({"type": "message_delta", "delta": {}, "usage": {"output_tokens": c}}))));
            let (req, body) = (tool_request(0).to_string(), sse(&ev));
            let spans = call(&anthropic(req.as_bytes(), body.as_bytes()));
            prop_assert_eq!(int(&spans[0], "gen_ai.usage.output_tokens"), counts.last().copied());
        }

        /// Why: servers end event lines with `\n` or `\r\n`; both read the same.
        #[test]
        fn crlf_events_read_as_lf_ones(n in 0i64..1000) {
            let ev = [("message_start", json!({"type": "message_start", "message": {"id": "m", "model": "m", "usage": {"input_tokens": n, "output_tokens": 1}}}))];
            let lf = sse(&ev);
            let crlf = lf.replace('\n', "\r\n");
            let req = tool_request(0).to_string();
            let a = call(&anthropic(req.as_bytes(), lf.as_bytes()));
            let b = call(&anthropic(req.as_bytes(), crlf.as_bytes()));
            prop_assert_eq!(a, b);
        }
    }

    /// An Anthropic request whose last turn returns `n` tool results.
    fn tool_request(n: usize) -> Json {
        let uses: Vec<Json> = (0..n)
            .map(|i| json!({"type": "tool_use", "id": format!("t{i}"), "name": format!("tool{i}"), "input": {}}))
            .collect();
        let results: Vec<Json> = (0..n)
            .map(
                |i| json!({"type": "tool_result", "tool_use_id": format!("t{i}"), "content": "ok"}),
            )
            .collect();
        let mut messages = vec![json!({"role": "user", "content": "go"})];
        if n > 0 {
            messages.push(json!({"role": "assistant", "content": uses}));
            messages.push(json!({"role": "user", "content": results}));
        }
        json!({"model": "m", "messages": messages})
    }
}
