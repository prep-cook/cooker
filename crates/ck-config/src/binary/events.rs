//! The libyaml event stream of a document, and its plain scalars.

use super::*;

/// The document's node events, in order, without stream and document markers.
pub(super) enum Event {
    Scalar {
        anchor: Option<Vec<u8>>,
        tag: Option<Vec<u8>>,
        plain: bool,
        value: Vec<u8>,
    },
    Alias(Vec<u8>),
    Start {
        anchor: Option<Vec<u8>>,
        mapping: bool,
    },
    End,
}

/// Fails on a tagged node or a document start whose source contains `%00`: libyaml
/// cuts a tag at the NUL, so its tag would not be the one Go reads.
pub(super) fn events(text: &str) -> anyhow::Result<Vec<Event>> {
    events_with(text, None)
}

/// An untagged plain scalar of a text.
pub(crate) struct Plain {
    /// Its byte span in the text.
    pub(crate) span: std::ops::Range<usize>,
    pub(crate) value: Vec<u8>,
    /// Whether it is a mapping key.
    pub(crate) key: bool,
    /// Where its [`super::timestamp::TAG`] starts, when it has that tag.
    pub(crate) timestamp_tag: Option<usize>,
}

/// Each plain scalar of `text` that is untagged or has [`super::timestamp::TAG`].
pub(crate) fn plain_scalars(text: &str) -> anyhow::Result<Vec<Plain>> {
    let mut out = Vec::new();
    events_with(text, Some(&mut out))?;
    Ok(out)
}

/// [`events`], recording each untagged plain scalar in `plain`.
fn events_with(text: &str, mut plain: Option<&mut Vec<Plain>>) -> anyhow::Result<Vec<Event>> {
    let nul_escape = text.contains("%00");
    // libyaml with its encoding set reads a leading BOM as a character, indenting the
    // first line by one, so it is fed without it and its marks shifted past it.
    let bom = if text.starts_with('\u{feff}') { 3 } else { 0 };
    struct Parser(Box<MaybeUninit<unsafe_libyaml::yaml_parser_t>>);
    impl Drop for Parser {
        fn drop(&mut self) {
            // SAFETY: only built after a successful yaml_parser_initialize.
            unsafe { unsafe_libyaml::yaml_parser_delete(self.0.as_mut_ptr()) }
        }
    }
    fn bytes(ptr: *const u8) -> Option<Vec<u8>> {
        // SAFETY: libyaml's anchors and tags are NUL-terminated or null.
        (!ptr.is_null()).then(|| unsafe { CStr::from_ptr(ptr.cast()) }.to_bytes().to_vec())
    }
    let mut out = Vec::new();
    // Each open collection: whether it is a mapping, and its nodes so far.
    let mut open: Vec<(bool, usize)> = Vec::new();
    // SAFETY: the parser is boxed, so it does not move while libyaml holds pointers
    // into it; `text` outlives it; each event is deleted once its data is copied.
    unsafe {
        let mut raw = Box::new(MaybeUninit::<unsafe_libyaml::yaml_parser_t>::uninit());
        ensure!(
            !unsafe_libyaml::yaml_parser_initialize(raw.as_mut_ptr()).fail,
            "failed to start the YAML parser"
        );
        let mut parser = Parser(raw);
        let p = parser.0.as_mut_ptr();
        unsafe_libyaml::yaml_parser_set_encoding(p, unsafe_libyaml::YAML_UTF8_ENCODING);
        unsafe_libyaml::yaml_parser_set_input_string(p, text[bom..].as_ptr(), (text.len() - bom) as _);
        loop {
            let mut event = MaybeUninit::<unsafe_libyaml::yaml_event_t>::uninit();
            // serde_yaml_ng parsed the same text, so this does not fail.
            ensure!(
                !unsafe_libyaml::yaml_parser_parse(p, event.as_mut_ptr()).fail,
                "failed to parse config file"
            );
            let event = event.assume_init_mut();
            let kind = event.type_;
            if nul_escape {
                let tagged = match kind {
                    unsafe_libyaml::YAML_SCALAR_EVENT => !event.data.scalar.tag.is_null(),
                    unsafe_libyaml::YAML_SEQUENCE_START_EVENT => !event.data.sequence_start.tag.is_null(),
                    unsafe_libyaml::YAML_MAPPING_START_EVENT => !event.data.mapping_start.tag.is_null(),
                    // Its span holds the document's directives.
                    unsafe_libyaml::YAML_DOCUMENT_START_EVENT => true,
                    _ => false,
                };
                let (start, end) = (
                    event.start_mark.index as usize + bom,
                    event.end_mark.index as usize + bom,
                );
                let span = text.get(start..end);
                if tagged && span.is_none_or(|s| s.contains("%00")) {
                    unsafe_libyaml::yaml_event_delete(event);
                    bail!(UNSUPPORTED_TAG);
                }
            }
            let key = match kind {
                unsafe_libyaml::YAML_SCALAR_EVENT
                | unsafe_libyaml::YAML_ALIAS_EVENT
                | unsafe_libyaml::YAML_SEQUENCE_START_EVENT
                | unsafe_libyaml::YAML_MAPPING_START_EVENT => open.last_mut().is_some_and(|(mapping, nodes)| {
                    *nodes += 1;
                    *mapping && *nodes % 2 == 1
                }),
                _ => false,
            };
            match kind {
                unsafe_libyaml::YAML_SEQUENCE_START_EVENT => open.push((false, 0)),
                unsafe_libyaml::YAML_MAPPING_START_EVENT => open.push((true, 0)),
                unsafe_libyaml::YAML_SEQUENCE_END_EVENT | unsafe_libyaml::YAML_MAPPING_END_EVENT => {
                    open.pop();
                }
                _ => {}
            }
            let next = match kind {
                unsafe_libyaml::YAML_SCALAR_EVENT => {
                    let s = &event.data.scalar;
                    let value = std::slice::from_raw_parts(s.value, s.length as usize);
                    // The event's span starts at an anchor or tag, so the scalar is the
                    // source bytes that equal its value. One folded over lines
                    // (`2001-12-14\n  21:59:43`) is not its source: an untagged one starts
                    // at the event, or after its `&anchor` and the blanks, line breaks
                    // (NEL, LS and PS too, as libyaml reads them) and comments after it.
                    let end = event.end_mark.index as usize + bom;
                    let timestamp = bytes(s.tag).is_some_and(|t| t == super::timestamp::TAG.as_bytes());
                    let folded_start = || {
                        let anchor = bytes(s.anchor).map_or(0, |a| 1 + a.len());
                        let after = event.start_mark.index as usize + bom + anchor;
                        let rest = text.get(after..end)?;
                        let mut comment = false;
                        let skipped = rest
                            .char_indices()
                            .find(|&(_, c)| {
                                let line_break = matches!(c, '\r' | '\n' | '\u{85}' | '\u{2028}' | '\u{2029}');
                                if line_break {
                                    comment = false;
                                } else if c == '#' {
                                    comment = true;
                                }
                                !(comment || line_break || matches!(c, ' ' | '\t'))
                            })
                            .map(|(i, _)| i)?;
                        let first = after + skipped;
                        (text.as_bytes().get(first) == value.first()).then_some(first)
                    };
                    let span = end
                        .checked_sub(value.len())
                        .filter(|&start| text.as_bytes().get(start..end) == Some(value))
                        .or_else(|| s.tag.is_null().then(folded_start).flatten())
                        .map(|start| start..end);
                    if let Some(plain) = plain.as_deref_mut()
                        && s.style == unsafe_libyaml::YAML_PLAIN_SCALAR_STYLE
                        && (s.tag.is_null() || timestamp)
                        && let Some(span) = span
                    {
                        plain.push(Plain {
                            span,
                            value: value.to_vec(),
                            key,
                            timestamp_tag: timestamp.then_some(event.start_mark.index as usize + bom),
                        });
                    }
                    Some(Event::Scalar {
                        anchor: bytes(s.anchor),
                        tag: bytes(s.tag),
                        plain: s.style == unsafe_libyaml::YAML_PLAIN_SCALAR_STYLE,
                        value: std::slice::from_raw_parts(s.value, s.length as usize).to_vec(),
                    })
                }
                unsafe_libyaml::YAML_ALIAS_EVENT => bytes(event.data.alias.anchor).map(Event::Alias),
                unsafe_libyaml::YAML_SEQUENCE_START_EVENT => Some(Event::Start {
                    anchor: bytes(event.data.sequence_start.anchor),
                    mapping: false,
                }),
                unsafe_libyaml::YAML_MAPPING_START_EVENT => Some(Event::Start {
                    anchor: bytes(event.data.mapping_start.anchor),
                    mapping: true,
                }),
                unsafe_libyaml::YAML_SEQUENCE_END_EVENT | unsafe_libyaml::YAML_MAPPING_END_EVENT => Some(Event::End),
                _ => None,
            };
            unsafe_libyaml::yaml_event_delete(event);
            out.extend(next);
            if kind == unsafe_libyaml::YAML_STREAM_END_EVENT {
                return Ok(out);
            }
        }
    }
}
