"""The Collector has no Slack exporter: take its OTLP/JSON and post one message per span.

The short version: if Slack refuses one message, the Collector sends the whole batch again.
"""

import json
import os
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Relay(BaseHTTPRequestHandler):
    def do_POST(self):
        export = json.loads(self.rfile.read(int(self.headers["content-length"])))
        spans = [s for r in export["resourceSpans"] for scope in r["scopeSpans"] for s in scope["spans"]]
        for span in spans:
            seconds = (int(span["endTimeUnixNano"]) - int(span["startTimeUnixNano"])) / 1e9
            text = f"ERROR | {span['name']} | {seconds:.2f}s | {span['status'].get('message', '')}"
            urllib.request.urlopen(urllib.request.Request(
                os.environ["SLACK_WEBHOOK"], json.dumps({"text": text}).encode(),
                {"content-type": "application/json"}), timeout=10)
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(b"{}")


ThreadingHTTPServer(("", 9100), Relay).serve_forever()
