//! Which models take a reasoning effort, and how Anthropic models are asked to think.
//!
//! One pure function, [`supports_effort`], decides for every protocol: a request for a
//! model it rejects carries no effort field at all, so a model without reasoning never
//! sees a parameter it may refuse. `models.list` reports the same answer to clients.

use d1v_proto::Effort;

/// How an Anthropic Messages request asks a Claude model to think.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeThinking {
    /// Claude 4.6 and later (and the Fable / Mythos lines): `thinking: {type:
    /// "adaptive"}` with `output_config.effort`. These models reject `budget_tokens`.
    Adaptive,
    /// Claude 3.7 Sonnet and Claude 4.0–4.5: `thinking: {type: "enabled",
    /// budget_tokens}`.
    Budget,
}

/// Thinking tokens per level for [`ClaudeThinking::Budget`] models. The API wants at
/// least 1,024 and less than `max_tokens`.
pub fn thinking_budget(effort: Effort) -> u32 {
    match effort {
        Effort::Low => 2_048,
        Effort::Medium => 8_192,
        Effort::High => 24_576,
    }
}

/// The smallest `budget_tokens` the Anthropic API accepts.
pub const MIN_THINKING_BUDGET: u32 = 1_024;

/// The model id without a vendor or region prefix (`openai/gpt-5`,
/// `us.anthropic.claude-sonnet-4-5`), lower-cased.
fn bare(model: &str) -> String {
    let model = model.trim().to_ascii_lowercase();
    let model = model.rsplit('/').next().unwrap_or(&model).to_string();
    match model.find("claude-") {
        Some(start) => model[start..].to_string(),
        None => model,
    }
}

/// A leading version number: digits, then the end or a non-alphanumeric character.
fn leading_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    let after = text[digits.len()..].chars().next();
    if digits.is_empty() || after.is_some_and(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    digits.parse().ok()
}

/// How a Claude model thinks, from its id; `None` for models without extended
/// thinking (Claude 3.5 and older, and anything that is not Claude).
pub fn claude_thinking(model: &str) -> Option<ClaudeThinking> {
    let model = bare(model);
    let rest = model.strip_prefix("claude-")?;
    // `claude-3-7-sonnet-…`: the only 3.x model with extended thinking.
    if rest.starts_with("3-7-sonnet") || rest.starts_with("3.7-sonnet") {
        return Some(ClaudeThinking::Budget);
    }
    let (family, version) = rest.split_once('-')?;
    match family {
        "fable" | "mythos" => return Some(ClaudeThinking::Adaptive),
        "opus" | "sonnet" | "haiku" => {}
        _ => return None,
    }
    let major = leading_number(version)?;
    let after_major = &version[major.to_string().len()..];
    // A minor version is a short number after `-` or `.`; a date suffix (`-20250929`)
    // is not one.
    let minor = after_major
        .strip_prefix(['-', '.'])
        .and_then(|text| {
            let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
            (digits.len() <= 2).then(|| leading_number(text)).flatten()
        })
        .unwrap_or(0);
    match (major, minor) {
        (0..=3, _) => None,
        (4, 0..=5) => Some(ClaudeThinking::Budget),
        _ => Some(ClaudeThinking::Adaptive),
    }
}

/// Whether a model takes a reasoning effort (`low`, `medium`, `high`).
///
/// Reasoning-capable families: OpenAI `gpt-5` and later, `o1` (not `o1-mini` /
/// `o1-preview`), `o3`, `o4` and later o-series, `codex*`; Claude models with extended
/// thinking ([`claude_thinking`]); Gemini 2.5 and later; `grok-3-mini`. Everything else
/// (Kimi, DeepSeek, Qwen, GLM, GPT-4.x, ...) gets no effort field.
pub fn supports_effort(model: &str) -> bool {
    if claude_thinking(model).is_some() {
        return true;
    }
    let model = bare(model);
    if model.starts_with("codex") || model.starts_with("grok-3-mini") {
        return true;
    }
    if let Some(rest) = model.strip_prefix("gpt-") {
        return leading_number(rest).is_some_and(|major| major >= 5);
    }
    if let Some(rest) = model.strip_prefix("gemini-") {
        let major = leading_number(rest);
        let minor = rest
            .split_once('.')
            .and_then(|(_, minor)| leading_number(minor))
            .unwrap_or(0);
        return major.is_some_and(|major| major > 2 || (major == 2 && minor >= 5));
    }
    if let Some(rest) = model.strip_prefix('o') {
        return match leading_number(rest) {
            Some(1) => !(rest.starts_with("1-mini") || rest.starts_with("1-preview")),
            Some(major) => major >= 3,
            None => false,
        };
    }
    false
}

/// The effort to send for this request, or `None` when the model does not take one.
pub fn effort_for(model: &str, effort: Option<Effort>) -> Option<Effort> {
    effort.filter(|_| supports_effort(model))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_support_table() {
        let yes = [
            "gpt-5",
            "gpt-5.1-codex",
            "openai/gpt-5-mini",
            "GPT-6",
            "o1",
            "o3",
            "o3-mini",
            "o4-mini",
            "codex-mini-latest",
            "claude-opus-4-1",
            "claude-sonnet-4-5-20250929",
            "claude-haiku-4-5",
            "claude-3-7-sonnet-latest",
            "claude-opus-4-6",
            "claude-opus-5-5",
            "claude-sonnet-5",
            "claude-fable-5-2",
            "us.anthropic.claude-sonnet-4-6",
            "anthropic/claude-opus-4.7",
            "gemini-2.5-pro",
            "gemini-3-flash",
            "grok-3-mini",
        ];
        let no = [
            "gpt-4.1",
            "gpt-4o",
            "gpt-50x",
            "o1-mini",
            "o1-preview",
            "omni-moderation",
            "kimi-k2.6",
            "deepseek-chat",
            "deepseek-reasoner",
            "qwen3-coder",
            "glm-4.6",
            "claude-3-5-sonnet-latest",
            "claude-3-opus",
            "gemini-2.0-flash",
            "grok-4",
            "",
        ];
        for model in yes {
            assert!(supports_effort(model), "{model} should take an effort");
        }
        for model in no {
            assert!(!supports_effort(model), "{model} should not take an effort");
        }
    }

    #[test]
    fn claude_thinking_styles() {
        use ClaudeThinking::*;
        let cases = [
            ("claude-3-7-sonnet-20250219", Some(Budget)),
            ("claude-opus-4-20250514", Some(Budget)),
            ("claude-sonnet-4-5", Some(Budget)),
            ("claude-sonnet-4-5-20250929", Some(Budget)),
            ("claude-haiku-4-5", Some(Budget)),
            ("claude-opus-4-6", Some(Adaptive)),
            ("claude-sonnet-4-6", Some(Adaptive)),
            ("claude-opus-4-8", Some(Adaptive)),
            ("claude-opus-5-5", Some(Adaptive)),
            ("claude-haiku-5-5", Some(Adaptive)),
            ("claude-mythos-5-2", Some(Adaptive)),
            ("claude-3-5-haiku", None),
            ("kimi-k2.6", None),
        ];
        for (model, style) in cases {
            assert_eq!(claude_thinking(model), style, "{model}");
        }
    }

    #[test]
    fn effort_is_dropped_for_models_without_reasoning() {
        assert_eq!(effort_for("gpt-5", Some(Effort::Low)), Some(Effort::Low));
        assert_eq!(effort_for("kimi-k2.6", Some(Effort::Low)), None);
        assert_eq!(effort_for("gpt-5", None), None);
        assert!(thinking_budget(Effort::Low) >= MIN_THINKING_BUDGET);
        assert!(thinking_budget(Effort::Low) < thinking_budget(Effort::Medium));
        assert!(thinking_budget(Effort::Medium) < thinking_budget(Effort::High));
    }
}
