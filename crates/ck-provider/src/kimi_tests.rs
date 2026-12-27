//! Kimi parity tests. Expected values come from the Go fixtures (see kimi_fixture) or
//! from Go's own test tables, never from this implementation.

use super::*;
use crate::kimi_fixture::{Captured, Mock, assert_same_request, credential, fixture};
use serde_json::Value;

fn executor() -> KimiExecutor {
    KimiExecutor::with_client(wreq::Client::new())
}

fn cfg() -> Config {
    Config::parse("").unwrap()
}

#[path = "kimi/tests/auth.rs"]
mod auth;
#[path = "kimi/tests/normalize.rs"]
mod normalize;
