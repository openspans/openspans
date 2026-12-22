//! Which destinations a span goes to, and with what transform: ordered routes, each a condition
//! (`when`), a sampler, a budget, named transforms and destinations. `mode: all` sends a span to
//! the union of every route it matches; `mode: first` to the first only.
//!
//! Conditions read the span (`span.K`, `resource.K`, `name`, `kind`, `status`, `duration_ms`,
//! `tenant`, `environment`), the normalized `genai.*` view (computed once per span, only if a
//! condition or sampler reads it) and untrace's shorthand (`model`, `cost`, `latency_ms`,
//! `error`, `tags.K`). Regexes compile once, when the config loads, each alone.
use anyhow::{Result, bail, ensure};
use otlp::{Span, Value};
use serde::Deserialize;
use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::cost::{Price, Prices};
use crate::normalize::GenAi;
use crate::pii::Allow as Re;
use crate::sample::{Budget, BudgetConfig, SampleConfig, Sampler};
use crate::transform::{Plan, TransformConfig};

type Json = serde_json::Value;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingConfig {
    #[serde(default)]
    pub mode: Mode,
    /// Where spans no route matched go; omitted, they are dropped (and counted).
    #[serde(default)]
    pub default: Option<DefaultRoute>,
    #[serde(default)]
    pub routes: Vec<RouteConfig>,
    /// USD per 1M tokens for models the built-in table misses or gets wrong, by model-name prefix.
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
    /// `span` (each span is judged alone). `trace` (a buffer that routes a whole trace, with tail
    /// sampling) is planned and refused for now.
    #[serde(default)]
    pub trace_scope: TraceScope,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum TraceScope {
    #[default]
    Span,
    Trace,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    All,
    First,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefaultRoute {
    pub to: Vec<String>,
    #[serde(default)]
    pub transforms: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteConfig {
    pub name: String,
    /// Omitted: every span.
    #[serde(default)]
    pub when: Option<Condition>,
    #[serde(default)]
    pub sample: Option<SampleConfig>,
    /// Stops the route for the day once the cost of what it sent passes the budget.
    #[serde(default)]
    pub budget: Option<BudgetConfig>,
    #[serde(default)]
    pub transforms: Vec<String>,
    pub to: Vec<String>,
}

/// A condition on a span.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(try_from = "Json")]
pub enum Condition {
    All(Vec<Condition>),
    Any(Vec<Condition>),
    Not(Box<Condition>),
    Field(Field, Test),
}

/// What a condition reads.
#[derive(Clone, Debug, PartialEq)]
pub enum Field {
    /// `span.K`.
    Span(String),
    /// `resource.K`.
    Resource(String),
    /// `K`: the span's, else the resource's.
    Bare(String),
    Name,
    Kind,
    Status,
    DurationMs,
    Tenant,
    Environment,
    ScopeName,
    /// `model`: the request's or the response's.
    Model,
    Tag(String),
    Genai(G),
}

/// The `genai.*` fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum G {
    Operation,
    Provider,
    RequestModel,
    ResponseModel,
    InputTokens,
    OutputTokens,
    CostUsd,
    ConversationId,
    AgentName,
    ToolName,
    HasContent,
    Error,
    ErrorType,
    ErrorCode,
    Convention,
}

const GENAI_FIELDS: [(&str, G); 15] = [
    ("operation", G::Operation),
    ("provider", G::Provider),
    ("request_model", G::RequestModel),
    ("response_model", G::ResponseModel),
    ("input_tokens", G::InputTokens),
    ("output_tokens", G::OutputTokens),
    ("cost_usd", G::CostUsd),
    ("conversation_id", G::ConversationId),
    ("agent_name", G::AgentName),
    ("tool_name", G::ToolName),
    ("has_content", G::HasContent),
    ("error", G::Error),
    ("error_type", G::ErrorType),
    ("error_code", G::ErrorCode),
    ("convention", G::Convention),
];

#[derive(Clone, Debug, PartialEq)]
pub enum Test {
    Equals(Json),
    In(Vec<Json>),
    Glob(String),
    Regex(Re),
    Exists(bool),
    Gt(f64),
    Gte(f64),
    Lt(f64),
    Lte(f64),
    Contains(Json),
}

fn scalar(v: &Json) -> bool {
    v.is_string() || v.is_number() || v.is_boolean()
}

impl Field {
    fn parse(key: &str) -> Result<Field, String> {
        Ok(match key {
            "name" => Field::Name,
            "kind" => Field::Kind,
            "status" => Field::Status,
            "duration_ms" | "latency_ms" => Field::DurationMs,
            "tenant" => Field::Tenant,
            "environment" => Field::Environment,
            "scope.name" => Field::ScopeName,
            "model" => Field::Model,
            "cost" => Field::Genai(G::CostUsd),
            "error" => Field::Genai(G::Error),
            k => {
                if let Some(g) = k.strip_prefix("genai.") {
                    let known = GENAI_FIELDS.iter().find(|(n, _)| *n == g);
                    let known = known.ok_or_else(|| {
                        let all: Vec<&str> = GENAI_FIELDS.iter().map(|(n, _)| *n).collect();
                        format!("genai.{g}: none of {}", all.join(", "))
                    });
                    return known.map(|(_, f)| Field::Genai(*f));
                }
                if let Some(t) = k.strip_prefix("tags.") {
                    return Ok(Field::Tag(t.into()));
                }
                match (k.strip_prefix("span."), k.strip_prefix("resource.")) {
                    (Some(a), _) => Field::Span(a.into()),
                    (_, Some(a)) => Field::Resource(a.into()),
                    _ => Field::Bare(k.into()),
                }
            }
        })
    }
}

/// What a condition is read against: the span, and its view, made when first asked for.
pub struct Ctx<'a> {
    span: &'a Span,
    prices: &'a Prices,
    /// The authenticated tenant/environment (server-owned); None: read from the span (tests/debug).
    tenant: Option<&'a str>,
    environment: Option<&'a str>,
    view: OnceCell<GenAi>,
}

impl<'a> Ctx<'a> {
    pub fn new(span: &'a Span, prices: &'a Prices) -> Ctx<'a> {
        Ctx {
            span,
            prices,
            tenant: None,
            environment: None,
            view: OnceCell::new(),
        }
    }

    pub fn with_origin(
        span: &'a Span,
        prices: &'a Prices,
        tenant: Option<&'a str>,
        environment: Option<&'a str>,
    ) -> Ctx<'a> {
        Ctx {
            span,
            prices,
            tenant,
            environment,
            view: OnceCell::new(),
        }
    }

    pub fn view(&self) -> &GenAi {
        self.view
            .get_or_init(|| GenAi::of(self.span, Some(self.prices)))
    }

    fn get(&self, f: &Field) -> Option<Cow<'_, Value>> {
        fn find<'x>(kv: &'x [(String, Value)], k: &str) -> Option<Cow<'x, Value>> {
            kv.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| Cow::Borrowed(v))
        }
        // (the span's own, else its resource's)
        let any = |k: &str| find(&self.span.attributes, k).or_else(|| find(&self.span.resource, k));
        let s = |v: &str| Some(Cow::Owned(Value::Str(v.into())));
        match f {
            Field::Span(k) => find(&self.span.attributes, k),
            Field::Resource(k) => find(&self.span.resource, k),
            Field::Bare(k) => any(k),
            Field::Name => s(&self.span.name),
            Field::Kind => s([
                "unspecified",
                "internal",
                "server",
                "client",
                "producer",
                "consumer",
            ]
            .get(self.span.kind as usize)
            .unwrap_or(&"unspecified")),
            Field::Status => s(["unset", "ok", "error"]
                .get(self.span.status_code as usize)
                .unwrap_or(&"unset")),
            Field::DurationMs => Some(Cow::Owned(Value::Double(self.view().duration_ms))),
            Field::Tenant => match self.tenant {
                Some(t) => s(t),
                None => find(&self.span.resource, "router.tenant")
                    .or_else(|| find(&self.span.attributes, "router.tenant")),
            },
            Field::Environment => match self.environment {
                Some(e) => s(e),
                None => ["deployment.environment.name", "deployment.environment"]
                    .iter()
                    .find_map(|k| any(k)),
            },
            Field::ScopeName => {
                if !self.span.scope.name.is_empty() {
                    s(&self.span.scope.name)
                } else {
                    find(&self.span.attributes, "otel.scope.name")
                }
            }
            Field::Model => unreachable!("read as two fields"),
            Field::Tag(k) => self
                .view()
                .tags
                .iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| Cow::Owned(v.clone())),
            Field::Genai(g) => {
                let v = self.view();
                let st = |o: &Option<String>| o.as_ref().map(|x| Cow::Owned(Value::Str(x.clone())));
                let n = |o: Option<f64>| o.map(|x| Cow::Owned(Value::Double(x)));
                match g {
                    G::Operation => st(&v.operation),
                    G::Provider => st(&v.provider),
                    G::RequestModel => st(&v.request_model),
                    G::ResponseModel => st(&v.response_model),
                    G::InputTokens => n(v.input_tokens),
                    G::OutputTokens => n(v.output_tokens),
                    G::CostUsd => n(v.cost_usd),
                    G::ConversationId => st(&v.conversation_id),
                    G::AgentName => st(&v.agent_name),
                    G::ToolName => st(&v.tool_name),
                    G::HasContent => Some(Cow::Owned(Value::Bool(v.has_content))),
                    G::Error => Some(Cow::Owned(Value::Bool(v.error))),
                    G::ErrorType => st(&v.error_type),
                    G::ErrorCode => n(v.error_code),
                    G::Convention => s(v.convention.name()),
                }
            }
        }
    }
}

impl TryFrom<Json> for Condition {
    type Error = String;

    fn try_from(v: Json) -> Result<Condition, String> {
        let Json::Object(m) = v else {
            return Err("a condition is a map: a field, or all, any, not".into());
        };
        let mut all = vec![];
        for (k, v) in m {
            let c = match (k.as_str(), v) {
                ("all" | "any", Json::Array(a)) => {
                    let parts = a
                        .into_iter()
                        .map(Condition::try_from)
                        .collect::<Result<_, _>>()?;
                    if k == "all" {
                        Condition::All(parts)
                    } else {
                        Condition::Any(parts)
                    }
                }
                ("all" | "any", _) => return Err(format!("{k}: a list of conditions")),
                ("not", v) => Condition::Not(Box::new(Condition::try_from(v)?)),
                ("error", Json::Object(o))
                    if o.keys().all(|k| k == "code" || k == "type") && !o.is_empty() =>
                {
                    let parts = o.into_iter().map(|(k, v)| {
                        let g = if k == "code" {
                            G::ErrorCode
                        } else {
                            G::ErrorType
                        };
                        fields(Field::Genai(g), v).map_err(|e| format!("error.{k}: {e}"))
                    });
                    Condition::All(parts.collect::<Result<_, _>>()?)
                }
                (_, v) => {
                    let f = Field::parse(&k)?;
                    fields(f, v).map_err(|e| format!("{k}: {e}"))?
                }
            };
            all.push(c);
        }
        Ok(match all.len() {
            1 => all.remove(0),
            _ => Condition::All(all),
        })
    }
}

/// `v`, a field's tests, as conditions: a value (equals; for `model`, a glob if it has a `*`
/// or `?`), a comparison as text (`"> 0.10"`) for the numeric shorthands, or a map of operators.
fn fields(f: Field, v: Json) -> Result<Condition, String> {
    if let (Json::String(s), Field::Genai(G::CostUsd) | Field::DurationMs) = (&v, &f) {
        let t = compare(s)?;
        return Ok(Condition::Field(f, t));
    }
    if let (Json::String(s), Field::Model) = (&v, &f)
        && s.contains(['*', '?'])
    {
        return Ok(Condition::Field(f, Test::Glob(s.clone())));
    }
    if scalar(&v) {
        return Ok(Condition::Field(f, Test::Equals(v)));
    }
    let Json::Object(m) = v else {
        return Err(
            "a value, or operators (equals, in, glob, regex, exists, gt, gte, lt, lte, contains)"
                .into(),
        );
    };
    if m.is_empty() {
        return Err("at least one operator".into());
    }
    let tests = m
        .into_iter()
        .map(|(k, v)| Test::from_op(&k, v).map(|t| Condition::Field(f.clone(), t)));
    let mut tests: Vec<Condition> = tests.collect::<Result<_, _>>()?;
    Ok(if tests.len() == 1 {
        tests.remove(0)
    } else {
        Condition::All(tests)
    })
}

/// `"> 0.10"`, `">= 5"`, `"< 2"`, `"<= 2"`, `"= 3"`.
fn compare(s: &str) -> Result<Test, String> {
    let s = s.trim();
    let split = s.find(|c: char| !"<>=".contains(c)).unwrap_or(s.len());
    let (op, n) = s.split_at(split);
    let n: f64 = n
        .trim()
        .parse()
        .map_err(|_| format!("{s:?}: a comparison such as \"> 0.10\""))?;
    Ok(match op {
        ">" => Test::Gt(n),
        ">=" => Test::Gte(n),
        "<" => Test::Lt(n),
        "<=" => Test::Lte(n),
        "=" | "==" => Test::Equals(n.into()),
        _ => return Err(format!("{s:?}: a comparison such as \"> 0.10\"")),
    })
}

impl Test {
    fn from_op(k: &str, v: Json) -> Result<Test, String> {
        let bad = |what: &str| Err(format!("{k}: {what}"));
        let number = |v: &Json| v.as_f64();
        match (k, &v) {
            ("equals", v) if scalar(v) => Ok(Test::Equals(v.clone())),
            ("in", Json::Array(a)) if !a.is_empty() && a.iter().all(scalar) => {
                Ok(Test::In(a.clone()))
            }
            ("glob", Json::String(g)) => Ok(Test::Glob(g.clone())),
            ("regex", Json::String(r)) => regex::Regex::new(r)
                .map(|r| Test::Regex(Re(r)))
                .map_err(|e| format!("regex {r:?}: {e}")),
            ("exists", Json::Bool(b)) => Ok(Test::Exists(*b)),
            ("gt", v) => number(v).map(Test::Gt).ok_or("gt: a number".to_string()),
            ("gte", v) => number(v).map(Test::Gte).ok_or("gte: a number".to_string()),
            ("lt", v) => number(v).map(Test::Lt).ok_or("lt: a number".to_string()),
            ("lte", v) => number(v).map(Test::Lte).ok_or("lte: a number".to_string()),
            ("contains", v) if scalar(v) => Ok(Test::Contains(v.clone())),
            ("equals" | "in" | "glob" | "regex" | "exists" | "contains", _) => bad(
                "not what it takes (in: a list of values, glob and regex: text, exists: true or false)",
            ),
            _ => {
                bad("not an operator (equals, in, glob, regex, exists, gt, gte, lt, lte, contains)")
            }
        }
    }

    fn holds(&self, got: Option<&Value>) -> bool {
        let Some(g) = got else {
            return matches!(self, Test::Exists(false));
        };
        let n = || match g {
            Value::Int(i) => Some(*i as f64),
            Value::Double(d) => Some(*d),
            Value::Str(s) => s.trim().parse().ok(),
            _ => None,
        };
        match self {
            Test::Exists(want) => *want,
            Test::Equals(w) => equals(g, w),
            Test::In(ws) => ws.iter().any(|w| equals(g, w)),
            Test::Glob(p) => matches!(g, Value::Str(s) if glob(p, s)),
            Test::Regex(r) => matches!(g, Value::Str(s) if r.0.is_match(s)),
            Test::Gt(x) => n().is_some_and(|v| v > *x),
            Test::Gte(x) => n().is_some_and(|v| v >= *x),
            Test::Lt(x) => n().is_some_and(|v| v < *x),
            Test::Lte(x) => n().is_some_and(|v| v <= *x),
            Test::Contains(w) => match g {
                Value::Str(s) => w.as_str().is_some_and(|w| s.contains(w)),
                Value::Array(a) => a.iter().any(|v| equals(v, w)),
                _ => false,
            },
        }
    }
}

/// `text` matches `glob`, where `*` is any run of characters and `?` any one.
pub fn glob(glob: &str, text: &str) -> bool {
    let (g, t): (Vec<char>, Vec<char>) = (glob.chars().collect(), text.chars().collect());
    let (mut gi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if gi < g.len() && (g[gi] == '?' || g[gi] == t[ti]) && g[gi] != '*' {
            gi += 1;
            ti += 1;
        } else if gi < g.len() && g[gi] == '*' {
            star = Some(gi);
            mark = ti;
            gi += 1;
        } else if let Some(s) = star {
            gi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    g[gi..].iter().all(|c| *c == '*')
}

fn equals(got: &Value, want: &Json) -> bool {
    match (got, want) {
        (Value::Str(a), Json::String(b)) => a == b,
        (Value::Int(a), Json::Number(b)) => b.as_i64() == Some(*a),
        (Value::Double(a), Json::Number(b)) => b.as_f64() == Some(*a),
        (Value::Bool(a), Json::Bool(b)) => a == b,
        _ => false,
    }
}

impl Condition {
    /// Whether `span` matches (its view made with the built-in prices).
    pub fn matches(&self, span: &Span) -> bool {
        self.matches_in(&Ctx::new(span, Prices::builtin()))
    }

    pub fn matches_in(&self, c: &Ctx<'_>) -> bool {
        match self {
            Condition::All(x) => x.iter().all(|x| x.matches_in(c)),
            Condition::Any(x) => x.iter().any(|x| x.matches_in(c)),
            Condition::Not(x) => !x.matches_in(c),
            Condition::Field(Field::Model, t) => {
                let v = c.view();
                let each = [&v.request_model, &v.response_model];
                let hit = |m: &Option<String>| {
                    t.holds(m.as_ref().map(|m| Value::Str(m.clone())).as_ref())
                };
                match t {
                    Test::Exists(false) => each.iter().all(|m| m.is_none()),
                    _ => each.iter().any(|m| hit(m)),
                }
            }
            Condition::Field(f, t) => t.holds(c.get(f).as_deref()),
        }
    }
}

/// Whether a trace is kept at `rate` (head sampling: its id's random part, its last 8 bytes
/// as W3C's, against the rate, so every route, destination and instance keeps or drops it
/// whole, and a lower rate keeps a subset of a higher one's).
pub fn kept(trace: &[u8; 16], rate: f64) -> bool {
    crate::sample::keep_trace(trace, rate, "", 0.0)
}

fn plan_of(transforms: &BTreeMap<String, TransformConfig>, names: &[String]) -> Result<Plan> {
    let mut p = Plan::default();
    for n in names {
        if let Some(t) = transforms.get(n) {
            p.merge(Plan::of(t)?)?;
        }
    }
    Ok(p)
}

impl RoutingConfig {
    /// The routes checked against the destinations and transforms there are, and that no
    /// destination is sent by transforms that cannot be merged (two hash keys).
    pub fn check(
        &self,
        dests: &BTreeSet<String>,
        transforms: &BTreeMap<String, TransformConfig>,
    ) -> Result<()> {
        ensure!(
            self.trace_scope == TraceScope::Span,
            "routing.trace_scope: `trace` is not built yet"
        );
        Prices::check(&self.prices)?;
        let mut names = BTreeSet::new();
        let each = |at: &str, to: &[String], ts: &[String]| -> Result<()> {
            ensure!(!to.is_empty(), "{at}.to: at least one destination");
            for d in to {
                ensure!(
                    dests.contains(d),
                    "{at}.to: {d:?} is none of the destinations"
                );
            }
            for t in ts {
                ensure!(
                    transforms.contains_key(t),
                    "{at}.transforms: {t:?} is none of the transforms"
                );
            }
            plan_of(transforms, ts).map_err(|e| anyhow::anyhow!("{at}.transforms: {e:#}"))?;
            Ok(())
        };
        let mut per_dest: BTreeMap<&String, Plan> = BTreeMap::new();
        let mut merged = |at: &str, to: &'_ [String], ts: &[String]| -> Result<()> {
            let plan = plan_of(transforms, ts)?;
            for d in to {
                per_dest
                    .entry(name_in(d, dests))
                    .or_default()
                    .merge(plan.clone())
                    .map_err(|e| anyhow::anyhow!("{at}: destination {d:?}: {e}"))?;
            }
            Ok(())
        };
        for (i, r) in self.routes.iter().enumerate() {
            let at = format!("routing.routes[{i}]");
            ensure!(
                names.insert(&r.name),
                "{at}.name: {:?} is used twice",
                r.name
            );
            each(&at, &r.to, &r.transforms)?;
            if let Some(s) = &r.sample {
                s.check().map_err(|e| anyhow::anyhow!("{at}.{e}"))?;
            }
            if let Some(b) = &r.budget {
                b.check().map_err(|e| anyhow::anyhow!("{at}.{e}"))?;
            }
            merged(&at, &r.to, &r.transforms)?;
        }
        if let Some(d) = &self.default {
            each("routing.default", &d.to, &d.transforms)?;
            merged("routing.default", &d.to, &d.transforms)?;
        }
        Ok(())
    }

    /// The routes with each one's transforms merged into a plan, ready to route spans.
    pub fn compile(&self, transforms: &BTreeMap<String, TransformConfig>) -> Rules {
        let prices = Arc::new(Prices::with(&self.prices));
        let plan = |names: &[String], route: &str| {
            let mut p = plan_of(transforms, names).expect("checked at load");
            p.prices = Some(prices.clone());
            p.routes.insert(route.to_string());
            p
        };
        Rules {
            mode: self.mode,
            default: self
                .default
                .as_ref()
                .map(|d| (d.to.clone(), plan(&d.transforms, "default"))),
            routes: (self.routes.iter())
                .map(|r| Compiled {
                    name: r.name.clone(),
                    when: r.when.clone(),
                    sampler: r.sample.as_ref().map(Sampler::new),
                    budget: r.budget.as_ref().map(|b| Arc::new(Budget::new(b))),
                    to: r.to.clone(),
                    plan: plan(&r.transforms, &r.name),
                })
                .collect(),
            prices,
        }
    }
}

/// The destination's name as the checked set holds it (a borrow that lives as long as `dests`).
fn name_in<'a>(d: &str, dests: &'a BTreeSet<String>) -> &'a String {
    dests.get(d).expect("checked: a destination")
}

#[derive(Debug)]
pub struct Rules {
    mode: Mode,
    default: Option<(Vec<String>, Plan)>,
    routes: Vec<Compiled>,
    prices: Arc<Prices>,
}

#[derive(Debug)]
struct Compiled {
    name: String,
    when: Option<Condition>,
    sampler: Option<Sampler>,
    budget: Option<Arc<Budget>>,
    to: Vec<String>,
    plan: Plan,
}

/// Where one span goes.
#[derive(Debug, Default, PartialEq)]
pub struct Routed {
    /// Each destination once, with the strictest plan of the routes that sent the span there.
    pub sends: Vec<(String, Plan)>,
    /// Destinations a matching route named but sampled the span's trace out of (and no other sent).
    pub sampled_out: Vec<String>,
    /// Destinations a matching route named but whose budget for the day was spent.
    pub filtered: Vec<String>,
    /// No route matched and there is no default: the span goes nowhere.
    pub unrouted: bool,
    /// What this routing spent from budgets, to give back if the request is refused.
    pub spent: Vec<Charge>,
}

/// One budget charge: `cost` USD of `budget` at `at_ms`.
#[derive(Debug)]
pub struct Charge {
    budget: Arc<Budget>,
    cost: f64,
    at_ms: u64,
}

impl PartialEq for Charge {
    fn eq(&self, o: &Charge) -> bool {
        Arc::ptr_eq(&self.budget, &o.budget) && self.cost == o.cost && self.at_ms == o.at_ms
    }
}

impl Charge {
    /// Gives the charge back (a refused request spends no budget).
    pub fn refund(self) {
        self.budget.refund(self.cost, self.at_ms);
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Rules {
    fn matching<'a>(&'a self, ctx: &Ctx) -> Vec<&'a Compiled> {
        let matched = self
            .routes
            .iter()
            .filter(|r| r.when.as_ref().is_none_or(|c| c.matches_in(ctx)));
        match self.mode {
            Mode::All => matched.collect(),
            Mode::First => matched.take(1).collect(),
        }
    }

    /// What the routes to `dest` hide from it: the strictest of each.
    pub fn hides(&self, dest: &str) -> Plan {
        let mut hides = Plan::default();
        let routes = self.routes.iter().map(|r| (&r.to, &r.plan));
        for (to, plan) in routes.chain(self.default.iter().map(|(to, plan)| (to, plan))) {
            if to.iter().any(|t| t == dest) {
                hides.merge(plan.clone()).expect("checked at load");
            }
        }
        hides.redaction()
    }

    /// The names of the routes `span` goes by (for route tests).
    pub fn matched(&self, span: &Span) -> Vec<&str> {
        let ctx = Ctx::new(span, &self.prices);
        self.matching(&ctx)
            .iter()
            .map(|r| r.name.as_str())
            .collect()
    }

    pub fn route(&self, span: &Span) -> Routed {
        self.route_at(span, now_ms())
    }

    /// Route `span` with the authenticated tenant and key environment (they win over payload attrs).
    pub fn route_origin(
        &self,
        span: &Span,
        tenant: Option<&str>,
        environment: Option<&str>,
    ) -> Routed {
        self.routed_with(span, now_ms(), true, true, tenant, environment)
    }

    /// As `route_origin` for a log: `sample` applies to spans only, so no sampler is read or
    /// advanced, and a budget is read but never spent (a log has no cost).
    pub fn route_log(
        &self,
        span: &Span,
        tenant: Option<&str>,
        environment: Option<&str>,
    ) -> Routed {
        self.routed_with(span, now_ms(), false, false, tenant, environment)
    }

    /// As `route`, changing no reservoir, adaptive rate or budget: for route tests.
    pub fn peek(&self, span: &Span) -> Routed {
        self.routed(span, now_ms(), false)
    }

    /// As `route`, at `now_ms` (Unix time), which reservoirs, adaptive rates and budgets read.
    pub fn route_at(&self, span: &Span, now_ms: u64) -> Routed {
        self.routed(span, now_ms, true)
    }

    fn routed(&self, span: &Span, now_ms: u64, commit: bool) -> Routed {
        self.routed_with(span, now_ms, commit, true, None, None)
    }

    fn routed_with(
        &self,
        span: &Span,
        now_ms: u64,
        commit: bool,
        sample: bool,
        tenant: Option<&str>,
        environment: Option<&str>,
    ) -> Routed {
        let ctx = Ctx::with_origin(span, &self.prices, tenant, environment);
        let matched = self.matching(&ctx);
        if matched.is_empty() {
            return match &self.default {
                Some((to, plan)) => Routed {
                    sends: to.iter().map(|d| (d.clone(), plan.clone())).collect(),
                    ..Routed::default()
                },
                None => Routed {
                    unrouted: true,
                    ..Routed::default()
                },
            };
        }
        let mut sends: BTreeMap<&String, Plan> = BTreeMap::new();
        let (mut sampled, mut filtered) = (BTreeSet::new(), BTreeSet::new());
        let mut spent = Vec::new();
        for r in matched {
            let conversation = || ctx.view().conversation_id.clone();
            let keep = !sample
                || r.sampler.as_ref().is_none_or(|s| {
                    let c = matches!(s, Sampler::PerSession { .. })
                        .then(conversation)
                        .flatten();
                    match commit {
                        true => s.keep(span, c.as_deref(), now_ms),
                        false => s.peek(span, c.as_deref(), now_ms),
                    }
                });
            if !keep {
                sampled.extend(&r.to);
                continue;
            }
            if let Some(b) = &r.budget {
                let ok = match commit {
                    true => b.charge(ctx.view().cost_usd, now_ms).map(|cost| {
                        spent.push(Charge {
                            budget: b.clone(),
                            cost,
                            at_ms: now_ms,
                        });
                    }),
                    false => b.peek(now_ms).then_some(()),
                };
                if ok.is_none() {
                    filtered.extend(&r.to);
                    continue;
                }
            }
            for d in &r.to {
                // (merging was checked at load, so it cannot fail here)
                let _ = sends.entry(d).or_default().merge(r.plan.clone());
            }
        }
        Routed {
            filtered: filtered
                .into_iter()
                .filter(|d| !sends.contains_key(*d) && !sampled.contains(*d))
                .cloned()
                .collect(),
            sampled_out: sampled
                .into_iter()
                .filter(|d| !sends.contains_key(*d))
                .cloned()
                .collect(),
            sends: sends.into_iter().map(|(d, p)| (d.clone(), p)).collect(),
            unrouted: false,
            spent,
        }
    }
}

/// A condition from the YAML an operator writes, for tests and `check`.
pub fn condition(v: Json) -> Result<Condition> {
    match Condition::try_from(v) {
        Ok(c) => Ok(c),
        Err(e) => bail!("{e}"),
    }
}

#[cfg(test)]
mod tests {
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

    fn cond(j: serde_json::Value) -> Condition {
        serde_json::from_value(j).unwrap()
    }

    /// The matcher spelled out: each key's value, the span's own else its resource's, equal to
    /// the condition's value or one of its list's.
    fn reference(m: &BTreeMap<String, Json>, sp: &Span) -> bool {
        m.iter().all(|(k, want)| {
            let got = (sp.attributes.iter().chain(sp.resource.iter()))
                .find(|(key, _)| key == k)
                .map(|(_, v)| v);
            let one = |w: &Json| got.is_some_and(|g| equals(g, w));
            match want {
                Json::Array(any) => any.iter().any(one),
                w => one(w),
            }
        })
    }

    fn value() -> impl Strategy<Value = Value> {
        prop_oneof![
            "[ab]{1,2}".prop_map(Value::Str),
            (0i64..3).prop_map(Value::Int),
            any::<bool>().prop_map(Value::Bool),
            (0i32..3).prop_map(|d| Value::Double(f64::from(d) / 2.0)),
        ]
    }

    fn json(v: &Value) -> Json {
        match v {
            Value::Str(s) => s.clone().into(),
            Value::Int(i) => (*i).into(),
            Value::Bool(b) => (*b).into(),
            Value::Double(d) => (*d).into(),
            _ => unreachable!(),
        }
    }

    proptest! {
        /// Why: a route sends what an operator would read its `when` to say, no more: a span's
        /// own attribute, else its resource's (`service.name`), equal to the value or one of
        /// a list's, every key.
        #[test]
        fn a_condition_matches_what_its_attributes_say(
            attrs in proptest::collection::vec(("k[123]", value()), 0..4),
            resource in proptest::collection::vec(("k[123]", value()), 0..3),
            m in proptest::collection::vec(("k[123]", proptest::collection::vec(value(), 1..3)), 0..3),
        ) {
            let sp = span(attrs, resource);
            let m: BTreeMap<String, Json> = m.iter().map(|(k, vs)| {
                let v = match &vs[..] {
                    [one] => json(one),
                    many => serde_json::json!({ "in": many.iter().map(json).collect::<Vec<_>>() }),
                };
                (k.clone(), v)
            }).collect();
            let c = cond(serde_json::to_value(&m).unwrap());
            let plain: BTreeMap<String, Json> = m.iter().map(|(k, v)| (k.clone(), v.get("in").cloned().unwrap_or(v.clone()))).collect();
            prop_assert_eq!(c.matches(&sp), reference(&plain, &sp));
        }
        /// Why (D6, §3.1): a trace is kept or dropped whole, the same in every route,
        /// destination and gateway, so a destination never gets half a trace; a lower rate
        /// keeps a subset of what a higher one keeps; 0 keeps none, 1 all.
        #[test]
        fn a_trace_is_kept_whole_and_a_lower_rate_keeps_a_subset(
            trace: [u8; 16], other: [u8; 8], a in 0.0f64..=1.0, b in 0.0f64..=1.0,
        ) {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            prop_assert!(!kept(&trace, lo) || kept(&trace, hi));
            prop_assert!(kept(&trace, 1.0));
            prop_assert!(!kept(&trace, 0.0));
            prop_assert!(!kept(&[0; 16], 0.0), "0 keeps none, the lowest id too");
            // (its spans share its id: the rest of a span is nothing to the decision)
            let same = { let mut t = trace; t[..8].copy_from_slice(&other); t };
            prop_assert_eq!(kept(&trace, a), kept(&same, a));
        }
    }

    /// Why (§3.3, review of #979): about `rate` of traces are kept (a share, not none or all),
    /// by the id's random part, its last 8 bytes (W3C's): ids whose first bytes are a time
    /// (X-Ray's) are sampled as well, not kept or dropped by the second.
    #[test]
    fn about_the_rate_of_traces_is_kept() {
        let n = 20_000;
        let kept_of = |rate| {
            (0..n)
                .filter(|i: &u32| {
                    let mut t = [0u8; 16];
                    t[..4].copy_from_slice(&0x6789_abcd_u32.to_be_bytes()); // (one second)
                    t[8..].copy_from_slice(
                        &u64::from(*i)
                            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                            .to_be_bytes(),
                    );
                    kept(&t, rate)
                })
                .count() as f64
                / f64::from(n)
        };
        for rate in [0.1, 0.25, 0.5, 0.9] {
            assert!(
                (kept_of(rate) - rate).abs() < 0.02,
                "{rate}: {}",
                kept_of(rate)
            );
        }
    }

    /// Why: `*` and `?` are all a glob needs for a model name such as `gpt-4*`.
    #[test]
    fn a_glob_has_star_and_question_mark() {
        for (g, t, want) in [
            ("gpt-4*", "gpt-4o-mini", true),
            ("gpt-4*", "gpt-3.5", false),
            ("*", "", true),
            ("a*b*c", "aXXbYYc", true),
            ("a*b*c", "aXXbYY", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("", "", true),
            ("*x", "abx", true),
            ("*x", "abxy", false),
        ] {
            assert_eq!(glob(g, t), want, "{g} {t}");
        }
    }

    /// Why: an operator writes conditions in YAML; each form means what it says, and a form
    /// that means nothing is refused at load.
    #[test]
    fn conditions_read_as_written() {
        let sp = span(
            vec![
                ("gen_ai.request.model".into(), s("gpt-4o")),
                ("n".into(), Value::Int(3)),
            ],
            vec![("deployment.environment".into(), s("production"))],
        );
        let yes = |j: serde_json::Value| assert!(cond(j.clone()).matches(&sp), "{j}");
        let no = |j: serde_json::Value| assert!(!cond(j.clone()).matches(&sp), "{j}");
        yes(serde_json::json!({}));
        yes(serde_json::json!({"deployment.environment": "production"}));
        yes(serde_json::json!({"resource.deployment.environment": "production"}));
        no(serde_json::json!({"span.deployment.environment": "production"}));
        yes(serde_json::json!({"gen_ai.request.model": {"glob": "gpt-4*"}}));
        yes(serde_json::json!({"gen_ai.request.model": {"in": ["x", "gpt-4o"]}}));
        yes(serde_json::json!({"n": 3}));
        no(serde_json::json!({"n": "3"}));
        yes(serde_json::json!({"n": {"exists": true}, "nope": {"exists": false}}));
        no(serde_json::json!({"nope": {"exists": true}}));
        yes(serde_json::json!({"all": [{"n": 3}, {"gen_ai.request.model": "gpt-4o"}]}));
        no(serde_json::json!({"all": [{"n": 3}, {"gen_ai.request.model": "other"}]}));
        yes(serde_json::json!({"any": [{"n": 4}, {"gen_ai.request.model": "gpt-4o"}]}));
        no(serde_json::json!({"any": []}));
        yes(serde_json::json!({"not": {"n": 4}}));
        no(serde_json::json!({"not": {"n": 3}}));
        for bad in [
            serde_json::json!("x"),
            serde_json::json!({"k": []}),
            serde_json::json!({"k": {"in": []}}),
            serde_json::json!({"k": {"glob": 1}}),
            serde_json::json!({"k": {"bogus": 1}}),
            serde_json::json!({"k": {"gt": "x"}}),
            serde_json::json!({"k": {"regex": "("}}),
            serde_json::json!({"genai.nope": 1}),
            serde_json::json!({"cost": "big"}),
            serde_json::json!({"error": {}}),
            serde_json::json!({"all": {}}),
        ] {
            assert!(condition(bad.clone()).is_err(), "{bad}");
        }
    }

    fn rules(j: serde_json::Value) -> Rules {
        let t: BTreeMap<String, TransformConfig> = serde_json::from_value(serde_json::json!({
            "pii": {"redact": {"patterns": ["email"]}},
            "nocontent": {"redact": {"content": "drop"}},
        }))
        .unwrap();
        let c: RoutingConfig = serde_json::from_value(j).unwrap();
        let d = ["a", "b", "c"].map(String::from);
        c.check(&d.into(), &t).unwrap();
        c.compile(&t)
    }

    fn names(r: &Routed) -> Vec<&str> {
        r.sends.iter().map(|(d, _)| d.as_str()).collect()
    }

    /// Why: `all` sends a span to the union of the destinations of every route it matches, each
    /// once, with the strictest transforms of those routes; a destination no route names gets none.
    #[test]
    fn all_mode_sends_to_the_union_with_the_strictest_plan() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "x", "to": ["a", "b"], "transforms": ["pii"]},
            {"name": "y", "when": {"k": "v"}, "to": ["b"], "transforms": ["nocontent"]},
            {"name": "z", "when": {"k": "other"}, "to": ["c"]},
        ]}));
        let sp = span(vec![("k".into(), s("v"))], vec![]);
        let got = r.route(&sp);
        assert_eq!(names(&got), ["a", "b"]);
        let (a, b) = (&got.sends[0].1, &got.sends[1].1);
        assert!(a.drop_content.is_none() && a.patterns.len() == 1);
        assert!(
            b.drop_content.is_some() && b.patterns.len() == 1,
            "b gets both"
        );
        assert!(!got.unrouted && got.sampled_out.is_empty());
    }

    /// Why: a failover hides what its own routes hide, and the default is a route as well.
    #[test]
    fn a_destination_hides_what_every_route_to_it_hides_the_default_too() {
        let r = rules(serde_json::json!({
            "routes": [{"name": "r", "to": ["a", "b"], "transforms": ["nocontent"]}],
            "default": {"to": ["b", "c"], "transforms": ["pii"]}
        }));
        let hides = |d| (r.hides(d).drop_content.is_some(), r.hides(d).patterns.len());
        assert_eq!(
            ["a", "b", "c"].map(hides),
            [(true, 0), (true, 1), (false, 1)]
        );
    }

    /// Why: `first` is untrace's rule: the first route that matches decides, the others are not read.
    #[test]
    fn first_mode_stops_at_the_first_match() {
        let r = rules(serde_json::json!({"mode": "first", "routes": [
            {"name": "x", "when": {"k": "nope"}, "to": ["a"]},
            {"name": "y", "to": ["b"]},
            {"name": "z", "to": ["c"]},
        ]}));
        assert_eq!(names(&r.route(&span(vec![], vec![]))), ["b"]);
    }

    /// Why: a span no route matched goes to the default, else nowhere, and says so (it is counted).
    #[test]
    fn an_unmatched_span_goes_to_the_default_or_is_unrouted() {
        let route = serde_json::json!({"name": "x", "when": {"k": "v"}, "to": ["a"]});
        let r = rules(
            serde_json::json!({"routes": [route], "default": {"to": ["c"], "transforms": ["pii"]}}),
        );
        let got = r.route(&span(vec![], vec![]));
        assert_eq!(names(&got), ["c"]);
        assert_eq!(got.sends[0].1.patterns.len(), 1);
        let r = rules(serde_json::json!({"routes": [route]}));
        let got = r.route(&span(vec![], vec![]));
        assert!(got.sends.is_empty() && got.unrouted);
    }

    /// Why: a trace sampled out of one route but kept by another still reaches the destination;
    /// sampled out of every route that names a destination, it is counted as sampled out there.
    #[test]
    fn sampling_is_per_trace_and_reported_per_destination() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "x", "sample": {"rate": 0.0}, "to": ["a", "b"]},
            {"name": "y", "to": ["b"]},
        ]}));
        let got = r.route(&span(vec![], vec![]));
        assert_eq!(names(&got), ["b"]);
        assert_eq!(got.sampled_out, ["a"]);
    }

    /// Why: routes that would fail at a send are refused when the config loads.
    #[test]
    fn routes_are_refused_for_what_would_not_hold() {
        let d: BTreeSet<String> = ["a".into()].into();
        let t: BTreeMap<String, TransformConfig> =
            [("t".to_string(), TransformConfig::default())].into();
        let ok = |j: serde_json::Value| {
            serde_json::from_value::<RoutingConfig>(j)
                .unwrap()
                .check(&d, &t)
        };
        assert!(ok(serde_json::json!({"routes": [{"name": "r", "to": ["a"], "transforms": ["t"], "sample": {"rate": 0.5}}]})).is_ok());
        for bad in [
            serde_json::json!({"routes": [{"name": "r", "to": ["x"]}]}),
            serde_json::json!({"routes": [{"name": "r", "to": []}]}),
            serde_json::json!({"routes": [{"name": "r", "to": ["a"], "transforms": ["x"]}]}),
            serde_json::json!({"routes": [{"name": "r", "to": ["a"], "sample": {"rate": 1.5}}]}),
            serde_json::json!({"routes": [{"name": "r", "to": ["a"]}, {"name": "r", "to": ["a"]}]}),
            serde_json::json!({"default": {"to": ["x"]}}),
            serde_json::json!({"trace_scope": "trace"}),
            serde_json::json!({"prices": {"m": {"input": -1, "output": 1}}}),
            serde_json::json!({"routes": [{"name": "r", "to": ["a"], "budget": {"cost_usd_per_day": 0}}]}),
            serde_json::json!({"routes": [{"name": "r", "to": ["a"], "sample": {"mode": "reservoir"}}]}),
        ] {
            assert!(ok(bad.clone()).is_err(), "{bad}");
        }
        assert!(
            serde_json::from_value::<RoutingConfig>(serde_json::json!({"mode": "some"})).is_err()
        );
    }

    /// Why: operators write regex, comparisons and `contains`; a regex is compiled when the
    /// config loads (each alone, so a bad one is refused with its name), and a comparison reads a
    /// number, however it is stored.
    #[test]
    fn regex_comparison_and_contains_operators() {
        let sp = span(
            vec![
                ("path".into(), s("/v1/chat/completions")),
                ("retries".into(), Value::Int(3)),
                ("ratio".into(), Value::Double(0.5)),
                ("as_text".into(), s("12")),
                ("list".into(), Value::Array(vec![s("a"), s("b")])),
            ],
            vec![],
        );
        let yes = |j: serde_json::Value| assert!(cond(j.clone()).matches(&sp), "{j}");
        let no = |j: serde_json::Value| assert!(!cond(j.clone()).matches(&sp), "{j}");
        yes(serde_json::json!({"path": {"regex": "^/v1/(chat|embed)"}}));
        no(serde_json::json!({"path": {"regex": "^/v2"}}));
        yes(serde_json::json!({"retries": {"gt": 2, "lte": 3}}));
        no(serde_json::json!({"retries": {"gt": 3}}));
        yes(serde_json::json!({"ratio": {"lt": 1}, "retries": {"gte": 3, "lt": 4}}));
        yes(serde_json::json!({"as_text": {"gt": 11}}));
        no(serde_json::json!({"path": {"gt": 1}}));
        yes(serde_json::json!({"path": {"contains": "chat"}}));
        no(serde_json::json!({"path": {"contains": "embed"}}));
        yes(serde_json::json!({"list": {"contains": "b"}}));
        no(serde_json::json!({"list": {"contains": "c"}}));
        yes(serde_json::json!({"retries": {"equals": 3}}));
        let e = condition(serde_json::json!({"path": {"regex": "("}})).unwrap_err();
        assert!(e.to_string().contains("regex"), "{e}");
    }

    fn call() -> Span {
        let kv = |k: &str, v: Value| (k.to_string(), v);
        Span {
            kind: 3,
            status_code: 2,
            name: "chat gpt-4o".into(),
            start_ns: 0,
            end_ns: 6_000_000_000,
            attributes: vec![
                kv("gen_ai.operation.name", s("chat")),
                kv("gen_ai.request.model", s("gpt-4o")),
                kv("gen_ai.usage.input_tokens", Value::Int(1_000_000)),
                kv("gen_ai.usage.output_tokens", Value::Int(100_000)),
                kv("gen_ai.conversation.id", s("c-1")),
                kv("error.type", s("timeout")),
                kv("http.response.status_code", Value::Int(429)),
                kv("untrace.tags.team", s("search")),
                kv("langfuse.trace.tags", Value::Array(vec![s("beta")])),
            ],
            resource: vec![
                ("deployment.environment".to_string(), s("production")),
                ("router.tenant".to_string(), s("acme")),
            ]
            .into(),
            ..Span::default()
        }
    }

    /// Why: the span's own fields, resource, tenant and environment are conditions too.
    #[test]
    fn span_fields_are_conditions() {
        let sp = call();
        let yes = |j: serde_json::Value| assert!(cond(j.clone()).matches(&sp), "{j}");
        let no = |j: serde_json::Value| assert!(!cond(j.clone()).matches(&sp), "{j}");
        yes(serde_json::json!({"name": {"glob": "chat *"}, "kind": "client", "status": "error"}));
        no(serde_json::json!({"status": "ok"}));
        yes(serde_json::json!({"duration_ms": {"gt": 5000, "lt": 7000}}));
        yes(serde_json::json!({"tenant": "acme", "environment": "production"}));
        yes(serde_json::json!({"resource.deployment.environment": "production"}));
        no(serde_json::json!({"environment": "staging"}));
        no(serde_json::json!({"scope.name": {"exists": true}}));
    }

    /// Why: the normalized `genai.*` fields are what a route on "an expensive failing chat call"
    /// reads, whichever convention wrote the span.
    #[test]
    fn genai_fields_are_conditions() {
        let sp = call();
        let yes = |j: serde_json::Value| assert!(cond(j.clone()).matches(&sp), "{j}");
        let no = |j: serde_json::Value| assert!(!cond(j.clone()).matches(&sp), "{j}");
        yes(serde_json::json!({"genai.operation": {"in": ["chat", "text_completion"]}}));
        yes(
            serde_json::json!({"genai.request_model": {"glob": "gpt-4*"}, "genai.input_tokens": {"gte": 1000000}}),
        );
        yes(serde_json::json!({"genai.cost_usd": {"gt": 3.0}}));
        no(serde_json::json!({"genai.cost_usd": {"gt": 4.0}}));
        yes(
            serde_json::json!({"genai.conversation_id": "c-1", "genai.error": true, "genai.error_type": "timeout"}),
        );
        yes(serde_json::json!({"genai.error_code": 429, "genai.convention": "langfuse"}));
        yes(
            serde_json::json!({"genai.has_content": false, "genai.response_model": {"exists": false}}),
        );
        no(serde_json::json!({"genai.tool_name": {"exists": true}}));
    }

    /// Why: untrace's rules still read as they did: `model` globs, `cost: "> 0.10"`,
    /// `latency_ms`, `error` as a flag, a code or a type, and `tags.<k>`.
    #[test]
    fn untrace_shorthand_is_accepted() {
        let sp = call();
        let yes = |j: serde_json::Value| assert!(cond(j.clone()).matches(&sp), "{j}");
        let no = |j: serde_json::Value| assert!(!cond(j.clone()).matches(&sp), "{j}");
        yes(serde_json::json!({"model": "gpt-*", "environment": "production"}));
        yes(serde_json::json!({"model": "gpt-4o"}));
        no(serde_json::json!({"model": "claude-*"}));
        yes(serde_json::json!({"cost": "> 0.10", "latency_ms": "> 5000"}));
        no(serde_json::json!({"cost": ">= 100"}));
        yes(serde_json::json!({"latency_ms": "<= 6000"}));
        yes(serde_json::json!({"error": true}));
        yes(serde_json::json!({"error": {"code": 429}}));
        no(serde_json::json!({"error": {"code": 500}}));
        yes(serde_json::json!({"error": {"type": "timeout"}}));
        yes(serde_json::json!({"error": {"code": 429, "type": "timeout"}}));
        yes(serde_json::json!({"tags.team": "search", "tags.beta": true}));
        no(serde_json::json!({"tags.team": "other"}));
        no(serde_json::json!({"tags.nope": {"exists": true}}));
        let ok = Span { ..Span::default() };
        assert!(!cond(serde_json::json!({"error": true})).matches(&ok));
        assert!(cond(serde_json::json!({"error": false})).matches(&ok));
        assert!(cond(serde_json::json!({"model": {"exists": false}})).matches(&ok));
        let mut with_scope = call();
        with_scope.scope.name = "opentelemetry.instrumentation.openai_v2".into();
        assert!(
            cond(serde_json::json!({"scope.name": {"glob": "opentelemetry.*"}}))
                .matches(&with_scope)
        );
    }

    /// Why: a budget stops a route once its day's cost passes it, counted as filtered, and the
    /// day starts again at UTC midnight; a reservoir keeps N traces; per-session keeps a
    /// conversation whole.
    #[test]
    fn budgets_reservoirs_and_sessions_act_per_route() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "capped", "budget": {"cost_usd_per_day": 3.0}, "to": ["a"]},
            {"name": "few", "sample": {"mode": "reservoir", "traces": 1, "window": "1h"}, "to": ["b"]},
        ]}));
        let mut sp = call(); // (3.5 USD at gpt-4o prices)
        sp.trace_id = [1; 16];
        let got = r.route_at(&sp, 1_000);
        assert_eq!(names(&got), ["a", "b"]);
        sp.trace_id = [2; 16];
        let got = r.route_at(&sp, 2_000);
        assert!(
            got.sends.is_empty() && got.filtered == ["a"] && got.sampled_out == ["b"],
            "{got:?}"
        );
        let got = r.route_at(&sp, 86_400_000 + 5);
        assert_eq!(
            names(&got),
            ["a", "b"],
            "a new day is a new budget and a new reservoir window"
        );
    }

    /// Why: a span lands in exactly one outcome per destination; sampled out wins over filtered.
    #[test]
    fn a_destination_is_sampled_out_or_filtered_never_both() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "capped", "budget": {"cost_usd_per_day": 3.0}, "to": ["a"]},
            {"name": "few", "sample": {"mode": "reservoir", "traces": 1, "window": "1h"}, "to": ["a"]},
        ]}));
        let mut sp = call();
        sp.trace_id = [1; 16];
        r.route_at(&sp, 1_000);
        sp.trace_id = [2; 16];
        let got = r.route_at(&sp, 2_000);
        assert!(
            got.sends.is_empty() && got.filtered.is_empty() && got.sampled_out == ["a"],
            "{got:?}"
        );
    }

    /// Why: a route test (peek) answers as a real route would and spends nothing.
    #[test]
    fn peeking_changes_no_reservoir_or_budget() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "capped", "budget": {"cost_usd_per_day": 3.0}, "to": ["a"]},
            {"name": "few", "sample": {"mode": "reservoir", "traces": 1, "window": "1h"}, "to": ["b"]},
        ]}));
        let mut sp = call();
        sp.trace_id = [1; 16];
        for _ in 0..3 {
            assert_eq!(names(&r.peek(&sp)), ["a", "b"]);
        }
        sp.trace_id = [2; 16];
        assert_eq!(
            names(&r.route_at(&sp, 1_000)),
            ["a", "b"],
            "peeking spent no budget and took no reservoir place"
        );
    }

    /// Why: a conversation's calls are kept or dropped together by `per_session`.
    #[test]
    fn per_session_sampling_follows_the_conversation() {
        let r = rules(serde_json::json!({"routes": [
            {"name": "x", "sample": {"mode": "per_session", "rate": 0.5}, "to": ["a"]},
        ]}));
        let mut kept = 0;
        for c in 0..40 {
            let outcomes: Vec<bool> = (0..5u8)
                .map(|t| {
                    let mut sp = call();
                    sp.trace_id = [t; 16];
                    sp.attributes.retain(|(k, _)| k != "gen_ai.conversation.id");
                    sp.attributes
                        .push(("gen_ai.conversation.id".into(), s(&format!("conv-{c}"))));
                    !r.route(&sp).sends.is_empty()
                })
                .collect();
            assert!(
                outcomes.iter().all(|o| *o == outcomes[0]),
                "conv-{c}: {outcomes:?}"
            );
            kept += usize::from(outcomes[0]);
        }
        assert!((10..30).contains(&kept), "{kept}");
    }

    /// Why: two transforms that hash with different keys, sent to one destination by different
    /// routes, are refused when the config loads, not resolved by taking the first.
    #[test]
    fn different_hash_keys_to_one_destination_are_refused() {
        let t: BTreeMap<String, TransformConfig> = serde_json::from_value(serde_json::json!({
            "h1": {"redact": {"patterns": ["email"], "with": "hash", "key": "k1"}},
            "h2": {"redact": {"patterns": ["phone"], "with": "hash", "key": "k2"}},
        }))
        .unwrap();
        let d: BTreeSet<String> = ["a".to_string(), "b".to_string()].into();
        let check = |j: serde_json::Value| {
            serde_json::from_value::<RoutingConfig>(j)
                .unwrap()
                .check(&d, &t)
        };
        let e = check(serde_json::json!({"routes": [
            {"name": "x", "to": ["a"], "transforms": ["h1"]}, {"name": "y", "to": ["a"], "transforms": ["h2"]}]}));
        assert!(format!("{:#}", e.unwrap_err()).contains("different keys"));
        assert!(check(serde_json::json!({"routes": [{"name": "x", "to": ["a"], "transforms": ["h1", "h2"]}]})).is_err());
        assert!(check(serde_json::json!({"routes": [
            {"name": "x", "to": ["a"], "transforms": ["h1"]}, {"name": "y", "to": ["b"], "transforms": ["h2"]}]})).is_ok());
    }

    /// Why: every condition's regex is compiled once, at load, not per span.
    #[test]
    fn a_regex_is_compiled_at_load() {
        let c = cond(serde_json::json!({"k": {"regex": "a+"}}));
        let Condition::Field(_, Test::Regex(r)) = &c else {
            panic!("{c:?}")
        };
        assert_eq!(r.0.as_str(), "a+");
    }
}
