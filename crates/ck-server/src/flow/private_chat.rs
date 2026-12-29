//! Internal text requests use normal admission-independent execution and settlement.

use super::*;
use crate::observability::usage_record::SessionFacts;

pub(super) struct PrivateChat<'a> {
    rt: &'a Arc<Runtime>,
    call: Arc<Call>,
    request: RequestContext,
    request_id: LocalId,
    upload: Arc<Upload>,
    owned: Option<OwnedRequest>,
    pub(super) cancel: CancellationToken,
}

impl Drop for PrivateChat<'_> {
    fn drop(&mut self) {
        // No resumable answer: the client leaving ends the exchange.
        self.cancel.cancel();
    }
}

impl<'a> PrivateChat<'a> {
    pub(super) fn new(
        rt: &'a Arc<Runtime>,
        model: &str,
        body: Bytes,
        parent: Option<&Call>,
    ) -> Result<Self, ExecError> {
        let call = Arc::new(private_call(model, body, parent));
        let request = rt.control.private_exchange().map_err(|_| defective())?;
        let request_id = local_id();
        let store = &*rt.streams;
        let mut upload = store.create().map_err(|e| ExecError::stored(&e))?;
        let identity = Identity {
            request_id,
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let owned = Protocol::Chat
            .ingress(&mut upload, store, identity, 16384, &call, (None, Default::default()))
            .map_err(|error| {
                upload.finish(Terminal::Gone);
                codec_stop(error)
            })?;
        Ok(Self {
            rt,
            call,
            request,
            request_id,
            upload: Arc::new(Upload(upload)),
            owned: Some(owned),
            cancel: rt.response_shutdown.child_token(),
        })
    }

    pub(super) fn run<'b>(
        &'b mut self,
        config: Arc<Config>,
        rules: Arc<Rules>,
        registry: Arc<Registry>,
        aliases: &'b HashMap<String, Vec<registry::OAuthAlias>>,
        admitted: Option<&'b RequestContext>,
    ) -> Run<'b> {
        Run {
            rt: self.rt,
            request: &self.request,
            admitted: admitted.unwrap_or(&self.request),
            upload: &self.upload,
            call: &self.call,
            routing: Arc::new(config.routing.clone()),
            config,
            rules,
            registry,
            aliases,
            targets: None,
            candidates: Arc::new([]),
            credentials: None,
            epoch: 0,
            derived_session: None,
            request_id: self.request_id,
            include_usage: false,
            owned: self.owned.take(),
            turn: None,
            cancel: Some(self.cancel.clone()),
            number: 0,
            selected: None,
            trace: None,
            private: true,
            further_models: Vec::new(),
            image_model: None,
            router_tokens: None,
        }
    }
}

fn private_call(model: &str, body: Bytes, parent: Option<&Call>) -> Call {
    let headers = HeaderMap::new();
    let session = parent.map(|p| {
        let format = Protocol::Chat.format();
        let session = session::resolve(format, &headers, &body, None, &p.caller);
        SessionFacts::request(&session, None, format, &headers, &body, &p.caller)
    });
    Call {
        count_snapshot: None,
        native_snapshot: None,
        observation: None,
        uncatalogued: Default::default(),
        scope: parent.map_or(HistoryScope::Open, |p| p.scope.clone()),
        socket: None,
        job_pin: None,
        protocol: Protocol::Chat,
        method: Method::POST,
        alt: None,
        alt_sse: false,
        gemini_generate_without_alt: false,
        reference: parent.and_then(|p| p.reference.clone()),
        session: session.map(Into::into).unwrap_or_default(),
        caller: parent.map(|p| p.caller.clone()).unwrap_or_default(),
        stream: false,
        model: model.to_owned(),
        began: Instant::now(),
        origin: parent.map(|p| p.origin.clone()).unwrap_or_default(),
        access: parent.map(|p| p.access.clone()).unwrap_or_else(|| Caller {
            principal: String::new(),
            source: "",
            provider: String::new(),
        }),
        headers,
        body,
    }
}
