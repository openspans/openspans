//! The router reads a span `derive` made as it reads an instrumented agent's: its tokens, model,
//! conversation and tool name, and a price for it.
use router::cost::Prices;
use router::normalize::GenAi;
use serde_json::json;

fn sse(events: &[serde_json::Value]) -> String {
    events.iter().map(|d| format!("data: {d}\n\n")).collect()
}

#[test]
fn a_derived_call_and_its_tool_read_as_an_instrumented_agent_s() {
    let req = json!({"model": "claude-sonnet-4-5", "messages": [
        {"role": "user", "content": "ls"},
        {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "bash", "input": {}}]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "a"}]}
    ]})
    .to_string();
    let body = sse(&[
        json!({"type": "message_start", "message": {"id": "m", "model": "claude-sonnet-4-5", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "output_tokens": 1}}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
    ]);
    let c = derive::Call {
        upstream: "anthropic",
        path: "/v1/messages",
        request: req.as_bytes(),
        status: 200,
        body: body.as_bytes(),
        session: "claude-1",
        call: "c1",
        key: b"k",
        done: true,
        ..Default::default()
    };
    let spans = derive::call(&c);
    let g = GenAi::of(&spans[0], Some(Prices::builtin()));
    assert_eq!(g.operation.as_deref(), Some("chat"));
    assert_eq!(g.provider.as_deref(), Some("anthropic"));
    assert_eq!(g.request_model.as_deref(), Some("claude-sonnet-4-5"));
    assert_eq!(g.input_tokens, Some(100.0));
    assert_eq!(g.output_tokens, Some(7.0));
    assert_eq!(g.conversation_id.as_deref(), Some("claude-1"));
    assert!(
        g.cost_usd.is_some_and(|c| c > 0.0),
        "priced: {:?}",
        g.cost_usd
    );
    assert!(!g.error);
    let t = GenAi::of(&spans[1], None);
    assert_eq!(t.operation.as_deref(), Some("execute_tool"));
    assert_eq!(t.tool_name.as_deref(), Some("bash"));
}
