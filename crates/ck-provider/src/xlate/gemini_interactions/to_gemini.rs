//! The Interactions request as a Gemini request.

use super::*;

/// interactionsContentPartToGeminiPart.
pub(crate) fn content_part_to_gemini(part: &Res<'_>, thought: bool) -> Option<Vec<u8>> {
    let text = part.get("text");
    if text.exists() {
        return Some(text_part(&text.bytes(), thought));
    }
    for path in ["inline_data", "inlineData"] {
        let inline = part.get(path);
        if inline.exists() {
            return inline_data_part(&inline);
        }
    }
    match go_lower(trim_space(&part.get("type").bytes())).as_slice() {
        b"image" | b"audio" | b"video" | b"document" => {
            let mime = part.get("mime_type");
            if mime.exists() || part.get("mimeType").exists() {
                let mut mime_type = string(&mime);
                if mime_type.is_empty() {
                    mime_type = string(&part.get("mimeType"));
                }
                let data = string(&part.get("data"));
                if !data.is_empty() {
                    return quoted_inline_part(&mime_type, &data);
                }
            }
            // uri is the Interactions spelling of file_uri.
            let file_uri = first_trimmed(&[
                &part.get("file_uri").bytes(),
                &part.get("fileUri").bytes(),
                &part.get("uri").bytes(),
            ]);
            if !file_uri.is_empty() {
                let mut mime_type = string(&part.get("mime_type"));
                if mime_type.is_empty() {
                    mime_type = string(&part.get("mimeType"));
                }
                return file_data_part(&requoted(("mimeType", &mime_type), ("fileUri", &file_uri)));
            }
            let url = part.get("url");
            if url.exists() {
                return inline_part_from_data_url(&url.bytes());
            }
            None
        }
        b"image_url" => inline_part_from_data_url(&part.get("image_url.url").bytes()),
        b"input_audio" => quoted_inline_part(
            input_audio_mime(&part.get("input_audio.format").bytes()),
            &part.get("input_audio.data").bytes(),
        ),
        b"file" => {
            let filename = string(&part.get("file.filename"));
            let file_data = string(&part.get("file.file_data"));
            let (mime, data) = normalize_openai_file_data(&filename, b"", &file_data)?;
            quoted_inline_part(&mime, &data)
        }
        _ => None,
    }
}

/// interactionsNativeGeminiPart.
pub(super) fn native_part(part: &Res<'_>) -> Option<Vec<u8>> {
    if part.get("text").exists() || part.get("functionCall").exists() || part.get("functionResponse").exists() {
        return Some(part.raw.to_vec());
    }
    for (path, file) in [
        ("inlineData", false),
        ("fileData", true),
        ("inline_data", false),
        ("file_data", true),
    ] {
        let value = part.get(path);
        if value.exists() {
            return if file {
                file_data_part(&value)
            } else {
                inline_data_part(&value)
            };
        }
    }
    None
}

/// Parts of a content node plus `extra` (appendGeminiContentPart(s)); unchanged when
/// sjson rejects the edit.
pub(super) fn with_parts(content: &[u8], extra: &[Vec<u8>], reorder: bool) -> Vec<u8> {
    let mut parts: Vec<Vec<u8>> = gj::get(content, "parts")
        .array()
        .iter()
        .map(|p| p.raw.to_vec())
        .collect();
    parts.extend(extra.iter().cloned());
    if reorder {
        parts = reorder_user_parts(parts);
    }
    gj::try_set_raw(content, "parts", gj::join(&parts)).unwrap_or_else(|_| content.to_vec())
}

// ---------------------------------------------------------------------------------------
// Interactions request -> Gemini request

/// ConvertInteractionsRequestToGemini.
pub(crate) fn interactions_to_gemini(model: &str, raw: &[u8]) -> Result<Vec<u8>, crate::xlate::Error> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","contents":[]}"#.to_vec();
    if !model.is_empty() && root.get("model").exists() {
        gj::set_str(&mut out, "model", model);
    }
    copy_system_instruction(&mut out, &root);
    copy_generation_config(&mut out, &root);
    copy_response_modalities(&mut out, &root);
    copy_tools(&mut out, &root);
    copy_tool_choice(&mut out, &root);
    let tier = root.get("service_tier");
    if tier.kind == Kind::String {
        gj::set_str(&mut out, "service_tier", tier.bytes());
    }
    let (items, refused) = input_contents(&root.get("input"));
    gj::set_items(&mut out, "contents", &items);
    refused.map(|()| out)
}

/// copyInteractionsSystemInstruction.
pub(crate) fn copy_system_instruction(out: &mut Vec<u8>, root: &Res<'_>) {
    let sys = root.get("system_instruction");
    if !sys.exists() {
        return;
    }
    let text = sys.get("text");
    let text = if sys.kind == Kind::String {
        Some(sys.bytes())
    } else if text.exists() && !sys.get("parts").exists() {
        Some(text.bytes())
    } else {
        None
    };
    match text {
        Some(text) => {
            let mut instruction = br#"{"parts":[{"text":""}]}"#.to_vec();
            gj::set_str(&mut instruction, "parts.0.text", text);
            gj::set_raw(out, "systemInstruction", instruction);
        }
        None => {
            gj::set_raw(out, "systemInstruction", &sys.raw);
        }
    }
}

/// copyInteractionsGenerationConfig.
pub(crate) fn copy_generation_config(out: &mut Vec<u8>, root: &Res<'_>) {
    let cfg = root.get("generation_config");
    if cfg.exists() {
        gj::set_raw(out, "generationConfig", rename_keys(&cfg.raw, to_camel));
    } else {
        let cfg = root.get("generationConfig");
        if !cfg.exists() {
            return;
        }
        gj::set_raw(out, "generationConfig", &cfg.raw);
    }
    normalize_generation_config(out);
}

/// Moves `generationConfig.<from>` to `generationConfig.thinkingConfig.<to>`.
fn move_into_thinking_config(out: &mut Vec<u8>, from: &str, to: &str) {
    let value = gj::get(out, &format!("generationConfig.{from}"));
    if value.exists() {
        let raw = value.raw.into_owned();
        gj::set_raw(out, &format!("generationConfig.thinkingConfig.{to}"), raw);
        gj::delete(out, &format!("generationConfig.{from}"));
    }
}

/// normalizeInteractionsGenerationConfig.
fn normalize_generation_config(out: &mut Vec<u8>) {
    if gj::get(out, "generationConfig.toolChoice").exists() {
        gj::delete(out, "generationConfig.toolChoice");
    }
    move_into_thinking_config(out, "thinkingLevel", "thinkingLevel");
    move_into_thinking_config(out, "thinkingBudget", "thinkingBudget");
    move_into_thinking_config(out, "includeThoughts", "includeThoughts");
    let summaries = gj::get(out, "generationConfig.thinkingSummaries");
    if summaries.exists() {
        let include = (summaries.kind == Kind::String)
            .then(|| match go_lower(trim_space(&summaries.bytes())).as_slice() {
                b"auto" => Some(true),
                b"none" => Some(false),
                _ => None,
            })
            .flatten();
        if let Some(include) = include {
            gj::set_bool(out, "generationConfig.thinkingConfig.includeThoughts", include);
        }
        gj::delete(out, "generationConfig.thinkingSummaries");
    }
}

/// copyInteractionsResponseModalities.
pub(crate) fn copy_response_modalities(out: &mut Vec<u8>, root: &Res<'_>) {
    let mut mods = root.get("response_modalities");
    if !mods.exists() {
        mods = root.get("responseModalities");
    }
    if !mods.exists() || !mods.is_array() {
        return;
    }
    let mut modalities: Vec<&str> = vec![];
    mods.each(|_, m| {
        match go_lower(trim_space(&m.bytes())).as_slice() {
            b"text" => modalities.push("TEXT"),
            b"image" => modalities.push("IMAGE"),
            b"audio" => modalities.push("AUDIO"),
            _ => {}
        }
        true
    });
    if !modalities.is_empty() {
        gj::set_strs(out, "generationConfig.responseModalities", &modalities);
    }
}

/// copyInteractionsToolChoice.
fn copy_tool_choice(out: &mut Vec<u8>, root: &Res<'_>) {
    let choice = first_existing(
        root,
        &[
            "tool_choice",
            "generation_config.tool_choice",
            "generationConfig.toolChoice",
        ],
    );
    if !choice.exists() {
        return;
    }
    let mut allowed: Vec<Vec<u8>> = vec![];
    let mode = if choice.kind == Kind::String {
        match go_lower(trim_space(&choice.bytes())).as_slice() {
            b"none" => "NONE",
            b"auto" => "AUTO",
            b"required" | b"any" => "ANY",
            _ => "",
        }
    } else if choice.is_object() {
        let mut name_at = |path: &str| {
            let name = trim_space(&choice.get(path).bytes()).to_vec();
            if !name.is_empty() {
                allowed.push(name);
            }
        };
        match go_lower(trim_space(&choice.get("type").bytes())).as_slice() {
            b"none" => "NONE",
            b"auto" => "AUTO",
            b"required" | b"any" => "ANY",
            b"function" => {
                name_at("function.name");
                "ANY"
            }
            b"tool" => {
                name_at("name");
                "ANY"
            }
            _ => "",
        }
    } else {
        ""
    };
    if mode.is_empty() {
        return;
    }
    gj::set_str(out, "toolConfig.functionCallingConfig.mode", mode);
    if !allowed.is_empty() {
        gj::set_strs(out, "toolConfig.functionCallingConfig.allowedFunctionNames", &allowed);
    }
}

/// toCamelCase: `_` separators dropped and the byte after each uppercased (strings.ToUpper
/// of that single byte, so a non-ASCII lead byte becomes U+FFFD).
pub(super) fn to_camel(key: &[u8]) -> Vec<u8> {
    let mut parts = key.split(|&c| c == b'_');
    let mut out = parts.next().unwrap_or_default().to_vec();
    for part in parts {
        if part.is_empty() {
            continue;
        }
        out.extend_from_slice(&go_upper(&part[..1]));
        out.extend_from_slice(&part[1..]);
    }
    out
}

/// toSnakeCase: `_` before every ASCII capital after the first rune, then strings.ToLower
/// (ranging over the key turns invalid bytes into U+FFFD).
pub(super) fn to_snake(key: &[u8]) -> Vec<u8> {
    let mut snake = String::with_capacity(key.len() + 4);
    for (i, c) in go_runes(key).enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            snake.push('_');
        }
        snake.push(c);
    }
    go_lower(snake.as_bytes())
}

/// convertSnakeCaseKeysToCamelCase / convertCamelCaseKeysToSnakeCase: every object key
/// renamed, rebuilt with sjson sets on unescaped paths (arrays through `.-1` appends).
pub(super) fn rename_keys(raw: &[u8], rename: fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let root = gj::parse(raw);
    if !root.exists() {
        return raw.to_vec();
    }
    let mut out = b"{}".to_vec();
    copy_renamed(&mut out, b"", &root, rename);
    out
}

fn copy_renamed(out: &mut Vec<u8>, path: &[u8], node: &Res<'_>, rename: fn(&[u8]) -> Vec<u8>) {
    if node.is_object() {
        node.each(|key, value| {
            let mut child = path.to_vec();
            if !child.is_empty() {
                child.push(b'.');
            }
            child.extend_from_slice(&rename(&key.bytes()));
            copy_renamed(out, &child, &value, rename);
            true
        });
    } else if node.is_array() {
        let child = [path, b".-1"].concat();
        node.each(|_, value| {
            copy_renamed(out, &child, &value, rename);
            true
        });
    } else {
        gj::set_raw(out, path, &node.raw);
    }
}

/// A value `json.Marshal` writes the way the translators build them: `json.RawMessage`,
/// Go strings, `map[string]any` (sorted keys), slices, and decoded `any` values.
pub(super) enum Marshal {
    Raw(Vec<u8>),
    Str(Vec<u8>),
    Map(BTreeMap<Vec<u8>, Marshal>),
    List(Vec<Marshal>),
    Go(GoValue),
}

impl Marshal {
    pub(super) fn map<const N: usize>(entries: [(&str, Marshal); N]) -> Self {
        Self::Map(entries.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
    }

    /// `None` where Marshal fails (a RawMessage that is not valid JSON).
    fn marshal(&self, out: &mut Vec<u8>) -> Option<()> {
        match self {
            Self::Raw(raw) => {
                if !gj::std_valid(raw) {
                    return None;
                }
                out.extend_from_slice(&gj::compact(raw, true));
            }
            Self::Str(s) => gj::marshal_str(out, s, true),
            Self::Go(value) => out.extend_from_slice(&value.marshal()),
            Self::List(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    item.marshal(out)?;
                }
                out.push(b']');
            }
            Self::Map(map) => {
                out.push(b'{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    gj::marshal_str(out, key, true);
                    out.push(b':');
                    value.marshal(out)?;
                }
                out.push(b'}');
            }
        }
        Some(())
    }

    pub(super) fn insert(&mut self, key: &str, value: Marshal) {
        if let Self::Map(map) = self {
            map.insert(key.as_bytes().to_vec(), value);
        }
    }
}

/// `json.Marshal(entries)`, or the original tools when there are none or Marshal fails.
pub(super) fn set_marshaled_tools(out: &mut Vec<u8>, tools: &Res<'_>, entries: Vec<Marshal>) {
    let mut raw = vec![];
    if entries.is_empty() || Marshal::List(entries).marshal(&mut raw).is_none() {
        gj::set_raw(out, "tools", &tools.raw);
    } else {
        gj::set_raw(out, "tools", raw);
    }
}

/// `json.Unmarshal(raw, &map[string]any)` when it yields a non-nil map.
fn unmarshal_object(raw: &[u8]) -> Option<BTreeMap<String, GoValue>> {
    if !gj::std_valid(raw) {
        return None;
    }
    GoValue::parse_f64(raw)?.into_object().ok()
}

/// copyInteractionsTools.
fn copy_tools(out: &mut Vec<u8>, root: &Res<'_>) {
    let tools = root.get("tools");
    if !tools.exists() {
        return;
    }
    if !tools.is_array() {
        gj::set_raw(out, "tools", &tools.raw);
        return;
    }
    let mut entries = vec![];
    let mut native = false;
    tools.each(|_, tool| {
        if tool.get("functionDeclarations").exists() {
            native = true;
            return false;
        }
        let tool_type = tool.get("type").bytes().into_owned();
        let builtin = |snake: &str, camel: &str, key: &str| {
            let raw = [snake, camel]
                .iter()
                .map(|p| tool.get(*p))
                .find(|v| v.exists() && v.is_object())
                .map_or_else(|| b"{}".to_vec(), |v| v.raw.to_vec());
            Some(Marshal::map([(key, Marshal::Raw(raw))]))
        };
        let entry = match tool_type.as_slice() {
            b"url_context" => builtin("url_context", "urlContext", "urlContext"),
            b"code_execution" => builtin("code_execution", "codeExecution", "codeExecution"),
            b"google_search" | b"web_search" => builtin("google_search", "googleSearch", "googleSearch"),
            _ => {
                let decls = tool.get("function_declarations");
                let name = tool.get("name");
                if decls.exists() && decls.is_array() {
                    Some(Marshal::map([(
                        "functionDeclarations",
                        Marshal::Raw(decls.raw.to_vec()),
                    )]))
                } else if name.exists() {
                    let mut decl = Marshal::map([("name", Marshal::Str(name.bytes().into_owned()))]);
                    let description = tool.get("description");
                    if description.exists() {
                        decl.insert("description", Marshal::Str(description.bytes().into_owned()));
                    }
                    let params = tool.get("parameters");
                    if params.exists() {
                        decl.insert("parameters", Marshal::Raw(params.raw.to_vec()));
                    }
                    Some(Marshal::map([("functionDeclarations", Marshal::List(vec![decl]))]))
                } else {
                    unmarshal_object(&tool.raw).map(|mut map| {
                        if tool_type.is_empty() {
                            for (from, to) in [
                                ("url_context", "urlContext"),
                                ("code_execution", "codeExecution"),
                                ("google_search", "googleSearch"),
                                ("web_search", "googleSearch"),
                            ] {
                                if let Some(value) = map.remove(from) {
                                    map.insert(to.to_owned(), value);
                                }
                            }
                        }
                        Marshal::Go(GoValue::Object(map))
                    })
                }
            }
        };
        entries.extend(entry);
        true
    });
    if native {
        gj::set_raw(out, "tools", &tools.raw);
        return;
    }
    set_marshaled_tools(out, &tools, entries);
}
