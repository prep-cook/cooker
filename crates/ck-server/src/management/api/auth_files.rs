//! Credential management, ported from Go's auth-file handlers
//! (internal/api/handlers/management/auth_files*.go, quota.go `ResetQuota`,
//! model_definitions.go). Response maps follow gin: `gin.H` keys are sorted.
//!
//! Credentials are the runtime store's; files are written atomically (0600) and the
//! store is re-synthesized from disk after every change, so attributes the scheduler
//! reads (priority, weight, headers, exclusions) are current immediately.

mod codex_lock;
mod delete;
mod document;
mod download;
mod fields;
#[cfg(test)]
mod fixtures;
mod go_doc;
mod list;
mod models;
mod query;
mod record;
mod reply;
mod save;
mod secrets;
mod source;
mod status;
mod switch;
mod upload;
mod values;

use super::siwc;

pub(super) use codex_lock::{CodexLock, with_codex_lock};
pub(super) use delete::delete;
#[cfg(test)]
pub(super) use delete::delete_locked;
pub(super) use document::{Committed, document_hash, document_path, hash, hex};
pub(super) use download::download;
pub(super) use fields::patch;
pub(crate) use list::RuntimeSeen;
pub(super) use list::{UsageBucket, cooldown_view, entry, listed, recent_requests};
pub(super) use models::{definitions, models_for};
pub(super) use query::Query;
pub(crate) use record::UNSUPPORTED_TYPE;
pub(super) use record::{auth_kind, file_name, managed_name, path_of, runtime_only};
pub(super) use reply::{Refusal, now};
pub(super) use save::save_granted_bytes;
pub(super) use secrets::{added_unusable_proxy, sensitive_name, sensitive_note};
pub(super) use source::{read_file, write_file};
pub(super) use switch::{Switch, switch_all};
pub(super) use upload::{Condition, Sent, prepare_upload, upload};
pub(super) use values::{go_parse_bool, jwt_claims, siwc_expiry};
