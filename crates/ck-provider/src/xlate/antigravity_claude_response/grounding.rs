//! Web-search grounding as Claude search results and cited text.

use super::*;
use crate::codec::{
    anthropic::search,
    encode::{Encoder, owned},
};

// ---------------------------------------------------------------------------------------
// Web search grounding (web_search.go)

/// shouldTranslateWebSearchGrounding: a typed web search tool in the client request and
/// Google Search in the upstream request.
pub(super) fn translates_grounding(original: &[u8], translated: &[u8]) -> bool {
    let tools = gj::get(translated, "request.tools");
    has_typed_web_search_tool(original)
        && tools.is_array()
        && tools.array().iter().any(|t| t.get("googleSearch").exists())
}

/// antigravityGroundingMetadata.
pub(super) fn grounding_metadata<'a>(root: &Res<'a>) -> Res<'a> {
    let gm = root.get("response.candidates.0.groundingMetadata");
    if gm.exists() {
        gm
    } else {
        root.get("candidates.0.groundingMetadata")
    }
}

/// antigravityTextContent.
pub(super) fn text_content(root: &Res<'_>) -> Vec<u8> {
    let mut parts = root.get("response.candidates.0.content.parts");
    if !parts.is_array() {
        parts = root.get("candidates.0.content.parts");
    }
    let mut text = vec![];
    if parts.is_array() {
        for part in parts.array() {
            let t = part.get("text");
            if t.exists() {
                text.extend_from_slice(&t.bytes());
            }
        }
    }
    text
}

fn search_query(gm: &Res<'_>) -> Vec<u8> {
    let queries = gm.get("webSearchQueries");
    if queries.is_array()
        && let Some(first) = queries.array().first()
    {
        return first.bytes().into_owned();
    }
    vec![]
}

/// webSearchResultsFromGrounding: one result per distinct web URI.
fn search_results(gm: &Res<'_>) -> Vec<u8> {
    let mut results = b"[]".to_vec();
    let chunks = gm.get("groundingChunks");
    if !chunks.is_array() {
        return results;
    }
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    for chunk in chunks.array() {
        let web = chunk.get("web");
        if !web.exists() {
            continue;
        }
        let uri = trim_space(&web.get("uri").bytes()).to_vec();
        if uri.is_empty() || !seen.insert(uri.clone()) {
            continue;
        }
        let title = web.get("title");
        let title = title.exists().then(|| gj::stringify(&title.bytes()));
        let url = gj::stringify(&uri);
        let result = owned(
            |e| {
                search::result(
                    e,
                    title
                        .as_ref()
                        .map(|title| move |e: &mut Encoder<'_, '_>| e.bytes(title)),
                    |e| e.bytes(&url),
                    None,
                )
            },
            |_| true,
        )
        .expect("result encodes to a vector")
        .expect("result admitted");
        gj::set_raw(&mut results, "-1", result);
    }
    results
}

struct Support {
    start: i64,
    end: i64,
    urls: Vec<Vec<u8>>,
    title: Vec<u8>,
}

/// parseWebSearchGroundingSupports.
fn supports(gm: &Res<'_>) -> Vec<Support> {
    let chunks = gm.get("groundingChunks");
    if !chunks.is_array() {
        return vec![];
    }
    let data: Vec<(Vec<u8>, Vec<u8>)> = chunks
        .array()
        .iter()
        .map(|chunk| {
            let web = chunk.get("web");
            if web.exists() {
                (
                    web.get("uri").bytes().into_owned(),
                    web.get("title").bytes().into_owned(),
                )
            } else {
                (vec![], vec![])
            }
        })
        .collect();
    let list = gm.get("groundingSupports");
    if !list.is_array() {
        return vec![];
    }
    let mut out = vec![];
    for support in list.array() {
        let segment = support.get("segment");
        if !segment.exists() {
            continue;
        }
        let mut parsed = Support {
            start: segment.get("startIndex").int(),
            end: segment.get("endIndex").int(),
            urls: vec![],
            title: vec![],
        };
        let indices = support.get("groundingChunkIndices");
        if indices.is_array() {
            for index in indices.array() {
                let i = index.int();
                if i < 0 || i >= data.len() as i64 {
                    continue;
                }
                let (url, title) = &data[i as usize];
                parsed.urls.push(url.clone());
                if parsed.title.is_empty() {
                    parsed.title = title.clone();
                }
            }
        }
        out.push(parsed);
    }
    out
}

/// One text block of the answer, with its citation (a marshaled map) when cited.
struct CitedBlock {
    pub(super) text: Vec<u8>,
    citation: Option<Vec<u8>>,
}

/// buildWebSearchCitedTextBlocks: the answer split at supported segments (byte offsets);
/// each cited segment carries its first source.
fn cited_blocks(text: &[u8], supports: &[Support]) -> Vec<CitedBlock> {
    let plain = |t: &[u8]| CitedBlock {
        text: t.to_vec(),
        citation: None,
    };
    if supports.is_empty() {
        return if text.is_empty() { vec![] } else { vec![plain(text)] };
    }
    let len = text.len() as i64;
    let slice = |start: i64, end: i64| &text[start.clamp(0, len) as usize..end.clamp(0, len) as usize];
    let mut blocks = vec![];
    let mut last_end = 0i64;
    for s in supports {
        if s.end <= last_end {
            continue;
        }
        if s.start > last_end {
            let end = s.start.min(len);
            if last_end < end {
                blocks.push(plain(slice(last_end, end)));
            }
        }
        let cited_start = s.start.max(last_end);
        let mut cited: &[u8] = b"";
        if cited_start < s.end {
            let (start, end) = (cited_start.min(len), s.end.min(len));
            if start < end {
                cited = slice(start, end);
            }
        }
        if !cited.is_empty() && !s.urls.is_empty() {
            let (cited_json, title, url) = (gj::quote(cited), gj::quote(&s.title), gj::quote(&s.urls[0]));
            let citation = owned(
                |e| {
                    search::location(
                        e,
                        |e| e.bytes(&cited_json),
                        |e| e.bytes(&title),
                        |e| e.bytes(&url),
                        None,
                    )
                },
                |_| true,
            )
            .expect("citation encodes to a vector")
            .expect("citation admitted");
            blocks.push(CitedBlock {
                text: cited.to_vec(),
                citation: Some(citation),
            });
        }
        last_end = last_end.max(s.end);
    }
    if last_end < len {
        blocks.push(plain(&text[last_end as usize..]));
    }
    blocks
}

pub(super) fn web_search_tool_use_id() -> Vec<u8> {
    format!("srvtoolu_{}", now_nanos()).into_bytes()
}

/// buildClaudeWebSearchContent.
pub(super) fn web_search_content(tool_use_id: &[u8], text: &[u8], gm: &Res<'_>) -> Vec<u8> {
    let mut content = b"[]".to_vec();
    let mut tool_use = br#"{"type":"server_tool_use","id":"","name":"web_search","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", tool_use_id);
    let query = search_query(gm);
    if !query.is_empty() {
        gj::set_str(&mut tool_use, "input.query", &query);
    }
    gj::set_raw(&mut content, "-1", tool_use);
    let mut result = br#"{"type":"web_search_tool_result","tool_use_id":"","content":[]}"#.to_vec();
    gj::set_str(&mut result, "tool_use_id", tool_use_id);
    gj::set_raw(&mut result, "content", search_results(gm));
    gj::set_raw(&mut content, "-1", result);
    for block in cited_blocks(text, &supports(gm)) {
        if block.text.is_empty() {
            continue;
        }
        let mut text_block = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut text_block, "text", &block.text);
        if let Some(citation) = &block.citation {
            gj::set_raw(&mut text_block, "citations", gj::join(&[citation]));
        }
        gj::set_raw(&mut content, "-1", text_block);
    }
    content
}

/// splitRunesForWebSearch: chunks of `size` runes (invalid bytes become U+FFFD).
fn split_runes(text: &[u8], size: usize) -> Vec<String> {
    let runes: Vec<char> = go_runes(text).collect();
    runes.chunks(size).map(|c| c.iter().collect()).collect()
}

/// appendClaudeWebSearchStreamBlocks: the server tool use, its results, then the cited
/// answer in 50-rune text deltas; returns the next block index.
pub(super) fn web_search_stream_blocks(out: &mut Vec<u8>, start: i64, id: &[u8], text: &[u8], gm: &Res<'_>) -> i64 {
    let mut index = start;
    let id = String::from_utf8_lossy(id);
    push_event(
        out,
        "content_block_start",
        format!(r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"server_tool_use","id":"{id}","name":"web_search","input":{{}}}}}}"#).as_bytes(),
    );
    let query = search_query(gm);
    if !query.is_empty() {
        let mut query_json = b"{}".to_vec();
        gj::set_str(&mut query_json, "query", &query);
        let mut delta = format!(r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"input_json_delta","partial_json":""}}}}"#).into_bytes();
        gj::set_str(&mut delta, "delta.partial_json", &query_json);
        push_event(out, "content_block_delta", &delta);
    }
    push_event(
        out,
        "content_block_stop",
        format!(r#"{{"type":"content_block_stop","index":{index}}}"#).as_bytes(),
    );
    index += 1;
    let mut result = format!(r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"web_search_tool_result","tool_use_id":"{id}","content":[]}}}}"#).into_bytes();
    gj::set_raw(&mut result, "content_block.content", search_results(gm));
    push_event(out, "content_block_start", &result);
    push_event(
        out,
        "content_block_stop",
        format!(r#"{{"type":"content_block_stop","index":{index}}}"#).as_bytes(),
    );
    index += 1;
    for block in cited_blocks(text, &supports(gm)) {
        if block.text.is_empty() {
            continue;
        }
        let start = if block.citation.is_some() {
            format!(
                r#"{{"type":"content_block_start","index":{index},"content_block":{{"citations":[],"type":"text","text":""}}}}"#
            )
        } else {
            format!(r#"{{"type":"content_block_start","index":{index},"content_block":{{"type":"text","text":""}}}}"#)
        };
        push_event(out, "content_block_start", start.as_bytes());
        if let Some(citation) = &block.citation {
            let delta = [
                format!(
                    r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"citations_delta","citation":"#
                )
                .as_bytes(),
                citation,
                b"}}",
            ]
            .concat();
            push_event(out, "content_block_delta", &delta);
        }
        for chunk in split_runes(&block.text, 50) {
            let mut delta = format!(
                r#"{{"type":"content_block_delta","index":{index},"delta":{{"type":"text_delta","text":""}}}}"#
            )
            .into_bytes();
            gj::set_str(&mut delta, "delta.text", chunk.as_bytes());
            push_event(out, "content_block_delta", &delta);
        }
        push_event(
            out,
            "content_block_stop",
            format!(r#"{{"type":"content_block_stop","index":{index}}}"#).as_bytes(),
        );
        index += 1;
    }
    index
}
