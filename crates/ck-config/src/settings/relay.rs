use serde_yaml_ng::Value;

use crate::Config;

/// Settings for the realtime media relay.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelayConfig {
    pub enabled: bool,
    pub max_sessions: i64,
    pub disable_private_remote_ips: bool,
    pub public_ip: String,
    pub udp_port_min: u16,
    pub udp_port_max: u16,
    pub ice_servers: Vec<IceServer>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

impl std::fmt::Debug for IceServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServer")
            .field("urls", &self.urls)
            .field("username", &"***")
            .field("credential", &"***")
            .finish()
    }
}

impl RelayConfig {
    /// The session limit defaults to 32 when it is not positive.
    pub fn max_sessions(&self) -> usize {
        if self.max_sessions > 0 {
            self.max_sessions as usize
        } else {
            32
        }
    }

    fn read(cfg: &Config) -> Self {
        let section = cfg.oauth_codex().and_then(|c| c.get("live-media-relay"));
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

impl Config {
    pub fn codex_live_media_relay(&self) -> RelayConfig {
        RelayConfig::read(self)
    }
}
