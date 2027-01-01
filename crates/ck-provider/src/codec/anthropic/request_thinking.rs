//! Select the Messages thinking form before checking forced tool choices.
use super::Budget;
use crate::boundary::{chat_effort, is};
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};
use crate::thinking::{convert_budget_to_level, convert_level_to_budget, snap_level, wire_level};

pub(in crate::codec::anthropic) enum Thinking {
    Unset,
    Native {
        config: Option<usize>,
        effort: Option<usize>,
    },
    Disabled,
    BetweenTools,
    Enabled(u64, Option<usize>),
    Adaptive(Option<String>, Option<usize>),
}

impl Thinking {
    pub(in crate::codec::anthropic) fn read(
        doc: &Document,
        x: usize,
        default_max: Option<u64>,
        policy: &Budget,
        convert_native: bool,
    ) -> Result<Self> {
        let Some(t) = doc.member(x, "thinking")? else {
            return Ok(Self::Unset);
        };
        let config = doc.member(t, "native")?;
        let effort = doc.member(t, "effort")?;
        let native = is(doc, x, "original_protocol", "anthropic")?;
        if native && !(convert_native && native_needs_conversion(doc, config, effort, policy)?) {
            return Ok(Self::Native { config, effort });
        }
        if config.is_some() && !native && !is(doc, x, "original_protocol", "chat")? {
            return Err(Error::Unsupported);
        }
        let effort = if native {
            effort
        } else {
            effort.or(chat_effort(doc, x, t)?)
        };
        let config = config.filter(|_| native);
        let level = match effort {
            Some(n) if !matches!(doc.node(n)?.value, Value::Null) => level(doc, n)?,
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
            Budget::Supported { support, .. } | Budget::BestEffort(Some(support)) => Some(support.as_ref()),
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
                Some(s) if !s.zero_allowed && !levels.is_empty() => match snap_level("none", levels).as_str() {
                    "none" => Self::Disabled,
                    lowest => Self::Adaptive(Some(lowest.to_owned()), None),
                },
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
                level
                    .filter(|l| *l != "auto")
                    .and_then(|l| wire_level(l, levels))
                    .map(str::to_owned),
                config,
            ));
        }
        Self::manual(doc, default_max, level, budget, support, config)
    }

    fn manual(
        doc: &Document,
        default_max: Option<u64>,
        level: Option<&str>,
        budget: Option<u64>,
        support: Option<&crate::registry::ThinkingSupport>,
        config: Option<usize>,
    ) -> Result<Self> {
        let target = match (level, budget) {
            (None | Some("auto"), Some(budget)) => budget,
            (level, _) => {
                let level = level.filter(|&l| l != "auto").unwrap_or("medium");
                let level = wire_level(level, &[]).expect("known effort");
                convert_level_to_budget(level).expect("wire effort has a budget") as u64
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
        Ok(Self::Enabled(tokens, config))
    }

    pub(in crate::codec::anthropic) fn manual_enabled(&self, doc: &Document) -> Result<bool> {
        match self {
            Self::Enabled(..) => Ok(true),
            Self::Native { config: Some(t), .. } => is(doc, *t, "type", "enabled"),
            _ => Ok(false),
        }
    }

    pub(in crate::codec::anthropic) fn active(&self, doc: &Document) -> Result<bool> {
        match self {
            Self::Enabled(..) | Self::Adaptive(..) => Ok(true),
            Self::Native { config, .. } => Ok(native_type(doc, *config, "enabled")?
                || native_type(doc, *config, "adaptive")?
                || native_type(doc, *config, "auto")?),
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
            Self::Enabled(budget, config) => {
                e.bytes(br#","thinking":{"type":"enabled","budget_tokens":"#)?;
                e.unsigned(*budget)?;
                finish_config(doc, *config, e)
            }
            Self::Disabled => e.bytes(br#","thinking":{"type":"disabled"}"#),
            Self::BetweenTools => e.bytes(br#","thinking":{"type":"between_tools"}"#),
            Self::Adaptive(_, config) => {
                e.bytes(br#","thinking":{"type":"adaptive""#)?;
                finish_config(doc, *config, e)
            }
        }
    }
}

fn native_needs_conversion(
    doc: &Document,
    config: Option<usize>,
    effort: Option<usize>,
    policy: &Budget,
) -> Result<bool> {
    let Budget::Supported {
        support,
        convert_native_effort,
    } = policy
    else {
        return Ok(false);
    };
    if support.min > 0 || support.max > 0 {
        Ok(support.levels.is_empty()
            && ((*convert_native_effort && effort.is_some()) || native_type(doc, config, "adaptive")?))
    } else {
        Ok((support.dynamic_allowed || !support.levels.is_empty()) && native_type(doc, config, "enabled")?)
    }
}

fn native_type(doc: &Document, config: Option<usize>, kind: &str) -> Result<bool> {
    config.map_or(Ok(false), |n| is(doc, n, "type", kind))
}

fn finish_config(doc: &Document, config: Option<usize>, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(config) = config {
        for field in doc.children(config)? {
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            if doc.name_is(name, "type")? || doc.name_is(name, "budget_tokens")? {
                continue;
            }
            e.bytes(b",")?;
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            doc.write(field, e)?;
        }
    }
    e.bytes(b"}")
}

fn level(doc: &Document, n: usize) -> Result<Option<&'static str>> {
    let mut token = String::new();
    let mut chars = doc.chars(n)?;
    while let Some(c) = chars.next_scalar()? {
        if token.len() >= "persistent".len() {
            return Ok(None);
        }
        token.push(c.to_ascii_lowercase());
    }
    Ok(match token.as_str() {
        "none" => Some("none"),
        "auto" => Some("auto"),
        _ => crate::thinking::parse_level_suffix(&token),
    })
}
