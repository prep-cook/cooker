//! The capture server and request comparison.

use super::*;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Captured {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Captured {
    pub(crate) fn from_fixture(value: &Value) -> Self {
        let body = match value["body_b64"].as_str() {
            Some(b64) if !b64.is_empty() => STANDARD.decode(b64).unwrap(),
            _ => value["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
        };
        Self {
            method: value["method"].as_str().unwrap().to_owned(),
            target: value["target"].as_str().unwrap().to_owned(),
            headers: value["headers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|h| {
                    let (name, value) = (h[0].as_str().unwrap(), h[1].as_str().unwrap());
                    (name.to_owned(), current_version(name, value))
                })
                .collect(),
            body,
        }
    }

    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// One scripted upstream answer: status, ordered headers, body.
/// Status, headers, body and `missing`: bytes the Content-Length promises beyond the body,
/// after which the connection closes (a read error).
type Scripted = (u16, Vec<(String, String)>, Vec<u8>, usize);

/// Raw HTTP/1.1 capture server answering with scripted responses in order.
pub(crate) struct Mock {
    pub url: String,
    captured: Arc<Mutex<Vec<Captured>>>,
}

impl Mock {
    pub(crate) async fn start(responses: &Value) -> Self {
        Self::start_replacing(responses, None).await
    }

    /// Like [`Mock::start`], with every occurrence of `go_origin` in the scripted bodies
    /// replaced by this mock's URL (Go fixtures that answer with their own server URL).
    pub(crate) async fn start_replacing(responses: &Value, go_origin: Option<&str>) -> Self {
        let mut scripted: Vec<Scripted> = responses
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|r| {
                        let body = match r["body_b64"].as_str() {
                            Some(b64) if !b64.is_empty() => STANDARD.decode(b64).unwrap(),
                            _ => r["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
                        };
                        let headers = r["headers"]
                            .as_array()
                            .map(|hs| {
                                hs.iter()
                                    .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let missing = r["missing"].as_u64().unwrap_or(0) as usize;
                        (r["status"].as_u64().unwrap() as u16, headers, body, missing)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        if let Some(origin) = go_origin {
            for (_, _, body, _) in &mut scripted {
                if let Ok(text) = std::str::from_utf8(body) {
                    *body = text.replace(origin, &url).into_bytes();
                }
            }
        }
        let captured: Arc<Mutex<Vec<Captured>>> = Arc::default();
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(scripted)));
        let sink = captured.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let sink = sink.clone();
                let queue = queue.clone();
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut reader = BufReader::new(read);
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        let mut parts = line.trim_end().splitn(3, ' ');
                        let method = parts.next().unwrap_or_default().to_owned();
                        let target = parts.next().unwrap_or_default().to_owned();
                        let mut headers = Vec::new();
                        let (mut length, mut chunked) = (0usize, false);
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).await.unwrap_or(0) == 0 {
                                return;
                            }
                            let h = h.trim_end_matches(['\r', '\n']);
                            if h.is_empty() {
                                break;
                            }
                            let (name, value) = h.split_once(':').unwrap_or((h, ""));
                            let value = value.trim().to_owned();
                            if name.eq_ignore_ascii_case("content-length") {
                                length = value.parse().unwrap_or(0);
                            }
                            if name.eq_ignore_ascii_case("transfer-encoding") {
                                chunked = value.eq_ignore_ascii_case("chunked");
                            }
                            headers.push((name.to_owned(), value));
                        }
                        let mut body = Vec::new();
                        if chunked {
                            loop {
                                let mut size = String::new();
                                reader.read_line(&mut size).await.unwrap();
                                let n = usize::from_str_radix(size.trim().split(';').next().unwrap(), 16).unwrap();
                                let mut chunk = vec![0; n + 2];
                                reader.read_exact(&mut chunk).await.unwrap();
                                if n == 0 {
                                    break;
                                }
                                body.extend_from_slice(&chunk[..n]);
                            }
                        } else {
                            body.resize(length, 0);
                            reader.read_exact(&mut body).await.unwrap();
                        }
                        sink.lock().unwrap().push(Captured {
                            method,
                            target,
                            headers,
                            body,
                        });
                        let (status, headers, body, missing) = queue.lock().unwrap().pop_front().unwrap_or((
                            500,
                            Vec::new(),
                            b"no scripted response".to_vec(),
                            0,
                        ));
                        let mut out = format!("HTTP/1.1 {status} {}\r\n", reason(status)).into_bytes();
                        for (n, v) in &headers {
                            out.extend_from_slice(format!("{n}: {v}\r\n").as_bytes());
                        }
                        out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len() + missing).as_bytes());
                        out.extend_from_slice(&body);
                        if write.write_all(&out).await.is_err() || missing > 0 {
                            return;
                        }
                    }
                });
            }
        });
        Self { url, captured }
    }

    pub(crate) fn captured(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }
}

/// The `buildinfo.Version` the Go generator pinned when recording (go/zz_rsfix_*_test.go).
const RECORDED_VERSION: &str = "0.1.0";

/// Go sends its build version in `User-Agent: CLIProxyAPI/<version>` and `X-Msh-Version`;
/// the recordings carry [`RECORDED_VERSION`], so the version of this build replaces it and
/// a release bump needs no re-recording.
pub(super) fn current_version(name: &str, value: &str) -> String {
    let build = crate::kimi_http::BUILD_VERSION;
    if name.eq_ignore_ascii_case("x-msh-version") && value == RECORDED_VERSION {
        return build.to_owned();
    }
    match value.strip_prefix("CLIProxyAPI/") {
        Some(RECORDED_VERSION) if name.eq_ignore_ascii_case("user-agent") => format!("CLIProxyAPI/{build}"),
        _ => value.to_owned(),
    }
}

fn reason(status: u16) -> &'static str {
    http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Unknown")
}

/// Asserts the same method, target, ordered header names and values, and body bytes.
/// `masked` headers must be present in both at the same position; their values differ by
/// environment (Host port, hostname, random device IDs).
pub(crate) fn assert_same_request(name: &str, go: &Captured, rust: &Captured, masked: &[&str]) {
    assert_eq!(rust.method, go.method, "{name}: method");
    assert_eq!(rust.target, go.target, "{name}: request target");
    let names = |c: &Captured| c.headers.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>();
    assert_eq!(names(rust), names(go), "{name}: header order and spelling");
    for ((n, rv), (_, gv)) in rust.headers.iter().zip(&go.headers) {
        if !masked.iter().any(|m| m.eq_ignore_ascii_case(n)) {
            assert_eq!(rv, gv, "{name}: header {n}");
        }
    }
    assert_eq!(
        String::from_utf8_lossy(&rust.body),
        String::from_utf8_lossy(&go.body),
        "{name}: body bytes"
    );
}
