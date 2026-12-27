//! Select the Messages thinking form before checking forced tool choices.
use super::Budget;
use crate::boundary::{chat_effort, is};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};
use crate::thinking::{convert_budget_to_level, convert_level_to_budget, snap_level};

pub(in crate::codec::anthropic) enum Thinking {
    Unset,
    Native {
        config: Option<usize>,
        effort: Option<usize>,
    },
    Disabled,
    BetweenTools,
    Enabled(u64),
    Adaptive(Option<String>),
}

impl Thinking {
    pub(in crate::codec::anthropic) fn read(
        doc: &Document,
        x: usize,
        default_max: Option<u64>,
        policy: &Budget,
    ) -> Result<Self> {
        let Some(t) = doc.member(x, "thinking")? else {
            return Ok(Self::Unset);
        };
        let config = doc.member(t, "native")?;
        let effort = doc.member(t, "effort")?;
        if is(doc, x, "original_protocol", "anthropic")? {
            return Ok(Self::Native { config, effort });
        }
        if config.is_some() && !is(doc, x, "original_protocol", "chat")? {
            return Err(Error::Unsupported);
        }
        let effort = effort.or(chat_effort(doc, x, t)?);
        let level = match effort {
            Some(n) if !matches!(doc.node(n)?.value, Value::Null) => match level(doc, n) {
                Err(Error::Schema) if matches!(policy, Budget::BestEffort(_)) => None,
                result => Some(result?),
            },
            _ => None,
        };
        let budget = doc.member(t, "budget_tokens")?.map(|n| doc.unsigned(n)).transpose()?;
        let enabled = doc.member(t, "enabled")?;
        if enabled.is_none() && budget.is_none() && level.is_none() {
            return Ok(Self::Unset);
        }
        let support = match policy {
            Budget::Unknown => None,
            Budget::Unsupported | Budget::BestEffort(None) => return Ok(Self::Unset),
            Budget::Supported(s) | Budget::BestEffort(Some(s)) => Some(s.as_ref()),
        };
        let levels = support.map_or(&[][..], |s| s.levels.as_slice());
        if level == Some("none")
            || matches!(
                enabled.map(|n| doc.node(n)).transpose()?.map(|node| node.value),
                Some(Value::Bool(false))
            )
        {
            return Ok(match support {
                Some(s) if s.disable_type == "between_tools" => Self::BetweenTools,
                Some(s) if !s.zero_allowed && !levels.is_empty() => Self::Adaptive(Some(snap_level("low", levels))),
                _ => Self::Disabled,
            });
        }
        // Hybrid models also take budgets, but prefer adaptive thinking for translated effort.
        if !levels.is_empty()
            || support.is_some_and(|s| s.dynamic_allowed && s.min == 0 && s.max == 0)
            || (support.is_none() && budget.is_none() && level.is_none())
        {
            let level = level.or_else(|| budget.and_then(|n| convert_budget_to_level(i64::try_from(n).ok()?)));
            return Ok(Self::Adaptive(
                level.filter(|l| *l != "auto").map(|l| snap_level(l, levels)),
            ));
        }
        Self::manual(doc, default_max, level, budget, support)
    }

    fn manual(
        doc: &Document,
        default_max: Option<u64>,
        level: Option<&str>,
        budget: Option<u64>,
        support: Option<&crate::registry::ThinkingSupport>,
    ) -> Result<Self> {
        let target = match (level, budget) {
            (None | Some("auto"), Some(budget)) => budget,
            (level, _) => {
                let level = level.filter(|&l| l != "auto").unwrap_or("medium");
                convert_level_to_budget(level).ok_or(Error::Schema)? as u64
            }
        };
        let root = doc.root();
        let limit = doc
            .member(root, "max_tokens")?
            .or(doc.member(root, "max_completion_tokens")?)
            .map(|n| doc.unsigned(n))
            .transpose()?
            .or(default_max);
        let min = support.map_or(1024, |s| s.min.max(1024) as u64);
        let mut tokens = target.max(min);
        if let Some(max) = support.map(|s| s.max).filter(|&max| max > 0) {
            tokens = tokens.min(max as u64);
        }
        if let Some(max) = limit {
            if max <= min {
                return Ok(Self::Disabled);
            }
            tokens = tokens.min(max - 1);
        }
        Ok(Self::Enabled(tokens))
    }

    pub(in crate::codec::anthropic) fn manual_enabled(&self, doc: &Document) -> Result<bool> {
        match self {
            Self::Enabled(_) => Ok(true),
            Self::Native { config: Some(t), .. } => is(doc, *t, "type", "enabled"),
            _ => Ok(false),
        }
    }

    pub(in crate::codec::anthropic) fn write(&self, doc: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
        match self {
            Self::Unset | Self::Native { config: None, .. } => Ok(()),
            Self::Native { config: Some(n), .. } => {
                e.bytes(b",\"thinking\":")?;
                doc.write(*n, e)
            }
            Self::Enabled(budget) => {
                e.bytes(br#","thinking":{"type":"enabled","budget_tokens":"#)?;
                e.unsigned(*budget)?;
                e.bytes(b"}")
            }
            Self::Disabled => e.bytes(br#","thinking":{"type":"disabled"}"#),
            Self::BetweenTools => e.bytes(br#","thinking":{"type":"between_tools"}"#),
            Self::Adaptive(_) => e.bytes(br#","thinking":{"type":"adaptive"}"#),
        }
    }
}

fn level(doc: &Document, n: usize) -> Result<&'static str> {
    let mut token = String::new();
    let mut chars = doc.chars(n)?;
    while let Some(c) = chars.next_scalar()? {
        if token.len() >= "minimal".len() {
            return Err(Error::Schema);
        }
        token.push(c.to_ascii_lowercase());
    }
    match token.as_str() {
        "none" => Ok("none"),
        "auto" => Ok("auto"),
        _ => crate::thinking::parse_level_suffix(&token).ok_or(Error::Schema),
    }
}
