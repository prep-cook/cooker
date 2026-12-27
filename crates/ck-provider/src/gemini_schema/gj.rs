//! The JSON editor as the schema passes use it: a path segment of digits names a member,
//! so a property name can never size an array.

use super::split_path;
use crate::json;
use std::borrow::Cow;

pub use crate::json::*;

/// The setter reads a segment of digits as an array index and, where nothing is there yet,
/// pads an array with `null` up to it, so a property named `2000000000` would write
/// gigabytes. A leading `:` makes the segment a member name. The setter ignores it where
/// the value exists, so indexes into arrays still resolve.
pub fn member_path(path: &[u8]) -> Cow<'_, [u8]> {
    // Backslashes count as digits: the setter drops them before it reads the number.
    let index = |part: &[u8]| !part.is_empty() && part.iter().all(|&c| c.is_ascii_digit() || c == b'\\');
    if !path.split(|&c| c == b'.').any(index) || is_complex(path) {
        return Cow::Borrowed(path);
    }
    let mut marked = Vec::with_capacity(path.len() + 8);
    for (i, part) in split_path(path).into_iter().enumerate() {
        if i > 0 {
            marked.push(b'.');
        }
        if index(part) {
            marked.push(b':');
        }
        marked.extend_from_slice(part);
    }
    Cow::Owned(marked)
}

/// A path the setter takes as complex only replaces what it can read, so it needs no
/// mark, and a mark would hide the value from that read.
fn is_complex(path: &[u8]) -> bool {
    let mut i = 0;
    while i < path.len() {
        match path[i] {
            b'\\' => i += 1,
            b'|' | b'#' | b'@' | b'*' | b'?' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

pub fn set_str(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: impl AsRef<[u8]>) -> bool {
    json::set_str(out, &*member_path(path.as_path()), value)
}

pub fn set_raw(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), raw: impl AsRef<[u8]>) -> bool {
    json::set_raw(out, &*member_path(path.as_path()), raw)
}

pub fn set_bool(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: bool) -> bool {
    json::set_bool(out, &*member_path(path.as_path()), value)
}

pub fn set_strs<S: AsRef<[u8]>>(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), items: &[S]) -> bool {
    json::set_strs(out, &*member_path(path.as_path()), items)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digits_name_a_member_and_still_reach_an_array_element() {
        let mut doc = br#"{"a":[{"b":1}]}"#.to_vec();
        assert!(set_raw(&mut doc, "a.0.b", "2"));
        assert_eq!(doc, br#"{"a":[{"b":2}]}"#);
        assert!(set_raw(&mut doc, "c.5000000000", "3"));
        assert!(set_raw(&mut doc, "d.6000000000\\", "4"));
        assert_eq!(doc, br#"{"a":[{"b":2}],"c":{"5000000000":3},"d":{"6000000000":4}}"#);
    }
}
