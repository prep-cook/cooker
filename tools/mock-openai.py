#!/usr/bin/env python3
"""A local OpenAI-compatible upstream for the manual runs (slice-1-plan.md §6, slice-2-plan.md §7).

Usage: python3 tools/mock-openai.py PORT [--model NAME] [--status CODE]

POST /v1/chat/completions answers `stream: true` with two content chunks, a usage-only
chunk (prompt_tokens 5, completion_tokens 2, total_tokens 7) and `data: [DONE]`, and any
other request with a chat.completion JSON carrying the same usage. It listens on 127.0.0.1
only, uses the standard library only and makes no network request. Each request is
printed to stderr with its path, authorization header and body.

--model NAME puts NAME in the responses' `model` field (default `up-model`), so two
instances can be told apart in the client's response. --status CODE answers every request
with that HTTP status and an OpenAI error body instead (for example 429 or 500).
"""
import argparse
import http.server
import json
import sys

USAGE = {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
MODEL = "up-model"
STATUS = None


def chunk(content, finish=None):
    return {"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": MODEL,
            "choices": [{"index": 0, "delta": {"content": content}, "finish_reason": finish}]}


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
        print(f"{self.path} authorization={self.headers.get('Authorization')!r} body={body.decode(errors='replace')}",
              file=sys.stderr, flush=True)
        if self.path != "/v1/chat/completions":
            self._json(404, {"error": {"message": f"unknown path {self.path}", "type": "invalid_request_error"}})
            return
        if STATUS is not None:
            kind = "rate_limit_error" if STATUS == 429 else "server_error"
            self._json(STATUS, {"error": {"message": f"mock status {STATUS}", "type": kind}})
            return
        try:
            request = json.loads(body)
        except ValueError:
            self._json(400, {"error": {"message": "invalid JSON", "type": "invalid_request_error"}})
            return
        if request.get("stream") is True:
            events = [chunk("Hel"), chunk("lo", "stop"),
                      {"id": "c1", "object": "chat.completion.chunk", "created": 1, "model": MODEL,
                       "choices": [], "usage": USAGE}]
            data = "".join(f"data: {json.dumps(e, separators=(',', ':'))}\n\n" for e in events) + "data: [DONE]\n\n"
            self._send(200, "text/event-stream", data.encode())
        else:
            self._json(200, {"id": "c1", "object": "chat.completion", "created": 1, "model": MODEL,
                             "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello"},
                                          "finish_reason": "stop"}],
                             "usage": USAGE})

    def _json(self, status, value):
        self._send(status, "application/json", json.dumps(value).encode())

    def _send(self, status, content_type, data):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, format, *args):
        pass


def main():
    global MODEL, STATUS
    parser = argparse.ArgumentParser(prog="python3 tools/mock-openai.py")
    parser.add_argument("port", type=int)
    parser.add_argument("--model", default=MODEL, help="the responses' model field")
    parser.add_argument("--status", type=int, help="answer every request with this HTTP status")
    args = parser.parse_args()
    MODEL, STATUS = args.model, args.status
    server = http.server.ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"mock OpenAI-compatible upstream on http://127.0.0.1:{args.port}/v1", file=sys.stderr, flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
