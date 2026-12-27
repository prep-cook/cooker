//! Go tcp_proxy.go: the upstream half of a proxied media session runs ICE-TCP through
//! the credential's proxy.
//!
//! The upstream peer only has loopback candidates. Its answer keeps nothing but TCP
//! passive host candidates on public addresses, port 443, and each one is rewritten to a
//! local listener. A connection to that listener must first send the ICE binding request
//! the session expects (user `remote:local`, signed with the remote password). Only then
//! does the tunnel dial the fixed upstream address through the proxy and splice the two.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use rtc::sdp::SessionDescription;
use rtc::stun::attributes::{ATTR_FINGERPRINT, ATTR_MESSAGE_INTEGRITY, ATTR_MESSAGE_INTEGRITY_SHA256, ATTR_USERNAME};
use rtc::stun::fingerprint::FINGERPRINT;
use rtc::stun::message::{BINDING_REQUEST, Message};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{AbortHandle, JoinSet};

use super::dialer::{Dial, quote};

/// `maxUpstreamICECandidates`, `maxProxiedTCPCandidates`, `maxUnauthenticatedTCPConns`,
/// `maxInitialSTUNFrameSize`, `stunMessageHeaderSize`.
const MAX_CANDIDATES: usize = 64;
const MAX_TUNNELS: usize = 16;
const MAX_UNAUTHENTICATED: usize = 4;
const MAX_FRAME: usize = 4096;
const STUN_HEADER: usize = 20;

/// `nonRoutableProxyTargetPrefixes`.
const V4_PREFIXES: [(Ipv4Addr, u8); 15] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];
const V6_PREFIXES: [(Ipv6Addr, u8); 14] = [
    (Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 0), 96),
    // IPv4-translated (RFC 2765), not the IPv4-mapped range.
    (Ipv6Addr::new(0, 0, 0, 0, 0xffff, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96),
    (Ipv6Addr::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48),
    (Ipv6Addr::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64),
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23),
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32),
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20),
    (Ipv6Addr::new(0x5f00, 0, 0, 0, 0, 0, 0, 0), 16),
    (Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7),
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xfec0, 0, 0, 0, 0, 0, 0, 0), 10),
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
];

/// The shared address checks look through IPv4 mappings, but the tunnel prefixes
/// apply to the address as supplied.
pub(super) fn is_public_target(ip: IpAddr) -> bool {
    if !super::media::is_public_remote_ip(ip) || matches!(ip.to_canonical(), IpAddr::V4(v) if v.is_broadcast()) {
        return false;
    }
    let listed = match ip {
        IpAddr::V4(v) => V4_PREFIXES
            .iter()
            .any(|(net, len)| u32::from(v) >> (32 - len) == u32::from(*net) >> (32 - len)),
        IpAddr::V6(v) => V6_PREFIXES
            .iter()
            .any(|(net, len)| u128::from(v) >> (128 - len) == u128::from(*net) >> (128 - len)),
    };
    !listed
}

/// One rewritten candidate and the tunnel behind its listener. Dropping it closes the
/// listener and every connection (Go `tcpCandidateTunnel.Close`).
pub(super) struct Tunnel {
    pub target: SocketAddr,
    pub listener: SocketAddr,
    /// The rewritten candidate, its media's mid and index (webrtc-rs dials a TCP passive
    /// candidate only when it is added on its own).
    pub candidate: String,
    pub mid: Option<String>,
    pub mline: u16,
    task: AbortHandle,
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `prepareProxiedUpstreamAnswer`'s result.
pub(super) struct Prepared {
    pub sdp: String,
    pub tunnels: Vec<Tunnel>,
}

/// Called once a tunnel forwarded its first frame (`logForwardingStarted`).
pub(super) type OnForwarding = Arc<dyn Fn() + Send + Sync>;

struct Plan {
    media: usize,
    attribute: usize,
    fields: Vec<String>,
    target: SocketAddr,
}

/// `prepareProxiedUpstreamAnswer`: the answer restricted to proxied candidates, each
/// pointing at a new local tunnel. Must run inside a Tokio runtime.
pub(super) fn prepare_answer(
    answer: &str,
    local_offer: &str,
    dialer: Arc<dyn Dial>,
    on_forwarding: OnForwarding,
) -> Result<Prepared, String> {
    let mut remote = parse_sdp(answer).map_err(|e| format!("parse upstream WebRTC answer for TCP proxy: {e}"))?;
    let local = parse_sdp(local_offer).map_err(|e| format!("parse upstream WebRTC offer for TCP proxy: {e}"))?;
    let (remote_ufrag, remote_password) =
        credentials(&remote).map_err(|e| format!("read upstream WebRTC answer ICE credentials: {e}"))?;
    let (local_ufrag, _) =
        credentials(&local).map_err(|e| format!("read upstream WebRTC offer ICE credentials: {e}"))?;

    let mut plans = Vec::new();
    let mut count = 0;
    for (media_index, media) in remote.media_descriptions.iter_mut().enumerate() {
        let mut kept = Vec::with_capacity(media.attributes.len());
        for attribute in std::mem::take(&mut media.attributes) {
            if !attribute.is_ice_candidate() {
                kept.push(attribute);
                continue;
            }
            count += 1;
            if count > MAX_CANDIDATES {
                return Err(format!(
                    "upstream WebRTC answer exceeds the {MAX_CANDIDATES} candidate limit"
                ));
            }
            let Some((fields, target)) = candidate_plan(attribute.value.as_deref().unwrap_or_default())? else {
                continue;
            };
            if plans.len() >= MAX_TUNNELS {
                return Err(format!(
                    "upstream WebRTC answer exceeds the {MAX_TUNNELS} TCP candidate proxy limit"
                ));
            }
            plans.push(Plan {
                media: media_index,
                attribute: kept.len(),
                fields,
                target,
            });
            kept.push(attribute);
        }
        media.attributes = kept;
    }
    if plans.is_empty() {
        return Err("upstream WebRTC answer has no supported public TCP passive candidate on port 443".into());
    }

    let expected_user = format!("{remote_ufrag}:{local_ufrag}");
    let mut tunnels = Vec::with_capacity(plans.len());
    for mut plan in plans {
        // Dropping `tunnels` on an error closes the ones already open.
        let (address, task) = open(
            plan.target,
            dialer.clone(),
            &expected_user,
            &remote_password,
            on_forwarding.clone(),
        )?;
        plan.fields[4] = address.ip().to_string();
        plan.fields[5] = address.port().to_string();
        let candidate = plan.fields.join(" ");
        let media = &mut remote.media_descriptions[plan.media];
        media.attributes[plan.attribute].value = Some(candidate.clone());
        tunnels.push(Tunnel {
            target: plan.target,
            listener: address,
            candidate,
            mid: media.attribute("mid").flatten().map(str::to_owned),
            mline: plan.media as u16,
            task,
        });
    }
    Ok(Prepared {
        sdp: remote.marshal(),
        tunnels,
    })
}

fn parse_sdp(sdp: &str) -> Result<SessionDescription, String> {
    SessionDescription::unmarshal(&mut std::io::Cursor::new(sdp.as_bytes())).map_err(|e| e.to_string())
}

/// `newTCPCandidateTunnel`: a loopback listener of the target's family and the task that
/// serves it; aborting the task closes everything.
pub(super) fn open(
    target: SocketAddr,
    dialer: Arc<dyn Dial>,
    user: &str,
    password: &str,
    on_forwarding: OnForwarding,
) -> Result<(SocketAddr, AbortHandle), String> {
    if !is_public_target(target.ip()) || target.port() != 443 {
        return Err("Codex live TCP proxy target is not allowed".into());
    }
    if user.trim().is_empty() || password.trim().is_empty() {
        return Err("Codex live TCP proxy tunnel configuration is incomplete".into());
    }
    let ip: IpAddr = if target.is_ipv6() {
        Ipv6Addr::LOCALHOST.into()
    } else {
        Ipv4Addr::LOCALHOST.into()
    };
    let listener = std::net::TcpListener::bind((ip, 0))
        .and_then(|l| l.set_nonblocking(true).map(|()| l))
        .and_then(TcpListener::from_std)
        .map_err(|e| format!("listen for Codex live TCP proxy candidate: {e}"))?;
    let address = listener
        .local_addr()
        .map_err(|_| "Codex live TCP proxy listener returned an invalid address".to_owned())?;
    let task = tokio::spawn(serve(
        listener,
        target,
        dialer,
        user.to_owned(),
        password.to_owned(),
        on_forwarding,
    ))
    .abort_handle();
    Ok((address, task))
}

/// `bundledICECredentials`.
fn credentials(description: &SessionDescription) -> Result<(String, String), &'static str> {
    let session = |key| description.attribute(key).map(String::as_str).unwrap_or_default();
    let mut selected: Option<(String, String)> = None;
    for media in &description.media_descriptions {
        let value = |key| media.attribute(key).map_or(session(key), Option::unwrap_or_default);
        let (ufrag, password) = (value("ice-ufrag").trim(), value("ice-pwd").trim());
        if ufrag.is_empty() && password.is_empty() {
            continue;
        }
        if ufrag.is_empty() || password.is_empty() {
            return Err("SDP contains incomplete ICE credentials");
        }
        match &selected {
            None => selected = Some((ufrag.to_owned(), password.to_owned())),
            Some((u, p)) if u == ufrag && p == password => {}
            Some(_) => return Err("SDP contains inconsistent bundled ICE credentials"),
        }
    }
    let (ufrag, password) = selected.unwrap_or_else(|| {
        (
            session("ice-ufrag").trim().to_owned(),
            session("ice-pwd").trim().to_owned(),
        )
    });
    if ufrag.is_empty() || password.is_empty() {
        return Err("SDP is missing ICE credentials");
    }
    Ok((ufrag, password))
}

/// `proxiedTCPCandidatePlan`: the candidate's fields and fixed target when it is a TCP
/// passive host candidate for component 1; `None` drops it from the answer.
fn candidate_plan(raw: &str) -> Result<Option<(Vec<String>, SocketAddr)>, String> {
    let trimmed = raw.trim();
    let candidate = parse_candidate(trimmed).map_err(|e| format!("parse upstream WebRTC candidate: {e}"))?;
    if !candidate.tcp || !candidate.passive || candidate.component != 1 || !candidate.host {
        return Ok(None);
    }
    if candidate.port != 443 {
        return Err(format!(
            "upstream WebRTC TCP proxy candidate uses disallowed port {}",
            candidate.port
        ));
    }
    let Some(ip) = candidate.ip else {
        return Err("upstream WebRTC TCP proxy candidate address must be an IP".into());
    };
    let ip = ip.to_canonical();
    if !is_public_target(ip) {
        return Err("upstream WebRTC TCP proxy candidate address must be globally routable".into());
    }
    let fields: Vec<String> = trimmed.split_whitespace().map(str::to_owned).collect();
    if fields.len() < 8 {
        return Err("upstream WebRTC TCP proxy candidate is malformed".into());
    }
    Ok(Some((fields, SocketAddr::new(ip, candidate.port))))
}

/// What the plan reads from pion's `ice.UnmarshalCandidate`.
struct Candidate {
    tcp: bool,
    passive: bool,
    host: bool,
    component: u16,
    port: u16,
    ip: Option<IpAddr>,
}

fn parse_candidate(raw: &str) -> Result<Candidate, String> {
    let raw = raw.strip_prefix("candidate:").unwrap_or(raw);
    let short = |what: &str| format!("attribute not long enough to be ICE candidate: expected {what} in {raw}");
    let mut pos = 0;
    char_token(raw, &mut pos, 32).map_err(|e| format!("failed to parse foundation: {e} in {raw}"))?;
    if pos >= raw.len() {
        return Err(short("component"));
    }
    let component = digit_token(raw, &mut pos, 5).map_err(|e| format!("failed to parse component: {e} in {raw}"))?;
    if pos >= raw.len() {
        return Err(short("transport"));
    }
    let network = string_token(raw, &mut pos);
    if pos >= raw.len() {
        return Err(short("priority"));
    }
    digit_token(raw, &mut pos, 10).map_err(|e| format!("failed to parse priority: {e} in {raw}"))?;
    if pos >= raw.len() {
        return Err(short("address"));
    }
    let address = string_token(raw, &mut pos);
    let address = address.split_once('%').map_or(address, |(before, _)| before);
    if pos >= raw.len() {
        return Err(short("port"));
    }
    let port = port_token(raw, &mut pos).map_err(|e| format!("failed to parse port: {e} in {raw}"))?;
    let key = string_token(raw, &mut pos);
    if key != "typ" {
        return Err(format!("unknown candidate typ ({key})"));
    }
    if pos >= raw.len() {
        return Err(short("candidate type"));
    }
    let typ = string_token(raw, &mut pos);
    relative_addresses(raw, &mut pos)?;
    let passive = passive_tcp(&raw[pos..])?;
    let host = match typ {
        "host" => true,
        "srflx" | "prflx" | "relay" => false,
        other => return Err(format!("unknown candidate typ ({other})")),
    };
    // `NewCandidateHost` leaves mDNS names unresolved and calls them UDP4.
    if host && (address.ends_with(".local") || address.ends_with(".invalid")) {
        return Ok(Candidate {
            tcp: false,
            passive,
            host,
            component: component as u16,
            port,
            ip: None,
        });
    }
    let ip = address
        .parse::<IpAddr>()
        .map_err(|_| format!("invalid IP address {}", quote(address.as_bytes())))?;
    let lower = network.to_ascii_lowercase();
    let tcp = if lower.starts_with("udp") {
        false
    } else if lower.starts_with("tcp") {
        true
    } else {
        return Err(format!(
            "unable to determine networkType from {network} {}",
            ip.to_canonical()
        ));
    };
    Ok(Candidate {
        tcp,
        passive,
        host,
        // pion stores `uint16(component)`, wrapping five-digit values.
        component: component as u16,
        port,
        ip: Some(ip),
    })
}

/// `readCandidateCharToken`.
mod tokens;
use tokens::*;

mod forward;
#[cfg(test)]
use forward::read_validated_frame;
use forward::serve;

#[cfg(test)]
#[path = "tunnel_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tunnel_log_tests.rs"]
mod log_tests;
