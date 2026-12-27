//! The one reader of config text.

use std::collections::HashSet;
use std::ffi::CStr;
use std::mem::MaybeUninit;

use super::*;

const MERGE_NOT_MAPS: &str = "a << merge key in the config file takes a mapping or a list of mappings";
const TAG: &str = "a YAML tag in the config file is not supported";
const REPEATED_ANCHOR: &str = "a YAML anchor name is defined more than once in the config file";
const WIDE_INTEGER: &str = "a number in the config file is too large: put it in quotes if it is text";

/// A config text as values, with its merge keys expanded. A tag is refused: the values carry
/// no trace of `!!binary`, whose base64 text would stand in for the credential it encodes.
pub fn read_yaml(text: &str) -> anyhow::Result<Value> {
    // The parser takes a leading byte order mark for a part of the first key.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    check_yaml_events(text)?;
    let mut value = serde_yaml_ng::from_str(text).map_err(|error: serde_yaml_ng::Error| {
        // Only an integer past 64 bits has no type here. The parser's message shows it, and it
        // may be a credential of digits.
        if error.to_string().contains("invalid type") {
            anyhow::anyhow!(WIDE_INTEGER)
        } else {
            error.into()
        }
    })?;
    expand_merges(&mut value)?;
    Ok(value)
}

/// The deserializer drops binary tags and can bind aliases to the wrong node after an anchor is redefined.
fn check_yaml_events(text: &str) -> anyhow::Result<()> {
    let mut anchors = HashSet::new();
    let mut parser = MaybeUninit::<unsafe_libyaml::yaml_parser_t>::uninit();
    let mut event = MaybeUninit::<unsafe_libyaml::yaml_event_t>::uninit();
    let parser = parser.as_mut_ptr();
    let event = event.as_mut_ptr();
    // SAFETY: The parser stays at its initialized address and borrows text until deletion.
    // Each successful parse initializes an event; its kind identifies the active tag and anchor fields.
    unsafe {
        assert!(
            unsafe_libyaml::yaml_parser_initialize(parser).ok,
            "cannot initialize YAML parser"
        );
        unsafe_libyaml::yaml_parser_set_encoding(parser, unsafe_libyaml::YAML_UTF8_ENCODING);
        unsafe_libyaml::yaml_parser_set_input_string(parser, text.as_ptr(), text.len() as u64);
        let result = loop {
            if unsafe_libyaml::yaml_parser_parse(parser, event).fail {
                // Leave syntax diagnostics to the deserializer.
                break Ok(());
            }
            let kind = (*event).type_;
            let (tag, anchor) = match kind {
                unsafe_libyaml::YAML_SCALAR_EVENT => ((*event).data.scalar.tag, (*event).data.scalar.anchor),
                unsafe_libyaml::YAML_SEQUENCE_START_EVENT => {
                    ((*event).data.sequence_start.tag, (*event).data.sequence_start.anchor)
                }
                unsafe_libyaml::YAML_MAPPING_START_EVENT => {
                    ((*event).data.mapping_start.tag, (*event).data.mapping_start.anchor)
                }
                _ => (std::ptr::null_mut(), std::ptr::null_mut()),
            };
            let violation = if !tag.is_null() && CStr::from_ptr(tag.cast()) == c"tag:yaml.org,2002:binary" {
                Some(TAG)
            } else if !anchor.is_null() && !anchors.insert(CStr::from_ptr(anchor.cast()).to_owned()) {
                Some(REPEATED_ANCHOR)
            } else {
                None
            };
            let line = (*event).start_mark.line + 1;
            unsafe_libyaml::yaml_event_delete(event);
            if let Some(violation) = violation {
                break Err(anyhow::anyhow!("{violation} at line {line}"));
            }
            if kind == unsafe_libyaml::YAML_DOCUMENT_END_EVENT {
                anchors.clear();
            }
            if kind == unsafe_libyaml::YAML_STREAM_END_EVENT {
                break Ok(());
            }
        };
        unsafe_libyaml::yaml_parser_delete(parser);
        result
    }
}

/// Expands `<<` keys, nested ones first: a written key wins, then the earlier mapping. The
/// parser's own `apply_merge` leaves the `<<` of a merged mapping in place.
fn expand_merges(value: &mut Value) -> anyhow::Result<()> {
    match value {
        Value::Mapping(map) => {
            if map.keys().any(|key| matches!(key, Value::Tagged(_))) {
                bail!(TAG);
            }
            for (_, child) in map.iter_mut() {
                expand_merges(child)?;
            }
            let sources = match map.shift_remove("<<") {
                None => return Ok(()),
                Some(Value::Sequence(items)) => items,
                Some(one) => vec![one],
            };
            for source in sources {
                let Value::Mapping(source) = source else {
                    bail!(MERGE_NOT_MAPS);
                };
                for (key, item) in source {
                    map.entry(key).or_insert(item);
                }
            }
        }
        Value::Sequence(items) => items.iter_mut().try_for_each(expand_merges)?,
        Value::Tagged(_) => bail!(TAG),
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests;
