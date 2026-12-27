//! The Antigravity reasoning replay ledger (antigravity_reasoning_replay.go).
//!
//! Gemini-family models reject a function-call history whose native thought signatures
//! or call identities a client dropped or rewrote. After each completed turn the
//! executor records the turn's signatures and native function calls (`Accumulator`,
//! committed into `crate::cache`'s replay cache per model and session). Before the
//! next request, `prepare` restores them into the matching parts of the history. A
//! signature finds its part by the part's text hash or, for legacy items, by position
//! under an unchanged context fingerprint. A native call is found by its ID, its
//! Claude-facing provenance ID, or its name and arguments.
// Items apply one after another to one index of the request, each rewriting only the
// parts it touches. Go's debug-level replay logs are not reproduced.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use crate::cache::{self, MAX_REPLAY_BYTES, MAX_REPLAY_ITEMS, ReplaySnapshot};
use crate::exec::{ExecRequest, ExecStream, Operation};
use crate::format::Format;
use crate::gostr::{GoStr, lower_bytes, trim_space};
use crate::json::{self as gj, AnyValue, GoValue, Kind, Res};
use crate::signature as sig;
use futures_util::StreamExt;
use http::HeaderMap;
use sha2::{Digest, Sha256};

use crate::antigravity_request as ag;

mod keys;
use keys::*;
mod scope;
pub(crate) use scope::Scope;
use scope::*;
mod index;
use index::*;
mod chain;
use chain::*;
mod edit;
use edit::*;
mod apply;
use apply::*;
pub(crate) use apply::{clear_on_invalid_signature, prepare};
mod accumulate;
pub(crate) use accumulate::{Accumulator, StreamCommit, observe_stream};

const BYPASS: &[u8] = crate::signature::GEMINI_SKIP_THOUGHT_SIGNATURE_VALIDATOR.as_bytes();
const SIGNATURE_FIELDS: [&str; 3] = [
    "thoughtSignature",
    "thought_signature",
    "extra_content.google.thought_signature",
];

#[cfg(test)]
#[path = "antigravity_replay_tests.rs"]
mod tests;
