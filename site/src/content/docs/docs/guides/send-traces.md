---
title: Send traces from your tools
description: Point OpenTelemetry SDKs, coding agents, agent frameworks and LLM gateways at OpenSpans - endpoint, protocol, key and prompt capture.
---

Anything that exports OTLP works without code changes: you change where it exports to. Gateways
that only write JSON logs work too.

## The four settings

Most OpenTelemetry SDKs and agent tools read the standard environment variables:

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://openspans:4318   # on a laptop: http://127.0.0.1:4318
export OTEL_EXPORTER_OTLP_PROTOCOL=http/protobuf            # or grpc, with :4317
# when the router requires a key (OPENSPANS_KEY or ingest.auth):
export OTEL_EXPORTER_OTLP_HEADERS="authorization=Bearer%20<key>"
# prompts and completions are off by default in most SDKs:
export OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT=true
```

1. **Endpoint.** The SDK appends `/v1/traces` (and `/v1/logs`) to the endpoint.
2. **Protocol.** `http/protobuf` or `http/json` go to port 4318; `grpc` goes to 4317 (cleartext;
   put TLS in front for remote senders).
3. **Key.** Write the space as `%20`: the variable is percent-decoded, and some SDKs turn `+` into a
   space. A key from `openssl rand -hex 32` needs no other escaping.
4. **Content.** The GenAI standard flag is `OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT`
   (`span_only`, `event_only` or `span_and_event` in newer SDKs). Tools that put prompts in log
   records also need `OTEL_LOGS_EXPORTER=otlp`, and the destination needs `logs: true`.

## Check that spans arrive

Send an empty export by hand. A 200 means the router took it; 401 means the key is missing or wrong:

```bash
curl -i -H "authorization: Bearer $OPENSPANS_KEY" -H 'content-type: application/json' \
  -d '{"resourceSpans":[]}' http://localhost:4318/v1/traces
```

Then watch the counters while your app runs:

```bash
curl -s localhost:9464/metrics | grep -E 'router_received_spans_total|router_spans_total'
```

`router_received_spans_total{receiver,tenant}` counts what came in; `router_spans_total{destination,outcome}`
says where each span ended.

## Your tool

Each source page has the exact settings, including the flag that turns on prompt capture and
how to raise the tool's own attribute size limit:

| Using                                                                                                                                                                    | Page                                                           |
| ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | -------------------------------------------------------------- |
| OpenTelemetry GenAI, OpenLLMetry, OpenInference, Langfuse SDK, LangChain, Logfire, LlamaIndex, OpenAI Agents SDK, Vercel AI SDK, Mastra, Spring AI, Strands, Google ADK… | [SDKs and agent frameworks](/docs/sources/sdks/)               |
| Claude Code, Claude Agent SDK, Codex CLI, Gemini CLI, Copilot, Goose, OpenHands, OpenCode, Pi, Qwen Code                                                                 | [Coding agents](/docs/sources/coding-agents/)                  |
| LiteLLM, Kong AI Gateway, Apache APISIX, Bifrost, agentgateway, Envoy AI Gateway, OpenRouter, any JSON                                                                   | [LLM gateways](/docs/sources/gateways/)                        |
| n8n, Dify, Langflow, Flowise                                                                                                                                             | [Agent workflow platforms](/docs/sources/workflow-platforms/)  |
| OpenClaw, Hermes Agent, NVIDIA OpenShell                                                                                                                                 | [Personal agents and runtimes](/docs/sources/personal-agents/) |
| OpenTelemetry Collector, Grafana Alloy, Fluent Bit, Vector, Logstash                                                                                                     | [Telemetry pipelines](/docs/sources/pipelines/)                |

## Gateways that write JSON logs

A gateway that logs each LLM call as JSON can `POST` it to `/ingest/{format}` on port 4318:
`litellm`, `kong`, `openrouter`, `untrace`, or `generic` with your own field map. Each record
becomes one GenAI span, which routes like any other. See
[Ports and receivers](/docs/reference/receivers/#receivers).

## Tag spans from the request

A request header `x-router-attr-<name>: value` becomes the span attribute `<name>` on every span of
that request (at most 16 per request, 256 bytes each, never overwriting the span's own). It is a
quick way to tag a team or a service without touching code. `router.*` and the deployment
environment cannot be set this way.

## Keep vendor keys at the exporter

To keep a vendor's key out of the router, list its header in `ingest.passthrough_headers` and set it
in `OTEL_EXPORTER_OTLP_HEADERS`: the router sends it on to every destination with that exporter's
spans. The header the router reads its own key from cannot be passed through; see
[Auth and tenancy](/docs/reference/auth/).

## Behind a managed gateway

Managed gateways (OpenRouter, Cloudflare, Vercel) export from their own network: put the router
behind TLS on a host they can reach, and turn on ingest auth.
