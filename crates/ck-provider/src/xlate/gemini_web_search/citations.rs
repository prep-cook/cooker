//! Grounding metadata merging and URL citations.

use super::*;

fn blank(r: &Res<'_>) -> bool {
    !r.exists() || trim_space(&r.raw).is_empty()
}

/// MergeGroundingMetadata: merges one frame's grounding into the accumulated metadata,
/// deduplicating queries, chunks (by URI, else raw) and supports, and remapping
/// stream-wide chunk indices. Returns the merged document (`None`: nothing yet).
pub(crate) fn merge_grounding_metadata(existing: Option<&[u8]>, new: &Res<'_>) -> Option<Vec<u8>> {
    let existing_res = existing.map(gj::parse).unwrap_or_default();
    if blank(&existing_res) && blank(new) {
        return existing.map(<[u8]>::to_vec);
    }
    let existing_raw: Vec<u8> = if blank(&existing_res) {
        b"{}".to_vec()
    } else {
        existing_res.raw.to_vec()
    };
    let existing = gj::parse(&existing_raw);
    if blank(new) {
        return Some(existing_raw.clone());
    }
    let mut merged = existing_raw.clone();

    // 1. Queries.
    let new_queries = grounding_queries(new);
    if !new_queries.is_empty() {
        let mut seen = HashSet::new();
        let queries: Vec<Vec<u8>> = grounding_queries(&existing)
            .into_iter()
            .chain(new_queries)
            .filter(|q| seen.insert(q.clone()))
            .collect();
        gj::set_strs(&mut merged, "webSearchQueries", &queries);
    }

    // 2. Chunks with index remapping.
    let existing_chunks = existing.get("groundingChunks").array();
    let new_chunks = new.get("groundingChunks").array();
    let mut remap: BTreeMap<i64, i64> = BTreeMap::new();
    let saved = existing.get("_chunkIndexRemap");
    if saved.is_object() {
        for (key, value) in saved.map() {
            if let Some(old) = std::str::from_utf8(&key).ok().and_then(|k| k.parse::<i64>().ok()) {
                remap.insert(old, value.int());
            }
        }
    }
    let raw_count = existing.get("_rawChunkCount");
    let prev_raw_count = if raw_count.exists() {
        raw_count.int()
    } else {
        existing_chunks.len() as i64
    };
    if remap.is_empty() && !existing_chunks.is_empty() {
        for i in 0..existing_chunks.len() as i64 {
            remap.insert(i, i);
        }
    }
    let mut chunks_raw: Vec<Vec<u8>> = vec![];
    let mut by_uri: HashMap<Vec<u8>, i64> = HashMap::new();
    let mut by_raw: HashMap<Vec<u8>, i64> = HashMap::new();
    for (i, chunk) in existing_chunks.iter().enumerate() {
        chunks_raw.push(chunk.raw.to_vec());
        let uri = trim_space(&chunk.get("web.uri").bytes()).to_vec();
        if !uri.is_empty() {
            by_uri.entry(uri).or_insert(i as i64);
        }
        by_raw.insert(chunk.raw.to_vec(), i as i64);
    }
    for (i, chunk) in new_chunks.iter().enumerate() {
        let i = i as i64;
        let uri = trim_space(&chunk.get("web.uri").bytes()).to_vec();
        let title = trim_space(&chunk.get("web.title").bytes()).to_vec();
        let new_raw_idx = prev_raw_count + i;
        let known = if !uri.is_empty() {
            by_uri.get(&uri).copied()
        } else {
            by_raw.get(chunk.raw.as_ref()).copied()
        };
        if let Some(idx) = known {
            remap.insert(new_raw_idx, idx);
            if prev_raw_count == 0 {
                remap.insert(i, idx);
            }
            if !uri.is_empty() && !title.is_empty() {
                let slot = &mut chunks_raw[idx as usize];
                if trim_space(&gj::get(slot, "web.title").bytes()).is_empty() {
                    gj::set_str(slot, "web.title", &title);
                }
            }
            continue;
        }
        let idx = chunks_raw.len() as i64;
        chunks_raw.push(chunk.raw.to_vec());
        if !uri.is_empty() {
            by_uri.insert(uri, idx);
        }
        by_raw.insert(chunk.raw.to_vec(), idx);
        remap.insert(new_raw_idx, idx);
        if prev_raw_count == 0 {
            remap.insert(i, idx);
        }
    }
    if !chunks_raw.is_empty() {
        gj::set_raw(&mut merged, "groundingChunks", raw_array(&chunks_raw));
    }
    let total_raw_count = prev_raw_count + new_chunks.len() as i64;
    if !remap.is_empty() {
        let pairs: Vec<String> = remap.iter().map(|(k, v)| format!("\"{k}\":{v}")).collect();
        gj::set_raw(&mut merged, "_chunkIndexRemap", format!("{{{}}}", pairs.join(",")));
        gj::set_int(&mut merged, "_rawChunkCount", total_raw_count);
    }

    // 3. Supports with remapped chunk indices.
    let existing_count = existing_chunks.len() as i64;
    let mut seen_supports = HashSet::new();
    let mut supports_raw: Vec<Vec<u8>> = vec![];
    let mut add_supports = |supports: Vec<Res<'_>>, is_existing: bool| {
        for s in supports {
            let part_index = s.get("segment.partIndex").int();
            let start = s.get("segment.startIndex").int();
            let end = s.get("segment.endIndex").int();
            let original = s.get("groundingChunkIndices").array();
            let mut indices: Vec<i64> = vec![];
            let mut rewrite = false;
            for idx in &original {
                let old = idx.int();
                let mut target = old;
                if (!is_existing || existing_count == 0 || old >= existing_count)
                    && let Some(&t) = remap.get(&old)
                {
                    target = t;
                    rewrite |= t != old;
                }
                if !indices.contains(&target) {
                    indices.push(target);
                }
            }
            rewrite |= indices.len() != original.len();
            let mut sorted = indices.clone();
            sorted.sort_unstable();
            if !seen_supports.insert((part_index, start, end, sorted)) {
                continue;
            }
            let mut raw = s.raw.to_vec();
            if rewrite {
                let list: Vec<String> = indices.iter().map(i64::to_string).collect();
                gj::set_raw(&mut raw, "groundingChunkIndices", format!("[{}]", list.join(",")));
            }
            supports_raw.push(raw);
        }
    };
    add_supports(existing.get("groundingSupports").array(), true);
    add_supports(new.get("groundingSupports").array(), false);
    if !supports_raw.is_empty() {
        gj::set_raw(&mut merged, "groundingSupports", raw_array(&supports_raw));
    }

    // 4-5. Entry point and retrieval queries.
    let entry = new.get("searchEntryPoint");
    if entry.exists() {
        gj::set_raw(&mut merged, "searchEntryPoint", &entry.raw);
    }
    let retrieval = new.get("retrievalQueries");
    if retrieval.exists() && !existing.get("retrievalQueries").exists() {
        gj::set_raw(&mut merged, "retrievalQueries", &retrieval.raw);
    }
    Some(merged)
}

/// `"[" + strings.Join(raws, ",") + "]"`.
fn raw_array(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = vec![b'['];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(item);
    }
    out.push(b']');
    out
}

/// MergeCitationAnnotations: deduplicated by URL and offsets; a late citation replaces an
/// untitled one.
pub(crate) fn merge_citations(existing: &[Vec<u8>], late: &[Vec<u8>]) -> Vec<Vec<u8>> {
    if existing.is_empty() {
        return late.to_vec();
    }
    if late.is_empty() {
        return existing.to_vec();
    }
    let key = |a: &[u8]| {
        (
            gj::get(a, "url").bytes().into_owned(),
            gj::get(a, "start_index").int(),
            gj::get(a, "end_index").int(),
        )
    };
    let mut result: Vec<Vec<u8>> = vec![];
    let mut index: HashMap<(Vec<u8>, i64, i64), usize> = HashMap::new();
    for a in existing {
        index.entry(key(a)).or_insert_with(|| {
            result.push(a.clone());
            result.len() - 1
        });
    }
    for a in late {
        match index.get(&key(a)) {
            Some(&i) => {
                if gj::get(&result[i], "title").bytes().is_empty() && !gj::get(a, "title").bytes().is_empty() {
                    result[i] = a.clone();
                }
            }
            None => {
                index.insert(key(a), result.len());
                result.push(a.clone());
            }
        }
    }
    result
}

/// utf8.RuneCount of `text[..byte_offset]`, clamped.
fn rune_offset(text: &[u8], byte_offset: i64) -> i64 {
    if byte_offset <= 0 {
        return 0;
    }
    let end = (byte_offset as u64).min(text.len() as u64) as usize;
    go_runes(&text[..end]).count() as i64
}

/// GeminiPartMapping: where one Gemini part's text sits inside a Responses message.
#[derive(Clone, Debug, Default)]
pub(crate) struct PartMapping {
    pub part_index: i64,
    pub message_index: i64,
    pub start_rune: i64,
    pub text: Vec<u8>,
}

struct RuneRange {
    message: i64,
    start: i64,
    end: i64,
}

/// mapByteOffsetsToRuneRanges.
fn rune_ranges(mappings: &[PartMapping], start: i64, end: i64) -> Vec<RuneRange> {
    let start = start.max(0);
    if mappings.is_empty() || start >= end {
        return vec![];
    }
    let total: i64 = mappings.iter().map(|m| m.text.len() as i64).sum();
    if start >= total {
        return vec![];
    }
    let end = end.min(total);
    let mut ranges: Vec<RuneRange> = vec![];
    let mut cum = 0i64;
    for m in mappings {
        let (span_start, span_end) = (cum, cum + m.text.len() as i64);
        cum = span_end;
        let (lo, hi) = (start.max(span_start), end.min(span_end));
        if lo >= hi {
            continue;
        }
        let part_start = rune_offset(&m.text, lo - span_start);
        let part_end = rune_offset(&m.text, hi - span_start);
        if part_end <= part_start || part_start < 0 {
            continue;
        }
        let (s, e) = (m.start_rune + part_start, m.start_rune + part_end);
        match ranges.last_mut() {
            Some(last) if last.message == m.message_index && last.end == s => last.end = e,
            _ => ranges.push(RuneRange {
                message: m.message_index,
                start: s,
                end: e,
            }),
        }
    }
    ranges
}

/// BuildResponsesURLCitationsForMessages: url_citation annotations per message index,
/// with Gemini part byte offsets turned into message rune offsets. `None` without
/// supports or chunks (Go's nil map).
pub(crate) fn url_citations(
    gm: &Res<'_>,
    mappings: &[PartMapping],
    message_texts: &[Vec<u8>],
) -> Option<HashMap<i64, Vec<Vec<u8>>>> {
    let chunks = gm.get("groundingChunks").array();
    let supports = gm.get("groundingSupports").array();
    if supports.is_empty() || chunks.is_empty() {
        return None;
    }
    let mut coalesced: Vec<PartMapping> = vec![];
    for m in mappings {
        match coalesced.last_mut() {
            Some(last) if last.part_index == m.part_index && last.message_index == m.message_index => {
                last.text.extend_from_slice(&m.text)
            }
            _ => coalesced.push(m.clone()),
        }
    }
    let mut result: HashMap<i64, Vec<Vec<u8>>> = HashMap::new();
    let mut seen = HashSet::new();
    for support in supports {
        let segment = support.get("segment");
        let part = segment.get("partIndex");
        let start = segment.get("startIndex").int();
        let end = segment.get("endIndex").int();
        let ranges = if part.exists() {
            let part_index = part.int();
            let mut matching: Vec<PartMapping> = coalesced
                .iter()
                .filter(|m| m.part_index == part_index)
                .cloned()
                .collect();
            if matching.is_empty() && part_index == 0 && coalesced.len() == 1 {
                matching = coalesced.clone();
            }
            rune_ranges(&matching, start, end)
        } else if !coalesced.is_empty() {
            rune_ranges(&coalesced, start, end)
        } else if let Some(text) = message_texts.first() {
            let (s, e) = (rune_offset(text, start), rune_offset(text, end));
            if e > s && s >= 0 {
                vec![RuneRange {
                    message: 0,
                    start: s,
                    end: e,
                }]
            } else {
                vec![]
            }
        } else {
            vec![]
        };
        if ranges.is_empty() {
            continue;
        }
        for idx in support.get("groundingChunkIndices").array() {
            let idx = idx.int();
            if idx < 0 || idx >= chunks.len() as i64 {
                continue;
            }
            let chunk = &chunks[idx as usize];
            let uri = trim_space(&chunk.get("web.uri").bytes()).to_vec();
            let title = trim_space(&chunk.get("web.title").bytes()).to_vec();
            if uri.is_empty() {
                continue;
            }
            for r in &ranges {
                if !seen.insert((r.message, uri.clone(), r.start, r.end)) {
                    continue;
                }
                let mut cite = br#"{"type":"url_citation","url":"","title":"","start_index":0,"end_index":0}"#.to_vec();
                gj::set_str(&mut cite, "url", &uri);
                gj::set_str(&mut cite, "title", &title);
                gj::set_int(&mut cite, "start_index", r.start);
                gj::set_int(&mut cite, "end_index", r.end);
                result.entry(r.message).or_default().push(cite);
            }
        }
    }
    Some(result)
}
