//! URL citations of a Codex response as Chat annotations.

use super::*;

/// codexAnnotationResults: an array's items, or the value itself.
pub(super) fn annotation_results<'a>(value: Res<'a>) -> Vec<Res<'a>> {
    if !value.exists() {
        vec![]
    } else if value.is_array() {
        // Go collects with ForEach, which stops at a malformed element where Array() would not.
        let mut out = vec![];
        value.each(|_, item| {
            out.push(item);
            true
        });
        out
    } else {
        vec![value]
    }
}

/// codexAnnotationsFromEvent.
pub(super) fn event_annotations<'a>(event: &Res<'a>) -> Vec<Res<'a>> {
    let mut out = vec![];
    for path in ["annotation", "annotations", "part.annotations"] {
        out.extend(annotation_results(event.get(path)));
    }
    let item = event.get("item");
    if item.exists() {
        out.extend(annotation_results(item.get("annotations")));
        let content = item.get("content");
        if content.is_array() {
            for part in content.array() {
                out.extend(annotation_results(part.get("annotations")));
            }
        }
    }
    out
}

/// buildCodexURLCitations: `url_citation` annotations as Chat Completions citations,
/// their rune indexes shifted by `offset`. A citation already seen (same URL, or ID when
/// the URL is empty, and raw start; or same ID) is dropped.
pub(super) fn url_citations(annotations: &[Res<'_>], offset: i64, seen: &mut HashSet<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut out = vec![];
    for annotation in annotations {
        if annotation.get("type").bytes().as_ref() != b"url_citation" {
            continue;
        }
        let raw_start = annotation.get("start_index").int();
        let start = raw_start.wrapping_add(offset);
        let end = annotation.get("end_index").int().wrapping_add(offset);
        if start < 0 || end < start {
            continue;
        }
        let url = annotation.get("url").bytes();
        let id = annotation.get("id").bytes();
        let key_source: &[u8] = if url.is_empty() { &id } else { &url };
        let mut keys = vec![[key_source, b"\0", raw_start.to_string().as_bytes()].concat()];
        if !id.is_empty() {
            keys.push([&b"id\0"[..], &id].concat());
        }
        if keys.iter().any(|k| seen.contains(k)) {
            continue;
        }
        seen.extend(keys);
        let mut citation = br#"{"type":"url_citation","url":"","title":"","start_index":0,"end_index":0}"#.to_vec();
        gj::set_str(&mut citation, "url", &url);
        gj::set_str(&mut citation, "title", annotation.get("title").bytes());
        gj::set_int(&mut citation, "start_index", start);
        gj::set_int(&mut citation, "end_index", end);
        out.push(citation);
    }
    out
}
