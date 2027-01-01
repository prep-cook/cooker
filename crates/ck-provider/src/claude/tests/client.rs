//! One Anthropic client's request run through `messages` and `count`.
//!
//! The client request ingresses are in `ck-translate`, so the fence here closes over a stand-in
//! document. `messages` is called as the Kimi executor calls it, and `count` with the upstream
//! count a first-party key gets anyway: both then prepare every body, a plain API key's
//! included, from the client's own bytes and read only the model and the stream flag from the
//! document.

use super::*;
use crate::codec::anthropic::request::{AnthropicCapability, Budget};
use crate::codec::document::Document;
use crate::codec::event::{Direction, Identity, LocalId};
use crate::codec::media::Registry;
use crate::codec::source::Source;
use crate::codec::{Fenced, OwnedRequest, RequestFence, ResponseIngress};
use crate::types::{Attempt, Client, Counted, Request, Streams};

/// What the server knows of one Anthropic client's request.
#[derive(Clone, Default)]
pub(in crate::claude) struct ClientRequest {
    pub(in crate::claude) count: bool,
    pub(in crate::claude) requested_model: String,
    pub(in crate::claude) model: String,
    pub(in crate::claude) body: Bytes,
    pub(in crate::claude) stream: bool,
    pub(in crate::claude) session: Option<String>,
    pub(in crate::claude) execution_session: Option<String>,
    pub(in crate::claude) derived_session: Option<String>,
    pub(in crate::claude) request_path: String,
    pub(in crate::claude) headers: http::HeaderMap,
    pub(in crate::claude) resolved_model: Option<crate::exec::ResolvedModel>,
    pub(in crate::claude) usage: crate::exec::UsageSink,
    pub(in crate::claude) principal: String,
}

impl ClientRequest {
    /// `body` with the model and stream flag it states.
    pub(in crate::claude) fn new(body: impl Into<Bytes>) -> Self {
        let body = body.into();
        let text = utf8(&body);
        let model = rawjson::string(&text, "model");
        Self {
            requested_model: model.clone(),
            model,
            stream: rawjson::get(&text, "stream").bool(),
            body: body.clone(),
            ..Default::default()
        }
    }

    /// With the sessions the server derives (`crate::session`).
    pub(in crate::claude) fn enriched(mut self) -> Self {
        use crate::session::{self as shared, Meta};
        let scope = shared::caller_scope(&self.principal);
        let execution = self.execution_session.as_deref();
        self.derived_session = shared::derived_id(Format::Claude, &self.headers, &self.body, execution, &scope);
        let meta = Meta {
            execution_session: execution,
            derived: self.derived_session.as_deref(),
        };
        let id = shared::extract_session_id(&self.headers, &self.body, &meta);
        self.session = (!id.is_empty()).then(|| shared::bound_session_identity(&id));
        self
    }

    /// The facts the preparation reads.
    pub(in crate::claude) fn input(&self) -> Input<'_> {
        Input {
            headers: &self.headers,
            original_body: &self.body,
            body: &self.body,
            source_format: Format::Claude,
            client_format: Format::Claude,
            transformed: false,
            model: &self.model,
            requested_model: &self.requested_model,
            request_path: &self.request_path,
            principal: &self.principal,
            session: self.session.as_deref(),
            derived_session: self.derived_session.as_deref(),
            execution_session: self.execution_session.as_deref(),
            stream: self.stream,
            compaction: false,
        }
    }

    pub(in crate::claude) fn ctx<'a>(
        &self,
        executor: &ClaudeExecutor,
        credential: &'a Credential,
        cfg: &Config,
    ) -> Ctx<'a> {
        let facts = (
            self.model.as_str(),
            self.resolved_model.as_ref(),
            self.execution_session.as_deref(),
        );
        Ctx::new(executor, credential, facts, cfg, Delegation::default())
    }

    fn document(&self, owner: &mut ck_stream::Writer) -> Fenced {
        let stand_in = serde_json::json!({"model": self.requested_model, "stream": self.stream, "max_tokens": 1,
            "messages": [{"role": "user", "content": "x"}], "x_ck": {"original_protocol": "anthropic"}})
        .to_string();
        let mut source = Source::new(owner).unwrap();
        source.push_bytes(owner, stand_in.as_bytes()).unwrap();
        let request = OwnedRequest {
            document: Document::parse(owner, source, stand_in.len() as u64).unwrap(),
            media: Registry::new(owner).unwrap(),
            operation: match self.count {
                true => crate::codec::Operation::CountTokens,
                false => crate::codec::Operation::Generate,
            },
        };
        let capability = AnthropicCapability {
            default_max_tokens: None,
            allow_missing_max_tokens: false,
            budget: Budget::Unknown,
            count_fragments: false,
            sampling: None,
            web_search: false,
        };
        let fenced = request.fence(|view| RequestFence::default().end(view, &capability));
        fenced.unwrap_or_else(|refused| panic!("the stand-in was refused: {:?}", refused.0))
    }
}

/// The response body as the response ingress read it, up to the error that ended it.
pub(in crate::claude) struct Answer {
    pub(in crate::claude) body: Vec<u8>,
    pub(in crate::claude) error: Option<ExecError>,
}

/// Sends `req` and reads its whole answer through the response ingress, so a completed turn is
/// recorded.
pub(in crate::claude) async fn answer(
    executor: &ClaudeExecutor,
    credential: &Credential,
    cfg: &Config,
    req: &ClientRequest,
    delegation: Delegation,
) -> Result<Answer, ExecError> {
    let directory = std::env::temp_dir().join(format!("ck-claude-client-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(64 * ck_stream::FRAME_BYTES);
    config.header_slots = 4;
    config.workers = 1;
    let mut store = ck_stream::Store::open(config).unwrap();
    let result = answer_on(&store, executor, credential, cfg, req, delegation).await;
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    result
}

async fn answer_on(
    store: &ck_stream::Store,
    executor: &ClaudeExecutor,
    credential: &Credential,
    cfg: &Config,
    req: &ClientRequest,
    delegation: Delegation,
) -> Result<Answer, ExecError> {
    let mut request = store.create().unwrap();
    let mut response = store.create_dependent(&request).unwrap();
    let published = store.reader(response.id(), 0).unwrap();
    let attempt = Attempt {
        credential,
        cfg,
        model: &req.model,
        headers: &req.headers,
        resolved_model: req.resolved_model.as_ref(),
        identity: Identity {
            request_id: LocalId::new("request").unwrap(),
            stream_id: LocalId::new("stream").unwrap(),
            attempt: 1,
            direction: Direction::Response,
        },
    };
    let caller = Caller {
        principal: req.principal.clone(),
        source: "authorization",
        provider: String::new(),
    };
    let client = Client {
        caller: &caller,
        headers: &req.headers,
        route: &req.request_path,
        alt: None,
        streaming: None,
        session: req.session.as_deref(),
        execution_session: req.execution_session.as_deref(),
        derived_session: req.derived_session.as_deref(),
        usage: &req.usage,
        original: &req.body,
    };
    let mut handle = Request::owned(req.document(&mut request), client);
    let streams = Streams {
        request: &mut request,
        response: &mut response,
        published,
    };
    let upstream = if req.count {
        let ctx = req.ctx(executor, credential, cfg);
        let delegation = Delegation {
            count_upstream: delegation.count_upstream || (ctx.first_party && !ctx.api_key.trim().is_empty()),
            ..delegation
        };
        let Counted::Upstream(counted) = executor.count(&attempt, &mut handle, streams, delegation).await?;
        counted
    } else {
        let kimi = (delegation, &Arc::default());
        executor.messages(&attempt, &mut handle, streams, Some(kimi)).await?
    };
    Ok(read_answer(upstream, &mut response, !req.stream && !req.count).await)
}

/// Reads `upstream` to its end as the server does, `buffered` when its body is one message.
async fn read_answer<I: ResponseIngress>(
    upstream: crate::types::Upstream<I>,
    response: &mut ck_stream::Writer,
    buffered: bool,
) -> Answer {
    let (mut body, mut ingress) = (upstream.body, upstream.ingress);
    let mut answer = Answer {
        body: Vec::new(),
        error: None,
    };
    // A recorded reply need not be a whole message, and the ingress records only a turn it
    // accepted: a buffered one is judged by a stand-in, a refused stream ends only the ingress.
    let whole = br#"{"id":"m","type":"message","role":"assistant","model":"m","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;
    let mut accepted = !buffered || ingress.advance(response, whole).is_ok();
    while let Some(chunk) = body.next().await {
        match chunk {
            Ok(chunk) => {
                accepted = accepted && (buffered || ingress.advance(response, &chunk).is_ok());
                answer.body.extend_from_slice(&chunk);
            }
            Err(error) => {
                answer.error = Some(error);
                return answer;
            }
        }
    }
    if accepted {
        let _ = ingress.finish(response);
    }
    answer
}
