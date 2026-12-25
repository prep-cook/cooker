//! Request log download by id.
use super::files::mod_nanos;
use super::serve::serve_log;
use super::shared::{Refusal, not_found};
use crate::management::api::Management;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

/// Go `parseLogMetadata`: `(prefix, time, seq)` of `<prefix>-<2006-01-02T150405>[_seq]-<id>.log`.
fn log_meta(name: &str) -> (String, Option<chrono::NaiveDateTime>, i64) {
    let base = name.rsplit_once('.').map_or(name, |(b, _)| b);
    let Some(hyphen) = base.rfind('-').filter(|i| *i > 0) else {
        return (base.to_owned(), None, 0);
    };
    let before_id = &base[..hyphen];
    let (mut seq, mut before_seq) = (0, before_id);
    if let Some(u) = before_id.rfind('_')
        && let Ok(n) = before_id[u + 1..].parse::<i64>()
    {
        seq = n;
        before_seq = &before_id[..u];
    }
    const TS: usize = 17;
    if before_seq.len() >= TS
        && before_seq.is_char_boundary(before_seq.len() - TS)
        && let Ok(t) = chrono::NaiveDateTime::parse_from_str(&before_seq[before_seq.len() - TS..], "%Y-%m-%dT%H%M%S")
    {
        let mut prefix = before_seq;
        if before_seq.len() > TS && before_seq.as_bytes()[before_seq.len() - TS - 1] == b'-' {
            prefix = &before_seq[..before_seq.len() - TS - 1];
        }
        return (prefix.to_owned(), Some(t), seq);
    }
    (before_seq.to_owned(), None, seq)
}

/// Go `logFileIsNewer`.
fn newer(cand: &str, cand_mod: i64, cur: &str, cur_mod: i64) -> bool {
    if cand_mod != cur_mod {
        return cand_mod > cur_mod;
    }
    let (cp, ct, cs) = log_meta(cand);
    let (up, ut, us) = log_meta(cur);
    if let (Some(ct), Some(ut)) = (ct, ut) {
        if ct != ut {
            return ct > ut;
        }
        if cp == up && cs != us {
            return cs > us;
        }
    }
    cand > cur
}

/// Go `GetRequestLogByID`: the newest `*-<last 8 of id>.log`.
pub(crate) fn request_file(state: &Management, id: &str) -> Result<Response, Refusal> {
    let id = id.trim().to_owned();
    if id.is_empty() {
        return Err(Refusal::path("missing request ID"));
    }
    if id.contains(['/', '\\']) {
        return Err(Refusal::path("invalid request ID"));
    }
    let owner = state.rt.observation.get().filter(|owner| owner.kept);
    let retained = match owner.map(|owner| owner.read(&id)) {
        Some(Ok(Some((name, data)))) => {
            let mut response = (StatusCode::OK, data).into_response();
            response
                .headers_mut()
                .insert(header::CONTENT_TYPE, HeaderValue::from_static("application/x-ndjson"));
            response.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")).unwrap(),
            );
            return Ok(response);
        }
        None | Some(Err(_)) => false,
        Some(Ok(None)) => true,
    };
    // An unavailable store is not an empty history: only a log file on disk still answers.
    let missing = |message: &str| {
        Err(if owner.is_none() {
            Refusal::not_kept()
        } else if retained {
            Refusal::missing(message)
        } else {
            Refusal::failed("request observation retention unavailable")
        })
    };
    let entries = match std::fs::read_dir(&state.log_dir) {
        Ok(e) => e,
        Err(e) if not_found(&e) => return missing("log directory not found"),
        Err(e) => return Err(Refusal::failed(format!("failed to list log directory: {e}"))),
    };
    let short = if id.len() > 8 && id.is_char_boundary(id.len() - 8) {
        &id[id.len() - 8..]
    } else {
        id.as_str()
    };
    let suffix = format!("-{short}.log");
    let mut names: Vec<(String, Option<i64>)> = entries
        .flatten()
        .filter(|e| !e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| {
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().ok().map(|m| mod_nanos(&m)),
            )
        })
        .filter(|(n, _)| !n.starts_with("obs1-") && !n.starts_with("error-obs1-") && n.ends_with(&suffix))
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));
    let mut matched: Option<(String, i64)> = None;
    for (name, modified) in names {
        match (&matched, modified) {
            (None, Some(m)) => matched = Some((name, m)),
            (None, None) => matched = Some((name, 0)),
            (Some(_), None) => {}
            (Some((cur, cur_mod)), Some(m)) => {
                if newer(&name, m, cur, *cur_mod) {
                    matched = Some((name, m));
                }
            }
        }
    }
    match matched {
        None => missing("log file not found for the given request ID"),
        Some((name, _)) => serve_log(&state.log_dir, &name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_log_names_order_like_go() {
        assert!(newer(
            "v1-2026-10-02T100000-abcdefgh.log",
            5,
            "v1-2026-10-02T090000-abcdefgh.log",
            5
        ));
        assert!(newer(
            "v1-2026-10-02T100000_2-abcdefgh.log",
            5,
            "v1-2026-10-02T100000_1-abcdefgh.log",
            5
        ));
        assert!(!newer("a-abcdefgh.log", 4, "b-abcdefgh.log", 5));
    }
}
