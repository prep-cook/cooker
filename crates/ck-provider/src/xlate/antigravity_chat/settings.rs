use crate::xlate::antigravity_support::gemini_gemini::set_stop_sequence_array;

use super::{CONFIG, Kind, gj, go_lower, trim_space};

pub(super) fn apply(out: &mut Vec<u8>, raw: &[u8]) {
    for (from, to) in [("temperature", "temperature"), ("top_p", "topP"), ("top_k", "topK")] {
        let v = gj::get(raw, from);
        if v.kind == Kind::Number {
            gj::set_f64(out, &format!("{CONFIG}.{to}"), v.num);
        }
    }
    let stop = gj::get(raw, "stop");
    if stop.kind == Kind::String {
        gj::set_strs(out, "request.generationConfig.stopSequences", &[stop.s]);
    } else {
        set_stop_sequence_array(out, &stop);
    }
    let max_tokens = gj::get(raw, "max_tokens");
    let max_completion = gj::get(raw, "max_completion_tokens");
    if max_tokens.kind == Kind::Number {
        gj::set_f64(out, "request.generationConfig.maxOutputTokens", max_tokens.num);
    } else if max_completion.kind == Kind::Number {
        gj::set_f64(out, "request.generationConfig.maxOutputTokens", max_completion.num);
    }
    let format = gj::get(raw, "response_format");
    if format.exists() {
        let kind = go_lower(trim_space(&format.get("type").bytes()));
        if kind == b"json_object" || kind == b"json_schema" {
            for key in [
                "responseSchema",
                "responseJsonSchema",
                "response_schema",
                "response_json_schema",
            ] {
                gj::delete(out, &format!("{CONFIG}.{key}"));
            }
            gj::set_str(out, "request.generationConfig.responseMimeType", "application/json");
            let schema = format.get("json_schema.schema");
            if kind == b"json_schema" && schema.exists() {
                gj::set_raw(out, "request.generationConfig.responseSchema", &schema.raw);
            }
        }
    }
    let n = gj::get(raw, "n");
    if n.kind == Kind::Number && n.int() > 1 {
        gj::set_int(out, "request.generationConfig.candidateCount", n.int());
    }
    let modalities = gj::get(raw, "modalities");
    if modalities.is_array() {
        let mods: Vec<&str> = modalities
            .array()
            .iter()
            .filter_map(|m| match go_lower(&m.bytes()).as_slice() {
                b"text" => Some("TEXT"),
                b"image" => Some("IMAGE"),
                _ => None,
            })
            .collect();
        if !mods.is_empty() {
            gj::set_strs(out, "request.generationConfig.responseModalities", &mods);
        }
    }
    let image_config = gj::get(raw, "image_config");
    if image_config.is_object() {
        for (from, to) in [("aspect_ratio", "aspectRatio"), ("image_size", "imageSize")] {
            let v = image_config.get(from);
            if v.kind == Kind::String {
                gj::set_str(out, &format!("{CONFIG}.imageConfig.{to}"), &v.s);
            }
        }
    }
}
