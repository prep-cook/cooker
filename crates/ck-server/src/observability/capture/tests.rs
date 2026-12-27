use std::io::{Read, Seek};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use serde_json::Value;

use super::projection::{EventClass, Fact, Framing, HeaderPresence, LengthBucket, View};
use super::*;

/// Whether the live writer kept the whole exchange, and the bytes it wrote.
fn written(records: impl IntoIterator<Item = Record>) -> (bool, Vec<u8>) {
    let mut file = tempfile::tempfile().unwrap();
    let complete = object::write(&mut file, Uuid::new_v4(), Route::ChatCompletions, records.into_iter()).unwrap();
    let mut bytes = Vec::new();
    file.rewind().unwrap();
    file.read_to_end(&mut bytes).unwrap();
    (complete, bytes)
}

fn head(headers: HeaderPresence) -> Record {
    Record {
        view: View::ClientResponse,
        fact: Fact::Head {
            headers,
            framing: Framing::Unknown,
            length: LengthBucket::Unknown,
            status: Some(StatusCode::OK.into()),
        },
    }
}

#[test]
fn a_record_holds_which_headers_were_present_and_never_their_text() {
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_static("synthetic-not-an-observation-value");
    let unknown = HeaderName::from_static("x-synthetic-unknown-slot");
    headers.append("x-api-key", value.clone());
    headers.append("x-api-key", value.clone());
    headers.insert(header::COOKIE, value.clone());
    headers.insert(unknown, value);
    let (complete, bytes) = written([head((&headers).into())]);
    assert!(complete);
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains("synthetic"), "{text}");
    let rows: Vec<Value> = text.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(rows[0]["schema"], "obs1.v1");
    assert_eq!(rows[0]["route"], "/v1/chat/completions");
    assert_eq!(rows[0]["method"], "POST");
    assert_eq!(rows[1]["seq"], 1);
    assert_eq!(rows[1]["headers"]["api_key"], true);
    assert_eq!(rows[1]["headers"]["cookie"], true);
    assert_eq!(rows[1]["headers"]["authorization"], false);
}

/// The writer gives up on a whole exchange rather than keep part of one.
#[test]
fn an_exchange_over_a_cap_is_not_complete() {
    let event = Record {
        view: View::ClientResponse,
        fact: Fact::Event {
            class: EventClass::Done,
        },
    };
    let (complete, bytes) = written(std::iter::repeat_n(event, CAPTURE_FRAMES - 2));
    assert!(complete && bytes.len() < CAPTURE_BYTES);
    assert!(!written(std::iter::repeat_n(event, CAPTURE_FRAMES - 1)).0);
    // Head records are long enough to reach the byte cap first.
    let heads = std::iter::repeat_n(head(HeaderPresence::default()), CAPTURE_FRAMES - 2);
    let (complete, bytes) = written(heads);
    assert!(!complete);
    let room = CAPTURE_BYTES - BUDGET.len();
    assert!(bytes.len() <= room && bytes.len() > room - 512, "{}", bytes.len());
}

#[test]
fn publication_does_not_replace_a_committed_file() {
    let root = tempfile::tempdir().unwrap();
    for (name, text) in [("stage", "new"), ("committed", "old")] {
        std::fs::create_dir(root.path().join(name)).unwrap();
        std::fs::write(root.path().join(name).join("member"), text).unwrap();
    }
    let open = |name| File::open(root.path().join(name)).unwrap();
    let error = directory::publish(&open("stage"), &open("committed"), "member").unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(
        std::fs::read_to_string(root.path().join("committed/member")).unwrap(),
        "old"
    );
}
