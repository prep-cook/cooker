//! Settings several crates read, each by its name and default in one place.

use serde_yaml_ng::Value;

use crate::{Config, DEFAULT_ERROR_LOG_FILES};

mod discovery;
mod model_router;
mod relay;
mod upstream;
pub use discovery::{DEFAULT_SERVICE_TYPE, DEFAULT_SUBTYPES, DiscoveryConfig};
pub use model_router::{ModelRouter, RouterModel};
pub use relay::{IceServer, RelayConfig};
pub use upstream::{ClaudeHeaderDefaults, PoolSettings};

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

/// `observability.logs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logs {
    pub debug: bool,
    pub logging_to_file: bool,
    /// `logs-max-total-size-mb`; zero or less sets no limit on the main log.
    pub max_total_size_mb: i64,
    pub request_log: bool,
    /// `error-logs-max-files`, [`DEFAULT_ERROR_LOG_FILES`] when unset or negative.
    pub error_files_max: usize,
}

impl Config {
    /// `requests.proxy-url`, trimmed; empty when unset.
    pub fn proxy_url(&self) -> &str {
        let url = self.document.get("requests").and_then(|r| r.get("proxy-url"));
        url.and_then(Value::as_str).unwrap_or_default().trim()
    }

    /// `server.commercial-mode`: no request logs and no error logs.
    pub fn commercial_mode(&self) -> bool {
        let mode = self.document.get("server").and_then(|s| s.get("commercial-mode"));
        mode.and_then(Value::as_bool) == Some(true)
    }

    pub fn logs(&self) -> Logs {
        let logs = self.document.get("observability").and_then(|o| o.get("logs"));
        let on = |key| logs.and_then(|l| l.get(key)).and_then(Value::as_bool) == Some(true);
        let count = |key| logs.and_then(|l| l.get(key)).and_then(Value::as_i64);
        Logs {
            debug: on("debug"),
            logging_to_file: on("logging-to-file"),
            max_total_size_mb: count("logs-max-total-size-mb").unwrap_or(0),
            request_log: on("request-log"),
            error_files_max: count("error-logs-max-files")
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(DEFAULT_ERROR_LOG_FILES),
        }
    }
}

pub const DEFAULT_PROFILER_ADDR: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 8316);
pub const DEFAULT_USAGE_RETENTION_SECONDS: i64 = 60;
pub const DEFAULT_BENCHMARK_URL: &str = "https://artificialanalysis.ai/api/v2/language/models/free";

pub struct Tls<'a> {
    pub enabled: bool,
    pub cert: &'a str,
    pub key: &'a str,
}

pub struct Usage {
    pub statistics: bool,
    pub claude_cache_telemetry: bool,
    pub retention_seconds: i64,
}

pub struct Benchmarks<'a> {
    pub api_key: &'a str,
    pub url: &'a str,
    pub cache_file: Option<&'a Path>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageGeneration {
    #[default]
    Off,
    All,
    Chat,
    Passthrough,
}

/// Payload rules still need to be compiled by the request engine.
pub struct PayloadRules<'a> {
    pub default: &'a [Value],
    pub default_raw: &'a [Value],
    pub overrides: &'a [Value],
    pub override_raw: &'a [Value],
    pub filter: &'a [Value],
}

fn sequence(value: Option<&Value>) -> &[Value] {
    value
        .and_then(Value::as_sequence)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn trimmed(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or_default().trim()
}

impl Config {
    pub fn tls(&self) -> Tls<'_> {
        let section = self.document.get("server").and_then(|server| server.get("tls"));
        let field = |key| section.and_then(|tls| tls.get(key));
        Tls {
            enabled: field("enable").and_then(Value::as_bool) == Some(true),
            cert: trimmed(field("cert")),
            key: trimmed(field("key")),
        }
    }

    pub fn profiler_enabled(&self) -> bool {
        self.document["observability"]["pprof"]["enable"].as_bool() == Some(true)
    }

    /// An error means profiling is enabled but the address is not a numeric loopback address.
    pub fn profiler_addr(&self) -> Result<Option<SocketAddr>, &'static str> {
        if !self.profiler_enabled() {
            return Ok(None);
        }
        let addr = self.document["observability"]["pprof"]["addr"]
            .as_str()
            .unwrap_or_default()
            .trim();
        if addr.is_empty() {
            return Ok(Some(DEFAULT_PROFILER_ADDR));
        }
        addr.parse()
            .ok()
            .filter(|addr: &SocketAddr| addr.ip().is_loopback())
            .map(Some)
            .ok_or("observability.pprof.addr is not a numeric loopback address with a port; pprof stays off")
    }

    pub fn usage(&self) -> Usage {
        let section = self.document.get("observability").and_then(|o| o.get("usage"));
        let field = |key| section.and_then(|usage| usage.get(key));
        Usage {
            statistics: field("usage-statistics-enabled").and_then(Value::as_bool) == Some(true),
            claude_cache_telemetry: field("claude-cache-telemetry").and_then(Value::as_bool) == Some(true),
            retention_seconds: field("redis-usage-queue-retention-seconds")
                .and_then(Value::as_i64)
                .filter(|n| *n > 0)
                .map_or(DEFAULT_USAGE_RETENTION_SECONDS, |n| n.min(3600)),
        }
    }

    pub fn show_account_quota(&self) -> bool {
        self.document["access"]["show-account-quota"].as_bool() == Some(true)
    }

    pub fn passthrough_headers(&self) -> bool {
        self.document["requests"]["passthrough-headers"].as_bool() == Some(true)
    }

    fn worker_threads_value(&self) -> Option<&Value> {
        self.document.get("worker-threads")
    }

    pub fn worker_threads(&self) -> Option<usize> {
        usize::try_from(self.worker_threads_value()?.as_u64()?)
            .ok()
            .filter(|&n| n > 0)
    }

    /// Startup change detection distinguishes omission from an explicit value.
    pub fn worker_threads_changed(&self, other: &Self) -> bool {
        self.worker_threads_value() != other.worker_threads_value()
    }

    pub fn management_base_url(&self) -> String {
        let configured = trimmed(self.document.get("management").and_then(|m| m.get("base-url")));
        if !configured.is_empty() {
            return configured.to_owned();
        }
        let port = if self.port == 0 { crate::DEFAULT_PORT } else { self.port };
        format!("http://127.0.0.1:{port}")
    }

    pub fn benchmarks(&self) -> Benchmarks<'_> {
        let aa = self.document.get("artificial-analysis");
        let text = |name| trimmed(aa.and_then(|aa| aa.get(name)));
        let url = text("url");
        let cache = text("cache-file");
        Benchmarks {
            api_key: text("api-key"),
            url: if url.is_empty() { DEFAULT_BENCHMARK_URL } else { url },
            cache_file: (!cache.is_empty()).then(|| Path::new(cache)),
        }
    }

    pub fn validate_catalog_sources(&self) -> anyhow::Result<()> {
        crate::validate::catalog_sources(self.document.get("models"))
    }

    pub fn payload_rules(&self) -> PayloadRules<'_> {
        let payload = self.document.get("requests").and_then(|r| r.get("payload"));
        let section = |key| sequence(payload.and_then(|p| p.get(key)));
        PayloadRules {
            default: section("default"),
            default_raw: section("default-raw"),
            overrides: section("override"),
            override_raw: section("override-raw"),
            filter: section("filter"),
        }
    }

    /// `None` means an unrecognized `multimedia.disable-image-generation` mode.
    pub fn disable_image_generation(&self) -> Option<ImageGeneration> {
        match self
            .document
            .get("multimedia")
            .and_then(|m| m.get("disable-image-generation"))
        {
            None => Some(ImageGeneration::Off),
            Some(mode) if mode.is_null() || mode.as_bool() == Some(false) => Some(ImageGeneration::Off),
            Some(Value::Bool(true)) => Some(ImageGeneration::All),
            Some(mode) if mode == "chat" => Some(ImageGeneration::Chat),
            Some(mode) if mode == "passthrough" => Some(ImageGeneration::Passthrough),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests;
