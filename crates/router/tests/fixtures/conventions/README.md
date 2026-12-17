# Captured SDK convention exports

These OTLP/JSON exports were captured on 2026-12-17 by instrumenting an SDK call against a local
stub OpenAI-compatible endpoint and exporting from the SDK's own OpenTelemetry exporter (no vendor
account or real model API was used). Each test in `tests/conventions.rs` reads them as real SDK
output; the payloads are real instrumentation output, except that `genai_legacy_events.json` pairs
the real trace span with the same SDK call's real log-event payloads in `events` (see below).

| Fixture | SDK / package | Capture notes |
|---|---|---|
| `genai_1_37.json` | `opentelemetry-instrumentation-openai-v2==2.4b0`, `opentelemetry-util-genai==0.4b0`, `opentelemetry-sdk==1.39.0` | `OTEL_SEMCONV_STABILITY_OPT_IN=genai_latest_experimental`, `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY` |
| `genai_legacy_events.json` | `opentelemetry-instrumentation-openai-v2==2.3b0`, `opentelemetry-sdk==1.37.0` | content capture on; this SDK version emits the legacy gen_ai events as OTLP log records with the span's trace/span ids. The capture's real trace span is paired with those captured log-event bodies in its `events` array (no values changed). |
| `openinference.json` | `openinference-instrumentation-openai==0.1.80` | `using_session("conv-oi")`, `using_tags(["checkout", "beta"])` |
| `openllmetry.json` | `opentelemetry-instrumentation-openai==0.40.14` (OpenLLMetry), `opentelemetry-sdk==1.29.0` | model call only |
| `langfuse.json` | `langfuse==3.15.0` | `start_as_current_observation(as_type="generation")` + `update_current_trace` |
| `pydantic_ai.json` | `pydantic-ai-slim==2.82.0`, `OpenAIChatModel` | `InstrumentationSettings(version=5)`; the agent run and model-call spans are both in the real export (the test reads the model-call span) |
| `vercel_ai.json` | `ai==5.0.300`, `@ai-sdk/openai==2.0.146`, `@opentelemetry/sdk-trace-node==2.0.0` | `generateText` with telemetry `functionId: support`, metadata `sessionId: conv-ai`; parent and `doGenerate` spans are both in the real export |
| `pi.json` | `@leocavalcante/pi-otel==0.2.0` (its resource reports `telemetry.sdk.version=0.1.2`, as the package does) | `codingObserver()` agent/model/tool lifecycle events with `responseModels`; two real export batches were merged and the extension's `pi.otel.lifecycle` spans kept in the capture (the test filters `pi.coding.*` runs; Durable spans are covered by normalize's unit tests) |

To recapture, install the listed package versions in a throwaway environment, point the SDK's
OTLP/HTTP exporter at a local capture server, and call the API as noted. Keep the resource
(`service.name`, `deployment.environment`) and span attributes as the SDK sends them.
