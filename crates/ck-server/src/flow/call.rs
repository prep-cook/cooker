//! What is known of one request once its input is read, shared by its attempts.

use super::*;

/// What the handler knows of a request once its body is read.
#[derive(Default)]
pub(super) struct Uncatalogued {
    models: Vec<Arc<str>>,
    bytes: usize,
}
impl Uncatalogued {
    pub(super) fn ordinal(&mut self, model: &Arc<str>) -> Option<u32> {
        if let Some(i) = self.models.iter().position(|s| s == model) {
            return Some(i as u32 + 1);
        }
        if self.models.len() >= 32 || model.len() > 65536 - self.bytes {
            return None;
        }
        self.models.push(model.clone());
        self.bytes += model.len();
        Some(self.models.len() as u32)
    }
}
pub(super) type Exchange = Arc<crate::observability::capture::dispatcher::Exchange>;

pub(super) struct GatewayDispatch {
    pub(super) correlation: String,
    // Gateway invocations, not stream attempt numbers, capture rows or transport sends.
    pub(super) ordinal: std::sync::atomic::AtomicU32,
}

impl GatewayDispatch {
    #[allow(deprecated, reason = "AtomicU32::try_update is newer than the workspace MSRV")]
    pub(super) fn invoke(&self, credential: &ck_provider::credential::Credential) -> Option<u32> {
        use std::sync::atomic::Ordering::Relaxed;
        if !matches!(credential.source, ck_provider::credential::Source::Config { .. }) {
            // Do not label an invocation after leaving the static-credential sequence.
            self.ordinal.store(u32::MAX, Relaxed);
            return None;
        }
        self.ordinal
            .fetch_update(Relaxed, Relaxed, |number| number.checked_add(1))
            .ok()
            .map(|number| number + 1)
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
pub(super) struct ChatRejection {
    pub(super) correlation: String,
    pub(super) ordinal: u32,
    pub(super) rejection: Rejection,
}

#[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
pub(super) struct NativeTerminal {
    pub(super) correlation: String,
    pub(super) ordinal: u32,
    pub(super) failure: AttemptFailure,
}

pub(super) struct Call {
    pub(super) count_snapshot: Option<crate::observability::capture::dispatcher::Snapshot>,
    pub(super) native_snapshot: Option<crate::observability::capture::dispatcher::Snapshot>,
    pub(super) uncatalogued: std::sync::OnceLock<Arc<std::sync::Mutex<Uncatalogued>>>,
    pub(super) observation: Option<Arc<crate::observability::capture::dispatcher::Exchange>>,
    pub(super) gateway_dispatch: Option<GatewayDispatch>,
    pub(super) scope: HistoryScope,
    pub(super) socket: Option<SocketTurn>,
    pub(super) job_pin: Option<String>,
    pub(super) protocol: Protocol,
    pub(super) method: Method,
    pub(super) alt: Option<String>,
    pub(super) gemini_generate_without_alt: bool,
    pub(super) reference: Option<String>,
    /// The session the usage records name.
    pub(super) session: std::sync::OnceLock<crate::observability::usage_record::SessionFacts>,
    /// Who the session and conversation-prefix keys are scoped to.
    pub(super) caller: String,
    pub(super) stream: bool,
    /// The public route name as the client sent it.
    pub(super) model: String,
    pub(super) began: Instant,
    /// The HTTP request's arrival, for the usage record.
    pub(super) origin: Arc<crate::observability::api::Clock>,
    /// The authenticated client, for the executors' request context (old `call.caller`).
    pub(super) access: Caller,
    /// The client's request headers and decoded body, as the executors' request context
    /// reads them (old `Call::headers`, `Call::body`).
    pub(super) headers: HeaderMap,
    pub(super) body: Bytes,
}

impl Call {
    pub(super) fn uncatalogued_model(
        &self,
        rt: &Runtime,
        obs: &crate::observability::capture::dispatcher::Exchange,
        selected: &Arc<str>,
    ) -> Option<u32> {
        if obs.ended.is_cancelled() {
            return None;
        }
        let table = self.uncatalogued.get_or_init(|| {
            let table = Arc::new(std::sync::Mutex::new(Uncatalogued::default()));
            let weak = Arc::downgrade(&table);
            let ended = obs.ended.clone();
            rt.tasks.spawn(async move {
                ended.cancelled().await;
                if let Some(table) = weak.upgrade() {
                    *table.lock().unwrap() = Uncatalogued::default();
                }
            });
            table
        });
        let mut held = table.try_lock().ok()?;
        if obs.ended.is_cancelled() {
            return None;
        }
        held.ordinal(selected)
    }

    /// Whether the turn runs without its client. Compact answers in the foreground whatever
    /// `background` says, and a socket ends its turns itself.
    pub(super) fn background(&self, turn: Turn) -> bool {
        self.protocol.operation() == Operation::Generate && turn.background && self.socket.is_none()
    }

    /// What cancels the turn, unless its HTTP client does by leaving: its socket, or the API for a
    /// background turn.
    pub(super) fn turn_cancel(&self, turn: Option<Turn>) -> Option<CancellationToken> {
        match &self.socket {
            Some(socket) => Some(socket.cancel.clone()),
            None => turn
                .filter(|turn| self.background(*turn))
                .map(|_| CancellationToken::new()),
        }
    }

    /// Whether the request runs to its end without its client: a background response, or a request
    /// that asked for a stream it can resume. Any other one ends once its client leaves.
    pub(super) fn outlives_client(&self, turn: Option<Turn>) -> bool {
        self.headers.contains_key(resume::CURSOR_HEADER) || turn.is_some_and(|turn| self.background(turn))
    }

    pub(super) fn gemini_wire(&self, shown: Option<&str>, provider: &str) -> GeminiWire {
        if self.gemini_generate_without_alt && shown.is_some() && provider == ck_provider::gemini_exec::PROVIDER {
            GeminiWire::ForcedAliasNoAlt
        } else {
            GeminiWire::Canonical
        }
    }

    pub(super) fn path(&self) -> &'static str {
        self.socket
            .as_ref()
            .map_or_else(|| self.protocol.path(), |socket| socket.path)
    }
}
