use super::*;

fn form(body: &str) -> Vec<u8> {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        "application/x-www-form-urlencoded".parse().unwrap(),
    );
    create_request_from_form(&headers, None, body.as_bytes(), None).unwrap()
}

#[test]
fn a_form_lists_its_reference_images() {
    assert_eq!(
        form("model=sora-2&reference_image_urls=+a+,b%22,,c,"),
        br#"{"model":"sora-2","reference_image_urls":["a","b\"","c"]}"#
    );
    assert_eq!(form("reference_image_urls=a"), br#"{"reference_image_urls":["a"]}"#);
    assert_eq!(form("reference_image_urls=+,+"), b"{}");
}

#[test]
fn a_long_reference_list_stops_one_past_the_limit_and_is_refused() {
    let body = form(&format!("prompt=p&reference_image_urls={}", "a,".repeat(1 << 20)));
    assert_eq!(gj::get(&body, "reference_image_urls.#").int(), 8);
    assert_eq!(
        openai_create(&body, &Registry::default())
            .err()
            .map(|r| r.status().as_u16()),
        Some(400)
    );
}
