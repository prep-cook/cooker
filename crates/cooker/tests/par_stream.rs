//! Old-generation usage export, stored Responses, stream-log and media behaviours, asserted
//! through the shipped listener.

use std::time::Duration;

#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;

#[path = "par_stream/media.rs"]
mod media;
#[path = "par_stream/responses.rs"]
mod responses;
#[path = "par_stream/usage.rs"]
mod usage;
#[path = "par_stream/usage_members.rs"]
mod usage_members;

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const WAIT: Duration = Duration::from_secs(10);
const CLIENT_KEY: &str = "dummy-par-client";
const UNINITIALIZED_KEY: &str = "dummy-par-uninitialized";
const LEGACY_KEY: &str = "dummy-par-legacy";
const UPSTREAM_KEY: &str = "sk-par-upstream";
