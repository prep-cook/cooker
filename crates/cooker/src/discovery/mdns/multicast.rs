use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;

use super::super::iface::{Iface, on_link};

const GROUP_V4: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const GROUP_V6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
pub(super) const PORT: u16 = 5353;

/// Go's `syscall.Errno` text: glibc's message with a lowercase first letter.
fn os_error(op: &str, e: &io::Error) -> String {
    let text = e.to_string();
    let text = text.split(" (os error").next().unwrap_or(&text);
    let mut chars = text.chars();
    let lower = chars
        .next()
        .map(|c| c.to_lowercase().chain(chars).collect::<String>())
        .unwrap_or_default();
    format!("{op}: {lower}")
}

fn names(ifaces: &[Iface]) -> String {
    // ponytail: Go prints whole net.Interface structs here; names identify them.
    let list: Vec<&str> = ifaces.iter().map(|i| i.name.as_str()).collect();
    format!("[{}]", list.join(" "))
}

/// Go `joinUdp4Multicast`: one wildcard socket on 5353 joined on each interface;
/// an error only when no join succeeds.
pub(super) fn join_v4(ifaces: &[Iface]) -> Result<UdpSocket, String> {
    let ctx = "listen udp4 224.0.0.0:5353";
    let fail = |op: &'static str| move |e: io::Error| format!("{ctx}: {}", os_error(op, &e));
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).map_err(fail("socket"))?;
    socket.set_reuse_address(true).map_err(fail("setsockopt"))?;
    socket
        .bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PORT)).into())
        .map_err(fail("bind"))?;
    let joined = ifaces
        .iter()
        .filter(|i| {
            i.ipv4()
                .is_some_and(|a| socket.join_multicast_v4(&GROUP_V4, &a).is_ok())
        })
        .count();
    if joined == 0 {
        return Err(format!(
            "udp4: failed to join any of these interfaces: {}",
            names(ifaces)
        ));
    }
    let _ = socket.set_multicast_ttl_v4(255);
    // Unicast answers leave with the same TTL (RFC 6762 section 11).
    let _ = socket.set_ttl_v4(255);
    socket.set_nonblocking(true).map_err(fail("setsockopt"))?;
    UdpSocket::from_std(socket.into()).map_err(|e| format!("{ctx}: {e}"))
}

/// Go `joinUdp6Multicast`.
pub(super) fn join_v6(ifaces: &[Iface]) -> Result<UdpSocket, String> {
    let ctx = "listen udp6 [ff02::]:5353";
    let fail = |op: &'static str| move |e: io::Error| format!("{ctx}: {}", os_error(op, &e));
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).map_err(fail("socket"))?;
    socket.set_only_v6(true).map_err(fail("setsockopt"))?;
    socket.set_reuse_address(true).map_err(fail("setsockopt"))?;
    socket
        .bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, PORT)).into())
        .map_err(fail("bind"))?;
    let joined = ifaces
        .iter()
        .filter(|i| socket.join_multicast_v6(&GROUP_V6, i.index).is_ok())
        .count();
    if joined == 0 {
        return Err(format!(
            "udp6: failed to join any of these interfaces: {}",
            names(ifaces)
        ));
    }
    let _ = socket.set_multicast_hops_v6(255);
    let _ = socket.set_unicast_hops_v6(255);
    socket.set_nonblocking(true).map_err(fail("setsockopt"))?;
    UdpSocket::from_std(socket.into()).map_err(|e| format!("{ctx}: {e}"))
}

/// Multicasts `packet` out of every interface, ignoring send errors as Go does.
// ponytail: answers go out on every selected interface, not only the one the query
// arrived on (Go uses IP_PKTINFO); the records are the same either way.
pub(super) async fn multicast(v4: Option<&UdpSocket>, v6: Option<&UdpSocket>, ifaces: &[Iface], packet: &[u8]) {
    for iface in ifaces {
        if let (Some(sock), Some(addr)) = (v4, iface.ipv4())
            && socket2::SockRef::from(sock).set_multicast_if_v4(&addr).is_ok()
        {
            let _ = sock.send_to(packet, (GROUP_V4, PORT)).await;
        }
        if let Some(sock) = v6
            && socket2::SockRef::from(sock).set_multicast_if_v6(iface.index).is_ok()
        {
            let _ = sock.send_to(packet, (GROUP_V6, PORT)).await;
        }
    }
}

/// The next datagram from the local link of one of `ifaces`; others are dropped unread.
/// The sockets are bound to the wildcard address, so every interface reaches them.
pub(super) async fn recv(
    sock: Option<&UdpSocket>,
    buf: &mut [u8],
    ifaces: &[Iface],
) -> io::Result<(usize, SocketAddr)> {
    let Some(sock) = sock else {
        return std::future::pending().await;
    };
    loop {
        let (n, from) = sock.recv_from(buf).await?;
        if on_link(ifaces, from) {
            return Ok((n, from));
        }
    }
}
