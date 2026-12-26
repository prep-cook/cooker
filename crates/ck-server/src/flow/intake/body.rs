//! The body of an admitted request: read and decoded, then rewritten as its route needs it.

use super::*;

/// Step 4: reads the body and completes `call` with what it says. Returns the fields a video
/// response echoes, or the client's refusal.
pub(super) async fn read_input(
    rt: &Runtime,
    call: &mut Call,
    input: Input,
    job: Option<&str>,
    snapshot: &RoutingSnapshot,
    registry: &Registry,
) -> Result<Option<Vec<u8>>, Box<Response>> {
    let config = snapshot.view.config();
    let form_type = if matches!(
        call.protocol,
        Protocol::Image {
            mode: ck_translate::images::Mode::Edit,
            ..
        }
    ) {
        crate::inference::images::edit_content_type(&call.headers)?
    } else {
        None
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
    // Whichever provider serves the turn (old `openai::responses`).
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
        echo: None,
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
    if call.stream && call.protocol == Protocol::Anthropic {
        call.alt = None;
    }
    Ok(entity.echo)
}

fn is_true(body: &[u8], field: &str) -> bool {
    ck_provider::json::get(body, field).kind == ck_provider::json::Kind::True
}

/// The body, bounded by `server.max-request-body-bytes` (`http::body_limit`) and the route's
/// `DefaultBodyLimit`, read and decoded as the old handler did.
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
    if let Some(content_type) = form_type {
        use crate::management::api::multipart::{self, Failed};
        let Ok(read) = crate::http::body_limit::Read::from_request(req, &()).await;
        return multipart::body(read, content_type).map_err(|failed| match failed {
            Failed::Read(rejection) => Box::new(protocol.read_failed(&rejection)),
            Failed::Form(status, error) => invalid((status, error)),
        });
    }
    let raw = Bytes::from_request(req, &())
        .await
        .map_err(|rejection| Box::new(protocol.read_failed(&rejection)))?;
    crate::inference::openai::decode_body(headers, raw, limit.0).map_err(invalid)
}

/// The request as its route reads it.
struct Entity {
    protocol: Protocol,
    body: Bytes,
    /// The model the path, the job or the route's own body format names.
    model: String,
    echo: Option<Vec<u8>>,
}

impl Entity {
    /// Normalizes the body formats that have a codec of their own document.
    fn for_route(self, form_type: Option<&str>, registry: &Registry) -> Result<Self, Box<Response>> {
        use crate::inference::images;
        let invalid = |message: &str| Box::new(respond::error_detail(400, message, "invalid_request_error"));
        let body = &self.body;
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
                    echo: Some(upload.echo),
                    ..self
                }
            }
            Protocol::Video(VideoRoute::OpenAiPoll) => Self {
                echo: Some(videos::poll_echo()),
                ..self
            },
            Protocol::Video(VideoRoute::NativePoll | VideoRoute::Content) => self,
            Protocol::Video(_) => {
                let (upload, model) = videos::native_create(body).map_err(|reason| invalid(&reason))?;
                Self {
                    body: Bytes::from(upload),
                    model: model.to_owned(),
                    ..self
                }
            }
            Protocol::Speech { .. } => {
                let (model, normalized) =
                    crate::inference::speech::request(body).map_err(|message| invalid(&message))?;
                Self {
                    body: Bytes::from(normalized),
                    model: model.to_owned(),
                    ..self
                }
            }
            Protocol::Image { mode, .. } => {
                let (normalized, model, stream, delivery) = match form_type {
                    Some(form_type) => {
                        let (model, stream, delivery) = images::form_request(form_type, body, registry)?;
                        (None, model, stream, delivery)
                    }
                    None => {
                        let (normalized, model, stream, delivery) = images::json_request(mode, body, registry)?;
                        (Some(Bytes::from(normalized)), model, stream, delivery)
                    }
                };
                Self {
                    protocol: Protocol::Image { mode, stream, delivery },
                    body: normalized.unwrap_or(self.body),
                    model,
                    echo: None,
                }
            }
            _ => self,
        })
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
