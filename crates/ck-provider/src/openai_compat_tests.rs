use serde_json::Value;

use super::*;

#[test]
fn provider_keys() {
    assert!(handles("openai-compatibility"));
    assert!(handles("openai-compatible-acme"));
    assert!(!handles("openai"));
    assert!(!handles("codex"));
}

#[test]
fn deepseek_uses_the_exact_host_or_a_model_prefix() {
    assert!(is_deepseek("https://api.deepseek.com:443/v1", "other-model"));
    assert!(is_deepseek("http://127.0.0.1:1", "deepseek-flash"));
    assert!(is_deepseek("http://127.0.0.1:1", "deepseek-v4-pro"));
    assert!(!is_deepseek("https://api.deepseek.com.example/v1", "other-model"));
    assert!(!is_deepseek("https://api.deepseek.com@other.example/v1", "other-model"));
    assert!(!is_deepseek("https://other.example/api.deepseek.com", "other-deepseek"));
}

fn b64(s: &Value) -> Vec<u8> {
    base64::engine::Engine::decode(&base64::engine::general_purpose::STANDARD, s.as_str().unwrap()).unwrap()
}

/// Go standard-library answers recorded by the generator (`vectors`).
#[test]
fn go_primitive_vectors() {
    use crate::gostr::trim_space;
    use crate::mime::{MediaType, parse_media_type};
    let fixture: Value = serde_json::from_str(include_str!("../tests/fixtures/openai_compat_go.json")).unwrap();
    let v = &fixture["vectors"];
    for case in v["json_valid"].as_array().unwrap() {
        let input = b64(&case[0]);
        assert_eq!(
            crate::json::std_valid(&input),
            case[1].as_bool().unwrap(),
            "json.Valid({:?})",
            String::from_utf8_lossy(&input[..input.len().min(40)])
        );
    }
    for case in v["gjson_int"].as_array().unwrap() {
        let raw = case[0].as_str().unwrap();
        assert_eq!(
            Some(gj::parse(raw.as_bytes()).int()),
            case[1].as_i64(),
            "gjson Int({raw})"
        );
    }
    for case in v["trim_space"].as_array().unwrap() {
        assert_eq!(trim_space(&b64(&case[0])), b64(&case[1]).as_slice());
    }
    for case in v["media_type"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let (media, error) = (case["media"].as_str().unwrap(), case["error"].as_str().unwrap());
        let want = if error.is_empty() {
            let params = case["params"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                .collect();
            MediaType::Ok(media.to_owned(), params)
        } else if media.is_empty() {
            match parse_media_type(input) {
                MediaType::Invalid(reason) => {
                    assert_eq!(reason, error, "mime.ParseMediaType({input:?})");
                    MediaType::Invalid(reason)
                }
                _ => MediaType::Invalid("<expected invalid>"),
            }
        } else {
            MediaType::BadParams(media.to_owned())
        };
        assert_eq!(parse_media_type(input), want, "mime.ParseMediaType({input:?})");
    }
}
