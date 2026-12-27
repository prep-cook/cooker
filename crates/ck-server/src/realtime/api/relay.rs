//! The WebRTC media relay seam (live.go `mediaRelayFactory`, `mediaRelaySession`,
//! `Handler.UpdateConfig`): with `codex.live-media-relay.enabled`, the proxy terminates the
//! client's WebRTC session and opens its own to the upstream, so media flows through this
//! host. A call without the relay answers 501: no media goes straight to the upstream.
//!
//! The relay itself (`media`, feature `media-relay`) is behind this interface so the call
//! handler and the call store do not depend on a WebRTC stack; default builds have none.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use ck_config::Config;
use ck_provider::exec_session::Frame;
use futures_util::future::BoxFuture;
use serde_yaml_ng::Value;
use tokio::sync::mpsc;

/// A relay failure: Go's `clienterror.HTTPStatusFromErrorOr(err, 502)` and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RelayError {
    pub status: u16,
    pub message: String,
}

#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
impl RelayError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            status: 502,
            message: message.into(),
        }
    }
}

/// Where the upstream half of a media session goes (`mediaSessionRoute`).
#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct Route {
    /// The selected credential's effective proxy setting as written (Go `proxyURLForAuth`);
    /// the relay parses it and reports Go's message when it is invalid.
    pub proxy_url: String,
    /// For logs only: label, file name or auth index (`mediaCredentialName`).
    pub credential: String,
    pub auth_index: String,
    /// The id of the client key whose share of the sessions this one takes; empty under open
    /// access, which has no share.
    pub client_key: String,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Route")
            .field("proxy_url", &ck_provider::redact::url(&self.proxy_url))
            .field("credential", &self.credential)
            .field("auth_index", &self.auth_index)
            .finish()
    }
}

/// One relayed call (`mediaRelaySession`).
pub(crate) trait MediaSession: Send + Sync {
    /// Applies the upstream's SDP answer and returns the answer for the client.
    fn accept_upstream_answer(&self, answer: String) -> BoxFuture<'_, Result<String, RelayError>>;
    fn set_call_id(&self, call_id: &str);
    /// The `oai-events` data channel of both peers, for the call's live session; `None` once
    /// taken.
    fn events(&self) -> Option<Events>;
    /// RTP packets and payload bytes relayed so far.
    fn rtp(&self) -> Rtp;
    /// Idempotent.
    fn close(&self, reason: &str);
    /// Runs `then` once a started close finished (Go's `CloseWithReason` returns after
    /// the peers closed); at once when the session has nothing left to close.
    fn after_close(&self, then: Box<dyn FnOnce() + Send>) {
        then();
    }
}

/// The relay for new calls: `None` when disabled, and in a build without one.
pub(crate) type CurrentRelay = Option<Arc<dyn MediaRelay>>;

/// A relayed call's `oai-events` data channel as its live session drives it. Each peer's
/// messages arrive in order, text and binary apart; a channel the peer closed ends with
/// [`Frame::Close`], and a failed channel or peer ends the receiver without one. A queued
/// message is sent unchanged once that peer's channel is open; a [`Frame::Close`] is not
/// sent, since closing the media session closes both peers.
pub(crate) struct Events {
    pub from_client: mpsc::Receiver<Frame>,
    pub to_client: mpsc::Sender<Frame>,
    /// Whether the client's channel opened, from when on `to_client` is emptied.
    pub client_open: Arc<AtomicBool>,
    pub from_upstream: mpsc::Receiver<Frame>,
    pub to_upstream: mpsc::Sender<Frame>,
}

/// RTP relayed per sender: packets, then payload bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Rtp {
    pub client: [u64; 2],
    pub upstream: [u64; 2],
}

/// A started session and the offer to send upstream instead of the client's.
pub(crate) type NewSession = Result<(Arc<dyn MediaSession>, String), RelayError>;

/// What a session's setup keeps until it no longer needs closing (the caller's credential
/// lease): dropped once setup started the session, or once a session whose setup failed
/// or was cancelled finished closing.
pub(crate) type Hold = Box<dyn Send>;

/// Builds media sessions (`mediaRelayFactory`).
pub(crate) trait MediaRelay: Send + Sync {
    /// Starts a session from the client's offer and returns it with the offer to send
    /// upstream instead.
    fn new_session(&self, offer: String, route: Route, hold: Hold) -> BoxFuture<'_, NewSession>;
}

/// `config.CodexLiveMediaRelayConfig`, as `oauth.providers.codex.live-media-relay` holds it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RelayConfig {
    pub enabled: bool,
    pub max_sessions: i64,
    pub disable_private_remote_ips: bool,
    pub public_ip: String,
    pub udp_port_min: u16,
    pub udp_port_max: u16,
    pub ice_servers: Vec<IceServer>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for IceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServer")
            .field("urls", &self.urls)
            .field("username", &ck_provider::redact::MASK)
            .field("credential", &ck_provider::redact::MASK)
            .finish()
    }
}

#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
impl RelayConfig {
    /// `EffectiveMaxSessions`: 32 unless set.
    pub fn max_sessions(&self) -> usize {
        if self.max_sessions > 0 {
            self.max_sessions as usize
        } else {
            32
        }
    }

    /// Reads the section.
    pub fn from_config(cfg: &Config) -> Self {
        let section = ["oauth", "providers", "codex", "live-media-relay"]
            .iter()
            .try_fold(&cfg.document, |node, key| node.get(*key));
        let Some(section) = section.filter(|s| !s.is_null()) else {
            return Self::default();
        };
        let get = |key: &str| section.get(key).filter(|v| !v.is_null());
        let boolean = |key: &str| get(key).and_then(Value::as_bool);
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            _ => String::new(),
        };
        let port = |key: &str| {
            get(key)
                .and_then(Value::as_u64)
                .and_then(|p| u16::try_from(p).ok())
                .unwrap_or(0)
        };
        let ice_servers = get("ice-servers")
            .and_then(Value::as_sequence)
            .map(|servers| {
                servers
                    .iter()
                    .map(|s| IceServer {
                        urls: s
                            .get("urls")
                            .and_then(Value::as_sequence)
                            .map(|u| u.iter().map(text).collect())
                            .unwrap_or_default(),
                        username: s.get("username").map(text).unwrap_or_default(),
                        credential: s.get("credential").map(text).unwrap_or_default(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            enabled: boolean("enabled").unwrap_or(false),
            max_sessions: get("max-sessions").and_then(Value::as_i64).unwrap_or(0),
            disable_private_remote_ips: boolean("disable-private-remote-ips").unwrap_or(false),
            public_ip: get("public-ip").map(text).unwrap_or_default(),
            udp_port_min: port("udp-port-min"),
            udp_port_max: port("udp-port-max"),
            ice_servers,
        }
    }
}

/// Media sessions in flight, shared by every relay built over the process lifetime so a
/// reload cannot exceed the limit (`mediaSessionLimiter`).
#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
#[derive(Debug, Default)]
pub(crate) struct Limiter(Mutex<Sessions>);

#[derive(Debug, Default)]
struct Sessions {
    limit: usize,
    used: usize,
    by_key: HashMap<String, usize>,
}

/// One client key may hold a quarter of the sessions, and always one: a session lasts up to an
/// hour, so a key without a share could keep every other key from calling.
const KEY_SHARE: usize = 4;

#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
impl Limiter {
    pub fn set_limit(&self, limit: usize) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).limit = limit;
    }

    /// Takes a slot for `key`, empty for a caller without a client key; the returned guard
    /// gives it back.
    pub fn acquire(self: &Arc<Self>, key: &str) -> Result<Slot, RelayError> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.used >= state.limit {
            return Err(RelayError::new("Codex live media relay capacity exhausted"));
        }
        if !key.is_empty() {
            let share = (state.limit / KEY_SHARE).max(1);
            let held = state.by_key.entry(key.to_owned()).or_default();
            if *held >= share {
                return Err(RelayError {
                    status: 429,
                    message: "This API key has reached its share of the Codex live media relay sessions".into(),
                });
            }
            *held += 1;
        }
        state.used += 1;
        Ok(Slot(self.clone(), key.to_owned()))
    }
}

#[cfg_attr(not(feature = "media-relay"), allow(dead_code))]
#[derive(Debug)]
pub(crate) struct Slot(Arc<Limiter>, String);

impl Drop for Slot {
    fn drop(&mut self) {
        let mut state = self.0.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.used = state.used.saturating_sub(1);
        if let Some(held) = state.by_key.get_mut(&self.1) {
            *held -= 1;
            if *held == 0 {
                state.by_key.remove(&self.1);
            }
        }
    }
}

/// The relay for the current config, rebuilt only when its section changes
/// (`Handler.UpdateConfig`); sessions keep the relay they started with.
#[derive(Default)]
pub(crate) struct Relays {
    state: Mutex<Option<Current>>,
    limiter: Arc<Limiter>,
    /// Test hook: always this relay.
    #[cfg(any(test, feature = "testing"))]
    pub fixed: Option<Arc<dyn MediaRelay>>,
}

#[derive(Clone)]
struct Current {
    config: RelayConfig,
    relay: CurrentRelay,
}

impl Relays {
    #[cfg(all(test, feature = "media-relay"))]
    pub(super) fn take_test_slot(&self) -> Option<Slot> {
        self.limiter.acquire("").ok()
    }

    /// The relay to use for a new call.
    pub fn current(&self, cfg: &Config) -> CurrentRelay {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        self.current_locked(state, cfg)
    }

    fn current_locked(&self, mut state: std::sync::MutexGuard<'_, Option<Current>>, cfg: &Config) -> CurrentRelay {
        #[cfg(any(test, feature = "testing"))]
        if let Some(fixed) = &self.fixed {
            return Some(fixed.clone());
        }
        let config = RelayConfig::from_config(cfg);
        if let Some(current) = state.as_ref()
            && current.config == config
        {
            return current.relay.clone();
        }
        let relay = self.build(&config);
        let reloaded = state.is_some();
        if reloaded || config.enabled {
            tracing::info!(
                reloaded,
                "codex live media relay configured; changes apply to new sessions"
            );
        }
        *state = Some(Current {
            config,
            relay: relay.clone(),
        });
        relay
    }

    #[cfg(feature = "media-relay")]
    fn build(&self, config: &RelayConfig) -> CurrentRelay {
        if !config.enabled {
            return None;
        }
        self.limiter.set_limit(config.max_sessions());
        Some(Arc::new(super::media::Relay::new(config, self.limiter.clone())))
    }

    /// Default builds carry no WebRTC stack: an enabled relay is reported once per
    /// config and every call answers 501.
    #[cfg(not(feature = "media-relay"))]
    fn build(&self, config: &RelayConfig) -> CurrentRelay {
        if config.enabled {
            tracing::warn!(
                "codex.live-media-relay is enabled, but this build lacks the media relay (cargo feature `media-relay`); WebRTC calls answer 501"
            );
        }
        let _ = &self.limiter;
        None
    }
}

/// A relay that hands the client's offer upstream and the upstream's answer back unchanged
/// and has no data channel ([`crate::testing::passthrough_media_relay`]).
#[cfg(any(test, feature = "testing"))]
pub(crate) struct PassThrough;

#[cfg(any(test, feature = "testing"))]
impl MediaRelay for PassThrough {
    fn new_session(&self, offer: String, _: Route, _: Hold) -> BoxFuture<'_, NewSession> {
        Box::pin(async move { Ok((Arc::new(PassThrough) as Arc<dyn MediaSession>, offer)) })
    }
}

#[cfg(any(test, feature = "testing"))]
impl MediaSession for PassThrough {
    fn accept_upstream_answer(&self, answer: String) -> BoxFuture<'_, Result<String, RelayError>> {
        Box::pin(async move { Ok(answer) })
    }
    fn set_call_id(&self, _: &str) {}
    fn events(&self) -> Option<Events> {
        None
    }
    fn rtp(&self) -> Rtp {
        Rtp::default()
    }
    fn close(&self, _: &str) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(yaml: &str) -> Config {
        Config::parse(yaml).unwrap()
    }

    #[test]
    fn config_reads_section() {
        let c = RelayConfig::from_config(&cfg(
            "oauth:\n  providers:\n    codex:\n      live-media-relay:\n        enabled: true\n        max-sessions: 2\n        public-ip: 203.0.113.9\n        udp-port-min: 40000\n        udp-port-max: 40010\n        disable-private-remote-ips: true\n        ice-servers:\n          - urls: [\"turn:turn.example:3478\"]\n            username: u\n            credential: c\n",
        ));
        assert!(c.enabled && c.disable_private_remote_ips);
        assert_eq!((c.max_sessions(), c.udp_port_min, c.udp_port_max), (2, 40000, 40010));
        assert_eq!(c.public_ip, "203.0.113.9");
        assert_eq!(c.ice_servers[0].urls, ["turn:turn.example:3478"]);
        assert_eq!(RelayConfig::from_config(&cfg("{}")), RelayConfig::default());
        assert_eq!(RelayConfig::default().max_sessions(), 32);
    }

    /// Go `TestHandlerUpdatesMediaRelayConfig`: an unrelated config change keeps the relay,
    /// a relay change rebuilds it, disabling removes it.
    #[cfg(feature = "media-relay")]
    #[test]
    fn relay_is_rebuilt_only_when_its_section_changes() {
        let relays = Relays::default();
        let enabled = "oauth:\n  providers:\n    codex:\n      live-media-relay:\n        enabled: true\n        max-sessions: 1\n";
        let first = relays.current(&cfg(enabled)).expect("enabled");
        let unrelated = format!(
            "{enabled}observability:\n  logs:\n    debug: true\nrequests:\n  proxy-url: http://new-proxy.example\n"
        );
        let same = relays.current(&cfg(&unrelated)).unwrap();
        assert!(Arc::ptr_eq(&first, &same), "unrelated change kept the relay");
        let changed = relays
            .current(&cfg(
                "oauth:\n  providers:\n    codex:\n      live-media-relay:\n        enabled: true\n        max-sessions: 2\n",
            ))
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &changed), "relay change rebuilt it");
        assert!(relays.current(&cfg("{}")).is_none(), "disabled");
    }

    /// Without the feature an enabled relay is not a config error; calls answer 501.
    #[cfg(not(feature = "media-relay"))]
    #[test]
    fn builds_without_the_relay_have_none() {
        let relays = Relays::default();
        let enabled = cfg("oauth:\n  providers:\n    codex:\n      live-media-relay:\n        enabled: true\n");
        assert!(relays.current(&enabled).is_none());
    }

    #[test]
    fn limiter_counts_slots_across_rebuilds() {
        let limiter = Arc::new(Limiter::default());
        assert!(limiter.acquire("").is_err(), "no limit set yet");
        limiter.set_limit(1);
        let slot = limiter.acquire("").unwrap();
        assert!(limiter.acquire("").is_err());
        limiter.set_limit(2);
        let second = limiter.acquire("").unwrap();
        drop(slot);
        drop(second);
        assert!(limiter.acquire("").is_ok());
    }

    #[test]
    fn one_client_key_holds_at_most_a_quarter_of_the_slots() {
        let status = |refused: Result<Slot, RelayError>| refused.unwrap_err().status;
        let limiter = Arc::new(Limiter::default());
        limiter.set_limit(8);
        let first = limiter.acquire("key-1").unwrap();
        let _second = limiter.acquire("key-1").unwrap();
        assert_eq!(status(limiter.acquire("key-1")), 429);
        let _other = limiter.acquire("key-2").unwrap();
        drop(first);
        let _again = limiter.acquire("key-1").unwrap();
        // Open access has no key to share by.
        let open: Vec<_> = (0..5).map(|_| limiter.acquire("").unwrap()).collect();
        assert_eq!(status(limiter.acquire("key-3")), 502, "every slot is taken");
        drop(open);
        // A relay of fewer than four sessions still serves every key.
        limiter.set_limit(4);
        let _one = limiter.acquire("key-3").unwrap();
        assert_eq!(status(limiter.acquire("key-3")), 502);
        limiter.set_limit(5);
        assert_eq!(status(limiter.acquire("key-3")), 429);
    }
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn debug_output_holds_no_secret() {
        let text = format!(
            "{:?} {:?}",
            Route {
                proxy_url: "socks5://user:SEKRET@host:1".into(),
                credential: "name".into(),
                auth_index: "0".into(),
                client_key: String::new(),
            },
            IceServer {
                urls: Vec::new(),
                username: "SEKRET".into(),
                credential: "SEKRET".into(),
            }
        );
        assert!(!text.contains("SEKRET"), "{text}");
    }
}
