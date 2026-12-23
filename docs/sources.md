# Sources: pointing your tools at the router

Every snippet below sends to a router at `openspans` (inside a cluster or compose network);
on a laptop use `127.0.0.1`. The router takes OTLP/HTTP on `:4318`, OTLP/gRPC on `:4317` (cleartext)
and gateway JSON logs on `:4318/ingest/{format}`. Content capture is off by default in most
SDKs: each entry shows the flag that turns it on. Settings marked *(unverified)* were not
confirmed against the tool's own docs: check them before relying on them.

## Rules that apply everywhere

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf        # or grpc, with :4317
# when the router has ingest.auth or OPENSPANS_KEY (the quick start always does; operations.md):
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20<key>"
```

1. **Prompts need a flag.** The GenAI instrumentation standard is
   `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true` (`span_only`, `event_only` or
   `span_and_event` in newer SDKs). Tools that put prompts in log records also need
   `OTEL_LOGS_EXPORTER=otlp`; the router takes `/v1/logs` and forwards it to destinations with
   `logs: true`.
2. **Truncation.** Tools that cut attributes (Claude Code at 60 KB, Qwen Code at 1 MiB, VS Code
   Copilot by `maxAttributeSizeChars`) show how to raise the cap. The router's own bound is
   `limits.max_request_bytes` (default 16 MiB per request, as sent and inflated).
3. **Vendor keys at the exporter.** To send a vendor's key from the exporter and keep none in
   the router, list its header in `ingest.passthrough_headers` and set it in
   `OTEL_EXPORTER_OTLP_HEADERS`. The router sends it on to every destination with those spans.
4. **Managed gateways** (OpenRouter, Cloudflare, Vercel) export from their own network: put the
   router behind TLS on a reachable host, and turn on `ingest.auth`.
5. **Which destination gets what** is the router's routing, not the source's: see [routing.md](routing.md).

## LLM gateways

### LiteLLM proxy

Payload logs, with messages and response (one entry per request):

```yaml
litellm_settings:
  callbacks: ["router"]
callback_settings:
  router:
    callback_type: generic_api
    endpoint: http://openspans:4318/ingest/litellm
    headers: { Authorization: "Bearer <key>" }   # with ingest.auth
    log_format: single        # or json_array (the default): both are read
```

Or its OpenTelemetry callback (prompts are on by default):

```yaml
litellm_settings:
  callbacks: ["otel"]
```
```bash
export OTEL_EXPORTER=otlp_http OTEL_ENDPOINT=http://openspans:4318
```

### Kong AI Gateway

Log the `ai-proxy` payloads and ship each entry with `http-log`:

```yaml
plugins:
  - name: ai-proxy
    config:
      max_request_body_size: 16777216       # default 1 MiB
      logging: { log_payloads: true, log_statistics: true }
  - name: http-log
    config:
      http_endpoint: http://openspans:4318/ingest/kong
      content_type: application/json
```

### Apache APISIX

APISIX's `opentelemetry` plugin sends OTLP/HTTP (prompt content *(unverified)*):

```yaml
plugin_attr:
  opentelemetry:
    collector: { address: openspans:4318, request_timeout: 3 }
```

### Bifrost

```json
{ "plugins": [ { "enabled": true, "name": "otel", "config": {
    "service_name": "bifrost", "collector_url": "http://openspans:4318",
    "trace_type": "genai_extension", "protocol": "http" } } ] }
```

### TensorZero *(unverified)*

```toml
[gateway]
export.otlp.traces.enabled = true
```
```bash
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://openspans:4317
```

### agentgateway

```yaml
frontendPolicies:
  tracing:
    host: openspans:4317         # gRPC by default
    randomSampling: true
    attributes:
      llm.prompt: 'llm.prompt'       # CEL; the prompt is not in spans by default
      llm.completion: 'llm.completion'
```

### Envoy AI Gateway

```yaml
extProc:
  extraEnvVars:
    - name: OTEL_EXPORTER_OTLP_ENDPOINT
      value: http://openspans:4317
    - name: OTEL_METRICS_EXPORTER
      value: none
```

### OpenRouter (Broadcast)

In OpenRouter's Broadcast settings add a webhook destination with the URL
`https://router.example.com/ingest/openrouter` and, with `ingest.auth`, an `Authorization`
header. The payload is OTLP JSON and is read as such. The router must be reachable from the
internet (rule 4).

### untrace (moving over)

Point untrace's webhook payload (`TracePayload`: `id`, `timestamp`, `service`, `trace`) at
`http://openspans:4318/ingest/untrace`. The routes you had become `routing.routes`
([routing.md](routing.md#coming-from-untrace)); `openspans test` replays a span against them.

### Any other gateway's JSON

`POST` a JSON object (or an array) to `/ingest/generic` and map its fields in
`ingest.json_logs.generic.fields` ([operations.md](operations.md#receivers)).

## Coding agents

### Claude Code

```bash
export CLAUDE_CODE_ENABLE_TELEMETRY=1
export CLAUDE_CODE_ENHANCED_TELEMETRY_BETA=1 OTEL_TRACES_EXPORTER=otlp
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
claude
```

Each turn is a trace: a span per model request (model, tokens, cached tokens) and per tool call (its
name, time and outcome). No prompt, reply, command or file content is in it until you ask for it:

| To also send | Set |
|---|---|
| your prompts (the replies too, in the log events below) | `OTEL_LOG_USER_PROMPTS=1` |
| tool inputs, Bash commands included | `OTEL_LOG_TOOL_DETAILS=1` |
| tool output, such as the files it read | `OTEL_LOG_TOOL_CONTENT=1` |
| every request and response whole, as log records | `OTEL_LOG_RAW_API_BODIES=1` |

Content is cut at 60 KB; `CLAUDE_CODE_OTEL_CONTENT_MAX_LENGTH` moves the cap. For its events as log
records, add `OTEL_LOGS_EXPORTER=otlp` and give a destination `logs: true`. Its metrics are not
routed: leave `OTEL_METRICS_EXPORTER` unset, or set `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` to your
metrics backend.

What tools printed has credentials in it: for a destination you share, redact at least `api_key`,
`private_key`, `secret` and `url_password` ([routing.md](routing.md#pii-patterns)).

### Claude Agent SDK

```python
from claude_agent_sdk import ClaudeAgentOptions
otel = {"CLAUDE_CODE_ENABLE_TELEMETRY": "1", "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA": "1",
        "OTEL_TRACES_EXPORTER": "otlp", "OTEL_EXPORTER_OTLP_PROTOCOL": "http/protobuf",
        "OTEL_EXPORTER_OTLP_ENDPOINT": "http://127.0.0.1:4318"}
options = ClaudeAgentOptions(env=otel)   # merged onto os.environ
```

The same variables as Claude Code turn content on.

### Gemini CLI

gRPC to `:4317` by default; prompts are on by default. In `.gemini/settings.json`:

```json
{ "telemetry": { "enabled": true, "target": "local", "otlpEndpoint": "http://127.0.0.1:4317",
                 "otlpProtocol": "grpc", "logPrompts": true, "traces": true } }
```

### Qwen Code

```json
{ "telemetry": { "enabled": true, "otlpEndpoint": "http://127.0.0.1:4317", "otlpProtocol": "grpc",
                 "logPrompts": true, "includeSensitiveSpanAttributes": true,
                 "sensitiveSpanAttributeMaxLength": 67108864 } }
```

### GitHub Copilot CLI

OTLP/HTTP only; content capture is opt-in:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_CONTENT=SPAN_ONLY
```

### VS Code Copilot

```json
{ "github.copilot.chat.otel.enabled": true,
  "github.copilot.chat.otel.exporterType": "otlp-http",
  "github.copilot.chat.otel.otlpEndpoint": "http://127.0.0.1:4318",
  "github.copilot.chat.otel.captureContent": true,
  "github.copilot.chat.otel.maxAttributeSizeChars": 0 }
```

### Goose

Reads the standard variables and appends `/v1/traces` itself:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true
```

### Codex CLI

Prompts and replies only. In `~/.codex/config.toml`:

```toml
[otel]
log_user_prompt = true
log_agent_responses = true
exporter = { otlp-http = { endpoint = "http://127.0.0.1:4318/v1/logs", protocol = "binary" } }
```

### OpenHands

In the Docker web app pass these through `OH_AGENT_SERVER_ENV` (the app container does not
forward them):

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_TRACES_PROTOCOL=http/protobuf
```

### OpenCode

The CLI exports OTLP/HTTP whenever the endpoint is set (prompt content *(unverified)*):

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
```

### Pi

Pi (`@earendil-works/pi-coding-agent`) does not export OTLP itself. Two community packages do. They
run code inside your agent: review them before installing.

**`@leocavalcante/pi-otel`** reads the standard variables and appends `/v1/traces` itself. It sends
OTLP/JSON, metadata only: no content, and no switch to send any. Spans: `pi.coding.run`,
`pi.coding.model`, `pi.coding.tool`.

```bash
pi install npm:@leocavalcante/pi-otel
export OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
export OTEL_SERVICE_NAME=pi-coding-agent   # the default
pi
```

Tokens (`pi.ai.tokens`) and cost (`pi.ai.cost`) are metrics only, and the router answers 404 to
`/v1/metrics`. Point `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` at a collector or a metrics backend you
own. Its completion logs go to `/v1/logs`.

**`@runtypelabs/pi-otel`** writes GenAI semconv spans (`invoke_agent`, `chat`, `execute_tool`), with
`gen_ai.conversation.id` and `pi.runtime`. Content (`gen_ai.input.messages`, `gen_ai.output.messages`,
tool arguments and results) is off until `RUNTYPE_CAPTURE_CONTENT=true`. The extension requires
`RUNTYPE_API_KEY` and `RUNTYPE_AGENT_ID`: set dummy values when you do not also send to Runtype.

```bash
pi install npm:@runtypelabs/pi-otel
export RUNTYPE_OTLP_URL=http://127.0.0.1:4318/v1/traces
export RUNTYPE_API_KEY=unused RUNTYPE_AGENT_ID=pi
export RUNTYPE_CAPTURE_CONTENT=true
```

Which header carries the API key is *(unverified)*: with router ingest auth enabled, it is not
known to match the header the router checks.

### Pi Durable

Pi Durable (`@earendil-works/pi-durable`) is Pi's crash-safe harness. A *run* is an input or
continue submission until its final answer. With `@leocavalcante/pi-otel`:

```ts
import { createPiOtel } from '@leocavalcante/pi-otel';
const otel = createPiOtel({ serviceName: 'my-agent' });
const harness = await Harness.open(storage, { models, registry, telemetry: otel.telemetry }, context);
await otel.observeDurable(harness, context);
// on shutdown: await harness.close(context); await otel.shutdown();
```

The harness's own spans flow through the same exporter: `pi.durable.submit` and `pi.durable.phase`.
They carry IDs and control metadata, never content.

With `@runtypelabs/pi-otel`, call it right after `Harness.open`. Content is on by default here;
`content: false` turns it off. The API key header is *(unverified)*, as above.

```ts
import { observePiDurable } from '@runtypelabs/pi-otel/durable';
const observer = observePiDurable(harness, { agentId, apiKey, harnessId, endpoint: 'http://openspans:4318/v1/traces' });
await observer.recover(ctx); /* … */ await observer.flush(); observer.dispose();
```

## Personal agents and runtimes

### OpenClaw

```bash
openclaw plugins install @openclaw/diagnostics-otel
openclaw plugins enable diagnostics-otel
```
```json5
// ~/.openclaw/openclaw.json
{ diagnostics: { enabled: true, otel: {
    enabled: true, endpoint: "http://127.0.0.1:4318", protocol: "http/protobuf",
    serviceName: "openclaw", traces: true,
    logs: true,            // off by default
    captureContent: true,  // off by default: without it, spans carry no prompts
} } }
```

### Hermes Agent (through NeMo Relay)

In `~/.config/nemo-relay/plugins.toml`:

```toml
[[components]]
kind = "observability"
enabled = true

[components.config]
version = 4

[components.config.opentelemetry]
enabled = true

[[components.config.opentelemetry.endpoints]]
type = "gen_ai"                               # or "openinference", "full"
endpoint = "http://127.0.0.1:4318/v1/traces"
transport = "http_binary"
service_name = "hermes-agent"
```

### NVIDIA OpenShell

In `~/.config/openshell/gateway.toml`:

```toml
[openshell]
version = 2

[openshell.gateway.otlp.agent]
enabled  = true
endpoint = "http://127.0.0.1:4318"
protocol = "http/protobuf"
```

## Agent workflow platforms

### n8n

OTLP traces, in preview since v2.19. Set on every instance, workers included:

```bash
N8N_OTEL_ENABLED=true
N8N_OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
N8N_OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf   # or grpc (v2.39 and later)
N8N_OTEL_TRACES_PRODUCTION_ONLY=false           # export manual and test runs too
```

### Dify

In the API and worker containers' environment:

```bash
ENABLE_OTEL=true
OTLP_BASE_ENDPOINT=http://openspans:4318   # Dify appends /v1/traces and /v1/metrics
OTEL_SAMPLING_RATE=1.0                          # the default, 0.1, traces one request in ten
```

### Langflow

Through its Phoenix integration, which exports OTLP/HTTP protobuf:

```bash
PHOENIX_COLLECTOR_ENDPOINT=http://openspans:4318
```

### Flowise

In the chatflow's Analytics settings choose Phoenix and create a "Phoenix API" credential, then
point the same variable at the router:

```bash
PHOENIX_COLLECTOR_ENDPOINT=http://openspans:4318
```

## SDKs and agent frameworks

### OpenTelemetry GenAI (Python)

```bash
pip install opentelemetry-distro opentelemetry-exporter-otlp-proto-http opentelemetry-instrumentation-genai-openai
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf
OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=span_only OTEL_LOGS_EXPORTER=otlp \
  opentelemetry-instrument python app.py
```

### OpenLLMetry (Traceloop)

```bash
pip install traceloop-sdk
export TRACELOOP_BASE_URL=http://openspans:4318    # /v1/traces is appended
```
```python
from traceloop.sdk import Traceloop
Traceloop.init(disable_batch=True)
```

### OpenInference

```python
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.sdk import trace as trace_sdk
from opentelemetry.sdk.trace.export import SimpleSpanProcessor
from openinference.instrumentation.openai import OpenAIInstrumentor

tp = trace_sdk.TracerProvider()
tp.add_span_processor(SimpleSpanProcessor(OTLPSpanExporter("http://openspans:4318/v1/traces")))
OpenAIInstrumentor().instrument(tracer_provider=tp)
```

### Langfuse SDK

Point the SDK's OTLP endpoint at the router, and give the router the Langfuse keys with
`preset: langfuse`; or keep the keys at the exporter and pass them through:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Basic $(echo -n "$LANGFUSE_PUBLIC_KEY:$LANGFUSE_SECRET_KEY" | base64 -w0),x-langfuse-ingestion-version=4"
```

### LangSmith / LangChain

```bash
pip install "langsmith[otel]" langchain
export LANGSMITH_OTEL_ENABLED=true LANGSMITH_TRACING=true LANGSMITH_OTEL_ONLY=true
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
```

### Logfire and Pydantic AI

```python
import logfire
logfire.configure(service_name="my-agent", send_to_logfire=False)   # reads OTEL_EXPORTER_OTLP_ENDPOINT
logfire.instrument_pydantic_ai()
```

### LlamaIndex

```python
from llama_index.observability.otel import LlamaIndexOpenTelemetry
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
LlamaIndexOpenTelemetry(span_exporter=OTLPSpanExporter("http://openspans:4318/v1/traces")).start_registering()
```

### OpenAI Agents SDK (Python)

```bash
pip install opentelemetry-instrumentation-genai-openai-agents
```
```python
OpenAIAgentsInstrumentor().instrument(disable_openai_trace_export=True)
```

### Vercel AI SDK

```ts
import { registerTelemetry } from "ai";
import { OpenTelemetry } from "@ai-sdk/otel";
registerTelemetry(new OpenTelemetry());   // with OTEL_EXPORTER_OTLP_ENDPOINT set
```

### Mastra

```ts
new Mastra({ observability: new Observability({ configs: { otel: { serviceName: "my-agent",
  exporters: [new OtelExporter({ provider: { custom: {
    endpoint: "http://openspans:4318/v1/traces", protocol: "http/protobuf" } } })] } } }) });
```

### Microsoft Agent Framework

```python
from agent_framework.observability import configure_otel_providers
configure_otel_providers(otlp_endpoint="http://openspans:4318", otlp_protocol="http/protobuf",
                         enable_sensitive_data=True)
```

### Spring AI

```properties
management.otlp.tracing.endpoint=http://openspans:4318/v1/traces
spring.ai.chat.observations.log-prompt=true
spring.ai.chat.observations.log-completion=true
spring.ai.chat.client.observations.log-prompt=true
spring.ai.chat.client.observations.log-completion=true
spring.ai.tools.observations.include-content=true
```

### Strands Agents

```bash
pip install 'strands-agents[otel]'
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
```
```python
from strands.telemetry import StrandsTelemetry
StrandsTelemetry().setup_otlp_exporter()
```

### Google ADK

```bash
pip install 'google-adk[otel]'
export OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://openspans:4318/v1/traces
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=SPAN_ONLY
export OTEL_SEMCONV_STABILITY_OPT_IN=gen_ai_latest_experimental
adk api_server
```

### smolagents

```bash
pip install 'smolagents[telemetry]'
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318
```

### Haystack

```bash
pip install opentelemetry-haystack opentelemetry-exporter-otlp
export HAYSTACK_CONTENT_TRACING_ENABLED=true   # before importing haystack
```
```python
from haystack import tracing
from haystack_integrations.tracing.opentelemetry import OpenTelemetryTracer
tracing.enable_tracing(OpenTelemetryTracer(trace.get_tracer("my_app")))   # with an OTLP TracerProvider set
```

## Telemetry pipelines

### OpenTelemetry Collector

Give the router pipelines of its own and leave yours as they are. In a shared pipeline, your sampler
runs before the router's does, and 10% of 10% is 1%.

```yaml
exporters:
  otlp_http/router:            # `otlphttp/router` before Collector 0.144
    endpoint: http://openspans:4318
    compression: gzip
service:
  pipelines:
    traces/router: { receivers: [otlp], exporters: [otlp_http/router] }
    logs/router:   { receivers: [otlp], exporters: [otlp_http/router] }
```

### Grafana Alloy

```alloy
otelcol.exporter.otlphttp "router" {
  client { endpoint = "http://openspans:4318" }
}
```

### Fluent Bit, Vector, Logstash (JSON logs)

These ship JSON, which the router reads at `/ingest/generic` (one object, or an array) with a
field map. Send a batch as a JSON array:

```yaml
# Fluent Bit
pipeline:
  outputs:
    - name: http
      match: '*'
      host: openspans
      port: 4318
      uri: /ingest/generic
      format: json
```

## Not received (yet)

Tools with no OpenTelemetry export that carries prompts (Cline, Aider, Roo Code, Continue,
Open WebUI, LibreChat and others) need the planned recording proxy (PLAN.md §4.1, phase 4): point
their base URL at the router and it would emit one GenAI span per call. Until then, put a gateway
that logs payloads (LiteLLM, Kong) in front of them, and point the gateway at the router. OTLP
metrics (`/v1/metrics`) are not received.
