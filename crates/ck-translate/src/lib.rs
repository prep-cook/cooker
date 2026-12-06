//! Client side of the protocol codec (design §3 "2026-11-20：协议转换代码按方向划分"): each
//! client protocol's request parsing into the internal format and the rendering of internal
//! responses back to that client. Upstream encoding, upstream response ingress and the grammar
//! both sides share are ck-provider's codec, which this crate calls; ck-provider never depends
//! on this crate.
mod alias;
pub mod anthropic;
pub mod audio;
mod boundary;
pub mod chat;
#[path = "gemini/boundary.rs"]
pub mod gemini;
pub mod images;
pub mod multipart;
pub mod realtime;
mod request_records;
pub mod responses;
pub mod search;
pub mod video;

#[cfg(test)]
mod history_tests;
