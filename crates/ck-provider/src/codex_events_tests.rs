use super::*;
use crate::rawjson;

/// A store whose streams hold at most `max_frames` frames, and its directory.
fn store(max_frames: u32) -> (ck_stream::Store, std::path::PathBuf) {
    let directory = std::env::temp_dir().join(format!("ck-exec-events-{}", uuid::Uuid::new_v4()));
    let mut config = ck_stream::Config::new(directory.clone());
    config.pool_bytes = Some(32 * ck_stream::FRAME_BYTES);
    config.max_event_bytes = 4 * ck_stream::FRAME_BYTES;
    config.max_frames = Some(max_frames);
    config.header_slots = 4;
    config.workers = 1;
    (ck_stream::Store::open(config).expect("open the test store"), directory)
}

fn done(index: usize, item: &str) -> String {
    format!("data: {{\"type\":\"response.output_item.done\",\"output_index\":{index},\"item\":{item}}}\n\n")
}

fn drain(events: &mut Events) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(piece) = events.take() {
        out.extend_from_slice(&piece.expect("queued output"));
    }
    out
}

/// Announced items live in the response stream's scratch, so an item past its quota fails
/// the attempt instead of growing the heap.
#[test]
fn announced_items_count_against_the_stream_quota() {
    let (store, directory) = store(4);
    let writer = store.create().unwrap();
    let mut events = Events::new(
        writer.allocator(),
        false,
        Backend::Codex {
            model_level_cooling: false,
        },
        None,
    );
    let text = "x".repeat(5 * ck_stream::FRAME_BYTES);
    let item = format!(r#"{{"type":"message","id":"m","content":[{{"type":"output_text","text":"{text}"}}]}}"#);
    let error = events.push(done(0, &item).as_bytes()).unwrap_err();
    assert_eq!((error.status, error.scope), (503, FailureScope::Request));
    drop((events, writer, store));
    std::fs::remove_dir_all(&directory).ok();
}

/// An empty completed output is passed on with the announced items, in index order, read
/// back from scratch across frame boundaries.
#[test]
fn an_empty_completed_output_gets_the_announced_items() {
    let (store, directory) = store(16);
    let writer = store.create().unwrap();
    let mut events = Events::new(
        writer.allocator(),
        false,
        Backend::Codex {
            model_level_cooling: false,
        },
        None,
    );
    let long = "y".repeat(ck_stream::FRAME_BYTES + 7);
    let first = r#"{"type":"message","id":"a","content":[]}"#;
    let second = format!(r#"{{"type":"message","id":"b","content":[{{"type":"output_text","text":"{long}"}}]}}"#);
    let mut body = done(1, &second) + &done(0, first);
    body += "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"output\":[]}}\n\n";
    events.push(body.as_bytes()).unwrap();
    assert!(events.completed());
    let out = String::from_utf8(drain(&mut events)).unwrap();
    let completed = out.lines().rfind(|line| line.starts_with("data: ")).unwrap();
    let output = rawjson::get(&completed["data: ".len()..], "response.output");
    assert_eq!(output.json(), format!("[{first},{second}]"));
    drop((events, writer, store));
    std::fs::remove_dir_all(&directory).ok();
}

/// A listed output keeps its items; one without an id takes the id announced at its index.
#[test]
fn a_listed_output_gets_missing_ids() {
    let (store, directory) = store(16);
    let writer = store.create().unwrap();
    let mut events = Events::new(
        writer.allocator(),
        false,
        Backend::Codex {
            model_level_cooling: false,
        },
        None,
    );
    let mut body = done(0, r#"{"type":"message","id":"msg_1","content":[]}"#);
    body +=
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[]}]}}\n\n";
    events.push(body.as_bytes()).unwrap();
    let out = String::from_utf8(drain(&mut events)).unwrap();
    let completed = out.lines().rfind(|line| line.starts_with("data: ")).unwrap();
    assert_eq!(
        rawjson::get(&completed["data: ".len()..], "response.output.0.id").str(),
        "msg_1"
    );
    drop((events, writer, store));
    std::fs::remove_dir_all(&directory).ok();
}

/// A renamed compaction that is not UTF-8 fails instead of being repaired.
#[tokio::test]
async fn a_renamed_compaction_must_be_utf8() {
    let chunk: Result<Bytes, ExecError> = Ok(Bytes::from_static(b"{\"output\":\"\xff\"}"));
    let mut body = compaction(futures_util::stream::iter([chunk]).boxed(), true);
    let error = body.next().await.unwrap().unwrap_err();
    assert_eq!(error.status, 502);
}

const CREATED: &str = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r\"}}\n\n";
const METADATA: &str = "data: {\"type\":\"response.metadata\",\"metadata\":{}}\n\n";
const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"hi\"}\n\n";
const OVERLOADED: &str = "data: {\"type\":\"error\",\"error\":{\"type\":\"service_unavailable_error\",\"code\":\"server_is_overloaded\",\"message\":\"overloaded\"}}\n\n";

/// What a holding body passes on after each of `chunks`, then its error at the end.
async fn held(chunks: &[&str], timeout: Option<std::time::Duration>) -> (Vec<String>, ExecError) {
    let (store, directory) = store(4);
    let writer = store.create().unwrap();
    let backend = Backend::Codex {
        model_level_cooling: false,
    };
    let events = Events::new(writer.allocator(), false, backend, None).holding(timeout);
    let chunks: Vec<_> = chunks
        .iter()
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk.as_bytes())))
        .collect();
    let mut body = body(futures_util::stream::iter(chunks).boxed(), events);
    let mut out = Vec::new();
    let error = loop {
        match body.next().await.expect("the body fails") {
            Ok(bytes) => out.push(String::from_utf8(bytes.to_vec()).unwrap()),
            Err(error) => break error,
        }
    };
    drop((body, writer, store));
    std::fs::remove_dir_all(&directory).ok();
    (out, error)
}

/// Held events go out in order with the first content, each held chunk passing an empty one.
#[tokio::test]
async fn held_events_go_out_with_the_first_content() {
    let (out, _) = held(&[CREATED, METADATA, DELTA, OVERLOADED], None).await;
    assert_eq!(out, ["", "", &format!("{CREATED}{METADATA}{DELTA}")]);
}

/// An early failure drops them; an early end may move to another credential.
#[tokio::test]
async fn an_early_failure_drops_the_held_events() {
    let (out, error) = held(&[CREATED, METADATA, OVERLOADED], None).await;
    assert_eq!((out.concat(), error.status), (String::new(), 502));
    let (out, error) = held(&[CREATED], None).await;
    assert_eq!(out.concat(), "");
    assert_eq!((error.status, error.scope), (408, FailureScope::Transport));
    let (_, error) = held(&[], None).await;
    assert_eq!((error.status, error.scope), (408, FailureScope::Request));
}

/// 48 lines, 1 MiB and the timeout bound the hold; past them the events go out.
#[tokio::test]
async fn the_hold_is_bounded() {
    let full = METADATA.repeat(response::BOOTSTRAP_MAX_FRAMES / 2);
    assert_eq!(held(&[&full, OVERLOADED], None).await.0.concat(), full);
    let fits = METADATA.repeat(response::BOOTSTRAP_MAX_FRAMES / 2 - 1);
    assert_eq!(held(&[&fits, OVERLOADED], None).await.0.concat(), "");
    let large = METADATA.replace("{}", &format!("\"{}\"", "x".repeat(response::BOOTSTRAP_MAX_BYTES)));
    assert_eq!(
        held(&[CREATED, &large, OVERLOADED], None).await.0.concat(),
        format!("{CREATED}{large}")
    );
    let late = held(&[CREATED, OVERLOADED], Some(std::time::Duration::ZERO)).await;
    assert_eq!(late.0.concat(), CREATED);
}

/// A line that arrives whole is processed where it was received. With room for the output
/// already made, a copy of the line would be the only allocation of its size.
#[test]
fn a_complete_line_is_not_copied_on_the_way_in() {
    let (store, directory) = store(4);
    let writer = store.create().unwrap();
    let backend = Backend::Codex {
        model_level_cooling: false,
    };
    let mut events = Events::new(writer.allocator(), false, backend, None);
    let event = DELTA.replace("hi", &"x".repeat(1 << 16));
    events.out.push_back(Piece::Text(Vec::with_capacity(2 * event.len())));
    let before = crate::alloc_count::bytes();
    events.push(event.as_bytes()).unwrap();
    let spent = crate::alloc_count::bytes() - before;
    assert!(
        spent < event.len() / 2,
        "{spent} bytes for a {} byte event",
        event.len()
    );
    assert_eq!(drain(&mut events), event.as_bytes());
    drop((events, writer, store));
    std::fs::remove_dir_all(&directory).ok();
}

/// A failure event nested past the limit ends the attempt with its classified error, and is
/// not passed on, as one that is not JSON.
#[test]
fn a_deep_failure_event_is_an_invalid_one() {
    for (levels, passed) in [(100, true), (100_000, false)] {
        let (store, directory) = store(4);
        let writer = store.create().unwrap();
        let backend = Backend::Codex {
            model_level_cooling: false,
        };
        let mut events = Events::new(writer.allocator(), false, backend, None);
        let event = format!(
            "data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"type\":\"invalid_request_error\",\"message\":\"m\"}},\"x\":{}{}}}}}\n\n",
            "[".repeat(levels),
            "]".repeat(levels)
        );
        let error = events.push(event.as_bytes()).unwrap_err();
        assert_eq!(error.status, 400, "{levels}: {:?}", error.body);
        let out = String::from_utf8(drain(&mut events)).unwrap();
        assert_eq!(out.contains("response.failed"), passed, "{levels}");
        drop((events, writer, store));
        std::fs::remove_dir_all(&directory).ok();
    }
}
