"""Probe image generation and a short speech round trip without saving media."""

import base64
import io
import re
import secrets
import wave

from . import protocols as wire
from .transport import require


PICTURE = "A simple drawing of one small red square on a white background."
SPOKEN = "Blue birds fly over quiet hills."


def inline(reply, kind):
    return [part["inlineData"] for candidate in reply["candidates"]
            for part in candidate.get("content", {}).get("parts", [])
            if part.get("inlineData", {}).get("mimeType", "").lower().startswith(kind + "/")]


def picture(probe):
    if (probe.model.family or "").startswith("gemini"):
        path, body = wire.gemini(probe.model.id, [{"text": PICTURE}])
        body["generationConfig"] = {"responseModalities": ["TEXT", "IMAGE"]}
        reply = probe.http("Gemini", path, "generate one picture", body)
        images = [part["data"] for part in inline(reply, "image")]
    else:
        body = {"model": probe.model.id, "prompt": PICTURE, "n": 1, "size": "1024x1024"}
        # OpenAI's image models always answer with the picture itself and refuse the field.
        if probe.model.family != "gpt-image":
            body["response_format"] = "b64_json"
        reply = probe.http("Images", "/v1/images/generations", "generate one picture", body)
        images = [item["b64_json"] for item in reply["data"]]
    require(len(images) == 1, "expected one generated picture")
    data = base64.b64decode(images[0], validate=True)
    require(data.startswith((b"\x89PNG\r\n\x1a\n", b"\xff\xd8\xff"))
            or (data.startswith(b"RIFF") and data[8:12] == b"WEBP"), "invalid generated picture")


def transcript_request(audio, model):
    boundary = "live-check-" + secrets.token_hex(16)
    body = (f'--{boundary}\r\nContent-Disposition: form-data; name="model"\r\n\r\n{model}\r\n'
            f'--{boundary}\r\nContent-Disposition: form-data; name="response_format"\r\n\r\njson\r\n'
            f'--{boundary}\r\nContent-Disposition: form-data; name="file"; filename="speech.wav"\r\n'
            "Content-Type: audio/wav\r\n\r\n").encode() + audio + f"\r\n--{boundary}--\r\n".encode()
    return body, {"Content-Type": f"multipart/form-data; boundary={boundary}"}


def generate_speech(probe):
    if not (probe.model.family or "").startswith("gemini"):
        request = {"model": probe.model.id, "voice": "alloy", "input": SPOKEN, "response_format": "wav"}
        return probe.http("Audio", "/v1/audio/speech", "speak six words", request, raw=True)
    path, body = wire.gemini(probe.model.id, [{"text": "Say exactly: " + SPOKEN}])
    body["generationConfig"] = {"responseModalities": ["AUDIO"], "speechConfig": {
        "voiceConfig": {"prebuiltVoiceConfig": {"voiceName": "Kore"}}}}
    reply = probe.http("Gemini", path, "speak six words", body)
    audio = inline(reply, "audio")
    require(len(audio) == 1, "expected one generated audio part")
    data = base64.b64decode(audio[0]["data"], validate=True)
    mime = audio[0]["mimeType"].lower()
    if mime == "audio/wav":
        return data
    require(mime.startswith(("audio/l16", "audio/pcm")), "expected PCM or WAV speech")
    option = re.search(r";\s*rate=(\d+)", mime)
    rate = int(option[1]) if option else 24000
    require(0 < rate <= 192000, "invalid speech sample rate")
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wr:
        wr.setparams((1, 2, rate, 0, "NONE", "not compressed"))
        wr.writeframes(data)
    return buf.getvalue()


def speech(probe, transcriber):
    data = generate_speech(probe)
    try:
        with wave.open(io.BytesIO(data)) as audio:
            require(audio.readframes(1), "empty generated speech")
    except (wave.Error, EOFError):
        require(False, "invalid WAV from speech generation")
    if transcriber is None:
        probe.allow_exception("no-transcriber")
    if transcriber.kind == "text":
        parts = [{"inlineData": {"mimeType": "audio/wav", "data": base64.b64encode(data).decode()}},
                 {"text": "Transcribe this speech exactly. Reply with only the words spoken."}]
        path, body = wire.gemini(transcriber.id, parts)
        reply = probe.http("Gemini", path, "transcribe the generated WAV", body, optional=True,
                           used_model=transcriber)
        text = wire.gemini_text(reply)
    else:
        body, headers = transcript_request(data, transcriber.id)
        reply = probe.http("Audio", "/v1/audio/transcriptions", "transcribe the generated WAV", body, headers,
                           used_model=transcriber)
        text = reply["text"]
    require(re.findall(r"\w+", text.casefold()) == re.findall(r"\w+", SPOKEN.casefold()),
            f"transcription changed the words: {text}")
