//! The WebRTC media relay (media.go `pionMediaRelay`) on webrtc-rs, a pion port. Feature
//! `media-relay`.
//!
//! Each call gets two peer connections: one answering the client's offer (downstream) and
//! one offering to the Codex upstream. Opus RTP is forwarded between them with its payload
//! unchanged; only the header fields each leg negotiated are rewritten. The `oai-events`
//! data channel messages go to the call's live session ([`super::relay::Events`]), which
//! admits and forwards them; anything else is dropped. A data channel message over 256 KiB,
//! a failed or remotely closed peer, or a failed data channel ends that peer's side.
//!
//! A credential with a proxy keeps the upstream peer on loopback and reaches the upstream
//! over ICE-TCP through that proxy (tunnel.rs, Go tcp_proxy.go).
//!
//! ponytail: pion behaviour webrtc-rs 0.21 lacks (more at `ice_url`, `advertise`):
//! `disable-private-remote-ips` filters the client's offered candidates, not peer-reflexive
//! ones learned from STUN.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use bytes::BytesMut;
use ck_provider::exec_session::Frame;
use futures_util::future::BoxFuture;
use rtc::media_stream::MediaStreamTrack;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::Track;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_rtp::TrackLocalStaticRTP;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, Registry,
    SettingEngineBuilder, register_default_interceptors,
};
use webrtc::rtp_transceiver::RtpSender;

use super::dialer::{self, Dial, proxy_scheme};
use super::relay::{
    Events, Hold, Limiter, MediaRelay, MediaSession, NewSession, RelayConfig, RelayError, Route, Rtp, Slot,
};
use super::tunnel::{self, Tunnel};

/// `realtimeDataChannelLabel`.
const LABEL: &str = "oai-events";
/// `mediaDataQueueSize`, `mediaDataMessageMaxSize`, `mediaDataBufferedMaxSize`.
const QUEUE: usize = 64;
const MAX_MESSAGE: usize = 256 << 10;
const BUFFERED_MAX: usize = 1 << 20;
/// The most ICE candidates a client's offer may list. A host lists a few per network interface;
/// the relay sends connectivity checks to every address listed, so a longer list would aim
/// them at hosts of the client's choosing.
const MAX_OFFER_CANDIDATES: usize = 32;
/// Opus as Go registers it (payload type 111).
const OPUS_FMTP: &str = "minptime=10;useinbandfec=1";
/// How long gathering may run before the session goes on with the candidates it has.
/// pion gives each STUN server its 5 s `stunGatherTimeout`, then completes gathering;
/// webrtc-rs 0.21 keeps a timed-out STUN client and never completes.
// ponytail: a TURN allocation slower than this loses its relay candidate, which pion
// would still wait for.
const GATHER_BOUND: Duration = Duration::from_secs(6);

pub(super) struct Relay {
    config: RelayConfig,
    limiter: Arc<Limiter>,
    /// Bind and advertise only this address (tests use loopback).
    bind_ip: Option<IpAddr>,
}

impl Relay {
    pub fn new(config: &RelayConfig, limiter: Arc<Limiter>) -> Self {
        let skipped = ungathered_ice_schemes(config);
        if !skipped.is_empty() {
            // ponytail: webrtc-rs 0.21 gathers relay candidates over UDP TURN only; pion
            // also uses TURN over TCP and TLS. Those servers are skipped with this warning.
            tracing::warn!(
                schemes = ?skipped,
                "codex.live-media-relay: TURN over TCP or TLS is not supported by this build; these ICE servers are skipped"
            );
        }
        if !config.public_ip.trim().is_empty() && config.public_ip.trim().parse::<IpAddr>().is_err() {
            tracing::warn!(
                "codex.live-media-relay.public-ip is not an IP address; host candidates keep their addresses"
            );
        }
        Self {
            config: config.clone(),
            limiter,
            bind_ip: None,
        }
    }

    /// One peer connection with Go's media and network settings. Tries each free port of
    /// `udp-port-min..=udp-port-max` until one binds. A proxied session's upstream peer
    /// stays on loopback instead (Go `newPionProxyAPI`).
    async fn peer(&self, side: Side, shared: &Arc<Shared>) -> Result<Arc<dyn PeerConnection>, String> {
        if side == Side::Up && shared.proxy.is_some() {
            return self.build(side, shared, Net::Loopback, false).await;
        }
        // pion gathers host candidates on every interface of both families.
        let ips: Vec<IpAddr> = match self.bind_ip {
            Some(ip) => vec![ip],
            None if ipv6_host() => vec![Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()],
            None => vec![Ipv4Addr::UNSPECIFIED.into()],
        };
        let (min, max) = (self.config.udp_port_min, self.config.udp_port_max);
        let ports: Vec<u16> = if min == 0 {
            vec![0]
        } else {
            let span = u32::from(max - min) + 1;
            let start = getrandom::u32().unwrap_or(0) % span;
            (0..span).map(|i| min + ((start + i) % span) as u16).collect()
        };
        let mut last = String::from("no free UDP port in the codex.live-media-relay range");
        let mut cursors = vec![0; ips.len()];
        while let Some(addrs) = next_ports(&ips, &ports, &mut cursors, port_free) {
            match self.build(side, shared, Net::Udp(addrs.clone()), true).await {
                Ok(pc) => return Ok(pc),
                // pion only logs a failed mDNS socket (no multicast interface); webrtc-rs
                // fails the peer, so retry without mDNS queries.
                Err(e) if e.contains("No such device") || e.contains("multicast") => {
                    tracing::debug!(error = %e, "codex live media: mDNS unavailable; continuing without it");
                    match self.build(side, shared, Net::Udp(addrs), false).await {
                        Ok(pc) => return Ok(pc),
                        Err(e) => last = e,
                    }
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    async fn build(
        &self,
        side: Side,
        shared: &Arc<Shared>,
        net: Net,
        mdns: bool,
    ) -> Result<Arc<dyn PeerConnection>, String> {
        let mut media = MediaEngine::default();
        media
            .register_codec(opus_parameters(), RtpCodecKind::Audio)
            .map_err(|e| format!("register Opus codec: {e}"))?;
        let registry = register_default_interceptors(Registry::new(), &mut media)
            .map_err(|e| format!("register WebRTC interceptors: {e}"))?;
        let mut settings = SettingEngineBuilder::new();
        let (udp, tcp, ice_servers) = match net {
            Net::Udp(addrs) => {
                if addrs.iter().any(|a| a.ip().is_loopback()) {
                    settings = settings.with_include_loopback_candidate(true);
                }
                let servers = self
                    .config
                    .ice_servers
                    .iter()
                    .map(|s| RTCIceServer {
                        urls: s.urls.iter().map(|u| ice_url(u.trim())).collect(),
                        username: s.username.clone(),
                        credential: s.credential.clone(),
                    })
                    .collect();
                (addrs, vec![], servers)
            }
            Net::Loopback => {
                use rtc::ice::network_type::NetworkType;
                settings = settings.with_include_loopback_candidate(true).with_network_types(vec![
                    NetworkType::Udp4,
                    NetworkType::Udp6,
                    NetworkType::Tcp4,
                    NetworkType::Tcp6,
                ]);
                (loopback(), loopback(), vec![])
            }
        };
        if !mdns {
            settings = settings.with_multicast_dns_mode(rtc::ice::mdns::MulticastDnsMode::Disabled);
        }
        let pc = PeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().with_ice_servers(ice_servers).build())
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings.build())
            .with_handler(Arc::new(Handler {
                shared: Arc::downgrade(shared),
                side,
            }))
            .with_udp_addrs(udp)
            // TCP binds give the peer its ICE-TCP active candidate (it dials the
            // tunnel); webrtc-rs also listens there, on loopback only.
            .with_tcp_addrs(tcp)
            .with_data_channel_send_buffer_limit(BUFFERED_MAX)
            .build()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(pc))
    }

    async fn start(&self, offer: String, shared: &Arc<Shared>) -> Result<String, RelayError> {
        let fail = |what: &str, e: &dyn std::fmt::Display| RelayError::new(format!("{what}: {e}"));
        // Each peer is registered the moment it exists, so a cancelled or failed setup
        // closes whatever was created (webrtc-rs peers only stop on an explicit close).
        let down = self
            .peer(Side::Down, shared)
            .await
            .map_err(|e| fail("create downstream PeerConnection", &e))?;
        shared.register(&down);
        let up = self
            .peer(Side::Up, shared)
            .await
            .map_err(|e| fail("create upstream PeerConnection", &e))?;
        shared.register(&up);
        let _ = shared.pcs.set([down.clone(), up.clone()]);
        let offer = if self.config.disable_private_remote_ips {
            public_candidates_only(&offer)
        } else {
            offer
        };
        let offer = RTCSessionDescription::offer(offer).map_err(|e| fail("set downstream WebRTC offer", &e))?;
        down.set_remote_description(offer)
            .await
            .map_err(|e| fail("set downstream WebRTC offer", &e))?;
        for (side, pc) in [(Side::Down, &down), (Side::Up, &up)] {
            let track = Arc::new(TrackLocalStaticRTP::new(opus_track()));
            let sender = pc.add_track(track.clone()).await.map_err(|e| {
                let what = if side == Side::Down {
                    "add downstream audio track"
                } else {
                    "add upstream audio track"
                };
                fail(what, &e)
            })?;
            let ssrc = track.ssrcs().await.first().copied().unwrap_or_default();
            let _ = shared.outputs[side as usize].set(Output {
                track,
                sender,
                ssrc,
                payload_type: OnceLock::new(),
            });
        }
        let channel = up
            .create_data_channel(LABEL, None)
            .await
            .map_err(|e| fail("create upstream DataChannel", &e))?;
        shared.attach(Side::Up, channel);
        let offer = up
            .create_offer(None)
            .await
            .map_err(|e| fail("create upstream WebRTC offer", &e))?;
        up.set_local_description(offer)
            .await
            .map_err(|e| fail("set upstream WebRTC offer", &e))?;
        shared
            .gathered(Side::Up)
            .await
            .map_err(|e| fail("gather upstream WebRTC candidates", &e))?;
        let local = match up.local_description().await {
            Some(local) if !local.sdp.trim().is_empty() => local.sdp,
            _ => return Err(RelayError::new("upstream WebRTC offer is empty")),
        };
        if shared.proxy.is_some() {
            // Loopback only: no public-ip to advertise. The answer is checked against it.
            let _ = shared.local_offer.set(local.clone());
            return Ok(local);
        }
        Ok(advertise(&local, &self.config.public_ip))
    }
}

impl MediaRelay for Relay {
    fn new_session(&self, offer: String, route: Route, hold: Hold) -> BoxFuture<'_, NewSession> {
        Box::pin(async move {
            // A lone carriage return ends a line too: the SDP parser skips one before a line.
            let lines = offer.split(['\r', '\n']);
            if lines.filter(|line| line.starts_with("a=candidate:")).count() > MAX_OFFER_CANDIDATES {
                return Err(RelayError {
                    status: 400,
                    message: format!("WebRTC offer exceeds the {MAX_OFFER_CANDIDATES} candidate limit"),
                });
            }
            // `proxyutil.BuildDialer` before taking a slot.
            let proxy = dialer::build(&route.proxy_url)
                .map_err(|e| RelayError::new(format!("configure Codex live remote TCP proxy: {e}")))?
                .map(|dialer| Proxied {
                    dialer: Arc::new(dialer),
                    scheme: proxy_scheme(&route.proxy_url),
                });
            let slot = self.limiter.acquire(&route.client_key)?;
            let shared = Shared::new(slot, route, proxy, self.config.public_ip.clone());
            match &shared.proxy {
                Some(proxy) => tracing::info!(
                    media_session_id = %shared.id,
                    remote_transport = "tcp",
                    proxy_scheme = %proxy.scheme,
                    "codex live WebRTC media session created"
                ),
                None => tracing::info!(media_session_id = %shared.id, "codex live WebRTC media session created"),
            }
            // Closes the session if setup fails or this future is dropped (the request
            // went away mid-negotiation), as Go's `Close` on those paths, and keeps `hold`
            // until that close finished.
            let mut guard = SetupGuard {
                shared: Some(shared.clone()),
                hold: Some(hold),
            };
            let sdp = match self.start(offer, &shared).await {
                Ok(sdp) => sdp,
                Err(e) => {
                    // Go's `Close` returns after the peers closed; so does this error, so
                    // the caller's credential outlives the session.
                    drop(guard);
                    let (done, closed) = tokio::sync::oneshot::channel();
                    shared.on_closed(Box::new(move || {
                        let _ = done.send(());
                    }));
                    let _ = closed.await;
                    return Err(e);
                }
            };
            guard.shared = None;
            Ok((Arc::new(Session(shared)) as Arc<dyn MediaSession>, sdp))
        })
    }
}

mod setup;
use setup::*;

/// `isPublicRemoteIP` (net.IP semantics: IPv4-mapped addresses count as IPv4).
pub(super) fn is_public_remote_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v) => {
            !(v.is_unspecified() || v.is_loopback() || v.is_private() || v.is_link_local() || v.is_multicast())
        }
        IpAddr::V6(v) => {
            !(v.is_unspecified()
                || v.is_loopback()
                || v.is_unique_local()
                || v.is_unicast_link_local()
                || v.is_multicast())
        }
    }
}

/// The offer without candidates whose address is not a public IP (pion's remote IP
/// filter; mDNS names resolve to private addresses, so they go too).
#[derive(Default)]
struct State {
    call_id: String,
    slot: Option<Slot>,
}

/// Everything the two peers' callbacks and the session handle share.
struct Shared {
    id: String,
    /// Log-safe credential identity for the forwarding-started line.
    route: Route,
    forwarding_logged: AtomicBool,
    closed: AtomicBool,
    failed: AtomicBool,
    state: Mutex<State>,
    gathered: [watch::Sender<bool>; 2],
    outputs: [OnceLock<Output>; 2],
    channels: [OnceLock<Arc<dyn DataChannel>>; 2],
    /// Messages to send on each side's channel until it attaches ([`Events`] holds the
    /// senders).
    receivers: [Mutex<Option<mpsc::Receiver<Frame>>>; 2],
    /// Where each side's channel delivers its messages; dropped when that side fails, which
    /// ends its receiver in [`Events`] while the other side's stays open.
    inbox: [Mutex<Option<mpsc::Sender<Frame>>>; 2],
    /// [`Events::client_open`].
    client_open: Arc<AtomicBool>,
    /// The live session's ends of both channels, until it takes them.
    events: Mutex<Option<Events>>,
    /// RTP forwarded from each side: packets, payload bytes.
    rtp: [[AtomicU64; 2]; 2],
    tasks: Mutex<Vec<AbortHandle>>,
    /// The two peers once both exist, for negotiation.
    pcs: OnceLock<[Arc<dyn PeerConnection>; 2]>,
    /// Every peer created so far, closed with the session.
    created: Mutex<Vec<Arc<dyn PeerConnection>>>,
    /// `public-ip`, advertised in place of host candidate addresses.
    public_ip: String,
    /// Set when the credential has a proxy: media reaches the upstream through it.
    proxy: Option<Proxied>,
    /// The upstream offer as gathered, for the proxied answer's ICE credentials.
    local_offer: OnceLock<String>,
    /// The proxied answer's candidate tunnels, closed with the session.
    tunnels: Mutex<Vec<Tunnel>>,
    /// Run once a close finished; `None` after that.
    after_close: AfterClose,
}

type AfterClose = Arc<Mutex<Option<Vec<Box<dyn FnOnce() + Send>>>>>;

fn run_after_close(hooks: &AfterClose) {
    let hooks = hooks.lock().unwrap_or_else(PoisonError::into_inner).take();
    for hook in hooks.into_iter().flatten() {
        hook();
    }
}

mod shared;

/// A data channel failure (`dataChannelPipe.reportError`).
fn fail(shared: &Weak<Shared>, side: Side, detail: &str) {
    let Some(shared) = shared.upgrade() else { return };
    fail_shared(&shared, side, "data_channel_failed", detail);
}

/// `pionMediaSession.fail`: ends `side`'s messages, then closes the session once with
/// `reason`. The call's live session sees that side end and closes the call.
fn fail_shared(shared: &Shared, side: Side, reason: &str, detail: &str) {
    shared.inbox[side as usize]
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if shared.failed.swap(true, Ordering::SeqCst) {
        return;
    }
    tracing::warn!(media_session_id = %shared.id, reason, detail, "codex live WebRTC media session failed");
    shared.close(reason);
}

struct Handler {
    shared: Weak<Shared>,
    side: Side,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete
            && let Some(shared) = self.shared.upgrade()
        {
            shared.gathered[self.side as usize].send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let Some(shared) = self.shared.upgrade() else { return };
        tracing::debug!(media_session_id = %shared.id, peer = self.side.name(), %state, "codex live WebRTC peer state changed");
        match state {
            RTCPeerConnectionState::Connected if self.side == Side::Up => shared.forwarding_started(),
            RTCPeerConnectionState::Failed => {
                fail_shared(
                    &shared,
                    self.side,
                    &format!("{}_failed", self.side.name()),
                    "PeerConnection failed",
                );
            }
            RTCPeerConnectionState::Closed if !shared.closed.load(Ordering::SeqCst) => {
                fail_shared(
                    &shared,
                    self.side,
                    &format!("{}_closed", self.side.name()),
                    "PeerConnection closed",
                );
            }
            _ => {}
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let Some(shared) = self.shared.upgrade() else { return };
        if track.kind().await != RtpCodecKind::Audio {
            return;
        }
        let me = Arc::downgrade(&shared);
        let (from, to) = (self.side, self.side.other());
        shared.spawn(async move {
            while let Some(event) = track.poll().await {
                let TrackRemoteEvent::OnRtpPacket(mut packet) = event else {
                    continue;
                };
                let Some(shared) = me.upgrade() else { return };
                let Some(output) = shared.outputs[to as usize].get() else {
                    continue;
                };
                let Some(payload_type) = output.payload_type().await else {
                    continue;
                };
                // `normalizeRTPPacket`: header extensions are not negotiated across legs.
                packet.header.extension = false;
                packet.header.extension_profile = 0;
                packet.header.extensions.clear();
                packet.header.ssrc = output.ssrc;
                packet.header.payload_type = payload_type;
                let bytes = packet.payload.len() as u64;
                if output.track.write_rtp(packet).await.is_err() {
                    return;
                }
                let [packets, payload] = &shared.rtp[from as usize];
                packets.fetch_add(1, Ordering::Relaxed);
                payload.fetch_add(bytes, Ordering::Relaxed);
            }
        });
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let Some(shared) = self.shared.upgrade() else { return };
        if self.side != Side::Down {
            return;
        }
        if channel.label().await.ok().as_deref() != Some(LABEL) {
            let _ = channel.close().await;
            return;
        }
        shared.attach(Side::Down, channel);
    }
}

/// The handle the call keeps (`pionMediaSession`).
struct Session(Arc<Shared>);

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
