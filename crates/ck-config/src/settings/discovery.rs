use serde_yaml_ng::Value as Yaml;

use crate::Config;

pub const DEFAULT_SERVICE_TYPE: &str = "_ai-gateway._tcp";
pub const DEFAULT_SUBTYPES: [&str; 5] = [
    "_chat-completions",
    "_responses",
    "_messages",
    "_generate-content",
    "_interactions",
];

/// Settings for the server’s DNS-SD advertisement.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    pub service_name: String,
    pub service_type: String,
    pub subtypes: Vec<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub auth_required: Option<bool>,
    pub advertise_management: bool,
}

/// A text setting; null is empty.
fn scalar(v: &Yaml) -> Option<String> {
    match v {
        Yaml::Null => Some(String::new()),
        Yaml::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// A list of text settings; `None` when it is anything else.
fn string_list(v: Option<&Yaml>) -> Option<Vec<String>> {
    match v {
        None | Some(Yaml::Null) => Some(Vec::new()),
        Some(Yaml::Sequence(items)) => items.iter().map(scalar).collect(),
        Some(_) => None,
    }
}

impl DiscoveryConfig {
    fn read(config: &Config) -> Self {
        let d = config.document.get("server").and_then(|s| s.get("discovery"));
        let get = |k: &str| d.and_then(|d| d.get(k));
        let interfaces = get("interfaces");
        let mut cfg = Self {
            enabled: get("enabled").and_then(Yaml::as_bool).unwrap_or(false),
            service_name: get("service-name").and_then(scalar).unwrap_or_default(),
            service_type: get("service-type").and_then(scalar).unwrap_or_default(),
            subtypes: string_list(get("subtypes")).unwrap_or_default(),
            include: string_list(interfaces.and_then(|i| i.get("include"))).unwrap_or_default(),
            exclude: string_list(interfaces.and_then(|i| i.get("exclude"))).unwrap_or_default(),
            auth_required: get("auth-required").and_then(Yaml::as_bool),
            advertise_management: get("advertise-management").and_then(Yaml::as_bool).unwrap_or(false),
        };
        if cfg.service_type.is_empty() {
            cfg.service_type = DEFAULT_SERVICE_TYPE.into();
        }
        if cfg.subtypes.is_empty() {
            cfg.subtypes = DEFAULT_SUBTYPES.map(str::to_owned).into();
        }
        cfg
    }
}

impl Config {
    pub fn discovery(&self) -> DiscoveryConfig {
        DiscoveryConfig::read(self)
    }
}
