//! The source tables (`SourceTables`) the flat index is built from: test fixtures, and the
//! bundled `data/source-tables.json.gz` that `data/source-index.rs` is generated from.
//!
//! `data/source-tables.json.gz` is produced at development time:
//! 1. AI-gateway's `services/routing/model-catalog/scripts/build-tables.mjs` runs the
//!    extension's `buildSourceTables` over the exactly pinned packages `@opencode-ai/models`
//!    0.0.117 and `modelparams` 0.0.72 (both MIT).
//! 2. `tools/reduce-tables.py` then keeps only the members the index reads.
//!
//! The server never fetches or parses data: it reads the generated statics.

use std::io::Read;

use serde_json::Value;

use super::Site;

/// The reduced, gzip-compressed SourceTables JSON.
const BUNDLED: &[u8] = include_bytes!("../../data/source-tables.json.gz");

/// One degraded data shape (`DegradedSource`); `scope: None` means the whole site.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DegradedSource {
    pub site: Site,
    pub reason: String,
}

/// `SourceTables`.
#[derive(Debug, Default)]
pub struct SourceTables {
    /// models.dev `providers` (provider id -> provider entry with `models`).
    pub models_dev_providers: Value,
    /// models.dev unified canonical `models` (full canonical id -> record).
    pub models_dev_models: Value,
    /// modelparams `catalog` (a list of records).
    pub modelparams_catalog: Value,
    pub models_dev_version: Option<String>,
    pub models_dev_generated_at: Option<String>,
    pub modelparams_version: Option<String>,
    pub degraded: Vec<DegradedSource>,
}

impl SourceTables {
    /// The bundled tables. A bundle that cannot be decoded degrades both sites instead of
    /// failing, so external chain entries resolve to nothing and the registered rows stand.
    pub fn bundled() -> Self {
        Self::decode(BUNDLED)
    }

    pub(crate) fn decode(gz: &[u8]) -> Self {
        let mut text = Vec::new();
        let parsed = flate2::read::GzDecoder::new(gz)
            .read_to_end(&mut text)
            .map_err(|e| e.to_string())
            .and_then(|_| serde_json::from_slice::<Value>(&text).map_err(|e| e.to_string()));
        match parsed {
            Ok(value) => Self::from_value(value),
            Err(reason) => Self::degraded(&reason),
        }
    }

    fn degraded(reason: &str) -> Self {
        Self {
            degraded: [Site::ModelsDev, Site::Modelparams]
                .into_iter()
                .map(|site| DegradedSource {
                    site,
                    reason: format!("bundled source tables unreadable: {reason}"),
                })
                .collect(),
            ..Self::default()
        }
    }

    /// Tables from a SourceTables JSON value (the generator's output shape).
    pub fn from_value(mut value: Value) -> Self {
        let mut take = |path: &[&str]| -> Value {
            let mut cur = &mut value;
            for key in path {
                match cur.get_mut(*key) {
                    Some(next) => cur = next,
                    None => return Value::Null,
                }
            }
            cur.take()
        };
        let models_dev_providers = take(&["modelsDev", "providers"]);
        let models_dev_models = take(&["modelsDev", "models"]);
        let modelparams_catalog = take(&["modelparams", "catalog"]);
        let text = |v: Value| v.as_str().map(str::to_owned);
        let models_dev_version = text(take(&["modelsDevVersion"]));
        let models_dev_generated_at = text(take(&["modelsDevGeneratedAt"]));
        let modelparams_version = text(take(&["modelparamsVersion"]));
        Self {
            models_dev_providers,
            models_dev_models,
            modelparams_catalog,
            models_dev_version,
            models_dev_generated_at,
            modelparams_version,
            degraded: Vec::new(),
        }
    }
}
