"""Send the same agent spans to OpenSpans and to the Collector, and print what each tool gets."""

import gzip
import json
import random
import re
import threading
import time
import urllib.request
from collections import Counter, defaultdict
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ROUTERS = ["openspans", "collector"]
TOOLS = ["archive", "evals", "monitoring", "experiments", "slack"]
PLANTED = {
    "email": "jane@acme.example",
    "API key": "sk-proj-4f9aQ2xLw8Zt7RbN1cVd",
    "password": "Tr0ub4dor-9x",
    "prompt": "refund order 1182",
}
RUNS, CHATS, TURNS = 100, 500, 3
# Where OpenTelemetry GenAI, OpenInference and the Vercel AI SDK keep the conversation's id.
ID_KEYS = ["gen_ai.conversation.id", "session.id", "ai.telemetry.metadata.sessionId"]

received = defaultdict(list)
ids = random.Random(7)  # the same ids, so the same counts, on every run


class Tools(BaseHTTPRequestHandler):
    """Stands in for every tool: /<router>/<tool> keeps the body it was sent."""

    def do_POST(self):
        body = self.rfile.read(int(self.headers["content-length"]))
        if self.headers.get("content-encoding") == "gzip":
            body = gzip.decompress(body)
        received[self.path].append(body.decode())
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", "2")
        self.end_headers()
        self.wfile.write(b"{}")

    def log_message(self, *_):
        pass


def attrs(values):
    kind = {str: "stringValue", int: "intValue"}
    return [{"key": k, "value": {kind[type(v)]: v}} for k, v in values.items()]


def span(name, values, trace=None, **more):
    start = time.time_ns()
    return {
        "traceId": f"{trace or ids.getrandbits(128):032x}", "spanId": f"{ids.getrandbits(64):016x}",
        "name": name, "kind": 3, "startTimeUnixNano": str(start), "endTimeUnixNano": str(start + 10**9),
        "attributes": attrs(values), **more,
    }


def agent_run(run):
    """One failed run, its spans named as OpenTelemetry GenAI, OpenInference and the Vercel AI SDK name them."""
    trace = ids.getrandbits(128)
    ask = f"Please {PLANTED['prompt']} for {PLANTED['email']}"
    env = f"DB_PASSWORD={PLANTED['password']} OPENAI_API_KEY={PLANTED['API key']}"
    says = f"I will log in with {PLANTED['password']}"
    failed = f"connect postgres://app:{PLANTED['password']}@db/orders failed for {PLANTED['email']}"
    return [
        span("chat gpt-4o", {
            "gen_ai.operation.name": "chat", "gen_ai.request.model": "gpt-4o", "gen_ai.conversation.id": f"run-{run}",
            "gen_ai.usage.input_tokens": 812, "gen_ai.usage.output_tokens": 64,
            "gen_ai.input.messages": json.dumps([{"role": "user", "parts": [{"type": "text", "content": ask}]},
                                                 {"role": "tool", "parts": [{"type": "text", "content": env}]}]),
            "gen_ai.output.messages": json.dumps([{"role": "assistant", "parts": [{"type": "text", "content": says}]}]),
        }, trace),
        span("ChatOpenAI", {
            "openinference.span.kind": "LLM", "llm.model_name": "gpt-4o", "session.id": f"run-{run}",
            "llm.token_count.prompt": 812, "llm.token_count.completion": 64,
            "input.value": ask, "llm.input_messages.0.message.role": "user",
            "llm.input_messages.0.message.content": ask,
        }, trace),
        span("ai.generateText.doGenerate", {
            "ai.model.id": "gpt-4o", "ai.telemetry.metadata.sessionId": f"run-{run}", "ai.usage.promptTokens": 812,
            "ai.prompt.messages": ask, "ai.response.text": f"Done: {ask}",
        }, trace),
        span("execute_tool query_orders", {
            "gen_ai.operation.name": "execute_tool", "gen_ai.tool.name": "query_orders", "gen_ai.conversation.id": f"run-{run}",
            "gen_ai.tool.call.arguments": json.dumps({"note": ask}),
        }, trace, status={"code": 2, "message": failed}, events=[{
            "name": "exception", "timeUnixNano": str(time.time_ns()),
            "attributes": attrs({"exception.type": "OperationalError", "exception.message": failed}),
        }]),
    ]


def chats():
    """Chats of three turns, each turn a trace of its own, a third of them from each SDK."""
    return [span("chat gpt-4o", {"gen_ai.request.model": "gpt-4o", ID_KEYS[c % 3]: f"chat-{c}"})
            for c in range(CHATS) for _ in range(TURNS)]


def send(router, spans, environment):
    resource = {"attributes": attrs({"service.name": "support-agent", "deployment.environment.name": environment})}
    body = json.dumps({"resourceSpans": [{"resource": resource, "scopeSpans": [{"scope": {}, "spans": spans}]}]})
    request = urllib.request.Request(f"http://{router}:4318/v1/traces", body.encode(),
                                     {"content-type": "application/json"})
    for _ in range(60):
        try:
            return urllib.request.urlopen(request, timeout=5).read()
        except OSError:
            time.sleep(0.5)
    raise SystemExit(f"{router} did not answer")


def wait():
    """Until every tool has something and nothing new has come for three seconds."""
    paths = [f"/{router}/{tool}" for router in ROUTERS for tool in TOOLS]
    for _ in range(20):
        before = sum(map(len, received.values()))
        time.sleep(3)
        if set(paths) == set(received) and before == sum(map(len, received.values())):
            return
    raise SystemExit(f"nothing came to {set(paths) - set(received)}, or it kept coming for a minute")


def main():
    threading.Thread(target=ThreadingHTTPServer(("", 9000), Tools).serve_forever, daemon=True).start()
    runs = [s for run in range(RUNS) for s in agent_run(run)]
    turns = chats()
    for router in ROUTERS:
        send(router, runs, "production")
        send(router, turns, "staging")
    wait()

    print(f"{'tool':12} {'router':10} {'spans':>5} {'chats':>5} {'whole':>5}  still readable")
    for tool in TOOLS[:-1]:
        for router in ROUTERS:
            text = "\n".join(received[f"/{router}/{tool}"])
            kept = Counter(re.findall(r"chat-\d+", text))
            whole = sum(n == TURNS for n in kept.values())
            left = [name for name, value in PLANTED.items() if value in text]
            print(f"{tool:12} {router:10} {text.count('spanId'):5} {len(kept):5} {whole:5}  {', '.join(left) or '-'}")
    for router in ROUTERS:
        messages = received[f"/{router}/slack"]
        print(f"\n{router} to Slack, {len(messages)} messages: {messages[0]}")


main()
