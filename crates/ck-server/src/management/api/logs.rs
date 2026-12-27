//! What `/admin/v0/logs*` reads and changes (Go internal/api/handlers/management/logs.go):
//! the application log (`main.log` and its rotations) with Go's incremental cursor, and
//! the request and error request logs.

mod cursor;
mod delete;
mod errors;
mod files;
mod get;
mod read;
mod request;
mod serve;
mod shared;

pub(crate) use delete::clear;
pub(crate) use errors::{error_file, error_files};
pub(crate) use get::{Listing, read_logs};
pub(crate) use request::request_file;
pub(crate) use shared::Refusal;
#[cfg(test)]
pub(crate) use shared::Zone;
