//! Management uploads sort file fields by name before applying them.

use ck_provider::mime::{MediaType, parse_media_type};
use ck_provider::multipart::{Form, read_form};

pub(super) struct FilePart {
    pub filename: String,
    pub data: Vec<u8>,
}

pub(super) fn is_form(content_type: &str) -> bool {
    content_type.split([' ', ';']).next() == Some("multipart/form-data")
}

pub(super) fn form(content_type: &str, body: &[u8]) -> Result<Form, String> {
    let MediaType::Ok(media, params) = parse_media_type(content_type) else {
        return Err("request Content-Type isn't multipart/form-data".into());
    };
    if media != "multipart/form-data" {
        return Err("request Content-Type isn't multipart/form-data".into());
    }
    let boundary = params
        .get("boundary")
        .ok_or("no multipart boundary param in Content-Type")?;
    read_form(body, boundary)
}

pub(super) fn form_files(content_type: &str, body: &[u8]) -> Result<Vec<FilePart>, String> {
    let mut form = form(content_type, body)?;
    form.files.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    Ok(form
        .files
        .into_iter()
        .flat_map(|(_, parts)| parts)
        .map(|part| FilePart {
            filename: part.filename,
            data: part.body,
        })
        .collect())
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
}
