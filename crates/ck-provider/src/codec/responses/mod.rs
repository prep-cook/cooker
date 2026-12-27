//! Responses HTTP boundary codecs over the canonical mapped stream.

pub mod audio;

pub mod image;
pub mod request;
pub mod response;
pub mod snapshot;
pub mod usage;

use crate::boundary::{chat_effort, is, mapped, member, object, string};
use crate::codec::table::Table;
