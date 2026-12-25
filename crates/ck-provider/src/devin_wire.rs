//! Devin's Connect-RPC wire (helps/devin_wire.go): Connect envelopes, the
//! `GetChatMessageRequest` protobuf, response frame decoding, EOS trailers and the
//! UTF-8 split buffer, plus the system-prompt and tool-description sanitizers the
//! request builder applies (helps/cloak_obfuscate.go, translator/common/devin_tools.go).
//!
//! Protobuf is hand-encoded with Go `protowire` semantics: field order, wire types,
//! varint limits and the parse errors that decide whether a frame is skipped.
//! Text fields are bytes, as Go strings are: upstream bytes pass through unchanged.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use crate::exec::ExecError;
use bytes::{Bytes, BytesMut};
use ck_config::gostr::GoStr;
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use sha2::{Digest, Sha256};

mod envelope;
pub(crate) use envelope::{FrameError, FrameReader, device_fingerprint, sentry_trace, wrap_envelope};
mod request;
#[cfg(test)]
pub(crate) use request::next_turn_index;
pub(crate) use request::{ChatRequest, Image, Prompt, Tool, ToolCall, build_chat_request};
mod sanitize;
use sanitize::*;
pub(crate) use sanitize::{
    SensitiveWords, contains, is_codex_app_automation_update, sanitize_system_prompt, sanitize_tool_description,
};
mod response;
pub(crate) use response::{
    Frame, ToolCallDelta, Usage, Utf8Split, parse_dimension_groups, parse_frame, parse_trailer_error,
};
mod log;
pub(crate) use log::{ResponseLog, response_log_body};

pub(crate) const FLAG_COMPRESSED: u8 = 0x01;
pub(crate) const FLAG_END_STREAM: u8 = 0x02;
/// `DevinDefaultBaseURL`.
pub const DEFAULT_BASE_URL: &str = "https://server.codeium.com";
/// `DevinChatPath`.
pub const CHAT_PATH: &str = "/exa.api_server_pb.ApiServerService/GetChatMessage";
const CLIENT_NAME: &str = "chisel";
const CLIENT_VERSION: &str = "3000.10.21";
const FINGERPRINT_HEX_LEN: usize = 732;
/// `DevinDefaultMaxTokens`.
pub(crate) const DEFAULT_MAX_TOKENS: i64 = 128_000;
pub(crate) const MAX_FRAME: u32 = 16 * 1024 * 1024;
const MAX_DECOMPRESSED: usize = 64 * 1024 * 1024;
const MAX_SESSION_TURN_COUNTERS: usize = 5000;
const ZWSP: &str = "\u{200B}";

/// Go `protowire` encoding and decoding.
pub(crate) mod pb {
    /// `protowire.ParseError` messages.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Error {
        Truncated,
        FieldNumber,
        Overflow,
        Reserved,
        EndGroup,
        RecursionDepth,
    }

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self {
                Error::Truncated => "unexpected EOF",
                Error::FieldNumber => "invalid field number",
                Error::Overflow => "variable length integer overflow",
                Error::Reserved => "cannot parse reserved wire type",
                Error::EndGroup => "mismatching end group marker",
                Error::RecursionDepth => "exceeded maximum recursion depth",
            })
        }
    }

    pub(crate) const VARINT: u8 = 0;
    pub(crate) const FIXED64: u8 = 1;
    pub(crate) const BYTES: u8 = 2;
    pub(crate) const START_GROUP: u8 = 3;
    pub(crate) const END_GROUP: u8 = 4;
    pub(crate) const FIXED32: u8 = 5;

    pub(crate) fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    pub(crate) fn tag(out: &mut Vec<u8>, num: u32, wire: u8) {
        varint(out, (u64::from(num) << 3) | u64::from(wire));
    }

    pub(crate) fn bytes(out: &mut Vec<u8>, num: u32, value: &[u8]) {
        tag(out, num, BYTES);
        varint(out, value.len() as u64);
        out.extend_from_slice(value);
    }

    pub(crate) fn uint(out: &mut Vec<u8>, num: u32, value: u64) {
        tag(out, num, VARINT);
        varint(out, value);
    }

    pub(crate) fn fixed64(out: &mut Vec<u8>, num: u32, value: u64) {
        tag(out, num, FIXED64);
        out.extend_from_slice(&value.to_le_bytes());
    }

    /// `ConsumeVarint`.
    pub(crate) fn consume_varint(b: &[u8]) -> Result<(u64, usize), Error> {
        let mut v = 0u64;
        for i in 0..10 {
            let Some(&byte) = b.get(i) else {
                return Err(Error::Truncated);
            };
            if i == 9 {
                if byte >= 2 {
                    return Err(Error::Overflow);
                }
                return Ok((v | (u64::from(byte) << 63), 10));
            }
            v |= u64::from(byte & 0x7f) << (7 * i);
            if byte < 0x80 {
                return Ok((v, i + 1));
            }
        }
        unreachable!("the tenth byte always returns")
    }

    /// `ConsumeTag`: field number, wire type, length.
    pub(crate) fn consume_tag(b: &[u8]) -> Result<(i64, u8, usize), Error> {
        let (v, n) = consume_varint(b)?;
        if v >> 3 > i32::MAX as u64 {
            return Err(Error::FieldNumber);
        }
        let num = (v >> 3) as i64;
        if num < 1 {
            return Err(Error::FieldNumber);
        }
        Ok((num, (v & 7) as u8, n))
    }

    /// `ConsumeBytes`.
    pub(crate) fn consume_bytes(b: &[u8]) -> Result<(&[u8], usize), Error> {
        let (m, n) = consume_varint(b)?;
        let rest = &b[n..];
        if m > rest.len() as u64 {
            return Err(Error::Truncated);
        }
        Ok((&rest[..m as usize], n + m as usize))
    }

    pub(crate) fn consume_fixed32(b: &[u8]) -> Result<(u32, usize), Error> {
        let raw: [u8; 4] = b.get(..4).ok_or(Error::Truncated)?.try_into().expect("4 bytes");
        Ok((u32::from_le_bytes(raw), 4))
    }

    pub(crate) fn consume_fixed64(b: &[u8]) -> Result<(u64, usize), Error> {
        let raw: [u8; 8] = b.get(..8).ok_or(Error::Truncated)?.try_into().expect("8 bytes");
        Ok((u64::from_le_bytes(raw), 8))
    }

    fn consume_scalar(wire: u8, b: &[u8]) -> Result<usize, Error> {
        match wire {
            VARINT => consume_varint(b).map(|(_, n)| n),
            FIXED32 => consume_fixed32(b).map(|(_, n)| n),
            FIXED64 => consume_fixed64(b).map(|(_, n)| n),
            BYTES => consume_bytes(b).map(|(_, n)| n),
            END_GROUP => Err(Error::EndGroup),
            _ => Err(Error::Reserved),
        }
    }

    /// `ConsumeFieldValue`, groups included (iteratively, Go's recursion limit).
    pub(crate) fn consume_field_value(num: i64, wire: u8, b: &[u8]) -> Result<usize, Error> {
        if wire != START_GROUP {
            return consume_scalar(wire, b);
        }
        let mut open = vec![num];
        let mut pos = 0;
        loop {
            let (inner, inner_wire, n) = consume_tag(&b[pos..])?;
            pos += n;
            match inner_wire {
                END_GROUP => {
                    if open.last() != Some(&inner) {
                        return Err(Error::EndGroup);
                    }
                    open.pop();
                    if open.is_empty() {
                        return Ok(pos);
                    }
                }
                START_GROUP => {
                    if open.len() > 10_000 {
                        return Err(Error::RecursionDepth);
                    }
                    open.push(inner);
                }
                _ => pos += consume_scalar(inner_wire, &b[pos..])?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_match_protowire_limits() {
        let mut out = Vec::new();
        pb::varint(&mut out, u64::MAX);
        assert_eq!(out.len(), 10);
        assert_eq!(pb::consume_varint(&out), Ok((u64::MAX, 10)));
        let mut overflow = vec![0xff; 9];
        overflow.push(0x02);
        assert_eq!(pb::consume_varint(&overflow), Err(pb::Error::Overflow));
        assert_eq!(pb::consume_varint(&[0x80]), Err(pb::Error::Truncated));
        assert_eq!(pb::consume_tag(&[0x00]), Err(pb::Error::FieldNumber));
        // A nested group is skipped whole; a mismatched end marker is an error.
        let group = [0x1b, 0x08, 0x01, 0x23, 0x2b, 0x2c, 0x24, 0x1c];
        assert_eq!(pb::consume_field_value(3, pb::START_GROUP, &group[1..]), Ok(7));
        assert_eq!(
            pb::consume_field_value(3, pb::START_GROUP, &[0x08, 0x01, 0x24]),
            Err(pb::Error::EndGroup)
        );
    }

    #[test]
    fn trailers_decode_like_go_json() {
        // Go replaces a lone surrogate and invalid UTF-8 with U+FFFD instead of failing.
        let lone = br#"{"error":{"code":"unauthenticated","message":"\ud800x"}}"#;
        assert_eq!(
            parse_trailer_error(lone),
            Some((401, "devin upstream error (unauthenticated): \u{FFFD}x".into()))
        );
        let raw = b"{\"error\":{\"code\":\"internal\",\"message\":\"a\xffb\"}}";
        assert_eq!(
            parse_trailer_error(raw),
            Some((502, "devin upstream error (internal): a\u{FFFD}b".into()))
        );
        // A lone high surrogate does not consume the next escape (Go 1.26 decode.go;
        // checked with json.Unmarshal: "\uFFFDinternal error", so 502 not 400).
        let pair = br#"{"error":{"code":"invalid_argument","message":"\ud800\u0069nternal error"}}"#;
        assert_eq!(
            parse_trailer_error(pair),
            Some((
                502,
                "devin upstream error (invalid_argument): \u{FFFD}internal error".into()
            ))
        );
        // Case-insensitive field names; duplicates decode into the same struct.
        let folded = br#"{"ERROR":{"Code":"canceled"},"error":{"MESSAGE":"m"}}"#;
        assert_eq!(
            parse_trailer_error(folded),
            Some((499, "devin upstream error (canceled): m".into()))
        );
        // A type mismatch anywhere is an Unmarshal error: a clean end.
        assert_eq!(parse_trailer_error(br#"{"error":{"code":5,"message":"m"}}"#), None);
        assert_eq!(parse_trailer_error(br#"{"error":"x"}"#), None);
        assert_eq!(parse_trailer_error(br#"[1]"#), None);
        assert_eq!(
            parse_trailer_error(br#"{"error":{"code":"internal"},"error":null}"#),
            None
        );
    }

    #[test]
    fn turn_index_counts_per_session() {
        let id = "turn-index-unit-test-session";
        assert_eq!(next_turn_index(id), 0);
        assert_eq!(next_turn_index(id), 1);
        assert_eq!(next_turn_index(&format!(" {id} ")), 2, "trimmed like Go");
        assert_eq!(next_turn_index(""), 0);
    }
}
