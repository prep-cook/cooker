//! Candidate selection, address policy and authenticated tunnel forwarding.

use std::sync::Mutex;
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::mpsc;

use super::*;
use crate::realtime::api::dialer::Conn;

fn golden() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/codex_live_tunnel_go.json")).unwrap()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The Go-built frame for `remote:local` signed with `remote-password`.
fn valid_frame() -> Vec<u8> {
    let frames = golden()["frames"].as_array().unwrap().clone();
    let valid = frames.iter().find(|f| f["name"] == "valid").unwrap();
    unhex(valid["frame"].as_str().unwrap())
}

fn quiet() -> OnForwarding {
    Arc::new(|| {})
}

struct Never;

impl Dial for Never {
    fn dial(&self, _: SocketAddr) -> BoxFuture<'_, Result<Conn, String>> {
        Box::pin(async { Err("never".to_owned()) })
    }
}

/// Go's `recordingProxyDialer`: reports each dial and hands back the far end of a pipe,
/// or fails when `fail` is set.
struct Recording {
    dials: mpsc::UnboundedSender<(SocketAddr, Option<DuplexStream>)>,
    fail: bool,
}

impl Dial for Recording {
    fn dial(&self, target: SocketAddr) -> BoxFuture<'_, Result<Conn, String>> {
        Box::pin(async move {
            if self.fail {
                let _ = self.dials.send((target, None));
                return Err("proxy blocked".to_owned());
            }
            let (near, far) = tokio::io::duplex(4096);
            let _ = self.dials.send((target, Some(far)));
            Ok(Box::new(near) as Conn)
        })
    }
}

fn recording(
    fail: bool,
) -> (
    Arc<Recording>,
    mpsc::UnboundedReceiver<(SocketAddr, Option<DuplexStream>)>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    (Arc::new(Recording { dials: tx, fail }), rx)
}

/// Counts forwarding-started calls.
fn counter() -> (OnForwarding, Arc<Mutex<u32>>) {
    let count = Arc::new(Mutex::new(0));
    let seen = count.clone();
    (Arc::new(move || *seen.lock().unwrap() += 1), count)
}

const TARGET: &str = "20.42.0.20:443";

/// A tunnel for the Go tests' fixed target and credentials; aborted on drop.
struct Open(SocketAddr, AbortHandle);

impl Drop for Open {
    fn drop(&mut self) {
        self.1.abort();
    }
}

fn open_tunnel(dialer: Arc<dyn Dial>, on_forwarding: OnForwarding) -> Open {
    let (address, task) = open(
        TARGET.parse().unwrap(),
        dialer,
        "remote:local",
        "remote-password",
        on_forwarding,
    )
    .unwrap();
    Open(address, task)
}

#[tokio::test]
async fn answers_rewrite_only_eligible_candidates() {
    for case in golden()["prepare"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let (answer, offer) = (case["answer"].as_str().unwrap(), case["offer"].as_str().unwrap());
        let result = prepare_answer(answer, offer, Arc::new(Never), quiet());
        if let Some(want) = case["error"].as_str() {
            let got = result.err().unwrap_or_else(|| panic!("{name}: expected {want}"));
            // ponytail: pion's SDP lexer words its syntax errors differently; the step matches.
            match want.split_once(" for TCP proxy: sdp: ") {
                Some((step, _)) => assert!(got.starts_with(&format!("{step} for TCP proxy: ")), "{name}: {got}"),
                None => assert_eq!(got, want, "{name}"),
            }
            continue;
        }
        let prepared = result.unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut masked = prepared.sdp.clone();
        for (i, tunnel) in prepared.tunnels.iter().enumerate() {
            let at = format!("{} {} ", tunnel.listener.ip(), tunnel.listener.port());
            masked = masked.replace(&at, &format!("LISTEN{i} "));
            assert!(tunnel.candidate.contains(&at), "{name}: {}", tunnel.candidate);
        }
        // ponytail: rtc-sdp drops whitespace at the end of an attribute value; pion keeps
        // it. The answer only feeds the relay's own peer, and credentials are trimmed.
        let lines = |sdp: &str| sdp.split("\r\n").map(str::trim_end).collect::<Vec<_>>().join("\r\n");
        assert_eq!(lines(&masked), lines(case["sdp"].as_str().unwrap()), "{name}");
        let targets: Vec<String> = prepared.tunnels.iter().map(|t| t.target.to_string()).collect();
        let listeners: Vec<String> = prepared.tunnels.iter().map(|t| t.listener.ip().to_string()).collect();
        assert_eq!(serde_json::json!(targets), case["targets"], "{name}");
        assert_eq!(serde_json::json!(listeners), case["listeners"], "{name}");
        let (ufrag, password) = credentials(&parse_sdp(answer).unwrap()).unwrap();
        let (local, _) = credentials(&parse_sdp(offer).unwrap()).unwrap();
        assert_eq!(
            format!("{ufrag}:{local}"),
            case["expected_user"].as_str().unwrap(),
            "{name}"
        );
        assert_eq!(password, case["password"].as_str().unwrap(), "{name}");
        // The candidate webrtc-rs is told to dial sits in the media it came from.
        for tunnel in &prepared.tunnels {
            let media = &parse_sdp(&prepared.sdp).unwrap().media_descriptions[usize::from(tunnel.mline)];
            assert_eq!(media.attribute("mid").flatten(), tunnel.mid.as_deref(), "{name}");
        }
    }
}

/// Go's `fragmentedReader`: at most `max` bytes per read.
struct Fragmented {
    data: Vec<u8>,
    max: usize,
}

impl AsyncRead for Fragmented {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let n = self.max.min(buf.remaining()).min(self.data.len());
        let chunk: Vec<u8> = self.data.drain(..n).collect();
        buf.put_slice(&chunk);
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn binding_frames_are_validated_like_go() {
    for case in golden()["frames"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let frame = unhex(case["frame"].as_str().unwrap());
        let mut reader = Fragmented {
            data: frame.clone(),
            max: 7,
        };
        let (user, password) = (case["user"].as_str().unwrap(), case["password"].as_str().unwrap());
        let got = read_validated_frame(&mut reader, user, password).await;
        match case["error"].as_str() {
            None => assert_eq!(
                hex(&got.unwrap_or_else(|e| panic!("{name}: {e}"))),
                case["returned"].as_str().unwrap(),
                "{name}"
            ),
            Some(want) => {
                let got = got.expect_err(name);
                // The failing step matches; the detail after it is pion's or rtc's wording.
                let step = |e: &str| e.split(':').next().unwrap().split(" type ").next().unwrap().to_owned();
                assert_eq!(step(&got), step(want), "{name}: {got} vs {want}");
            }
        }
    }
}

#[test]
fn proxy_targets_match_go() {
    assert!(!is_public_target("::ffff:255.255.255.255".parse().unwrap()));
    for case in golden()["targets"].as_array().unwrap() {
        let ip: IpAddr = case["addr"].as_str().unwrap().parse().unwrap();
        assert_eq!(Value::Bool(is_public_target(ip)), case["public"], "{ip}");
        assert_eq!(
            Value::Bool(is_public_target(ip.to_canonical())),
            case["public_unmapped"],
            "{ip}"
        );
    }
}

#[path = "proxy_tests.rs"]
mod proxy_tests;

#[tokio::test]
async fn tunnel_authenticates_before_the_fixed_target_dial() {
    let (dialer, mut dials) = recording(false);
    let (on_forwarding, started) = counter();
    let tunnel = open_tunnel(dialer, on_forwarding);
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    let frame = valid_frame();
    client.write_all(&frame).await.unwrap();
    let (target, far) = tokio::time::timeout(Duration::from_secs(1), dials.recv())
        .await
        .expect("dial after STUN authentication")
        .unwrap();
    assert_eq!(target.to_string(), TARGET);
    let mut far = far.unwrap();
    let mut forwarded = vec![0u8; frame.len()];
    far.read_exact(&mut forwarded).await.unwrap();
    assert_eq!(forwarded, frame);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        *started.lock().unwrap(),
        1,
        "forwarding started once the frame went through"
    );
    far.write_all(b"reply").await.unwrap();
    let mut reply = [0u8; 5];
    client.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"reply");
    client.write_all(b"more").await.unwrap();
    let mut more = [0u8; 4];
    far.read_exact(&mut more).await.unwrap();
    assert_eq!(&more, b"more");
    // The listener closed when the first connection claimed the tunnel.
    assert!(TcpStream::connect(tunnel.0).await.is_err());
    // Closing the tunnel closes the spliced client.
    drop(tunnel);
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "client closed with the tunnel");
}

/// Go `blockingContextDialer`: the dial never finishes; `canceled` fires when it is dropped.
struct Blocking {
    started: mpsc::UnboundedSender<()>,
    canceled: mpsc::UnboundedSender<()>,
}

struct OnDrop(mpsc::UnboundedSender<()>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

impl Dial for Blocking {
    fn dial(&self, _: SocketAddr) -> BoxFuture<'_, Result<Conn, String>> {
        let _ = self.started.send(());
        let guard = OnDrop(self.canceled.clone());
        Box::pin(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
            Err(String::new())
        })
    }
}

#[tokio::test]
async fn closing_the_tunnel_cancels_the_proxy_dial() {
    let (started_tx, mut started) = mpsc::unbounded_channel();
    let (canceled_tx, mut canceled) = mpsc::unbounded_channel();
    let (on_forwarding, forwarded) = counter();
    let tunnel = open_tunnel(
        Arc::new(Blocking {
            started: started_tx,
            canceled: canceled_tx,
        }),
        on_forwarding,
    );
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    client.write_all(&valid_frame()).await.unwrap();
    let started = tokio::time::timeout(Duration::from_secs(1), started.recv()).await;
    assert_eq!(started, Ok(Some(())), "dial started");
    drop(tunnel);
    let canceled = tokio::time::timeout(Duration::from_secs(1), canceled.recv()).await;
    assert_eq!(canceled, Ok(Some(())), "close cancelled the dial");
    assert_eq!(*forwarded.lock().unwrap(), 0);
}

#[tokio::test]
async fn proxy_failure_does_not_fall_back() {
    let (dialer, mut dials) = recording(true);
    let (on_forwarding, forwarded) = counter();
    let tunnel = open_tunnel(dialer, on_forwarding);
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    client.write_all(&valid_frame()).await.unwrap();
    let (target, conn) = tokio::time::timeout(Duration::from_secs(1), dials.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!((target.to_string().as_str(), conn.is_none()), (TARGET, true));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        TcpStream::connect(tunnel.0).await.is_err(),
        "candidate listener closed after the proxy failure"
    );
    let mut rest = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut rest)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "client closed");
    assert_eq!(*forwarded.lock().unwrap(), 0);
}

/// Go `closedUpstreamDialer`: the proxied connection is already closed.
struct Closed;

impl Dial for Closed {
    fn dial(&self, _: SocketAddr) -> BoxFuture<'_, Result<Conn, String>> {
        Box::pin(async {
            let (near, far) = tokio::io::duplex(64);
            drop(far);
            Ok(Box::new(near) as Conn)
        })
    }
}

#[tokio::test]
async fn write_failure_does_not_log_forwarding_start() {
    let (on_forwarding, forwarded) = counter();
    let tunnel = open_tunnel(Arc::new(Closed), on_forwarding);
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    client.write_all(&valid_frame()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(*forwarded.lock().unwrap(), 0);
}

#[tokio::test]
async fn unauthenticated_connections_never_dial() {
    let frames = golden()["frames"].as_array().unwrap().clone();
    let (dialer, mut dials) = recording(false);
    let (on_forwarding, forwarded) = counter();
    let tunnel = open_tunnel(dialer, on_forwarding);
    // Frames that are invalid in themselves (the wrong_* cases differ only in what the
    // validator expects).
    for name in [
        "bad_fingerprint",
        "missing_fingerprint",
        "username_after_integrity",
        "trailing",
    ] {
        let frame = frames.iter().find(|f| f["name"] == name).unwrap();
        let mut client = TcpStream::connect(tunnel.0).await.unwrap();
        client
            .write_all(&unhex(frame["frame"].as_str().unwrap()))
            .await
            .unwrap();
        let mut rest = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut rest)).await;
        assert!(
            matches!(read, Ok(Ok(0)) | Ok(Err(_))),
            "{name}: rejected connections are closed"
        );
    }
    // A frame for another session (Go: `attacker:local`).
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    let mut frame = valid_frame();
    let at = frame.windows(12).position(|w| w == b"remote:local").unwrap();
    frame[at..at + 6].copy_from_slice(b"attack");
    client.write_all(&frame).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), dials.recv())
            .await
            .is_err(),
        "no dial for an unauthenticated connection"
    );
    assert_eq!(*forwarded.lock().unwrap(), 0);
}

#[tokio::test]
async fn at_most_four_connections_wait_for_authentication() {
    let (dialer, mut dials) = recording(false);
    let tunnel = open_tunnel(dialer, quiet());
    let mut idle = Vec::new();
    for _ in 0..4 {
        idle.push(TcpStream::connect(tunnel.0).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut excess = TcpStream::connect(tunnel.0).await.unwrap();
    let mut buf = [0u8; 1];
    let read = tokio::time::timeout(Duration::from_secs(1), excess.read(&mut buf)).await;
    assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "the fifth is closed at once");
    // A waiting connection that gives up frees its slot for the real one.
    drop(idle.pop());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut client = TcpStream::connect(tunnel.0).await.unwrap();
    client.write_all(&valid_frame()).await.unwrap();
    let (target, _) = tokio::time::timeout(Duration::from_secs(1), dials.recv())
        .await
        .expect("the freed slot accepted the session's connection")
        .unwrap();
    assert_eq!(target.to_string(), TARGET);
}

#[tokio::test]
async fn tunnel_targets_and_credentials_are_checked() {
    for (target, user, password, want) in [
        (
            "10.0.0.1:443",
            "remote:local",
            "pw",
            "Codex live TCP proxy target is not allowed",
        ),
        (
            "20.42.0.20:8443",
            "remote:local",
            "pw",
            "Codex live TCP proxy target is not allowed",
        ),
        (
            "20.42.0.20:443",
            " ",
            "pw",
            "Codex live TCP proxy tunnel configuration is incomplete",
        ),
        (
            "20.42.0.20:443",
            "remote:local",
            "",
            "Codex live TCP proxy tunnel configuration is incomplete",
        ),
    ] {
        let opened = open(target.parse().unwrap(), Arc::new(Never), user, password, quiet());
        assert_eq!(opened.err().as_deref(), Some(want), "{target} {user:?} {password:?}");
    }
}
