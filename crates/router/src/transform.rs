// Imported from darkfiber pr979 (482d63b) crates/router/src/transform.rs: Redact, Plan, apply, check, props. Matching and sampling are in rules.rs.
//! What each destination is sent of a span: transforms at delivery, so the span as received is
//! what a destination that transforms nothing gets. A named transform is configured here and
//! referenced by routes (`transforms: [name]`); a destination's `Plan` is the strictest of the
//! transforms of every route that sent a span there.
//!
//! The order of a plan: `include_only`, deletions (named attributes, content, user identity),
//! `rename`, `set`, enrichment, pattern redaction, `truncate`, `encrypt`. Redaction is after
//! everything that can add text, and encryption last, so ciphertext is never scanned.
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use otlp::{Log, Span, Value};
use regex::Regex;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::config::Secret;
use crate::cost::Prices;
use crate::normalize::{self, GenAi};
use crate::pii::{Allow, Pattern, PatternSpec, redact};
use crate::rules::glob;

pub use crate::pii::{MASK, With};

/// A named transform.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TransformConfig {
    #[serde(default)]
    pub redact: Redact,
    /// Keep only these attributes (names or globs) of the span, its events and links.
    #[serde(default)]
    pub include_only: Vec<String>,
    /// Cap every string attribute at this many bytes, marking `…[truncated n]`.
    #[serde(default)]
    pub truncate: Option<Truncate>,
    /// Set span attributes (a scalar each), replacing any.
    #[serde(default)]
    pub set: BTreeMap<String, serde_json::Value>,
    /// Rename attributes (old: new).
    #[serde(default)]
    pub rename: BTreeMap<String, String>,
    /// Delete attributes (names or globs) from the span, events, links and resource.
    #[serde(default)]
    pub delete: Vec<String>,
    /// `drop`: remove `user.*` and `enduser.*`.
    #[serde(default)]
    pub user_identity: UserIdentity,
    #[serde(default)]
    pub encrypt: Option<Encrypt>,
    #[serde(default)]
    pub enrich: Enrich,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Truncate {
    pub max_bytes: usize,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum UserIdentity {
    #[default]
    Keep,
    Drop,
}

/// AES-256-GCM on named fields: `enc:v1:` and the base64 of nonce and ciphertext.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Encrypt {
    /// Attribute names or globs of the span and its events.
    pub fields: Vec<String>,
    /// 32 bytes, base64 (`openssl rand -base64 32`).
    pub key: Secret,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Enrich {
    /// `gen_ai.usage.cost` from tokens and a price table, where the span states none.
    #[serde(default)]
    pub cost: bool,
    /// `router.tenant`.
    #[serde(default)]
    pub tenant: Option<String>,
    /// `router.route`: the names of the routes that sent the span.
    #[serde(default)]
    pub route: bool,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Redact {
    /// `drop`: the messages in and out, system instructions, tools' definitions, arguments
    /// and results, and error text (exception message and stack trace, the status message)
    /// go, from the span and its events (`CONTENT`).
    #[serde(default)]
    pub content: Content,
    /// Attributes that go (names or globs), from the span, its events, its links and its resource.
    #[serde(default)]
    pub attributes: Vec<String>,
    /// What is hidden in every string the span holds: a built-in (`email`, `phone`,
    /// `credit_card`, `ssn`, `iban`, `ip`, `api_key`, `jwt`), a regular expression, or
    /// `{name, pattern}`.
    #[serde(default)]
    pub patterns: Vec<PatternSpec>,
    /// Regular expressions: what one matches is never hidden.
    #[serde(default)]
    pub allow: Vec<String>,
    /// How: `[REDACTED]` (`mask`), a keyed hash of what matched (`hash`, with `key`: the
    /// same text hashes the same, so joins still work), or nothing (`remove`).
    #[serde(default)]
    pub with: With,
    #[serde(default)]
    pub key: Option<Secret>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Content {
    #[default]
    Keep,
    Drop,
}

/// The attributes that hold a call's content, across the conventions (GenAI semconv's
/// opt-in ones and their older shapes, OpenInference, OpenLLMetry, Langfuse, the Vercel AI
/// SDK, Pydantic AI, Logfire, Strands, Claude Code): messages, instructions, tools'
/// definitions, arguments and results, retrieved documents, and the error text that can quote
/// them. Matched by name or as a prefix followed by `.`, on spans, events and log records.
pub const CONTENT: &[&str] = &[
    "gen_ai.input.messages",
    "gen_ai.output.messages",
    "gen_ai.system_instructions",
    "gen_ai.tool.definitions",
    "gen_ai.tool.description",
    "gen_ai.tool.call.arguments",
    "gen_ai.tool.call.result",
    "gen_ai.prompt",
    "gen_ai.completion",
    "gen_ai.retrieval.query.text",
    "gen_ai.retrieval.documents",
    "gen_ai.evaluation.explanation",
    "input.value",
    "output.value",
    "llm.input_messages",
    "llm.output_messages",
    "llm.prompts",
    "llm.invocation_parameters",
    "llm.function_call",
    "llm.tools",
    "llm.prompt_template.template",
    "llm.prompt_template.variables",
    "tool.description",
    "tool.parameters",
    "retrieval.documents",
    "reranker.query",
    "reranker.input_documents",
    "reranker.output_documents",
    "embedding.embeddings",
    "llm.request.functions",
    "traceloop.entity.input",
    "traceloop.entity.output",
    "traceloop.prompt.template",
    "traceloop.prompt.template_variables",
    "mcp.request.argument",
    "mcp.response.value",
    "db.query.result.document",
    // CrewAI interpolates the run's inputs into its tasks' and agents' text
    "crewai.crew.result",
    "crewai.crew.tasks",
    "crewai.crew.agents",
    "crewai.crew.tasks_output",
    "crewai.agent.result",
    "crewai.agent.goal",
    "crewai.agent.backstory",
    "crewai.task.result",
    "crewai.task.description",
    "crewai.task.expected_output",
    "ai.prompt",
    "ai.response.text",
    "ai.response.object",
    "ai.response.toolCalls",
    "ai.response.reasoning",
    "ai.toolCall.args",
    "ai.toolCall.result",
    "ai.value",
    "ai.values",
    "langfuse.observation.input",
    "langfuse.observation.output",
    "langfuse.observation.status_message",
    "langfuse.trace.input",
    "langfuse.trace.output",
    // Pydantic AI's (`events` is as broad as its name: it goes with the content, to be safe)
    "all_messages_events",
    "events",
    "model_request_parameters",
    "pydantic_ai.all_messages",
    "final_result",
    "tool_arguments",
    "tool_response",
    // Logfire's
    "request_data",
    "response_data",
    // Strands'
    "tool.result",
    // Claude Code's
    "user_prompt",
    "new_context",
    "system_reminders",
    "system_prompt_preview",
    "user_system_prompt",
    "response.model_output",
    "tool_input",
    "full_command",
    "bash_command",
    // an error's text quotes what failed (a stack trace repeats the message)
    "error.message",
    "error_message",
    "exception.message",
    "exception.stacktrace",
];

/// More content, as an event's or a log record's attributes only, where these generic names
/// hold the record's text (the GenAI message events, Claude Code's and Gemini CLI's events).
pub const EVENT_CONTENT: &[&str] = &[
    "content",
    "message",
    "body",
    "gen_ai.event.content",
    "prompt",
    "prompt_text",
    "response",
    "tool_parameters",
    "error",
    "output",
    "diff",
    "function_args",
    "request_text",
    "response_text",
    "reasoning",
    "reason",
];

pub fn is_content(k: &str) -> bool {
    CONTENT
        .iter()
        .any(|c| k == *c || k.strip_prefix(c).is_some_and(|r| r.starts_with('.')))
}

/// Where an attribute is, for what of it stays.
#[derive(Clone, Copy, PartialEq)]
enum At {
    /// A span's, its scope's or a link's.
    Span,
    /// An event's or a log record's: its generic names (`EVENT_CONTENT`) are content too.
    Record,
    /// The resource's: `include_only` never takes its `service.*` and `router.*`.
    Resource,
}

/// A destination's whole transform of a span: what every transform that applies asks, the
/// strictest of each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub drop_content: bool,
    pub attributes: BTreeSet<String>,
    pub patterns: Vec<Pattern>,
    pub with: With,
    /// The hash's key, when every transform that redacts by pattern hashes (else masked).
    pub hash_key: Option<Vec<u8>>,
    pub include_only: Option<BTreeSet<String>>,
    pub truncate: Option<usize>,
    pub set: BTreeMap<String, Value>,
    pub rename: BTreeMap<String, String>,
    pub user_identity: bool,
    pub encrypt: BTreeSet<String>,
    pub enc_key: Option<[u8; 32]>,
    pub cost: bool,
    pub tenant: Option<String>,
    /// `router.route` is wanted, with the names of the routes that sent the span.
    pub route_attr: bool,
    pub routes: BTreeSet<String>,
    /// The prices of `cost` (the router's, set when the routes are compiled).
    pub prices: Option<Arc<Prices>>,
}

fn json_value(v: &serde_json::Value) -> Option<Value> {
    use serde_json::Value as J;
    Some(match v {
        J::String(s) => Value::Str(s.clone()),
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Double(n.as_f64().unwrap_or(0.0)), Value::Int),
        _ => return None,
    })
}

fn key_bytes(k: &Secret) -> Result<[u8; 32]> {
    let raw = STANDARD.decode(k.expose().trim()).context("not base64")?;
    raw.try_into().map_err(|_| anyhow::anyhow!("not 32 bytes"))
}

impl Plan {
    /// Whether attribute `k`, found `at`, stays.
    fn keeps(&self, k: &str, at: At) -> bool {
        let content = is_content(k) || (at == At::Record && EVENT_CONTENT.contains(&k));
        let gone = globbed(&self.attributes, k)
            || (self.drop_content && content)
            || (self.user_identity && (k.starts_with("user.") || k.starts_with("enduser.")));
        let named = at == At::Resource && (k.starts_with("service.") || k.starts_with("router."));
        !gone && (named || self.include_only.as_ref().is_none_or(|i| globbed(i, k)))
    }

    /// What one transform asks; an error for what would not hold.
    pub fn of(t: &TransformConfig) -> Result<Plan> {
        let r = &t.redact;
        let allow = (r.allow.iter())
            .map(|a| {
                Regex::new(a)
                    .map(Allow)
                    .with_context(|| format!("redact.allow {a:?}"))
            })
            .collect::<Result<Vec<_>>>()?;
        let patterns = (r.patterns.iter())
            .map(|p| {
                let mut p = Pattern::from_spec(p).context("redact.patterns")?;
                p.allow = allow.clone();
                Ok(p)
            })
            .collect::<Result<Vec<_>>>()?;
        if r.with == With::Hash && !patterns.is_empty() && r.key.is_none() {
            bail!("redact: `with: hash` needs `key`");
        }
        let mut set = BTreeMap::new();
        for (k, v) in &t.set {
            set.insert(
                k.clone(),
                json_value(v).with_context(|| format!("set.{k}: a string, number or boolean"))?,
            );
        }
        for (k, v) in &t.rename {
            ensure!(!k.is_empty() && !v.is_empty(), "rename: names, not empty");
        }
        if let Some(tr) = t.truncate {
            ensure!(tr.max_bytes >= 1, "truncate.max_bytes: at least 1");
        }
        let enc_key = match &t.encrypt {
            Some(e) => {
                ensure!(!e.fields.is_empty(), "encrypt.fields: at least one");
                Some(key_bytes(&e.key).context("encrypt.key: 32 bytes as base64")?)
            }
            None => None,
        };
        Ok(Plan {
            drop_content: r.content == Content::Drop,
            attributes: r.attributes.iter().chain(&t.delete).cloned().collect(),
            with: r.with,
            hash_key: (r.with == With::Hash && !patterns.is_empty())
                .then(|| r.key.as_ref().map(|k| k.expose().as_bytes().to_vec()))
                .flatten(),
            patterns,
            include_only: (!t.include_only.is_empty())
                .then(|| t.include_only.iter().cloned().collect()),
            truncate: t.truncate.map(|t| t.max_bytes),
            set,
            rename: t.rename.clone(),
            user_identity: t.user_identity == UserIdentity::Drop,
            encrypt: t
                .encrypt
                .iter()
                .flat_map(|e| e.fields.iter().cloned())
                .collect(),
            enc_key,
            cost: t.enrich.cost,
            tenant: t.enrich.tenant.clone(),
            route_attr: t.enrich.route,
            routes: BTreeSet::new(),
            prices: None,
        })
    }

    /// Only what hides: what it adds, renames and works out is for the spans its routes send.
    pub fn redaction(self) -> Plan {
        Plan {
            set: BTreeMap::new(),
            rename: BTreeMap::new(),
            cost: false,
            tenant: None,
            route_attr: false,
            ..self
        }
    }

    /// Whether this plan changes nothing: no transform, only the route and price metadata that
    /// compiling routes attaches.
    pub fn is_identity(&self) -> bool {
        !self.drop_content
            && self.attributes.is_empty()
            && self.patterns.is_empty()
            && self.hash_key.is_none()
            && self.include_only.is_none()
            && self.truncate.is_none()
            && self.set.is_empty()
            && self.rename.is_empty()
            && !self.user_identity
            && self.encrypt.is_empty()
            && self.enc_key.is_none()
            && !self.cost
            && self.tenant.is_none()
            && !self.route_attr
    }

    /// Adds what `other` asks: the strictest of each (a remove beats a mask beats a hash; an
    /// allowlist is the intersection). Two transforms that hash with different keys, or encrypt
    /// with different keys, are an error: there is no first one to prefer silently.
    pub fn merge(&mut self, other: Plan) -> Result<()> {
        let (mine, theirs) = (!self.patterns.is_empty(), !other.patterns.is_empty());
        if let (true, true, With::Hash, With::Hash) = (mine, theirs, self.with, other.with) {
            ensure!(
                self.hash_key == other.hash_key,
                "two transforms hash with different keys"
            );
        }
        match (mine, theirs) {
            (_, false) => {}
            (false, true) => {
                self.with = other.with;
                self.hash_key = other.hash_key;
            }
            (true, true) => {
                self.with = self.with.max(other.with);
                self.hash_key = (self.with == With::Hash)
                    .then(|| self.hash_key.take().or(other.hash_key))
                    .flatten();
            }
        }
        for p in other.patterns {
            if !self.patterns.contains(&p) {
                self.patterns.push(p);
            }
        }
        if let (Some(a), Some(b)) = (&self.enc_key, &other.enc_key) {
            ensure!(a == b, "two transforms encrypt with different keys");
        }
        self.enc_key = self.enc_key.or(other.enc_key);
        self.drop_content |= other.drop_content;
        self.attributes.extend(other.attributes);
        self.include_only = match (self.include_only.take(), other.include_only) {
            (Some(a), Some(b)) => Some(a.intersection(&b).cloned().collect()),
            (a, b) => a.or(b),
        };
        self.truncate = match (self.truncate, other.truncate) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.set.extend(other.set);
        self.rename.extend(other.rename);
        self.user_identity |= other.user_identity;
        self.encrypt.extend(other.encrypt);
        self.cost |= other.cost;
        self.tenant = other.tenant.or(self.tenant.take());
        self.route_attr |= other.route_attr;
        self.routes.extend(other.routes);
        self.prices = self.prices.take().or(other.prices);
        Ok(())
    }
}

fn globbed(set: &BTreeSet<String>, k: &str) -> bool {
    set.iter().any(|g| glob(g, k))
}

fn walk(v: &mut Value, f: &mut dyn FnMut(&mut String)) {
    match v {
        Value::Str(s) => f(s),
        Value::Array(a) => a.iter_mut().for_each(|v| walk(v, f)),
        Value::Map(m) => m.iter_mut().for_each(|(_, v)| walk(v, f)),
        _ => {}
    }
}

/// As `walk`, for redaction: map keys are hidden too, and bytes are read as text (lossy) and
/// become text if anything in them is hidden.
fn walk_hide(v: &mut Value, f: &mut dyn FnMut(&mut String)) {
    match v {
        Value::Str(s) => f(s),
        Value::Bytes(b) => {
            let mut t = String::from_utf8_lossy(b).into_owned();
            let before = t.clone();
            f(&mut t);
            if t != before {
                *v = Value::Str(t);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| walk_hide(v, f)),
        Value::Map(m) => m.iter_mut().for_each(|(k, v)| {
            f(k);
            walk_hide(v, f)
        }),
        _ => {}
    }
}

const TRUNCATED: &str = "…[truncated ";

fn truncate(s: &mut String, max: usize) {
    if let Some(i) = s.rfind(TRUNCATED)
        && i <= max
        && s[i + TRUNCATED.len()..]
            .strip_suffix(']')
            .is_some_and(|n| n.parse::<usize>().is_ok())
    {
        return;
    }
    if s.len() <= max {
        return;
    }
    let cut = (0..=max)
        .rev()
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(0);
    let gone = s.len() - cut;
    s.truncate(cut);
    s.push_str(&format!("{TRUNCATED}{gone}]"));
}

const ENC: &str = "enc:v1:";

fn encrypt(key: &[u8; 32], plain: &str) -> String {
    let cipher = Aes256Gcm::new(key.into());
    let nonce: [u8; 12] = rand::random();
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce), plain.as_bytes())
        .expect("AES-GCM encrypts");
    format!("{ENC}{}", STANDARD.encode([&nonce[..], &ct[..]].concat()))
}

/// The text of an `enc:v1:` value, under `key`.
pub fn decrypt(key: &[u8; 32], enc: &str) -> Option<String> {
    let raw = STANDARD.decode(enc.strip_prefix(ENC)?).ok()?;
    (raw.len() > 12).then_some(())?;
    let (nonce, ct) = raw.split_at(12);
    let plain = Aes256Gcm::new(key.into())
        .decrypt(Nonce::from_slice(nonce), ct)
        .ok()?;
    String::from_utf8(plain).ok()
}

/// `span` transformed by `plan`.
pub fn apply(plan: &Plan, mut span: Span) -> Span {
    let view = plan.cost.then(|| GenAi::of(&span, plan.prices.as_deref()));
    span.attributes.retain(|(k, _)| plan.keeps(k, At::Span));
    span.scope
        .attributes
        .retain(|(k, _)| plan.keeps(k, At::Span));
    if plan.drop_content {
        span.status_message.clear();
    }
    for e in &mut span.events {
        e.attributes.retain(|(k, _)| plan.keeps(k, At::Record));
    }
    for l in &mut span.links {
        l.attributes.retain(|(k, _)| plan.keeps(k, At::Span));
    }
    let mut resource: Vec<(String, Value)> = span.resource.iter().cloned().collect();
    resource.retain(|(k, _)| plan.keeps(k, At::Resource));
    let kvs = span
        .attributes
        .iter_mut()
        .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()))
        .chain(span.links.iter_mut().flat_map(|l| l.attributes.iter_mut()))
        .chain(span.scope.attributes.iter_mut());
    for (k, _) in kvs {
        if let Some(to) = plan.rename.get(k.as_str()) {
            *k = to.clone();
        }
    }
    for (k, v) in &plan.set {
        span.attributes.retain(|(n, _)| n != k);
        span.attributes.push((k.clone(), v.clone()));
    }
    let mut add = |k: &str, v: Value| {
        if !span.attributes.iter().any(|(n, _)| n == k) {
            span.attributes.push((k.to_string(), v));
        }
    };
    if let Some(c) = view.and_then(|v| v.cost_usd) {
        add("gen_ai.usage.cost", Value::Double(c));
    }
    if let Some(t) = &plan.tenant {
        add("router.tenant", Value::Str(t.clone()));
    }
    if plan.route_attr && !plan.routes.is_empty() {
        let names: Vec<&str> = plan.routes.iter().map(String::as_str).collect();
        add("router.route", Value::Str(names.join(",")));
    }
    if !plan.patterns.is_empty() {
        let key = plan.hash_key.as_deref();
        let mut hide = |t: &mut String| redact(&plan.patterns, t, plan.with, key);
        let kvs = (span.attributes.iter_mut().chain(resource.iter_mut()))
            .chain(span.scope.attributes.iter_mut())
            .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()))
            .chain(span.links.iter_mut().flat_map(|l| l.attributes.iter_mut()));
        kvs.for_each(|(k, v)| {
            hide(k);
            walk_hide(v, &mut hide)
        });
        hide(&mut span.name);
        hide(&mut span.status_message);
        hide(&mut span.trace_state);
        hide(&mut span.scope.name);
        hide(&mut span.scope.version);
        for e in &mut span.events {
            hide(&mut e.name);
        }
    }
    if let Some(max) = plan.truncate {
        let kvs = (span.attributes.iter_mut())
            .chain(span.scope.attributes.iter_mut())
            .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()))
            .chain(span.links.iter_mut().flat_map(|l| l.attributes.iter_mut()));
        kvs.for_each(|(_, v)| walk(v, &mut |s| truncate(s, max)));
        truncate(&mut span.name, max);
        truncate(&mut span.status_message, max);
        truncate(&mut span.trace_state, max);
        truncate(&mut span.scope.name, max);
        truncate(&mut span.scope.version, max);
        for e in &mut span.events {
            truncate(&mut e.name, max);
        }
    }
    if let Some(key) = &plan.enc_key {
        let kvs = (span.attributes.iter_mut())
            .chain(span.scope.attributes.iter_mut())
            .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()));
        for (_, v) in kvs.filter(|(k, _)| globbed(&plan.encrypt, k)) {
            let plain = match &*v {
                Value::Array(_) | Value::Map(_) => Some(normalize::to_json(v).to_string()),
                // (bytes as text, as redaction reads them)
                Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                v => normalize::text(v),
            };
            if let Some(p) = plain.filter(|p| !p.starts_with(ENC)) {
                *v = Value::Str(encrypt(key, &p));
            }
        }
    }
    span.resource = resource.into();
    span
}

/// `log` transformed by `plan`: attributes and body get the same deletions, content drop,
/// rename/set/enrichment, pattern redaction, truncation and encryption a span's do (its
/// attributes as an event's: a record's generic names are its content too).
pub fn apply_log(plan: &Plan, mut log: Log) -> Log {
    if plan.is_identity() {
        return log;
    }
    if plan.drop_content {
        log.body = Value::Empty;
    }
    log.attributes.retain(|(k, _)| plan.keeps(k, At::Record));
    log.scope
        .attributes
        .retain(|(k, _)| plan.keeps(k, At::Span));
    let mut resource: Vec<(String, Value)> = log.resource.iter().cloned().collect();
    resource.retain(|(k, _)| plan.keeps(k, At::Resource));
    for (k, _) in log
        .attributes
        .iter_mut()
        .chain(log.scope.attributes.iter_mut())
    {
        if let Some(to) = plan.rename.get(k.as_str()) {
            *k = to.clone();
        }
    }
    for (k, v) in &plan.set {
        log.attributes.retain(|(n, _)| n != k);
        log.attributes.push((k.clone(), v.clone()));
    }
    if let Some(t) = &plan.tenant
        && !log.attributes.iter().any(|(n, _)| n == "router.tenant")
    {
        log.attributes
            .push(("router.tenant".into(), Value::Str(t.clone())));
    }
    if !plan.patterns.is_empty() {
        let key = plan.hash_key.as_deref();
        let mut hide = |t: &mut String| redact(&plan.patterns, t, plan.with, key);
        hide(&mut log.scope.name);
        hide(&mut log.scope.version);
        let kvs = (log.attributes.iter_mut().chain(resource.iter_mut()))
            .chain(log.scope.attributes.iter_mut());
        for (k, v) in kvs {
            hide(k);
            walk_hide(v, &mut hide);
        }
        walk_hide(&mut log.body, &mut hide);
        hide(&mut log.event_name);
        hide(&mut log.severity_text);
    }
    if let Some(max) = plan.truncate {
        for (_, v) in log
            .attributes
            .iter_mut()
            .chain(log.scope.attributes.iter_mut())
        {
            walk(v, &mut |s| truncate(s, max));
        }
        walk(&mut log.body, &mut |s| truncate(s, max));
        truncate(&mut log.event_name, max);
        truncate(&mut log.severity_text, max);
        truncate(&mut log.scope.name, max);
        truncate(&mut log.scope.version, max);
    }
    if let Some(key) = &plan.enc_key {
        for (k, v) in log
            .attributes
            .iter_mut()
            .chain(log.scope.attributes.iter_mut())
        {
            if globbed(&plan.encrypt, k) {
                let plain = match &*v {
                    Value::Array(_) | Value::Map(_) => Some(normalize::to_json(v).to_string()),
                    Value::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
                    v => normalize::text(v),
                };
                if let Some(p) = plain.filter(|p| !p.starts_with(ENC)) {
                    *v = Value::Str(encrypt(key, &p));
                }
            }
        }
    }
    log.resource = resource.into();
    log
}

/// A transform checked: patterns that compile (each alone), a hash that has its key, an
/// encryption key of the right size.
pub fn check(name: &str, t: &TransformConfig) -> Result<()> {
    Plan::of(t)
        .map(|_| ())
        .with_context(|| format!("transforms.{name}"))
}

#[cfg(test)]
mod props {
    use super::*;
    use proptest::prelude::*;

    fn s(v: &str) -> Value {
        Value::Str(v.into())
    }

    fn span(attrs: Vec<(String, Value)>, resource: Vec<(String, Value)>) -> Span {
        Span {
            trace_id: [7; 16],
            attributes: attrs,
            resource: resource.into(),
            ..Span::default()
        }
    }

    fn plan(j: serde_json::Value) -> Plan {
        Plan::of(&serde_json::from_value(j).unwrap()).unwrap()
    }

    fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            "[a-z ]{0,8}",
            "[a-z]{1,6}@[a-z]{1,6}\\.(com|io)",
            "4111[ -]?1111[ -]?1111[ -]?1111",
            "[a-z ]{0,4}[a-z]{1,4}@x\\.org[a-z ]{0,4}",
            "ssn 123-45-6789 ip 10\\.0\\.0\\.[0-9]",
            "4{13,24}::[a-f]",
            "key sk-ant-api03-abcdefghijklmnopqrstuvwxyz and eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig-nature",
        ]
    }

    fn strings(sp: &Span) -> Vec<String> {
        fn of(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::Str(s) => out.push(s.clone()),
                Value::Bytes(b) => out.push(String::from_utf8_lossy(b).into_owned()),
                Value::Array(a) => a.iter().for_each(|v| of(v, out)),
                Value::Map(m) => m.iter().for_each(|(k, v)| {
                    out.push(k.clone());
                    of(v, out)
                }),
                _ => {}
            }
        }
        let mut out = vec![sp.name.clone(), sp.status_message.clone()];
        out.extend([
            sp.trace_state.clone(),
            sp.scope.name.clone(),
            sp.scope.version.clone(),
        ]);
        out.extend(sp.events.iter().map(|e| e.name.clone()));
        let kvs = (sp.attributes.iter().chain(sp.resource.iter()))
            .chain(sp.scope.attributes.iter())
            .chain(sp.events.iter().flat_map(|e| e.attributes.iter()))
            .chain(sp.links.iter().flat_map(|l| l.attributes.iter()));
        kvs.for_each(|(k, v)| {
            out.push(k.clone());
            of(v, &mut out)
        });
        out
    }

    const ALL: [&str; 8] = [
        "email",
        "phone",
        "credit_card",
        "ssn",
        "iban",
        "ip",
        "api_key",
        "jwt",
    ];

    /// Why: a schema URL names a schema, it is not content: truncation and PII redaction must
    /// leave both schema URLs of a span and of a log as they came.
    #[test]
    fn schema_urls_are_not_transformed() {
        let url = "https://example.com/schemas/1.2.3?user=a@b.com";
        let p = plan(serde_json::json!({
            "truncate": {"max_bytes": 5},
            "redact": {"patterns": ["email"], "with": "hash", "key": "k"},
        }));
        let mut sp = span(vec![], vec![]);
        sp.scope.schema_url = url.into();
        sp.scope.resource_schema_url = url.into();
        let out = apply(&p, sp);
        assert_eq!(out.scope.schema_url, url);
        assert_eq!(out.scope.resource_schema_url, url);
        let mut lg = Log::default();
        lg.scope.schema_url = url.into();
        lg.scope.resource_schema_url = url.into();
        let out = apply_log(&p, lg);
        assert_eq!(out.scope.schema_url, url);
        assert_eq!(out.scope.resource_schema_url, url);
    }

    proptest! {
        /// Why (§3.3, Redact): a destination that must not get a tenant's users' addresses,
        /// card numbers, keys or tokens gets none, wherever in the span they are (its
        /// attributes, nested values, its events', links' and resource's, its name and status),
        /// by mask, hash or remove, and redacting again changes nothing; listed attributes
        /// go everywhere and content goes from the span and its events; what was not asked for
        /// stays. A hash is the same for the same text and key, and another key's differs.
        #[test]
        fn redaction_leaves_no_match_is_idempotent_and_takes_only_what_it_says(
            texts in proptest::collection::vec(text(), 6),
            with in 0..3usize,
            drop_content in any::<bool>(),
        ) {
            let kv = |k: &str, t: &str| (k.to_string(), s(t));
            let mut sp = span(
                vec![
                    kv("note", &texts[0]),
                    ("nested".into(), Value::Array(vec![Value::Map(vec![kv("x", &texts[1])])])),
                    kv("user.email", &texts[2]),
                    kv("gen_ai.input.messages", &texts[3]),
                    kv("gen_ai.prompt.0.content", &texts[3]),
                    kv("input.value", &texts[3]),
                    ("n".into(), Value::Int(4111)),
                    ("raw".into(), Value::Bytes(texts[2].clone().into_bytes())),
                    (texts[3].clone(), Value::Map(vec![(texts[4].clone(), Value::Empty)])),
                ],
                vec![kv("host.owner", &texts[4]), kv("user.email", "a@b.io")],
            );
            sp.name = texts[5].clone();
            sp.status_message = texts[0].clone();
            sp.trace_state = texts[1].clone();
            sp.scope = otlp::Scope {
                name: texts[2].clone(),
                version: texts[3].clone(),
                attributes: vec![kv("user.email", &texts[4]), kv("lib.note", &texts[0])],
                ..Default::default()
            };
            sp.events = vec![otlp::Event { time_ns: 1, name: "gen_ai.choice".into(),
                attributes: vec![kv("message", &texts[1]), kv("index", "0")] }];
            sp.links = vec![otlp::Link { attributes: vec![kv("user.email", &texts[2])], ..Default::default() }];
            let with = ["mask", "hash", "remove"][with];
            let p = plan(serde_json::json!({
                "redact": {"content": if drop_content {"drop"} else {"keep"}, "attributes": ["user.email"],
                           "patterns": ALL, "with": with, "key": "k1"}}));
            let out = apply(&p, sp.clone());
            let pats: Vec<Pattern> = ALL.iter().map(|n| Pattern::builtin(n).unwrap()).collect();
            for t in strings(&out) {
                prop_assert!(pats.iter().all(|r| !r.is_match(&t)), "{t:?} left");
            }
            prop_assert_eq!(&apply(&p, out.clone()), &out, "idempotent");
            let keys = |kv: &[(String, Value)]| kv.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
            prop_assert!(!keys(&out.attributes).contains(&"user.email".into()));
            prop_assert!(!keys(&out.resource).contains(&"user.email".into()));
            prop_assert!(out.links[0].attributes.is_empty());
            prop_assert!(!keys(&out.scope.attributes).contains(&"user.email".into()));
            let content = keys(&out.attributes).iter().any(|k| k.starts_with("gen_ai.input") || k.starts_with("gen_ai.prompt") || k == "input.value");
            prop_assert_eq!(content, !drop_content);
            prop_assert_eq!(keys(&out.events[0].attributes).contains(&"message".into()), !drop_content);
            prop_assert!(keys(&out.events[0].attributes).contains(&"index".into()));
            prop_assert!(keys(&out.attributes).contains(&"note".into()) && keys(&out.attributes).contains(&"n".into()));
            prop_assert_eq!(&out.attributes.iter().find(|(k, _)| k == "n").unwrap().1, &Value::Int(4111));
            if with == "hash" {
                prop_assert_eq!(&apply(&p, sp.clone()), &out, "a hash is stable");
                if Pattern::builtin("email").unwrap().is_match(&texts[0]) {
                    let other = plan(serde_json::json!({"redact": {"patterns": ["email"], "with": "hash", "key": "k2"}}));
                    let same = plan(serde_json::json!({"redact": {"patterns": ["email"], "with": "hash", "key": "k1"}}));
                    prop_assert_ne!(&apply(&other, sp.clone()).attributes[0], &apply(&same, sp.clone()).attributes[0]);
                }
            }
        }

        /// Why (the privacy mode promise): with content drop, text under any content key, at any
        /// depth, on the span, its scope, events or resource, or quoted by an exception or the
        /// status, is in no string a destination receives; what is not content stays, and
        /// dropping again changes nothing.
        #[test]
        fn content_drop_leaves_no_content_behind(
            i in 0..CONTENT.len(),
            suffix in "(\\.[0-9a-z_]{1,6}){0,2}",
            t in "[A-Z]{6,12}",
        ) {
            let kv = |k: &str| (k.to_string(), s(&t));
            let k = format!("{}{suffix}", CONTENT[i]);
            let mut sp = span(vec![kv(&k), ("note".into(), s("kept"))], vec![kv(&k)]);
            sp.status_message = t.clone();
            sp.scope.attributes = vec![kv(&k)];
            let errors = [k.as_str(), "exception.message", "exception.stacktrace"];
            sp.events = vec![otlp::Event { time_ns: 1, name: "exception".into(),
                attributes: errors.iter().chain(EVENT_CONTENT).map(|k| kv(k)).collect() }];
            let p = plan(serde_json::json!({"redact": {"content": "drop"}}));
            let out = apply(&p, sp);
            prop_assert!(strings(&out).iter().all(|x| !x.contains(&t)), "{out:?}");
            prop_assert_eq!(&out.attributes, &vec![("note".to_string(), s("kept"))]);
            prop_assert_eq!(&apply(&p, out.clone()), &out);
            // a log record's attributes are its content, as an event's are
            let mut attributes: Vec<_> = errors.iter().chain(EVENT_CONTENT).map(|k| kv(k)).collect();
            attributes.push(("note".into(), s("kept")));
            let lg = Log { body: s(&t), attributes, resource: vec![kv(&k)].into(),
                scope: otlp::Scope { attributes: vec![kv(&k)], ..Default::default() }, ..Log::default() };
            let out = apply_log(&p, lg);
            prop_assert!(!format!("{out:?}").contains(&t), "{out:?}");
            prop_assert_eq!(&out.attributes, &vec![("note".to_string(), s("kept"))]);
        }

        /// Why: truncation is a cap that keeps text valid, says what it cut, and cutting again
        /// changes nothing.
        #[test]
        fn truncation_caps_marks_and_is_idempotent(t in "\\PC{0,60}", max in 1usize..30) {
            let p = plan(serde_json::json!({"truncate": {"max_bytes": max}}));
            let mut sp = span(vec![("k".into(), s(&t))], vec![]);
            sp.name = t.clone();
            sp.status_message = t.clone();
            sp.trace_state = t.clone();
            sp.scope.name = t.clone();
            sp.scope.version = t.clone();
            sp.events = vec![otlp::Event { time_ns: 1, name: t.clone(), attributes: vec![] }];
            let mut lg = otlp::Log {
                event_name: t.clone(),
                severity_text: t.clone(),
                scope: otlp::Scope { name: t.clone(), version: t.clone(), ..Default::default() },
                ..Default::default()
            };
            lg = apply_log(&p, lg);
            let out = apply(&p, sp);
            if t.len() > max {
                prop_assert!(out.name.len() <= max + 20);
                prop_assert!(out.status_message.len() <= max + 20);
                prop_assert!(out.trace_state.len() <= max + 20);
                prop_assert!(out.scope.name.len() <= max + 20);
                prop_assert!(out.scope.version.len() <= max + 20);
                prop_assert!(out.events[0].name.len() <= max + 20);
                prop_assert!(lg.event_name.len() <= max + 20);
                prop_assert!(lg.severity_text.len() <= max + 20);
                prop_assert!(lg.scope.name.len() <= max + 20);
                prop_assert!(lg.scope.version.len() <= max + 20);
            }
            let Value::Str(got) = &out.attributes[0].1 else { unreachable!() };
            if t.len() <= max {
                prop_assert_eq!(got, &t);
            } else {
                let i = got.rfind(TRUNCATED).unwrap();
                prop_assert!(i <= max && t.starts_with(&got[..i]));
                let tail = format!("{}]", t.len() - i);
                prop_assert!(got.ends_with(&tail));
            }
            prop_assert_eq!(&apply(&p, out.clone()), &out);
        }

        /// Why: encrypted fields come back with the key, are unreadable without it, and are
        /// never encrypted twice.
        #[test]
        fn encryption_round_trips_and_is_not_applied_twice(t in "\\PC{0,40}") {
            let key = STANDARD.encode([9u8; 32]);
            let p = plan(serde_json::json!({"encrypt": {"fields": ["secret.*"], "key": key}}));
            let out = apply(&p, span(vec![("secret.a".into(), s(&t)), ("open".into(), s(&t))], vec![]));
            let Value::Str(enc) = &out.attributes[0].1 else { unreachable!() };
            prop_assert!(enc.starts_with(ENC));
            prop_assert_eq!(decrypt(&[9u8; 32], enc), Some(t.clone()));
            prop_assert_eq!(decrypt(&[8u8; 32], enc), None);
            prop_assert_eq!(&out.attributes[1].1, &s(&t));
            prop_assert_eq!(&apply(&p, out.clone()), &out);
        }
    }

    /// Why: the scope is as much a part of what a destination receives as the span is, so
    /// deletion, include_only, truncation, encryption and rename reach its attributes, and
    /// patterns reach its name, version and attributes, and the span's trace state.
    #[test]
    fn the_scope_is_transformed_like_the_span() {
        let kv = |k: &str, t: &str| (k.to_string(), s(t));
        let mut sp = span(vec![], vec![]);
        sp.scope.attributes = vec![
            kv("drop.me", "x"),
            kv("keep.me", &"y".repeat(50)),
            kv("old", "z"),
            kv("secret.a", "plain"),
            kv("other", "o"),
        ];
        let p = plan(serde_json::json!({
            "redact": {"attributes": ["drop.*"]},
            "include_only": ["keep.*", "old", "secret.*"],
            "rename": {"old": "new"},
            "truncate": {"max_bytes": 10},
            "encrypt": {"fields": ["secret.*"], "key": STANDARD.encode([9u8; 32])},
        }));
        let out = apply(&p, sp.clone());
        let names: Vec<_> = out
            .scope
            .attributes
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(names, ["keep.me", "new", "secret.a"]);
        assert!(matches!(&out.scope.attributes[0].1, Value::Str(t) if t.contains(TRUNCATED)));
        assert!(matches!(&out.scope.attributes[2].1, Value::Str(t) if t.starts_with(ENC)));
        let l = Log {
            scope: sp.scope.clone(),
            ..Log::default()
        };
        let out = apply_log(&p, l);
        let names: Vec<_> = out
            .scope
            .attributes
            .iter()
            .map(|(k, _)| k.as_str())
            .collect();
        assert_eq!(names, ["keep.me", "new", "secret.a"]);
        assert!(matches!(&out.scope.attributes[2].1, Value::Str(t) if t.starts_with(ENC)));
    }

    /// Why: PII in a log's scope name, version and attributes is redacted like the span's.
    #[test]
    fn a_logs_scope_is_redacted() {
        let l = Log {
            scope: otlp::Scope {
                name: "a@b.io".into(),
                version: "a@b.io".into(),
                attributes: vec![("k".into(), s("a@b.io")), ("a@b.io".into(), s("v"))],
                ..Default::default()
            },
            ..Log::default()
        };
        let p = plan(serde_json::json!({"redact": {"patterns": ["email"]}}));
        let out = apply_log(&p, l);
        let all = [&out.scope.name, &out.scope.version];
        assert!(all.iter().all(|t| !t.contains("a@b.io")));
        assert!(!format!("{:?}", out.scope.attributes).contains("a@b.io"));
    }

    /// Why (found by the `redact` fuzz target): hiding one match can expose another. Here `ip` takes
    /// four digits off a number too long to be a card, and what is left passes for one, after
    /// `credit_card` had its turn. It must not reach the destination, whatever hides it.
    #[test]
    fn a_match_another_pattern_exposes_is_hidden_too() {
        for with in ["mask", "hash", "remove"] {
            let p = plan(serde_json::json!({
                "redact": {"patterns": crate::pii::BUILTINS, "with": with, "key": "k"}}));
            let t = "444444444444444444444::b@\n'z@5";
            let out = apply(&p, span(vec![("a".into(), s(t))], vec![]));
            let Value::Str(left) = &out.attributes[0].1 else {
                panic!()
            };
            assert!(!left.contains("4444444444444"), "{with}: {left:?}");
            assert_eq!(apply(&p, out.clone()), out, "{with}: idempotent");
        }
    }

    /// Why: text nested so that each removal joins up the next match must neither leave one
    /// behind nor cost a pass per level (a megabyte of it would hold a core for minutes). And a
    /// custom pattern that matches a hash label must not hash its own labels over and over.
    #[test]
    fn exposing_match_after_match_is_bounded() {
        let mut t = String::from("x");
        for _ in 0..5_000 {
            t = format!("(a@b{t}.io415) 555-2671");
        }
        let p = plan(
            serde_json::json!({"redact": {"patterns": crate::pii::BUILTINS, "with": "remove"}}),
        );
        let out = apply(&p, span(vec![("a".into(), s(&t))], vec![]));
        assert_eq!(out.attributes[0].1, s(crate::pii::MASK));

        let p = plan(
            serde_json::json!({"redact": {"patterns": ["[0-9]+"], "with": "hash", "key": "k"}}),
        );
        let out = apply(&p, span(vec![("a".into(), s("id 42"))], vec![]));
        let once = format!("id [HASH:{}]", crate::pii::hashed(b"k", "42"));
        assert_eq!(out.attributes[0].1, s(&once));
    }

    /// Why (review of #979): the patterns are checked one by one at start, so they are applied
    /// one by one: joined, two that each fit regex's size limit can overflow it, and the worker
    /// panicked at its first span.
    #[test]
    fn patterns_that_each_fit_are_applied_however_many() {
        let (a, b) = (r"\w{200}".to_string(), r"x\w{200}".to_string());
        let t: TransformConfig =
            serde_json::from_value(serde_json::json!({"redact": {"patterns": [a, b]}})).unwrap();
        check("t", &t).unwrap();
        let long = "y".repeat(250);
        let sp = span(vec![("k".into(), s(&long))], vec![]);
        let out = apply(&Plan::of(&t).unwrap(), sp);
        assert_eq!(out.attributes[0].1, s(&format!("{MASK}{}", "y".repeat(50))));
    }

    /// Why: a field `encrypt` names is never sent in the clear, whatever type it was sent as
    /// (a bytes value used to pass through untouched).
    #[test]
    fn an_encrypted_bytes_value_is_not_left_in_the_clear() {
        let key = STANDARD.encode([7u8; 32]);
        let p = plan(serde_json::json!({"encrypt": {"fields": ["secret"], "key": key}}));
        let sp = span(
            vec![("secret".into(), Value::Bytes(b"hunter2".to_vec()))],
            vec![],
        );
        let out = apply(&p, sp);
        let Value::Str(enc) = &out.attributes[0].1 else {
            panic!("not encrypted: {:?}", out.attributes[0].1)
        };
        assert_eq!(decrypt(&[7u8; 32], enc).as_deref(), Some("hunter2"));
    }

    /// Why: each transform does what its name says, in the order the module states: include_only
    /// keeps the listed, delete and user_identity remove, rename and set change keys, content
    /// drop covers every convention, and a custom pattern with an allow list hides what is not allowed.
    #[test]
    fn each_transform_does_what_it_says() {
        let kv = |k: &str, v: &str| (k.to_string(), s(v));
        let base = || {
            let mut sp = span(
                vec![
                    kv("keep.a", "1"),
                    kv("drop.me", "2"),
                    kv("user.id", "u1"),
                    kv("enduser.id", "e1"),
                    kv("old", "x"),
                    kv("note", "TCK-12 TCK-99 ok"),
                ],
                vec![kv("service.name", "svc"), kv("user.name", "bob")],
            );
            sp.events = vec![otlp::Event {
                attributes: vec![kv("drop.me", "3"), kv("keep.a", "4")],
                ..Default::default()
            }];
            sp
        };
        let names = |sp: &Span| {
            sp.attributes
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(",")
        };
        let only = apply(
            &plan(serde_json::json!({"include_only": ["keep.*", "note"]})),
            base(),
        );
        assert_eq!(names(&only), "keep.a,note");
        assert_eq!(only.events[0].attributes.len(), 1);
        assert_eq!(
            *only.resource,
            vec![("service.name".to_string(), s("svc"))],
            "include_only filters the resource, keeping service.* and router.*"
        );
        let del = apply(
            &plan(serde_json::json!({"delete": ["drop.*"], "user_identity": "drop"})),
            base(),
        );
        assert_eq!(names(&del), "keep.a,old,note");
        assert_eq!(
            del.resource.len(),
            1,
            "user.name goes from the resource too"
        );
        let edit = apply(
            &plan(
                serde_json::json!({"rename": {"old": "new"}, "set": {"env": "prod", "n": 3, "keep.a": "z"}}),
            ),
            base(),
        );
        assert!(
            edit.attributes
                .iter()
                .any(|(k, v)| k == "new" && *v == s("x"))
        );
        assert!(
            edit.attributes.contains(&("env".into(), s("prod")))
                && edit.attributes.contains(&("n".into(), Value::Int(3)))
        );
        assert!(
            edit.attributes.contains(&("keep.a".into(), s("z")))
                && !edit.attributes.contains(&("keep.a".into(), s("1")))
        );
        let custom = apply(
            &plan(serde_json::json!({"redact": {
            "patterns": [{"name": "ticket", "pattern": "TCK-\\d+"}], "allow": ["TCK-99"], "with": "hash", "key": "k"}})),
            base(),
        );
        let Value::Str(note) = &custom.attributes[5].1 else {
            unreachable!()
        };
        assert!(
            note.starts_with("[TICKET:") && note.ends_with("] TCK-99 ok"),
            "{note}"
        );
    }

    /// Why: content drop covers every convention's prompts, completions, tool content and error
    /// text (the privacy mode promise), on spans, their events and log records, and keeps what
    /// is not content (model, tokens, mime types, tool names, error types). The names are
    /// copied here by hand, not read from `CONTENT`, so a key taken out of the list fails.
    #[test]
    fn content_drop_covers_every_convention() {
        let anywhere = [
            // GenAI semconv, and its older shapes
            "gen_ai.input.messages",
            "gen_ai.output.messages",
            "gen_ai.system_instructions",
            "gen_ai.tool.definitions",
            "gen_ai.tool.description",
            "gen_ai.tool.call.arguments",
            "gen_ai.tool.call.result",
            "gen_ai.prompt.0.content",
            "gen_ai.completion.1.role",
            "gen_ai.retrieval.query.text",
            "gen_ai.retrieval.documents",
            "gen_ai.evaluation.explanation",
            "error.message",
            "error_message",
            "exception.message",
            "exception.stacktrace",
            // OpenInference
            "input.value",
            "output.value",
            "llm.input_messages.0.message.content",
            "llm.output_messages.0.message.content",
            "llm.prompts.0.prompt.text",
            "llm.invocation_parameters",
            "llm.function_call",
            "llm.tools.0.tool.json_schema",
            "llm.prompt_template.template",
            "llm.prompt_template.variables",
            "tool.description",
            "tool.parameters",
            "retrieval.documents.0.document.content",
            "reranker.query",
            "reranker.input_documents.0.document.content",
            "reranker.output_documents.0.document.content",
            "embedding.embeddings.0.embedding.text",
            // OpenLLMetry
            "llm.request.functions.0.parameters",
            "traceloop.entity.input",
            "traceloop.entity.output",
            "traceloop.prompt.template",
            "traceloop.prompt.template_variables.city",
            "mcp.request.argument",
            "mcp.response.value",
            "db.query.result.document",
            "crewai.crew.result",
            "crewai.crew.tasks",
            "crewai.crew.agents",
            "crewai.crew.tasks_output",
            "crewai.agent.result",
            "crewai.agent.goal",
            "crewai.agent.backstory",
            "crewai.task.result",
            "crewai.task.description",
            "crewai.task.expected_output",
            // Vercel AI SDK
            "ai.prompt",
            "ai.prompt.messages",
            "ai.response.text",
            "ai.response.object",
            "ai.response.toolCalls",
            "ai.response.reasoning",
            "ai.toolCall.args",
            "ai.toolCall.result",
            "ai.value",
            "ai.values",
            // Langfuse
            "langfuse.observation.input",
            "langfuse.observation.output",
            "langfuse.observation.status_message",
            "langfuse.trace.input",
            "langfuse.trace.output",
            // Pydantic AI, Logfire
            "all_messages_events",
            "events",
            "model_request_parameters",
            "pydantic_ai.all_messages",
            "final_result",
            "tool_arguments",
            "tool_response",
            "request_data",
            "response_data",
            // Strands
            "tool.result",
            // Claude Code
            "user_prompt",
            "new_context",
            "system_reminders",
            "system_prompt_preview",
            "user_system_prompt",
            "response.model_output",
            "tool_input",
            "full_command",
            "bash_command",
        ];
        // content only as an event's or a log record's (Claude Code, Gemini CLI)
        let records = [
            "content",
            "message",
            "body",
            "gen_ai.event.content",
            "prompt",
            "prompt_text",
            "response",
            "tool_parameters",
            "error",
            "output",
            "diff",
            "function_args",
            "request_text",
            "response_text",
            "reasoning",
            "reason",
        ];
        let keep = [
            "gen_ai.request.model",
            "gen_ai.usage.input_tokens",
            "input.mime_type",
            "llm.model_name",
            "llm.prompt_template.version",
            "ai.response.model",
            "ai.usage.promptTokens",
            "gen_ai.promptly",
            "ai.toolCall.name",
            "gen_ai.tool.name",
            "tool.name",
            "tool_name",
            "function_name",
            "event.name",
            "exception.type",
            "error.type",
        ];
        let kvs = |ks: &[&[&str]]| -> Vec<(String, Value)> {
            ks.concat()
                .iter()
                .map(|k| (k.to_string(), s("secret")))
                .collect()
        };
        let p = plan(serde_json::json!({"redact": {"content": "drop"}}));
        let mut sp = span(kvs(&[&anywhere, &keep]), vec![]);
        sp.status_code = 2;
        sp.status_message = "secret".into();
        sp.events = vec![otlp::Event {
            time_ns: 1,
            name: "exception".into(),
            attributes: kvs(&[&anywhere, &records, &keep]),
        }];
        let out = apply(&p, sp);
        let names = |kv: &[(String, Value)]| kv.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        assert_eq!(names(&out.attributes), keep);
        assert_eq!(names(&out.events[0].attributes), keep);
        assert_eq!((out.status_code, out.status_message.as_str()), (2, ""));
        let lg = Log {
            attributes: kvs(&[&anywhere, &records, &keep]),
            ..Log::default()
        };
        assert_eq!(names(&apply_log(&p, lg).attributes), keep);
    }

    /// Why: an operator checks what content drop removes in `docs/routing.md`, so its row names
    /// every key in full; a key added here and not there fails.
    #[test]
    fn the_routing_docs_name_every_content_key() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/routing.md");
        let docs = std::fs::read_to_string(path).unwrap();
        let row = (docs.lines())
            .find(|l| l.starts_with("| `redact.content: drop`"))
            .unwrap();
        for k in CONTENT.iter().chain(EVENT_CONTENT) {
            assert!(
                row.contains(&format!("`{k}`")),
                "docs/routing.md does not name `{k}`"
            );
        }
    }

    /// Why: cost, tenant and route are added where the span says none, and a stated cost stays.
    #[test]
    fn enrichment_adds_cost_tenant_and_route() {
        let mut p =
            plan(serde_json::json!({"enrich": {"cost": true, "tenant": "acme", "route": true}}));
        p.prices = Some(Arc::new(Prices::with(&BTreeMap::new())));
        p.routes = ["a".to_string(), "b".to_string()].into();
        let attrs = vec![
            ("gen_ai.request.model".to_string(), s("gpt-4o")),
            (
                "gen_ai.usage.input_tokens".to_string(),
                Value::Int(1_000_000),
            ),
        ];
        let out = apply(&p, span(attrs.clone(), vec![]));
        let get = |k: &str| {
            out.attributes
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("gen_ai.usage.cost"), Some(Value::Double(2.5)));
        assert_eq!(
            (get("router.tenant"), get("router.route")),
            (Some(s("acme")), Some(s("a,b")))
        );
        let mut stated = attrs;
        stated.push(("gen_ai.usage.cost".into(), Value::Double(1.0)));
        let out = apply(&p, span(stated, vec![]));
        assert_eq!(
            out.attributes
                .iter()
                .filter(|(k, _)| k == "gen_ai.usage.cost")
                .count(),
            1
        );
        assert!(
            out.attributes
                .contains(&("gen_ai.usage.cost".into(), Value::Double(1.0)))
        );
    }

    /// Why: log records get the destination's redaction and content drop on attributes and body.
    #[test]
    fn log_records_get_the_plans_redaction_and_content_drop() {
        let pl = plan(serde_json::json!({"redact": {
            "patterns": ["email"], "content": "drop", "attributes": ["user.email"], "with": "hash", "key": "k"
        }}));
        let l = Log {
            body: Value::Str("mail me@x.io".into()),
            attributes: vec![
                ("note".into(), s("contact me@x.io")),
                ("gen_ai.input.messages".into(), s("secret prompt")),
                ("user.email".into(), s("me@x.io")),
            ],
            resource: vec![("host.owner".to_string(), s("me@x.io"))].into(),
            ..Log::default()
        };
        let out = apply_log(&pl, l);
        assert_eq!(out.body, Value::Empty, "content drop drops the body");
        let attr = |k: &str| {
            out.attributes
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
        };
        assert!(attr("gen_ai.input.messages").is_none());
        assert!(attr("user.email").is_none());
        let Some(Value::Str(note)) = attr("note") else {
            panic!("note")
        };
        assert!(note.starts_with("contact [EMAIL:"), "{note}");
        assert!(
            out.resource
                .iter()
                .all(|(_, v)| !format!("{v:?}").contains("me@x.io"))
        );
    }

    /// Why: a transform that would fail at a send is refused when the config loads.
    #[test]
    fn transforms_are_refused_at_load_for_what_would_not_hold() {
        let t = |j: serde_json::Value| -> TransformConfig { serde_json::from_value(j).unwrap() };
        assert!(check("t", &t(serde_json::json!({}))).is_ok());
        let hash =
            serde_json::json!({"redact": {"patterns": ["email"], "with": "hash", "key": "k"}});
        assert!(check("t", &t(hash)).is_ok());
        let key = STANDARD.encode([1u8; 32]);
        assert!(
            check(
                "t",
                &t(serde_json::json!({"encrypt": {"fields": ["a"], "key": key}}))
            )
            .is_ok()
        );
        for bad in [
            serde_json::json!({"redact": {"patterns": ["("]}}),
            serde_json::json!({"redact": {"patterns": ["email"], "with": "hash"}}),
            serde_json::json!({"redact": {"allow": ["("]}}),
            serde_json::json!({"redact": {"patterns": [{"name": "a b", "pattern": "x"}]}}),
            serde_json::json!({"encrypt": {"fields": ["a"], "key": "short"}}),
            serde_json::json!({"encrypt": {"fields": [], "key": key}}),
            serde_json::json!({"truncate": {"max_bytes": 0}}),
            serde_json::json!({"set": {"a": [1]}}),
        ] {
            assert!(check("t", &t(bad.clone())).is_err(), "{bad}");
        }
        let unknown =
            serde_json::from_value::<TransformConfig>(serde_json::json!({"redact": {"nope": 1}}));
        assert!(unknown.is_err(), "deny_unknown_fields");
    }

    /// Why: compiled route plans always carry their route names and prices; an identity plan
    /// (metadata only) must be recognized and leave spans and logs unchanged.
    #[test]
    fn an_identity_plan_is_recognized_and_changes_nothing() {
        let s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "call".into(),
            attributes: vec![("k".into(), Value::Str("v".into()))],
            ..Span::default()
        };
        let l = Log {
            body: Value::Str("body".into()),
            attributes: s.attributes.clone(),
            ..Log::default()
        };
        let mut p = Plan::default();
        p.routes.insert("r".into());
        p.prices = Some(std::sync::Arc::new(Prices::builtin().clone()));
        assert!(p.is_identity());
        assert_eq!(apply(&p, s.clone()), s);
        assert_eq!(apply_log(&p, l.clone()), l);
        for t in [
            serde_json::json!({"redact": {"patterns": ["email"]}}),
            serde_json::json!({"redact": {"content": "drop"}}),
            serde_json::json!({"redact": {"attributes": ["a"]}}),
            serde_json::json!({"include_only": ["a"]}),
            serde_json::json!({"truncate": {"max_bytes": 4}}),
            serde_json::json!({"set": {"a": "b"}}),
            serde_json::json!({"rename": {"a": "b"}}),
            serde_json::json!({"user_identity": "drop"}),
            serde_json::json!({"enrich": {"cost": true}}),
            serde_json::json!({"enrich": {"tenant": "acme"}}),
            serde_json::json!({"enrich": {"route": true}}),
            serde_json::json!({"redact": {"patterns": ["email"], "with": "hash", "key": "k"}}),
            serde_json::json!({"encrypt": {"fields": ["a"], "key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}}),
        ] {
            let p = plan(t);
            assert!(!p.is_identity(), "{p:?}");
        }
    }

    /// Why: a span goes to a destination by several routes, each with its transforms; the
    /// destination gets the strictest of them (remove beats mask beats hash, content drops if
    /// any drops), and two transforms that hash with different keys are refused, not resolved
    /// in favour of the first.
    #[test]
    fn plans_merge_to_the_strictest() {
        let hash = plan(
            serde_json::json!({"redact": {"patterns": ["email"], "with": "hash", "key": "k"}}),
        );
        let mask = plan(
            serde_json::json!({"redact": {"patterns": ["email"], "content": "drop", "attributes": ["a"]}}),
        );
        let remove = plan(serde_json::json!({"redact": {"patterns": ["phone"], "with": "remove"}}));
        let mut p = Plan::default();
        p.merge(hash.clone()).unwrap();
        assert_eq!(p.hash_key.as_deref(), Some(&b"k"[..]));
        p.merge(Plan::default()).unwrap();
        assert_eq!(
            p.hash_key.as_deref(),
            Some(&b"k"[..]),
            "a plan with no patterns changes nothing"
        );
        p.merge(hash.clone()).unwrap();
        assert_eq!(p.patterns.len(), 1, "the same pattern once");
        p.merge(mask.clone()).unwrap();
        assert_eq!(
            (p.hash_key.clone(), p.with, p.drop_content),
            (None, With::Mask, true)
        );
        p.merge(remove).unwrap();
        assert_eq!(p.with, With::Remove);
        assert_eq!(p.attributes, ["a".to_string()].into());
        let other = plan(
            serde_json::json!({"redact": {"patterns": ["phone"], "with": "hash", "key": "other"}}),
        );
        assert!(hash.clone().merge(other).is_err());
        let again = plan(
            serde_json::json!({"redact": {"patterns": ["phone"], "with": "hash", "key": "k"}}),
        );
        assert!(hash.clone().merge(again).is_ok());
        let (a, b) = (
            plan(serde_json::json!({"include_only": ["a", "b"], "truncate": {"max_bytes": 9}})),
            plan(serde_json::json!({"include_only": ["b", "c"], "truncate": {"max_bytes": 4}})),
        );
        let mut m = a;
        m.merge(b).unwrap();
        assert_eq!(
            (m.include_only, m.truncate),
            (Some(["b".to_string()].into()), Some(4))
        );
        let k = |b: u8| {
            plan(serde_json::json!({"encrypt": {"fields": ["a"], "key": STANDARD.encode([b; 32])}}))
        };
        assert!(k(1).merge(k(2)).is_err());
    }
}
