//! Which spans a route takes, what is hidden or reshaped for each destination, and what is
//! counted: the routing, transform and mapping promises as an operator meets them.
use crate::support::*;
use otlp::{Span, Value};
use std::process::Stdio;

fn dest(name: &str, d: &Destination, extra: &str) -> String {
    format!(
        "  {name}:\n    url: {}\n    allow_private: true\n    batch: {{linger: 20ms}}\n    retry: {{max_attempts: 2, max_backoff: 100ms, timeout: 500ms}}\n{extra}",
        d.url()
    )
}

fn s(v: &str) -> Value {
    Value::Str(v.into())
}

/// An LLM call as an OpenTelemetry GenAI instrumentation sends it, trace `n`.
fn llm(n: u8, model: &str, env: &str, prompt: &str) -> Span {
    Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: "chat".into(),
        start_ns: 1,
        end_ns: 2_000_000,
        attributes: vec![
            ("gen_ai.operation.name".into(), s("chat")),
            ("gen_ai.request.model".into(), s(model)),
            ("gen_ai.usage.input_tokens".into(), Value::Int(1_000_000)),
            ("gen_ai.usage.output_tokens".into(), Value::Int(0)),
            (
                "gen_ai.input.messages".into(),
                s(&format!(
                    r#"[{{"role":"user","parts":[{{"type":"text","content":"{prompt}"}}]}}]"#
                )),
            ),
            ("user.email".into(), s("someone@example.com")),
        ],
        resource: vec![("deployment.environment".to_string(), s(env))].into(),
        ..Span::default()
    }
}

fn attr(sp: &Span, k: &str) -> Option<Value> {
    sp.attributes
        .iter()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.clone())
}

fn models(d: &Destination) -> Vec<String> {
    let mut m: Vec<String> = (d.spans.lock().unwrap().iter())
        .filter_map(|sp| match attr(sp, "gen_ai.request.model") {
            Some(Value::Str(m)) => Some(m),
            _ => None,
        })
        .collect();
    m.sort();
    m
}

/// A route written the way untrace's are (`model`, `environment`, `cost`, `latency_ms`, `error`,
/// `tags`) takes exactly the spans that say so, the others go to the default route, and a span
/// no route and no default takes is counted.
#[tokio::test]
async fn untrace_style_conditions_pick_the_spans_a_route_takes() {
    let (prod, rest) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  mode: first\n  default: {{to: [rest]}}\n  routes:\n    - name: prod-gpt\n      when: {{model: 'gpt-*', environment: production, cost: '> 1'}}\n      to: [prod]\n    - name: failures\n      when: {{error: true}}\n      to: [prod]\n",
            dest("prod", &prod, ""),
            dest("rest", &rest, "")
        ))
    })
    .await;
    let mut failing = llm(4, "claude-3-5-haiku", "staging", "x");
    failing.status_code = 2;
    router
        .send(&[
            llm(1, "gpt-4o", "production", "x"),
            llm(2, "gpt-4o", "staging", "x"),
            llm(3, "claude-3-5-haiku", "production", "x"),
            failing,
        ])
        .await;
    wait_until("delivery", || prod.received() == 2 && rest.received() == 2).await;
    assert_eq!(models(&prod), ["claude-3-5-haiku", "gpt-4o"]);
    assert_eq!(models(&rest), ["claude-3-5-haiku", "gpt-4o"]);
    router
        .wait_metric(
            "router_spans_total{destination=\"prod\",outcome=\"delivered\"}",
            2,
        )
        .await;
}

/// What one destination must not receive, it does not, whichever convention wrote it and
/// wherever it sits; another destination of the same spans gets them whole.
#[tokio::test]
async fn pii_and_content_are_gone_for_one_destination_and_whole_for_another() {
    let (safe, raw) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}transforms:\n  pii:\n    redact: {{patterns: [email, credit_card, ssn, api_key, iban], with: hash, key: pii-key}}\n    user_identity: drop\n  nocontent: {{redact: {{content: drop, keep: [note]}}}}\nrouting:\n  routes:\n    - {{name: safe, to: [safe], transforms: [pii, nocontent]}}\n    - {{name: raw, to: [raw]}}\n",
            dest("safe", &safe, ""),
            dest("raw", &raw, "")
        ))
    })
    .await;
    let mut sp = llm(
        1,
        "gpt-4o",
        "production",
        "card 4111 1111 1111 1111 mail me@x.io key sk-ant-api03-abcdefghijklmnopqrstuvwx",
    );
    sp.attributes.push((
        "note".into(),
        s("ssn 123-45-6789 and GB82 WEST 1234 5698 7654 32"),
    ));
    sp.events.push(otlp::Event {
        time_ns: 1,
        name: "gen_ai.user.message".into(),
        attributes: vec![("content".into(), s("me@x.io"))],
    });
    router.send(&[sp]).await;
    wait_until("both destinations", || {
        safe.received() == 1 && raw.received() == 1
    })
    .await;
    let got = safe.spans.lock().unwrap()[0].clone();
    assert!(
        attr(&got, "gen_ai.input.messages").is_none(),
        "content dropped"
    );
    assert!(attr(&got, "user.email").is_none(), "identity dropped");
    assert!(got.events[0].attributes.is_empty(), "event content dropped");
    let Some(Value::Str(note)) = attr(&got, "note") else {
        panic!("note")
    };
    assert!(note.contains("[SSN:") && note.contains("[IBAN:"), "{note}");
    let all = format!("{got:?}");
    for leaked in [
        "123-45-6789",
        "GB82",
        "4111",
        "me@x.io",
        "sk-ant",
        "someone@example.com",
    ] {
        assert!(
            !all.contains(leaked),
            "{leaked} reached the destination: {all}"
        );
    }
    let whole = raw.spans.lock().unwrap()[0].clone();
    assert!(
        format!("{whole:?}").contains("4111 1111 1111 1111")
            && attr(&whole, "user.email").is_some()
    );
    assert_eq!(note, {
        // (a hash is stable: the same text, the same label, a second time)
        router
            .send(&[{
                let mut again = llm(2, "gpt-4o", "production", "p");
                again.attributes.push((
                    "note".into(),
                    s("ssn 123-45-6789 and GB82 WEST 1234 5698 7654 32"),
                ));
                again
            }])
            .await;
        wait_until("the second span", || safe.received() == 2).await;
        let Some(Value::Str(n)) = attr(&safe.spans.lock().unwrap()[1], "note") else {
            panic!("note")
        };
        n
    });
}

/// Claude Code's own traces and logs, sent with content logging on: a destination that drops
/// content gets nothing of the customer it read about, while another gets the whole.
#[tokio::test]
async fn claude_code_s_telemetry_reaches_a_no_content_destination_without_the_customer() {
    let (bare, whole) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}transforms:\n  nocontent: {{redact: {{content: drop}}}}\nrouting:\n  routes:\n    - {{name: bare, to: [bare], transforms: [nocontent]}}\n    - {{name: whole, to: [whole]}}\n",
            dest("bare", &bare, "    logs: true\n"),
            dest("whole", &whole, "    logs: true\n")
        ))
    })
    .await;
    for (path, file) in [
        ("/v1/traces", "claude_code.json"),
        ("/v1/logs", "claude_code_logs.json"),
    ] {
        let fixture = format!(
            "{}/../router/tests/fixtures/conventions/{file}",
            env!("CARGO_MANIFEST_DIR")
        );
        let body = std::fs::read(fixture).unwrap();
        let answer = router
            .post_to(path, "application/json", &[], body)
            .await
            .status();
        assert_eq!(answer, 200, "{path}");
    }
    let got = |d: &Destination| {
        let (spans, logs) = (d.spans.lock().unwrap(), d.logs.lock().unwrap());
        (spans.len(), logs.len(), format!("{spans:?} {logs:?}"))
    };
    wait_until("both destinations", || {
        [&bare, &whole].iter().all(|d| {
            let (spans, logs, _) = got(d);
            (spans, logs) == (6, 14)
        })
    })
    .await;
    let ((.., bare), (.., whole)) = (got(&bare), got(&whole));
    for said in [
        "jane@customer.example",
        "4242 4242",
        "Jane Testperson",
        "cat customer.txt",
        "The customer is listed",
    ] {
        assert!(whole.contains(said), "{said} was not sent");
        assert!(!bare.contains(said), "{said} reached the destination");
    }
    for kept in ["claude-opus-5-6", "Bash", "claude_code.llm_request"] {
        assert!(bare.contains(kept), "{kept} is gone");
    }
}

/// `content: drop` keeps a tool's arguments, results and definition, and the error text that
/// quotes them, from the destination, in every convention's spelling; which tool ran and that
/// it failed, with which error, still arrive.
#[tokio::test]
async fn content_drop_removes_tool_arguments_results_and_error_text() {
    let safe = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}transforms:\n  nocontent: {{redact: {{content: drop}}}}\nrouting:\n  routes:\n    - {{name: safe, to: [safe], transforms: [nocontent]}}\n",
            dest("safe", &safe, "")
        ))
    })
    .await;
    let tool = |n: u8, kvs: &[(&str, &str)]| Span {
        trace_id: [n; 16],
        span_id: [n; 8],
        name: "tool".into(),
        attributes: kvs.iter().map(|(k, v)| (k.to_string(), s(v))).collect(),
        ..Span::default()
    };
    let mut failed = tool(
        9,
        &[
            ("gen_ai.tool.name", "refund"),
            ("langfuse.observation.status_message", "SECRET-9"),
        ],
    );
    failed.status_code = 2;
    failed.status_message = "Invalid arguments for tool refund: SECRET-10".into();
    failed.events.push(otlp::Event {
        time_ns: 1,
        name: "exception".into(),
        attributes: [
            ("exception.type", "AI_InvalidToolArgumentsError"),
            ("exception.message", "SECRET-11"),
            ("exception.stacktrace", "Error: SECRET-12\n    at refund"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), s(v)))
        .collect(),
    });
    let event = |name: &str, kvs: &[(&str, &str)]| otlp::Event {
        time_ns: 1,
        name: name.into(),
        attributes: kvs.iter().map(|(k, v)| (k.to_string(), s(v))).collect(),
    };
    // Claude Code's tool span, and Strands' tool result fed back to the model
    let mut claude_code = tool(
        7,
        &[
            ("tool_name", "Bash"),
            ("tool_input", "SECRET-13"),
            ("full_command", "SECRET-13"),
            ("error.message", "SECRET-14"),
        ],
    );
    claude_code.events.push(event(
        "tool.output",
        &[
            ("output", "SECRET-15"),
            ("diff", "SECRET-15"),
            ("bash_command", "SECRET-15"),
        ],
    ));
    let mut strands = tool(8, &[("gen_ai.tool.name", "lookup_order")]);
    strands.events.push(event(
        "gen_ai.choice",
        &[
            ("message", "SECRET-16"),
            ("tool.result", "SECRET-16"),
            ("finish_reason", "tool_use"),
        ],
    ));
    router
        .send(&[
            // the Vercel AI SDK's tool call
            tool(
                1,
                &[
                    ("ai.operationId", "ai.toolCall"),
                    ("ai.toolCall.name", "lookup_order"),
                    ("ai.toolCall.args", r#"{"order":"SECRET-1"}"#),
                    ("ai.toolCall.result", "SECRET-2"),
                ],
            ),
            // Pydantic AI's tool call and agent run
            tool(
                2,
                &[
                    ("gen_ai.tool.name", "lookup_order"),
                    ("tool_arguments", r#"{"order":"SECRET-3"}"#),
                    ("tool_response", "SECRET-4"),
                ],
            ),
            tool(
                3,
                &[
                    ("final_result", "SECRET-5"),
                    ("pydantic_ai.all_messages", "[\"SECRET-5\"]"),
                ],
            ),
            // OpenInference's tool span, OpenLLMetry's and Logfire's chat
            tool(
                4,
                &[
                    ("openinference.span.kind", "TOOL"),
                    ("tool.name", "lookup_order"),
                    ("tool.description", "SECRET-6"),
                    ("tool.parameters", r#"{"order":"SECRET-6"}"#),
                ],
            ),
            tool(
                5,
                &[
                    ("llm.request.functions.0.name", "SECRET-7"),
                    ("llm.request.functions.0.parameters", "SECRET-7"),
                ],
            ),
            tool(
                6,
                &[("request_data", "SECRET-8"), ("response_data", "SECRET-8")],
            ),
            failed,
            claude_code,
            strands,
        ])
        .await;
    wait_until("delivery", || safe.received() == 9).await;
    let got = safe.spans.lock().unwrap().clone();
    let all = format!("{got:?}");
    assert!(
        !all.contains("SECRET"),
        "content reached the destination: {all}"
    );
    for kept in [
        "lookup_order",
        "refund",
        "AI_InvalidToolArgumentsError",
        "Bash",
        "tool_use",
    ] {
        assert!(all.contains(kept), "{kept} is not content: {all}");
    }
    assert!(
        got.iter().any(|sp| sp.status_code == 2),
        "the failure stays"
    );
}

/// A destination's `map` rewrites the span into the dialect it reads, after the route's
/// transforms, for it alone; costs are enriched where the span states none.
#[tokio::test]
async fn a_destination_s_map_reshapes_spans_for_it_alone() {
    let (lf, plain) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}transforms:\n  priced: {{enrich: {{cost: true, tenant: acme, route: true}}, redact: {{patterns: [email]}}}}\nrouting:\n  routes:\n    - {{name: all, to: [lf, plain], transforms: [priced]}}\n",
            dest("lf", &lf, "    map: langfuse\n"),
            dest("plain", &plain, "")
        ))
    })
    .await;
    router
        .send(&[llm(1, "gpt-4o", "production", "mail me@x.io")])
        .await;
    wait_until("both", || lf.received() == 1 && plain.received() == 1).await;
    let (a, b) = (
        lf.spans.lock().unwrap()[0].clone(),
        plain.spans.lock().unwrap()[0].clone(),
    );
    assert_eq!(attr(&a, "langfuse.observation.type"), Some(s("generation")));
    assert_eq!(
        attr(&a, "langfuse.observation.model.name"),
        Some(s("gpt-4o"))
    );
    assert_eq!(
        attr(&a, "langfuse.observation.input"),
        Some(s(r#"[{"content":"mail [REDACTED]","role":"user"}]"#))
    );
    assert!(attr(&a, "gen_ai.input.messages").is_none());
    assert_eq!(attr(&a, "gen_ai.usage.cost"), Some(Value::Double(2.5)));
    assert_eq!(
        (attr(&a, "router.tenant"), attr(&a, "router.route")),
        (Some(s("acme")), Some(s("all")))
    );
    assert!(
        attr(&b, "langfuse.observation.type").is_none()
            && attr(&b, "gen_ai.input.messages").is_some()
    );
    assert_eq!(attr(&b, "gen_ai.usage.cost"), Some(Value::Double(2.5)));
}

/// `enrich.cost` bills cached input at the cache price, not as fresh input, whether the input count
/// holds it or not, and leaves a cost the span states alone. Langfuse gets the counts its own way:
/// the cached tokens beside the input, not in it.
#[tokio::test]
async fn enriched_cost_bills_cached_input_as_cached() {
    let d = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}transforms:\n  priced: {{enrich: {{cost: true}}}}\nrouting:\n  routes:\n    - {{name: all, to: [d], transforms: [priced]}}\n",
            dest("d", &d, "    map: langfuse\n")
        ))
    })
    .await;
    let read = |n: u8, tokens: i64| {
        let mut sp = llm(n, "claude-sonnet-4-5-20250929", "production", "hi");
        sp.attributes.push((
            "gen_ai.usage.cache_read.input_tokens".into(),
            Value::Int(tokens),
        ));
        sp
    };
    let mut stated = llm(2, "claude-sonnet-4-5", "production", "hi");
    stated
        .attributes
        .push(("gen_ai.usage.cost".into(), Value::Double(9.0)));
    // (the input count is 1M: 950k cached tokens are part of it, 2M cannot be)
    router
        .send(&[read(1, 950_000), stated, read(3, 2_000_000)])
        .await;
    wait_until("all three", || d.received() == 3).await;
    let usage: Vec<_> = (d.spans.lock().unwrap().iter())
        .filter_map(|sp| attr(sp, "langfuse.observation.usage_details"))
        .collect();
    for (input, read, total) in [
        (50_000, 950_000, 1_000_000),
        (1_000_000, 2_000_000, 3_000_000),
    ] {
        let want = s(&format!(
            r#"{{"input":{input},"input_cache_read":{read},"output":0,"total":{total}}}"#
        ));
        assert!(usage.contains(&want), "{want:?} in {usage:?}");
    }
    let mut costs: Vec<f64> = (d.spans.lock().unwrap().iter())
        .map(|sp| match attr(sp, "gen_ai.usage.cost") {
            Some(Value::Double(c)) => c,
            other => panic!("{other:?}"),
        })
        .collect();
    costs.sort_by(f64::total_cmp);
    assert!((costs[0] - 0.435).abs() < 1e-9, "{costs:?}");
    assert!((costs[1] - 3.6).abs() < 1e-9, "{costs:?}");
    assert_eq!(costs[2], 9.0);
}

/// An agent's trace keeps its tool calls through a `map`: the calls the model made, the results
/// it was given and what each tool ran with, under the names Phoenix and Langfuse read. An agent's
/// state beside its messages, which those have no name for, stays under its own.
#[tokio::test]
async fn a_mapped_trace_keeps_its_tool_calls() {
    let (oi, lf) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  routes:\n    - {{name: all, to: [oi, lf]}}\n",
            dest("oi", &oi, "    map: openinference\n"),
            dest("lf", &lf, "    map: langfuse\n")
        ))
    })
    .await;
    let export =
        include_bytes!("../../../router/tests/fixtures/conventions/vercel_ai_tool_calls.json");
    let mut trace = otlp::decode_json::<Span>(export).unwrap().records;
    let state = r#"{"messages":[{"role":"user","content":"hi"}],"user_info":"EXTRA"}"#;
    trace.push(llm(1, "gpt-4o", "production", "hi"));
    trace[5].attributes = vec![
        ("gen_ai.operation.name".into(), s("invoke_agent")),
        ("input.value".into(), s(state)),
    ];
    // (an id that reads as a number, in the message event older SDKs send)
    trace.push(llm(2, "gpt-4o", "production", "hi"));
    trace[6].attributes = vec![("gen_ai.operation.name".into(), s("chat"))];
    trace[6].events = vec![otlp::Event {
        name: "gen_ai.tool.message".into(),
        attributes: vec![("id".into(), s("0e0")), ("content".into(), s("late"))],
        ..Default::default()
    }];
    router.send(&trace).await;
    wait_until("both", || oi.received() == 7 && lf.received() == 7).await;
    // (each text with the tool span's or the model call's attribute that must hold it)
    let held = |d: &Destination, k: &str, text: &str| {
        let spans = d.spans.lock().unwrap();
        let found = spans
            .iter()
            .any(|sp| matches!(attr(sp, k), Some(Value::Str(v)) if v.contains(text)));
        assert!(found, "no {k} with {text}");
    };
    let (args, result) = (
        r#"{"order_id":"A-17"}"#,
        r#"{"status":"packed","carrier":"DHL"}"#,
    );
    let call = "llm.output_messages.0.message.tool_calls.0.tool_call";
    held(&oi, &format!("{call}.id"), "call_1");
    held(&oi, &format!("{call}.function.name"), "order_status");
    held(&oi, &format!("{call}.function.arguments"), args);
    held(&oi, "llm.input_messages.3.message.tool_call_id", "call_1");
    held(&oi, "llm.input_messages.3.message.content", "packed");
    held(&oi, "input.value", args);
    held(&oi, "output.value", result);
    let called =
        r#""function":{"arguments":"{\"order_id\":\"A-17\"}","name":"order_status"},"id":"call_1""#;
    held(&lf, "langfuse.observation.output", called);
    held(&lf, "langfuse.observation.input", called);
    held(
        &lf,
        "langfuse.observation.input",
        r#""role":"tool","tool_call_id":"call_1""#,
    );
    held(&lf, "langfuse.observation.input", args);
    held(&lf, "langfuse.observation.output", result);
    held(&lf, "input.value", state);
    held(&oi, "llm.input_messages.0.message.tool_call_id", "0e0");
    held(&lf, "langfuse.observation.input", r#""tool_call_id":"0e0""#);
}

/// `genai_only` and a spent budget drop spans, and every drop is counted (`filtered`).
#[tokio::test]
async fn filtered_and_over_budget_spans_are_counted() {
    let (g, capped) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  routes:\n    - {{name: genai, to: [g]}}\n    - {{name: capped, budget: {{cost_usd_per_day: 2.0}}, to: [capped]}}\n",
            dest("g", &g, "    map: genai_only\n"),
            dest("capped", &capped, "")
        ))
    })
    .await;
    let health = Span {
        trace_id: [9; 16],
        span_id: [9; 8],
        name: "GET /health".into(),
        ..Span::default()
    };
    router
        .send(&[
            llm(1, "gpt-4o", "p", "a"),
            llm(2, "gpt-4o", "p", "b"),
            health,
        ])
        .await;
    // (one call is 2.5 USD: the first spends the day's 2.0, the other two are over it)
    router
        .wait_metric(
            "router_spans_total{destination=\"g\",outcome=\"delivered\"}",
            2,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"g\",outcome=\"filtered\"}",
            1,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"capped\",outcome=\"delivered\"}",
            1,
        )
        .await;
    router
        .wait_metric(
            "router_spans_total{destination=\"capped\",outcome=\"filtered\"}",
            2,
        )
        .await;
    assert_eq!((g.received(), capped.received()), (2, 1));
}

/// An A/B split gives each trace to exactly one of two destinations, and a conversation
/// stays whole under `per_session`.
#[tokio::test]
async fn an_ab_split_is_disjoint_and_a_session_stays_whole() {
    let (a, b, kept) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}{}routing:\n  routes:\n    - {{name: a, sample: {{rate: 0.5, salt: exp1}}, to: [a]}}\n    - {{name: b, sample: {{rate: 0.5, salt: exp1, offset: 0.5}}, to: [b]}}\n    - {{name: sessions, sample: {{mode: per_session, rate: 0.5}}, to: [kept]}}\n",
            dest("a", &a, ""),
            dest("b", &b, ""),
            dest("kept", &kept, "")
        ))
    })
    .await;
    let mut spans = vec![];
    for t in 0..40u8 {
        let mut sp = llm(t + 1, "gpt-4o", "p", "x");
        // (three traces of each of ten conversations)
        sp.attributes
            .push(("session.id".into(), s(&format!("conv-{}", t % 10))));
        spans.push(sp);
    }
    router.send(&spans).await;
    router
        .wait_metrics_contain(&[
            "destination=\"a\",outcome=\"sampled_out\"",
            "destination=\"kept\",outcome=\"sampled_out\"",
        ])
        .await;
    wait_until("the split", || a.received() + b.received() == 40).await;
    let ids = |d: &Destination| {
        d.spans
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.trace_id[0])
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert!(ids(&a).is_disjoint(&ids(&b)) && !ids(&a).is_empty() && !ids(&b).is_empty());
    let conv = |sp: &Span| attr(sp, "session.id");
    let kept_conv: std::collections::BTreeSet<String> = kept
        .spans
        .lock()
        .unwrap()
        .iter()
        .filter_map(|sp| match conv(sp) {
            Some(Value::Str(c)) => Some(c),
            _ => None,
        })
        .collect();
    let per_conv: Vec<usize> = kept_conv
        .iter()
        .map(|c| {
            kept.spans
                .lock()
                .unwrap()
                .iter()
                .filter(|sp| conv(sp) == Some(s(c)))
                .count()
        })
        .collect();
    assert!(
        per_conv.iter().all(|n| *n == 4),
        "a kept conversation is whole: {per_conv:?}"
    );
    assert!(
        !kept_conv.is_empty() && kept_conv.len() < 10,
        "{kept_conv:?}"
    );
}

/// A config that would hash with two keys for one destination, or that asks for what is not
/// built, stops the router before it listens, saying why.
#[test]
fn routing_configs_that_would_not_hold_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let dests = "destinations: {a: {url: 'https://x.example.com'}}\n";
    for (bad, why) in [
        (
            "transforms: {h1: {redact: {patterns: [email], with: hash, key: k1}}, h2: {redact: {patterns: [phone], with: hash, key: k2}}}\nrouting: {routes: [{name: r, to: [a], transforms: [h1, h2]}]}",
            "different keys",
        ),
        ("routing: {trace_scope: trace}", "trace_scope"),
        (
            "routing: {routes: [{name: r, to: [a], when: {model: {regex: '('}}}]}",
            "regex",
        ),
        (
            "routing: {routes: [{name: r, to: [a], sample: {mode: reservoir}}]}",
            "sample.traces",
        ),
        (
            "routing: {routes: [{name: r, to: [a], when: {genai.nope: 1}}]}",
            "genai.nope",
        ),
        (
            "transforms: {e: {encrypt: {fields: [a], key: short}}}",
            "encrypt.key",
        ),
        (
            "destinations: {b: {url: 'https://x.example.com', map: datadog}}",
            "unknown variant `datadog`",
        ),
    ] {
        let text = if bad.starts_with("destinations") {
            bad.to_string()
        } else {
            format!("{dests}{bad}")
        };
        let path = write(dir.path(), "bad.yaml", &text);
        let out = binary()
            .args(["check", "--config"])
            .arg(&path)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(2), "{bad}\n{said}");
        assert!(said.contains(why), "{bad}: wanted {why:?} in\n{said}");
    }
}

/// A budget counts USD, fractions included: three spans of 0.0000005 USD pass a 0.000001 USD
/// limit after two, so the third is filtered (whole-microdollar rounding would have lost them).
#[tokio::test]
async fn fractional_costs_spend_the_budget() {
    let a = Destination::start(Answer::Ok).await;
    let router=Router::spawn(|p|p.config(&format!("destinations:\n{}routing:\n  routes:\n    - {{name: limited, budget: {{cost_usd_per_day: 0.000001}}, to: [a]}}\n",dest("a",&a,"")))).await;
    let mut s = span(1, "tiny");
    s.attributes
        .push(("gen_ai.usage.cost".into(), Value::Double(0.0000005)));
    router.send(&[s.clone(), s.clone(), s]).await;
    assert_eq!(
        router
            .metric("router_spans_total{destination=\"a\",outcome=\"filtered\"}")
            .await,
        Some(1)
    );
}

#[tokio::test]
async fn sampler_warns_once_when_decisions_stop_fitting() {
    let a = Destination::start(Answer::Ok).await;
    let r=Router::spawn(|p|p.config(&format!("destinations:\n{}routing:\n  routes:\n    - {{name: limited, sample: {{mode: reservoir, traces: 1}}, to: [a]}}\n",dest("a",&a,"")))).await;
    for batch in 0..65u128 {
        let spans: Vec<_> = (1..=1024)
            .map(|i| Span {
                trace_id: (batch * 1024 + i).to_be_bytes(),
                span_id: [1; 8],
                ..Default::default()
            })
            .collect();
        assert_eq!(r.send(&spans).await.status(), 200);
    }
    assert_eq!(r.log().matches("sampler decision cache full").count(), 1);
}

/// Claude Code's own trace export (`docs/sources.md`) routes by what its spans say: the tool it ran
/// and the tokens a request used.
#[tokio::test]
async fn claude_codes_traces_route_by_tool_and_tokens() {
    let (tools, big) = (
        Destination::start(Answer::Ok).await,
        Destination::start(Answer::Ok).await,
    );
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}routing:\n  routes:\n    - {{name: tools, when: {{genai.tool_name: Bash}}, to: [tools]}}\n    - {{name: big, when: {{genai.input_tokens: {{gt: 900}}}}, to: [big]}}\n",
            dest("tools", &tools, ""),
            dest("big", &big, ""),
        ))
    })
    .await;
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../router/tests/fixtures/conventions/claude_code.json"
    );
    let r = router
        .post("application/json", std::fs::read(path).unwrap())
        .await;
    assert_eq!(r.status(), 200);
    let names = |d: &Destination| -> Vec<String> {
        d.spans
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.name.clone())
            .collect()
    };
    wait_until("both routes", || {
        tools.received() == 1 && big.received() == 2
    })
    .await;
    assert_eq!(names(&tools), ["claude_code.tool"]);
    assert_eq!(names(&big), ["claude_code.llm_request"; 2]);
}

/// What a destination's own routes hide from it stays hidden when it takes another's spans: a
/// failover and a dead letter get the prompt only if their own routes would let it through.
#[tokio::test]
async fn a_failover_and_a_dead_letter_keep_their_own_redaction() {
    let primary = Destination::start(Answer::Status(503)).await;
    let refusing = Destination::start(Answer::Status(400)).await;
    let bare = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| {
        p.config(&format!(
            "destinations:\n{}{}{}transforms:\n  bare: {{redact: {{content: drop, attributes: [team]}}, set: {{env: prod}}}}\nrouting:\n  routes:\n    - {{name: whole, to: [primary, refusing]}}\n    - {{name: bare, to: [bare], transforms: [bare], when: {{environment: staging}}}}\n",
            dest("primary", &primary, "    failover: [bare]\n    breaker: {failures: 1, cooldown: 60s}\n"),
            dest("refusing", &refusing, "    dead_letter: bare\n"),
            dest("bare", &bare, "")
        ))
    })
    .await;
    let mut sp = llm(1, "gpt-4o", "production", "PROMPT");
    sp.attributes.push(("team".into(), s("search")));
    router.send(&[sp]).await;
    wait_until("both copies", || bare.received() == 2).await;
    for got in bare.spans.lock().unwrap().iter() {
        assert!(!format!("{got:?}").contains("PROMPT"), "{got:?}");
        assert_eq!(attr(got, "team"), None);
        assert_eq!(attr(got, "gen_ai.request.model"), Some(s("gpt-4o")));
        assert_eq!(attr(got, "env"), None, "only what hides");
    }
}

/// Why: `rename` and `map` move a value to a new name, so a destination that hides it by the name it
/// came with was sent it all the same when it stood in for one that renames or maps.
#[tokio::test]
async fn a_dead_letter_hides_what_the_failing_destination_renamed_or_mapped() {
    let cases = [
        (
            "map: langfuse",
            "langfuse.trace.name",
            "",
            "user_identity: drop",
            vec!["user"],
        ),
        (
            "map: langfuse",
            "langfuse.trace.name",
            "",
            "redact: {attributes: [user.id, gen_ai.conversation.id, gen_ai.input.messages]}",
            vec!["user", "conversation", "prompt"],
        ),
        (
            "map: openinference",
            "llm.model_name",
            "",
            "user_identity: drop, encrypt: {fields: [gen_ai.input.messages, gen_ai.conversation.id], key: AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=}",
            vec!["user", "conversation", "prompt"],
        ),
        (
            "",
            "gen_ai.request.model",
            "rename: {gen_ai.input.messages: question, team: squad, note: gen_ai.prompt}",
            "user_identity: drop, redact: {content: drop, attributes: [team, gen_ai.conversation.id]}",
            vec!["user", "conversation", "prompt", "team", "note"],
        ),
    ];
    for (map, made, shape, hides, gone) in cases {
        let refusing = Destination::start(Answer::Status(400)).await;
        let passing = Destination::start(Answer::Status(400)).await;
        let bare = Destination::start(Answer::Ok).await;
        let router = Router::spawn(|p| {
            p.config(&format!(
                "destinations:\n{}{}{}transforms:\n  shape: {{{shape}}}\n  bare: {{{hides}}}\n  tagged: {{redact: {{attributes: [secret.tag]}}}}\nrouting:\n  routes:\n    - {{name: whole, to: [refusing], transforms: [shape]}}\n    - {{name: tagged, to: [passing], transforms: [tagged], when: {{environment: staging}}}}\n    - {{name: bare, to: [bare], transforms: [bare], when: {{environment: staging}}}}\n",
                dest("refusing", &refusing, &format!("    dead_letter: passing\n    {map}\n")),
                dest("passing", &passing, "    dead_letter: bare\n"),
                dest("bare", &bare, "")
            ))
        })
        .await;
        let mut sp = llm(1, "gpt-4o", "production", "SECRET prompt");
        for (k, v) in [
            ("user.id", "SECRET user"),
            ("gen_ai.conversation.id", "SECRET conversation"),
            ("team", "SECRET team"),
            ("note", "SECRET note"),
            ("secret.tag", "SECRET tag"),
        ] {
            sp.attributes.push((k.into(), s(v)));
        }
        router.send(&[sp]).await;
        wait_until("the dead letter", || bare.received() == 1).await;
        let got = format!("{:?}", bare.spans.lock().unwrap()[0]);
        assert!(
            got.contains(made),
            "still as the failing one sends it: {got}"
        );
        for said in gone.iter().chain(&["tag"]) {
            assert!(!got.contains(&format!("SECRET {said}")), "{said}: {got}");
        }
    }
}
