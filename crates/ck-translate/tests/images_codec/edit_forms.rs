//! Image edit form construction, encoding and invalid fields.

use super::*;
use ck_provider::codec::{Capability, Operation, RequestIngress, RequestView};
use ck_translate::{
    images::from_form,
    multipart::{Boundary, Ingress as FormIngress, Limits},
};

struct Admit;
impl Capability for Admit {
    fn destination(&self) -> &'static str {
        "images-test"
    }
    fn admits(&self, operation: Operation) -> bool {
        operation == Operation::Media(Media::ImageEdit)
    }
    fn validate(&self, _: RequestView<'_>) -> ck_provider::codec::Result<()> {
        Ok(())
    }
}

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

/// The multipart body of an edit, read by the E1 ingress and then by `from_form`.
pub(super) fn form(parts: &[Vec<u8>], chunk: usize, destination: Destination<'_>) -> Result<Vec<u8>, u16> {
    let mut body = parts.concat();
    body.extend_from_slice(b"--xyz--\r\n");
    let mut mapped = Mapped::new();
    let limits = Limits {
        body_bytes: 1 << 20,
        part_bytes: 1 << 20,
        parts: 16,
    };
    let boundary = Boundary::new(&mut mapped.writer, "multipart/form-data; boundary=xyz").map_err(|_| 400u16)?;
    let mut ingress = FormIngress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Media(Media::ImageEdit),
        &boundary,
        limits,
    )
    .map_err(|_| 400u16)?;
    for piece in body.chunks(chunk) {
        ingress.advance(&mut mapped.writer, piece).map_err(|_| 400u16)?;
    }
    let ready = ingress.finish(&mut mapped.writer, &Admit).map_err(|_| 400u16)?;
    let view = ready.for_destination("images-test").map_err(|_| 400u16)?;
    let doc = from_form(&mut mapped.writer, view).map_err(|e| e.status())?;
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
        assert_eq!(form(&parts, 5, Destination::OpenAi), Err(400), "{label}");
    }
}
