//! The body of an admitted request: read and decoded, then rewritten as its route needs it.

use super::*;

/// What reading the body tells besides the call.
pub(super) struct ReadInput {
    /// The model the client asked for, where its route reads the name as another one.
    pub(super) asked: Option<String>,
    /// Media details the client fence needs.
    pub(super) media: client::MediaInput,
}

/// Step 4: reads the body and completes `call` with what it says, or returns the client's
/// refusal.
pub(super) async fn read_input(
    rt: &Runtime,
    call: &mut Call,
    input: Input,
    job: Option<&str>,
    snapshot: &RoutingSnapshot,
    registry: &Registry,
) -> Result<ReadInput, Box<Response>> {
    let config = snapshot.view.config();
    let form_type = match call.protocol {
        Protocol::Image {
            mode: ck_translate::images::Mode::Edit,
            ..
        } => crate::inference::images::edit_content_type(&call.headers)?,
        Protocol::Transcription => Some(
            call.headers
                .get(axum::http::header::CONTENT_TYPE)
                .map(|value| String::from_utf8_lossy(value.as_bytes()))
                .unwrap_or_default(),
        ),
        _ => None,
    };
    let body = match input {
        Input::Http { limit, req } => {
            read_body(call.protocol, req, &call.headers, limit, job, form_type.as_deref()).await?
        }
        Input::Socket { body, turn } => {
            call.socket = Some(turn);
            body
        }
    };
    // The rewrites below read the body before the ingress scans it, and recurse once per level;
    // the refusal is the one the ingress gives. An upload form is not JSON.
    if form_type.is_none() && ck_provider::json::too_deep(&body) {
        return Err(Box::new(call.protocol.failure(&refused(codec::Error::Limit))));
    }
    // Whichever provider serves the turn.
    let body = if matches!(call.protocol, Protocol::Responses { .. }) {
        use ck_provider::wire_codex_client::{Settings, prepare_responses_request};
        let settings = Settings::from_config(config);
        rt.wake_codex_catalog_for_responses(config, &call.headers);
        match prepare_responses_request(&call.headers, &body, &settings) {
            Some(prepared) => Bytes::from(prepared),
            None => body,
        }
    } else {
        body
    };
    let entity = Entity {
        protocol: call.protocol,
        body,
        model: std::mem::take(&mut call.model),
        asked: None,
        media: client::MediaInput::default(),
    };
    let mut entity = entity.for_route(form_type.as_deref(), registry)?;
    if matches!(entity.protocol, Protocol::Search { .. }) {
        entity.model = codex_alpha::routing(&entity.body, &mut call.headers);
    }
    if entity.protocol.operation() == Operation::Compact {
        entity.body = compact_body(&call.headers, &entity.body, config)?;
    }
    if entity.protocol == Protocol::ResponsesCount && is_true(&entity.body, "stream") {
        let reason = "the destination does not support the request";
        return Err(Box::new(entity.protocol.invalid_body(400, reason)));
    }
    call.protocol = entity.protocol;
    (call.stream, call.model, call.body) = entity.protocol.request(entity.body, Some(entity.model));
    Ok(ReadInput {
        asked: entity.asked,
        media: entity.media,
    })
}

fn is_true(body: &[u8], field: &str) -> bool {
    ck_provider::json::get(body, field).kind == ck_provider::json::Kind::True
}

/// The body, bounded by `server.max-request-body-bytes` (`http::body_limit`) and the route's
/// `DefaultBodyLimit`, read and decoded.
async fn read_body(
    protocol: Protocol,
    req: axum::extract::Request,
    headers: &HeaderMap,
    limit: Limit,
    job: Option<&str>,
    form_type: Option<&str>,
) -> Result<Bytes, Box<Response>> {
    let invalid = |(status, reason): (u16, String)| Box::new(protocol.invalid_body(status, &reason));
    if let Some(id) = job {
        return Ok(if protocol == Protocol::DeferredPoll {
            // A poll has no client entity. Encode the bound job ID for the request codec.
            Bytes::from(serde_json::json!({"request_id": id}).to_string())
        } else {
            Bytes::new()
        });
    }
    if protocol == Protocol::Video(VideoRoute::OpenAiCreate) {
        return videos::read_openai_create(req, headers, limit).await.map_err(invalid);
    }
    let raw = Bytes::from_request(req, &())
        .await
        .map_err(|rejection| Box::new(protocol.read_failed(&rejection)))?;
    if form_type.is_some() {
        return Ok(raw);
    }
    crate::inference::openai::decode_body(headers, raw, limit.0).map_err(invalid)
}

/// The request as its route reads it.
struct Entity {
    protocol: Protocol,
    body: Bytes,
    /// The model the path, the job or the route's own body format names.
    model: String,
    /// [`ReadInput::asked`].
    asked: Option<String>,
    media: client::MediaInput,
}

impl Entity {
    /// Normalizes the body formats that have a codec of their own document.
    fn for_route(self, form_type: Option<&str>, registry: &Registry) -> Result<Self, Box<Response>> {
        let invalid = |message: &str| Box::new(respond::error_detail(400, message, "invalid_request_error"));
        let body = &self.body;
        let asked = |default: &str| {
            let name = ck_provider::json::get(body, "model").str();
            Some(asked_or(&name, default))
        };
        Ok(match self.protocol {
            Protocol::Chat if is_true(body, "deferred") => Self {
                protocol: Protocol::DeferredCreate,
                ..self
            },
            Protocol::Video(VideoRoute::OpenAiCreate) => {
                let upload = videos::openai_create(body)?;
                Self {
                    body: Bytes::from(upload.body),
                    model: upload.model.to_owned(),
                    asked: asked(videos::XAI_MODEL),
                    media: client::MediaInput {
                        echo: Some(upload.echo),
                        ..Default::default()
                    },
                    ..self
                }
            }
            Protocol::Video(VideoRoute::OpenAiPoll) => Self {
                media: client::MediaInput {
                    echo: Some(videos::poll_echo()),
                    ..Default::default()
                },
                ..self
            },
            Protocol::Video(VideoRoute::NativePoll | VideoRoute::Content) => self,
            Protocol::Video(_) => {
                let (upload, model) = videos::native_create(body).map_err(|reason| invalid(&reason))?;
                Self {
                    body: Bytes::from(upload),
                    model: model.to_owned(),
                    asked: asked(videos::XAI_MODEL),
                    ..self
                }
            }
            Protocol::Speech { .. } => {
                let (model, normalized) =
                    crate::inference::speech::request(body).map_err(|message| invalid(&message))?;
                Self {
                    body: Bytes::from(normalized),
                    model: model.to_owned(),
                    asked: asked(crate::inference::speech::DEFAULT_MODEL),
                    ..self
                }
            }
            Protocol::Transcription => return self.transcription(form_type.unwrap_or_default()),
            Protocol::Image { mode, .. } => return self.image(mode, form_type, registry),
            _ => self,
        })
    }
    fn transcription(self, content_type: &str) -> Result<Self, Box<Response>> {
        let upload = crate::inference::transcription::request(content_type, &self.body)
            .map_err(|message| Box::new(respond::error_detail(400, &message, "invalid_request_error")))?;
        let asked = Some(upload.model.clone());
        Ok(Self {
            body: Bytes::new(),
            model: ck_provider::xai_media::TRANSCRIPTION_MODEL.into(),
            asked,
            media: client::MediaInput {
                transcription: Some(upload),
                ..Default::default()
            },
            ..self
        })
    }

    fn image(
        self,
        mode: ck_translate::images::Mode,
        form_type: Option<&str>,
        registry: &Registry,
    ) -> Result<Self, Box<Response>> {
        use crate::inference::images;
        let body = &self.body;
        let (normalized, asked, (model, stream, delivery), parts) = match form_type {
            Some(form_type) => {
                let (name, request, parts) = images::form_request(form_type, body, registry)?;
                (
                    None,
                    Some(asked_or(&name, images::DEFAULT_TOOL_MODEL)),
                    request,
                    Some(parts),
                )
            }
            None => {
                let (normalized, request) = images::json_request(mode, body, registry)?;
                let asked = Some(asked_or(
                    &ck_provider::json::get(body, "model").str(),
                    images::DEFAULT_TOOL_MODEL,
                ));
                (Some(Bytes::from(normalized)), asked, request, None)
            }
        };
        Ok(Self {
            protocol: Protocol::Image { mode, stream, delivery },
            body: normalized.unwrap_or(self.body),
            model,
            asked,
            media: client::MediaInput {
                parts,
                ..Default::default()
            },
        })
    }
}

/// The model a media request asks for by `name`: `default` when it names none.
fn asked_or(name: &str, default: &str) -> String {
    match name.trim() {
        "" => default.to_owned(),
        name => name.to_owned(),
    }
}

/// The compact handler rewrites only orphan delegation. Unlike Generate, it does not
/// prepare multi-agent tools, and accepts only a nonstreaming upstream exchange.
fn compact_body(headers: &HeaderMap, body: &Bytes, config: &Config) -> Result<Bytes, Box<Response>> {
    use ck_provider::wire_codex_client::{Settings, rewrite_orphan_delegation_input};
    let settings = Settings::from_config(config);
    let mut body = rewrite_orphan_delegation_input(headers, body, settings.orphan_delegation)
        .map_or_else(|| body.clone(), Bytes::from);
    match crate::inference::claude::peek(&body).get("stream") {
        Some(serde_json::Value::Bool(true)) => Err(Box::new(respond::error_detail(
            400,
            "Streaming not supported for compact responses",
            "invalid_request_error",
        ))),
        Some(_) => {
            if let Ok(updated) = ck_provider::json::try_delete(&body, "stream") {
                body = Bytes::from(updated);
            }
            Ok(body)
        }
        None => Ok(body),
    }
}
