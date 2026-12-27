//! Image edit form construction, encoding and invalid fields.

use super::*;
fn part(headers: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("--xyz\r\n{headers}\r\n\r\n").into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    out
}

pub(super) fn text(name: &str, value: &str) -> Vec<u8> {
    part(
        &format!("Content-Disposition: form-data; name=\"{name}\""),
        value.as_bytes(),
    )
}

pub(super) fn file(name: &str, filename: &str, mime: Option<&str>, data: &[u8]) -> Vec<u8> {
    let mut headers = format!("Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"");
    if let Some(mime) = mime {
        headers.push_str(&format!("\r\nContent-Type: {mime}"));
    }
    part(&headers, data)
}

pub(super) fn form(parts: &[Vec<u8>], destination: Destination<'_>) -> Result<Vec<u8>, u16> {
    let mut body = parts.concat();
    body.extend_from_slice(b"--xyz--\r\n");
    let parts = ck_provider::multipart::parts(&body, "xyz").map_err(|_| 400u16)?;
    let mut mapped = Mapped::new();
    let doc = ck_translate::images::multipart_edit(&mut mapped.writer, identity(Direction::Request), &parts)
        .map_err(|error| ck_provider::codec::images::RequestFailure::from(error).status())?
        .document;
    let encoded = ck_provider::codec::images::encode(&mut mapped.writer, &doc, destination).map_err(|e| e.status())?;
    Ok(bytes(&encoded))
}

#[test]
fn image_edit_forms_with_invalid_fields_are_client_errors() {
    let png = file("image", "a.png", Some("image/png"), &image(3));
    let cases: Vec<(&str, Vec<Vec<u8>>)> = vec![
        ("no prompt", vec![png.clone()]),
        ("no image", vec![text("prompt", "p")]),
        (
            "duplicate prompt",
            vec![text("prompt", "p"), text("prompt", "q"), png.clone()],
        ),
        (
            "n not a number",
            vec![text("prompt", "p"), text("n", "two"), png.clone()],
        ),
        (
            "images part",
            vec![
                text("prompt", "p"),
                text("images", r#"[{"image_url":"u"}]"#),
                png.clone(),
            ],
        ),
        (
            "n leading zero",
            vec![text("prompt", "p"), text("n", "02"), png.clone()],
        ),
        (
            "stream not a bool",
            vec![text("prompt", "p"), text("stream", "yes"), png.clone()],
        ),
        (
            "storage options as a form part",
            vec![
                text("prompt", "p"),
                text("storage_options", r#"{"bucket":"b"}"#),
                png.clone(),
            ],
        ),
        (
            "image without type",
            vec![text("prompt", "p"), file("image", "a.png", None, b"x")],
        ),
        (
            "prompt not utf-8",
            vec![
                part("Content-Disposition: form-data; name=\"prompt\"", &[0xff, 0xfe]),
                png.clone(),
            ],
        ),
        (
            "unknown part not utf-8",
            vec![
                text("prompt", "p"),
                part("Content-Disposition: form-data; name=\"x\"", &[0xc3]),
                png.clone(),
            ],
        ),
    ];
    for (label, parts) in cases {
        assert_eq!(form(&parts, Destination::OpenAi), Err(400), "{label}");
    }
}

#[test]
fn edit_limits_and_duplicate_headers() {
    let png = file("image", "a.png", Some("image/png"), b"abc");
    let mut parts = vec![text("prompt", "p"), png];
    parts.extend((0..63).map(|i| text(&format!("extra{i}"), "x")));
    assert_eq!(form(&parts, Destination::OpenAi), Err(413));
    for (extra, status) in [
        ("Content-Type: image/jpeg".to_string(), 400),
        ("Content-Disposition: form-data; name=other".to_string(), 400),
        ("X-Extra: ignored\r\n".repeat(32), 413),
        (format!("X-Extra: {}", "a".repeat(4096)), 413),
    ] {
        let image = part(
            &format!(
                "Content-Disposition: form-data; name=image; filename=a.png\r\nContent-Type: image/png\r\n{extra}"
            ),
            b"abc",
        );
        assert_eq!(form(&[text("prompt", "p"), image], Destination::OpenAi), Err(status));
    }
}

#[test]
fn mixed_image_names_keep_interleaved_order_and_wire_filenames() {
    let large = image(80_003);
    let parts = [
        text("prompt", "p"),
        file("image[]", "a.png", Some("image/png"), &large),
        file("image", "資料.png", Some("image/png"), b"second"),
        file("image[]", "a%22b.png", Some("image/png"), b"third"),
    ];
    let boundary = "b".repeat(32);
    let encoded = form(&parts, Destination::OpenAiForm(&boundary)).unwrap();
    let parsed = ck_provider::multipart::parts(&encoded, &boundary).unwrap();
    let images: Vec<_> = parsed.iter().filter(|part| part.name == "image[]").collect();
    assert_eq!(images.len(), 3);
    assert_eq!(images[0].body, large);
    assert_eq!(images[1].body, b"second");
    assert_eq!(images[1].filename, "資料.png");
    assert_eq!(images[2].body, b"third");
    assert_eq!(images[2].filename, "a%22b.png");
}
