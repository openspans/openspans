#!/usr/bin/env python3
"""A tiny webhook receiver for the smoke test: appends one JSON line per request to a file.

usage: receiver.py PORT OUTFILE
Each line: {"path": ..., "signature": <X-Router-Signature or null>, "body": <raw text>}
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer


class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0))).decode()
        line = {"path": self.path, "signature": self.headers.get("x-router-signature"), "body": body}
        with open(sys.argv[2], "a") as f:
            f.write(json.dumps(line) + "\n")
        self.send_response(200)
        self.end_headers()

    do_PUT = do_POST

    def log_message(self, *args):
        pass


HTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
