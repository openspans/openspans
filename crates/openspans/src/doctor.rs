//! `openspans doctor`: what a person's spans hold, and what a config would do with them. It prints
//! names, counts and pattern names, never a value.
use crate::server;
use anyhow::Result;
use otlp::{Span, Value};
use router::cost::Prices;
use router::normalize::GenAi;
use router::pii::{BUILTINS, Pattern, With};
use router::sink::{Batch, SendFuture, SendOutcome, Sink};
use router::transform::{self, Plan};
use router::{Config, Router};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// The most spans, and bytes of them, that listening mode keeps.
const MOST_SPANS: usize = 10_000;
const MOST_BYTES: usize = 256 << 20;
/// The most names one line lists.
const NAMES: usize = 10;

/// The listening router's only destination: the spans it was given, their bytes, and how many
/// did not fit.
#[derive(Default)]
struct Keep(Mutex<(Vec<Span>, usize, usize)>);

impl Sink for Keep {
    fn send(&self, batch: Batch) -> SendFuture<'_> {
        let (spans, bytes, over) = &mut *self.0.lock().unwrap_or_else(|e| e.into_inner());
        for span in batch.spans.iter() {
            let size = router::delivery::span_bytes(span);
            if spans.len() < MOST_SPANS && *bytes + size <= MOST_BYTES {
                *bytes += size;
                spans.push(span.clone());
            } else {
                *over += 1;
            }
        }
        Box::pin(async { SendOutcome::status(200) })
    }
}

pub fn run(config: Option<&Path>, trace: Option<&Path>) -> Result<()> {
    // (a bad config fails before anyone is asked to send spans)
    let loaded = match config {
        Some(path) => Some((path, server::load(path)?.0)),
        None => None,
    };
    let (spans, over) = match trace {
        Some(path) => (crate::read_spans(path)?, 0),
        None => listen()?,
    };
    if spans.is_empty() {
        println!(
            "No spans. Check that your exporter sends traces (not only logs or metrics), over OTLP,\n\
             to http://127.0.0.1:4318 (HTTP) or 127.0.0.1:4317 (gRPC)."
        );
        return Ok(());
    }
    let patterns = patterns();
    seen(&patterns, &spans, loaded.as_ref().map(|(_, c)| c));
    content(&patterns, &spans);
    if let Some((path, cfg)) = &loaded {
        routing(&patterns, &spans, path, cfg);
    }
    if over > 0 {
        println!(
            "\nNot counted above, past what doctor keeps: {}",
            plural(over, "span")
        );
    }
    Ok(())
}

/// What arrives on the default OTLP ports until Ctrl-C, through the real server.
fn listen() -> Result<(Vec<Span>, usize)> {
    // (the destination is never built, `Keep` stands in for it; admin and metrics on any port)
    let text = r#"{
        "server": {"otlp_http": "127.0.0.1:4318", "otlp_grpc": "127.0.0.1:4317",
                   "admin": "127.0.0.1:0", "metrics": "127.0.0.1:0"},
        "shutdown": {"grace": "0s"},
        "destinations": {"doctor": {"kind": "stdout", "queue": {"overflow": "block"}}},
        "routing": {"default": {"to": ["doctor"]}}
    }"#;
    let cfg = Config::parse(text, &|_| None)?;
    let keep = Arc::new(Keep::default());
    let sink: Arc<dyn Sink> = keep.clone();
    crate::runtime()?.block_on(server::run(cfg, text.into(), None, |cfg, metrics| {
        let router = Router::with_sinks(cfg, metrics, [("doctor".into(), sink)].into());
        eprintln!(
            "Listening for OTLP on 127.0.0.1:4318 (HTTP) and :4317 (gRPC). Nothing is sent on or written to disk.
Start your agent with OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318 and OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
(Claude Code also: CLAUDE_CODE_ENABLE_TELEMETRY=1 CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 OTEL_TRACES_EXPORTER=otlp)
Press Ctrl-C for the report."
        );
        router
    }))?;
    let (spans, _, over) = std::mem::take(&mut *keep.0.lock().unwrap_or_else(|e| e.into_inner()));
    Ok((spans, over))
}

fn patterns() -> Vec<(&'static str, Pattern)> {
    (BUILTINS.iter())
        .filter_map(|n| Some((*n, Pattern::builtin(n)?)))
        .collect()
}

/// A name from a span, fit to print: what the PII patterns match is hidden, and control
/// characters (a terminal would obey them) are gone.
fn safe(patterns: &[(&str, Pattern)], name: &str) -> String {
    let mut name = name.replace(char::is_control, "?");
    for (_, p) in patterns {
        name = p.hide(&name, With::Mask, None).into_owned();
    }
    name
}

fn count<K: Ord>(map: &mut BTreeMap<K, usize>, key: K) {
    *map.entry(key).or_default() += 1;
}

/// `1 span`, `2 spans`.
fn plural(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// `b (5), a (1)`: the most frequent first.
fn listed(names: &BTreeMap<String, usize>) -> String {
    let mut all: Vec<_> = names.iter().collect();
    all.sort_by_key(|(_, n)| std::cmp::Reverse(**n));
    let more = all.len().saturating_sub(NAMES);
    let mut out: Vec<String> = (all.iter().take(NAMES))
        .map(|(name, n)| format!("{name} ({n})"))
        .collect();
    if more > 0 {
        out.push(format!("and {more} more"));
    }
    out.join(", ")
}

enum Call {
    Model,
    Tool,
    Other,
}

fn call(v: &GenAi) -> Call {
    let model = v.request_model.is_some() || v.response_model.is_some();
    match v.operation.as_deref() {
        Some("execute_tool") => Call::Tool,
        Some("chat" | "text_completion" | "generate_content" | "embeddings") => Call::Model,
        None if model => Call::Model,
        None if v.tool_name.is_some() => Call::Tool,
        _ => Call::Other,
    }
}

fn seen(patterns: &[(&str, Pattern)], spans: &[Span], config: Option<&Config>) {
    let prices = Prices::with(&config.map(|c| c.routing.prices.clone()).unwrap_or_default());
    let views: Vec<GenAi> = spans.iter().map(|x| GenAi::of(x, Some(&prices))).collect();
    // (an SDK's outer span repeats its model call's model and tokens: count the inner one only)
    let wrappers: HashSet<_> = (spans.iter().zip(&views))
        .filter(|(_, v)| matches!(call(v), Call::Model))
        .filter_map(|(x, _)| Some((x.trace_id, x.parent_span_id?)))
        .collect();

    let (mut services, mut formats) = (BTreeSet::new(), BTreeSet::new());
    let (mut models, mut tools, mut unpriced) = (BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let (mut model_calls, mut tool_calls, mut others) = (0, 0, 0);
    let (mut input, mut output, mut cost) = (None, None, None);
    let add = |sum: &mut Option<f64>, n: Option<f64>| {
        *sum = n.map(|n| n + sum.unwrap_or(0.0)).or(*sum);
    };
    for (span, v) in spans.iter().zip(&views) {
        if let Some((_, Value::Str(name))) = span.resource.iter().find(|a| a.0 == "service.name") {
            services.insert(safe(patterns, name));
        }
        if v.convention != Default::default() {
            formats.insert(v.convention.name());
        }
        match call(v) {
            Call::Model if !wrappers.contains(&(span.trace_id, span.span_id)) => {
                model_calls += 1;
                let model = v.request_model.as_ref().or(v.response_model.as_ref());
                let model = model.map(|m| safe(patterns, m));
                add(&mut input, v.input_tokens);
                add(&mut output, v.output_tokens);
                add(&mut cost, v.cost_usd);
                if let Some(model) = model {
                    if v.cost_usd.is_none() && v.input_tokens.or(v.output_tokens).is_some() {
                        count(&mut unpriced, model.clone());
                    }
                    count(&mut models, model);
                }
            }
            Call::Tool => {
                tool_calls += 1;
                if let Some(tool) = &v.tool_name {
                    count(&mut tools, safe(patterns, tool));
                }
            }
            Call::Model | Call::Other => others += 1,
        }
    }

    let traces = spans
        .iter()
        .map(|x| x.trace_id)
        .collect::<HashSet<_>>()
        .len();
    let mut from = Vec::from_iter(services.into_iter().take(NAMES)).join(", ");
    if !from.is_empty() {
        from.insert_str(0, " from ");
    }
    let (spans, traces) = (plural(spans.len(), "span"), plural(traces, "trace"));
    println!("{spans} in {traces}{from}\n\nSeen");
    let row = |label: &str, text: String| {
        println!("{}", format!("  {label:<16} {text}").trim_end());
    };
    if model_calls > 0 {
        row(&plural(model_calls, "model call"), listed(&models));
    }
    if tool_calls > 0 {
        row(&plural(tool_calls, "tool call"), listed(&tools));
    }
    if others > 0 {
        row(&plural(others, "other"), String::new());
    }
    if !formats.is_empty() {
        row("format", Vec::from_iter(formats).join(", "));
    }
    if input.or(output).is_some() {
        let (i, o) = (input.unwrap_or(0.0), output.unwrap_or(0.0));
        row("tokens", format!("{i} in, {o} out"));
    }
    let mut costs: Vec<String> = cost.iter().map(|c| format!("${c:.6}")).collect();
    if !unpriced.is_empty() {
        costs.push(format!("no price for {}", listed(&unpriced)));
    }
    if !costs.is_empty() {
        row("cost", costs.join("; "));
    }
}

/// A span's attributes, each with the number of the list it is in.
fn attributes(span: &Span) -> impl Iterator<Item = (usize, &str, &Value)> {
    [&span.attributes, &span.scope.attributes, &*span.resource]
        .into_iter()
        .chain(span.events.iter().map(|e| &e.attributes))
        .chain(span.links.iter().map(|l| &l.attributes))
        .enumerate()
        .flat_map(|(list, kv)| kv.iter().map(move |(k, v)| (list, k.as_str(), v)))
}

fn matches(p: &Pattern, v: &Value) -> bool {
    match v {
        Value::Str(s) => p.is_match(s),
        Value::Bytes(b) => p.is_match(&String::from_utf8_lossy(b)),
        Value::Array(a) => a.iter().any(|v| matches(p, v)),
        Value::Map(m) => m.iter().any(|(k, v)| p.is_match(k) || matches(p, v)),
        _ => false,
    }
}

/// One field over every span.
#[derive(Default)]
struct Field {
    spans: usize,
    found: BTreeMap<&'static str, usize>,
}

fn content(patterns: &[(&'static str, Pattern)], spans: &[Span]) {
    let drop = Plan {
        drop_content: Some(BTreeSet::new()),
        ..Plan::default()
    };
    // (by whether `content: drop` removes it, then its name)
    let mut fields: BTreeMap<(bool, String), Field> = BTreeMap::new();
    for span in spans {
        // (what is gone after the redaction itself has run is what it removes)
        let after = transform::apply(&drop, span.clone());
        let kept: HashSet<_> = attributes(&after).map(|(list, k, _)| (list, k)).collect();
        let mut here: BTreeMap<(bool, String), BTreeSet<&str>> = BTreeMap::new();
        let mut add = |removed: bool, key: &str, value: Option<&Value>| {
            let found = (patterns.iter())
                .filter(|(_, p)| p.is_match(key) || value.is_some_and(|v| matches(p, v)))
                .map(|(name, _)| *name);
            let grouped: Vec<&str> = (key.split('.'))
                .map(|part| match part.parse::<u32>() {
                    Ok(_) => "*",
                    Err(_) => part,
                })
                .collect();
            let name = safe(patterns, &grouped.join("."));
            here.entry((removed, name)).or_default().extend(found);
        };
        for (list, key, value) in attributes(span) {
            add(!kept.contains(&(list, key)), key, Some(value));
        }
        if !span.status_message.is_empty() {
            let message = Value::Str(span.status_message.clone());
            add(
                after.status_message.is_empty(),
                "status message",
                Some(&message),
            );
        }
        add(false, "span name", Some(&Value::Str(span.name.clone())));
        for (field, found) in here {
            let total = fields.entry(field).or_default();
            total.spans += 1;
            found.into_iter().for_each(|p| count(&mut total.found, p));
        }
    }
    for (removed, title) in [
        (true, "Carries content (what `content: drop` removes)"),
        (false, "Personal data that `content: drop` keeps"),
    ] {
        let mut some: Vec<_> = (fields.iter())
            .filter(|((r, _), f)| *r == removed && (removed || !f.found.is_empty()))
            .collect();
        if some.is_empty() {
            continue;
        }
        // (what holds personal data first, then the most common)
        some.sort_by_key(|(_, f)| std::cmp::Reverse((!f.found.is_empty(), f.spans)));
        println!("\n{title}");
        for ((_, name), f) in some {
            let found: Vec<String> = (f.found.iter())
                .map(|(p, n)| format!("{p} in {n}"))
                .collect();
            let (spans, found) = (plural(f.spans, "span"), found.join(", "));
            let line = format!("  {name:<40} {spans:<10} {found}");
            println!("{}", line.trim_end());
        }
    }
}

fn routing(patterns: &[(&str, Pattern)], spans: &[Span], path: &Path, cfg: &Config) {
    let rules = cfg.routing.compile(&cfg.transforms);
    let maps = router::pipeline::maps(cfg);
    // (per destination: spans it would get, and spans sampled out or filtered on the way)
    let mut dests: BTreeMap<&str, (usize, usize)> = (cfg.destinations.keys())
        .map(|d| (d.as_str(), (0, 0)))
        .collect();
    let mut idle: BTreeSet<&str> = cfg.routing.routes.iter().map(|r| r.name.as_str()).collect();
    let (mut unrouted, mut lost) = (0, BTreeMap::new());
    for span in spans {
        let out = router::pipeline::explain(&rules, &maps, std::slice::from_ref(span));
        let out = &out["spans"][0];
        for route in out["routes"].as_array().into_iter().flatten() {
            idle.remove(route.as_str().unwrap_or_default());
        }
        for (name, (sent, held)) in &mut dests {
            *sent += usize::from(out["destinations"].get(*name).is_some());
            *held += usize::from(
                ["sampled_out", "filtered"]
                    .iter()
                    .any(|why| (out[*why].as_array().into_iter().flatten()).any(|d| d == *name)),
            );
        }
        if out["unrouted"] == true {
            unrouted += 1;
            count(&mut lost, safe(patterns, &span.name));
        }
    }
    println!("\nWith {}", path.display());
    for (name, counts) in dests {
        let what = match counts {
            (0, 0) => "none: no route sends it any of these".into(),
            (sent, 0) => plural(sent, "span"),
            (sent, held) => format!("{}, {held} sampled out or filtered", plural(sent, "span")),
        };
        println!("  {name:<16} {what}");
    }
    for route in idle {
        println!("  route {route} matched nothing");
    }
    if unrouted > 0 {
        let spans = plural(unrouted, "span");
        println!(
            "  {spans} matched no route and went nowhere: {}",
            listed(&lost)
        );
    }
}
