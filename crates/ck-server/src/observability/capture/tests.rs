use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::thread;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use ck_provider::codec::event::Kind;
use serde_json::Value;

use super::projection::{
    EventClass, Fact, Framing, HeaderPresence, LengthBucket, Omission, Outcome, Role, Usage, View,
};
use super::*;

struct TestRoot(PathBuf);

impl TestRoot {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("obs1-test-{}", Uuid::new_v4()));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn writer(&self) -> Arc<CaptureWriter> {
        let writer = CaptureWriter::new(self.0.clone());
        writer.set_enabled(true);
        writer
    }

    fn empty(&self) -> bool {
        fs::read_dir(&self.0).unwrap().next().is_none()
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn begin(writer: &Arc<CaptureWriter>) -> Capture {
    writer
        .begin(writer.epoch().unwrap(), Route::Messages, HttpMethod::Post)
        .unwrap()
}

fn record(view: View, fact: Fact) -> Record {
    Record { view, fact }
}

fn event() -> Record {
    record(
        View::ClientResponse,
        Fact::Event {
            class: EventClass::Done,
        },
    )
}

fn stage_dir(root: &TestRoot, capture: &Capture) -> PathBuf {
    root.0.join(format!(".obs1-stage-{}", capture.id))
}

fn final_file(root: &TestRoot, id: CaptureId) -> PathBuf {
    root.0.join(format!("obs1-{id}.jsonl"))
}

fn rows(bytes: &[u8]) -> Vec<Value> {
    assert_eq!(bytes.last(), Some(&b'\n'));
    bytes[..bytes.len() - 1]
        .split(|&b| b == b'\n')
        .map(|line| {
            serde_json::from_slice::<Value>(line).unwrap_or_else(|_| panic!("capture contains an invalid frame"))
        })
        .collect()
}

fn spill(root: &TestRoot, capture: &mut Capture) -> File {
    let dir = stage_dir(root, capture);
    for _ in 0..CAPTURE_FRAMES {
        capture.append(event()).unwrap();
        if dir.is_dir() {
            assert_eq!(fs::metadata(&dir).unwrap().mode() & 0o777, 0o700);
            let file = File::open(dir.join("records")).unwrap();
            assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
            return file;
        }
    }
    panic!("capture did not spill");
}

fn append_structure(capture: &mut Capture, headers: &HeaderMap) {
    let mut append = |fact| capture.append(record(View::ClientRequest, fact)).unwrap();
    append(Fact::Head {
        headers: headers.into(),
        framing: Framing::Json,
        length: Some(4096).into(),
        status: None,
    });
    append(Fact::Item {
        role: Role::User,
        class: EventClass::Content,
    });
    append(Fact::Omitted {
        reason: Omission::OpaqueText,
        length: Some(255).into(),
    });
    append(Fact::Event {
        class: Kind::ToolStart.into(),
    });
    append(Fact::Event {
        class: Kind::ToolResult.into(),
    });
    append(Fact::Event {
        class: Kind::Opaque.into(),
    });
    let attempt = View::UpstreamResponse {
        attempt: 2.try_into().unwrap(),
    };
    capture
        .append(record(
            attempt,
            Fact::Head {
                headers: HeaderPresence::default(),
                framing: Framing::Sse,
                length: None.into(),
                status: Some(StatusCode::OK.into()),
            },
        ))
        .unwrap();
    capture
        .append(record(
            attempt,
            Fact::Usage {
                usage: Usage::Known {
                    input_tokens: 44,
                    output_tokens: 12,
                },
            },
        ))
        .unwrap();
    capture
        .append(record(
            View::ClientResponse,
            Fact::Terminal {
                outcome: Outcome::Completed,
                elapsed_ms: 17,
            },
        ))
        .unwrap();
}

#[test]
fn held_spill_and_final_file_contain_only_projected_facts() {
    let root = TestRoot::new();
    let writer = root.writer();
    let mut capture = begin(&writer);
    let mut headers = HeaderMap::new();
    let fixture = HeaderValue::from_static("synthetic-not-an-observation-value");
    let unknown = HeaderName::from_static("x-synthetic-unknown-slot");
    headers.append("X-Api-Key", fixture.clone());
    headers.append("X-Api-Key", fixture.clone());
    headers.insert("Cookie", fixture.clone());
    headers.insert(unknown.clone(), fixture.clone());
    append_structure(&mut capture, &headers);

    let mut held = spill(&root, &mut capture);
    assert!(!final_file(&root, capture.id).exists());
    let mut safe = Vec::new();
    held.read_to_end(&mut safe).unwrap();
    assert!(safe.len() > MEMORY_BYTES);
    for marker in [fixture.as_bytes(), unknown.as_str().as_bytes()] {
        assert!(!safe.windows(marker.len()).any(|part| part == marker));
    }
    let facts = rows(&safe);
    assert!(facts[0]["capture_id"] == capture.id.to_string());
    assert!(facts[0]["schema"] == "obs1.v1" && facts[0]["route"] == "/v1/messages" && facts[0]["method"] == "POST");
    assert!(facts[1]["headers"]["api_key"] == true && facts[1]["headers"]["cookie"] == true);
    assert!(facts[1]["headers"]["authorization"] == false && facts[1]["length"] == "bytes256_to4096");
    assert!(facts[2]["role"] == "user" && facts[3]["reason"] == "opaque_text");
    assert!(facts[4]["class"] == "tool_start" && facts[5]["class"] == "tool_result" && facts[6]["class"] == "other");
    assert!(
        facts[7]["attempt"] == 2
            && facts[7]["framing"] == "sse"
            && facts[7]["status"] == 200
            && facts[7]["length"] == "unknown"
    );
    assert!(facts[8]["usage"]["input_tokens"] == 44 && facts[8]["usage"]["output_tokens"] == 12);
    assert!(facts[9]["outcome"] == "completed" && facts[9]["elapsed_ms"] == 17);
    assert!(facts.iter().enumerate().skip(1).all(|(i, value)| value["seq"] == i));
    let stage = stage_dir(&root, &capture);
    let id = capture.finish().unwrap();
    assert!(!stage.exists());
    assert!(fs::read(final_file(&root, id)).unwrap() == safe);
}

#[test]
fn unknown_method_and_length_are_not_replaced_with_input_or_guesses() {
    let root = TestRoot::new();
    let writer = root.writer();
    let custom = Method::from_bytes(b"SYNTHETIC").unwrap();
    let capture = writer
        .begin(writer.epoch().unwrap(), Route::Unmatched, (&custom).into())
        .unwrap();
    let id = capture.finish().unwrap();
    let facts = rows(&fs::read(final_file(&root, id)).unwrap());
    assert!(facts[0]["route"] == "unmatched" && facts[0]["method"] == "other");
    for (length, expected) in [
        (None, "unknown"),
        (Some(0), "empty"),
        (Some(1), "bytes1_to255"),
        (Some(255), "bytes1_to255"),
        (Some(256), "bytes256_to4096"),
        (Some(4096), "bytes256_to4096"),
        (Some(4097), "bytes4097_to65536"),
        (Some(65536), "bytes4097_to65536"),
        (Some(65537), "over65536_bytes"),
    ] {
        assert!(serde_json::to_value(LengthBucket::from(length)).unwrap() == expected);
    }
}

fn capped(root: &TestRoot, input: Record) -> (usize, usize) {
    let mut capture = begin(&root.writer());
    for _ in 0..CAPTURE_FRAMES + 10 {
        capture.append(input).unwrap();
    }
    let bytes = fs::read(final_file(root, capture.finish().unwrap())).unwrap();
    let facts = rows(&bytes);
    assert!(facts.last().unwrap() == &serde_json::json!({"kind":"omitted", "reason":"budget"}));
    assert_eq!(facts.iter().filter(|row| row["reason"] == "budget").count(), 1);
    (bytes.len(), facts.len())
}

#[test]
fn caps_reserve_space_for_one_complete_budget_marker() {
    let root = TestRoot::new();
    let (bytes, count) = capped(&root, event());
    assert_eq!(count, CAPTURE_FRAMES);
    assert!(bytes < CAPTURE_BYTES);
    let head = record(
        View::ClientResponse,
        Fact::Head {
            headers: HeaderPresence::default(),
            framing: Framing::Unknown,
            length: None.into(),
            status: None,
        },
    );
    let (bytes, count) = capped(&root, head);
    assert!(count < CAPTURE_FRAMES);
    assert!((CAPTURE_BYTES - 512..=CAPTURE_BYTES).contains(&bytes));
}

#[test]
fn in_flight_capacity_released_on_drop() {
    let root = TestRoot::new();
    let writer = root.writer();
    let epoch = writer.epoch().unwrap();
    let mut admitted: Vec<_> = (0..IN_FLIGHT).map(|_| begin(&writer)).collect();
    assert!(matches!(
        writer.begin(epoch, Route::Messages, HttpMethod::Post),
        Err(CaptureFailure::AtCapacity)
    ));
    let mut staged = admitted.pop().unwrap();
    spill(&root, &mut staged);
    drop(staged);
    assert!(root.empty());
    assert!(writer.begin(epoch, Route::Messages, HttpMethod::Post).is_ok());
}

#[test]
fn disable_discards_open_spill_and_stale_epoch_after_reenable() {
    let root = TestRoot::new();
    let writer = CaptureWriter::new(root.0.clone());
    assert!(writer.epoch().is_none() && root.empty());
    writer.set_enabled(true);
    let epoch = writer.epoch().unwrap();
    let mut capture = begin(&writer);
    let held = spill(&root, &mut capture);
    writer.set_enabled(false);
    assert!(writer.epoch().is_none());
    assert!(root.empty());
    assert_eq!(held.metadata().unwrap().nlink(), 0);
    writer.set_enabled(true);
    assert!(matches!(
        writer.begin(epoch, Route::Messages, HttpMethod::Post),
        Err(CaptureFailure::Revoked)
    ));
    assert_eq!(capture.append(event()), Err(CaptureFailure::Revoked));
    assert!(matches!(capture.finish(), Err(CaptureFailure::Revoked)));
    assert!(root.empty());
    assert!(begin(&writer).finish().is_ok());
}

#[test]
fn final_publication_rechecks_epoch_after_staging() {
    let root = TestRoot::new();
    let writer = root.writer();
    let mut capture = begin(&writer);
    spill(&root, &mut capture);
    let mut staged = capture.slot.lock().unwrap();
    let stage = staged.as_mut().unwrap().stage(&root.0, capture.id).unwrap();
    // Pause a finalizer between staging and its atomic install while disable waits to close the spool.
    let owner = writer.clone();
    let disabling = thread::spawn(move || owner.set_enabled(false));
    let deadline = Instant::now() + Duration::from_secs(5);
    while writer.state.lock().unwrap().epoch.is_some() {
        assert!(Instant::now() < deadline, "disable did not revoke epoch before cleanup");
        thread::yield_now();
    }
    writer.set_enabled(true);
    let result = capture.publish(stage);
    drop(staged);
    disabling.join().unwrap();
    assert_eq!(result, Err(CaptureFailure::Revoked));
    assert!(root.empty());
}

#[test]
fn staging_failure_discards_without_exposing_path_or_retrying() {
    let root = TestRoot::new();
    let writer = root.writer();
    let mut capture = begin(&writer);
    let existing = stage_dir(&root, &capture);
    DirBuilder::new().mode(0o700).create(&existing).unwrap();
    let failure = (0..CAPTURE_FRAMES)
        .find_map(|_| capture.append(event()).err())
        .expect("staging accepted an existing directory");
    assert_eq!(failure, CaptureFailure::StagingFailed);
    assert_eq!(failure.to_string(), "capture_staging_failed");
    fs::remove_dir(existing).unwrap();
    assert_eq!(capture.append(event()), Err(CaptureFailure::Discarded));
    assert!(matches!(capture.finish(), Err(CaptureFailure::Discarded)));
    assert!(root.empty());
}

#[test]
fn write_failure_removes_the_spill_and_stays_discarded() {
    let root = TestRoot::new();
    let writer = root.writer();
    let mut capture = begin(&writer);
    let held = spill(&root, &mut capture);
    {
        let mut slot = capture.slot.lock().unwrap();
        let Storage::Staged(stage) = &mut slot.as_mut().unwrap().storage else {
            panic!("capture did not spill");
        };
        stage.file = OpenOptions::new().write(true).open("/dev/full").unwrap();
    }
    assert_eq!(capture.append(event()), Err(CaptureFailure::StagingFailed));
    assert_eq!(held.metadata().unwrap().nlink(), 0);
    assert_eq!(capture.append(event()), Err(CaptureFailure::Discarded));
    assert!(matches!(capture.finish(), Err(CaptureFailure::Discarded)));
    assert!(root.empty());
}

#[test]
fn staging_refuses_unwritable_or_shared_root() {
    let root = TestRoot::new();
    let writer = root.writer();
    for mode in [0o500, 0o770] {
        fs::set_permissions(&root.0, fs::Permissions::from_mode(mode)).unwrap();
        let result = begin(&writer).finish();
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(result, Err(CaptureFailure::StagingFailed)));
        assert!(root.empty());
    }
}

#[test]
fn publication_does_not_replace_final_file_and_cleans_stage() {
    let root = TestRoot::new();
    let writer = root.writer();
    let capture = begin(&writer);
    let stage = stage_dir(&root, &capture);
    let existing = final_file(&root, capture.id);
    fs::write(&existing, BUDGET).unwrap();
    let Err(failure) = capture.finish() else {
        panic!("publication replaced an existing artifact")
    };
    assert_eq!(failure, CaptureFailure::PublicationFailed);
    assert_eq!(failure.to_string(), "capture_publication_failed");
    assert!(!stage.exists());
    assert!(fs::read(existing).unwrap() == BUDGET);
    assert!(begin(&writer).finish().is_ok());
}
