"""Plant tool and reasoning cases in the live-check loopback fixture."""

import json


TEXT = "gpt-5-fixture"
CLAUDE = "claude-opus-5"
HAIKU = "claude-haiku-4-5"
TOKEN = "an-opaque-private-token-from-an-upstream"
THINK = {"type": "thinking", "thinking": "A private explanation.", "signature": TOKEN}
ARGS = '{"slot": 1}'
ARGS_TAIL = {"bad-json": "?", "wrong-slot": '": 2}'}
CALL = {"id": "call_1", "type": "function", "function": {"name": "lookup", "arguments": ARGS}}
TOOL_USE = {"type": "tool_use", "id": "call_1", "name": "lookup", "input": {"slot": 1}}
TEXT_BLOCK = {"type": "text", "text": "Checking the slot."}
REDACTED = {"type": "redacted_thinking", "data": "opaque-fixture"}


class ToolFixture:
    def check_thinking(self, model, body):
        self.check(body["max_tokens"] == 6000)
        if model in {CLAUDE, "claude-sonnet-4.6"}:
            self.check(body["thinking"] == {"type": "adaptive"} and body["output_config"] == {"effort": "high"})
        else:
            self.check(body["thinking"] == {"type": "enabled", "budget_tokens": 4096} and "output_config" not in body)

    def chat_tools(self, body, model):
        self.check(body["tools"][0]["function"]["name"] == "lookup")
        messages, fault = body["messages"], self.server.fault
        if messages[-1]["role"] == "tool":
            call = messages[-2]["tool_calls"][0]
            self.check(body["tool_choice"] == "auto" and messages[-1]["tool_call_id"] == call["id"])
            self.check(call == CALL and not body.get("stream"))
            return self.chat_reply(model, {"content": "wrong" if fault == "wrong-result" else messages[-1]["content"]})
        self.check(body["tool_choice"] == ("auto" if model.startswith("claude-") else "required"))
        slots = [1, 2] if "twice" in messages[0]["content"] else [1]
        self.check(bool(body.get("parallel_tool_calls")) == (len(slots) == 2))
        if body.get("stream"):
            if model == TEXT:
                self.check(body["reasoning_effort"] == "high")
            self.check(slots == [1] and body["stream_options"]["include_usage"] is True)
            return self.chat_tool_events(model, fault)
        slots = [] if fault == "no-call" else slots[:1] if fault == "one-call" else slots
        calls = [{"id": f"call_{slot}", "type": "function", "function": {"name": "lookup",
                  "arguments": json.dumps({"slot": slot})}} for slot in slots]
        self.chat_reply(model, {"content": None, "tool_calls": calls})

    def chat_tool_events(self, model, fault):
        def chunk(delta, finish=None):
            return {"model": model, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}

        if fault == "no-call":
            events, stop = [chunk({"content": "I did not call it."})], "stop"
        else:
            index = 1 if fault == "bad-index" else 0
            call = {**CALL, "index": index, "function": {
                "name": "wrong" if fault == "wrong-tool" else "lookup", "arguments": ARGS[:6]}}
            if fault == "missing-id":
                del call["id"]
            if fault == "missing-name":
                del call["function"]["name"]
            tail = {"index": index, "function": {"arguments": ARGS_TAIL.get(fault, ARGS[6:])}}
            events = [chunk({"tool_calls": [call]}), chunk({"tool_calls": [tail]})]
            stop = "stop" if fault == "bad-stop" else "tool_calls"
        self.sse(*events, chunk({}, stop), {"choices": [], "usage": {"total_tokens": 5}}, "[DONE]")

    def messages_tool_events(self, model, blocks, stop):
        events = [{"type": "message_start", "message": {"model": model, "usage": {"input_tokens": 3}}}]
        for index, (block, deltas) in enumerate(blocks):
            events.append({"type": "content_block_start", "index": index, "content_block": block})
            events.extend({"type": "content_block_delta", "index": index, "delta": {"type": kind, field: value}}
                          for kind, field, value in deltas)
            events.append({"type": "content_block_stop", "index": index})
        self.sse(*events, {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 2}},
                 {"type": "message_stop"})

    def messages_tools(self, model, body):
        tool, = body["tools"]
        self.check(tool["name"] == "lookup" and tool["input_schema"]["required"] == ["slot"])
        self.check(body["stream"] is True and (body.get("tool_choice") or {"type": "auto"}) == {"type": "auto"})
        turns, fault = body["messages"], self.server.fault
        self.check(turns[0]["role"] == "user" and "lookup for slot 1" in turns[0]["content"])
        if len(turns) != 1:
            self.check(turns[1] == {"role": "assistant", "content": [THINK, REDACTED, TEXT_BLOCK, TOOL_USE]})
            result, = turns[2]["content"]
            self.check(turns[2]["role"] == "user" and result["type"] == "tool_result" and result["tool_use_id"] == "call_1")
            text = "wrong" if fault == "wrong-result" else result["content"]
            return self.messages_tool_events(model, [({"type": "text", "text": ""}, [("text_delta", "text", text)])], "end_turn")
        if fault in {"no-call", "unsigned-no-call"}:
            blocks = [(TEXT_BLOCK, [])]
            if fault == "unsigned-no-call":
                blocks.insert(0, ({**THINK, "signature": ""}, []))
            return self.messages_tool_events(model, blocks, "end_turn")
        blocks = [({**THINK, "thinking": "", "signature": ""}, [("thinking_delta", "thinking", THINK["thinking"]),
                    ("signature_delta", "signature", "" if fault == "empty-opaque" else TOKEN)]),
                  (REDACTED, []), ({"type": "text", "text": "Checking "}, [("text_delta", "text", "the slot.")]),
                  ({**TOOL_USE, "input": {}, "name": "wrong" if fault == "wrong-tool" else "lookup"},
                   [("input_json_delta", "partial_json", ARGS[:6]),
                    ("input_json_delta", "partial_json", ARGS_TAIL.get(fault, ARGS[6:]))])]
        self.messages_tool_events(model, blocks, "end_turn" if fault == "bad-stop" else "tool_use")

    def minimal(self, model, body):
        tool, = body["tools"]
        self.check(body["reasoning"] == {"effort": "minimal"} and tool["type"] == "function"
                   and tool["name"] == "lookup" and tool["parameters"]["required"] == ["slot"])
        if self.server.fault == "minimal-refused":
            return self.refuse("unsupported_feature", "minimal effort rejected")
        self.send({"model": model, "output": [], "usage": {"total_tokens": 5}})


class ToolCases:
    def test_parallel_tools_accepts_one_with_warning_but_rejects_none(self):
        for fault, state, status in (("one-call", "ok", 0), ("no-call", "FAIL", 1)):
            with self.subTest(fault=fault):
                run, report = self.run_probe("--models", CLAUDE, "--only", "parallel-tools", fault=fault,
                                             rows=[{"id": CLAUDE}])
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                check, = report["models"][0]["checks"]
                self.assertEqual(check["state"], state)
                if status == 0:
                    self.assertEqual(check["warnings"], ["Chat: 1 of 2 function calls in one answer"])

    def test_messages_thinking_uses_adaptive_for_claude_5_and_budget_for_haiku_4_5(self):
        run, report = self.run_probe("--only", "messages-replay,messages-tools", rows=[{"id": CLAUDE}, {"id": HAIKU}])
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertEqual({c["state"] for row in report["models"] for c in row["checks"]}, {"ok"})
        self.assertEqual(report["requests"], 9)

    def test_search_requires_one_completed_search(self):
        for fault, status in ((None, 0), ("no-search", 1)):
            with self.subTest(fault=fault):
                run, _ = self.run_probe("--models", TEXT, "--only", "search", fault=fault)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertIn("search=ok" if not status else "no completed web search", run.stdout)
        run, _ = self.run_probe("--models", "k3,deepseek-flash", "--only", "search", fault="no-search",
                                rows=[{"id": "k3"}, {"id": "deepseek-flash"}])
        self.assertEqual(run.stdout.count("search=n/a"), 2, run.stdout + run.stderr)

    def test_streamed_tools_distinguish_declined_broken_and_wrong_calls(self):
        details = {"bad-json": "invalid response shape or encoding", "wrong-tool": "wrong function or arguments",
                   "wrong-slot": "wrong function arguments", "wrong-result": "wrong function result",
                   "bad-index": "invalid Chat tool call index", "missing-id": "did not start with an ID and name",
                   "missing-name": "did not start with an ID and name"}
        shared = ("no-call", "bad-json", "wrong-tool", "wrong-slot", "bad-stop", "wrong-result")
        cases = [(check, fault) for check in ("tools-stream", "messages-tools") for fault in shared]
        cases.extend(("tools-stream", fault) for fault in ("bad-index", "missing-id", "missing-name"))
        rows = [{"id": CLAUDE}, {"id": TEXT, "thinking": {"levels": ["low", "high"]}}]
        for check, fault in cases:
            with self.subTest(check=check, fault=fault):
                run, report = self.run_probe("--only", check, fault=fault, rows=rows)
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                states = {row["model"]: row["checks"][0]["state"] for row in report["models"]}
                self.assertEqual(states, {CLAUDE: "n/a" if fault == "no-call" else "FAIL", TEXT: "FAIL"}, run.stdout)
                stop_detail = "did not finish with tool_calls" if check == "tools-stream" else "did not stop with tool_use"
                for row in report["models"]:
                    detail = details.get(fault, stop_detail)
                    if fault == "no-call" and row["model"] == CLAUDE:
                        detail = "the model did not call the tool"
                    elif fault == "wrong-slot" and check == "messages-tools":
                        detail = details["wrong-tool"]
                    self.assertIn(detail, row["checks"][0]["detail"], run.stdout)
                self.assertEqual(report["requests"], 5 if fault == "wrong-result" else 3)

    def test_messages_tools_requires_signatures_for_replay_families(self):
        run, report = self.run_probe("--only", "messages-tools", fault="empty-opaque",
                                     rows=[{"id": CLAUDE}, {"id": "gpt-4o"}])
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertEqual({row["model"]: row["checks"][0]["state"] for row in report["models"]},
                         {CLAUDE: "FAIL", "gpt-4o": "n/a"})
        self.assertIn("thinking cannot be sent back", run.stdout)
        self.assertEqual(report["requests"], 3)
        run, _ = self.run_probe("--only", "messages-tools", fault="unsigned-no-call", rows=[{"id": CLAUDE}])
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertIn("thinking cannot be sent back", run.stdout)

    def test_minimal_effort_requires_catalog_level_and_http_200(self):
        rows = [{"id": TEXT, "thinking": {"levels": ["low", "minimal"]}}, {"id": "gpt-5-unlisted"}]
        for fault, status in ((None, 0), ("minimal-refused", 1)):
            with self.subTest(fault=fault):
                run, report = self.run_probe("--only", "effort-minimal", fault=fault, rows=rows)
                self.assertEqual(run.returncode, status, run.stdout + run.stderr)
                self.assertEqual({row["model"]: row["checks"][0]["state"] for row in report["models"]},
                                 {TEXT: "FAIL" if status else "ok", "gpt-5-unlisted": "n/a"})
                self.assertEqual(report["requests"], 2)
