// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/aa.rs.
//! Artificial Analysis benchmarks (https://artificialanalysis.ai/), shared as immutable snapshots.

mod refresh;
pub(crate) use refresh::BenchmarkUpdater;
#[cfg(test)]
pub(crate) use refresh::{Generation, finish_round};

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Model {
    pub name: String,
    pub model_creator: Option<Creator>,
    pub evaluations: Option<Evaluations>,
    pub artificial_analysis_intelligence_index_cost: Option<IndexCost>,
    pub pricing: Option<Pricing>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Creator {
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Evaluations {
    pub artificial_analysis_intelligence_index: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct IndexCost {
    pub cost_per_task: Option<TaskCost>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskCost {
    pub total_cost: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Pricing {
    pub price_1m_input_tokens: Option<f64>,
    pub price_1m_output_tokens: Option<f64>,
}

/// One measured variant: a model at one effort, as AA names it ("GPT-6.1 Sol (High)").
#[derive(Debug, Clone, PartialEq)]
pub struct Measured {
    /// The effort label: `high`, `max`, `off` (AA's "Non-reasoning"); `None` unlabeled.
    pub level: Option<String>,
    pub index: f64,
    /// USD per AA benchmark task, reasoning tokens included.
    pub task_cost: f64,
    /// AA's 3:1 blended list price per million tokens; 0 when unknown.
    pub blended_price: f64,
}

/// The catalog file layout (`{fetchedAt, data}`, `fetchedAt` in Unix milliseconds).
#[derive(Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    fetched_at: u64,
    data: Vec<Model>,
}

/// Measured variants by normalized model name.
#[derive(Default)]
pub struct Catalog {
    fetched_at: u64,
    by_name: HashMap<String, Vec<Measured>>,
}

/// AA's 3:1 blend of input and output prices.
pub fn blend(input: f64, output: f64) -> f64 {
    (3.0 * input + output) / 4.0
}

/// Lower-cased ASCII letters and digits only: "Claude Opus 5.5" and `claude-opus-5-5`
/// both become `claudeopus55`.
pub fn norm(s: &str) -> String {
    s.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The name without its trailing `(…)` and the effort label inside: "GPT-6.1 Sol (High)"
/// is `("GPT-6.1 Sol", Some("high"))`, "Claude Opus 5.5 (Max, Default Fallback)" `max`,
/// "X (Non-reasoning)" `off`.
fn split_level(name: &str) -> (&str, Option<String>) {
    let trimmed = name.trim_end();
    let Some(open) = trimmed.strip_suffix(')').and_then(|s| s.rfind('(')) else {
        return (trimmed, None);
    };
    let inner = &trimmed[open + 1..trimmed.len() - 1];
    let mut label = inner.split(',').next().unwrap_or_default().trim().to_ascii_lowercase();
    if let Some(rest) = label.strip_suffix("with fallback") {
        label = rest.trim().to_owned();
    }
    let label = if label == "non-reasoning" {
        "off".to_owned()
    } else {
        label
    };
    (trimmed[..open].trim_end(), Some(label).filter(|l| !l.is_empty()))
}

impl Catalog {
    fn new(file: &File) -> Option<Self> {
        let mut by_name: HashMap<String, Vec<Measured>> = HashMap::new();
        for m in &file.data {
            let index = m
                .evaluations
                .as_ref()
                .and_then(|e| e.artificial_analysis_intelligence_index);
            let task_cost = m
                .artificial_analysis_intelligence_index_cost
                .as_ref()
                .and_then(|c| c.cost_per_task.as_ref())
                .and_then(|c| c.total_cost);
            let (Some(index), Some(task_cost)) = (index, task_cost) else {
                continue;
            };
            let (base, level) = split_level(&m.name);
            let price = m.pricing.as_ref();
            let measured = Measured {
                level,
                index,
                task_cost,
                blended_price: blend(
                    price.and_then(|p| p.price_1m_input_tokens).unwrap_or(0.0),
                    price.and_then(|p| p.price_1m_output_tokens).unwrap_or(0.0),
                ),
            };
            // "Kimi K3" by Kimi also answers to `K3`.
            let base = norm(base);
            if base.is_empty() || !index.is_finite() || index < 0.0 || !task_cost.is_finite() || task_cost < 0.0 {
                continue;
            }
            let creator = norm(
                m.model_creator
                    .as_ref()
                    .and_then(|c| c.name.as_deref())
                    .unwrap_or_default(),
            );
            if let Some(short) = base
                .strip_prefix(creator.as_str())
                .filter(|s| !creator.is_empty() && !s.is_empty())
            {
                by_name.entry(short.to_owned()).or_default().push(measured.clone());
            }
            by_name.entry(base).or_default().push(measured);
        }
        (!by_name.is_empty()).then_some(Self {
            fetched_at: file.fetched_at,
            by_name,
        })
    }

    /// Every measured effort of the model named `name` (a display name or ID).
    pub(crate) fn variants(&self, name: &str) -> &[Measured] {
        self.by_name.get(&norm(name)).map(Vec::as_slice).unwrap_or_default()
    }
}

const CACHE_LIMIT: u64 = 16 << 20;

fn load(path: &Path) -> Option<Catalog> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let cache = options.open(path).ok()?;
    if !cache.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    cache.take(CACHE_LIMIT + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > CACHE_LIMIT {
        return None;
    }
    let file: File = serde_json::from_slice(&bytes).ok()?;
    Catalog::new(&file)
}
