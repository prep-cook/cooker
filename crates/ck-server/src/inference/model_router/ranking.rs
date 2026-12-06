// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/model_router.rs.
use super::{Entry, Tier, benchmarks::Catalog};
use ck_provider::{json, registry::dynamic::Spec};

const JUDGE_TEXT: usize = 4000;
pub(crate) const TOP_DIFFICULTY: f64 = 4.0;
const LEVELS: [&str; 6] = ["minimal", "low", "medium", "high", "xhigh", "max"];

/// One model at one effort, with its measured capability and cost at the user's prices.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Variant {
    /// The route sent on: the model ID, with an effort suffix when the measurement has one.
    pub(crate) pattern: String,
    pub(crate) model: String,
    pub(crate) index: f64,
    cost: f64,
}

/// Go `thinking.ParseSuffix` without trimming: `(base, Some(suffix))`.
pub(super) fn split_suffix(model: &str) -> (&str, Option<&str>) {
    match model.rfind('(') {
        Some(open) if model.ends_with(')') => (&model[..open], Some(&model[open + 1..model.len() - 1])),
        _ => (model, None),
    }
}

/// The measured variants of `spec` its route can send. `entry` is its configured
/// candidate, if any: its suffix keeps only that effort, its `aa` names the measurements.
pub(super) fn variants(spec: &Spec, entry: Option<&Entry>, catalog: &Catalog) -> Vec<Variant> {
    let pin = entry
        .and_then(|e| split_suffix(&e.model).1)
        .map(|p| p.trim().to_ascii_lowercase());
    let measured = match entry.filter(|e| !e.aa.is_empty()) {
        Some(e) => catalog.variants(&e.aa),
        None => match catalog.variants(&spec.display_name) {
            [] => catalog.variants(&spec.id),
            found => found,
        },
    };
    let id = &spec.id;
    measured
        .iter()
        .filter_map(|m| {
            let level = m.level.as_deref();
            let pattern = match (pin.as_deref(), level) {
                (Some(pin), Some(level)) if level != pin => return None,
                (Some(pin), _) => format!("{id}({pin})"),
                (None, None) => id.clone(),
                (None, Some("off")) => match &spec.thinking {
                    None => id.clone(),
                    Some(t) if t.zero_allowed => format!("{id}(none)"),
                    Some(_) => return None,
                },
                // A level this route does not offer (Claude `max` on a route that tops out
                // at `xhigh`) or a label that is no effort.
                (None, Some(level)) => match &spec.thinking {
                    Some(t)
                        if LEVELS.contains(&level) && (t.levels.is_empty() || t.levels.iter().any(|l| l == level)) =>
                    {
                        format!("{id}({level})")
                    }
                    _ => return None,
                },
            };
            let cost = match entry.and_then(|e| e.price) {
                Some(price) if price > 0.0 && m.blended_price > 0.0 => m.task_cost * price / m.blended_price,
                _ => m.task_cost,
            };
            Some(Variant {
                pattern,
                model: id.clone(),
                index: m.index,
                cost,
            })
        })
        .collect()
}

pub(super) fn cheaper(a: &&Variant, b: &&Variant) -> std::cmp::Ordering {
    a.cost.total_cmp(&b.cost).then(b.index.total_cmp(&a.index))
}

/// How far below the requirement a variant's index may be and still meet it: index gaps
/// this small are within benchmark noise, and a cheaper variant should not lose to one
/// that costs much more for them.
// ponytail: a fixed point; per-benchmark confidence intervals if Artificial Analysis
// publishes them.
const INDEX_TOLERANCE: f64 = 1.0;

/// The index a variant needs for `difficulty` (0..4) under `tier`, less
/// [`INDEX_TOLERANCE`]. The requirement maps difficulty linearly onto the index range of
/// the cost/capability Pareto front: its top is the best index, its bottom the cheapest
/// variant's (which no variant dominates), so dominated variants never stretch the scale.
pub(super) fn requirement(pool: &[Variant], difficulty: f64, tier: Tier) -> Option<f64> {
    let low = pool.iter().min_by(cheaper)?.index;
    let high = pool.iter().map(|v| v.index).fold(f64::NEG_INFINITY, f64::max);
    let share = (difficulty / TOP_DIFFICULTY + tier.shift()).clamp(0.0, 1.0);
    Some(low + share * (high - low) - INDEX_TOLERANCE)
}

/// The cheapest variant whose index meets `need`.
pub(super) fn cheapest(pool: &[Variant], need: f64) -> Option<&Variant> {
    pool.iter().filter(|v| v.index >= need).min_by(cheaper)
}

/// Whether an input item is the user's: it has the `user` role, or it is a Responses
/// `message` that omits its role (developer, system and assistant items name theirs).
fn is_user(item: &json::Res) -> bool {
    let role = item.get("role").str();
    role == "user" || (role.is_empty() && item.get("type").str() == "message")
}

/// The tags around a client's reminder block (Claude Code's date and memory notes).
const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

/// `text` without its complete reminder blocks, trimmed: they are the client's notes to the
/// model, not the user's words. An unclosed tag is kept as written. One pass over `text`.
fn without_reminders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(REMINDER_OPEN) {
        let Some(len) = rest[start..].find(REMINDER_CLOSE) else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + len + REMINDER_CLOSE.len()..];
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// The text of the request's latest user message (Chat Completions, Responses, Messages or
/// Gemini) without reminder blocks, truncated to [`JUDGE_TEXT`] bytes. A turn left without
/// text (a tool result with a reminder appended) yields to the user message before it; text
/// beside a tool result is kept.
pub(crate) fn last_user_text(body: &[u8]) -> String {
    let mut out = String::new();
    for key in ["messages", "input", "contents"] {
        let list = json::get(body, key);
        if !list.exists() {
            continue;
        }
        out = if list.kind == json::Kind::String {
            without_reminders(&list.str())
        } else {
            list.array()
                .into_iter()
                .rev()
                .filter(is_user)
                .find_map(|turn| {
                    let content = turn.get("content");
                    let text = if content.kind == json::Kind::String {
                        without_reminders(&content.str())
                    } else {
                        let parts = if content.exists() { content } else { turn.get("parts") };
                        parts
                            .array()
                            .iter()
                            .map(|p| p.get("text"))
                            .filter(|t| t.kind == json::Kind::String)
                            .map(|t| without_reminders(&t.str()))
                            .filter(|t| !t.is_empty())
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    (!text.is_empty()).then_some(text)
                })
                .unwrap_or_default()
        };
        break;
    }
    if out.len() > JUDGE_TEXT {
        let mut end = JUDGE_TEXT;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// The client's effort: the router suffix (`smart(high)`), else the body's.
pub(super) fn effort(suffix: Option<&str>, body: &[u8]) -> String {
    if let Some(s) = suffix.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_ascii_lowercase();
    }
    [
        "reasoning_effort",
        "reasoning.effort",
        "output_config.effort",
        "generationConfig.thinkingConfig.thinkingLevel",
    ]
    .iter()
    .map(|path| json::get(body, *path))
    .find(|v| v.kind == json::Kind::String)
    .map(|v| v.str().trim().to_ascii_lowercase())
    .unwrap_or_default()
}

/// Difficulty from request signals, only when the judge gives no grade: tools mean agentic
/// work, a long context means more to reason over, a short tool-free prompt is trivial.
pub(super) fn heuristic(body: &[u8], tokens: usize) -> f64 {
    let tools = json::get(body, "tools.0").exists();
    match (tools, tokens) {
        (false, t) if t < 1_000 => 0.0,
        (tools, t) => 1.0 + f64::from(u8::from(tools)) + f64::from(u8::from(t >= 50_000)),
    }
}

/// Base64 runs at least this long are attachments (images, documents), not text.
const ATTACHMENT_RUN: usize = 4096;
/// What one attachment counts as: about one image at Claude's and GPT's rates.
const ATTACHMENT_TOKENS: usize = 1600;

/// The request's input tokens, estimated in one pass: 4 bytes a token for text, and
/// [`ATTACHMENT_TOKENS`] for each base64 attachment, whose bytes are no measure of its
/// tokens (a 1 MB screenshot is not 250,000 tokens).
// ponytail: a byte heuristic; a tokenizer per candidate if context fits misjudge.
pub(crate) fn estimate_tokens(body: &[u8]) -> usize {
    let (mut attached, mut attachments, mut run) = (0, 0, 0);
    for &b in body {
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=') {
            run += 1;
            continue;
        }
        if run >= ATTACHMENT_RUN {
            attached += run;
            attachments += 1;
        }
        run = 0;
    }
    if run >= ATTACHMENT_RUN {
        attached += run;
        attachments += 1;
    }
    (body.len() - attached) / 4 + attachments * ATTACHMENT_TOKENS
}

/// Whether the request ends with a new user message (Chat Completions, Responses,
/// Messages or Gemini), rather than tool results inside an agent loop.
pub(crate) fn fresh_turn(body: &[u8]) -> bool {
    for key in ["messages", "input", "contents"] {
        let list = json::get(body, key);
        if !list.exists() {
            continue;
        }
        if list.kind == json::Kind::String {
            return true;
        }
        let Some(last) = list.array().pop() else {
            return false;
        };
        if !is_user(&last) {
            return false;
        }
        let content = last.get("content");
        if content.kind == json::Kind::String {
            return true;
        }
        let parts = if content.exists() { content } else { last.get("parts") }.array();
        // Claude Code appends text reminders to tool results: any tool result means a loop.
        let tool_result = parts.iter().any(|p| {
            matches!(&*p.get("type").str(), "tool_result" | "function_call_output")
                || p.get("functionResponse").exists()
        });
        return !tool_result && parts.iter().any(|p| p.get("text").kind == json::Kind::String);
    }
    false
}

/// How the client's effort moves the difficulty.
pub(super) fn effort_shift(effort: &str) -> f64 {
    match effort {
        "none" | "minimal" | "low" => -1.0,
        "high" => 1.0,
        "xhigh" | "max" => 2.0,
        _ => 0.0,
    }
}
