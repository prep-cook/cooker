//! The local OpenAI-compatible mock upstream: records each request and answers from a script.

use std::collections::VecDeque;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::WAIT;
use super::http::{header, read_message};

/// One upstream answer. `hold_before` waits for [`Mock::release`] before writing that event;
/// `truncate` ends the chunked body without its terminating chunk, as a reset connection.
#[derive(Clone)]
pub enum Reply {
    Sse {
        events: Vec<String>,
        hold_before: Option<usize>,
        truncate: bool,
    },
    Json(u16, String),
    #[allow(dead_code)] // used by slice_route's ordinary HTTP hop witness
    SeeOther,
    #[allow(dead_code)] // used by `slice_route` only
    HeldJson(u16, String),
    #[allow(dead_code)] // used by `slice_route` only
    Audio {
        chunks: Vec<&'static [u8]>,
        hold_before: Option<usize>,
        truncate: bool,
    },
    #[allow(dead_code)] // used by `slice_route` only
    TruncatedJson(u16, String),
}

#[derive(Clone, Debug)]
pub struct Seen {
    pub path: String,
    pub auth: Option<String>,
    pub body: String,
}

#[derive(Default)]
pub struct Shared {
    seen: Mutex<Vec<Seen>>,
    script: Mutex<VecDeque<Reply>>,
    /// Concurrent requests can need different replies even if their handlers run out of order.
    pub respond: OnceLock<fn(&Seen) -> Reply>,
    released: Mutex<bool>,
    released_cv: Condvar,
    arrived: Mutex<usize>,
    arrived_cv: Condvar,
    /// Hold every request until this many have arrived (0: no rendezvous).
    rendezvous: AtomicUsize,
    /// When set, an SSE answer waits this long before each event.
    pub pace: OnceLock<Duration>,
    /// Web search probes, kept apart from `seen` and the script.
    probes: Mutex<Vec<Seen>>,
    /// The model IDs a probe is told support web search.
    searchable: Mutex<Vec<&'static str>>,
}

pub struct Mock {
    pub port: u16,
    pub shared: Arc<Shared>,
}

pub fn chunk(content: &str, finish: bool) -> String {
    let finish = if finish { json!("stop") } else { Value::Null };
    json!({"id":"c1","object":"chat.completion.chunk","created":1,"model":"up-model",
           "choices":[{"index":0,"delta":{"content":content},"finish_reason":finish}]})
    .to_string()
}

pub fn usage_chunk(prompt: u64, completion: u64, total: u64) -> String {
    json!({"id":"c1","object":"chat.completion.chunk","created":1,"model":"up-model","choices":[],
           "usage":{"prompt_tokens":prompt,"completion_tokens":completion,"total_tokens":total}})
    .to_string()
}

/// Two content chunks, an optional usage-only chunk and `[DONE]`; prompt is 5 of the total.
pub fn sse(total: Option<u64>) -> Reply {
    let mut events = vec![chunk("Hel", false), chunk("lo", true)];
    if let Some(total) = total {
        events.push(usage_chunk(5, total.saturating_sub(5), total));
    }
    events.push("[DONE]".into());
    Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    }
}

pub fn completion(total: u64) -> Reply {
    let body = json!({"id":"c1","object":"chat.completion","created":1,"model":"up-model",
        "choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":5,"completion_tokens":total.saturating_sub(5),"total_tokens":total}});
    Reply::Json(200, body.to_string())
}

impl Mock {
    pub fn start(script: Vec<Reply>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            script: Mutex::new(script.into()),
            ..Shared::default()
        });
        let accept = shared.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = accept.clone();
                thread::spawn(move || serve(stream, &shared));
            }
        });
        Mock { port, shared }
    }

    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    pub fn seen(&self) -> Vec<Seen> {
        self.shared.seen.lock().unwrap().clone()
    }

    #[allow(dead_code)] // used by the model-router settlement witness
    pub fn wait_for_requests(&self, count: usize) {
        let arrived = self.shared.arrived.lock().unwrap();
        let (arrived, _) = self
            .shared
            .arrived_cv
            .wait_timeout_while(arrived, WAIT, |n| *n < count)
            .unwrap();
        assert!(*arrived >= count, "only {} upstream requests arrived", *arrived);
    }

    /// Appends answers to the script; unscripted requests get the default answer.
    #[allow(dead_code)] // used by `slice_route` only
    pub fn push(&self, reply: Reply) {
        self.shared.script.lock().unwrap().push_back(reply);
    }

    #[allow(dead_code)] // used by the web search probe tests
    pub fn searchable(&self, models: &[&'static str]) {
        *self.shared.searchable.lock().unwrap() = models.to_vec();
    }

    #[allow(dead_code)] // used by the web search probe tests
    pub fn probes(&self) -> Vec<Seen> {
        self.shared.probes.lock().unwrap().clone()
    }

    pub fn release(&self) {
        *self.shared.released.lock().unwrap() = true;
        self.shared.released_cv.notify_all();
    }

    pub fn rendezvous(&self, count: usize) {
        self.shared.rendezvous.store(count, Ordering::SeqCst);
    }
}

pub fn serve(mut stream: TcpStream, shared: &Shared) {
    let Some((streaming, reply)) = record_request(&mut stream, shared) else {
        return;
    };
    await_rendezvous(shared);
    let reply = reply.or_else(|| shared.script.lock().unwrap().pop_front());
    let reply = reply.unwrap_or_else(|| if streaming { sse(Some(7)) } else { completion(7) });
    let held = matches!(reply, Reply::HeldJson(..));
    let incomplete = matches!(&reply, Reply::TruncatedJson(..));
    match reply {
        Reply::SeeOther => {
            let _ = stream.write_all(
                b"HTTP/1.1 303 See Other\r\nLocation: /follow\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        Reply::Json(status, body) | Reply::HeldJson(status, body) | Reply::TruncatedJson(status, body) => {
            if held {
                wait_for_release(shared);
            }
            write_json(&mut stream, status, &body, body.len() + usize::from(incomplete));
        }
        Reply::Audio {
            chunks,
            hold_before,
            truncate,
        } => write_audio(&mut stream, shared, &chunks, hold_before, truncate),
        Reply::Sse {
            events,
            hold_before,
            truncate,
        } => write_sse(&mut stream, shared, &events, hold_before, truncate),
    }
}

/// Web search probes are answered here and never consume a scripted reply.
fn record_request(stream: &mut TcpStream, shared: &Shared) -> Option<(bool, Option<Reply>)> {
    let (head, body) = read_message(stream)?;
    let path = head
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or_default()
        .to_owned();
    let auth = header(&head, "authorization");
    let body = String::from_utf8_lossy(&body).into_owned();
    if path.ends_with(":fetchAvailableModels") {
        let searchable = shared.searchable.lock().unwrap();
        let models: serde_json::Map<String, Value> = searchable.iter().map(|&id| (id.into(), json!({}))).collect();
        let answer = json!({"models": models, "webSearchModelIds": *searchable}).to_string();
        shared.probes.lock().unwrap().push(Seen { path, auth, body });
        write_json(stream, 200, &answer, answer.len());
        return None;
    }
    let streaming = serde_json::from_str::<Value>(&body).is_ok_and(|v| v["stream"] == json!(true));
    let request = Seen { path, auth, body };
    let reply = shared.respond.get().map(|respond| respond(&request));
    shared.seen.lock().unwrap().push(request);
    Some((streaming, reply))
}

/// Counts this arrival and holds it until the rendezvous count has arrived.
fn await_rendezvous(shared: &Shared) {
    let mut arrived = shared.arrived.lock().unwrap();
    *arrived += 1;
    shared.arrived_cv.notify_all();
    let want = shared.rendezvous.load(Ordering::SeqCst);
    let _ = shared
        .arrived_cv
        .wait_timeout_while(arrived, WAIT, |n| *n < want)
        .unwrap();
}

fn wait_for_release(shared: &Shared) {
    let released = shared.released.lock().unwrap();
    let _ = shared.released_cv.wait_timeout_while(released, WAIT, |r| !*r).unwrap();
}

fn write_json(stream: &mut TcpStream, status: u16, body: &str, declared_length: usize) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nX-Mock-Upstream: json\r\nContent-Length: {declared_length}\r\nConnection: close\r\n\r\n{body}"
    );
}

fn write_audio(stream: &mut TcpStream, shared: &Shared, chunks: &[&[u8]], hold_before: Option<usize>, truncate: bool) {
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
    );
    for (i, data) in chunks.iter().enumerate() {
        if hold_before == Some(i) {
            wait_for_release(shared);
        }
        if write!(stream, "{:x}\r\n", data.len())
            .and_then(|()| stream.write_all(data))
            .and_then(|()| stream.write_all(b"\r\n"))
            .is_err()
        {
            return;
        }
    }
    if !truncate {
        let _ = stream.write_all(b"0\r\n\r\n");
    }
}

fn write_sse(stream: &mut TcpStream, shared: &Shared, events: &[String], hold_before: Option<usize>, truncate: bool) {
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nX-Mock-Upstream: sse\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    for (i, event) in events.iter().enumerate() {
        if hold_before == Some(i) {
            wait_for_release(shared);
        }
        if let Some(every) = shared.pace.get() {
            thread::sleep(*every);
        }
        let data = format!("data: {event}\n\n");
        if write!(stream, "{:x}\r\n{data}\r\n", data.len())
            .and_then(|()| stream.flush())
            .is_err()
        {
            return;
        }
    }
    if !truncate {
        let _ = stream.write_all(b"0\r\n\r\n");
    }
}
