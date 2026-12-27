use super::*;

impl Shared {
    pub(super) fn new(slot: Slot, route: Route, proxy: Option<Proxied>, public_ip: String) -> Arc<Self> {
        let (down_tx, down_rx) = mpsc::channel(QUEUE);
        let (up_tx, up_rx) = mpsc::channel(QUEUE);
        let (from_client_tx, from_client) = mpsc::channel(QUEUE);
        let (from_upstream_tx, from_upstream) = mpsc::channel(QUEUE);
        let client_open = Arc::new(AtomicBool::new(false));
        let events = Events {
            from_client,
            to_client: down_tx,
            client_open: client_open.clone(),
            from_upstream,
            to_upstream: up_tx,
        };
        Arc::new(Self {
            id: crate::inference::dispatch::request_id(),
            route,
            forwarding_logged: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            state: Mutex::new(State {
                slot: Some(slot),
                ..State::default()
            }),
            gathered: [watch::channel(false).0, watch::channel(false).0],
            outputs: [OnceLock::new(), OnceLock::new()],
            channels: [OnceLock::new(), OnceLock::new()],
            receivers: [Mutex::new(Some(down_rx)), Mutex::new(Some(up_rx))],
            inbox: [Mutex::new(Some(from_client_tx)), Mutex::new(Some(from_upstream_tx))],
            client_open,
            events: Mutex::new(Some(events)),
            rtp: Default::default(),
            tasks: Mutex::default(),
            pcs: OnceLock::new(),
            created: Mutex::default(),
            public_ip,
            proxy,
            local_offer: OnceLock::new(),
            tunnels: Mutex::default(),
            after_close: Arc::new(Mutex::new(Some(Vec::new()))),
        })
    }

    /// Runs `then` once a started close finished, or at once after that.
    pub(super) fn on_closed(&self, then: Box<dyn FnOnce() + Send>) {
        let mut hooks = self.after_close.lock().unwrap_or_else(PoisonError::into_inner);
        match hooks.as_mut() {
            Some(pending) => pending.push(then),
            None => {
                drop(hooks);
                then();
            }
        }
    }

    /// `installCandidateTunnels`: false (and the tunnels closed) once the session closed.
    /// `close` sets `closed` before it drains, so no tunnel outlives the session.
    pub(super) fn install_tunnels(&self, tunnels: Vec<Tunnel>) -> bool {
        let mut installed = self.tunnels.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return false;
        }
        installed.extend(tunnels);
        true
    }

    pub(super) fn close_tunnels(&self) {
        drop(std::mem::take(
            &mut *self.tunnels.lock().unwrap_or_else(PoisonError::into_inner),
        ));
    }

    /// `logForwardingStarted`: once per session, from the first tunnel that forwarded or
    /// the upstream peer connecting, whichever comes first.
    pub(super) fn forwarding_started(&self) {
        if self.forwarding_logged.swap(true, Ordering::SeqCst) {
            return;
        }
        let call_id = self.lock().call_id.clone();
        let (id, auth_index, credential) = (&self.id, &self.route.auth_index, &self.route.credential);
        match &self.proxy {
            Some(proxy) => tracing::info!(
                media_session_id = %id,
                call_id,
                auth_index = %auth_index,
                credential = %credential,
                connection = %format!("via {} proxy", proxy.scheme),
                remote_transport = "tcp",
                proxy_scheme = %proxy.scheme,
                "codex live remote media forwarding started"
            ),
            None => tracing::info!(
                media_session_id = %id,
                call_id,
                auth_index = %auth_index,
                credential = %credential,
                connection = "direct",
                remote_transport = "ice",
                "codex live remote media forwarding started"
            ),
        }
    }

    /// Registers a new peer; one created after the session closed is closed at once.
    pub(super) fn register(&self, pc: &Arc<dyn PeerConnection>) {
        let mut created = self.created.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            let pc = pc.clone();
            tokio::spawn(async move {
                let _ = pc.close().await;
            });
            return;
        }
        created.push(pc.clone());
    }

    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a relay task until the session closes. The closed check and the registration
    /// happen under the task-list lock that `close` drains, so none escapes.
    pub(super) fn spawn(&self, task: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        tasks.push(tokio::spawn(task).abort_handle());
    }

    /// Waits for ICE gathering to complete, at most [`GATHER_BOUND`]; past it the local
    /// description carries the candidates gathered so far. A session closed meanwhile
    /// fails at once instead of going on with negotiation.
    pub(super) async fn gathered(&self, side: Side) -> Result<(), String> {
        let closed = || self.closed.load(Ordering::SeqCst);
        let mut rx = self.gathered[side as usize].subscribe();
        let waited = tokio::time::timeout(GATHER_BOUND, rx.wait_for(|done| *done || closed())).await;
        if closed() {
            return Err("peer connection closed".into());
        }
        match waited {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err("peer connection closed".into()),
            Err(_) => {
                tracing::debug!(
                    media_session_id = %self.id,
                    peer = side.name(),
                    "codex live WebRTC gathering incomplete; continuing with the gathered candidates"
                );
                Ok(())
            }
        }
    }

    /// Binds a data channel to its side: a reader that delivers its messages to the side's
    /// inbox, and a writer that sends this side's queue once the channel is open.
    pub(super) fn attach(self: &Arc<Self>, side: Side, channel: Arc<dyn DataChannel>) {
        if self.channels[side as usize].set(channel.clone()).is_err() {
            tokio::spawn(async move {
                let _ = channel.close().await;
            });
            return;
        }
        let rx = self.receivers[side as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let inbox = self.inbox[side as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let (open_tx, mut open_rx) = watch::channel(false);
        let me = Arc::downgrade(self);
        let client_open = self.client_open.clone();
        let reader = channel.clone();
        let name = side.name();
        self.spawn(async move {
            while let Some(event) = reader.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        let _ = open_tx.send_replace(true);
                        client_open.fetch_or(side == Side::Down, Ordering::Release);
                    }
                    DataChannelEvent::OnMessage(message) => {
                        if message.data.len() > MAX_MESSAGE {
                            fail(
                                &me,
                                side,
                                &format!("{name} DataChannel message exceeds {MAX_MESSAGE} bytes"),
                            );
                            return;
                        }
                        let data = message.data.freeze();
                        let frame = match (message.is_string, std::str::from_utf8(&data)) {
                            (true, Ok(_)) => Frame::Text(data),
                            _ => Frame::Binary(data),
                        };
                        let Some(inbox) = &inbox else { return };
                        if inbox.send(frame).await.is_err() {
                            return;
                        }
                    }
                    DataChannelEvent::OnError => {
                        fail(&me, side, &format!("{name} DataChannel error"));
                        return;
                    }
                    DataChannelEvent::OnClose => {
                        if let Some(inbox) = &inbox {
                            let _ = inbox.send(Frame::Close(None)).await;
                        }
                        return;
                    }
                    _ => {}
                }
            }
            fail(&me, side, &format!("{name} DataChannel closed"));
        });
        let Some(mut rx) = rx else { return };
        let me = Arc::downgrade(self);
        self.spawn(async move {
            if open_rx.wait_for(|open| *open).await.is_err() {
                return;
            }
            while let Some(frame) = rx.recv().await {
                let sent = match frame {
                    Frame::Text(text) => channel.send_text(&String::from_utf8_lossy(&text)).await,
                    Frame::Binary(data) => channel.send(BytesMut::from(data)).await,
                    Frame::Close(_) => continue,
                };
                if let Err(e) = sent {
                    fail(&me, side, &format!("send DataChannel message: {e}"));
                    return;
                }
            }
        });
    }

    /// `CloseWithReason`: idempotent; stops every relay task, closes both peers and
    /// releases the session slot.
    pub(super) fn close(&self, reason: &str) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let call_id = self.lock().call_id.clone();
        tracing::info!(media_session_id = %self.id, call_id, reason, "codex live WebRTC media session closing");
        // Wakes a setup waiting for gathering; it sees `closed` and fails.
        for gathered in &self.gathered {
            gathered.send_modify(|_| {});
        }
        self.close_tunnels();
        for task in self.tasks.lock().unwrap_or_else(PoisonError::into_inner).drain(..) {
            task.abort();
        }
        let channels: Vec<_> = self.channels.iter().filter_map(|c| c.get().cloned()).collect();
        let pcs = std::mem::take(&mut *self.created.lock().unwrap_or_else(PoisonError::into_inner));
        // The slot is released only after both peers closed and freed their ports.
        let slot = self.lock().slot.take();
        let hooks = self.after_close.clone();
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    for channel in channels {
                        let _ = channel.close().await;
                    }
                    for pc in pcs {
                        let _ = pc.close().await;
                    }
                    drop(slot);
                    run_after_close(&hooks);
                });
            }
            Err(_) => run_after_close(&hooks),
        }
    }
}

impl MediaSession for Session {
    fn accept_upstream_answer(&self, answer: String) -> BoxFuture<'_, Result<String, RelayError>> {
        Box::pin(async move {
            let fail = |what: &str, e: &dyn std::fmt::Display| RelayError::new(format!("{what}: {e}"));
            let Some([down, up]) = self.0.pcs.get().cloned() else {
                return Err(RelayError::new("Codex live media session unavailable"));
            };
            let mut dial = Vec::new();
            let answer = match &self.0.proxy {
                None => answer,
                Some(proxy) => {
                    let shared = Arc::downgrade(&self.0);
                    let prepared = tunnel::prepare_answer(
                        &answer,
                        self.0.local_offer.get().map_or("", String::as_str),
                        proxy.dialer.clone(),
                        Arc::new(move || {
                            if let Some(shared) = shared.upgrade() {
                                shared.forwarding_started();
                            }
                        }),
                    )
                    .map_err(RelayError::new)?;
                    for tunnel in &prepared.tunnels {
                        tracing::debug!(
                            media_session_id = %self.0.id,
                            target = %tunnel.target,
                            listener = %tunnel.listener,
                            "codex live TCP proxy: candidate tunnel ready"
                        );
                        dial.push(RTCIceCandidateInit {
                            candidate: format!("candidate:{}", tunnel.candidate),
                            sdp_mid: tunnel.mid.clone(),
                            sdp_mline_index: Some(tunnel.mline),
                            ..Default::default()
                        });
                    }
                    if !self.0.install_tunnels(prepared.tunnels) {
                        return Err(RelayError::new(
                            "Codex live media session closed while configuring TCP proxy",
                        ));
                    }
                    prepared.sdp
                }
            };
            let applied = async {
                let answer = RTCSessionDescription::answer(answer)?;
                up.set_remote_description(answer).await?;
                // webrtc-rs dials a remote TCP passive candidate only when it is added on
                // its own; the copy in the answer is a duplicate it ignores.
                for candidate in dial {
                    up.add_ice_candidate(candidate).await?;
                }
                Ok::<_, webrtc::error::Error>(())
            };
            if let Err(e) = applied.await {
                self.0.close_tunnels();
                return Err(fail("set upstream WebRTC answer", &e));
            }
            let answer = down
                .create_answer(None)
                .await
                .map_err(|e| fail("create downstream WebRTC answer", &e))?;
            down.set_local_description(answer)
                .await
                .map_err(|e| fail("set downstream WebRTC answer", &e))?;
            self.0
                .gathered(Side::Down)
                .await
                .map_err(|e| fail("gather downstream WebRTC candidates", &e))?;
            match down.local_description().await {
                Some(local) if !local.sdp.trim().is_empty() => Ok(advertise(&local.sdp, &self.0.public_ip)),
                _ => Err(RelayError::new("downstream WebRTC answer is empty")),
            }
        })
    }

    fn set_call_id(&self, call_id: &str) {
        self.0.lock().call_id = call_id.trim().to_owned();
    }

    fn events(&self) -> Option<Events> {
        self.0.events.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    fn rtp(&self) -> Rtp {
        let side = |side: Side| {
            self.0.rtp[side as usize]
                .each_ref()
                .map(|count| count.load(Ordering::Relaxed))
        };
        Rtp {
            client: side(Side::Down),
            upstream: side(Side::Up),
        }
    }

    fn close(&self, reason: &str) {
        self.0.close(reason);
    }

    fn after_close(&self, then: Box<dyn FnOnce() + Send>) {
        self.0.on_closed(then);
    }
}
