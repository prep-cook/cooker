//! Proxy-aware HTTP clients with Go net/http semantics, shared by every executor
//! (helps/proxy_helpers.go, sdk/proxyutil, net/http client behaviour).
//!
//! - [`Proxy`]: the effective proxy for a request (credential, then
//!   `requests.proxy-url`), parsed like `proxyutil.Parse`.
//! - [`GoClients`]: clients keyed by effective proxy in a bounded 64-entry LRU, with
//!   Go's standard-transport proxy rules (empty inherits environment proxies, `direct`
//!   and `none` bypass them). An unusable URL sends nothing: its requests fail.
//! - [`send`] and [`GoHeaders`]: one exchange the way `http.Client.Do` performs it:
//!   HTTP/1.1 header line order, custom Host, manual redirects with Referer that take no
//!   credential to another origin, and transparent gzip only when Go would have asked for it.
//! - [`lines`]: `bufio.Scanner` line semantics for event streams.
//!
//! Claude's first-party Node/OpenSSL profile lives in tls.rs; it uses [`Proxy`] and
//! [`Hooks`] from here so both kinds of client share proxy and test routing.
//!
//! ponytail: no request-scoped proxy override (Go `RequestProxyURL` / `opts.ProxyURL`);
//! ExecRequest carries none. Add a field to the execution envelope when a route needs it.

use ck_config::gostr::GoStr;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope, UpstreamStage, UsageSink};
use bytes::Bytes;
use ck_config::{Config, go_url};
use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use http::HeaderMap;
use wreq::tls::trust::CertStore;

mod choice;
pub(crate) use choice::EnvProxy;
use choice::*;
pub use choice::{Hooks, Proxy};
mod clients;
pub use clients::{GoClients, default_client};
mod headers;
pub use headers::{GoHeaders, canonical_header};
mod send;
pub use send::{
    MAX_ERROR_BODY, RawUpstream, Route, SendError, Upstream, request, request_once, send, send_request,
    send_request_raw, send_routed, send_scanned,
};
mod exchange;
pub(crate) use exchange::watch_connections;
use exchange::*;
mod body;
use body::*;
mod origin;
pub(crate) use body::capture_line;
pub use body::{lines, read_all};
pub use origin::go_target;
use origin::*;

/// Bounded like Go's executor transport caches.
pub(crate) const CACHE_CAPACITY: usize = 64;

pub use crate::upstream::transport_text;

/// Shared handle for executors: Go clients plus the hooks used to build them.
pub type SharedGoClients = Arc<GoClients>;

#[cfg(test)]
mod tests;
