use super::*;

fn form(body: &[u8]) -> Result<Form, String> {
    read_form(body, "b")
}

#[test]
fn reads_fields_and_files_and_writes_go_layout() {
    let body = b"preamble\r\n--b\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nhi\r\n--b\r\ncontent-disposition: form-data; name=\"image\"; filename=\"dir/a.png\"\r\ncontent-type: image/png\r\n\r\n\x00\x01\r\n--b--\r\n";
    let form = form(body).unwrap();
    assert_eq!(form.value("prompt"), "hi");
    let file = &form.files("image")[0];
    assert_eq!(file.filename, "a.png");
    assert_eq!(file.body, b"\x00\x01");
    let mut writer = Writer::with_boundary("X".into());
    writer.field("model", b"m");
    writer.file("image", file);
    let (out, content_type) = writer.finish();
    assert_eq!(content_type, "multipart/form-data; boundary=X");
    assert_eq!(
        out,
        b"--X\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nm\r\n--X\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n\x00\x01\r\n--X--\r\n"
    );
}

#[test]
fn boundary_prefix_inside_body_is_data_and_final_delimiter_is_strict() {
    let body =
        b"--b\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x\"\r\n\r\nA\r\n--bXYZ\r\nB\r\n--b--\r\n";
    assert_eq!(form(body).unwrap().files("image")[0].body, b"A\r\n--bXYZ\r\nB");
    let bad_final = b"--b\r\nContent-Disposition: form-data; name=\"p\"\r\n\r\nv\r\n--b--garbage\r\n";
    assert!(form(bad_final).is_err());
    let lf_only = b"--b\nContent-Disposition: form-data; name=\"p\"\n\nv\n--b--\n";
    assert_eq!(form(lf_only).unwrap().value("p"), "v");
}

#[test]
fn header_names_with_spaces_are_kept_and_controls_rejected() {
    let body =
        b"--b\r\nContent-Disposition: form-data; name=\"image\"; filename=\"x\"\r\nX Note: ok\r\n\r\nx\r\n--b--\r\n";
    let parsed = form(body).unwrap();
    let part = &parsed.files("image")[0];
    assert!(part.headers.contains(&("X Note".into(), b"ok".to_vec())));
    let bad = b"--b\r\nContent-Disposition: form-data; name=\"p\"\r\nX-A: a\x01\r\n\r\nx\r\n--b--\r\n";
    assert!(form(bad).is_err());
}

#[test]
fn filename_can_split_a_character_between_parts() {
    let split = b"--b\r\nContent-Disposition: form-data; name=\"image\"; filename*0*=utf-8''%C3; filename*1*=%A9.png\r\n\r\nx\r\n--b--\r\n";
    assert_eq!(form(split).unwrap().files("image")[0].filename, "\u{e9}.png");
}

/// Go 1.26.4 `ReadForm` errors (v8.0.35's release toolchain quotes header lines).
#[test]
fn header_errors_read_as_go_prints_them() {
    let cases: [(&[u8], &str); 5] = [
        (
            b"--b\r\n X: y\r\n\r\nv\r\n--b--\r\n",
            r#"malformed MIME header initial line: " X: y""#,
        ),
        (
            b"--b\r\nNoColon\r\n\r\nv\r\n--b--\r\n",
            r#"malformed MIME header: missing colon: "NoColon""#,
        ),
        (
            b"--b\r\nX: a\x01\xff\xc3\xa9\r\n\r\nv\r\n--b--\r\n",
            "malformed MIME header line: \"X: a\\x01\\xff\u{e9}\"",
        ),
        (
            b"--b\r\nBad(Key): x\r\n\r\nv\r\n--b--\r\n",
            r#"malformed MIME header line: "Bad(Key): x""#,
        ),
        (
            b"--b\r\n\r\nv\r\n--b\r\njunk\r\n",
            r#"malformed MIME header: missing colon: "junk""#,
        ),
    ];
    for (body, want) in cases {
        assert_eq!(
            form(body).err().as_deref(),
            Some(want),
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

/// `tests/fixtures/multipart_form_go.json`: Go 1.26.4 `ReadForm` on header, line and
/// boundary edge cases.
#[test]
fn reads_forms_as_go_does() {
    use base64::Engine;
    use serde_json::{Map, Value, json};
    let doc: Value = serde_json::from_str(include_str!("../tests/fixtures/multipart_form_go.json")).unwrap();
    let b64 = |b: &[u8]| json!(base64::engine::general_purpose::STANDARD.encode(b));
    let mut checked = 0;
    for case in doc["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let body = base64::engine::general_purpose::STANDARD
            .decode(case["body"].as_str().unwrap())
            .unwrap();
        let boundary = case.get("boundary").and_then(Value::as_str).unwrap_or("b");
        let got = match read_form(&body, boundary) {
            Err(e) => json!({ "error": e }),
            Ok(form) => {
                let values: Map<String, Value> = form
                    .values
                    .iter()
                    .map(|(k, vs)| (k.clone(), vs.iter().map(|v| b64(v)).collect()))
                    .collect();
                let files: Map<String, Value> = form
                    .files
                    .iter()
                    .map(|(k, parts)| {
                        let parts = parts.iter().map(|p| {
                            let mut header = Map::new();
                            for (n, v) in &p.headers {
                                let list = header.entry(n.clone()).or_insert_with(|| json!([]));
                                list.as_array_mut().unwrap().push(b64(v));
                            }
                            json!({ "filename": p.filename, "header": header, "body": b64(&p.body) })
                        });
                        (k.clone(), parts.collect())
                    })
                    .collect();
                json!({ "values": values, "files": files })
            }
        };
        let want = match case.get("error") {
            Some(e) => json!({ "error": e }),
            // Go omits an empty map.
            None => json!({
                "values": case.get("values").cloned().unwrap_or(json!({})),
                "files": case.get("files").cloned().unwrap_or(json!({})),
            }),
        };
        assert_eq!(got, want, "{name}");
        checked += 1;
    }
    assert_eq!(checked, 65);
}

#[test]
fn rfc2231_filename_makes_a_file_part() {
    let body = b"--b\r\nContent-Disposition: form-data; name=\"image\"; filename*=utf-8''dir%2F%C3%A9.png\r\n\r\nx\r\n--b--\r\n";
    let form = form(body).unwrap();
    assert_eq!(form.files("image")[0].filename, "\u{e9}.png");
    assert!(form.values.is_empty());
}

#[test]
fn media_type_rules() {
    assert_eq!(
        boundary("multipart/form-data; boundary=\"a b\""),
        Some(Ok("a b".into()))
    );
    assert_eq!(
        boundary("multipart/form-data"),
        Some(Err("multipart boundary is missing".into()))
    );
    assert_eq!(boundary("multipart/form-data; boundary=b;"), Some(Ok("b".into())));
    assert_eq!(boundary("multipart/form-data; boundary="), None, "bad parameter");
    assert_eq!(boundary("application/json"), None);
}

#[test]
fn forms_past_the_part_and_header_limits_are_refused() {
    let too_large = Some("multipart: message too large");
    let part = "--b\r\nContent-Disposition: form-data; name=\"p\"\r\n\r\nv\r\n";
    let parts = |count: usize| format!("{}--b--\r\n", part.repeat(count));
    assert_eq!(form(parts(MAX_PARTS).as_bytes()).unwrap().values[0].1.len(), MAX_PARTS);
    assert_eq!(form(parts(MAX_PARTS + 1).as_bytes()).err().as_deref(), too_large);

    let block = |headers: &str| format!("--b\r\n{headers}\r\n\r\nv\r\n--b--\r\n");
    let fields = |count: usize| block(&vec!["X: y"; count].join("\r\n"));
    assert!(form(fields(MAX_PART_HEADERS).as_bytes()).is_ok());
    assert_eq!(
        form(fields(MAX_PART_HEADERS + 1).as_bytes()).err().as_deref(),
        too_large
    );
    let long = "a".repeat(MAX_PART_HEADER_BYTES);
    // One long line, one folded over many lines or over one long line, and one an error
    // would otherwise quote.
    for headers in [
        format!("X: {long}"),
        format!("X: y{}", "\r\n a".repeat(1 << 16)),
        format!("X: y\r\n {long}"),
        long,
    ] {
        assert_eq!(form(block(&headers).as_bytes()).err().as_deref(), too_large);
    }
    // An unterminated line of whole read buffers is dropped, which would end the form.
    let unterminated = format!("--b\r\n{}", "a".repeat(17 * 4096));
    assert_eq!(form(unterminated.as_bytes()).err().as_deref(), too_large);
}

#[test]
fn preamble_lines_do_not_copy_a_long_boundary() {
    // Copying the boundary for each of these lines would move 100 GB.
    let body = "\n".repeat(1 << 20);
    let got = read_form(body.as_bytes(), &"b".repeat(100_000));
    assert_eq!(got.err().as_deref(), Some("multipart: NextPart: EOF"));
}

/// Deterministic fuzz over boundary-shaped fragments: never panics, and any
/// file returned has a non-empty base name.
#[test]
fn hostile_bodies_never_panic() {
    const PIECES: &[&[u8]] = &[
        b"--b",
        b"--",
        b"\r\n",
        b"\n",
        b"\r",
        b" ",
        b"\t",
        b"-",
        b"b",
        b"{}",
        b"Content-Disposition: form-data; name=\"f\"; filename=\"x.json\"",
        b"Content-Disposition: form-data; name=f",
        b"X:",
        b":",
        b"\x7f",
        b"\xff",
    ];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..20_000 {
        let mut body = Vec::new();
        for _ in 0..(next() % 24) {
            body.extend_from_slice(PIECES[(next() % PIECES.len() as u64) as usize]);
        }
        if let Ok(form) = read_form(&body, "b") {
            assert!(
                form.files
                    .iter()
                    .flat_map(|(_, files)| files)
                    .all(|f| !f.filename.is_empty() && !f.filename.contains('/'))
            );
        }
    }
}
