//! What a Copilot 200 can hide: an error in the body or in an event, and a stream that ends
//! after its finish reason without `[DONE]`.

use std::time::SystemTime;

use bytes::Bytes;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::exec::ExecError;
use crate::json as gj;
use crate::openai_compat::MAX_LINE;
use crate::types::Body;
use crate::upstream::framed;

const DONE: &[u8] = b"\n\ndata: [DONE]\n\n";

/// `body` of an answer with `headers`, failing where it reports an error. `events` says it
/// is an event stream rather than one document.
pub(super) fn checked(body: Body, headers: HeaderMap, events: bool) -> Body {
    if events {
        event_stream(body, headers)
    } else {
        document(body, headers)
    }
}

/// The failure a payload reports: a rate limit is 429, anything else 502. `named` says its
/// event was named `error`.
fn reported(payload: &[u8], named: bool, headers: &HeaderMap) -> Option<ExecError> {
    let root = gj::parse(payload);
    let failed = root.get("type").str() == "response.failed";
    let error = if failed {
        root.get("response.error")
    } else {
        root.get("error")
    };
    if !named && !failed && error.kind == gj::Kind::Null && root.get("type").str() != "error" {
        return None;
    }
    let field = |name: &str| {
        let inner = error.get(name);
        if inner.exists() { inner } else { root.get(name) }
    };
    let limited = field("code").str() == "rate_limit_exceeded" || field("type").str() == "rate_limit_error";
    let (status, message) = if limited {
        (429, "upstream rate limit")
    } else {
        (502, "upstream reported a generation error")
    };
    let mut failure = ExecError::local(status, crate::upstream::scope_for(status), message);
    failure.retry_after = crate::openai_compat_payload::retry_after(status, headers, payload, SystemTime::now());
    Some(failure)
}

/// A document, held whole: it reports an error only once all of it is there. One longer than
/// the decoder reads goes on, to be refused there.
fn document(mut body: Body, headers: HeaderMap) -> Body {
    let read = async move {
        let (mut held, mut size) = (Vec::new(), 0);
        while size <= MAX_LINE {
            match body.next().await {
                Some(Ok(chunk)) => {
                    size += chunk.len();
                    held.push(Ok(chunk));
                }
                Some(Err(error)) => {
                    held.push(Err(error));
                    return futures_util::stream::iter(held).boxed();
                }
                None => {
                    let whole: Vec<u8> = held.iter().flatten().flat_map(|c| c.iter().copied()).collect();
                    if let Some(failure) = reported(&whole, false, &headers) {
                        held = vec![Err(failure)];
                    }
                    return futures_util::stream::iter(held).boxed();
                }
            }
        }
        futures_util::stream::iter(held).chain(body).boxed()
    };
    futures_util::stream::once(read).flatten().boxed()
}

/// Whether a whole event is named `error`, and its data: the fields as the decoder reads
/// them (`codec::sse`), several `data` lines joined.
fn decoded(event: &[u8]) -> (bool, Vec<u8>) {
    let event = event.strip_prefix(b"\xef\xbb\xbf").unwrap_or(event);
    let (mut named_error, mut data) = (false, Vec::new());
    for line in event.split(|&byte| byte == b'\r' || byte == b'\n') {
        let colon = line.iter().position(|&byte| byte == b':').unwrap_or(line.len());
        let (name, value) = line.split_at(colon);
        let value = value.strip_prefix(b":").unwrap_or(value);
        let value = value.strip_prefix(b" ").unwrap_or(value);
        match name {
            b"event" => named_error = value == b"error",
            b"data" => data.push(value),
            _ => {}
        }
    }
    (named_error, data.join(&b'\n'))
}

/// What an event stream has said so far.
struct Scan {
    headers: HeaderMap,
    finished: bool,
    done: bool,
}

impl Scan {
    /// The failure a whole event reports.
    fn read(&mut self, event: &[u8]) -> Option<ExecError> {
        let (named_error, data) = decoded(event);
        if data == b"[DONE]" {
            self.done = true;
            return None;
        }
        let choices = gj::get(&data, "choices").array();
        self.finished |= choices.iter().any(|c| !c.get("finish_reason").str().is_empty());
        reported(&data, named_error, &self.headers)
    }
}

/// An event stream up to its first error event. A finish reason without `[DONE]` completes
/// it; a stream with neither stays cut, and the decoder fails it.
fn event_stream(body: Body, headers: HeaderMap) -> Body {
    let scan = Scan {
        headers,
        finished: false,
        done: false,
    };
    futures_util::stream::unfold(Some((framed(body), scan)), |state| async move {
        let (mut events, mut scan) = state?;
        match events.next().await {
            Some(Ok(event)) => match scan.read(&event) {
                None => Some((Ok(event), Some((events, scan)))),
                Some(failure) => Some((Err(failure), None)),
            },
            Some(Err(error)) => Some((Err(error), None)),
            None => (scan.finished && !scan.done).then(|| (Ok(Bytes::from_static(DONE)), None)),
        }
    })
    .boxed()
}

#[cfg(test)]
#[path = "response_tests.rs"]
mod tests;
