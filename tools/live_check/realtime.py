"""Read the public Realtime API over a client WebSocket."""

import base64
from contextlib import closing
import hashlib
import http.client
import json
import os
import struct
import time
from urllib.parse import quote

from . import protocols as wire
from .transport import error_info, read, require


GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"
LIMIT = 1024 * 1024


def send(socket, opcode, data=b""):
    length = len(data)
    frame = bytes([0x80 | opcode])
    frame += bytes([0x80 | length]) if length < 126 else b"\xfe" + struct.pack(">H", length)
    mask = os.urandom(4)
    socket.sendall(frame + mask + bytes(byte ^ mask[i % 4] for i, byte in enumerate(data)))


def exact(reader, length):
    data = reader.read(length)
    require(len(data) == length, "Realtime socket ended before the answer")
    return data


def frame(reader):
    flags, size = exact(reader, 2)
    require(not flags & 0x70 and not size & 0x80, "invalid Realtime frame")
    opcode = flags & 15
    if size == 126:
        size = int.from_bytes(exact(reader, 2), "big")
    elif size == 127:
        size = int.from_bytes(exact(reader, 8), "big")
    final = bool(flags & 0x80)
    require(size <= LIMIT and (opcode < 8 or (final and size < 126)), "invalid Realtime frame size")
    return final, opcode, exact(reader, size)


def events(socket, reader):
    partial = bytearray()
    continuing = False
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        final, opcode, data = frame(reader)
        if opcode == 9:
            send(socket, 10, data)
        if opcode == 8:
            break
        if opcode in (9, 10):
            continue
        require(opcode == (0 if continuing else 1), "unexpected Realtime frame type")
        partial.extend(data)
        require(len(partial) <= LIMIT, "Realtime message exceeds the read limit")
        if final:
            yield json.loads(partial)
            partial.clear()
        continuing = not final


def talk(socket, reader):
    prompt = {"type": "conversation.item.create", "item": {"type": "message", "role": "user",
                                                            "content": [{"type": "input_text", "text": wire.SUM}]}}
    send(socket, 1, json.dumps(prompt).encode())
    send(socket, 1, b'{"type":"response.create","response":{"output_modalities":["text"]}}')
    result = []
    for event in events(socket, reader):
        if event.get("type") in {"error", "response.done"}:
            result.append(event)
            break
        if event.get("type") in {"session.created", "response.output_text.delta", "response.text.delta"}:
            result.append(event)
        require(len(result) < 512, "too many Realtime response events")
    send(socket, 8, struct.pack(">H", 1000))
    return result


def upgrade(client, path):
    key = base64.b64encode(os.urandom(16)).decode()
    accept = base64.b64encode(hashlib.sha1((key + GUID).encode()).digest()).decode()
    headers = {**client.auth, "Upgrade": "websocket", "Connection": "Upgrade", "Sec-WebSocket-Key": key,
               "Sec-WebSocket-Version": "13"}
    with closing(client.connection()) as conn:
        conn.request("GET", path, headers=headers)
        # Keep the response's buffered reader: it may already hold the first frame.
        with closing(http.client.HTTPResponse(conn.sock)) as reply:
            reply.begin()
            if reply.status != 101:
                return reply.status, reply.headers, read(reply)
            valid = (reply.headers.get("Upgrade", "").lower() == "websocket"
                     and "upgrade" in reply.headers.get("Connection", "").lower().replace(" ", "").split(",")
                     and reply.headers.get("Sec-WebSocket-Accept") == accept)
            require(valid, "invalid WebSocket upgrade response")
            return 101, reply.headers, talk(conn.sock, reply.fp)


def check(probe):
    path = "/v1/realtime?model=" + quote(probe.model.id, safe="")
    events = probe.send("Realtime", "GET /v1/realtime?model={model} (one typed message)",
                        lambda: upgrade(probe.client, path), optional=True, success=101)
    require(bool(events), "Realtime session ended without an answer")
    terminal = events[-1]
    if terminal.get("type") == "error":
        _, detail = error_info(json.dumps(terminal).encode())
        require(False, detail)
    require(any(event.get("type") == "session.created" for event in events), "missing Realtime session.created")
    require(terminal.get("type") == "response.done", "missing Realtime response.done")
    reply = terminal["response"]
    rows = [reply] + [event["session"] for event in events if event.get("type") == "session.created"]
    probe.observe(rows, wire.usage(reply))
    if reply.get("status") != "completed":
        _, detail = error_info(json.dumps(reply.get("status_details") or reply).encode())
        require(False, f"Realtime response did not complete: {detail}")
    parts = [part for item in reply["output"] if item.get("role") == "assistant" for part in item["content"]]
    text = "".join(part["text"] for part in parts if part.get("type") in {"text", "output_text"})
    expected = (wire.TOTAL,)
    if not text and probe.model.family == "grok-voice":
        text = "".join(part.get("transcript") or "" for part in parts if part.get("type") in {"audio", "output_audio"})
        expected += ("forty-three", "forty three")
    require(text.strip().lower().rstrip(".") in expected, f"wrong Realtime sum (expected 43): {text}")
