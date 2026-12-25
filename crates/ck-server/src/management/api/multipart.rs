//! Credential uploads as gin's `c.MultipartForm()` reads them: Go's
//! `mime.ParseMediaType`, `mime/multipart.Reader` and the `textproto` header rules,
//! applied to a body that is already fully in memory.
//!
//! ponytail: no quoted-printable part decoding and no header count or size limits.

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;

use crate::http::body_limit::Read;
use std::collections::{BTreeMap, HashMap};

/// A file field of the form.
pub(super) struct FilePart {
    /// `filepath.Base` of the part's `filename` parameter; never empty.
    pub filename: String,
    pub data: Vec<u8>,
}

pub(super) type Files = BTreeMap<String, Vec<FilePart>>;

mod media_type;
mod reader;

use media_type::parse_media_type;
use reader::Reader;

const NOT_MULTIPART: &str = "request Content-Type isn't multipart/form-data";
const MISSING_BOUNDARY: &str = "no multipart boundary param in Content-Type";
const TOO_LARGE: &str = "multipart: message too large";
const MAX_PARTS: usize = 1000;

/// gin `Context.ContentType`: the header up to the first space or `;`, unchanged.
pub(super) fn is_form(content_type: &str) -> bool {
    content_type.split([' ', ';']).next() == Some("multipart/form-data")
}

/// File parts grouped by sorted field name (gin's handler sorts `form.File` keys),
/// in body order within a field. Errors carry Go's text.
pub(super) fn form_files(content_type: &str, body: &[u8]) -> Result<Vec<FilePart>, String> {
    Ok(form(content_type, body)?.0.into_values().flatten().collect())
}

/// `Request.ParseMultipartForm`: file parts and value parts by field name, each in body
/// order.
pub(super) fn form(content_type: &str, body: &[u8]) -> Result<(Files, HashMap<String, Vec<String>>), String> {
    let mut hit_limit = false;
    read_form(content_type, body, &mut hit_limit, false)
}

/// A multipart body that could not be used: the read failed before the limit, or Go's
/// `ParseMultipartForm` error with its status (`413` for the limit error).
pub(crate) enum Failed {
    Read(BytesRejection),
    Form(u16, String),
}

/// The body for `ParseMultipartForm`. When `server.max-request-body-bytes` stopped the
/// read, Go has parsed the bytes before the limit: the form is those bytes when it ends
/// within them, else the limit error inside file data and, inside a part's headers,
/// usually the parse error of the truncated line.
pub(crate) fn body(read: Read, content_type: &str) -> Result<Bytes, Failed> {
    match read.body {
        Err(rejection) if crate::http::body_limit::is_too_large(&rejection) => {
            let mut hit_limit = false;
            match read_form(content_type, &read.prefix, &mut hit_limit, true) {
                Ok(_) => Ok(read.prefix),
                Err(e) => Err(Failed::Form(if hit_limit { 413 } else { 400 }, e)),
            }
        }
        body => body.map_err(Failed::Read),
    }
}

/// `limited`: the body ends in `http.MaxBytesError` rather than EOF; `hit_limit` is set
/// when the reader runs into it.
fn read_form(
    content_type: &str,
    body: &[u8],
    hit_limit: &mut bool,
    limited: bool,
) -> Result<(Files, HashMap<String, Vec<String>>), String> {
    let (media, params) = parse_media_type(content_type).map_err(|_| NOT_MULTIPART.to_owned())?;
    if media != "multipart/form-data" {
        return Err(NOT_MULTIPART.into());
    }
    let boundary = params.get("boundary").ok_or(MISSING_BOUNDARY)?;
    let mut reader = Reader {
        buf: body,
        pos: 0,
        nl: b"\r\n",
        dash_boundary: format!("--{boundary}").into_bytes(),
        parts_read: 0,
        limited,
        hit_limit,
        window: 0,
        over: false,
    };
    let mut files: Files = BTreeMap::new();
    let mut values: HashMap<String, Vec<String>> = HashMap::new();
    let mut parts = 0;
    while let Some(headers) = reader.next_part()? {
        parts += 1;
        if parts > MAX_PARTS {
            return Err(TOO_LARGE.into());
        }
        let (disposition, params) = headers
            .get("content-disposition")
            .and_then(|v| parse_media_type(v).ok())
            .unwrap_or_default();
        let name = if disposition == "form-data" {
            params.get("name").cloned().unwrap_or_default()
        } else {
            String::new()
        };
        if name.is_empty() {
            // Go skips the part; a truncated body surfaces at the next boundary scan.
            if reader.body().is_err() {
                reader.pos = reader.buf.len();
            }
            continue;
        }
        let data = reader.body()?;
        let filename = params.get("filename").map(String::as_str).unwrap_or_default();
        if !filename.is_empty() {
            files.entry(name).or_default().push(FilePart {
                filename: go_base(filename).to_owned(),
                data,
            });
        } else {
            values
                .entry(name)
                .or_default()
                .push(String::from_utf8_lossy(&data).into_owned());
        }
    }
    Ok((files, values))
}

/// Go `filepath.Base` on Unix.
pub(super) fn go_base(path: &str) -> &str {
    if path.is_empty() {
        return ".";
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const CT: &str = "multipart/form-data; boundary=b";

    #[test]
    fn reads_file_fields_sorted_by_field_and_skips_values() {
        let body = b"--b\r\nContent-Disposition: form-data; name=\"z\"; filename=\"dir/a.json\"\r\n\r\n{}\r\n--b\r\nContent-Disposition: form-data; name=\"f\"\r\n\r\nv\r\n--b\r\nContent-Disposition: form-data; name=\"c\"; filename=\"b.json\"\r\n\r\n[1]\r\n--b--\r\n";
        let files = form_files(CT, body).unwrap();
        let got: Vec<_> = files.iter().map(|f| (f.filename.as_str(), f.data.as_slice())).collect();
        // Field "c" sorts before field "z".
        assert_eq!(got, [("b.json", &b"[1]"[..]), ("a.json", &b"{}"[..])]);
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
            if let Ok(files) = form_files(CT, &body) {
                assert!(
                    files
                        .iter()
                        .all(|f| !f.filename.is_empty() && !f.filename.contains('/'))
                );
            }
        }
    }
}
