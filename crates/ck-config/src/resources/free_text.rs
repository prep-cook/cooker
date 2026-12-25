use std::borrow::Cow;

use serde_json::Value as Json;

use super::Resource;
use crate::sensitive;

/// The spec fields a person fills with a name of their own: they show in reads, model
/// lists and logs. `@id` is the id of a provider key.
fn named_field(name: &str) -> bool {
    matches!(
        name,
        "@id" | "name" | "alias" | "display-name" | "prefix" | "ref" | "service-name"
    )
}

/// Sections that hold data to send or to compare, whatever their keys are called.
fn data_section(name: &str) -> bool {
    matches!(
        name,
        "headers" | "header-defaults" | "params" | "match" | "not-match" | "overrides"
    )
}

fn collect<'a>(value: &'a Json, named: bool, at: &mut String, out: &mut Vec<(String, Cow<'a, str>)>) {
    let end = at.len();
    match value {
        Json::String(text) if named && sensitive::found(text) => out.push((at.clone(), text.into())),
        // A string field takes a number too, and it becomes its text.
        Json::Number(number) if named => {
            let text = number.to_string();
            if sensitive::found(&text) {
                out.push((at.clone(), text.into()));
            }
        }
        Json::Object(map) => {
            for (key, child) in map.iter().filter(|(key, _)| !data_section(key)) {
                at.push('/');
                at.push_str(&key.replace('~', "~0").replace('/', "~1"));
                collect(child, named_field(key), at, out);
                at.truncate(end);
            }
        }
        Json::Array(items) => {
            for (i, child) in items.iter().enumerate() {
                at.push_str(&format!("/{i}"));
                collect(child, false, at, out);
                at.truncate(end);
            }
        }
        _ => {}
    }
}

/// Each plain text of `r` that holds a secret or a card number, with the pointer to its
/// field: in the spec, then `/description`, then `/id`. Fields meant for secrets, URLs and
/// headers are not looked at.
pub fn sensitive_text(r: &Resource) -> Vec<(String, Cow<'_, str>)> {
    let mut out = Vec::new();
    collect(&r.spec, false, &mut String::new(), &mut out);
    for (pointer, text) in [("/description", &r.description), ("/id", &r.id)] {
        if sensitive::found(text) {
            out.push((pointer.to_owned(), text.into()));
        }
    }
    out
}
