//! Validating, holding and looking up the catalog.

use super::*;

/// Go's `%q` for the ASCII IDs the catalog holds.
pub(super) fn go_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn decode_list(value: &Value) -> Result<Vec<Option<Model>>, TypeError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items.iter().map(Model::decode).collect(),
        _ => Err(TypeError),
    }
}

/// `ValidateDevinModelsJSON`: `{"devin": [...]}`, `{"models": [...]}` or a bare array,
/// sanitized and aggregated.
fn validate_models(data: &[u8]) -> Result<Vec<Model>, String> {
    if data.iter().all(u8::is_ascii_whitespace) {
        return Err("empty Devin models payload".into());
    }
    let parsed: Option<Value> = serde_json::from_slice(data).ok();
    if let Some(value) = &parsed {
        // The envelope: a JSON object (or null) whose `devin`/`models` decode.
        let envelope = match value {
            Value::Null => Some((Vec::new(), Vec::new())),
            Value::Object(obj) => {
                let devin = field(obj, "devin").map(decode_list).unwrap_or(Ok(Vec::new()));
                let models = field(obj, "models").map(decode_list).unwrap_or(Ok(Vec::new()));
                match (devin, models) {
                    (Ok(d), Ok(m)) => Some((d, m)),
                    _ => None,
                }
            }
            _ => None,
        };
        if let Some((devin, models)) = envelope {
            let candidates = if devin.is_empty() { models } else { devin };
            if !candidates.is_empty() {
                return sanitize(candidates);
            }
        }
        if let Ok(list) = decode_list(value)
            && !list.is_empty()
        {
            return sanitize(list);
        }
    }
    Err("invalid Devin models JSON: expected non-empty 'devin'/'models' array or model list".into())
}

/// `ValidateDevinModelsJSON` for callers that only need the verdict and the models.
pub fn validate(data: &[u8]) -> Result<Vec<ModelInfo>, String> {
    validate_models(data).map(|models| models.iter().map(Model::info).collect())
}

/// The active catalog (`devinModelsStore`). [`global`] is the process-wide one Go keeps;
/// tests use their own.
pub struct Store {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    pub(super) models: Vec<ModelInfo>,
    pub(super) raw: Vec<u8>,
    revision: u64,
}

impl Store {
    /// An empty store (no catalog loaded).
    pub fn empty() -> Self {
        Self {
            inner: RwLock::new(Inner::default()),
        }
    }

    /// `loadDevinModelsFromBytes`: validates and installs a catalog. `Ok(false)` when
    /// the bytes equal the current catalog; errors carry `source` like Go's.
    pub fn load(&self, data: &[u8], source: &str) -> Result<bool, String> {
        let models = validate_models(data).map_err(|e| format!("{source}: {e}"))?;
        let models: Vec<ModelInfo> = with_builtins(models).iter().map(Model::info).collect();
        let mut inner = self.inner.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.raw == data {
            return Ok(false);
        }
        inner.models = models;
        inner.raw = data.to_vec();
        inner.revision += 1;
        // Registries built from the previous Devin models are stale now.
        super::super::GENERATION.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(true)
    }

    fn current(&self) -> Vec<ModelInfo> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .models
            .clone()
    }

    /// `GetDevinModels`: the loaded catalog, else models.json's `devin` section, else
    /// the static list; built-ins always included.
    pub fn models(&self) -> Vec<ModelInfo> {
        let current = self.current();
        if !current.is_empty() {
            return upsert_builtins(current);
        }
        let section = super::super::pinned().channel("devin");
        if !section.is_empty() {
            return upsert_builtins(section.to_vec());
        }
        upsert_builtins(static_models().to_vec())
    }

    /// `LookupDevinModel`: by namespaced or bare ID, case-insensitive; an effort variant
    /// falls back to its base model.
    pub fn lookup(&self, id: &str) -> Option<ModelInfo> {
        let clean = id.trim().go_lower();
        let clean = clean.strip_prefix("devin/").unwrap_or(&clean).to_owned();
        if clean.is_empty() {
            return None;
        }
        let mut models = self.current();
        if models.is_empty() {
            models = self.models();
        }
        let bare = |m: &ModelInfo| m.id.strip_prefix("devin/").unwrap_or(&m.id).go_lower();
        if let Some(m) = models.iter().find(|m| bare(m) == clean) {
            return Some(m.clone());
        }
        if let Some(m) = upsert_builtins(Vec::new()).into_iter().find(|m| bare(m) == clean) {
            return Some(m);
        }
        let (base, _) = split_model_id(&clean);
        if base != clean && !base.is_empty() {
            return models.into_iter().find(|m| bare(m) == base);
        }
        None
    }

    /// `GetDevinModelsSnapshot`: the raw catalog bytes and their revision.
    pub fn snapshot(&self) -> (Vec<u8>, u64) {
        let inner = self.inner.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        (inner.raw.clone(), inner.revision)
    }
}

/// `WithDevinBuiltins` over already rendered models.
fn upsert_builtins(models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let builtin = builtin_swe16_slow().info();
    let key = builtin.id.go_lower();
    let mut out: Vec<ModelInfo> = models
        .into_iter()
        .filter(|m| {
            let id = m.id.trim();
            !id.is_empty() && id.go_lower() != key
        })
        .collect();
    out.push(builtin);
    out
}

/// The process-wide catalog, loaded from the embedded `devin_models.json` on first use.
pub fn global() -> &'static Store {
    static GLOBAL: LazyLock<Store> = LazyLock::new(|| {
        let store = Store::empty();
        if let Err(e) = store.load(EMBEDDED, "embed") {
            tracing::warn!(
                "registry: failed to parse embedded devin_models.json (will rely on static fallback and remote refresh): {e}"
            );
        }
        store
    });
    &GLOBAL
}

/// `GetDevinModels` on the process-wide catalog.
pub fn models() -> Vec<ModelInfo> {
    global().models()
}

/// `LookupDevinModel` on the process-wide catalog.
pub fn lookup(id: &str) -> Option<ModelInfo> {
    global().lookup(id)
}
