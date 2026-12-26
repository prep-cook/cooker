//! A value that no request could use is refused when the configuration is read, with the
//! field's path and what it takes.

use crate::resources::{Fault, import_file, import_yaml};
use crate::{Config, ValidationPath};

/// The message and the pointer of the refusal of `text`.
fn refused(text: &str) -> (String, String) {
    let error = Config::parse(text).unwrap_err();
    let pointer = error
        .downcast_ref::<ValidationPath>()
        .expect("a pointer")
        .pointer
        .clone();
    (error.to_string(), pointer)
}

/// The code and pointer the API answers an import of `text` with.
fn api_fault(text: &str) -> (Option<&'static str>, Option<String>) {
    let fault: Fault = import_yaml(text, &[]).unwrap_err().downcast().expect("a fault");
    (fault.code, fault.pointer)
}

#[test]
fn an_unusable_proxy_url_is_refused_without_its_value() {
    for proxy in [
        "fake-secret.invalid:8080",
        "ftp://u:fake-secret@h",
        "http://fake-secret@:1",
    ] {
        let text = format!("requests: {{proxy-url: '{proxy}'}}\n");
        let (message, pointer) = refused(&text);
        assert_eq!(
            message,
            "requests.proxy-url must be empty, direct, none, or an http, https, socks5 or socks5h URL with a host"
        );
        assert_eq!(pointer, "/requests/proxy-url");
        assert_eq!(import_file(&text, &[]).unwrap_err().to_string(), message);
        assert_eq!(api_fault(&text), (Some("invalid_value"), Some("/proxy-url".to_owned())));
    }
    for proxy in ["", "direct", "none", "socks5h://u:p@127.0.0.1:1"] {
        Config::parse(&format!("requests: {{proxy-url: '{proxy}'}}\n")).unwrap();
    }
}

#[test]
fn a_repeated_client_key_is_refused_by_position() {
    let text = "access: {api-keys: [fake-first, '', fake-secret, ' fake-secret ']}\n";
    let (message, pointer) = refused(text);
    assert_eq!(
        message,
        "access.api-keys[3] repeats access.api-keys[2]; list each key once"
    );
    assert_eq!(pointer, "/access/api-keys/3");
    assert_eq!(import_file(text, &[]).unwrap_err().to_string(), message);
    let written = "access: {api-keys: [fake-secret, fake-secret]}\n";
    assert_eq!(api_fault(written), (Some("duplicate_key"), Some("/key".to_owned())));
    Config::parse("access: {api-keys: ['', ' ', fake-first, fake-second]}\n").unwrap();
}
