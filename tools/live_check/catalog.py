"""Select listed models and explain known capability refusals in one place."""

from dataclasses import dataclass
import re

from .transport import require


FAMILIES = (
    (r"gpt-realtime|gpt-(?:4o|4o-mini)-realtime", "realtime", "openai"),
    (r"grok-(?:voice-)?tts", "speech", "xai"),
    (r"tts-[0-9]|gpt-4o-mini-tts", "speech", "openai"),
    (r"grok-stt", "grok-stt", "xai"),
    (r"grok-voice[^.-]*", "grok-voice", "xai"),
    (r"grok-imagine-image", "grok-image", "xai"),
    (r"grok-imagine-video", "grok-video", "xai"),
    (r"grok-[0-9]{1,3}", None, "xai"),
    (r"grok", "grok", "xai"),
    (r"gpt-image|dall-e|codex", None, "openai"),
    (r"gpt-[0-9]{1,3}[a-z]?|o[1-9]", None, "openai"),
    (r"claude-(?:opus|sonnet|haiku)|claude", None, "anthropic"),
    (r"gemini-[0-9]{1,3}|gemini|imagen", None, "google"),
    (r"k[0-9]+", "kimi", None),
    (r"deepseek|qwen|kimi|minimax|muse|glm|llama|mistral", None, None),
)

REPLAY_CHECKS = ("responses-replay", "messages-replay")
SIGNED_THINKING = r"gpt-(?:[5-9]|[1-9][0-9]+)[a-z]?|o[1-9]|grok.*|claude.*|gemini.*"
EXCEPTIONS = (
    (r".*", REPLAY_CHECKS, "no-thinking", "the model did not think"),
    (rf"(?!(?:{SIGNED_THINKING})$).+", (*REPLAY_CHECKS, "messages-tools"), "no-opaque",
     "this family does not expose replayable thinking"),
    (r"gpt-[0-9]+[a-z]?|o[1-9]|codex", ("count",), "no-count", "this sign-in has no token-counting endpoint"),
    (r"gemini(?:-[0-9]+)?|muse|deepseek|kimi", ("count",), "no-count", "this account has no token-counting endpoint"),
    (r"grok-4\.5(?:[-.].*)?", ("vision",), "wrong-color", "this model does not receive images on the sign-in route"),
    (r"deepseek|kimi", ("search",), "no-search", "the provider ignores the web search tool"),
    (r".*", ("speech",), "no-transcriber", "no transcription model is listed"),
    (r"realtime", ("realtime",), "realtime-stub", "the upstream rejects direct Realtime WebSockets"),
    (r".*", ("compact-endpoint",), "unsupported", "the provider does not implement the compact endpoint"),
    (r".*", ("compact-trigger",), "unsupported", "the provider does not implement the compaction trigger"),
)


def identity(model):
    name = model.lower().split("/")[-1]
    for pattern, label, owner in FAMILIES:
        if match := re.match(rf"(?:{pattern})(?=-|\.|$)", name):
            return label or match[0], owner
    return None, None


@dataclass(frozen=True)
class Model:
    id: str
    provider: str
    family: str | None
    kind: str
    audio_input: bool
    effort: str | None
    deep: str | None
    minimal: bool

    @classmethod
    def from_row(cls, row):
        name = row["id"]
        require(isinstance(name, str) and name, "model list contains an invalid identifier")
        family, owner = identity(name)
        kind = modality(row, name, family)
        audio_input = "audio" in modalities(row, "input")
        levels = (row.get("thinking") or {}).get("levels", [])
        effort = next((level for level in ("low", "minimal") if level in levels), None)
        if not levels and family in {"gpt-5", "grok-4", "o1", "o3", "o4"}:
            effort = "low"
        deep = "high" if "high" in levels else effort
        provider = row.get("owned_by") or owner or name.split("/")[0]
        require(isinstance(provider, str), "model list contains an invalid owner")
        return cls(name, provider, family, kind, audio_input, effort, deep, "minimal" in levels)


def modalities(row, direction):
    return (row.get(f"{direction}_modalities") or row.get(f"supported{direction.title()}Modalities") or [])


def modality(row, model, family):
    name = model.lower().split("/")[-1]
    if family in {"grok-voice", "realtime"} or "-live-" in name or name.endswith("-live"):
        return "voice"
    if family == "speech" or "-tts" in name:
        return "speech"
    output = modalities(row, "output")
    if family in {"grok-image", "gpt-image", "dall-e", "imagen"} or "-image" in name or "image" in output:
        return "picture"
    if "audio" in output and "text" in modalities(row, "input") and "text" not in output:
        return "speech"
    if (family in {"grok-stt", "grok-video"} or "embedding" in name or "whisper" in name or "-transcribe" in name
            or (output and "text" not in output)):
        return "other"
    return "text"


def exception(model, check, code):
    target = model.id.lower().split("/")[-1] if check == "vision" else model.family or ""
    return next((reason for pattern, checks, error, reason in EXCEPTIONS
                 if check in checks and error == code and re.fullmatch(pattern, target)), None)
