use super::*;
use ck_provider::codec::video::content::{Download, Pending};
use ck_stream::Writer;

fn pattern(len: usize) -> Vec<u8> {
    let mut state = 0x2545_f491_4f6c_dd1d_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

fn response_identity() -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction: Direction::Response,
    }
}

/// `(event name, data object, record length)` per published record.
fn records(text: &[u8]) -> Vec<(String, Value, usize)> {
    std::str::from_utf8(text)
        .unwrap()
        .split_terminator("\n\n")
        .map(|block| {
            let name = block.lines().find_map(|l| l.strip_prefix("event: ")).unwrap_or("");
            let data = block.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
            (name.to_owned(), serde_json::from_str(data).unwrap(), block.len() + 2)
        })
        .collect()
}

fn start(
    owner: &mut Writer,
    identity: Identity,
    job: &str,
    mime: Option<&str>,
    size: Option<u64>,
) -> Result<Download, Error> {
    Pending::new(owner, identity, job)?.start(owner, mime, size)
}

fn download(content: &[u8], mime: Option<&str>, declared: Option<u64>, chunk: usize) -> (Vec<u8>, Result<(), Error>) {
    let mut mapped = Mapped::new();
    let mut download = start(&mut mapped.writer, response_identity(), "req-1", mime, declared).unwrap();
    for bytes in content.chunks(chunk) {
        download.advance(&mut mapped.writer, bytes).unwrap();
    }
    let result = download.finish(&mut mapped.writer);
    (mapped.output(&mapped.writer), result)
}

#[test]
fn video_content_is_published_byte_for_byte_with_its_mime_at_any_feed_size() {
    let content = pattern(70_000);
    // A MIME is kept exactly as sent; none sent means none published, never a guess.
    for mime in [Some("video/mp4; codecs=\"avc1.42E01E\""), None] {
        let mut baseline = None;
        for chunk in [1, 4097, content.len()] {
            let (output, result) = download(&content, mime, Some(content.len() as u64), chunk);
            result.unwrap();
            let events = records(&output);
            let names: Vec<&str> = events.iter().map(|(name, ..)| name.as_str()).collect();
            assert_eq!(names.first(), Some(&"x_ck.response.start"));
            assert_eq!(names[1], "x_ck.media.start");
            assert_eq!(names[names.len() - 2], "x_ck.media.end");
            assert_eq!(names.last(), Some(&"x_ck.done"));
            // The canonical `response.start` payload: the job id, with the two fields no
            // upstream reports marked synthetic.
            let start = &events[0].1;
            assert_eq!(
                (&start["id"], &start["model"], &start["created"]),
                (&json!("req-1"), &json!(""), &json!(0))
            );
            assert_eq!(start["x_ck"]["synthetic"], json!(["model", "created"]));
            assert_eq!(events[1].1.get("mime").and_then(Value::as_str), mime, "{mime:?}");
            assert_eq!(events[1].1["kind"], "video");
            let mut joined = Vec::new();
            for (name, data, length) in &events {
                assert!(*length <= 50_000, "{name} record is {length} bytes");
                if name == "x_ck.data" {
                    assert_eq!(data["offset"], joined.len());
                    joined.extend(
                        base64::engine::general_purpose::STANDARD
                            .decode(data["bytes"].as_str().unwrap())
                            .unwrap(),
                    );
                }
            }
            assert_eq!(joined, content);
            assert_eq!(events[names.len() - 2].1["bytes"], content.len());
            match &baseline {
                None => baseline = Some(output),
                Some(whole) => assert_eq!(&output, whole, "feed size {chunk}"),
            }
        }
    }
}

#[test]
fn video_content_without_a_declared_length_publishes_on_flush_and_ends_at_finish() {
    // (bytes, declared length)
    for (content, declared) in [(pattern(10), None), (Vec::new(), Some(0))] {
        let (output, result) = download(&content, Some("video/mp4"), declared, 3);
        result.unwrap();
        let events = records(&output);
        assert_eq!(events[events.len() - 2].1["bytes"], content.len(), "{declared:?}");
        assert_eq!(events.last().unwrap().0, "x_ck.done");
    }
    // A flush publishes the buffered bytes before their deadline.
    let mut mapped = Mapped::new();
    let mut download = start(&mut mapped.writer, response_identity(), "req-1", None, None).unwrap();
    download.advance(&mut mapped.writer, b"abc").unwrap();
    download.flush(&mut mapped.writer).unwrap();
    assert_eq!(records(&mapped.output(&mapped.writer)).last().unwrap().0, "x_ck.data");
}

#[test]
fn video_content_truncation_is_an_error_not_a_shorter_success() {
    let content = pattern(10);
    // (bytes fed, declared length)
    for (fed, declared) in [(6, 10), (0, 10), (11, 10)] {
        let mut mapped = Mapped::new();
        let mut download = start(
            &mut mapped.writer,
            response_identity(),
            "req-1",
            Some("video/mp4"),
            Some(declared),
        )
        .unwrap();
        let fed_result = download.advance(&mut mapped.writer, &pattern(11)[..fed]);
        // A byte past the declared length is refused when it arrives, not at the end.
        assert_eq!(fed_result.is_err(), fed > declared as usize, "fed {fed} of {declared}");
        let result = fed_result.and_then(|()| download.finish(&mut mapped.writer));
        assert!(result.is_err(), "fed {fed} of {declared}");
        let names: Vec<String> = records(&mapped.output(&mapped.writer))
            .into_iter()
            .map(|(n, ..)| n)
            .collect();
        assert_eq!(names.last().unwrap(), "x_ck.error", "{names:?}");
        assert!(!names.iter().any(|n| n == "x_ck.media.end" || n == "x_ck.done"));
    }
    // A transport failure mid-body is the same error.
    let mut mapped = Mapped::new();
    let mut download = start(
        &mut mapped.writer,
        response_identity(),
        "req-1",
        Some("video/mp4"),
        None,
    )
    .unwrap();
    download.advance(&mut mapped.writer, &content[..4]).unwrap();
    download.fail(&mut mapped.writer, 502, "upstream").unwrap();
    let names: Vec<String> = records(&mapped.output(&mapped.writer))
        .into_iter()
        .map(|(n, ..)| n)
        .collect();
    // The bytes received before the cut are published ahead of the failure.
    assert_eq!(names[names.len() - 2..], ["x_ck.data", "x_ck.error"], "{names:?}");
}

#[test]
fn video_content_refuses_an_unusable_mime_direction_or_foreign_writer() {
    for mime in ["", "video", "video/mp4\r\nx: y", "video/mp4;;;\u{0}"] {
        let mut mapped = Mapped::new();
        assert!(
            matches!(
                start(&mut mapped.writer, response_identity(), "r", Some(mime), None),
                Err(Error::Schema)
            ),
            "{mime:?}"
        );
    }
    let mut mapped = Mapped::new();
    let mut request = response_identity();
    request.direction = Direction::Request;
    assert!(matches!(
        start(&mut mapped.writer, request, "r", Some("video/mp4"), None),
        Err(Error::Schema)
    ));
    // Records go only to the stream whose writer opened the download.
    let mut download = start(&mut mapped.writer, response_identity(), "r", None, None).unwrap();
    let mut other = Mapped::new();
    assert!(matches!(
        download.advance(&mut other.writer, b"x"),
        Err(Error::Position)
    ));
    assert!(matches!(
        download.fail(&mut other.writer, 502, "upstream"),
        Err(Error::Position)
    ));
}
