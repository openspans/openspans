//! Golden exports of each convention (`tests/fixtures/conventions/*.json`, OTLP JSON written to
//! the attribute names each convention documents): what the `GenAi` view reads of them, and
//! what each mapping keeps of them, and what `content: drop` leaves of them.
use otlp::{Log, Span, Value};
use router::cost::Prices;
use router::map::Mapping;
use router::normalize::{Convention, GenAi, Msg, ToolCall, input_messages, output_messages};
use router::transform::{Plan, apply, apply_log};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/conventions");

fn bytes(name: &str) -> Vec<u8> {
    let path = format!("{DIR}/{name}.json");
    std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

const MAPS: [Mapping; 4] = [
    Mapping::Genai137,
    Mapping::GenaiLegacy,
    Mapping::OpenInference,
    Mapping::Langfuse,
];

/// Every span of a captured export.
fn export(name: &str) -> Vec<Span> {
    let spans = otlp::decode_json::<Span>(&bytes(name)).unwrap().records;
    assert!(!spans.is_empty(), "{name}");
    spans
}

fn fixture(name: &str) -> Span {
    // A captured trace can hold parent/lifecycle spans too: take the model call (the span with
    // the most attributes, e.g. Vercel's doGenerate, Pydantic AI's chat, not its parent run).
    export(name)
        .into_iter()
        .max_by_key(|s| s.attributes.len())
        .unwrap()
}

struct Want {
    file: &'static str,
    convention: Convention,
    operation: &'static str,
    provider: Option<&'static str>,
    model: &'static str,
    tokens: (f64, f64),
    conversation: Option<&'static str>,
    input: Vec<Msg>,
    output: Vec<Msg>,
}

fn wants() -> Vec<Want> {
    let q = Msg::new("user", "Where is my order?");
    let a = Msg::new("assistant", "It ships today.");
    let sys = Msg::new("system", "Be brief.");
    vec![
        Want {
            file: "genai_1_37",
            convention: Convention::GenAi137,
            operation: "chat",
            provider: Some("openai"),
            model: "gpt-4o",
            tokens: (120.0, 45.0),
            conversation: None,
            input: vec![sys.clone(), q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "genai_legacy_events",
            convention: Convention::GenAiLegacy,
            operation: "chat",
            provider: Some("openai"),
            model: "gpt-4o-mini",
            tokens: (80.0, 20.0),
            conversation: None,
            input: vec![sys.clone(), q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "openllmetry",
            convention: Convention::OpenLlmetry,
            operation: "chat",
            provider: Some("OpenAI"),
            model: "gpt-4",
            tokens: (50.0, 12.0),
            conversation: None,
            input: vec![sys.clone(), q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "openinference",
            convention: Convention::OpenInference,
            operation: "chat",
            provider: Some("openai"),
            model: "gpt-4o-2024-08-06",
            tokens: (120.0, 45.0),
            conversation: Some("conv-oi"),
            input: vec![sys.clone(), q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "langfuse",
            convention: Convention::Langfuse,
            operation: "chat",
            provider: None,
            model: "claude-3-5-sonnet-20241022",
            tokens: (200.0, 50.0),
            conversation: Some("conv-lf"),
            input: vec![q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "vercel_ai",
            convention: Convention::VercelAi,
            operation: "chat",
            provider: Some("openai.chat"),
            model: "gpt-4o-mini",
            tokens: (80.0, 20.0),
            conversation: Some("conv-ai"),
            input: vec![sys.clone(), q.clone()],
            output: vec![a.clone()],
        },
        Want {
            file: "pydantic_ai",
            convention: Convention::Logfire,
            operation: "chat",
            provider: Some("openai"),
            model: "gpt-4o",
            tokens: (120.0, 45.0),
            conversation: Some("conv-pai"),
            input: vec![sys, q],
            output: vec![a],
        },
    ]
}

/// Why: whichever SDK wrote a call, the view says the same things about it: what it was, to
/// whom, how many tokens, and what was said.
#[test]
fn each_convention_s_golden_export_fills_the_view() {
    for w in wants() {
        let sp = fixture(w.file);
        let g = GenAi::of(&sp, Some(Prices::builtin()));
        assert_eq!(g.convention, w.convention, "{}", w.file);
        assert_eq!(g.operation.as_deref(), Some(w.operation), "{}", w.file);
        assert_eq!(g.provider.as_deref(), w.provider, "{}", w.file);
        assert_eq!(g.request_model.as_deref(), Some(w.model), "{}", w.file);
        assert_eq!(
            (g.input_tokens, g.output_tokens),
            (Some(w.tokens.0), Some(w.tokens.1)),
            "{}",
            w.file
        );
        assert_eq!(g.conversation_id.as_deref(), w.conversation, "{}", w.file);
        assert_eq!(input_messages(&sp), w.input, "{}", w.file);
        assert_eq!(output_messages(&sp), w.output, "{}", w.file);
        assert!(
            g.has_content && !g.error && g.cost_usd.is_some(),
            "{}: {g:?}",
            w.file
        );
        assert!(
            g.duration_ms > 0.0 && g.duration_ms < 10_000.0,
            "{}: duration {:?}",
            w.file,
            g.duration_ms
        );
    }
}

/// Why: the response model, tags, and a stated cost come from where each convention puts them.
#[test]
fn models_tags_and_stated_costs_are_read_where_each_convention_puts_them() {
    let g = GenAi::of(&fixture("genai_1_37"), None);
    assert_eq!(g.response_model.as_deref(), Some("gpt-4o-2024-08-06"));
    let lf = GenAi::of(&fixture("langfuse"), None);
    assert_eq!(
        lf.cost_usd,
        Some(0.00135),
        "a stated cost is kept, not priced again"
    );
    let names: Vec<_> = lf.tags.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, ["checkout", "beta"]);
    let oi = GenAi::of(&fixture("openinference"), None);
    assert_eq!(oi.tags.len(), 2);
    assert_eq!(
        GenAi::of(&fixture("vercel_ai"), None)
            .response_model
            .as_deref(),
        Some("gpt-4o-mini-2024-07-18")
    );
    assert!(
        GenAi::of(&fixture("genai_1_37"), None).cost_usd.is_none(),
        "without prices a cost is not guessed"
    );
}

/// Why: a destination's dialect keeps what it claims of every convention's export: the model,
/// tokens, operation, conversation and each message's role and text.
#[test]
fn every_mapping_keeps_what_it_claims_of_every_convention() {
    for w in wants() {
        let sp = fixture(w.file);
        let before = GenAi::of(&sp, None);
        for map in MAPS {
            let out = map.apply(sp.clone()).unwrap();
            let after = GenAi::of(&out, None);
            let at = format!("{} -> {map:?}", w.file);
            assert_eq!(
                (
                    &before.request_model,
                    before.input_tokens,
                    before.output_tokens
                ),
                (
                    &after.request_model,
                    after.input_tokens,
                    after.output_tokens
                ),
                "{at}"
            );
            assert_eq!(after.operation.as_deref(), Some("chat"), "{at}");
            assert_eq!(before.conversation_id, after.conversation_id, "{at}");
            assert_eq!(input_messages(&out), w.input, "{at}");
            assert_eq!(output_messages(&out), w.output, "{at}");
            assert_eq!(
                map.apply(out.clone()).unwrap(),
                out,
                "{at}: mapping again changes nothing"
            );
        }
        assert!(Mapping::GenaiOnly.apply(sp.clone()).is_some());
        assert_eq!(Mapping::None.apply(sp.clone()), Some(sp));
    }
}

/// The same conversation with two tool calls, captured from each SDK.
const TOOL_TRACES: [&str; 5] = [
    "genai_1_37_tool_calls",
    "openinference_tool_calls",
    "openllmetry_tool_calls",
    "pydantic_ai_tool_calls",
    "vercel_ai_tool_calls",
];

/// Why: an agent's trace is its tool calls. Whichever SDK wrote it and whichever dialect it
/// leaves in, no span loses a tool's name, arguments, call id or result.
#[test]
fn no_mapping_loses_a_tool_call() {
    let facts = [
        "order_status",
        "delivery_date",
        "call_1",
        "call_2",
        "A-17",
        "weekday",
        "packed",
        "Friday",
        "lookup_order",
        "ORD-7731",
        "ORD-0000",
    ];
    // (and three where the tool then fails)
    let failing = [
        "openinference_tools",
        "pydantic_ai_tools",
        "vercel_ai_tools",
    ];
    for file in TOOL_TRACES.into_iter().chain(failing) {
        for sp in export(file) {
            let before = format!("{sp:?}");
            for map in MAPS {
                let after = format!("{:?}", map.apply(sp.clone()).unwrap());
                for f in facts.iter().filter(|f| before.contains(**f)) {
                    assert!(after.contains(f), "{file} {} -> {map:?}: {f}", sp.name);
                }
            }
        }
    }
}

/// Why: OpenInference keeps the whole request beside its messages. What else is in it (the tools
/// the model was offered) is nowhere in the messages a mapping writes, so the request stays.
#[test]
fn a_request_that_holds_more_than_messages_stays() {
    for sp in export("openinference_tool_calls") {
        let request = sp.attributes.iter().find(|(k, _)| k == "input.value");
        for map in MAPS {
            let out = map.apply(sp.clone()).unwrap();
            assert!(out.attributes.contains(request.unwrap()), "{map:?}");
        }
    }
}

/// Why: tool calls and their results are read from the shape each SDK really writes.
#[test]
fn a_tool_call_reads_the_same_from_every_sdk() {
    let call = |id: &str, name: &str, args: &str| ToolCall {
        id: Some(id.into()),
        name: name.into(),
        args: Some(args.into()),
    };
    let asked = Msg {
        calls: vec![
            call("call_1", "order_status", r#"{"order_id":"A-17"}"#),
            call(
                "call_2",
                "delivery_date",
                r#"{"format":"weekday","order_id":"A-17"}"#,
            ),
        ],
        ..Msg::new("assistant", "")
    };
    let result = |id: &str, text: &str| Msg {
        answers: Some(id.into()),
        ..Msg::new("tool", text)
    };
    // (the order of an object's keys and its spaces are each SDK's own)
    let tidy = |t: &str| match serde_json::from_str::<serde_json::Value>(t) {
        Ok(j) => j.to_string(),
        Err(_) => t.into(),
    };
    let read = |msgs: Vec<Msg>| -> Vec<Msg> {
        let tidied = |mut m: Msg| {
            m.text = tidy(&m.text);
            for c in &mut m.calls {
                c.args = c.args.as_deref().map(tidy);
            }
            m
        };
        msgs.into_iter().map(tidied).collect()
    };
    for file in TOOL_TRACES {
        let spans = export(file);
        let asks = |s: &Span| output_messages(s).iter().any(|m| !m.calls.is_empty());
        let ask = spans.iter().find(|s| asks(s)).expect(file);
        assert_eq!(read(output_messages(ask)), vec![asked.clone()], "{file}");
        let answers = |s: &Span| input_messages(s).iter().any(|m| m.answers.is_some());
        let answer = spans.iter().find(|s| answers(s)).expect(file);
        // (Vercel's SDK wraps a result in its type, and it is kept as it is)
        let (packed, friday) = match file {
            "vercel_ai_tool_calls" => (
                r#"{"type":"json","value":{"carrier":"DHL","status":"packed"}}"#,
                r#"{"type":"text","value":"Friday"}"#,
            ),
            _ => (r#"{"carrier":"DHL","status":"packed"}"#, "Friday"),
        };
        let want = [
            Msg::new("system", "Be brief."),
            Msg::new("user", "Where is my order?"),
            asked.clone(),
            result("call_1", packed),
            result("call_2", friday),
        ];
        assert_eq!(read(input_messages(answer)), want, "{file}");
        let said = [Msg::new("assistant", "It ships today.")];
        assert_eq!(output_messages(answer), said, "{file}");
    }
}

/// Why: a backend shows a tool call only under the names it reads: each dialect gets the calls
/// a model made, their results, and a tool span's arguments and result in its own place.
#[test]
fn each_dialect_has_its_own_place_for_a_tool_call() {
    let spans = export("vercel_ai_tool_calls");
    let [_, ask, tool, answer, _] = &spans[..] else {
        panic!("{} spans", spans.len());
    };
    const ARGS: &str = r#"{"order_id":"A-17"}"#;
    const RESULT: &str = r#"{"status":"packed","carrier":"DHL"}"#;
    const SENT: &str = r#"{"type":"json","value":{"carrier":"DHL","status":"packed"}}"#;
    const CHAT: &str = r#"{"content":"","role":"assistant","tool_calls":[{"function":{"arguments":"{\"order_id\":\"A-17\"}","name":"order_status"},"id":"call_1","type":"function"},{"function":{"arguments":"{\"order_id\":\"A-17\",\"format\":\"weekday\"}","name":"delivery_date"},"id":"call_2","type":"function"}]}"#;
    let list = format!("[{CHAT}]");
    type Golden<'a> = (Mapping, &'a Span, &'a [(&'a str, &'a str)]);
    let golden: [Golden; 12] = [
        (
            Mapping::Genai137,
            ask,
            &[(
                "gen_ai.output.messages",
                r#"[{"parts":[{"arguments":"{\"order_id\":\"A-17\"}","id":"call_1","name":"order_status","type":"tool_call"},{"arguments":"{\"order_id\":\"A-17\",\"format\":\"weekday\"}","id":"call_2","name":"delivery_date","type":"tool_call"}],"role":"assistant"}]"#,
            )],
        ),
        (
            Mapping::Genai137,
            answer,
            &[(
                "gen_ai.input.messages",
                r#"{"parts":[{"id":"call_2","response":"{\"type\":\"text\",\"value\":\"Friday\"}","type":"tool_call_response"}],"role":"tool"}]"#,
            )],
        ),
        (
            Mapping::Genai137,
            tool,
            &[
                ("gen_ai.tool.call.arguments", ARGS),
                ("gen_ai.tool.call.result", RESULT),
            ],
        ),
        (
            Mapping::GenaiLegacy,
            ask,
            &[
                ("gen_ai.completion.0.tool_calls.0.id", "call_1"),
                ("gen_ai.completion.0.tool_calls.0.name", "order_status"),
                ("gen_ai.completion.0.tool_calls.0.arguments", ARGS),
                ("gen_ai.completion.0.tool_calls.1.id", "call_2"),
                ("gen_ai.choice message", CHAT),
            ],
        ),
        (
            Mapping::GenaiLegacy,
            answer,
            &[
                ("gen_ai.prompt.2.tool_calls.1.name", "delivery_date"),
                (
                    "gen_ai.assistant.message tool_calls",
                    r#""name":"delivery_date"},"id":"call_2","type":"function"}]"#,
                ),
                ("gen_ai.prompt.3.role", "tool"),
                ("gen_ai.prompt.3.tool_call_id", "call_1"),
                ("gen_ai.prompt.3.content", SENT),
                ("gen_ai.tool.message id", "call_1"),
                ("gen_ai.tool.message content", SENT),
            ],
        ),
        // (semconv 1.36 names no place for them, so they stay under the SDK's names)
        (
            Mapping::GenaiLegacy,
            tool,
            &[("ai.toolCall.args", ARGS), ("ai.toolCall.result", RESULT)],
        ),
        (
            Mapping::OpenInference,
            ask,
            &[
                (
                    "llm.output_messages.0.message.tool_calls.0.tool_call.id",
                    "call_1",
                ),
                (
                    "llm.output_messages.0.message.tool_calls.0.tool_call.function.name",
                    "order_status",
                ),
                (
                    "llm.output_messages.0.message.tool_calls.0.tool_call.function.arguments",
                    ARGS,
                ),
                (
                    "llm.output_messages.0.message.tool_calls.1.tool_call.id",
                    "call_2",
                ),
                ("output.value", CHAT),
                ("output.mime_type", "application/json"),
            ],
        ),
        (
            Mapping::OpenInference,
            answer,
            &[
                ("llm.input_messages.3.message.role", "tool"),
                ("llm.input_messages.3.message.tool_call_id", "call_1"),
                ("llm.input_messages.3.message.content", SENT),
                ("input.value", "Where is my order?"),
                ("input.mime_type", "text/plain"),
            ],
        ),
        (
            Mapping::OpenInference,
            tool,
            &[
                ("input.value", ARGS),
                ("input.mime_type", "application/json"),
                ("output.value", RESULT),
            ],
        ),
        (
            Mapping::Langfuse,
            ask,
            &[("langfuse.observation.output", &list)],
        ),
        (
            Mapping::Langfuse,
            answer,
            &[(
                "langfuse.observation.input",
                r#"{"content":"{\"type\":\"text\",\"value\":\"Friday\"}","role":"tool","tool_call_id":"call_2"}]"#,
            )],
        ),
        (
            Mapping::Langfuse,
            tool,
            &[
                ("langfuse.observation.input", ARGS),
                ("langfuse.observation.output", RESULT),
            ],
        ),
    ];
    for (map, span, want) in golden {
        let out = map.apply(span.clone()).unwrap();
        let left = |k: &str| out.attributes.iter().any(|(n, _)| n == k);
        assert!(!left("ai.response.toolCalls"), "{map:?}");
        let of_event = |e: &otlp::Event, k: &str| {
            let name = k.strip_prefix(e.name.as_str())?.strip_prefix(' ')?;
            e.attributes.iter().find(|(n, _)| n == name).cloned()
        };
        for (k, text) in want {
            let got = (out.attributes.iter().find(|(n, _)| n == k).cloned())
                .or_else(|| out.events.iter().find_map(|e| of_event(e, k)));
            let Some((_, otlp::Value::Str(got))) = got else {
                panic!("{map:?}: no {k}");
            };
            // (a long list is told by its last message)
            assert!(got.ends_with(text), "{map:?} {k}: {got}");
        }
    }
}

fn pi_trace() -> Vec<Span> {
    let mut spans = export("pi");
    // (the extension also exports pi.otel.lifecycle spans; the convention fixtures are its runs)
    spans.retain(|s| s.name.starts_with("pi.coding."));
    spans
}

/// Why: a real pi-otel coding trace (run, model message, tool call; Durable spans are covered by
/// normalize's unit tests) reads as an agent's work: what each span was, the provider and model,
/// the tool, and no cost or tokens (pi-otel sends those as metrics only).
#[test]
fn pi_golden_trace_fills_the_view() {
    let spans = pi_trace();
    let by_name = |name: &str| {
        let s = spans.iter().find(|s| s.name == name).unwrap();
        GenAi::of(s, None)
    };
    let v: Vec<GenAi> = spans.iter().map(|s| GenAi::of(s, None)).collect();
    assert!(
        v.iter()
            .all(|g| g.convention == Convention::Pi && g.is_genai())
    );
    let run = by_name("pi.coding.run");
    let model = by_name("pi.coding.model");
    let tool = by_name("pi.coding.tool");
    assert_eq!(run.operation.as_deref(), Some("invoke_agent"));
    assert_eq!(run.agent_name.as_deref(), Some("pi"));
    assert_eq!(model.operation.as_deref(), Some("chat"));
    assert_eq!(model.provider.as_deref(), Some("anthropic"));
    assert_eq!(model.request_model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(
        model.response_model.as_deref(),
        Some("claude-sonnet-4-5-20250929")
    );
    assert_eq!(tool.operation.as_deref(), Some("execute_tool"));
    assert_eq!(tool.tool_name.as_deref(), Some("bash"));
    assert!(v.iter().all(|g| !g.error && !g.has_content));
    assert!(
        v.iter()
            .all(|g| g.input_tokens.is_none() && g.cost_usd.is_none())
    );
    assert!(model.duration_ms > 0.0);
}

/// Why: each dialect keeps the Pi model call's model and operation, never rewrites a Pi span
/// into a different convention's view twice, and `genai_only` keeps the whole trace.
#[test]
fn pi_trace_survives_every_mapping() {
    for sp in pi_trace() {
        let before = GenAi::of(&sp, None);
        for map in MAPS {
            let out = map.apply(sp.clone()).unwrap();
            let after = GenAi::of(&out, None);
            let at = format!("{} -> {map:?}", sp.name);
            assert_eq!(before.request_model, after.request_model, "{at}");
            assert_eq!(before.tool_name, after.tool_name, "{at}");
            assert_eq!(before.operation, after.operation, "{at}");
            assert_eq!(map.apply(out.clone()).unwrap(), out, "{at}: idempotent");
        }
        assert!(
            Mapping::GenaiOnly.apply(sp.clone()).is_some(),
            "{}",
            sp.name
        );
    }
}

/// Why: an agent's input is mostly cache reads, which cost a tenth or less of fresh input:
/// priced as fresh, a budget trips on money never spent.
#[test]
fn cached_input_is_priced_as_cached() {
    let kv = |k: &str, v: i64| (k.to_string(), otlp::Value::Int(v));
    let mut sp = fixture("genai_1_37");
    sp.attributes = vec![
        (
            "gen_ai.request.model".into(),
            otlp::Value::Str("claude-sonnet-4-5".into()),
        ),
        kv("gen_ai.usage.input_tokens", 1_000_000),
        kv("gen_ai.usage.cache_read.input_tokens", 950_000),
    ];
    let cost = GenAi::of(&sp, Some(Prices::builtin())).cost_usd.unwrap();
    assert!((cost - (0.05 * 3.0 + 0.95 * 0.3)).abs() < 1e-9, "{cost}");
}

/// Why: older Strands versions report Anthropic's input without the cached tokens. More cached
/// tokens than input tells so: read as an input that holds them, the call has no cost and no
/// budget stops it.
#[test]
fn cached_tokens_that_outnumber_the_input_are_added_to_it() {
    let kv = |k: &str, v: i64| (k.to_string(), otlp::Value::Int(v));
    let mut sp = fixture("genai_1_37");
    sp.attributes = vec![
        (
            "gen_ai.request.model".into(),
            otlp::Value::Str("claude-sonnet-4-5".into()),
        ),
        kv("gen_ai.usage.input_tokens", 1000),
        kv("gen_ai.usage.cache_read_input_tokens", 100_000),
    ];
    let g = GenAi::of(&sp, Some(Prices::builtin()));
    assert_eq!(g.input_tokens, Some(101_000.0));
    assert!((g.cost_usd.unwrap() - 0.033).abs() < 1e-12, "{g:?}");
}

/// Why: a model the table does not list has no price, whatever model was asked for; an older
/// model's price under its name is a wrong figure nobody notices.
#[test]
fn a_newer_model_is_not_billed_as_an_older_one() {
    let p = Prices::builtin();
    for unknown in ["gpt-5.9", "claude-opus-4-9", "gpt-4o-ultra", "o3-pro-max"] {
        assert_eq!(p.price(unknown), None, "{unknown}");
    }
    assert_eq!(p.price("gpt-5.2").unwrap().input, 1.75);
    assert_eq!(p.price("claude-opus-4-6").unwrap().input, 5.0);
    assert_eq!(p.price("claude-opus-5").unwrap().input, 5.0);
    let mut sp = fixture("genai_1_37");
    let model = |k: &str, v: &str| (k.to_string(), otlp::Value::Str(v.into()));
    sp.attributes = vec![
        model("gen_ai.request.model", "gpt-4"),
        model("gen_ai.response.model", "gpt-5.9"),
        (
            "gen_ai.usage.input_tokens".into(),
            otlp::Value::Int(1_000_000),
        ),
    ];
    assert_eq!(GenAi::of(&sp, Some(p)).cost_usd, None);
    // (but a price the operator set for the name they ask for is no guess: a budget rests on it)
    let own = serde_json::from_value(serde_json::json!({"gpt-4": {"input": 7, "output": 0}}));
    let own = Prices::with(&own.unwrap());
    assert_eq!(GenAi::of(&sp, Some(&own)).cost_usd, Some(7.0));
}

/// Why: a real Claude Code request states its input with the cache reads and writes in it, and
/// its own cost: both are read as written, and the table agrees with the cost it states.
#[test]
fn a_claude_code_request_s_tokens_and_cost_are_read() {
    let spans = otlp::decode_json::<Span>(
        &std::fs::read(format!(
            "{}/tests/fixtures/conventions/claude_code.json",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap(),
    )
    .unwrap()
    .records;
    let calls: Vec<&Span> = spans
        .iter()
        .filter(|s| s.name == "claude_code.llm_request")
        .collect();
    assert_eq!(calls.len(), 2);
    for sp in calls {
        let stated = GenAi::of(sp, None);
        assert_eq!(
            (stated.input_tokens, stated.cache_read_tokens),
            (Some(962.0), Some(900.0))
        );
        assert_eq!(stated.cache_write_tokens, Some(50.0));
        assert!(stated.cost_usd.is_some(), "the span's cost_usd");
        let mut bare = sp.clone();
        bare.attributes.retain(|(k, _)| k != "cost_usd");
        let priced = GenAi::of(&bare, Some(Prices::builtin()));
        assert_eq!(priced.output_tokens, stated.output_tokens);
        let (priced, stated) = (priced.cost_usd.unwrap(), stated.cost_usd.unwrap());
        assert!((priced - stated).abs() < 1e-12, "{priced} != {stated}");
    }
}

/// Why: Langfuse's usage buckets do not overlap, unlike every other convention's counts: read
/// as if they did, a cached call loses its cached tokens from the input and the bill, here or at
/// the next reader after a mapping.
#[test]
fn langfuse_s_cache_buckets_are_added_to_its_input() {
    let mut sp = fixture("langfuse");
    sp.attributes.retain(|(k, _)| {
        k != "langfuse.observation.usage_details" && k != "langfuse.observation.cost_details"
    });
    sp.attributes.push((
        "langfuse.observation.usage_details".into(),
        otlp::Value::Str(
            r#"{"input": 12, "output": 7, "cache_read_input_tokens": 900, "cache_creation_input_tokens": 50}"#
                .into(),
        ),
    ));
    let g = GenAi::of(&sp, None);
    assert_eq!(
        (g.input_tokens, g.cache_read_tokens, g.cache_write_tokens),
        (Some(962.0), Some(900.0), Some(50.0))
    );
    let mapped = GenAi::of(&Mapping::Genai137.apply(sp).unwrap(), None);
    assert_eq!(
        (
            mapped.input_tokens,
            mapped.cache_read_tokens,
            mapped.cache_write_tokens
        ),
        (Some(962.0), Some(900.0), Some(50.0))
    );
}

/// Why: each convention names its cache counts differently, and a name left unread is billed
/// as fresh input.
#[test]
fn every_cache_token_name_is_read() {
    for (read, write) in [
        (
            "gen_ai.usage.cache_read.input_tokens",
            "gen_ai.usage.cache_creation.input_tokens",
        ),
        (
            "gen_ai.usage.cache_read_input_tokens",
            "gen_ai.usage.cache_creation_input_tokens",
        ),
        (
            "gen_ai.usage.cache_read_input_tokens",
            "gen_ai.usage.cache_write_input_tokens",
        ),
        (
            "llm.token_count.prompt_details.cache_read",
            "llm.token_count.prompt_details.cache_write",
        ),
        (
            "ai.usage.inputTokenDetails.cacheReadTokens",
            "ai.usage.inputTokenDetails.cacheWriteTokens",
        ),
    ] {
        let mut sp = fixture("genai_1_37");
        sp.attributes.push((read.into(), otlp::Value::Int(100)));
        sp.attributes.push((write.into(), otlp::Value::Int(10)));
        let g = GenAi::of(&sp, None);
        assert_eq!(
            (g.input_tokens, g.cache_read_tokens, g.cache_write_tokens),
            (Some(120.0), Some(100.0), Some(10.0)),
            "{read}"
        );
    }
}

/// What a user, a model or a tool said in each fixture.
fn said(fixture: &str) -> &'static [&'static str] {
    match fixture {
        "claude_code" => &[
            "jane@customer.example",
            "4242 4242",
            "Jane Testperson",
            "cat customer.txt",
            "The customer is listed",
        ],
        "claude_code_logs" => &[
            "jane@customer.example",
            "cat customer.txt",
            "The customer is listed",
        ],
        "langfuse" => &["Where is my order?", "It ships today."],
        // (its spans carry no messages)
        "pi" => &[],
        "genai_1_37"
        | "genai_legacy_events"
        | "openinference"
        | "openllmetry"
        | "pydantic_ai"
        | "vercel_ai" => &["Be brief.", "Where is my order?", "It ships today."],
        "genai_1_37_tool_calls"
        | "openinference_tool_calls"
        | "openllmetry_tool_calls"
        | "pydantic_ai_tool_calls"
        | "vercel_ai_tool_calls" => &[
            "Be brief.",
            "Where is my order?",
            "It ships today.",
            "A-17",
            "weekday",
            "packed",
            "DHL",
            "Friday",
        ],
        "openinference_tools" | "pydantic_ai_tools" | "vercel_ai_tools" => &[
            "Where is my order",
            "ships today",
            "Be brief.",
            "shipping status",
            "ORD-",
            "not found",
            "could not find",
        ],
        new => panic!("{new}.json: list what was said in it"),
    }
}

fn no_content() -> Plan {
    Plan::of(&serde_json::from_value(serde_json::json!({"redact": {"content": "drop"}})).unwrap())
        .unwrap()
}

/// Why: `content: drop` is a promise about whatever an SDK sends, not about names we knew of.
/// Nothing that was said is left in any fixture, in any dialect a destination reads, while
/// what the call was (operation, models, tokens, cost, ids, tool, timing) is.
#[test]
fn content_drop_leaves_nothing_said_and_keeps_what_each_call_was() {
    for entry in std::fs::read_dir(DIR).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let name = path.file_stem().unwrap().to_str().unwrap();
        let holds = |sent: &[u8]| {
            let sent = String::from_utf8_lossy(sent);
            said(name)
                .iter()
                .filter(|t| sent.contains(**t))
                .copied()
                .collect::<Vec<_>>()
        };
        let none: [&str; 0] = [];
        if name.ends_with("_logs") {
            let logs = otlp::decode_json::<Log>(&bytes(name)).unwrap().records;
            assert_eq!(holds(&otlp::encode_logs(&logs)), said(name), "{name}");
            let out: Vec<Log> = (logs.into_iter())
                .map(|l| apply_log(&no_content(), l))
                .collect();
            assert_eq!(holds(&otlp::encode_logs(&out)), none, "{name}");
            continue;
        }
        let spans = otlp::decode_json::<Span>(&bytes(name)).unwrap().records;
        for before in &spans {
            let out = apply(&no_content(), before.clone());
            assert_eq!(
                (out.trace_id, out.span_id, out.start_ns, out.end_ns),
                (
                    before.trace_id,
                    before.span_id,
                    before.start_ns,
                    before.end_ns
                )
            );
            let was = GenAi::of(before, None);
            let is = GenAi::of(&out, None);
            let want = GenAi {
                // (read from the names of the message attributes)
                convention: is.convention,
                has_content: false,
                // (free text)
                tags: vec![],
                ..was
            };
            assert_eq!(is, want, "{name}: {}", before.name);
            for map in [
                Mapping::None,
                Mapping::Genai137,
                Mapping::GenaiLegacy,
                Mapping::OpenInference,
                Mapping::Langfuse,
            ] {
                let sent = otlp::encode_spans(&[map.apply(out.clone()).unwrap()]);
                assert_eq!(holds(&sent), none, "{name} -> {map:?}: {}", before.name);
            }
        }
    }
}

/// Why: Claude Code's log records are its events: with content dropped, which event it was, of
/// which prompt and session, the model, tool, tokens and time are still there.
#[test]
fn claude_code_s_events_keep_what_happened() {
    let logs = otlp::decode_json::<Log>(&bytes("claude_code_logs"))
        .unwrap()
        .records;
    let out: Vec<Log> = (logs.iter().cloned())
        .map(|l| apply_log(&no_content(), l))
        .collect();
    for k in [
        "event.name",
        "event.timestamp",
        "session.id",
        "prompt.id",
        "model",
        "tool_name",
        "tool_use_id",
        "input_tokens",
        "duration_ms",
    ] {
        let of = |logs: &[Log]| -> Vec<Value> {
            (logs.iter().flat_map(|l| &l.attributes))
                .filter(|(n, _)| n == k)
                .map(|(_, v)| v.clone())
                .collect()
        };
        assert!(!of(&logs).is_empty(), "{k}");
        assert_eq!(of(&out), of(&logs), "{k}");
    }
}
