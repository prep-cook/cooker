"""Exercise the isolated CLI against a loopback-only client API."""

import base64
from contextlib import contextmanager, redirect_stdout
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import re
from select import select
import struct
import subprocess
import sys
import tempfile
from threading import Event, Thread
import unittest
from unittest.mock import patch
import wave


TOOLS = Path(__file__).resolve().parent
sys.dont_write_bytecode = True
sys.path.insert(0, str(TOOLS))

from live_check_tool_cases import TEXT, THINK, TOKEN, ToolCases, ToolFixture


SCRIPT = TOOLS / "live_check.py"
KEY = "demo-live-check-key"
MAIL = "private.box@example.invalid"
BEARER = "short-private-token"
GEMINI = "gemini-3-fixture"
GEMINI_PICTURE = "gemini-3-image-fixture"
GEMINI_SPEECH = "gemini-2.5-tts-fixture"
PICTURE = "grok-imagine-image"
GPT_PICTURE = "gpt-image-2"
SPEECH = "grok-tts"
VOICE = "gpt-realtime"
GROK_VOICE = "grok-voice-latest"
STT = "grok-stt"
ROWS = [{"id": TEXT, "owned_by": "openai", "thinking": {"levels": ["low", "high", "minimal"]}}, {"id": GEMINI, "owned_by": "google",
         "supportedInputModalities": ["text", "audio"]}, {"id": PICTURE, "owned_by": "xai"},
        {"id": SPEECH, "owned_by": "xai"}, {"id": VOICE, "owned_by": "openai"}]
SUM = "Compute 17 + 26. Reply with the number only."
REPLAY = "Compute 173 * 239 + 5. Think before replying with just the number."
NEXT = {"role": "user", "content": "Add 1 to the answer you just gave. Reply with the number only."}
USAGE = {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}
SECRET = {"type": "reasoning", "id": "rs_1", "status": "completed", "encrypted_content": TOKEN, "summary": []}
CALCULATED = "41,000 - 1,000 = **40,000**"
PNG = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMB/"
       "6X8C2UAAAAASUVORK5CYII=")


def output(text):
    return {"type": "message", "role": "assistant", "id": "msg_1", "status": "completed",
            "content": [{"type": "output_text", "text": text, "annotations": []}]}


def response(model, text, *items):
    return {"model": model, "output": [*items, output(text)], "usage": USAGE}


def msg(text):
    return {"type": "text", "text": text}


def wav_bytes():
    buf = io.BytesIO()
    with wave.open(buf, "wb") as audio:
        audio.setparams((1, 2, 24000, 0, "NONE", "not compressed"))
        audio.writeframes(b"\x00\x01" * 64)
    return buf.getvalue()


class Fixture(ToolFixture, BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.connection.settimeout(5)

    def log_message(self, *_):
        pass

    def send(self, value, status=200, content_type="application/json", headers=None):
        data = value if isinstance(value, bytes) else json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(data)

    def refuse(self, code, text, status=400, headers=None):
        self.send({"error": {"code": code, "message": text}}, status, headers=headers)

    def check(self, condition):
        if not condition:
            raise ValueError("unexpected request")

    def authorize(self):
        return self.headers.get("Authorization") == "Bearer " + KEY

    def do_GET(self):
        if not self.authorize():
            return self.refuse("unauthorized", "wrong client key", 401)
        if self.path == "/v1/models":
            self.send({"data": self.server.rows})
        elif self.path in {f"/v1/realtime?model={model}" for model in (VOICE, GROK_VOICE)}:
            self.realtime(self.path.split("=")[-1])
        else:
            self.refuse("not_found", "unexpected GET", 404)

    def do_POST(self):
        if not self.authorize():
            return self.refuse("unauthorized", "wrong client key", 401)
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        try:
            self.dispatch(raw)
        except (ValueError, KeyError, IndexError, TypeError):
            self.refuse("invalid_request", "unexpected request from checker")

    def dispatch(self, raw):
        fault = self.server.fault
        if self.path == "/v1/audio/transcriptions":
            self.check(b'name="file"; filename="speech.wav"' in raw and wav_bytes() in raw)
            self.check(b'name="model"\r\n\r\ngrok-stt\r\n' in raw
                       and b'name="response_format"\r\n\r\njson\r\n' in raw)
            if fault == "absent-transcription":
                return self.refuse(None, "This server has no endpoint at this URL.", 404)
            return self.send({"text": "Blue birds fly over quiet hills."})
        body = json.loads(raw)
        model = body.get("model", GEMINI)
        if self.path == "/v1/chat/completions":
            self.chat(model, body)
        elif self.path in {"/v1/responses", "/v1/responses/compact"}:
            self.responses_call(model, body)
        elif self.path == "/v1/responses/input_tokens":
            self.check(body["input"] == "Please count these tokens.")
            if fault == "no-count":
                text = ("This Gemini model does not support counting tokens" if model == GEMINI
                        else "this account has no token-counting endpoint")
                return self.refuse("invalid_request", text)
            self.send({"input_tokens": 6})
        elif self.path == "/v1/messages":
            self.messages(model, body)
        elif self.path.startswith("/v1beta/models/"):
            self.gemini(body)
        elif self.path == "/v1/images/generations":
            named = None if model == GPT_PICTURE else "b64_json"
            self.check(model in {PICTURE, GPT_PICTURE} and body["n"] == 1 and body.get("response_format") == named)
            self.send({"data": [{"b64_json": PNG}], "usage": USAGE, "model": model})
        elif self.path == "/v1/audio/speech":
            self.check(model == SPEECH and body["input"] == "Blue birds fly over quiet hills.")
            self.send(wav_bytes(), content_type="audio/wav")
        else:
            self.refuse("not_found", "unexpected POST", 404)

    def sse(self, *events):
        data = "".join(f"data: {event if isinstance(event, str) else json.dumps(event)}\r\n\r\n" for event in events)
        self.send(data.encode(), content_type="text/event-stream")

    def chat(self, model, body):
        fault = self.server.fault
        if fault == "model-order" and model == TEXT:
            if not body.get("stream"):
                self.check(self.server.release.wait(5))
            self.check(self.server.release.is_set())
        if fault in {"held-recovers", "held-stays"} and body.get("stream"):
            self.server.attempts += 1
            if self.server.attempts == 1 or fault == "held-stays":
                headers = {"Retry-After": self.server.retry_after} if self.server.retry_after is not None else {}
                if fault == "held-recovers":
                    return self.refuse("auth_unavailable", "no auth available", 503, headers)
                return self.send(b"Service Unavailable", 503, headers=headers)
        if fault in {"retry", "retry-too-late", "retry-twice"}:
            self.server.attempts += 1
            if self.server.attempts == 1 or fault == "retry-twice":
                value = "21" if fault == "retry-too-late" else "0"
                return self.refuse("rate_limit", "too many requests", 429, {"Retry-After": value})
        hide = f"{KEY} {MAIL} {TOKEN} Authorization: Bearer {BEARER}"
        if fault == "plain-error":
            return self.send(("Plain upstream error\n" + hide + " " + "one two " * 30).encode(), 502)
        if fault == "retired":
            return self.refuse("model_not_found", "Model does not exist: " + hide, 404)
        if body.get("tools"):
            if fault == "unsupported":
                return self.refuse("unsupported_feature", "Model does not support tool calls: " + hide)
            if fault == "invalid":
                return self.refuse("invalid_request", "Upstream detail:\n" + hide + " " + "one two " * 30)
            return self.chat_tools(body, model)
        if body.get("response_format"):
            self.check(body["response_format"]["json_schema"]["schema"]["required"] == ["sum"])
            return self.chat_reply(model, {"content": '{"sum":43}'})
        self.check(body["messages"] == [{"role": "user", "content": SUM}])
        if fault == "wrong-family":
            model = "gemini-3-retagged"
        amount = 0 if fault == "zero-usage" else 5
        text = "42\n" + hide if fault == "wrong-sum" else "43"
        if fault in {"held-recovers", "held-stays"} and model == TEXT and not body.get("stream"):
            text = "41"
        if body.get("stream"):
            self.check(body["stream_options"]["include_usage"])
            delta = {"delta": {"content": text}, "index": 0}
            return self.sse({"model": model, "choices": [delta]},
                            {"model": model, "choices": [], "usage": {"total_tokens": amount}}, "[DONE]")
        self.chat_reply(model, {"content": text}, amount)

    def chat_reply(self, model, message, tokens=5):
        self.send({"model": model, "choices": [{"message": {"role": "assistant", **message}}],
                   "usage": {"total_tokens": tokens}})

    def responses_call(self, model, body):
        content = body["input"]
        if self.path.endswith("/compact") or (isinstance(content, list) and content[-1].get("type") == "compaction_trigger"):
            word = re.search(r"lapwing-[a-f0-9]{8}", content[1]["content"][0]["text"])[0]
            self.check(len(content) == (2 if self.path.endswith("/compact") else 3))
            return self.send({"object": "response.compaction", "usage": USAGE, "output": [content[0], {
                "type": "compaction", "encrypted_content": "opaque-fixture:" + word}]})
        self.check(body["store"] is False)
        if isinstance(content, list) and len(content) > 1 and content[1].get("type") == "compaction":
            self.check(len(content) == 3 and content[-1] == {"role": "user", "content": "Repeat the exact code word only."})
            code = content[1]["encrypted_content"].split(":")[1]
            return self.send(response(model, "forgotten" if self.server.fault == "forgot" else f"`{code}`."))
        if body.get("include"):
            self.check(body["include"] == ["reasoning.encrypted_content"] and body["max_output_tokens"] == 6000)
            if model == TEXT:
                self.check(body["reasoning"] == {"effort": "high"})
            if len(content) == 1:
                self.check(content == [{"role": "user", "content": REPLAY}])
                items = [] if self.server.fault == "no-thinking" else [SECRET]
                if self.server.fault == "empty-opaque":
                    items = [{**SECRET, "encrypted_content": ""}]
                reply = response(model, "40000", *items)
                if self.server.fault == "zero-reasoning":
                    reply["usage"] = {**USAGE, "output_tokens_details": {"reasoning_tokens": 0}}
                return self.send(reply)
            self.check(content[1:] == [SECRET, output("40000"), NEXT])
            if self.server.fault == "replay-refused":
                return self.refuse("unsupported_feature", "Replay content not supported")
            return self.send(response(model, "40002" if self.server.fault == "wrong-replay" else "40001"))
        if body.get("tools"):
            if body["tools"][0]["type"] == "function":
                return self.minimal(model, body)
            self.check("official sites" in content and body["tools"] == [{"type": "web_search"}])
            item = {"type": "web_search_call", "status": "completed", "action": {"type": "search",
                    "query": "latest stable Rust and Python releases"}}
            if self.server.fault == "no-search":
                item["status"] = "in_progress"
            return self.send(response(model, "Rust 1.99.0 and Python 3.15.0", item))
        if isinstance(content, list):
            image = content[0]["content"][0]["image_url"]
            self.check(image.startswith("data:image/png;base64,"))
            self.check(base64.b64decode(image.split(",")[1]).startswith(b"\x89PNG\r\n\x1a\n"))
            return self.send(response(model, "Blue" if self.server.fault == "wrong-color" else "Red"))
        self.check(content == SUM)
        if body.get("stream"):
            if self.server.fault == "sse-error":
                return self.sse({"type": "response.failed", "response": {"error": {"message": "Streaming broke\n" + KEY}}})
            final = "42" if self.server.fault == "different-final" else "43"
            reply = response(model, final)
            if self.server.fault == "terminal-zero-usage":
                reply["usage"] = {"total_tokens": 0}
            return self.sse({"type": "response.created", "response": {"usage": USAGE}},
                            {"type": "response.output_text.delta", "delta": "4"},
                            {"type": "response.output_text.delta", "delta": "3"},
                            {"type": "response.completed", "response": reply}, "[DONE]")
        self.send(response(model, "43"))

    def messages(self, model, body):
        self.check(self.headers["anthropic-version"] == "2023-06-01")
        if body.get("thinking"):
            self.check_thinking(model, body)
            if body.get("tools"):
                return self.messages_tools(model, body)
            turns = body["messages"]
            if len(turns) == 1:
                self.check(turns == [{"role": "user", "content": REPLAY}])
                blocks = [] if self.server.fault == "no-thinking" else [THINK]
                if self.server.fault == "empty-opaque":
                    blocks = [{**THINK, "signature": ""}]
                return self.send({"model": model, "usage": USAGE, "content": [*blocks, msg(CALCULATED)]})
            self.check(turns[1:] == [{"role": "assistant", "content": [THINK, msg(CALCULATED)]}, NEXT])
            if self.server.fault == "messages-replay-refused":
                return self.refuse("invalid_request", "Replay thinking refused")
            return self.send({"model": model, "usage": USAGE, "content": [msg("40002" if self.server.fault == "wrong-replay" else "40001")]})
        self.check(body["messages"] == [{"role": "user", "content": SUM}])
        if body.get("stream"):
            return self.sse({"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 3}}},
                            {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "43"}},
                            {"type": "message_delta", "usage": {"output_tokens": 2}}, {"type": "message_stop"})
        self.send({"model": model, "usage": USAGE, "content": [msg("43")]})

    def gemini(self, body):
        parts = body["contents"][0]["parts"]
        should_stream = self.path.endswith(":streamGenerateContent?alt=sse")
        self.check(should_stream or self.path.endswith(":generateContent"))
        if self.path.endswith(f"/{GEMINI_PICTURE}:generateContent"):
            self.check(body["generationConfig"]["responseModalities"] == ["TEXT", "IMAGE"])
            image = {"inlineData": {"mimeType": "image/png", "data": PNG}}
            return self.send({"candidates": [{"content": {"parts": [image]}}], "usageMetadata": {"totalTokenCount": 5}})
        if self.path.endswith(f"/{GEMINI_SPEECH}:generateContent"):
            self.check(body["generationConfig"]["responseModalities"] == ["AUDIO"])
            self.check(parts == [{"text": "Say exactly: Blue birds fly over quiet hills."}])
            pcm = base64.b64encode(b"\x00\x01" * 64).decode()
            audio = {"inlineData": {"mimeType": "audio/L16;rate=24000", "data": pcm}}
            return self.send({"candidates": [{"content": {"parts": [audio]}}], "usageMetadata": {"totalTokenCount": 5}})
        text = "43"
        if "inlineData" in parts[0]:
            self.check(self.path.endswith(f"/{GEMINI}:generateContent"))
            self.check(base64.b64decode(parts[0]["inlineData"]["data"]) == wav_bytes())
            text = "Blue birds fly over quiet hills."
            if self.server.fault == "changed-words":
                text = "Blue birds fly over the hills."
        else:
            self.check(parts == [{"text": SUM}])
        reply = {"candidates": [{"content": {"parts": [{"text": text}]}, "finishReason": "STOP"}],
                 "usageMetadata": {"totalTokenCount": 5}}
        if should_stream:
            self.sse({"candidates": [{"content": {"parts": [{"thought": True, "text": "Thinking."}]}}]}, reply)
        else:
            self.send(reply)

    def realtime(self, model):
        key = self.headers["Sec-WebSocket-Key"]
        salt = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
        accept = base64.b64encode(hashlib.sha1((key + salt).encode()).digest()).decode()
        self.send_response(101)
        self.send_header("Upgrade", "websocket")
        self.send_header("Connection", "Upgrade")
        self.send_header("Sec-WebSocket-Accept", accept)
        self.end_headers()
        self.close_connection = True
        typed = self.ws_read()
        request = self.ws_read()
        self.check(typed["item"]["content"][0] == {"type": "input_text", "text": SUM}
                   and request["type"] == "response.create")
        self.ws_send(0x81, {"type": "session.created", "session": {"model": model}})
        item = output("43")
        if model == GROK_VOICE:
            self.ws_send(0x81, {"type": "ping", "event_id": "live-ping", "timestamp": 123})
            item["content"] = [{"type": "output_audio", "transcript": "Forty-three."}]
        self.ws_send(0x89, b"ping")
        final = json.dumps({"type": "response.done", "response": {"status": "completed", "model": model,
                           "usage": USAGE, "output": [item]}}).encode()
        self.ws_send(0x01, final[:50])
        self.ws_send(0x80, final[50:])
        self.check(self.ws_read(opcode=10) == b"ping")
        self.ws_read(opcode=8)

    def ws_read(self, opcode=1):
        op, size = self.rfile.read(2)
        self.check(op == (0x80 | opcode) and size & 0x80)
        size &= 127
        if size == 126:
            size = int.from_bytes(self.rfile.read(2), "big")
        mask, data = self.rfile.read(4), self.rfile.read(size)
        raw = bytes(byte ^ mask[i % 4] for i, byte in enumerate(data))
        return json.loads(raw) if opcode == 1 else raw

    def ws_send(self, opcode, value):
        data = value if isinstance(value, bytes) else json.dumps(value).encode()
        size = bytes([len(data)]) if len(data) < 126 else b"\x7e" + struct.pack(">H", len(data))
        self.wfile.write(bytes([opcode]) + size + data)


@contextmanager
def fixture(fault, rows=None, release=None, retry_after="0"):
    with ThreadingHTTPServer(("127.0.0.1", 0), Fixture) as server:
        server.fault, server.attempts = fault, 0
        server.release, server.retry_after = release, retry_after
        server.rows = ROWS if rows is None else rows
        worker = Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02})
        worker.start()
        try:
            yield f"http://127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            worker.join()


def invoke(origin, args, env):
    return subprocess.run([sys.executable, "-I", str(SCRIPT), "--url", origin, *args], env=env,
                          capture_output=True, text=True, timeout=20)


class LiveCheck(ToolCases, unittest.TestCase):
    def run_probe(self, *args, fault=None, key_file=False, rows=None):
        with tempfile.TemporaryDirectory() as directory, fixture(fault, rows) as origin:
            out = Path(directory) / "report.json"
            arguments = ["--json", str(out), *args]
            env = {**os.environ, "COOKER_API_KEY": KEY}
            if key_file:
                key_path = Path(directory) / "key"
                key_path.write_text(KEY + "\n", encoding="utf-8")
                env["COOKER_API_KEY"] = "wrong-invalid-test-key"
                arguments.extend(["--key-file", str(key_path)])
            run = invoke(origin, arguments, env)
            report = out.read_text(encoding="utf-8") if out.exists() else ""
        for secret in (KEY, MAIL, TOKEN, BEARER):
            self.assertNotIn(secret, run.stdout + run.stderr + report)
        self.assertTrue(report, run.stdout + run.stderr)
        return run, json.loads(report)

    def test_all_checks_pass(self):
        run, report = self.run_probe("--voice", "--parallel", "4", key_file=True)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        checks = [check for row in report["models"] for check in row["checks"]]
        self.assertEqual(len(report["models"]), 6)
        self.assertEqual(len(checks), 46)
        self.assertEqual([(c["name"], c["state"]) for c in checks if c["state"] != "ok"], [("effort-minimal", "n/a")])
        self.assertEqual(report["requests"], 61)
        self.assertEqual(report["tokens"], 285)

    def test_planted_faults_name_the_failing_check(self):
        cases = ({"fault": "wrong-sum", "only": "chat", "check": "chat", "detail": "wrong sum"},
                 {"fault": "zero-usage", "only": "chat", "check": "chat-stream", "detail": "zero or missing usage"},
                 {"fault": "retired", "only": "tools", "check": "tools", "detail": "Model does not exist"},
                 {"fault": "different-final", "only": "responses", "check": "responses-stream", "detail": "final text differs"},
                 {"fault": "sse-error", "only": "responses", "check": "responses-stream", "detail": "Streaming broke <redacted>"},
                 {"fault": "terminal-zero-usage", "only": "responses", "check": "responses-stream",
                  "detail": "zero or missing usage"},
                 {"fault": "replay-refused", "only": "replay", "check": "responses-replay", "detail": "status 400"},
                 {"fault": "messages-replay-refused", "only": "replay", "check": "messages-replay", "detail": "status 400"},
                 {"fault": "forgot", "only": "compact", "check": "compact-trigger", "detail": "forgot the code word"},
                 {"fault": "forgot", "only": "compact", "check": "compact-endpoint", "detail": "forgot the code word"})
        for case in cases:
            with self.subTest(**case):
                run, _ = self.run_probe("--models", TEXT, "--only", case["only"], fault=case["fault"])
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                self.assertIn(f"{case['check']}=FAIL", run.stdout)
                self.assertIn(case["detail"], run.stdout)

    def test_unsupported_refusal_is_not_a_generic_bad_request(self):
        for fault, state, status in (("unsupported", "n/a", 0), ("invalid", "FAIL", 1)):
            with self.subTest(fault=fault):
                run, _ = self.run_probe("--models", TEXT, "--only", "tools", fault=fault)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertIn(f"tools={state}", run.stdout)

    def test_retry_after_is_bounded_and_counted(self):
        for fault, requests, status in (("retry", 3, 0), ("retry-too-late", 2, 1), ("retry-twice", 3, 1)):
            with self.subTest(fault=fault):
                run, report = self.run_probe("--models", TEXT, "--only", "chat-stream", fault=fault)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertEqual(report["requests"], requests)

    def test_cheap_and_model_family_warning(self):
        rows = ROWS + [{"id": "gpt-5-second", "owned_by": "openai"}]
        run, report = self.run_probe("--models", "gpt-*,gemini-*", "--only", "chat", "--cheap",
                                     fault="wrong-family", rows=rows)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual({row["model"] for row in report["models"]}, {TEXT, GEMINI})
        self.assertIn("model family gemini-3 differs from gpt-5", run.stdout)

    def test_speech_prefers_listed_grok_stt(self):
        rows = ROWS + [{"id": STT}]
        for fault, state, status in ((None, "ok", 0), ("absent-transcription", "FAIL", 1)):
            with self.subTest(fault=fault):
                run, _ = self.run_probe("--models", SPEECH, "--only", "speech", fault=fault, rows=rows)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertIn(f"speech={state}", run.stdout)
        run, _ = self.run_probe("--models", SPEECH, "--only", "speech", rows=[{"id": SPEECH}])
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("no transcription model is listed", run.stdout)
        run, _ = self.run_probe("--models", SPEECH, "--only", "speech", fault="changed-words")
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("transcription changed the words", run.stdout)

    def test_diagnostics_show_redacted_answer_in_both_reports(self):
        for fault, check, prefix, size in (("wrong-sum", "chat-stream", "wrong sum (expected 43): 42", None),
                                           ("invalid", "tools", "Upstream detail:", 200),
                                           ("plain-error", "chat", "Plain upstream error", 200)):
            with self.subTest(fault=fault):
                run, report = self.run_probe("--models", TEXT, "--only", check, fault=fault)
                self.assertEqual(run.returncode, 1)
                detail = report["models"][0]["checks"][0]["detail"]
                self.assertTrue(detail.startswith(prefix), detail)
                self.assertIn("<redacted>", detail)
                self.assertEqual(detail.splitlines(), [detail])
                self.assertLessEqual(len(detail), 200)
                self.assertIn(detail, run.stdout)
                if size:
                    self.assertEqual(len(detail), size)

    def test_replay_checks_history_and_distinguishes_missing_reasoning(self):
        for fault, states, status, requests in ((None, ("ok", "ok"), 0, 5),
                ("wrong-replay", ("FAIL", "FAIL"), 1, 5), ("no-thinking", ("n/a", "n/a"), 0, 3),
                ("empty-opaque", ("FAIL", "FAIL"), 1, 3), ("zero-reasoning", ("n/a", "ok"), 0, 4)):
            with self.subTest(fault=fault):
                run, report = self.run_probe("--models", GEMINI, "--only", "replay", fault=fault)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertEqual(tuple(c["state"] for c in report["models"][0]["checks"]), states)
                self.assertEqual(report["requests"], requests)
                if fault in {"no-thinking", "empty-opaque", "zero-reasoning"}:
                    self.assertIn("thinking cannot be sent back" if fault == "empty-opaque"
                                  else "the model did not think", run.stdout)

    def test_opaque_reasoning_is_required_for_reasoning_families(self):
        required = ["gpt-10", "o3", "grok-4.7", "claude-sonnet-4.6", GEMINI]
        rows = [{"id": name} for name in [*required, "gpt-4o", "k3"]]
        run, report = self.run_probe("--only", "replay", "--parallel", "4", fault="empty-opaque", rows=rows)
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertEqual(report["requests"], 1 + len(rows) * 2)
        for row in report["models"]:
            expected = "FAIL" if row["model"] in required else "n/a"
            reason = "thinking cannot be sent back" if expected == "FAIL" else "this family does not expose replayable thinking"
            self.assertEqual({(c["state"], c["detail"]) for c in row["checks"]}, {(expected, reason)}, row)

    def test_expected_count_and_vision_exceptions(self):
        rows = ROWS + [{"id": name} for name in ("k3", "codex-auto-review", "grok-4.5", "grok-4.7", "muse-spark-1.3", "deepseek-flash")]
        for check, fault, states in (("count", "no-count", {"k3": "n/a", TEXT: "n/a", GEMINI: "n/a", "codex-auto-review": "n/a",
                                                          "muse-spark-1.3": "n/a", "deepseek-flash": "n/a", "grok-4.7": "FAIL"}),
                ("count", None, {"grok-4.7": "ok"}), ("vision", "wrong-color", {"grok-4.5": "n/a", "grok-4.7": "FAIL"})):
            with self.subTest(check=check, fault=fault):
                run, report = self.run_probe("--models", ",".join(states), "--only", check, fault=fault, rows=rows)
                self.assertEqual(run.returncode, int("FAIL" in states.values()), run.stdout + run.stderr)
                self.assertEqual({m["model"]: m["checks"][0]["state"] for m in report["models"]}, states)

    def test_hold_retry_and_skip_require_an_earlier_failure(self):
        for only, fault, state, requests in (("chat", "held-recovers", "ok", 4),
                ("chat", "held-stays", "skipped", 4), ("chat-stream", "held-stays", "FAIL", 2)):
            with self.subTest(only=only, fault=fault):
                run, report = self.run_probe("--models", TEXT, "--only", only, fault=fault)
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                self.assertIn(f"chat-stream={state}", run.stdout)
                self.assertEqual(report["requests"], requests)
                if state == "skipped":
                    self.assertIn("the model is held after chat", run.stdout)

    def test_hold_does_not_inherit_a_different_models_failure(self):
        run, report = self.run_probe("--models", f"{TEXT},{GEMINI}", "--only", "chat", fault="held-stays")
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn(f"{TEXT} chat=FAIL chat-stream=skipped", run.stdout)
        self.assertIn(f"{GEMINI} chat=ok chat-stream=FAIL", run.stdout)
        self.assertEqual(report["requests"], 6)

    def test_hold_wait_uses_retry_after_and_caps_at_65_seconds(self):
        from live_check import main

        for header, expected in (("60", 60), ("66", 65), (None, 65)):
            with (self.subTest(header=header), fixture("held-recovers", retry_after=header) as origin,
                  patch.dict(os.environ, COOKER_API_KEY=KEY), patch("live_check.checks.time.sleep") as sleep,
                  redirect_stdout(io.StringIO()) as out):
                self.assertEqual(main(["--url", origin, "--models", TEXT, "--only", "chat"]), 1)
                self.assertIn("chat=FAIL chat-stream=ok", out.getvalue())
                sleep.assert_called_once_with(expected)

    def test_parallel_prints_completed_model_without_waiting_for_first(self):
        release = Event()
        with fixture("model-order", release=release) as origin:
            args = [sys.executable, "-I", str(SCRIPT), "--url", origin, "--models", f"{TEXT},{GEMINI}",
                    "--only", "chat", "--parallel", "2"]
            with subprocess.Popen(args, env={**os.environ, "COOKER_API_KEY": KEY},
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
                try:
                    self.assertTrue(select([process.stdout], [], [], 3)[0], "no model line while first model is held")
                    self.assertEqual(process.stdout.readline().strip(), f"{GEMINI} chat=ok chat-stream=ok")
                finally:
                    release.set()
                    out, err = process.communicate(timeout=10)
                self.assertEqual(process.returncode, 0, out + err)
                self.assertIn(f"{TEXT} chat=ok chat-stream=ok", out)

    def test_gpt_and_native_gemini_media(self):
        models = (GPT_PICTURE, GEMINI_PICTURE, GEMINI_SPEECH)
        rows = ROWS + [{"id": name} for name in models]
        run, report = self.run_probe("--models", ",".join(models), "--only", "picture,speech", rows=rows)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("picture=ok", run.stdout)
        self.assertIn("speech=ok", run.stdout)
        self.assertEqual(report["requests"], 5)
        self.assertEqual(report["tokens"], 20)

    def test_cli_hides_unexpected_arguments(self):
        run = invoke("http://127.0.0.1:0", ["--unknown", KEY, MAIL, TOKEN], {})
        self.assertEqual(run.returncode, 2)
        for secret in (KEY, MAIL, TOKEN):
            self.assertNotIn(secret, run.stdout + run.stderr)

    def test_no_matching_model_is_not_a_pass(self):
        run, _ = self.run_probe("--models", "absent-*")
        self.assertEqual(run.returncode, 1)
        self.assertIn("no matching checks", run.stdout)


if __name__ == "__main__":
    unittest.main()
