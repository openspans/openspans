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
use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use otlp::{Log, Span, Value};
use regex::Regex;
use serde::Deserialize;
use std::borrow::Cow;
use std::cell::RefCell;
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
    /// `drop`: only known metadata (`METADATA`) and numbers not named as content (`CONTENT`, `SAID`) stay.
    #[serde(default)]
    pub content: Content,
    /// With `content: drop`, attributes (names or globs) that stay too; `name`: names, whole.
    #[serde(default)]
    pub keep: Vec<String>,
    /// Attributes that go (names or globs), from the span, its events, its links and its resource.
    #[serde(default)]
    pub attributes: Vec<String>,
    /// What is hidden in every string the span holds: a built-in (`email`, `phone`,
    /// `credit_card`, `ssn`, `iban`, `ip`, `api_key`, `jwt`, `private_key`, `secret`,
    /// `url_password`, `home_path`), a regular expression, or `{name, pattern}`.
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

/// Attributes whose text names or classifies a call: a model, an id, a finish reason, a host. One
/// ending in `.` is every name under it. A field that could hold what a user, a model or a tool
/// said (a URL, a path, an error's message, free tags and metadata), or a bare word that an
/// application could use for that (`outcome`, `decision`, `source`), does not belong here.
const METADATA: &[&str] = &[
    // OpenTelemetry, and what the router itself adds
    "router.",
    "service.",
    "telemetry.",
    "deployment.",
    "host.",
    "os.",
    "cloud.",
    "k8s.",
    "container.id",
    "container.name",
    "otel.scope.name",
    "otel.scope.version",
    "error.type",
    "exception.type",
    "session.id",
    "user.id",
    "enduser.id",
    "server.address",
    "network.protocol.name",
    "network.protocol.version",
    "net.peer.name",
    "http.request.method",
    "http.method",
    "http.route",
    "http.host",
    "http.request.body.size",
    "http.response.body.size",
    "url.domain",
    "db.system.name",
    "db.system",
    "db.namespace",
    "db.name",
    "db.operation.name",
    "db.operation",
    "db.collection.name",
    "rpc.system.name",
    "rpc.system",
    "rpc.service",
    "rpc.method",
    "mcp.method.name",
    "mcp.protocol.version",
    "mcp.session.id",
    // GenAI semconv
    "gen_ai.operation.name",
    "gen_ai.provider.name",
    "gen_ai.system",
    "gen_ai.request.model",
    "gen_ai.request.reasoning.level",
    "gen_ai.response.model",
    "gen_ai.response.id",
    "gen_ai.response.finish_reasons",
    "gen_ai.output.type",
    "gen_ai.conversation.id",
    "gen_ai.data_source.id",
    "gen_ai.workflow.name",
    "gen_ai.agent.id",
    "gen_ai.agent.name",
    "gen_ai.agent.version",
    "gen_ai.tool.name",
    "gen_ai.tool.type",
    "gen_ai.tool.call.id",
    "finish_reason",
    "openai.request.service_tier",
    "openai.response.service_tier",
    // OpenInference
    "openinference.span.kind",
    "llm.provider",
    "llm.system",
    "llm.model_name",
    "llm.prompt_template.version",
    "llm.request.model_name",
    "llm.response.model_name",
    "llm.finish_reason",
    "llm.token_count.",
    "llm.cost.",
    "embedding.model_name",
    "reranker.model_name",
    "input.mime_type",
    "output.mime_type",
    "agent.name",
    "tool.name",
    "tool.id",
    "graph.node.id",
    "graph.node.name",
    "graph.node.parent_id",
    "prompt.id",
    // OpenLLMetry
    "llm.request.type",
    "llm.request.model",
    "llm.response.model",
    "llm.response.finish_reason",
    "llm.response.stop_reason",
    "gen_ai.response.finish_reason",
    "gen_ai.response.stop_reason",
    "traceloop.span.kind",
    "traceloop.workflow.name",
    "traceloop.entity.name",
    "traceloop.entity.path",
    // Langfuse
    "langfuse.environment",
    "langfuse.release",
    "langfuse.version",
    "langfuse.session.id",
    "langfuse.user.id",
    "langfuse.trace.name",
    "langfuse.observation.type",
    "langfuse.observation.level",
    "langfuse.observation.model.name",
    "langfuse.observation.usage_details",
    "langfuse.observation.cost_details",
    "langfuse.observation.completion_start_time",
    // LangSmith and Weave
    "langsmith.span.kind",
    "langsmith.span.id",
    "langsmith.span.parent_id",
    "langsmith.span.dotted_order",
    "langsmith.trace.id",
    "langsmith.trace.session_id",
    "langsmith.trace.session_name",
    "wandb.thread_id",
    // Vercel AI SDK
    "operation.name",
    "ai.operationId",
    "ai.model.id",
    "ai.model.provider",
    "ai.response.id",
    "ai.response.model",
    "ai.response.finishReason",
    "ai.response.timestamp",
    "ai.toolCall.id",
    "ai.toolCall.name",
    "ai.telemetry.functionId",
    "ai.telemetry.metadata.sessionId",
    "ai.telemetry.metadata.userId",
    // Pydantic AI and Logfire
    "agent_name",
    "model_name",
    "gen_ai.agent.call.id",
    "logfire.span_type",
    "logfire.pending_parent_id",
    // Pi
    "provider",
    "model",
    "stop",
    "tool.call_id",
    // Claude Code
    "span.type",
    "event.name",
    "event.timestamp",
    "anthropic.provider",
    "canonical_model",
    "stop_reason",
    "effort",
    "speed",
    // (on a tool's result Claude Code sends the flag and the number as text)
    "success",
    "duration_ms",
    "tool_name",
    "function_name",
    "tool_use_id",
    "agent_id",
    "parent_agent_id",
    "query_source",
    "skill.name",
    "plugin.name",
    "mcp_server.name",
    "mcp_tool.name",
    "request_id",
    "client_request_id",
    "message.uuid",
    "organization.id",
    "user.account_id",
    "user.account_uuid",
    "error_type",
    "error_class",
    "app.version",
    // LiteLLM and Kong (json_logs)
    "litellm.call_type",
    "litellm.model_group",
    "litellm.team",
    "kong.service",
    "kong.route",
];

/// The metadata that is a name some SDKs write a task into: kept as far as a span's own name is.
const NAMES: [&str; 4] = [
    "langfuse.trace.name",
    "traceloop.workflow.name",
    "traceloop.entity.name",
    "traceloop.entity.path",
];

/// The attributes that hold a call's content, across the conventions (GenAI semconv's
/// opt-in ones and their older shapes, OpenInference, OpenLLMetry, Langfuse, the Vercel AI
/// SDK, Pydantic AI, Logfire, Strands, Claude Code): messages, instructions, tools'
/// definitions, arguments and results, retrieved documents, and the error text that can quote
/// them. Matched by name or as a prefix followed by `.`. Under these not even a number or a flag
/// stays (text needs no list: only `METADATA` does), nor anything on a resource.
const CONTENT: &[&str] = &[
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

/// Words that say the same as the last part of any name: what an event's or a log record's text is
/// called, and a tool's result in an SDK nobody has listed.
const SAID: &[&str] = &[
    "content",
    "message",
    "body",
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
    "input",
    "completion",
    "arguments",
    "args",
    "parameters",
    "result",
];

fn is_content(k: &str) -> bool {
    CONTENT
        .iter()
        .any(|c| k == *c || k.strip_prefix(c).is_some_and(|r| r.starts_with('.')))
}

fn is_metadata(k: &str) -> bool {
    (METADATA.iter()).any(|m| k == *m || (m.ends_with('.') && k.starts_with(m)))
}

/// `name` with content dropped: its first word (`chat`, `ai.toolCall`), and the rest only where an
/// attribute that stays says the same (`chat gpt-4o`). Some SDKs write a task or a log message there.
fn known_name(name: &mut String, attributes: &[(String, Value)]) {
    let says =
        |k: &str, v: &Value, t: &str| matches!(v, Value::Str(s) if s == t) && !NAMES.contains(&k);
    let known = |t: &str| t.is_empty() || attributes.iter().any(|(k, v)| says(k, v, t));
    let (first, rest) = name.split_once(' ').unwrap_or((name, ""));
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-:/[]{}".contains(c);
    let word = first.chars().all(plain);
    if !known(name) && !(word && known(rest)) {
        *name = if word {
            format!("{first} {MASK}")
        } else {
            MASK.into()
        };
    }
}

/// As `known_name`, for the attributes that are `NAMES`, but those in `keep`.
fn known_names(attributes: &mut [(String, Value)], keep: &BTreeSet<String>) {
    for i in 0..attributes.len() {
        let (k, v) = &mut attributes[i];
        if let Value::Str(name) = v
            && NAMES.contains(&k.as_str())
            && !globbed(keep, k)
        {
            let mut name = std::mem::take(name);
            known_name(&mut name, attributes);
            attributes[i].1 = Value::Str(name);
        }
    }
}

/// Resource attributes (by prefix) that repeat a command line, which can hold a prompt.
const COMMAND_LINE: [&str; 3] = ["process.command", "process.title", "container.command"];

/// A destination's whole transform of a span: what every transform that applies asks, the
/// strictest of each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// Content goes, with the attributes (names or globs) that stay all the same.
    pub drop_content: Option<BTreeSet<String>>,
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
        let mut patterns = (r.patterns.iter())
            .map(|p| {
                let mut p = Pattern::from_spec(p).context("redact.patterns")?;
                p.allow = allow.clone();
                Ok(p)
            })
            .collect::<Result<Vec<_>>>()?;
        patterns.sort_by_key(Pattern::order);
        if r.with == With::Hash && !patterns.is_empty() && r.key.is_none() {
            bail!("redact: `with: hash` needs `key`");
        }
        ensure!(
            r.keep.is_empty() || r.content == Content::Drop,
            "redact.keep: only with `content: drop` (`include_only` keeps nothing else)"
        );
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
            drop_content: (r.content == Content::Drop).then(|| r.keep.iter().cloned().collect()),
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
        self.drop_content.is_none()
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
        self.patterns.sort_by_key(Pattern::order);
        if let (Some(a), Some(b)) = (&self.enc_key, &other.enc_key) {
            ensure!(a == b, "two transforms encrypt with different keys");
        }
        self.enc_key = self.enc_key.or(other.enc_key);
        self.drop_content = narrower(self.drop_content.take(), other.drop_content);
        self.attributes.extend(other.attributes);
        self.include_only = narrower(self.include_only.take(), other.include_only);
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

    /// Whether `k` is deleted wherever it is, by name or as the user's identity.
    fn deletes(&self, k: &str) -> bool {
        globbed(&self.attributes, k)
            || (self.user_identity && (k.starts_with("user.") || k.starts_with("enduser.")))
    }

    /// Whether an attribute of a span, event, link, scope or log stays.
    fn keeps(&self, k: &str, v: &Value) -> bool {
        !self.deletes(k)
            && self.include_only.as_ref().is_none_or(|i| globbed(i, k))
            && self.drop_content.as_ref().is_none_or(|keep| {
                let number = matches!(v, Value::Int(_) | Value::Double(_) | Value::Bool(_));
                let said = k.rsplit('.').next().is_some_and(|w| SAID.contains(&w));
                (number && !said && !is_content(k)) || is_metadata(k) || globbed(keep, k)
            })
    }

    /// What stays of a resource. Whoever deploys the source sets it, not the call.
    fn resource(&self, resource: &[(String, Value)], hider: &Hider) -> Vec<(String, Value)> {
        let keeps = |k: &str| {
            !self.deletes(k)
                && self.include_only.as_ref().is_none_or(|i| {
                    k.starts_with("service.") || k.starts_with("router.") || globbed(i, k)
                })
                && self.drop_content.as_ref().is_none_or(|keep| {
                    !(is_content(k) || COMMAND_LINE.iter().any(|c| k.starts_with(c)))
                        || globbed(keep, k)
                })
        };
        (resource.iter().cloned())
            .filter_map(|(mut k, mut v)| {
                (keeps(&k) || hider.gone(&mut k, &mut v)).then_some((k, v))
            })
            .collect()
    }
}

/// Two allowlists as one: what both allow, or the only one there is.
fn narrower(a: Option<BTreeSet<String>>, b: Option<BTreeSet<String>>) -> Option<BTreeSet<String>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.intersection(&b).cloned().collect()),
        (a, b) => a.or(b),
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

/// The most secrets of one span or log record that are looked for in the rest of it.
/// ponytail: past this many, each is still hidden where its name is; raise it if a real record
/// holds more.
const MAX_REPEATS: usize = 1000;

/// Hides what a plan's patterns find in one span or log record, by what a value looks like and by
/// the name it is under. Where a pattern knows a secret by its name there are two passes: the first
/// finds those, the second hides them wherever else they are, whole, before the other patterns can
/// take a piece of one.
struct Hider<'a> {
    plan: &'a Plan,
    /// How many of the patterns the first pass runs (`Pattern::order` puts them first).
    first: usize,
    second: bool,
    /// Names the operator or the resource gave (a service, a tenant), which are no secrets.
    names: Vec<&'a str>,
    /// Each secret found, and what is put in its place.
    found: RefCell<BTreeMap<String, String>>,
    again: Option<(AhoCorasick, Vec<String>)>,
}

impl<'a> Hider<'a> {
    fn of(plan: &'a Plan, resource: &'a [(String, Value)]) -> Self {
        let first = plan.patterns.iter().take_while(|p| p.order() < 2).count();
        let first = if plan.patterns.iter().any(Pattern::finds_secrets) {
            first
        } else {
            0
        };
        const SERVICE: [&str; 4] = [
            "service.name",
            "service.namespace",
            "service.version",
            "service.instance.id",
        ];
        let service = (resource.iter()).filter(|(k, _)| SERVICE.contains(&k.as_str()));
        let given = (service.map(|(_, v)| v)).chain(plan.set.values());
        let given = given.filter_map(|v| match v {
            Value::Str(s) => Some(s.as_str()),
            _ => None,
        });
        Hider {
            plan,
            first,
            second: first == 0,
            names: (given.chain(plan.tenant.as_deref()))
                .chain(plan.routes.iter().map(String::as_str))
                .collect(),
            found: RefCell::default(),
            again: None,
        }
    }

    fn note(&self, secret: &str, hidden: &str) {
        let mut found = self.found.borrow_mut();
        if found.len() < MAX_REPEATS && !found.contains_key(secret) && !self.names.contains(&secret)
        {
            found.insert(secret.into(), hidden.into());
        }
    }

    /// Whether the second pass is due: after a first, if it has anything left to do.
    fn again(&mut self) -> bool {
        if self.second {
            return false;
        }
        self.second = true;
        let (secrets, hidden): (Vec<_>, Vec<_>) = self.found.take().into_iter().unzip();
        // (the longest first, where one starts another)
        self.again = (!secrets.is_empty()).then(|| {
            let all = AhoCorasick::builder()
                .match_kind(MatchKind::LeftmostLongest)
                .build(secrets)
                .expect("bounded: MAX_REPEATS short strings");
            (all, hidden)
        });
        self.again.is_some() || self.first < self.plan.patterns.len()
    }

    fn text(&self, t: &mut String) {
        let (mut patterns, mut done) = (&self.plan.patterns[..], self.first);
        if !self.second {
            (patterns, done) = (&patterns[..self.first], 0);
        } else if let Some((all, hidden)) = &self.again
            && all.is_match(t.as_str())
        {
            let mut new = String::new();
            all.replace_all_with(t, &mut new, |m, found, new| {
                // (in JSON of any depth, the backslashes before a match belong to its first letter:
                // to the `\\` it starts with, or to a line break that ends in its `n`)
                if t[..m.start()].ends_with('\\') {
                    if found.starts_with('\\') {
                        new.truncate(new.trim_end_matches('\\').len());
                    } else if found.starts_with(['n', 'r', 't', 'b', 'f']) {
                        new.push_str(&found[..1]);
                    }
                }
                new.push_str(&hidden[m.pattern()]);
                true
            });
            *t = new;
            // (what was beside a secret may only now stand alone)
            done = 0;
        }
        redact(
            patterns,
            done,
            t,
            self.plan.with,
            self.plan.hash_key.as_deref(),
            &mut |secret, hidden| self.note(secret, hidden),
        );
    }

    /// Looks for secrets in an attribute that is on its way out: they may be repeated in what stays.
    /// (Not in what `content: drop` takes, which is most of a record and has little left to repeat
    /// it.) Always false: it does not stay.
    fn gone(&self, k: &mut String, v: &mut Value) -> bool {
        if self.first > 0 && self.plan.drop_content.is_none() {
            self.entry(k, v, None);
        }
        false
    }

    /// The pattern that says a value under the name `k` is a secret.
    fn names(&self, k: &str) -> Option<&Pattern> {
        self.plan.patterns.iter().find(|p| p.names(k))
    }

    /// Renames `k` as the plan asks. Its old name may be all that says `v` is a secret, so `v` is
    /// hidden first.
    fn rename(&self, k: &mut String, v: &mut Value) {
        if let Some(to) = self.plan.rename.get(k.as_str()) {
            if let Some(p) = self.names(k) {
                self.value(v, Some(p));
            }
            *k = to.clone();
        }
    }

    /// An attribute, or a map's entry: its name is text too, and may say its value is a secret.
    fn entry(&self, k: &mut String, v: &mut Value, named: Option<&Pattern>) {
        let named = named.or_else(|| self.names(k));
        self.text(k);
        self.value(v, named);
    }

    /// As `walk`, with map keys, and bytes read as text (lossy): they become text if anything in
    /// them is hidden. `named` is the pattern that names what `v` is under.
    fn value(&self, v: &mut Value, named: Option<&Pattern>) {
        let hide = |s: &mut String| {
            if let Some(p) = named
                && let Cow::Owned(new) = p.hide_all(
                    s,
                    self.plan.with,
                    self.plan.hash_key.as_deref(),
                    &mut |secret, hidden| self.note(secret, hidden),
                )
            {
                *s = new;
            }
            self.text(s);
        };
        match v {
            Value::Str(s) => hide(s),
            Value::Bytes(b) => {
                let mut t = String::from_utf8_lossy(b).into_owned();
                let before = t.clone();
                hide(&mut t);
                if t != before {
                    *v = Value::Str(t);
                }
            }
            // (`["--password", "..."]`)
            Value::Array(a) => {
                let mut flag = None;
                for v in a {
                    let next = match &*v {
                        Value::Str(s) => self.plan.patterns.iter().find(|p| p.flags(s)),
                        _ => None,
                    };
                    self.value(v, named.or(flag));
                    flag = next;
                }
            }
            Value::Map(m) => {
                // (`{name: DB_PASSWORD, value: ...}`)
                let setting = m.iter().find_map(|(k, v)| match v {
                    Value::Str(n) if ["name", "key"].iter().any(|w| k.eq_ignore_ascii_case(w)) => {
                        self.names(n)
                    }
                    _ => None,
                });
                for (k, v) in m {
                    let setting = setting.filter(|_| k.eq_ignore_ascii_case("value"));
                    self.entry(k, v, named.or(setting));
                }
            }
            // (a password of digits; a flag or a count is not one)
            Value::Int(n) if named.is_some() && n.unsigned_abs() > 999 => {
                let mut t = n.to_string();
                hide(&mut t);
                if t != n.to_string() {
                    *v = Value::Str(t);
                }
            }
            _ => {}
        }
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
    let given = span.resource.clone();
    let mut hider = Hider::of(plan, &given);
    let keep = |(k, v): &mut (String, Value)| plan.keeps(k, v) || hider.gone(k, v);
    span.attributes.retain_mut(keep);
    span.scope.attributes.retain_mut(keep);
    for e in &mut span.events {
        e.attributes.retain_mut(keep);
    }
    for l in &mut span.links {
        l.attributes.retain_mut(keep);
    }
    if let Some(keep) = &plan.drop_content {
        span.status_message.clear();
        known_names(&mut span.attributes, keep);
        if !globbed(keep, "name") {
            known_name(&mut span.name, &span.attributes);
            for e in &mut span.events {
                known_name(&mut e.name, &span.attributes);
            }
        }
    }
    let mut resource = plan.resource(&span.resource, &hider);
    let kvs = span
        .attributes
        .iter_mut()
        .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()))
        .chain(span.links.iter_mut().flat_map(|l| l.attributes.iter_mut()))
        .chain(span.scope.attributes.iter_mut());
    kvs.for_each(|(k, v)| hider.rename(k, v));
    for (k, v) in &plan.set {
        span.attributes
            .retain_mut(|(n, v)| n != k || hider.gone(n, v));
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
    let mut pass = !plan.patterns.is_empty();
    while pass {
        let hide = |t: &mut String| hider.text(t);
        let kvs = (span.attributes.iter_mut().chain(resource.iter_mut()))
            .chain(span.scope.attributes.iter_mut())
            .chain(span.events.iter_mut().flat_map(|e| e.attributes.iter_mut()))
            .chain(span.links.iter_mut().flat_map(|l| l.attributes.iter_mut()));
        kvs.for_each(|(k, v)| hider.entry(k, v, None));
        hide(&mut span.name);
        hide(&mut span.status_message);
        hide(&mut span.trace_state);
        hide(&mut span.scope.name);
        hide(&mut span.scope.version);
        for e in &mut span.events {
            hide(&mut e.name);
        }
        pass = hider.again();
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
    let given = log.resource.clone();
    let mut hider = Hider::of(plan, &given);
    let keep = |(k, v): &mut (String, Value)| plan.keeps(k, v) || hider.gone(k, v);
    log.attributes.retain_mut(keep);
    log.scope.attributes.retain_mut(keep);
    if let Some(keep) = &plan.drop_content {
        log.body = Value::Empty;
        known_names(&mut log.attributes, keep);
        if !globbed(keep, "name") {
            known_name(&mut log.event_name, &log.attributes);
        }
    }
    let mut resource = plan.resource(&log.resource, &hider);
    (log.attributes.iter_mut())
        .chain(log.scope.attributes.iter_mut())
        .for_each(|(k, v)| hider.rename(k, v));
    for (k, v) in &plan.set {
        log.attributes
            .retain_mut(|(n, v)| n != k || hider.gone(n, v));
        log.attributes.push((k.clone(), v.clone()));
    }
    if let Some(t) = &plan.tenant
        && !log.attributes.iter().any(|(n, _)| n == "router.tenant")
    {
        log.attributes
            .push(("router.tenant".into(), Value::Str(t.clone())));
    }
    let mut pass = !plan.patterns.is_empty();
    while pass {
        let hide = |t: &mut String| hider.text(t);
        hide(&mut log.scope.name);
        hide(&mut log.scope.version);
        let kvs = (log.attributes.iter_mut().chain(resource.iter_mut()))
            .chain(log.scope.attributes.iter_mut());
        for (k, v) in kvs {
            hider.entry(k, v, None);
        }
        hider.value(&mut log.body, None);
        hide(&mut log.event_name);
        hide(&mut log.severity_text);
        pass = hider.again();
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
            "[a-z ]{0,4}password[:=] ?[a-z0-9@.]{1,9}[a-z ]{0,8}",
            r#"\{"(api_key|note)":"[a-z0-9 ]{1,9}"\}"#,
            "(pg|https)://[a-z]{0,3}:[a-z:@]{1,6}@db/x",
            "(/home/|/Users/)[a-z.]{1,6}(/| )[a-z]{0,4}",
            "-----BEGIN PRIVATE KEY-----\n[A-Za-z0-9+/]{24}(\n-----END PRIVATE KEY-----)?",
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

    use crate::pii::BUILTINS as ALL;

    /// Why: `secret` hides the whole value of an attribute by its name. A name known to be
    /// metadata must not read as one, or a model or a token count reaches nobody.
    #[test]
    fn no_known_metadata_is_named_like_a_secret() {
        let secret = Pattern::from_spec(&PatternSpec::Plain("secret".into())).unwrap();
        let named: Vec<_> = METADATA.iter().filter(|k| secret.names(k)).collect();
        assert!(named.is_empty(), "{named:?}");
    }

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
                attributes: vec![kv("message", &texts[1]), ("index".into(), Value::Int(0))] }];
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
            prop_assert_eq!(keys(&out.attributes).contains(&"note".into()), !drop_content);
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

        /// Why: `content: drop` is total: text under a name nobody has heard of goes, whatever
        /// its type and wherever on a span or a log it is, a number or a flag stays, and
        /// dropping again changes nothing. `keep` is the only way through.
        #[test]
        fn an_unknown_text_never_survives_a_content_drop(
            name in "[a-z]{1,8}([._][a-z]{1,8}){0,3}",
            said in "[A-Z]{12}",
            shape in 0..4usize,
            n in any::<i64>(),
        ) {
            prop_assume!(!is_metadata(&name));
            let v = match shape {
                0 => s(&said),
                1 => Value::Bytes(said.clone().into_bytes()),
                2 => Value::Array(vec![Value::Int(1), s(&said)]),
                _ => Value::Map(vec![(said.clone(), s(&said))]),
            };
            let kept: Vec<(String, Value)> = vec![
                ("n".into(), Value::Int(n)),
                ("d".into(), Value::Double(0.5)),
                ("b".into(), Value::Bool(true)),
                ("gen_ai.request.model".into(), s("gpt-4o")),
            ];
            let with = |kv: &[(String, Value)]| [vec![(name.clone(), v.clone())], kv.to_vec()].concat();
            let all = |attributes: Vec<(String, Value)>, status: &str, body: Value| {
                let scope = otlp::Scope { attributes: attributes.clone(), ..Default::default() };
                let mut sp = span(attributes.clone(), vec![]);
                sp.status_message = status.into();
                sp.scope = scope.clone();
                sp.events = vec![otlp::Event { attributes: attributes.clone(), ..Default::default() }];
                sp.links = vec![otlp::Link { attributes: attributes.clone(), ..Default::default() }];
                (sp, Log { attributes, body, scope, ..Log::default() })
            };
            let (sp, lg) = all(with(&kept), &said, v.clone());
            let drop = plan(serde_json::json!({"redact": {"content": "drop"}}));
            let out = (apply(&drop, sp.clone()), apply_log(&drop, lg.clone()));
            prop_assert_eq!(&out, &all(kept.clone(), "", Value::Empty));
            prop_assert_eq!(&(apply(&drop, out.0.clone()), apply_log(&drop, out.1.clone())), &out);
            let keep = plan(serde_json::json!({"redact": {"content": "drop", "keep": [name]}}));
            prop_assert_eq!((apply(&keep, sp), apply_log(&keep, lg)), all(with(&kept), "", Value::Empty));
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

    /// Why: content drop covers what the captured fixtures do not hold (tools, retrieval, errors,
    /// free metadata) in every convention, and keeps what says which call it was.
    #[test]
    fn content_drop_covers_every_convention() {
        // (each known field of content, from the SDKs' sources and docs)
        let content = [
            "gen_ai.prompt.0.content",
            "gen_ai.completion.1.role",
            "gen_ai.tool.call.arguments",
            "gen_ai.tool.call.result",
            "gen_ai.retrieval.documents",
            "llm.prompts.0.prompt.text",
            "llm.tools.0.tool.json_schema",
            "tool.parameters",
            "ai.toolCall.args",
            "ai.toolCall.result",
            "langfuse.trace.input",
            "langfuse.observation.status_message",
            "traceloop.entity.input",
            "tool_arguments",
            "tool_response",
            "error",
            "exception.message",
            "exception.stacktrace",
            "gen_ai.input.messages",
            "gen_ai.output.messages",
            "gen_ai.system_instructions",
            "gen_ai.tool.definitions",
            "gen_ai.tool.description",
            "gen_ai.retrieval.query.text",
            "gen_ai.evaluation.explanation",
            "error.message",
            "error_message",
            "input.value",
            "output.value",
            "llm.input_messages.0.message.content",
            "llm.output_messages.0.message.content",
            "llm.invocation_parameters",
            "llm.function_call",
            "llm.prompt_template.template",
            "llm.prompt_template.variables",
            "tool.description",
            "retrieval.documents.0.document.content",
            "reranker.query",
            "reranker.input_documents.0.document.content",
            "reranker.output_documents.0.document.content",
            "embedding.embeddings.0.embedding.text",
            "llm.request.functions.0.parameters",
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
            "ai.prompt",
            "ai.prompt.messages",
            "ai.response.text",
            "ai.response.object",
            "ai.response.toolCalls",
            "ai.response.reasoning",
            "ai.value",
            "ai.values",
            "langfuse.observation.input",
            "langfuse.observation.output",
            "langfuse.trace.output",
            "all_messages_events",
            "events",
            "model_request_parameters",
            "pydantic_ai.all_messages",
            "final_result",
            "request_data",
            "response_data",
            "tool.result",
            "user_prompt",
            "new_context",
            "system_reminders",
            "system_prompt_preview",
            "user_system_prompt",
            "response.model_output",
            "tool_input",
            "full_command",
            "bash_command",
            "content",
            "message",
            "body",
            "gen_ai.event.content",
            "prompt",
            "prompt_text",
            "response",
            "tool_parameters",
            "output",
            "diff",
            "function_args",
            "request_text",
            "response_text",
            "reasoning",
            "reason",
            // (and one nobody has listed)
            "acme.tool.result",
        ];
        let unknown = [
            "gen_ai.request.stop_sequences",
            "tag.tags",
            "metadata",
            "ai.telemetry.metadata.note",
            "langfuse.trace.tags",
            "traceloop.association.properties.note",
            "logfire.msg",
            "file_path",
            "url.full",
            "http.request.header.cookie",
            "db.query.text",
            "process.command_line",
            "gen_ai.system.note",
            "services",
        ];
        let kept = [
            "gen_ai.request.model",
            "gen_ai.tool.call.id",
            "llm.model_name",
            "input.mime_type",
            "ai.response.model",
            "ai.toolCall.name",
            "traceloop.entity.name",
            "exception.type",
            "error.type",
            "service.name",
            // (LangSmith and Weave nest and group by these)
            "langsmith.span.kind",
            "langsmith.span.dotted_order",
            "langsmith.trace.session_id",
            "wandb.thread_id",
            "llm.prompt_template.version",
            "tool.name",
            "tool_name",
            "function_name",
            "event.name",
        ];
        let left = |names: &[&str], v: Value| {
            let named = names.iter().map(|k| (k.to_string(), v.clone())).collect();
            let drop = plan(serde_json::json!({"redact": {"content": "drop"}}));
            let out = apply(&drop, span(named, vec![])).attributes;
            out.into_iter().map(|(k, _)| k).collect::<Vec<_>>()
        };
        assert_eq!(
            left(&[&content[..], &unknown, &kept].concat(), s("text")),
            kept
        );
        // (a tool may return a bare number or a yes, while counts, costs and times are what a
        // destination without content is for)
        let numbers = [
            "gen_ai.usage.input_tokens",
            "gen_ai.usage.output_tokens",
            "llm.token_count.prompt",
            "llm.token_count.completion",
            "llm.token_count.prompt_details.cache_read",
            "llm.cost.prompt",
            "ai.usage.promptTokens",
            "http.response.body.size",
            "duration_ms",
            "app.retries",
        ];
        for v in [Value::Int(184250), Value::Double(0.5), Value::Bool(true)] {
            assert_eq!(left(&[&content[..], &numbers].concat(), v), numbers);
        }
    }

    /// Why: OpenLLMetry names a CrewAI task's span after its description and Logfire's logging
    /// handler after the message, while `chat gpt-4o` is how a person finds a call in a trace.
    #[test]
    fn content_drop_keeps_of_a_name_what_is_known() {
        let kept = |k: &str, v: &str| (k.to_string(), s(v));
        let attrs = vec![
            kept("gen_ai.request.model", "gpt-4o"),
            kept("gen_ai.agent.name", "Support Agent"),
            kept("http.route", "/orders/{id}"),
            kept("note", "Jane"),
        ];
        let named = |redact: serde_json::Value, name: &str| {
            let p = plan(serde_json::json!({ "redact": redact }));
            let mut sp = span(attrs.clone(), vec![]);
            sp.name = name.into();
            sp.events = vec![otlp::Event {
                name: name.into(),
                ..Default::default()
            }];
            let lg = Log {
                event_name: name.into(),
                attributes: attrs.clone(),
                ..Log::default()
            };
            let out = apply(&p, sp);
            assert_eq!(out.events[0].name, out.name);
            assert_eq!(apply_log(&p, lg).event_name, out.name);
            assert_eq!(apply(&p, out.clone()), out);
            out.name
        };
        let drop = || serde_json::json!({"content": "drop"});
        for name in [
            "",
            "chat",
            "chat gpt-4o",
            "invoke_agent Support Agent",
            "Support Agent",
            "GET /orders/{id}",
            "ai.generateText.doGenerate",
            "claude_code.tool",
            "/orders/[id]",
            "[EMAIL:ab12cd34c6d70877]",
        ] {
            assert_eq!(named(drop(), name), name);
        }
        for (name, left) in [
            ("Write to jane@x.example.task", "Write [REDACTED]"),
            ("chat Jane", "chat [REDACTED]"),
            ("fetch GET https://x.example/?q=Jane", "fetch [REDACTED]"),
            ("jane@x.example", "[REDACTED]"),
            ("https://x.example/?q=Jane", "[REDACTED]"),
            ("Schreib\u{a0}an\u{a0}Jane", "[REDACTED]"),
            ("\u{7d66}\u{5979}\u{5beb}\u{4fe1}", "[REDACTED]"),
        ] {
            assert_eq!(named(drop(), name), left);
        }
        let keep = serde_json::json!({"content": "drop", "keep": ["name"]});
        assert_eq!(named(keep, "Write to Jane"), "Write to Jane");
        assert_eq!(
            named(serde_json::json!({}), "Write to Jane"),
            "Write to Jane"
        );
    }

    /// Why: Langfuse's trace takes the root span's name and OpenLLMetry's entity its task's, so what
    /// is masked in one place must not arrive in, or be let through by, the other.
    #[test]
    fn content_drop_keeps_of_an_attribute_that_is_a_name_what_is_known() {
        let named = |redact: serde_json::Value, name: &str| {
            let names = NAMES.map(|k| (k.to_string(), s(name)));
            let model = ("gen_ai.request.model".to_string(), s("gpt-4o"));
            let mut sp = span([&names[..], &[model]].concat(), vec![]);
            sp.name = name.into();
            let lg = Log {
                attributes: sp.attributes.clone(),
                ..Log::default()
            };
            let p = plan(serde_json::json!({ "redact": redact }));
            let out = apply(&p, sp);
            assert_eq!(apply_log(&p, lg).attributes, out.attributes);
            assert_eq!(apply(&p, out.clone()), out);
            let of = |(_, v): &(String, Value)| normalize::text(v).unwrap();
            let mut all: Vec<_> = out.attributes[..NAMES.len()].iter().map(of).collect();
            all.push(out.name);
            all.dedup();
            all.join(", ")
        };
        let drop = serde_json::json!({"content": "drop"});
        assert_eq!(named(drop.clone(), "Write to Jane"), "Write [REDACTED]");
        for name in ["chat gpt-4o", "joke_creation.task"] {
            assert_eq!(named(drop.clone(), name), name);
        }
        let keep =
            serde_json::json!({"content": "drop", "keep": ["*name", "traceloop.entity.path"]});
        assert_eq!(named(keep, "Write to Jane"), "Write to Jane");
    }

    /// Why: a resource describes a deployment, so it stays, but `claude -p "..."` puts a prompt
    /// in the command line that OpenTelemetry's process detector reports.
    #[test]
    fn content_drop_keeps_the_resource_but_not_a_command_line() {
        let resource = [
            "service.name",
            "team",
            "process.command",
            "process.command_args",
            "process.command_line",
            "process.title",
            "process.runtime.name",
            "container.command_line",
            "gen_ai.prompt",
            "input.value",
        ]
        .map(|k| (k.to_string(), s("text")))
        .to_vec();
        let left = |redact: serde_json::Value| {
            let p = plan(serde_json::json!({ "redact": redact }));
            let lg = Log {
                resource: resource.clone().into(),
                ..Log::default()
            };
            let out = apply(&p, span(vec![], resource.clone())).resource;
            assert_eq!(out, apply_log(&p, lg).resource);
            (out.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()).join(",")
        };
        assert_eq!(
            left(serde_json::json!({"content": "drop"})),
            "service.name,team,process.runtime.name"
        );
        assert_eq!(
            left(serde_json::json!({"content": "drop", "keep": ["process.title"]})),
            "service.name,team,process.title,process.runtime.name"
        );
    }

    /// Why: what a transform adds is the operator's, not the call's, so it is there after a
    /// content drop; the cost is worked out from the span as received; and a new name does not
    /// carry an unknown attribute through, nor `keep` one that `attributes` removes.
    #[test]
    fn a_content_drop_comes_before_what_the_transform_adds() {
        let mut p = plan(serde_json::json!({
            "redact": {"content": "drop", "keep": ["app.*"], "attributes": ["app.secret"]},
            "set": {"env": "prod"},
            "rename": {"note": "gen_ai.request.model", "app.team": "team"},
            "enrich": {"cost": true, "tenant": "acme"},
        }));
        p.prices = Some(Arc::new(Prices::builtin().clone()));
        let text = |k: &str, v: &str| (k.to_string(), s(v));
        let out = apply(
            &p,
            span(
                vec![
                    text("note", "Jane"),
                    text("app.team", "search"),
                    text("app.secret", "Jane"),
                    text("gen_ai.response.model", "gpt-4o"),
                    text("gen_ai.usage.input_tokens", "1000000"),
                ],
                vec![],
            ),
        );
        assert_eq!(
            out.attributes,
            [
                text("team", "search"),
                text("gen_ai.response.model", "gpt-4o"),
                text("env", "prod"),
                ("gen_ai.usage.cost".into(), Value::Double(2.5)),
                text("router.tenant", "acme"),
            ]
        );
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
            "patterns": ["email"], "content": "drop", "keep": ["note", "user.*"], "attributes": ["user.email"], "with": "hash", "key": "k"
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
            serde_json::json!({"redact": {"keep": ["a"]}}),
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
            (p.hash_key.clone(), p.with, p.drop_content.clone()),
            (None, With::Mask, Some([].into()))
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
        let drop =
            |keep: &[&str]| plan(serde_json::json!({"redact": {"content": "drop", "keep": keep}}));
        let mut m = Plan::default();
        m.merge(drop(&["a", "b"])).unwrap();
        m.merge(hash.clone()).unwrap();
        assert_eq!(
            m.drop_content,
            Some(["a".to_string(), "b".to_string()].into()),
            "one that drops nothing asks nothing"
        );
        m.merge(drop(&["b", "c"])).unwrap();
        assert_eq!(m.drop_content, Some(["b".to_string()].into()), "both do");
        let k = |b: u8| {
            plan(serde_json::json!({"encrypt": {"fields": ["a"], "key": STANDARD.encode([b; 32])}}))
        };
        assert!(k(1).merge(k(2)).is_err());
    }
}
