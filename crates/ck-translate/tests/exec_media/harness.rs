use super::*;

const LIMIT: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Provider {
    Codex,
    /// A Codex credential under [`SIZE_RULE`].
    CodexRules,
    /// A Codex ChatGPT login with cloaking off, so the client's headers reach the header rules.
    CodexLogin,
    /// A Sign in with ChatGPT credential, which has no direct Images endpoint.
    CodexSiwc,
    Compat,
    /// An OpenAI-compatible credential under [`SIZE_RULE`].
    CompatRules,
    Xai,
}

impl Provider {
    /// The bearer token the upstream sees.
    pub(super) fn token(self) -> &'static str {
        match self {
            Self::CodexLogin => "oauth-token",
            Self::CodexSiwc => "siwc-at",
            _ => "sk-up",
        }
    }
}

/// One client request: its operation, body, and the job a non-create video action names.
/// `claimed` is the operation the request view states when it differs from the body's. A poll's
/// job was `created` through the same executor first, unless the poll is of a foreign job.
#[derive(Clone, Copy)]
pub(super) struct Ask {
    pub(super) op: Media,
    pub(super) body: &'static str,
    pub(super) job: Option<&'static str>,
    pub(super) claimed: Option<Media>,
    pub(super) created: bool,
}

pub(super) const fn ask(op: Media, body: &'static str) -> Ask {
    Ask {
        op,
        body,
        job: None,
        claimed: None,
        created: false,
    }
}

pub(super) const fn job(op: Media, body: &'static str, job: &'static str) -> Ask {
    Ask {
        op,
        body,
        job: Some(job),
        claimed: None,
        created: true,
    }
}

/// A poll of a job this executor never created.
pub(super) const fn foreign(op: Media, job: &'static str) -> Ask {
    Ask {
        created: false,
        ..self::job(op, "", job)
    }
}

pub(super) const GENERATE: &str = r#"{"model":"client-img","prompt":"a cat","size":"1024x1024"}"#;
pub(super) const EDIT: &str =
    r#"{"model":"client-img","prompt":"add a hat","images":[{"image_url":"data:image/png;base64,AAEC"}]}"#;
pub(super) const SPEECH: &str = r#"{"model":"tts-1","input":"hello","voice":"alloy","response_format":"wav"}"#;
pub(super) const VIDEO: &str = r#"{"model":"client-video","prompt":"waves","duration":5}"#;

pub(super) fn exchange(provider: Provider, upstream: &StreamUpstream, model: &str) -> Exchange {
    if provider == Provider::CodexLogin {
        let metadata = json!({"type": "codex", "access_token": "oauth-token", "account_id": "acct-1"});
        let path = std::path::Path::new("/fake/codex-oauth.json");
        let mut login = ck_provider::credentials::from_document(
            std::path::Path::new("/fake"),
            path,
            metadata.as_object().unwrap().clone(),
        )
        .unwrap()
        .unwrap();
        for (name, value) in [("base_url", upstream.url()), ("codex_disable_cloaking", "true".into())] {
            login.attributes.insert(name.into(), value);
        }
        return Exchange::new(login, model, "/v1/images/generations");
    }
    if provider == Provider::CodexSiwc {
        let mut siwc = credential("codex", &upstream.url(), "sk-up");
        siwc.metadata.insert("use_siwc".into(), true.into());
        siwc.metadata.insert("siwc".into(), json!({"access_token": "siwc-at"}));
        return Exchange::new(siwc, model, "/v1/images/generations");
    }
    let (name, base) = match provider {
        Provider::Codex | Provider::CodexRules | Provider::CodexLogin | Provider::CodexSiwc => {
            ("codex", upstream.url())
        }
        Provider::Compat | Provider::CompatRules => ("openai-compatibility", format!("{}/v1", upstream.url())),
        Provider::Xai => ("xai", upstream.url()),
    };
    let mut exchange = Exchange::new(credential(name, &base, "sk-up"), model, "/v1/images/generations");
    if matches!(provider, Provider::CodexRules | Provider::CompatRules) {
        exchange.cfg = ck_config::Config::parse(SIZE_RULE).unwrap();
    }
    exchange
}

/// A payload rule that sets `size` on every `openai`-protocol body.
const SIZE_RULE: &str = "requests:\n  payload:\n    override:\n      - models: [{name: \"*\", protocol: openai}]\n        params: {size: auto}\n";

pub(super) type Held = (Writer, Document, Registry);
pub(super) type Outcome = Result<(Result<(), ExecError>, Vec<(String, Value)>, Option<Terminal>, Writer), codec::Error>;

/// The client's request decoded by its own codec, held until each attempt re-fences it.
pub(super) fn decoded(streams: &Streams, ask: Ask) -> Held {
    let mut w = streams.request();
    let document = match ask.op {
        Media::ImageGenerate | Media::ImageEdit => {
            let mode = if ask.op == Media::ImageEdit {
                ck_provider::codec::images::Mode::Edit
            } else {
                ck_provider::codec::images::Mode::Generate
            };
            let mut decoder = ck_provider::codec::images::Decoder::new(&mut w, mode, LIMIT).unwrap();
            decoder.advance(&mut w, ask.body.as_bytes()).unwrap();
            decoder.finish(&mut w).unwrap()
        }
        Media::ImageRetrieve => ck_provider::codec::images::retrieve(&mut w, ask.job.unwrap()).unwrap(),
        Media::Speech => {
            let mut decoder = ck_provider::codec::audio::Decoder::new(&mut w, LIMIT).unwrap();
            decoder.advance(&mut w, ask.body.as_bytes()).unwrap();
            decoder.finish(&mut w).unwrap()
        }
        op => {
            let action = match op {
                Media::VideoCreate => ck_provider::codec::video::Action::Create,
                Media::VideoEdit => ck_provider::codec::video::Action::Edit,
                Media::VideoExtend => ck_provider::codec::video::Action::Extend,
                Media::VideoRetrieve => ck_provider::codec::video::Action::Retrieve,
                _ => ck_provider::codec::video::Action::Content,
            };
            let phase = ck_provider::codec::video::Phase::Request(action);
            let mut decoder = ck_provider::codec::video::Decoder::new(
                &mut w,
                ck_provider::codec::video::Dialect::Xai,
                phase,
                ask.job,
                LIMIT,
            )
            .unwrap();
            if !ask.body.is_empty() {
                decoder.advance(&mut w, ask.body.as_bytes()).unwrap();
            }
            decoder.finish(&mut w).unwrap().operation
        }
    };
    let registry = Registry::new(&mut w).unwrap();
    (w, document, registry)
}

/// One attempt of `provider` on `exchange`: the client fence, this destination's re-fence (or
/// the client's alone when `client_only`), the pipeline, and the records the stream holds.
pub(super) async fn run(
    provider: Provider,
    streams: &Streams,
    exchange: &Exchange,
    held: &mut Held,
    ask: Ask,
) -> Outcome {
    run_as(provider, streams, exchange, held, ask, false).await
}

pub(super) async fn run_as(
    provider: Provider,
    streams: &Streams,
    exchange: &Exchange,
    held: &mut Held,
    ask: Ask,
    client_only: bool,
) -> Outcome {
    let op = Operation::Media(ask.claimed.unwrap_or(ask.op));
    match provider {
        Provider::Codex | Provider::CodexRules | Provider::CodexLogin | Provider::CodexSiwc => {
            let codex = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()));
            run_on(&codex, streams, exchange, held, op, client_only).await
        }
        Provider::Compat | Provider::CompatRules => {
            let compat = OpenAICompatExecutor::with_client(wreq::Client::new());
            run_on(&compat, streams, exchange, held, op, client_only).await
        }
        Provider::Xai => {
            let xai = XaiExecutor::with_client(wreq::Client::new());
            if let (Media::VideoRetrieve, Some(job), true) = (ask.op, ask.job, ask.created) {
                create_job(&xai, streams, job).await;
            }
            run_on(&xai, streams, exchange, held, op, client_only).await
        }
    }
}

pub(super) async fn run_on<E: Execute>(
    executor: &E,
    streams: &Streams,
    exchange: &Exchange,
    held: &mut Held,
    operation: Operation,
    client_only: bool,
) -> Outcome {
    let attempt = exchange.attempt();
    let (upload, document, media) = held;
    let view = RequestView {
        document,
        media,
        operation,
    };
    let client = RequestFence::default().end(view, &ClientCapability)?;
    let validated = if client_only {
        client
    } else {
        pipeline::refence(executor, &attempt, view)?
    };
    let response = streams.response(upload);
    let id = response.id();
    let mut handle = exchange.request(validated);
    let started = match pipeline::start(executor, &attempt, &mut handle, upload, response, streams.readers(id)).await {
        Ok(started) => started,
        Err(error) => {
            let published = streams.read_to_end(id).await;
            let stream = streams.response(upload);
            return Ok((Err(error), records(&published.records), published.terminal, stream));
        }
    };
    let outcome = started.producer.await.expect("the producer does not panic");
    let published = streams.read_to_end(id).await;
    Ok((outcome, records(&published.records), published.terminal, started.stream))
}

/// Creates `job` through `xai` as a client does: a create the upstream answers with the job.
async fn create_job(xai: &XaiExecutor, streams: &Streams, job: &str) {
    let upstream = StreamUpstream::start([Reply::json(json!({"request_id": job}).to_string())]).await;
    let exchange = exchange(Provider::Xai, &upstream, "grok-imagine-video");
    let create = ask(Media::VideoCreate, VIDEO);
    let mut held = decoded(streams, create);
    let operation = Operation::Media(Media::VideoCreate);
    let (outcome, ..) = run_on(xai, streams, &exchange, &mut held, operation, false)
        .await
        .unwrap();
    outcome.unwrap();
}

/// Each record as its event name and data.
fn records(records: &[Vec<u8>]) -> Vec<(String, Value)> {
    records
        .iter()
        .map(|r| {
            let text = String::from_utf8(r.clone()).unwrap();
            let name = text
                .lines()
                .next()
                .unwrap()
                .strip_prefix("event: x_ck.")
                .unwrap()
                .to_owned();
            let data = text.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
            (name, serde_json::from_str(data).unwrap())
        })
        .collect()
}

pub(super) fn usages(records: &[(String, Value)]) -> Vec<&Value> {
    records.iter().filter(|(k, _)| k == "usage").map(|(_, v)| v).collect()
}

/// The sent body as JSON; a multipart form as an object of its parts, a file part as
/// `<filename>;<content type>;<byte count>`.
pub(super) fn sent_body(captured: &Captured) -> Value {
    let content_type = captured.header("content-type").unwrap_or_default();
    let Some(boundary) = content_type.strip_prefix("multipart/form-data; boundary=") else {
        return serde_json::from_slice(&captured.body).unwrap();
    };
    let parsed = ck_provider::multipart::read_form(&captured.body, boundary).unwrap();
    let mut form = serde_json::Map::new();
    for (name, values) in &parsed.values {
        form.insert(name.clone(), String::from_utf8_lossy(&values[0]).into_owned().into());
    }
    for (name, files) in &parsed.files {
        let file = &files[0];
        let mime = String::from_utf8_lossy(file.header("Content-Type").unwrap());
        form.insert(
            name.clone(),
            format!("{};{mime};{}", file.filename, file.body.len()).into(),
        );
    }
    Value::Object(form)
}

fn sse(events: &[Value]) -> String {
    events
        .iter()
        .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
        .collect()
}

/// A Codex image tool stream: one finished image, the model's usage and the tool's.
pub(super) fn codex_tool_events() -> String {
    sse(&[
        json!({"type":"response.created","response":{"created_at":1700000000}}),
        json!({"type":"response.output_item.done","item":{"id":"ig_1","type":"image_generation_call",
            "status":"completed","result":"AAEC","revised_prompt":"a cat","output_format":"png"}}),
        json!({"type":"response.completed","response":{"created_at":1700000000,
            "usage":{"input_tokens":5,"output_tokens":6,"total_tokens":11},
            "tool_usage":{"image_gen":{"input_tokens":50,"output_tokens":1056,"total_tokens":1106}},
            "tools":[{"type":"image_generation","model":"gpt-image-2"}]}}),
    ])
}
