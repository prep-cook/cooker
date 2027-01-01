//! Capability validation and normalization (validate.go).

use crate::gostr::GoStr;
use crate::registry::ThinkingSupport;

use super::{
    Capability, Config, Error, ErrorCode, LEVEL_AUTO, LEVEL_HIGH, LEVEL_LOW, LEVEL_MAX, LEVEL_MEDIUM, LEVEL_MINIMAL,
    LEVEL_NONE, LEVEL_XHIGH, Mode, ModelCaps, convert_budget_to_level, convert_level_to_budget, detect_capability,
};

/// `ValidateConfig`: converts between budget and level forms by model capability,
/// clamps to the supported range and rejects what cannot be represented. Budgets are
/// strict only for same-family requests without a suffix.
pub fn validate_config(
    mut config: Config,
    info: Option<&ModelCaps>,
    from: &str,
    to: &str,
    from_suffix: bool,
) -> Result<Config, Error> {
    let from = from.trim().go_lower();
    let to = to.trim().go_lower();
    let model = info
        .map(|i| i.id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or("unknown");
    let Some(support) = info.and_then(|i| i.thinking.as_ref()) else {
        if config.mode != Mode::None {
            return Err(Error {
                code: Some(ErrorCode::ThinkingNotSupported),
                message: "thinking not supported for this model".into(),
                model: model.into(),
            });
        }
        return Ok(config);
    };
    if config.mode == Mode::Level {
        match config.level.trim().to_ascii_lowercase().as_str() {
            LEVEL_NONE => config = Config::none(),
            LEVEL_AUTO => config = Config::auto(),
            level => {
                let Some(level) = wire_level(level, &support.levels) else {
                    return Ok(Config::default());
                };
                if level == LEVEL_NONE {
                    config = Config::none();
                } else if level != config.level {
                    config.level = level.into();
                }
            }
        }
    }
    let capability = detect_capability(info);
    let family_mismatch = info.is_some_and(|i| {
        let kind = i.kind.trim().go_lower();
        !kind.is_empty()
            && ((!from.is_empty() && !is_same_provider_family(&from, &kind))
                || (!to.is_empty() && !is_same_provider_family(&to, &kind)))
    });
    let strict_budget = !from_suffix && !from.is_empty() && is_same_provider_family(&from, &to) && !family_mismatch;
    let mut budget_from_level = false;

    match capability {
        Capability::BudgetOnly if config.mode == Mode::Level => {
            let budget = convert_level_to_budget(&config.level).expect("wire effort has a budget");
            config = Config::budget(budget);
            budget_from_level = true;
        }
        Capability::LevelOnly if config.mode == Mode::Budget => {
            let Some(level) = convert_budget_to_level(config.budget) else {
                return Err(Error::new(
                    ErrorCode::UnknownLevel,
                    format!("budget {} cannot be converted to a valid level", config.budget),
                ));
            };
            config = Config::level(clamp_level(level, info));
        }
        _ => {}
    }

    if config.mode == Mode::Budget && config.budget == 0 {
        config.mode = Mode::None;
        config.level.clear();
    }

    if strict_budget && config.mode == Mode::Budget && !budget_from_level {
        let (min, max) = (support.min, support.max);
        if (min != 0 || max != 0)
            && (config.budget < min || config.budget > max || (config.budget == 0 && !support.zero_allowed))
        {
            return Err(Error::new(
                ErrorCode::BudgetOutOfRange,
                format!("budget {} out of range [{min},{max}]", config.budget),
            ));
        }
    }

    if config.mode == Mode::Auto && !support.dynamic_allowed {
        config = auto_to_mid_range(config, support);
        if config.mode == Mode::Level
            && !support.levels.is_empty()
            && !is_level_supported(&config.level, &support.levels)
        {
            config.level = clamp_level(&config.level, info);
        }
    }

    let can_disable = config.mode == Mode::None && allows_none(support, model);
    if config.mode == Mode::None && to == "claude" {
        config.budget = 0;
        config.level.clear();
        // Adaptive-only Claude models reject thinking off: like other models that
        // cannot be disabled, they fall back to their lowest level (Go ad9e456d). With
        // ZeroAllowed, Budget stays 0 so the applier omits budget_tokens.
        if !can_disable && let Some(lowest) = lowest_supported_level(&support.levels) {
            config.mode = Mode::Level;
            config.level = lowest.into();
        }
    } else {
        if matches!(config.mode, Mode::Budget | Mode::Auto) || config.mode == Mode::None && !can_disable {
            config.budget = clamp_budget(config.budget, support);
        }
        if config.mode == Mode::None
            && !support.levels.is_empty()
            && !can_disable
            && let Some(lowest) = lowest_supported_level(&support.levels)
        {
            config.level = lowest.into();
        }
    }
    Ok(config)
}

fn auto_to_mid_range(mut config: Config, support: &ThinkingSupport) -> Config {
    if !support.levels.is_empty() && support.min == 0 && support.max == 0 {
        return Config::level(LEVEL_MEDIUM);
    }
    let mid = (support.min + support.max) / 2;
    if mid <= 0 && support.zero_allowed {
        config.mode = Mode::None;
        config.budget = 0;
    } else if mid <= 0 {
        config.mode = Mode::Budget;
        config.budget = support.min;
    } else {
        config.mode = Mode::Budget;
        config.budget = mid;
    }
    config
}

pub(crate) const WIRE_LEVELS: [&str; 7] = [
    LEVEL_NONE,
    LEVEL_MINIMAL,
    LEVEL_LOW,
    LEVEL_MEDIUM,
    LEVEL_HIGH,
    LEVEL_XHIGH,
    LEVEL_MAX,
];

fn clamp_level(level: &str, info: Option<&ModelCaps>) -> String {
    let supported = info
        .and_then(|i| i.thinking.as_ref())
        .map(|s| s.levels.as_slice())
        .unwrap_or(&[]);
    snap_level(level, supported)
}

/// The nearest supported effort, taking the lower on a tie.
pub fn snap_level(level: &str, supported: &[String]) -> String {
    if level == LEVEL_AUTO {
        return level.to_owned();
    }
    wire_level(level, supported).unwrap_or(level).to_owned()
}

/// Client modes sort above every wire effort, but cannot themselves be sent.
pub(crate) fn wire_level(level: &str, supported: &[String]) -> Option<&'static str> {
    let level = level.trim();
    let pos = if level.go_eq_fold("ultra") {
        WIRE_LEVELS.len()
    } else if level.go_eq_fold("persistent") {
        WIRE_LEVELS.len() + 1
    } else {
        level_index(level)?
    };
    Some(
        supported
            .iter()
            .filter_map(|s| level_index(s.trim()))
            // Keep thinking on when the model has a positive level.
            .min_by_key(|&idx| (pos != 0 && idx == 0, pos.abs_diff(idx), idx))
            .map_or(WIRE_LEVELS[pos.min(WIRE_LEVELS.len() - 1)], |idx| WIRE_LEVELS[idx]),
    )
}

pub(super) fn allows_none(support: &ThinkingSupport, model: &str) -> bool {
    support.zero_allowed
        || is_level_supported(LEVEL_NONE, &support.levels)
        || crate::registry::pinned()
            .lookup(model)
            .and_then(|info| info.thinking.as_ref())
            .is_some_and(|t| t.zero_allowed || is_level_supported(LEVEL_NONE, &t.levels))
}

fn lowest_supported_level(supported: &[String]) -> Option<&'static str> {
    supported
        .iter()
        .filter_map(|s| level_index(s.trim()))
        .min()
        .map(|idx| WIRE_LEVELS[idx])
}

fn clamp_budget(value: i64, support: &ThinkingSupport) -> i64 {
    if value == -1 {
        return value;
    }
    let (min, max) = (support.min, support.max);
    if value == 0 && !support.zero_allowed {
        return min;
    }
    if min == 0 && max == 0 {
        return value;
    }
    if value < min {
        if value == 0 && support.zero_allowed {
            return 0;
        }
        return min;
    }
    value.min(max)
}

pub(crate) fn is_level_supported(level: &str, supported: &[String]) -> bool {
    supported.iter().any(|s| level.go_eq_fold(s.trim()))
}

fn level_index(level: &str) -> Option<usize> {
    WIRE_LEVELS.iter().position(|l| level.go_eq_fold(l))
}

pub(crate) fn is_budget_capable_provider(provider: &str) -> bool {
    matches!(provider, "gemini" | "antigravity" | "claude")
}

fn is_gemini_family(provider: &str) -> bool {
    matches!(provider, "gemini" | "antigravity")
}

fn is_openai_family(provider: &str) -> bool {
    matches!(provider, "openai" | "openai-response" | "codex")
}

pub(crate) fn is_same_provider_family(from: &str, to: &str) -> bool {
    from == to || (is_gemini_family(from) && is_gemini_family(to)) || (is_openai_family(from) && is_openai_family(to))
}
