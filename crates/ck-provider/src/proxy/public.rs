//! The download of a file whose URL an upstream names. A public upstream must not point it at
//! a private network, which cooker may reach and the upstream may not.

use super::*;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Whether `ip` is on no public network.
///
/// 198.18.0.0/15 counts as public: transparent proxies answer every public name with an address
/// from it (fake IP), so refusing it would fail every download behind one.
pub(super) fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_private_v4(ip),
        IpAddr::V6(ip) => embedded_v4(ip).map_or_else(
            || {
                ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unique_local()
                    || ip.is_unicast_link_local()
                    || ip.is_multicast()
            },
            is_private_v4,
        ),
    }
}

fn is_private_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 0
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        // 100.64.0.0/10, shared by carriers and overlay networks.
        || (a == 100 && (b & 0xc0) == 64)
        // Multicast, reserved and broadcast.
        || a >= 224
}

/// The IPv4 address a packet to `ip` ends at: IPv4-mapped, NAT64 and 6to4.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let (high, low) = match ip.segments() {
        [0, 0, 0, 0, 0, 0xffff, high, low] => (high, low),
        [0x64, 0xff9b, 0, 0, 0, 0, high, low] => (high, low),
        [0x2002, high, low, ..] => (high, low),
        _ => return None,
    };
    Some(Ipv4Addr::from((u32::from(high) << 16) | u32::from(low)))
}

/// A name whose addresses are all private.
#[derive(Debug)]
pub(super) struct PrivateName;

impl std::fmt::Display for PrivateName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the name has private addresses only")
    }
}

impl std::error::Error for PrivateName {}

/// The hosts a checked download may reach. It is also the resolver of the client that sends it,
/// so the addresses it lets through are the ones dialled.
#[derive(Clone)]
pub(super) struct PublicOnly {
    /// [`Hooks::resolve`]; a name can have several addresses here.
    pins: Vec<(String, SocketAddr)>,
    /// [`GoClients::taking_for_public`].
    public: Vec<IpAddr>,
    /// Hosts of the environment proxies. The client looks them up here too, and a proxy may be
    /// on a private network.
    proxies: Vec<String>,
}

impl PublicOnly {
    pub(super) fn new(pins: Vec<(String, SocketAddr)>, public: Vec<IpAddr>, proxies: &[String]) -> Self {
        let proxies = proxies.iter().map(|p| p.trim_end_matches('.').to_owned()).collect();
        Self { pins, public, proxies }
    }

    fn is_private(&self, ip: IpAddr) -> bool {
        !self.public.contains(&ip) && is_private(ip)
    }

    fn is_proxy(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.');
        self.proxies.iter().any(|proxy| proxy.eq_ignore_ascii_case(host))
    }

    /// Whether the host of an http(s) `url` is refused as written: a private address, or
    /// `localhost` and the names below it. So is an environment proxy's own name, which
    /// [`Self::dialled`] lets through whatever its addresses are.
    pub(super) fn refuses(&self, url: &url::Url) -> bool {
        match url.host() {
            Some(url::Host::Ipv4(ip)) => self.is_private(ip.into()),
            Some(url::Host::Ipv6(ip)) => self.is_private(ip.into()),
            Some(url::Host::Domain(name)) => {
                let bare = name.trim_end_matches('.');
                bare == "localhost" || bare.ends_with(".localhost") || self.is_proxy(name)
            }
            None => false,
        }
    }

    async fn lookup(&self, host: &str) -> std::io::Result<Vec<SocketAddr>> {
        let pinned: Vec<_> = self.pins.iter().filter(|(name, _)| name == host).collect();
        if !pinned.is_empty() {
            return Ok(pinned.into_iter().map(|(_, address)| *address).collect());
        }
        Ok(tokio::net::lookup_host((host, 0)).await?.collect())
    }

    /// The addresses of `host` a connection may use; [`PrivateName`] when it has private ones only.
    pub(super) async fn dialled(
        &self,
        host: &str,
    ) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
        let mut addresses = self.lookup(host).await?;
        if self.is_proxy(host) || addresses.is_empty() {
            return Ok(addresses);
        }
        addresses.retain(|address| !self.is_private(address.ip()));
        if addresses.is_empty() {
            return Err(PrivateName.into());
        }
        Ok(addresses)
    }

    /// Whether the upstream at `base` is itself private: a private address, or a name with
    /// private addresses only.
    async fn is_private_upstream(&self, base: &str) -> bool {
        let Ok(base) = url::Url::parse(base) else {
            return false;
        };
        match base.host() {
            Some(url::Host::Ipv4(ip)) => self.is_private(ip.into()),
            Some(url::Host::Ipv6(ip)) => self.is_private(ip.into()),
            Some(url::Host::Domain(name)) => self
                .lookup(name)
                .await
                .is_ok_and(|found| !found.is_empty() && found.iter().all(|address| self.is_private(address.ip()))),
            None => false,
        }
    }
}

impl wreq::dns::Resolve for PublicOnly {
    fn resolve(&self, name: wreq::dns::Name) -> wreq::dns::Resolving {
        let only = self.clone();
        Box::pin(async move {
            let addresses = only.dialled(name.as_str()).await;
            addresses.map(|addresses| Box::new(addresses.into_iter()) as wreq::dns::Addrs)
        })
    }
}

impl GoClients {
    /// GETs `url`, which the upstream at `base` named, as [`request`] does. Unless that upstream
    /// is private itself, the URL and every redirect must reach a public address, or the request
    /// fails with `refusal`. A proxy resolves names itself, so through one only the host as
    /// written is checked.
    pub(crate) async fn download(
        &self,
        proxy: &Proxy,
        base: &str,
        url: &str,
        refusal: &'static str,
    ) -> Result<Upstream, ExecError> {
        let only = self.public_only(proxy);
        if only.is_private_upstream(base).await {
            let client = self.get(proxy);
            return request(&client, wreq::Method::GET, url, GoHeaders::new(), None, None).await;
        }
        let refused = || ExecError::local(502, FailureScope::Request, refusal);
        let client = self.get_public(proxy);
        let route = |hop: &url::Url| match hop.scheme() {
            "http" | "https" if only.refuses(hop) => Err(refused()),
            "http" | "https" => Ok(Route {
                client: client.clone(),
                order: None,
            }),
            // The client would speak plain HTTP to such a host, and past the proxy.
            _ => Err(ExecError::local(502, FailureScope::Request, "upstream request failed")),
        };
        match send_request_raw(&route, wreq::Method::GET, url, GoHeaders::new(), None, None).await {
            Err(SendError::Transport { error, .. }) if is_private_name(&error) => Err(refused()),
            raw => super::send::upstream(raw),
        }
    }
}

/// Whether the request failed because of [`PrivateName`].
fn is_private_name(error: &wreq::Error) -> bool {
    let error: &(dyn std::error::Error + 'static) = error;
    std::iter::successors(Some(error), |e| e.source()).any(|e| e.is::<PrivateName>())
}
