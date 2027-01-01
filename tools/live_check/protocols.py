"""Build the four text requests and read their buffered and streamed answers."""

import json
from urllib.parse import quote

from .transport import require


CHAT = "/v1/chat/completions"
RESPONSES = "/v1/responses"
MESSAGES = "/v1/messages"
ANTHROPIC = {"anthropic-version": "2023-06-01"}
SUM = "Compute 17 + 26. Reply with the number only."
TOTAL = str(17 + 26)
# Room for the thinking that some models do unasked; a model that is done stops earlier.
LIMIT = 2048


def user(text):
    return {"role": "user", "content": text}


def chat(model, messages, **extra):
    return {"model": model, "messages": messages, **extra}


def responses(model, content, **extra):
    return {"model": model, "input": content, "store": False, **extra}


def messages(model, content, **extra):
    return {"model": model, "messages": content, "max_tokens": LIMIT, **extra}


def gemini(model, parts, stream=False):
    action = "streamGenerateContent?alt=sse" if stream else "generateContent"
    path = f"/v1beta/models/{quote(model, safe='')}:{action}"
    return path, {"contents": [{"role": "user", "parts": parts}], "generationConfig": {"maxOutputTokens": LIMIT}}


def prompt_request(protocol, model, stream):
    if protocol == "Chat":
        body = chat(model, [user(SUM)], stream=stream, max_completion_tokens=LIMIT)
        if stream:
            body["stream_options"] = {"include_usage": True}
        return CHAT, body, None
    if protocol == "Responses":
        return RESPONSES, responses(model, SUM, stream=stream, max_output_tokens=LIMIT), None
    if protocol == "Messages":
        return MESSAGES, messages(model, [user(SUM)], stream=stream), ANTHROPIC
    path, body = gemini(model, [{"text": SUM}], stream)
    return path, body, None


def number(value):
    return value if type(value) is int and value >= 0 else 0


def tokens(usage):
    if not isinstance(usage, dict):
        return 0
    for total in ("total_tokens", "totalTokenCount"):
        if total in usage:
            return number(usage[total])
    components = ("input_tokens", "output_tokens", "cache_creation_input_tokens", "cache_read_input_tokens")
    if "prompt_tokens" in usage or "completion_tokens" in usage:
        components = ("prompt_tokens", "completion_tokens")
    if "promptTokenCount" in usage or "candidatesTokenCount" in usage:
        components = ("promptTokenCount", "candidatesTokenCount", "thoughtsTokenCount", "toolUsePromptTokenCount")
    return sum(number(usage.get(key)) for key in components)


def usage(reply):
    return tokens(reply.get("usage") or reply.get("usageMetadata"))


def response_text(reply):
    return "".join(part["text"] for item in reply["output"] if item.get("type") == "message"
                   for part in item["content"] if part.get("type") == "output_text")


def message_text(reply):
    return "".join(block["text"] for block in reply["content"] if block.get("type") == "text")


def gemini_text(reply):
    candidates = reply.get("candidates") or []
    content = candidates[0].get("content", {}) if candidates else {}
    return "".join(part.get("text", "") for part in content.get("parts", []) if not part.get("thought"))


def chat_message(reply):
    return reply["choices"][0]["message"]


TEXT = {"Chat": lambda reply: chat_message(reply)["content"], "Responses": response_text,
        "Messages": message_text, "Gemini": gemini_text}


def sse(data):
    events, lines = [], []
    for line in data.decode("utf-8-sig").splitlines():
        if line.startswith("data:"):
            lines.append(line[5:].removeprefix(" "))
        elif not line and lines:
            payload = "\n".join(lines)
            events.append({"type": "[DONE]"} if payload.strip() == "[DONE]" else json.loads(payload))
            lines.clear()
    require(not lines and events, "empty or truncated event stream")
    return events


def chat_stream(events):
    text = ""
    for event in events:
        for choice in event.get("choices") or []:
            if choice.get("index", 0) == 0:
                text += choice.get("delta", {}).get("content") or ""
    require(events[-1].get("type") == "[DONE]", "stream has no Chat [DONE] marker")
    return text, None


def chat_tool_stream(events):
    require(events[-1].get("type") == "[DONE]", "stream has no Chat [DONE] marker")
    turn = {"role": "assistant", "content": None, "tool_calls": []}
    calls, finish = turn["tool_calls"], None
    for event in events:
        for choice in event.get("choices") or []:
            if choice.get("index", 0) != 0:
                continue
            require(finish is None, "Chat stream continued after its finish reason")
            delta = choice.get("delta", {})
            for field in ("content", "reasoning_content"):
                if delta.get(field) is not None:
                    turn[field] = (turn.get(field) or "") + delta[field]
            parts = delta.get("tool_calls")
            require(parts is None or isinstance(parts, list), "invalid Chat tool call list")
            for part in parts or []:
                index = part["index"]
                require(type(index) is int and 0 <= index <= len(calls), "invalid Chat tool call index")
                function = part["function"]
                if index == len(calls):
                    require(isinstance(part.get("id"), str) and part["id"]
                            and isinstance(function.get("name"), str) and function["name"],
                            "Chat tool call did not start with an ID and name")
                    calls.append({"id": part["id"], "type": part["type"],
                                  "function": {"name": function["name"], "arguments": ""}})
                call = calls[index]
                require(all(part.get(key) in (None, call[key]) for key in ("id", "type"))
                        and function.get("name") in (None, call["function"]["name"]),
                        "Chat tool call changed its ID, type or name")
                call["function"]["arguments"] += function.get("arguments", "")
            finish = choice.get("finish_reason")
    return turn, finish


def responses_stream(events):
    text = "".join(event["delta"] for event in events if event.get("type") == "response.output_text.delta")
    if events[-1].get("type") == "[DONE]":
        events = events[:-1]
    final = [event["response"] for event in events if event.get("type") == "response.completed"]
    require(len(final) == 1 and events[-1].get("type") == "response.completed",
            "stream has no single terminal response.completed event")
    return text, response_text(final[0])


def messages_stream(events):
    blocks = []
    for event in events:
        if event.get("type") == "content_block_start" and event["content_block"].get("type") == "text":
            blocks.append(event["content_block"].get("text", ""))
        if event.get("type") == "content_block_delta" and event["delta"].get("type") == "text_delta":
            blocks.append(event["delta"]["text"])
    require(events[-1].get("type") == "message_stop", "stream has no Messages stop event")
    return "".join(blocks), None


MESSAGE_FIELDS = {"text_delta": ("text", "text"), "thinking_delta": ("thinking", "thinking"),
                  "signature_delta": ("thinking", "signature")}


def messages_tool_stream(events):
    require(events[-1].get("type") == "message_stop", "stream has no Messages stop event")
    blocks, active, inputs, stop = [], set(), {}, None
    for event in events:
        kind = event.get("type")
        if kind in {"content_block_start", "content_block_delta", "content_block_stop"}:
            index = event["index"]
            require(type(index) is int and stop is None, "invalid Messages block index or order")
            if kind == "content_block_start":
                require(index == len(blocks), "invalid Messages block index")
                blocks.append(event["content_block"].copy())
                active.add(index)
                if blocks[index]["type"] == "tool_use":
                    inputs[index] = ""
                continue
            require(index in active, "Messages block is not open")
            if kind == "content_block_stop":
                active.remove(index)
                if index in inputs:
                    blocks[index]["input"] = json.loads(inputs[index])
                continue
            block, delta = blocks[index], event["delta"]
            if delta["type"] == "input_json_delta":
                inputs[index] += delta["partial_json"]
            elif delta["type"] == "citations_delta" and block["type"] == "text":
                block.setdefault("citations", []).append(delta["citation"])
            else:
                block_type, field = MESSAGE_FIELDS[delta["type"]]
                require(block["type"] == block_type, "Messages delta does not match its block")
                block[field] = block.get(field, "") + delta[field]
        elif kind == "message_delta" and (reason := event["delta"].get("stop_reason")) is not None:
            require(stop is None and not active, "Messages stop reason arrived before blocks closed or more than once")
            stop = reason
    require(not active, "Messages stream left a block open")
    return blocks, stop


def gemini_stream(events):
    require(any(c.get("finishReason") for e in events for c in e.get("candidates", [])),
            "stream has no Gemini finish reason")
    return "".join(gemini_text(event) for event in events), None


STREAM = {"Chat": chat_stream, "Responses": responses_stream, "Messages": messages_stream, "Gemini": gemini_stream}


def stream_usage(events):
    if final := next((e["response"] for e in events if e.get("type") == "response.completed"), None):
        return usage(final)
    # Messages reports input at message_start and cumulative output at message_delta.
    merged = {}
    for event in events:
        initial = event.get("message", {}).get("usage") if event.get("type") == "message_start" else None
        merged.update(initial or event.get("usage") or event.get("usageMetadata") or {})
    return tokens(merged)
