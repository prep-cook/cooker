use super::*;

/// Where a peer's sockets live.
pub(super) enum Net {
    /// UDP on these wildcards or addresses, all on one port (the configured range, or
    /// any port).
    Udp(Vec<SocketAddr>),
    /// UDP and TCP on loopback only: a proxied session's upstream peer.
    Loopback,
}

/// The loopback addresses a proxied upstream peer binds: IPv4, and IPv6 where the host
/// has it (pion gathers both families' loopback candidates).
pub(super) fn loopback() -> Vec<SocketAddr> {
    static V6: OnceLock<bool> = OnceLock::new();
    let mut addrs = vec![SocketAddr::new(Ipv4Addr::LOCALHOST.into(), 0)];
    if *V6.get_or_init(|| std::net::UdpSocket::bind((Ipv6Addr::LOCALHOST, 0)).is_ok()) {
        addrs.push(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 0));
    }
    addrs
}

/// How a proxied session reaches the upstream.
pub(super) struct Proxied {
    pub(super) dialer: Arc<dyn Dial>,
    /// For logs (Go `proxyScheme`).
    pub(super) scheme: String,
}

/// Closes a session whose setup did not finish, then drops `hold` once that close
/// finished. Without a session to close, `hold` drops with the guard.
pub(super) struct SetupGuard {
    pub(super) shared: Option<Arc<Shared>>,
    pub(super) hold: Option<Hold>,
}

impl Drop for SetupGuard {
    fn drop(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.close("closed");
            if let Some(hold) = self.hold.take() {
                shared.on_closed(Box::new(move || drop(hold)));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Side {
    Down = 0,
    Up = 1,
}

impl Side {
    pub(super) fn other(self) -> Self {
        match self {
            Side::Down => Side::Up,
            Side::Up => Side::Down,
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Side::Down => "downstream",
            Side::Up => "upstream",
        }
    }
}

pub(super) fn opus_codec() -> RTCRtpCodec {
    RTCRtpCodec {
        mime_type: "audio/opus".into(),
        clock_rate: 48000,
        channels: 2,
        sdp_fmtp_line: OPUS_FMTP.into(),
        rtcp_feedback: vec![],
    }
}

pub(super) fn opus_parameters() -> RTCRtpCodecParameters {
    RTCRtpCodecParameters {
        rtp_codec: opus_codec(),
        payload_type: 111,
    }
}

pub(super) fn opus_track() -> MediaStreamTrack {
    MediaStreamTrack::new(
        "codex-live".into(),
        "audio".into(),
        "audio".into(),
        RtpCodecKind::Audio,
        vec![RTCRtpEncodingParameters {
            rtp_coding_parameters: RTCRtpCodingParameters {
                ssrc: Some(getrandom::u32().unwrap_or(1)),
                ..Default::default()
            },
            codec: opus_codec(),
            ..Default::default()
        }],
    )
}

/// Where relayed RTP for one side goes. pion's `TrackLocalStaticRTP` rewrites SSRC and
/// payload type to the sender's binding; webrtc-rs rejects packets that do not carry
/// them, so the relay sets both.
pub(super) struct Output {
    pub(super) track: Arc<TrackLocalStaticRTP>,
    pub(super) sender: Arc<dyn RtpSender>,
    pub(super) ssrc: u32,
    pub(super) payload_type: OnceLock<u8>,
}

impl Output {
    pub(super) async fn payload_type(&self) -> Option<u8> {
        if let Some(pt) = self.payload_type.get() {
            return Some(*pt);
        }
        let parameters = self.sender.get_parameters().await.ok()?;
        let pt = parameters
            .rtp_parameters
            .codecs
            .iter()
            .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case("audio/opus"))?
            .payload_type;
        Some(*self.payload_type.get_or_init(|| pt))
    }
}

/// An ICE server URL with the default port Go's parser supplies (3478, or 5349 for the
/// TLS schemes); webrtc-rs needs it explicit. `turn:host?transport=tcp` keeps its query.
pub(super) fn ice_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once(':') else {
        return url.to_owned();
    };
    let default = match scheme.to_ascii_lowercase().as_str() {
        "stun" | "turn" => 3478,
        "stuns" | "turns" => 5349,
        _ => return url.to_owned(),
    };
    let (host, query) = match rest.split_once('?') {
        Some((host, query)) => (host, Some(query)),
        None => (rest, None),
    };
    let has_port = match host.rfind(']') {
        Some(bracket) => host[bracket..].contains(':'),
        None => host.contains(':'),
    };
    let host = if has_port {
        host.to_owned()
    } else {
        format!("{host}:{default}")
    };
    match query {
        Some(query) => format!("{scheme}:{host}?{query}"),
        None => format!("{scheme}:{host}"),
    }
}

/// The schemes of the URLs webrtc-rs 0.21 accepts but never gathers from: TURN over TCP and
/// TURN over TLS. Only the scheme is logged: a URL can carry credentials in its query.
pub(super) fn ungathered_ice_schemes(config: &RelayConfig) -> Vec<String> {
    config
        .ice_servers
        .iter()
        .flat_map(|s| s.urls.iter())
        .map(|u| u.trim())
        .filter(|u| {
            let lower = u.to_ascii_lowercase();
            lower.starts_with("turns:") || (lower.starts_with("turn:") && lower.contains("transport=tcp"))
        })
        .filter_map(|u| u.split_once(':').map(|(scheme, _)| scheme.to_owned()))
        .collect()
}

/// The next bind addresses to try: for each family the next port of `ports` (from its
/// cursor on) that is free in that family, like pion's per-address port allocation. Each
/// family keeps its own cursor; a failed attempt advances them all. `None` once a family
/// has no free port left.
pub(super) fn next_ports(
    ips: &[IpAddr],
    ports: &[u16],
    cursors: &mut [usize],
    free: impl Fn(IpAddr, u16) -> bool,
) -> Option<Vec<SocketAddr>> {
    let mut addrs = Vec::with_capacity(ips.len());
    for (ip, cursor) in ips.iter().zip(cursors.iter_mut()) {
        while ports.get(*cursor).is_some_and(|port| *port != 0 && !free(*ip, *port)) {
            *cursor += 1;
        }
        addrs.push(SocketAddr::new(*ip, *ports.get(*cursor)?));
        *cursor += 1;
    }
    Some(addrs)
}

/// Whether `port` can be bound in `ip`'s family (IPv6 checked on its own, not as a
/// dual-stack socket that would also need the IPv4 port).
pub(super) fn port_free(ip: IpAddr, port: u16) -> bool {
    use socket2::{Domain, Socket, Type};
    let addr = SocketAddr::new(ip, port);
    let Ok(socket) = Socket::new(Domain::for_address(addr), Type::DGRAM, None) else {
        return false;
    };
    if ip.is_ipv6() && socket.set_only_v6(true).is_err() {
        return false;
    }
    socket.bind(&addr.into()).is_ok()
}

/// Whether webrtc-rs turns `[::]` into IPv6 host candidates: some interface address is
/// not loopback, unspecified or link-local. Without one it would bind the wildcard itself
/// and advertise `::`.
pub(super) fn ipv6_host() -> bool {
    rtc::shared::ifaces::ifaces().is_ok_and(|list| {
        list.iter().filter_map(|i| i.addr).any(|a| match a.ip() {
            IpAddr::V6(v) => !(v.is_loopback() || v.is_unspecified() || v.is_unicast_link_local()),
            IpAddr::V4(_) => false,
        })
    })
}

/// pion's `SetNAT1To1IPs(public-ip, host)`: host candidates of the public address's family
/// advertise it (the socket stays bound locally); the other family keeps its addresses.
/// webrtc-rs keeps the setting but never applies it, so the gathered SDP is rewritten.
pub(super) fn advertise(sdp: &str, public_ip: &str) -> String {
    // net.IP semantics: an IPv4-mapped address is IPv4 and prints as one.
    let Ok(public) = public_ip.trim().parse::<IpAddr>().map(|ip| ip.to_canonical()) else {
        return sdp.to_owned();
    };
    let public_ip = public.to_string();
    let public_ip = public_ip.as_str();
    sdp.split_inclusive('\n')
        .map(|line| {
            let Some(rest) = line.strip_prefix("a=candidate:") else {
                return line.to_owned();
            };
            let mut fields: Vec<&str> = rest.split(' ').collect();
            let host = fields.get(6) == Some(&"typ") && fields.get(7).is_some_and(|t| t.trim_end() == "host");
            let family = |a: &&str| {
                a.parse::<IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical().is_ipv4() == public.is_ipv4())
            };
            if host && fields.get(4).is_some_and(family) {
                fields[4] = public_ip;
                return format!("a=candidate:{}", fields.join(" "));
            }
            line.to_owned()
        })
        .collect()
}

pub(super) fn public_candidates_only(sdp: &str) -> String {
    sdp.split_inclusive('\n')
        .filter(|line| {
            // The SDP parser skips carriage returns before a line.
            let Some(rest) = line.trim_start_matches('\r').strip_prefix("a=candidate:") else {
                return true;
            };
            rest.split_whitespace()
                .nth(4)
                .and_then(|addr| addr.parse::<IpAddr>().ok())
                .is_some_and(is_public_remote_ip)
        })
        .collect()
}
