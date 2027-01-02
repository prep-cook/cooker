use super::*;

// (name, provider, attempt model, request, reply, method, path, expected body members,
// headers: `Some` is the value sent, `None` means the client's own value is not forwarded)
type Headers = &'static [(&'static str, Option<&'static str>)];
pub(super) type Case = (
    &'static str,
    Provider,
    &'static str,
    Ask,
    Reply,
    &'static str,
    &'static str,
    Value,
    Headers,
);

pub(super) fn cases() -> impl Iterator<Item = Case> {
    codex_routes()
        .into_iter()
        .chain(compat_image_routes())
        .chain(codex_model_and_login_routes())
        .chain(xai_routes())
}

fn codex_routes() -> [Case; 4] {
    [
        (
            "Codex gpt-image model to the backend's Images endpoint",
            Provider::Codex,
            "gpt-image-2",
            ask(Media::ImageGenerate, GENERATE),
            Reply::json(IMAGES_JSON),
            "POST",
            "/images/generations",
            json!({"model":"gpt-image-2","prompt":"a cat","size":"1024x1024"}),
            &[("content-type", Some("application/json")), ("user-agent", None)],
        ),
        (
            "Codex gpt-image edit to the backend's Images endpoint",
            Provider::Codex,
            "gpt-image-2",
            ask(Media::ImageEdit, EDIT),
            Reply::json(IMAGES_JSON),
            "POST",
            "/images/edits",
            json!({"model":"gpt-image-2","prompt":"add a hat","images":[{"image_url":"data:image/png;base64,AAEC"}]}),
            &[("content-type", Some("application/json"))],
        ),
        (
            "Codex gpt-image model with the payload rules run last",
            Provider::CodexRules,
            "gpt-image-2",
            ask(Media::ImageGenerate, GENERATE),
            Reply::json(IMAGES_JSON),
            "POST",
            "/images/generations",
            json!({"model":"gpt-image-2","prompt":"a cat","size":"auto"}),
            &[],
        ),
        (
            "Codex text model forces the image tool on Responses",
            Provider::Codex,
            "gpt-5",
            ask(Media::ImageGenerate, GENERATE),
            Reply::sse(codex_tool_events()),
            "POST",
            "/responses",
            json!({"model":"gpt-5.6-luna","stream":true,"store":false,"tool_choice":{"type":"image_generation"},
                "tools":[{"type":"image_generation","action":"generate","model":"client-img","size":"1024x1024"}]}),
            &[],
        ),
    ]
}

fn compat_image_routes() -> [Case; 4] {
    [
        (
            "OpenAI-compatible generation with the upstream model",
            Provider::Compat,
            "up-image",
            ask(Media::ImageGenerate, GENERATE),
            Reply::json(IMAGES_JSON),
            "POST",
            "/v1/images/generations",
            json!({"model":"up-image","prompt":"a cat","size":"1024x1024"}),
            &[],
        ),
        (
            "OpenAI-compatible edit as the Images multipart form",
            Provider::Compat,
            "up-image",
            ask(Media::ImageEdit, EDIT),
            Reply::json(IMAGES_JSON),
            "POST",
            "/v1/images/edits",
            json!({"model":"up-image","prompt":"add a hat","image":"image1;image/png;3"}),
            &[],
        ),
        (
            "OpenAI-compatible multipart edit with the payload rules run last, its file kept",
            Provider::CompatRules,
            "up-image",
            ask(Media::ImageEdit, EDIT),
            Reply::json(IMAGES_JSON),
            "POST",
            "/v1/images/edits",
            json!({"model":"up-image","size":"auto","image":"image1;image/png;3"}),
            &[],
        ),
        (
            "OpenAI-compatible edit naming its image by URL as the Images JSON body",
            Provider::Compat,
            "up-image",
            ask(
                Media::ImageEdit,
                r#"{"prompt":"add a hat","images":[{"image_url":"https://img.x/a.png"}]}"#,
            ),
            Reply::json(IMAGES_JSON),
            "POST",
            "/v1/images/edits",
            json!({"model":"up-image","prompt":"add a hat","images":[{"image_url":"https://img.x/a.png"}]}),
            &[("content-type", Some("application/json"))],
        ),
    ]
}

fn codex_model_and_login_routes() -> [Case; 4] {
    [
        (
            "Codex gpt-image model aliased to a custom upstream name stays direct",
            Provider::Codex,
            "relay-image-alias",
            ask(Media::ImageGenerate, r#"{"model":"gpt-image-2","prompt":"a cat"}"#),
            Reply::json(IMAGES_JSON),
            "POST",
            "/images/generations",
            json!({"model":"relay-image-alias","prompt":"a cat"}),
            &[],
        ),
        (
            "Codex image tool without a request model runs on the execution model",
            Provider::CodexSiwc,
            "gpt-image-2.6-flare",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            Reply::sse(codex_tool_events()),
            "POST",
            "/responses",
            json!({"model":"gpt-5.6-luna","tools":[{"type":"image_generation","action":"generate","model":"gpt-image-2.6-flare"}]}),
            &[],
        ),
        (
            "Codex image tool with a blank request model runs on the execution model",
            Provider::CodexSiwc,
            "gpt-image-2.6-flare",
            ask(Media::ImageGenerate, r#"{"model":" ","prompt":"a cat"}"#),
            Reply::sse(codex_tool_events()),
            "POST",
            "/responses",
            json!({"model":"gpt-5.6-luna","tools":[{"type":"image_generation","action":"generate","model":"gpt-image-2.6-flare"}]}),
            &[],
        ),
        (
            "Codex sign-in runs the image tool on Responses",
            Provider::CodexLogin,
            "gpt-image-2",
            ask(Media::ImageGenerate, GENERATE),
            Reply::sse(codex_tool_events()),
            "POST",
            "/responses",
            json!({"model":"gpt-5.6-luna","tools":[{"type":"image_generation","action":"generate","model":"gpt-image-2","size":"1024x1024"}]}),
            &[
                // The main model's registry entry fixes these, over the client's own.
                (
                    "user-agent",
                    Some("codex-tui/0.180.0 (Mac OS 26.5.2; arm64) iTerm.app/3.6.11 (codex-tui; 0.180.0)"),
                ),
                ("originator", Some("codex-tui")),
                ("chatgpt-account-id", Some("acct-1")),
            ],
        ),
    ]
}

fn xai_routes() -> [Case; 5] {
    [
        (
            "xAI image request without a model names the resolved one",
            Provider::Xai,
            "grok-imagine-image",
            ask(Media::ImageGenerate, r#"{"prompt":"a cat"}"#),
            Reply::json(XAI_IMAGES_JSON),
            "POST",
            "/images/generations",
            json!({"model":"grok-imagine-image","prompt":"a cat"}),
            &[],
        ),
        (
            "xAI image generation",
            Provider::Xai,
            "grok-imagine-image",
            ask(
                Media::ImageGenerate,
                r#"{"model":"client-img","prompt":"a cat","aspect_ratio":"16:9"}"#,
            ),
            Reply::json(XAI_IMAGES_JSON),
            "POST",
            "/images/generations",
            json!({"model":"grok-imagine-image","prompt":"a cat","aspect_ratio":"16:9"}),
            &[],
        ),
        (
            "xAI speech with its voice and format",
            Provider::Xai,
            "grok-tts",
            ask(Media::Speech, SPEECH),
            Reply::ok("audio/wav", &b"RIFF\0\0"[..]),
            "POST",
            "/tts",
            json!({"text":"hello","voice_id":"ara","output_format":{"codec":"wav","sample_rate":24000}}),
            &[("accept", Some("*/*"))],
        ),
        (
            "xAI video creation",
            Provider::Xai,
            "grok-imagine-video",
            ask(Media::VideoCreate, VIDEO),
            Reply::json(r#"{"request_id":"vid_1"}"#),
            "POST",
            "/videos/generations",
            json!({"model":"grok-imagine-video","prompt":"waves","duration":5}),
            &[("x-idempotency-key", None)],
        ),
        (
            "xAI video poll",
            Provider::Xai,
            "grok-imagine-video",
            job(Media::VideoRetrieve, r#"{"trace":"t1"}"#, "vid 1"),
            Reply::json(r#"{"status":"pending"}"#),
            "GET",
            "/videos/vid%201",
            Value::Null,
            &[],
        ),
    ]
}
