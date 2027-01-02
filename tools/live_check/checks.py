"""Check a response's observable result, not just its HTTP status."""

from dataclasses import dataclass
import base64
import http.client
import json
import re
import secrets
import struct
import time
import zlib

from . import protocols as wire
from .catalog import exception, identity
from .transport import CheckError, error_info, require, retry_delay


@dataclass(frozen=True)
class Result:
    name: str
    state: str
    protocol: str
    request: str
    status: int | None
    detail: str = ""
    warnings: tuple = ()


class NotApplicable(CheckError):
    pass


class Skipped(CheckError):
    pass


class Probe:
    def __init__(self, client, model, name, failed=None):
        self.client = client
        self.model = model
        self.name = name
        self.failed = failed
        self.retried_hold = False
        self.protocol = "-"
        self.request = "-"
        self.status = None
        self.warnings = set()

    def run(self, check):
        try:
            check(self)
            state, detail = "ok", ""
        except NotApplicable as fault:
            state, detail = "n/a", str(fault)
        except Skipped as fault:
            state, detail = "skipped", str(fault)
        except CheckError as fault:
            state, detail = "FAIL", str(fault)
        except (OSError, http.client.HTTPException):
            state, detail = "FAIL", "connection failed or timed out"
        except (ValueError, KeyError, IndexError, TypeError, AttributeError):
            state, detail = "FAIL", "invalid response shape or encoding"
        warnings = tuple(sorted(self.client.safe_detail(text) for text in self.warnings))
        return Result(self.name, state, self.protocol, self.request, self.status, self.client.safe_detail(detail), warnings)

    def send(self, protocol, summary, action, optional=False, success=200):
        self.protocol, self.request, self.status = protocol, summary, None
        while True:
            self.status, headers, data = self.client.exchange(action)
            if self.status == success:
                return data
            code, detail = error_info(data)
            if self.status != 503 or code != "held" or not self.failed:
                break
            if self.retried_hold:
                raise Skipped(f"the model is held after {self.failed}")
            self.retried_hold = True
            delay = retry_delay(headers.get("Retry-After"), limit=65)
            time.sleep(65 if delay is None else delay)
        if optional and code != "retired":
            reason = exception(self.model, self.name, code)
            if self.name == "count":
                if self.status == 400 and reason:
                    raise NotApplicable(reason)
            elif (self.status in (400, 403, 404, 405, 415, 422) and (code == "unsupported" or reason)
                  or self.status == 501 and code == "realtime-stub" and reason):
                raise NotApplicable(reason or detail)
        raise CheckError(detail)

    def http(self, protocol, path, description, body, headers=None, *,
             optional=False, raw=False, stream=False, used_model=None):
        summary = f"POST {path} ({description})"
        if protocol == "Gemini":
            summary = f"POST /v1beta/models/{{model}}:{path.split(':')[-1]} ({description})"
        data = self.send(protocol, summary, lambda: self.client.http(path, body, headers), optional)
        if raw:
            return data
        try:
            reply = wire.sse(data) if stream else json.loads(data)
        except ValueError:
            raise CheckError("invalid response shape or encoding: " + data.decode("utf-8", "replace")) from None
        rows = list(reply) if stream else [reply]
        if stream:
            rows.extend(obj for e in reply for key in ("message", "response") if isinstance(obj := e.get(key), dict))
        self.observe(rows, wire.stream_usage(reply) if stream else wire.usage(reply), used_model)
        for row in rows:
            if row.get("error") is not None or row.get("type") in {"error", "response.failed", "response.incomplete"}:
                failure = row.get("response") or row
                _, detail = error_info(json.dumps(failure).encode())
                raise CheckError(detail)
        return reply

    def observe(self, rows, tokens, used_model=None):
        self.client.account(tokens)
        model = used_model or self.model
        for row in rows:
            reported = row.get("model") or row.get("modelVersion")
            if isinstance(reported, str) and reported != model.id and model.family:
                family, _ = identity(reported)
                if family and family != model.family:
                    self.warnings.add(f"{self.protocol}: model family {family} differs from {model.family}")

    def allow_exception(self, code):
        if reason := exception(self.model, self.name, code):
            raise NotApplicable(reason)

    def require_opaque(self, values):
        if not values:
            self.allow_exception("no-thinking")
        if not all(isinstance(value, str) and value.strip() for value in values):
            self.allow_exception("no-opaque")
            raise CheckError("thinking cannot be sent back")


def number_is(text, expected):
    return isinstance(text, str) and text.strip().rstrip(".") == expected


def answer(probe, protocol, stream):
    path, body, headers = wire.prompt_request(protocol, probe.model.id, stream)
    if probe.model.effort:
        if protocol == "Chat":
            body["reasoning_effort"] = probe.model.effort
        if protocol == "Responses":
            body["reasoning"] = {"effort": probe.model.effort}
    reply = probe.http(protocol, path, "compute 17 + 26; streamed" if stream else "compute 17 + 26; plain",
                       body, headers, stream=stream)
    if stream:
        text, final_text = wire.STREAM[protocol](reply)
        require(final_text is None or final_text == text, f"final text differs from streamed text: {final_text}")
        usage = wire.stream_usage(reply)
    else:
        text, usage = wire.TEXT[protocol](reply), wire.usage(reply)
    require(number_is(text, wire.TOTAL), f"wrong sum (expected 43): {text}")
    require(usage > 0, "zero or missing usage")


LOOKUP = {"type": "function", "function": {
    "name": "lookup", "description": "Look up an opaque word by its slot number.",
    "parameters": {"type": "object", "properties": {"slot": {"type": "integer"}},
                   "required": ["slot"], "additionalProperties": False},
}}


LOOKUP_PROMPT = "Call lookup for slot 1, then reply with only its result. Do not guess."


def is_claude(probe):
    return (probe.model.family or "").startswith("claude")


def allow_declined_tool(probe, calls, normal_answer):
    if not calls and normal_answer and is_claude(probe):
        raise NotApplicable("the model did not call the tool")


def tools(probe, slots, stream=False):
    prompt = (LOOKUP_PROMPT
              if slots == [1] else "In this one answer, call lookup twice, once for slot 1 and once for slot 2.")
    history = [wire.user(prompt)]
    # Newer Claude models refuse a forced call, and Meta's models take no choice but `auto`.
    meta = probe.model.family == "muse"
    choice = "auto" if meta or is_claude(probe) else "required"
    controls = {"tools": [LOOKUP], "tool_choice": choice, "max_completion_tokens": 1024}
    if len(slots) == 2:
        controls["parallel_tool_calls"] = True
    controls.update(chat_effort(probe, probe.model.deep if stream else None))
    request = wire.chat(probe.model.id, history, **controls)
    if stream:
        request.update(stream=True, stream_options={"include_usage": True})
    reply = probe.http("Chat", wire.CHAT, f"request {len(slots)} function call(s)", request,
                       optional=True, stream=stream)
    if stream:
        first, finish = wire.chat_tool_stream(reply)
        allow_declined_tool(probe, first["tool_calls"], finish == "stop")
        require(finish == "tool_calls", "Chat stream did not finish with tool_calls")
    else:
        first = wire.chat_message(reply)
    calls = first.get("tool_calls") or []
    require(0 < len(calls) <= len(slots), f"expected {len(slots)} function call(s) in one answer, got {len(calls)}")
    if len(calls) < len(slots):
        # The model decides this; only a wrong or broken call is a fault.
        probe.warnings.add(f"Chat: {len(calls)} of {len(slots)} function calls in one answer")
    ids, seen = set(), []
    for call in calls:
        function = call["function"]
        slot = json.loads(function["arguments"])["slot"]
        require(call["type"] == "function" and function["name"] == "lookup" and type(slot) is int,
                "wrong function or arguments")
        require(isinstance(call["id"], str) and call["id"] and call["id"] not in ids, "missing or duplicate call ID")
        ids.add(call["id"])
        seen.append(slot)
    require(len(set(seen)) == len(seen) and set(seen) <= set(slots), "wrong function arguments")
    if len(slots) == 1:
        word = "lapwing-" + secrets.token_hex(4)
        history.extend([first, {"role": "tool", "tool_call_id": calls[0]["id"], "content": word}])
        # Not `none`: small models then often say that they have no access to the tool's result.
        controls.update(tool_choice="auto")
        follow = wire.chat(probe.model.id, history, **controls)
        reply = probe.http("Chat", wire.CHAT, "return the function result", follow)
        text = wire.TEXT["Chat"](reply)
        require(isinstance(text, str) and text.strip() == word, f"wrong function result: {text}")


def messages_tools(probe):
    history = [wire.user(LOOKUP_PROMPT)]
    function = LOOKUP["function"]
    tool = {"name": function["name"], "description": function["description"], "input_schema": function["parameters"]}
    extra = {**messages_thinking(probe), "stream": True, "tools": [tool], "tool_choice": {"type": "auto"}}
    first = probe.http("Messages", wire.MESSAGES, "stream one function call",
                       wire.messages(probe.model.id, history, **extra), wire.ANTHROPIC, optional=True, stream=True)
    blocks, stop = wire.messages_tool_stream(first)
    calls = [block for block in blocks if block["type"] == "tool_use"]
    signatures = thinking_values(blocks)
    if not calls and is_claude(probe):
        probe.require_opaque(signatures)
    allow_declined_tool(probe, calls, stop in {"end_turn", "stop_sequence"})
    require(stop == "tool_use", "Messages stream did not stop with tool_use")
    require(len(calls) == 1, f"expected one tool_use block, got {len(calls)}")
    call = calls[0]
    slot = call["input"]["slot"]
    require(call["name"] == "lookup" and type(slot) is int and slot == 1, "wrong function or arguments")
    require(isinstance(call["id"], str) and call["id"], "missing call ID")
    probe.require_opaque(signatures)
    word = "lapwing-" + secrets.token_hex(4)
    history.extend([{"role": "assistant", "content": blocks},
                    wire.user([{"type": "tool_result", "tool_use_id": call["id"], "content": word}])])
    reply = probe.http("Messages", wire.MESSAGES, "return the function result",
                       wire.messages(probe.model.id, history, **extra), wire.ANTHROPIC, stream=True)
    text, _ = wire.messages_stream(reply)
    require(text.strip() == word, f"wrong function result: {text}")


def chat_effort(probe, level=None):
    level = level or probe.model.effort
    return {"reasoning_effort": level} if level else {}


def response_effort(probe, level=None):
    level = level or probe.model.effort
    return {"reasoning": {"effort": level}} if level else {}


def effort_minimal(probe):
    if not probe.model.minimal:
        raise NotApplicable("the model does not list minimal effort")
    tool = {"type": "function", **LOOKUP["function"]}
    body = wire.responses(probe.model.id, "Reply with OK.", tools=[tool], max_output_tokens=wire.LIMIT,
                          **response_effort(probe, "minimal"))
    probe.http("Responses", wire.RESPONSES, "request minimal effort with one function tool", body)


def schema(probe):
    shape = {"type": "object", "properties": {"sum": {"type": "integer"}},
             "required": ["sum"], "additionalProperties": False}
    fmt = {"type": "json_schema", "json_schema": {"name": "result", "strict": True, "schema": shape}}
    request = wire.chat(probe.model.id, [wire.user("Compute 17 + 26. Put the result in the JSON field sum.")],
                        response_format=fmt, max_completion_tokens=wire.LIMIT, **chat_effort(probe))
    answer = probe.http("Chat", wire.CHAT, "compute a JSON schema result", request, optional=True)
    text = wire.TEXT["Chat"](answer)
    try:
        value = json.loads(text)
    except (ValueError, TypeError):
        value = None
    require(isinstance(value, dict) and value.keys() == {"sum"} and type(value["sum"]) is int
            and value["sum"] == int(wire.TOTAL), f"answer does not match the schema and expected sum: {text}")


def red_png():
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data))

    size = 256  # some models guess the color of a smaller picture
    scanlines = (b"\0" + bytes((255, 0, 0)) * size) * size
    header = struct.pack(">IIBBBBB", size, size, 8, 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header) + chunk(b"IDAT", zlib.compress(scanlines)) + chunk(b"IEND", b"")


def vision(probe):
    picture = base64.b64encode(red_png()).decode("ascii")
    turn = wire.user([{"type": "input_image", "image_url": "data:image/png;base64," + picture},
                      {"type": "input_text", "text": "What solid color fills this image? One word only."}])
    body = wire.responses(probe.model.id, [turn], max_output_tokens=wire.LIMIT, **response_effort(probe))
    reply = probe.http("Responses", wire.RESPONSES, "name the color of a solid PNG", body, optional=True)
    text = wire.response_text(reply)
    if text.strip().lower().rstrip(".") != "red":
        probe.allow_exception("wrong-color")
        raise CheckError(f"wrong image color (expected red): {text}")


REPLAY = "Compute 173 * 239 + 5. Think before replying with just the number."
NEXT = wire.user("Add 1 to the answer you just gave. Reply with the number only.")


def replay_number(text, turn):
    # Some models write their calculation first; the answer is the last number.
    numbers = re.findall(r"[+-]?[0-9][0-9,]*", text)
    require(numbers, f"{turn} did not return an integer: {text}")
    return int(numbers[-1].replace(",", ""))


def check_replay_answer(text, expected):
    require(replay_number(text, "second turn") == expected, f"wrong second-turn result (expected {expected}): {text}")


def responses_replay(probe):
    history = [wire.user(REPLAY)]
    extra = {"include": ["reasoning.encrypted_content"], "max_output_tokens": 6000,
             **response_effort(probe, probe.model.deep)}
    first = probe.http("Responses", wire.RESPONSES, "first turn with encrypted reasoning requested",
                       wire.responses(probe.model.id, history, **extra), optional=True)
    output = first["output"]
    details = (first.get("usage") or {}).get("output_tokens_details") or {}
    if details.get("reasoning_tokens") == 0:
        probe.allow_exception("no-thinking")
    probe.require_opaque([item.get("encrypted_content") for item in output if item.get("type") == "reasoning"])
    expected = replay_number(wire.response_text(first), "first turn") + 1
    follow = wire.responses(probe.model.id, history + output + [NEXT], **extra)
    second = probe.http("Responses", wire.RESPONSES, "replay the complete first-turn output unchanged", follow)
    check_replay_answer(wire.response_text(second), expected)


def messages_thinking(probe):
    extra = {"thinking": {"type": "enabled", "budget_tokens": 4096}, "max_tokens": 6000}
    name = probe.model.id.lower().split("/")[-1]
    # Claude takes a thinking budget up to 4.5 and an effort from 4.6 on.
    if re.match(r"claude-(?!3|(?:opus|sonnet|haiku)-4(?:[.-][0-5])?(?![0-9.]|-[0-9](?![0-9])))", name):
        extra["thinking"] = {"type": "adaptive"}
        extra["output_config"] = {"effort": "high"}
    return extra


def thinking_values(blocks):
    fields = {"thinking": "signature", "redacted_thinking": "data"}
    return [block.get(fields[block["type"]]) for block in blocks if block.get("type") in fields]


def messages_replay(probe):
    history = [wire.user(REPLAY)]
    extra = messages_thinking(probe)
    first = probe.http("Messages", wire.MESSAGES, "first turn with thinking requested",
                       wire.messages(probe.model.id, history, **extra), wire.ANTHROPIC, optional=True)
    blocks = first["content"]
    probe.require_opaque(thinking_values(blocks))
    expected = replay_number(wire.message_text(first), "first turn") + 1
    turn = {"role": "assistant", "content": blocks}
    second = probe.http("Messages", wire.MESSAGES, "replay the complete first-turn content unchanged",
                        wire.messages(probe.model.id, history + [turn, NEXT], **extra), wire.ANTHROPIC)
    check_replay_answer(wire.message_text(second), expected)


def compact(probe, trigger):
    word = "lapwing-" + secrets.token_hex(4)
    history = [wire.user("Choose an exact code word to remember for a later turn."),
               {"type": "message", "role": "assistant", "content": [
                   {"type": "output_text", "text": f"The exact code word is {word}."}]}]
    path = wire.RESPONSES if trigger else wire.RESPONSES + "/compact"
    if trigger:
        request = wire.responses(probe.model.id, history + [{"type": "compaction_trigger"}])
    else:
        request = {"model": probe.model.id, "input": history}
    first = probe.http("Responses", path, "compact history containing a code word", request, optional=True)
    output = first["output"]
    require(any(item.get("type") == "compaction" and item.get("encrypted_content") for item in output),
            "no compaction capsule returned")
    # The endpoint may keep verbatim turns; only the capsule should give away the word.
    compacted = [item for item in output if item.get("type") == "compaction"
                 or (item.get("role") == "user" and word not in json.dumps(item))]
    follow = wire.responses(probe.model.id, compacted + [wire.user("Repeat the exact code word only.")],
                            max_output_tokens=wire.LIMIT, **response_effort(probe))
    second = probe.http("Responses", wire.RESPONSES, "recall the code word from the compacted history", follow)
    text = wire.response_text(second)
    # Models may quote the word or set it as code.
    require(text.strip().lower().strip("`\"'*.") == word, f"compaction forgot the code word: {text}")


def count(probe):
    body = {"model": probe.model.id, "input": "Please count these tokens."}
    reply = probe.http("Responses", wire.RESPONSES + "/input_tokens", "count input tokens", body, optional=True)
    require(wire.number(reply.get("input_tokens")) > 0, "zero or missing token count")


def search(probe):
    prompt = ("Search the web on official sites: find the latest stable Rust release "
              "and the latest stable Python release. Give both version numbers with their sources.")
    body = wire.responses(probe.model.id, prompt, tools=[{"type": "web_search"}],
                          max_output_tokens=wire.LIMIT, **response_effort(probe))
    reply = probe.http("Responses", wire.RESPONSES, "search for two release versions", body, optional=True)
    queries, searches = set(), 0
    for item in reply["output"]:
        if item.get("type") != "web_search_call" or item.get("status") != "completed":
            continue
        action = item.get("action") or {}
        if action.get("type") != "search":
            continue
        values = action.get("queries") or ([action["query"]] if action.get("query") else [])
        if values:
            queries.update(q.strip().lower() for q in values if isinstance(q, str) and q.strip())
        else:
            searches += 1
    text = wire.response_text(reply)
    if not searches and not queries:
        probe.allow_exception("no-search")
        raise CheckError(f"no completed web search: {text}")
    versions = re.findall(r"\b[0-9]+\.[0-9]+(?:\.[0-9]+)?\b", text)
    require(len(set(versions)) >= 2, f"search answer did not report both versions: {text}")
