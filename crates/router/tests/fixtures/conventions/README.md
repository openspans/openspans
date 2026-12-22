# Captured SDK convention exports

These OTLP/JSON exports were captured by instrumenting an SDK call against a local stub
OpenAI-compatible endpoint and exporting from the SDK's own OpenTelemetry exporter (no vendor
account or real model API was used), on 2026-12-17 (the `*_tools.json` ones on 2026-12-21) unless the row says otherwise. Each test in
`tests/conventions.rs` reads them as real SDK output; the payloads are real instrumentation output,
except that `genai_legacy_events.json` pairs the real trace span with the same SDK call's real
log-event payloads in `events` (see below).

| Fixture | SDK / package | Capture notes |
|---|---|---|
| `genai_1_37.json` | `opentelemetry-instrumentation-openai-v2==2.4b0`, `opentelemetry-util-genai==0.4b0`, `opentelemetry-sdk==1.39.0` | `OTEL_SEMCONV_STABILITY_OPT_IN=genai_latest_experimental`, `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY` |
| `genai_legacy_events.json` | `opentelemetry-instrumentation-openai-v2==2.3b0`, `opentelemetry-sdk==1.37.0` | content capture on; this SDK version emits the legacy gen_ai events as OTLP log records with the span's trace/span ids. The capture's real trace span is paired with those captured log-event bodies in its `events` array (no values changed). |
| `openinference.json` | `openinference-instrumentation-openai==0.1.80` | `using_session("conv-oi")`, `using_tags(["checkout", "beta"])` |
| `openllmetry.json` | `opentelemetry-instrumentation-openai==0.40.14` (OpenLLMetry), `opentelemetry-sdk==1.29.0` | model call only |
| `langfuse.json` | `langfuse==3.15.0` | `start_as_current_observation(as_type="generation")` + `update_current_trace` |
| `pydantic_ai.json` | `pydantic-ai-slim==2.82.0`, `OpenAIChatModel` | `InstrumentationSettings(version=5)`; the agent run and model-call spans are both in the real export (the test reads the model-call span) |
| `vercel_ai.json` | `ai==5.0.300`, `@ai-sdk/openai==2.0.146`, `@opentelemetry/sdk-trace-node==2.0.0` | `generateText` with telemetry `functionId: support`, metadata `sessionId: conv-ai`; parent and `doGenerate` spans are both in the real export |
| `vercel_ai_tools.json` | as `vercel_ai.json`, captured 2026-12-21 | two `generateText` runs with a `lookup_order` tool and `stopWhen: stepCountIs(2)`: one whose tool returns, one whose tool throws (the `ai.toolCall` span's exception and status) |
| `pydantic_ai_tools.json` | `pydantic-ai-slim==2.82.0`, `opentelemetry-sdk==1.46.2`, captured 2026-12-21 | `Instrumentation(settings=InstrumentationSettings(version=5))`, the same two runs: one whose tool returns, one whose tool raises `ValueError` (the tool span's and the agent run's exception and status) |
| `openinference_tools.json` | `openinference-instrumentation-openai==0.1.80`, `openinference-instrumentation==0.1.86`, captured 2026-12-21 | the same two runs by hand with the OpenAI client: an `agent` span, the model calls, and the `@tracer.tool` span, which returns once and raises once |
| `pi.json` | `@leocavalcante/pi-otel==0.2.0` (its resource reports `telemetry.sdk.version=0.1.2`, as the package does) | `codingObserver()` agent/model/tool lifecycle events with `responseModels`; two real export batches were merged and the extension's `pi.otel.lifecycle` spans kept in the capture (the test filters `pi.coding.*` runs; Durable spans are covered by normalize's unit tests) |
| `claude_code.json`, `claude_code_logs.json` | Claude Code 2.1.354 | captured on 2026-12-21 against a local stub of the Anthropic API: one session that reads a file about an invented customer. The spans and log records of the same run, with `CLAUDE_CODE_ENABLE_TELEMETRY=1 CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 OTEL_TRACES_EXPORTER=otlp OTEL_LOGS_EXPORTER=otlp OTEL_LOG_USER_PROMPTS=1 OTEL_LOG_TOOL_DETAILS=1 OTEL_LOG_TOOL_CONTENT=1` |

The `*_tools.json` captures ran against a stub model that calls `lookup_order` for the order number
in the prompt (`ORD-7731` is found, `ORD-0000` raises "not found"), then answers from the tool's
result. Their stack traces had the capture directory replaced by `/app/`; no other value was changed.

The `*_tool_calls.json` fixtures are one conversation with two tool calls, captured the same way on
2026-12-21 (the stub asks for `order_status` and `delivery_date`, then answers). A run's export
batches were merged into one; no value was changed.

| Fixture | SDK / package | Capture notes |
|---|---|---|
| `genai_1_37_tool_calls.json` | as `genai_1_37.json`, `openai==1.109.1` | `OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental`; two model calls |
| `openinference_tool_calls.json` | as `openinference.json`, `openai==3.74.1`, `opentelemetry-sdk==1.46.2` | two model calls |
| `openllmetry_tool_calls.json` | as `openllmetry.json`, `openai==1.109.1` | two model calls |
| `pydantic_ai_tool_calls.json` | as `pydantic_ai.json`, `openai==3.74.1`, `opentelemetry-sdk==1.46.2` | an agent with two `tool_plain` tools; the run, two model calls and two tool spans |
| `vercel_ai_tool_calls.json` | as `vercel_ai.json` | `stopWhen: stepCountIs(3)`; the run, two model calls and two `ai.toolCall` spans |

To recapture, install the listed package versions in a throwaway environment, point the SDK's
OTLP/HTTP exporter at a local capture server, and call the API as noted. Keep the resource
(`service.name`, `deployment.environment`) and span attributes as the SDK sends them.
