//! Sending a log file as an attachment.
use super::shared::{Refusal, not_found};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use std::path::Path;

/// gin `FileAttachment` over `http.ServeFile` for a plain log file.
// ponytail: no Range or conditional requests (the dashboard downloads whole files).
fn attachment(path: &Path, name: &str) -> Result<Response, Refusal> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if not_found(&e) => return Err(Refusal::missing("log file not found")),
        Err(e) => return Err(Refusal::failed(format!("failed to read log file: {e}"))),
    };
    let disposition = if name.is_ascii() {
        format!(
            "attachment; filename=\"{}\"",
            name.replace('\\', "\\\\").replace('"', "\\\"")
        )
    } else {
        let encoded: String = url_query_escape(name);
        format!("attachment; filename*=UTF-8''{encoded}")
    };
    let modified = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
        })
        .unwrap_or_default();
    let content_type = content_type(name, &data);
    let mut response = (StatusCode::OK, data).into_response();
    let headers = response.headers_mut();
    for (name, value) in [
        (header::CONTENT_DISPOSITION, disposition),
        (header::CONTENT_TYPE, content_type),
        (header::ACCEPT_RANGES, "bytes".to_owned()),
        (header::LAST_MODIFIED, modified),
    ] {
        if let Ok(v) = HeaderValue::from_str(&value) {
            headers.insert(name, v);
        }
    }
    Ok(response)
}

/// net/http `ServeContent`'s type: `mime.TypeByExtension`, else sniffed.
fn content_type(name: &str, data: &[u8]) -> String {
    let ext = name.rfind('.').map_or("", |i| &name[i..]);
    if ext == ".log"
        && let Some(t) = system_log_type()
    {
        return t.clone();
    }
    // ponytail: Go's sniffer also recognises HTML, XML and binary signatures; log text
    // without binary bytes is text/plain, as there.
    let binary = data
        .iter()
        .take(512)
        .any(|&b| matches!(b, 0x00..=0x08 | 0x0B | 0x0E..=0x1A | 0x1C..=0x1F));
    if binary {
        "application/octet-stream"
    } else {
        "text/plain; charset=utf-8"
    }
    .to_owned()
}

/// Linux: `text/x-log`, the type the freedesktop database gives `.log`, without
/// reading the host's database, so the header does not depend on the image.
#[cfg(target_os = "linux")]
fn system_log_type() -> Option<&'static String> {
    static TYPE: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| "text/x-log; charset=utf-8".to_owned());
    Some(&TYPE)
}

/// Go `mime.TypeByExtension(".log")` elsewhere on Unix (no built-in entry): the first
/// freedesktop `globs2` database that exists (first entry wins), else the
/// `mime.types` files (last entry wins). `text/*` types gain `charset=utf-8`.
#[cfg(not(target_os = "linux"))]
fn system_log_type() -> Option<&'static String> {
    static TYPE: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    TYPE.get_or_init(|| {
        let with_charset = |t: &str| {
            if t.starts_with("text/") && !t.contains("charset=") {
                format!("{t}; charset=utf-8")
            } else {
                t.to_owned()
            }
        };
        for globs in ["/usr/local/share/mime/globs2", "/usr/share/mime/globs2"] {
            let Ok(text) = std::fs::read_to_string(globs) else {
                continue;
            };
            return text.lines().find_map(|line| {
                let fields: Vec<&str> = line.split(':').collect();
                (fields.len() >= 3 && !fields[0].is_empty() && !fields[0].starts_with('#') && fields[2] == "*.log")
                    .then(|| with_charset(fields[1]))
            });
        }
        let mut found = None;
        for types in [
            "/etc/mime.types",
            "/etc/apache2/mime.types",
            "/etc/apache/mime.types",
            "/etc/httpd/conf/mime.types",
        ] {
            let Ok(text) = std::fs::read_to_string(types) else {
                continue;
            };
            for line in text.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() <= 1 || fields[0].starts_with('#') {
                    continue;
                }
                if fields[1..]
                    .iter()
                    .take_while(|e| !e.starts_with('#'))
                    .any(|e| *e == "log")
                {
                    found = Some(with_charset(fields[0]));
                }
            }
        }
        found
    })
    .as_ref()
}

/// Go `url.QueryEscape`.
fn url_query_escape(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            b' ' => "+".to_owned(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

pub(super) fn serve_log(dir: &Path, name: &str) -> Result<Response, Refusal> {
    let Ok(dir) = std::path::absolute(dir) else {
        return Err(Refusal::failed("failed to resolve log directory"));
    };
    let path = dir.join(name);
    if path.parent() != Some(dir.as_path()) {
        return Err(Refusal::path("invalid log file path"));
    }
    match std::fs::metadata(&path) {
        Err(e) if not_found(&e) => Err(Refusal::missing("log file not found")),
        Err(e) => Err(Refusal::failed(format!("failed to read log file: {e}"))),
        Ok(m) if m.is_dir() => Err(Refusal::path("invalid log file")),
        Ok(_) => attachment(&path, name),
    }
}
