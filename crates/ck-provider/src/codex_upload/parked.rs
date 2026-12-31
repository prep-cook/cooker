//! An upload while the Codex rules edit it. `input` is nearly all of a long conversation, and
//! every lookup of another member that is absent or stands behind it walks past all of it, so
//! it is parked beside the request: a rule of the other members reads a few KB, a rule of the
//! items reads `input` alone, and only a rule that needs both puts it back.

use std::ops::Range;

use crate::json as gj;

/// What stands for `input` while it is parked: no rule takes a number for a list of items.
const PLACE: &[u8] = b"0";
const OPEN: &[u8] = br#"{"input":"#;

#[derive(Clone)]
pub(crate) struct Upload {
    /// The request; while `input` is parked, its value here is [`PLACE`].
    body: Vec<u8>,
    /// The parked value as a document of its own, `{"input":[…]}`.
    input: Option<Vec<u8>>,
}

/// Where the value of the first `input` member stands in the valid object `body`.
fn input_value(body: &[u8]) -> Option<Range<usize>> {
    let mut at = None;
    gj::object_members(body, |key, escaped, value| {
        let found = if escaped {
            gj::unescape(key) == b"input"
        } else {
            key == b"input"
        };
        if found {
            let start = value.as_ptr() as usize - body.as_ptr() as usize;
            at = Some(start..start + value.len());
        }
        !found
    });
    at
}

impl Upload {
    /// Parks the `input` array of `body`. Anything else stays whole, as does a body the
    /// member walk or the text rules cannot read.
    pub(crate) fn park(body: Vec<u8>) -> Self {
        let at = (gj::valid(&body) && std::str::from_utf8(&body).is_ok())
            .then(|| input_value(&body))
            .flatten()
            .filter(|at| body[at.start] == b'[');
        let Some(at) = at else {
            return Self { body, input: None };
        };
        let input = [OPEN, &body[at.clone()], b"}"].concat();
        let others = [&body[..at.start], PLACE, &body[at.end..]].concat();
        Self {
            body: others,
            input: Some(input),
        }
    }

    /// The request with `input` back at its place.
    pub(crate) fn join(self) -> Vec<u8> {
        let Self { mut body, input } = self;
        if let Some(input) = input {
            let at = input_value(&body).expect("a rule of the other members keeps `input`");
            let value = &input[OPEN.len()..input.len() - 1];
            body.reserve_exact(value.len());
            body.splice(at, value.iter().copied());
        }
        body
    }

    /// The request for reading members other than `input`.
    pub(crate) fn others(&self) -> &[u8] {
        &self.body
    }

    /// A document for reading `input`.
    pub(crate) fn input(&self) -> &[u8] {
        self.input.as_deref().unwrap_or(&self.body)
    }

    /// Applies a rule of the members other than `input`.
    pub(crate) fn top(&mut self, rule: impl FnOnce(Vec<u8>) -> Vec<u8>) {
        self.body = rule(std::mem::take(&mut self.body));
    }

    /// Applies a rule that reads and writes `input` alone.
    pub(crate) fn items(&mut self, rule: impl FnOnce(Vec<u8>) -> Vec<u8>) {
        match &mut self.input {
            Some(input) => *input = rule(std::mem::take(input)),
            None => self.top(rule),
        }
    }

    /// Applies a rule of the members that also reads or writes `input` when `whole`.
    pub(crate) fn whole_if(&mut self, whole: bool, rule: impl FnOnce(Vec<u8>) -> Vec<u8>) {
        let done: Result<(), std::convert::Infallible> = self.try_whole_if(whole, |body| Ok(rule(body)));
        let Ok(()) = done;
    }

    /// [`Upload::whole_if`] for a rule that can refuse the request, which then has no body.
    pub(crate) fn try_whole_if<E>(
        &mut self,
        whole: bool,
        rule: impl FnOnce(Vec<u8>) -> Result<Vec<u8>, E>,
    ) -> Result<(), E> {
        let parked = whole && self.input.is_some();
        let mut body = std::mem::take(&mut self.body);
        if parked {
            let input = self.input.take();
            body = Self { body, input }.join();
        }
        body = rule(body)?;
        *self = match parked {
            true => Self::park(body),
            false => Self {
                body,
                input: self.input.take(),
            },
        };
        Ok(())
    }

    /// Whether `text` occurs anywhere in the request.
    pub(crate) fn mentions(&self, text: &str) -> bool {
        let found = |body: &[u8]| memchr::memmem::find(body, text.as_bytes()).is_some();
        found(&self.body) || self.input.as_deref().is_some_and(found)
    }

    /// Whether the parked items hold one whose `type` is `wanted`, for a rule of the members
    /// that then needs `input`.
    pub(crate) fn parks_item(&self, wanted: impl Fn(&gj::Res<'_>) -> bool) -> bool {
        let Some(input) = &self.input else { return false };
        let mut found = false;
        gj::get(input, "input").each(|_, item| {
            found = wanted(&item.get("type"));
            !found
        });
        found
    }
}

/// Whether an item's `type` makes it one the thinking and SIWC rules read.
pub(crate) fn configuration_update(kind: &gj::Res<'_>) -> bool {
    *kind.bytes() == *b"configuration_update"
}

/// A rule of a text body as a rule of its bytes.
pub(crate) fn text(rule: impl FnOnce(String) -> String) -> impl FnOnce(Vec<u8>) -> Vec<u8> {
    |body| rule(utf8(body)).into_bytes()
}

pub(crate) fn utf8(body: Vec<u8>) -> String {
    String::from_utf8(body).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_input_is_parked_and_returns_to_its_place() {
        for body in [
            r#"{ "inpu\u0074" : [ 1 ] , "input":[2],"a":{"input":[3]}}"#,
            r#"{"a":"input","input":[]}"#,
            "{\"input\":[{}]}\n",
        ] {
            let parked = Upload::park(body.as_bytes().to_vec());
            assert!(parked.input.is_some(), "{body}");
            assert_eq!(parked.join(), body.as_bytes(), "{body}");
        }
        let parked = Upload::park(br#"{"a":{"input":[3]},"input":[1,2]}"#.to_vec());
        assert_eq!(parked.others(), br#"{"a":{"input":[3]},"input":0}"#);
        assert_eq!(parked.input(), br#"{"input":[1,2]}"#);
    }

    #[test]
    fn anything_but_a_valid_input_array_stays_whole() {
        for body in [
            r#"{"input":"text","a":[1]}"#,
            r#"{"input":null}"#,
            r#"{"a":1}"#,
            r#"{"input":"s","input":[1]}"#,
            r#"{"input":[1]"#,
        ] {
            let parked = Upload::park(body.as_bytes().to_vec());
            assert!(parked.input.is_none(), "{body}");
            assert_eq!(parked.join(), body.as_bytes(), "{body}");
        }
    }
}
