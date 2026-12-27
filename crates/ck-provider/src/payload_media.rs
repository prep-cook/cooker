//! Go's `helps/payload_media.go` (868e137): payload rules for image request bodies. A
//! multipart form is shown to the rules as JSON business values, with file parts as
//! `{filename, content_type, data}` (data in base64); the multipart framing stays opaque.

use std::collections::BTreeMap;

use crate::exec::ExecError;
use crate::json as gj;
use crate::mime::{self, MediaType};
use crate::payload::{self, Request, Rules};

use crate::multipart;
use crate::openai_compat::plain_err;

/// Rules see a form as JSON. Rebuild the form only if a rule changes that view.
pub(crate) fn apply(
    body: Vec<u8>,
    content_type: String,
    original_content_type: &str,
    rules: &Rules,
    request: Request<'_>,
) -> Result<(Vec<u8>, String), ExecError> {
    if !payload::may_edit(rules, &request) {
        return Ok((body, content_type));
    }
    let (view, form) = form_view(&body, &content_type).map_err(plain_err)?;
    let (original, _) = form_view(request.original, original_content_type).map_err(plain_err)?;
    let request = Request {
        original: &original,
        ..request
    };
    if !form {
        return Ok((payload::apply(rules, &request, view)?, content_type));
    }
    let out = payload::apply(rules, &request, view.clone())?;
    if out == view {
        return Ok((body, content_type));
    }
    // Go ranges over a map here, so its part order is random; document order is one of
    // the orders it produces.
    let mut writer = multipart::Writer::new();
    for (key, value) in gj::parse(&out).map() {
        let values = if value.is_array() { value.array() } else { vec![value] };
        for item in values {
            if item.is_object() && item.get("filename").exists() {
                let data = crate::signature::std_base64_decode(&item.get("data").bytes())
                    .map_err(|e| plain_err(format!("multipart payload {}: {e}", String::from_utf8_lossy(&key))))?;
                let filename = item.get("filename").bytes();
                let params = BTreeMap::from([("filename", &filename[..]), ("name", &key[..])]);
                let disposition = mime::format_media_type("form-data", &params).unwrap_or_default();
                let headers = [
                    ("Content-Disposition".to_owned(), disposition.into_bytes()),
                    ("Content-Type".to_owned(), item.get("content_type").bytes().into_owned()),
                ];
                writer.part(&headers, &data);
            } else {
                writer.field(&String::from_utf8_lossy(&key), &item.bytes());
            }
        }
    }
    Ok(writer.finish())
}

/// `mediaPayloadJSON`: JSON as it is, a `multipart/form-data` body as one JSON object
/// (`true`), anything else unchanged.
fn form_view(body: &[u8], content_type: &str) -> Result<(Vec<u8>, bool), String> {
    if gj::std_valid(body) {
        return Ok((body.to_vec(), false));
    }
    let MediaType::Ok(media, params) = mime::parse_media_type(content_type) else {
        return Ok((body.to_vec(), false));
    };
    if media != "multipart/form-data" {
        return Ok((body.to_vec(), false));
    }
    let parts = multipart::parts(body, params.get("boundary").map_or("", String::as_str))?;
    // json.Marshal of a map: keys sorted, a repeated name collects its values in order.
    let mut fields: BTreeMap<&[u8], Vec<Vec<u8>>> = BTreeMap::new();
    for part in &parts {
        let mut value = Vec::new();
        if part.filename.is_empty() {
            gj::marshal_str(&mut value, &part.body, true);
        } else {
            let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &part.body);
            value.extend_from_slice(b"{\"content_type\":");
            gj::marshal_str(&mut value, part.header("Content-Type").unwrap_or_default(), true);
            value.extend_from_slice(b",\"data\":");
            gj::marshal_str(&mut value, data.as_bytes(), true);
            value.extend_from_slice(b",\"filename\":");
            gj::marshal_str(&mut value, part.filename.as_bytes(), true);
            value.push(b'}');
        }
        fields.entry(part.name.as_bytes()).or_default().push(value);
    }
    let mut out = vec![b'{'];
    for (i, (key, values)) in fields.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        gj::marshal_str(&mut out, key, true);
        out.push(b':');
        match values.as_slice() {
            [one] => out.extend_from_slice(one),
            many => {
                out.push(b'[');
                out.extend_from_slice(&many.join(&b','));
                out.push(b']');
            }
        }
    }
    out.push(b'}');
    Ok((out, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use serde_json::Value;

    /// A form as Go's recorder lists it: each part's headers sorted, then its body in
    /// base64, the parts sorted (Go writes them in random order).
    fn parts(body: &[u8], content_type: &str) -> Vec<String> {
        let MediaType::Ok(media, params) = mime::parse_media_type(content_type) else {
            panic!("{content_type}");
        };
        assert_eq!(media, "multipart/form-data");
        let mut out: Vec<String> = multipart::parts(body, &params["boundary"])
            .unwrap()
            .iter()
            .map(|part| {
                let mut headers: Vec<String> = part
                    .headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {}\n", String::from_utf8_lossy(v)))
                    .collect();
                headers.sort();
                format!("{}\n{}", headers.concat(), STANDARD.encode(&part.body))
            })
            .collect();
        out.sort();
        out
    }

    /// Each repeated name's part bodies (base64) in the order they were written.
    fn order(body: &[u8], content_type: &str) -> BTreeMap<String, Vec<String>> {
        let MediaType::Ok(_, params) = mime::parse_media_type(content_type) else {
            panic!("{content_type}");
        };
        let mut order: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for part in multipart::parts(body, &params["boundary"]).unwrap() {
            order
                .entry(part.name.clone())
                .or_default()
                .push(STANDARD.encode(&part.body));
        }
        order.retain(|_, bodies| bodies.len() > 1);
        order
    }

    #[test]
    fn media_without_rules_reuses_prepared_form_but_runs_builtin_transforms() {
        let mut headers = http::HeaderMap::new();
        let request = |headers| Request {
            target_executor: "openai",
            model: "image",
            requested_model: "image",
            protocol: "openai",
            from_protocol: "openai",
            root: "",
            original: b"",
            request_path: "/v1/images/edits",
            headers,
        };
        let mut writer = multipart::Writer::new();
        writer.field("model", b"image");
        let (body, content_type) = writer.finish();
        let ptr = body.as_ptr();
        let (out, _) = apply(body, content_type, "", &Rules::default(), request(None)).unwrap();
        assert_eq!(out.as_ptr(), ptr);

        headers.insert(http::header::USER_AGENT, "codex".parse().unwrap());
        let mut rules = Rules::default();
        rules.image_generation = payload::ImageGeneration::All;
        let json = br#"{"tools":[{"type":"image_generation"},{"type":"function","name":"sleep","parameters":{"properties":{"duration_ms":{"type":"number"}}}}]}"#;
        let (out, _) = apply(
            json.to_vec(),
            "application/json".into(),
            "",
            &rules,
            request(Some(&headers)),
        )
        .unwrap();
        assert_eq!(&out, br#"{"tools":[{"type":"function","name":"sleep","parameters":{"properties":{"duration_ms":{"type":"integer"}}}}]}"#);
    }

    #[test]
    fn media_payload_rules_match_go() {
        let go: Value = serde_json::from_str(include_str!("../tests/fixtures/payload_media_go.json")).unwrap();
        for case in go["cases"].as_array().unwrap() {
            let name = case["name"].as_str().unwrap();
            let b64 = |k: &str| STANDARD.decode(case[k].as_str().unwrap()).unwrap();
            let (body, original) = (b64("body_b64"), b64("original_b64"));
            let content_type = case["content_type"].as_str().unwrap();
            if let Some(view) = case["view"].as_str() {
                assert_eq!(
                    String::from_utf8_lossy(&form_view(&body, content_type).unwrap().0),
                    view,
                    "{name}: view"
                );
            }
            let cfg = ck_config::Config::parse(case["config"].as_str().unwrap()).unwrap();
            let rules = crate::payload::Rules::of(&cfg);
            let mut headers = http::HeaderMap::new();
            headers.insert(http::header::CONTENT_TYPE, content_type.parse().unwrap());
            let request = Request {
                target_executor: "openai",
                model: "gpt-image-2",
                requested_model: "gpt-image-2",
                protocol: "openai",
                from_protocol: "",
                root: "",
                original: &original,
                request_path: "",
                headers: Some(&headers),
            };
            let got = apply(body.clone(), content_type.to_owned(), content_type, &rules, request);
            match (got, case["error"].as_str()) {
                (Err(e), Some(want)) => assert_eq!(e.body, want, "{name}"),
                (Err(e), None) => panic!("{name}: {e:?}"),
                (Ok(_), Some(want)) => panic!("{name}: expected {want}"),
                (Ok((out, out_type)), None) => {
                    if case["unchanged"] == true {
                        assert_eq!(out, body, "{name}");
                        assert_eq!(out_type, case["out_content_type"].as_str().unwrap(), "{name}");
                    } else if let Some(want) = case["out_b64"].as_str() {
                        assert_eq!(STANDARD.encode(&out), want, "{name}");
                        assert_eq!(out_type, case["out_content_type"].as_str().unwrap(), "{name}");
                    } else {
                        let want: Vec<String> = serde_json::from_value(case["out_parts"].clone()).unwrap();
                        assert_eq!(parts(&out, &out_type), want, "{name}");
                        let want: BTreeMap<String, Vec<String>> =
                            serde_json::from_value(case["out_order"].clone()).unwrap();
                        assert_eq!(order(&out, &out_type), want, "{name}: repeated order");
                    }
                }
            }
        }
    }
}
