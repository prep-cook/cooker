//! Payload rules and how they are read from the configuration.

use super::*;

/// One request's context for payload rules (Go's parameters to
/// `ApplyPayloadConfigWithTrackedPathsForExecutor`).
#[derive(Clone, Copy, Default)]
pub struct Request<'a> {
    /// The executor receiving the body (`codex` and `codex-websockets` skip the Codex
    /// integer normalization).
    pub target_executor: &'a str,
    /// Upstream model after alias resolution.
    pub model: &'a str,
    /// The model the client asked for (Go `requested_model` metadata), suffix included.
    pub requested_model: &'a str,
    /// Target protocol (`openai`, `claude`, `gemini`, `codex`, ...).
    pub protocol: &'a str,
    /// Source protocol of the client request.
    pub from_protocol: &'a str,
    /// Path all rule paths are relative to (`request` for Antigravity envelopes).
    pub root: &'a str,
    /// The client's original body; defaults check it for existing fields.
    pub original: &'a [u8],
    /// The inbound route path (`/v1/images/generations` keeps image generation in
    /// `chat` mode).
    pub request_path: &'a str,
    /// Inbound client headers (rule header gates, Codex detection).
    pub headers: Option<&'a HeaderMap>,
}

impl std::fmt::Debug for Request<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Option<Vec<(&str, &str)>> = self.headers.map(|headers| {
            headers
                .iter()
                .map(|(name, value)| {
                    let value = value.to_str().unwrap_or(crate::redact::MASK);
                    (name.as_str(), crate::redact::header(name.as_str(), value))
                })
                .collect()
        });
        f.debug_struct("Request")
            .field("target_executor", &self.target_executor)
            .field("model", &self.model)
            .field("requested_model", &self.requested_model)
            .field("protocol", &self.protocol)
            .field("from_protocol", &self.from_protocol)
            .field("root", &self.root)
            .field("original", &String::from_utf8_lossy(self.original))
            .field("request_path", &self.request_path)
            .field("headers", &headers)
            .finish()
    }
}

/// A configured value, as Go's YAML decoder yields it into `any`.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Param {
    Null,
    Bool(bool),
    Int(i64),
    Uint(u64),
    Float(f64),
    Str(String),
    /// A sequence or mapping (Go `[]any` / `map[string]any`).
    Json(GoValue),
}

impl Param {
    fn from_yaml(v: &Yaml) -> Self {
        match v {
            Yaml::Null => Param::Null,
            Yaml::Bool(b) => Param::Bool(*b),
            Yaml::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
                (Some(i), _, _) => Param::Int(i),
                (None, Some(u), _) => Param::Uint(u),
                (None, None, Some(f)) => Param::Float(f),
                _ => Param::Null,
            },
            Yaml::String(s) => Param::Str(s.clone()),
            other => Param::Json(go_value(other)),
        }
    }

    /// `json.Marshal(value)`.
    pub(super) fn marshal(&self) -> Option<Vec<u8>> {
        Some(match self {
            Param::Null => b"null".to_vec(),
            Param::Bool(b) => b.to_string().into_bytes(),
            Param::Int(i) => i.to_string().into_bytes(),
            Param::Uint(u) => u.to_string().into_bytes(),
            Param::Float(f) => json::json_float(*f)?.into_bytes(),
            Param::Str(s) => json::quote(s),
            Param::Json(v) => v.marshal(),
        })
    }

    /// The raw JSON `sjson.SetBytes(_, path, value)` writes for non-string values.
    pub(super) fn sjson_raw(&self) -> Option<Vec<u8>> {
        match self {
            // sjson formats float64 with strconv 'f', not encoding/json.
            Param::Float(f) => f.is_finite().then(|| json::fmt_float(*f).into_bytes()),
            other => other.marshal(),
        }
    }
}

/// A YAML value as the `json.Marshal` model.
fn go_value(v: &Yaml) -> GoValue {
    match v {
        Yaml::Null => GoValue::Null,
        Yaml::Bool(b) => GoValue::Bool(*b),
        Yaml::Number(n) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => GoValue::Number(i.to_string()),
            (None, Some(u), _) => GoValue::Number(u.to_string()),
            (None, None, Some(f)) => json::json_float(f).map_or(GoValue::Null, GoValue::Number),
            _ => GoValue::Null,
        },
        Yaml::String(s) => GoValue::String(s.clone()),
        Yaml::Sequence(items) => GoValue::Array(items.iter().map(go_value).collect()),
        Yaml::Mapping(map) => GoValue::Object(
            map.iter()
                .map(|(k, v)| (yaml_key(k), go_value(v)))
                .collect::<BTreeMap<_, _>>(),
        ),
        // The config reader refuses tags.
        Yaml::Tagged(t) => go_value(&t.value),
    }
}

fn yaml_key(k: &Yaml) -> String {
    match k {
        Yaml::String(s) => s.clone(),
        Yaml::Bool(b) => b.to_string(),
        Yaml::Number(n) => n.to_string(),
        _ => String::new(),
    }
}

fn yaml_str(v: Option<&Yaml>) -> String {
    match v {
        Some(Yaml::String(s)) => s.clone(),
        Some(Yaml::Number(n)) => n.to_string(),
        Some(Yaml::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

/// Go `PayloadModelRule`.
#[derive(Clone, Default)]
pub(super) struct ModelRule {
    pub(super) name: String,
    pub(super) protocol: String,
    pub(super) from_protocol: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) matches: Vec<Vec<(String, Param)>>,
    pub(super) not_matches: Vec<Vec<(String, Param)>>,
    pub(super) exist: Vec<String>,
    pub(super) not_exist: Vec<String>,
}

impl std::fmt::Debug for ModelRule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| (name.as_str(), crate::redact::header(name, value)))
            .collect();
        f.debug_struct("ModelRule")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("from_protocol", &self.from_protocol)
            .field("headers", &headers)
            .field("matches", &self.matches)
            .field("not_matches", &self.not_matches)
            .field("exist", &self.exist)
            .field("not_exist", &self.not_exist)
            .finish()
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct Rule {
    pub(super) models: Vec<ModelRule>,
    pub(super) params: Vec<(String, Param)>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct FilterRule {
    pub(super) models: Vec<ModelRule>,
    pub(super) params: Vec<String>,
}

/// Go `DisableImageGenerationMode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ImageGeneration {
    #[default]
    Off,
    All,
    Chat,
    Passthrough,
}

/// `requests.payload` and `multimedia.disable-image-generation`. Use [`Rules::of`] to
/// share one parse per config snapshot.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub(super) default: Vec<Rule>,
    pub(super) default_raw: Vec<Rule>,
    pub(super) overrides: Vec<Rule>,
    pub(super) override_raw: Vec<Rule>,
    pub(super) filter: Vec<FilterRule>,
    pub image_generation: ImageGeneration,
}

impl Rules {
    /// The rules of a configuration that passed [`Self::validate_config`].
    pub fn of(cfg: &Config) -> std::sync::Arc<Rules> {
        Self::parsed(cfg)
            .as_ref()
            .as_ref()
            .expect("validated payload rules")
            .clone()
    }

    pub fn validate_config(cfg: &Config) -> Result<(), RuleError> {
        Self::parsed(cfg).as_ref().as_ref().map(|_| ()).map_err(Clone::clone)
    }

    fn parsed(cfg: &Config) -> std::sync::Arc<Result<std::sync::Arc<Rules>, RuleError>> {
        cfg.derived(|cfg| Self::parse(cfg).map(std::sync::Arc::new))
    }

    /// Whether any default rule is configured: only defaults read the request's baseline.
    pub fn has_defaults(&self) -> bool {
        !(self.default.is_empty() && self.default_raw.is_empty())
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self::of(cfg).as_ref().clone()
    }

    fn parse(cfg: &Config) -> Result<Self, RuleError> {
        let doc = &cfg.document;
        let payload = doc.get("requests").and_then(|r| r.get("payload"));
        let section = |name: &str| sequence(payload.and_then(|p| p.get(name)));
        let rules = |name: &str, raw| {
            section(name)
                .iter()
                .enumerate()
                .map(|(i, r)| {
                    let at = || format!("/payload/{name}/{i}");
                    let params = values(r.get("params"), raw, || format!("{}/params", at()))?;
                    if raw && params.is_empty() {
                        return Err(RuleError {
                            pointer: format!("{}/params", at()),
                            message: "raw payload rule must specify at least one parameter",
                        });
                    }
                    Ok(Rule {
                        params,
                        models: model_rules(r.get("models"), at)?,
                    })
                })
                .collect::<Result<Vec<_>, RuleError>>()
        };
        let filter = section("filter")
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let at = || format!("/payload/filter/{i}");
                Ok(FilterRule {
                    params: paths(r.get("params"), || format!("{}/params", at()))?,
                    models: model_rules(r.get("models"), at)?,
                })
            })
            .collect::<Result<_, RuleError>>()?;
        let image_generation = match doc.get("multimedia").and_then(|m| m.get("disable-image-generation")) {
            Some(Yaml::Bool(true)) => ImageGeneration::All,
            Some(mode) if mode == "chat" => ImageGeneration::Chat,
            Some(mode) if mode == "passthrough" => ImageGeneration::Passthrough,
            _ => ImageGeneration::Off,
        };
        Ok(Self {
            default: rules("default", false)?,
            default_raw: rules("default-raw", true)?,
            overrides: rules("override", false)?,
            override_raw: rules("override-raw", true)?,
            filter,
            image_generation,
        })
    }

    pub(crate) fn has_rules(&self) -> bool {
        !(self.default.is_empty()
            && self.default_raw.is_empty()
            && self.overrides.is_empty()
            && self.override_raw.is_empty()
            && self.filter.is_empty())
    }
}

/// The invalid value's JSON pointer relative to the `requests` setting.
#[derive(Clone, Debug)]
pub struct RuleError {
    pub pointer: String,
    message: &'static str,
}

impl std::fmt::Display for RuleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "/requests{}: {}", self.pointer, self.message)
    }
}

impl std::error::Error for RuleError {}

fn sequence(v: Option<&Yaml>) -> &[Yaml] {
    v.and_then(Yaml::as_sequence).map(Vec::as_slice).unwrap_or_default()
}

fn values(v: Option<&Yaml>, raw: bool, at: impl Fn() -> String) -> Result<Vec<(String, Param)>, RuleError> {
    v.and_then(Yaml::as_mapping)
        .into_iter()
        .flatten()
        .map(|(key, value)| {
            let path = yaml_key(key);
            let value = Param::from_yaml(value);
            let message = if unported(&path) {
                "unsupported payload rule path"
            } else if raw && !valid_raw(&value) {
                "raw payload rule value must be valid JSON"
            } else {
                return Ok((path, value));
            };
            Err(RuleError {
                pointer: format!("{}/{}", at(), path.replace('~', "~0").replace('/', "~1")),
                message,
            })
        })
        .collect()
}

fn valid_raw(value: &Param) -> bool {
    match value {
        Param::Str(s) => json::valid(s.trim().as_bytes()),
        Param::Float(f) => f.is_finite(),
        _ => true,
    }
}

fn paths(v: Option<&Yaml>, at: impl Fn() -> String) -> Result<Vec<String>, RuleError> {
    sequence(v)
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let path = yaml_str(Some(p));
            if unported(&path) {
                return Err(RuleError {
                    pointer: format!("{}/{i}", at()),
                    message: "unsupported payload rule path",
                });
            }
            Ok(path)
        })
        .collect()
}

fn model_rules(v: Option<&Yaml>, parent: impl Fn() -> String) -> Result<Vec<ModelRule>, RuleError> {
    sequence(v)
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let at = || format!("{}/models/{i}", parent());
            let conditions = |key: &str| {
                sequence(m.get(key))
                    .iter()
                    .enumerate()
                    .map(|(j, c)| values(Some(c), false, || format!("{}/{key}/{j}", at())))
                    .collect::<Result<_, _>>()
            };
            Ok(ModelRule {
                name: yaml_str(m.get("name")),
                protocol: yaml_str(m.get("protocol")),
                from_protocol: yaml_str(m.get("from-protocol")),
                headers: m
                    .get("headers")
                    .and_then(Yaml::as_mapping)
                    .into_iter()
                    .flatten()
                    .map(|(k, v)| (yaml_key(k), yaml_str(Some(v))))
                    .collect(),
                matches: conditions("match")?,
                not_matches: conditions("not-match")?,
                exist: paths(m.get("exist"), || format!("{}/exist", at()))?,
                not_exist: paths(m.get("not-exist"), || format!("{}/not-exist", at()))?,
            })
        })
        .collect()
}

#[cfg(test)]
mod debug_tests {
    use super::*;

    #[test]
    fn debug_output_holds_no_credential_header() {
        let rule = ModelRule {
            headers: vec![
                ("Authorization".into(), "Bearer SEKRET".into()),
                ("User-Agent".into(), "shown".into()),
            ],
            ..Default::default()
        };
        let text = format!("{rule:?}");
        assert!(!text.contains("SEKRET") && text.contains("shown"), "{text}");
    }
}
