//! Downloads whose URL an upstream names.

use super::*;
use crate::proxy::public::{PrivateName, PublicOnly, is_private};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const REFUSAL: &str = "the file is on a private network";
/// Stands for a public address; 127.0.0.1 stays private.
const PUBLIC: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
/// A base URL whose name has a public address.
const PUBLIC_BASE: &str = "http://api.test/v1";

/// The first and last address of every private range, and their public neighbours. Each IPv4
/// address reads the same inside IPv6.
#[test]
fn private_ranges_end_where_they_should() {
    let v4 = [
        ("0.0.0.0", "0.255.255.255"),
        ("10.0.0.0", "10.255.255.255"),
        ("100.64.0.0", "100.127.255.255"),
        ("127.0.0.0", "127.255.255.255"),
        ("169.254.0.0", "169.254.255.255"),
        ("172.16.0.0", "172.31.255.255"),
        ("192.168.0.0", "192.168.255.255"),
        ("224.0.0.0", "239.255.255.255"),
        ("240.0.0.0", "255.255.255.255"),
    ];
    let mut cases = Vec::new();
    for (first, last) in v4 {
        let [first, last] = [first, last].map(|ip| u32::from(ip.parse::<Ipv4Addr>().unwrap()));
        cases.extend([(first, true), (last, true)]);
        // Multicast and the reserved range meet.
        if first != 0 && first != 0xf000_0000 {
            cases.push((first - 1, false));
        }
        if last < 0xe000_0000 {
            cases.push((last + 1, false));
        }
    }
    // Fake IP addresses of transparent proxies, and their neighbours.
    for ip in ["198.17.255.255", "198.18.0.0", "198.19.255.255", "198.20.0.0"] {
        cases.push((u32::from(ip.parse::<Ipv4Addr>().unwrap()), false));
    }
    for (bits, private) in cases {
        let ip = Ipv4Addr::from(bits);
        let [high, low] = [(bits >> 16) as u16, bits as u16];
        for ip in [
            IpAddr::V4(ip),
            ip.to_ipv6_mapped().into(),
            Ipv6Addr::new(0x64, 0xff9b, 0, 0, 0, 0, high, low).into(),
            Ipv6Addr::new(0x2002, high, low, 0, 0, 0, 0, 1).into(),
        ] {
            assert_eq!(is_private(ip), private, "{ip}");
        }
    }
    let v6 = [
        ("::", "::1"),
        ("fc00::", "fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("fe80::", "febf:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
        ("ff00::", "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff"),
    ];
    for (first, last) in v6 {
        let [first, last] = [first, last].map(|ip| u128::from(ip.parse::<Ipv6Addr>().unwrap()));
        for bits in [first, last] {
            assert!(is_private(Ipv6Addr::from(bits).into()), "{bits:x}");
        }
        for bits in [first.checked_sub(1), last.checked_add(1)].into_iter().flatten() {
            assert!(!is_private(Ipv6Addr::from(bits).into()), "{bits:x}");
        }
    }
    // Beside the prefixes that carry an IPv4 address.
    for ip in ["::fffe:7f00:1", "64:ff9b::1:7f00:1", "2001:7f00:1::1", "2003:7f00:1::1"] {
        assert!(!is_private(ip.parse().unwrap()), "{ip}");
    }
}

/// A server on `ip` that answers every request with `reply`, and the request lines it read (an
/// empty one for a connection without a request).
async fn server(ip: Ipv4Addr, reply: String) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let lines = seen.clone();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let mut socket = tokio::io::BufReader::new(socket);
            let (mut first, mut line) = (String::new(), String::new());
            let _ = socket.read_line(&mut first).await;
            lines.lock().unwrap().push(first.trim_end().to_owned());
            while socket.read_line(&mut line).await.unwrap_or(0) > 0 && line != "\r\n" {
                line.clear();
            }
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    });
    (address, seen)
}

fn file() -> String {
    "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfile".into()
}

fn redirect(location: &str) -> String {
    format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Clients for which each name has the given addresses. A URL without a port goes to the port
/// of the address.
fn clients(names: &[(&str, SocketAddr)]) -> GoClients {
    let mut resolve = vec![("api.test".to_owned(), SocketAddr::from((PUBLIC, 9)))];
    resolve.extend(names.iter().map(|(name, address)| ((*name).to_owned(), *address)));
    GoClients::new(Hooks { trust: None, resolve }).taking_for_public(PUBLIC.into())
}

/// The file at `url`, or the error's status, scope and text.
async fn download(
    clients: &GoClients,
    proxy: &Proxy,
    base: &str,
    url: &str,
) -> Result<String, (u16, FailureScope, String)> {
    let failed = |e: ExecError| (e.status, e.scope, String::from_utf8_lossy(&e.body).into_owned());
    let answer = clients.download(proxy, base, url, REFUSAL).await.map_err(failed)?;
    assert_eq!(answer.status, 200, "{url}");
    let body = read_all(answer.body, 16, false).await.unwrap();
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn refused() -> Result<String, (u16, FailureScope, String)> {
    Err((502, FailureScope::Request, REFUSAL.to_owned()))
}

/// A public upstream names a private host, directly or behind a redirect of a public host:
/// refused, and the private server sees no connection.
#[tokio::test]
async fn a_public_upstream_cannot_name_a_private_host() {
    let (private, seen) = server(Ipv4Addr::LOCALHOST, file()).await;
    let port = private.port();
    for url in [
        format!("http://{private}/file"),
        format!("http://[::ffff:127.0.0.1]:{port}/file"),
        format!("http://2130706433:{port}/file"),
        format!("http://localhost:{port}/file"),
        format!("http://LOCALHOST.:{port}/file"),
        format!("http://a.localhost:{port}/file"),
        "http://private.test/file".to_owned(),
    ] {
        let (public, asked) = server(PUBLIC, redirect(&url)).await;
        let clients = clients(&[("private.test", private), ("public.test", public)]);
        for url in [url.as_str(), "http://public.test/file"] {
            assert_eq!(
                download(&clients, &Proxy::Direct, PUBLIC_BASE, url).await,
                refused(),
                "{url}"
            );
        }
        assert_eq!(asked.lock().unwrap().len(), 1, "{url}: only the redirect was asked for");
    }
    assert!(seen.lock().unwrap().is_empty());
}

/// The client would dial the host of any scheme as plain HTTP, also past a proxy.
#[tokio::test]
async fn a_redirect_to_another_scheme_is_not_followed() {
    let (private, seen) = server(Ipv4Addr::LOCALHOST, file()).await;
    let location = redirect(&format!("ftp://{private}/file"));
    let (public, _) = server(PUBLIC, location.clone()).await;
    let (proxy, _) = server(PUBLIC, location).await;
    let clients = clients(&[("public.test", public)]);
    for proxy in [Proxy::Direct, Proxy::Url(format!("http://{proxy}"))] {
        let error = download(&clients, &proxy, PUBLIC_BASE, "http://public.test/file").await;
        let want = (502, FailureScope::Request, "upstream request failed".to_owned());
        assert_eq!(error, Err(want), "{proxy:?}");
    }
    assert!(seen.lock().unwrap().is_empty());
}

/// A name with private and public addresses reaches a public one, whichever comes first.
#[tokio::test]
async fn a_name_with_both_kinds_dials_the_public_address() {
    let (private, seen) = server(Ipv4Addr::LOCALHOST, file()).await;
    let (public, asked) = server(PUBLIC, file()).await;
    for order in [[private, public], [public, private]] {
        let clients = clients(&order.map(|address| ("both.test", address)));
        let got = download(&clients, &Proxy::Direct, PUBLIC_BASE, "http://both.test/file").await;
        assert_eq!(got, Ok("file".to_owned()));
    }
    assert_eq!(asked.lock().unwrap().len(), 2);
    assert!(seen.lock().unwrap().is_empty());
}

/// An upstream on a private network names what it likes, through the client every other request
/// uses. One public address makes an upstream public.
#[tokio::test]
async fn a_private_upstream_is_not_checked() {
    let (private, seen) = server(Ipv4Addr::LOCALHOST, file()).await;
    let url = format!("http://{private}/file");
    let (redirecting, _) = server(Ipv4Addr::LOCALHOST, redirect(&url)).await;
    let clients = clients(&[
        ("private.test", private),
        ("both.test", private),
        ("both.test", SocketAddr::from((PUBLIC, 9))),
    ]);
    let redirecting = format!("http://{redirecting}/file");
    for base in ["http://10.0.0.1/v1", "http://[fd00::1]/v1", "https://private.test/v1"] {
        for url in [url.as_str(), "http://private.test/file", redirecting.as_str()] {
            let got = download(&clients, &Proxy::Direct, base, url).await;
            assert_eq!(got, Ok("file".to_owned()), "{base} {url}");
        }
    }
    assert_eq!(seen.lock().unwrap().len(), 9);
    assert!(clients.public_cache.lock().unwrap().is_empty(), "no second client");
    let got = download(&clients, &Proxy::Direct, "http://both.test/v1", &url).await;
    assert_eq!(got, refused());
}

/// A proxy resolves names itself, so only a host written as an address, or `localhost`, is
/// refused before the proxy is asked. The proxy may be on a private network.
#[tokio::test]
async fn through_a_proxy_only_the_written_host_is_checked() {
    let (address, seen) = server(Ipv4Addr::LOCALHOST, file()).await;
    let proxy = Proxy::Url(format!("http://{address}"));
    let clients = clients(&[("private.test", SocketAddr::from((Ipv4Addr::LOCALHOST, 9)))]);
    for url in ["http://10.0.0.1/file", "http://[::1]/file", "http://localhost/file"] {
        assert_eq!(download(&clients, &proxy, PUBLIC_BASE, url).await, refused(), "{url}");
    }
    assert!(seen.lock().unwrap().is_empty());
    let got = download(&clients, &proxy, PUBLIC_BASE, "http://private.test/file").await;
    assert_eq!(got, Ok("file".to_owned()));
    assert_eq!(*seen.lock().unwrap(), ["GET http://private.test/file HTTP/1.1"]);
}

/// An environment proxy on a private network stays reachable by its name, which a download may
/// not name in turn.
#[tokio::test]
async fn an_environment_proxy_is_reached_but_not_named() {
    let env = EnvProxy::from_lookup(|name| match name {
        "HTTP_PROXY" => Some("http://Proxy.test:3128".into()),
        "HTTPS_PROXY" => Some("socks5://socks.test:1080".into()),
        _ => None,
    });
    assert_eq!(env.hosts(), ["proxy.test", "socks.test"]);
    let private = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let pins = ["proxy.test", "socks.test", "private.test"].map(|name| (name.to_owned(), private));
    let only = PublicOnly::new(pins.to_vec(), Vec::new(), &env.hosts());
    for name in ["proxy.test", "socks.test"] {
        assert_eq!(only.dialled(name).await.unwrap(), [private], "{name}");
        for url in [format!("https://{name}/file"), format!("http://{name}./file")] {
            assert!(only.refuses(&url.parse().unwrap()), "{url}");
        }
    }
    assert!(only.dialled("private.test").await.unwrap_err().is::<PrivateName>());
    assert!(!only.refuses(&"http://private.test/file".parse().unwrap()));
}
