//! Compaction policy (spec section 5): token estimates, the trigger ceiling, where to
//! cut, and the summary prompt. The model call itself is driven by the turn loop.

use d1v_core::ChatMessage;
use d1v_proto::ToolDescriptor;

use crate::history::Entry;

/// OC `CHARS_PER_TOKEN`.
pub const CHARS_PER_TOKEN: u64 = 4;
pub const RESERVE_MIN: u64 = 16_000;
pub const RESERVE_SHARE: f64 = 0.15;
/// Tokens of recent conversation kept verbatim (OC `keep`).
pub const KEEP_TOKENS: u64 = 15_000;
/// OC `TRANSCRIPT_CLIP`: tool output kept from each end when history is sent as text.
pub const TRANSCRIPT_CLIP: usize = 2_000;
/// OC `SUMMARY_OUTPUT_FLOOR`, used as the cap of the summary request.
pub const SUMMARY_OUTPUT_TOKENS: u32 = 32_000;

pub const OUTPUT_TOKEN_FALLBACK: u32 = 32_000;
pub const OUTPUT_TOKEN_MAX: u32 = 256_000;
pub const OUTPUT_TOKEN_MIN: u32 = 1_024;
const ESTIMATE_ERROR: f64 = 0.15;
const WINDOW_HEADROOM: f64 = 0.01;

/// `round(chars / 4)`.
pub fn estimate_text(text: &str) -> u64 {
    let chars = text.chars().count() as u64;
    (chars + CHARS_PER_TOKEN / 2) / CHARS_PER_TOKEN
}

/// Rough cost of one attached picture. Providers bill screenshots of this size (long edge
/// up to about 1568 px) at roughly 1,000 to 1,600 tokens.
pub const IMAGE_TOKENS: u64 = 1_600;

pub fn estimate_message(message: &ChatMessage) -> u64 {
    match message {
        ChatMessage::System { text } => estimate_text(text),
        ChatMessage::User { text, images } => {
            estimate_text(text) + images.len() as u64 * IMAGE_TOKENS
        }
        ChatMessage::Assistant {
            text,
            reasoning,
            tool_calls,
            ..
        } => {
            estimate_text(text)
                + reasoning.as_deref().map_or(0, estimate_text)
                + tool_calls
                    .iter()
                    .map(|call| estimate_text(&call.name) + estimate_text(&call.arguments))
                    .sum::<u64>()
        }
        ChatMessage::Tool { content, image, .. } => {
            estimate_text(content) + image.as_ref().map_or(0, |_| IMAGE_TOKENS)
        }
    }
}

pub fn estimate_messages(messages: &[ChatMessage]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

pub fn estimate_tools(tools: &[ToolDescriptor]) -> u64 {
    tools
        .iter()
        .map(|tool| {
            estimate_text(&tool.name)
                + estimate_text(&tool.description)
                + estimate_text(&tool.parameters.to_string())
        })
        .sum()
}

/// Prompt size at which compaction is due; `None` when the window is unknown.
///
/// OC: `window - max(15% of window, 16k)` (only 15% under 32k). The reserve is also at
/// least the output cap (up to a quarter of the window) so the reply still fits.
pub fn ceiling(context_window: u32, max_output_tokens: u32) -> Option<u64> {
    let window = context_window as u64;
    if window == 0 {
        return None;
    }
    let share = (window as f64 * RESERVE_SHARE).floor() as u64;
    let minimum = if window >= 2 * RESERVE_MIN {
        RESERVE_MIN
    } else {
        0
    };
    let output = (max_output_tokens as u64).min(window / 4);
    Some(window - share.max(minimum).max(output))
}

/// OC `outputLimit`: the configured cap (or 32k), fitted to the room left in the window.
/// `measured_input` is the provider-reported size of the last request and reply,
/// `estimated_input` the estimate of everything else; only the estimate gets OC's 15%
/// error margin.
pub fn output_limit(
    max_output_tokens: u32,
    context_window: u32,
    measured_input: u64,
    estimated_input: u64,
) -> u32 {
    let requested = if max_output_tokens > 0 {
        max_output_tokens
    } else {
        OUTPUT_TOKEN_FALLBACK
    }
    .min(OUTPUT_TOKEN_MAX);
    if context_window == 0 {
        return requested;
    }
    let room = (context_window as f64 * (1.0 - WINDOW_HEADROOM)).floor()
        - measured_input as f64
        - (estimated_input as f64 * (1.0 + ESTIMATE_ERROR)).ceil();
    let room = room.max(OUTPUT_TOKEN_MIN as f64) as u32;
    requested.min(room)
}

/// Index of the first entry of the kept tail: the newest `keep` tokens, moved back so
/// the tail never starts with a tool message (a tool-call/result pair is never split).
/// `None` when nothing would be left to summarise.
pub fn choose_cut(entries: &[Entry], keep: u64) -> Option<usize> {
    let mut tokens = 0;
    let mut index = entries.len();
    while index > 0 && tokens < keep {
        index -= 1;
        tokens += estimate_message(&entries[index].message);
    }
    balance(entries, index)
}

/// The largest balanced head: everything but the newest unit.
pub fn choose_cut_forced(entries: &[Entry]) -> Option<usize> {
    balance(entries, entries.len().checked_sub(1)?)
}

fn balance(entries: &[Entry], mut index: usize) -> Option<usize> {
    while index > 0
        && index < entries.len()
        && matches!(entries[index].message, ChatMessage::Tool { .. })
    {
        index -= 1;
    }
    (index > 0 && index < entries.len()).then_some(index)
}

/// OC `buildPrompt`, first compaction.
pub const SUMMARY_PREAMBLE: &str = "You MUST summarize the conversation above into a structured summary that will be given to another agent to resume the work.";
/// OC `buildPrompt` when a previous checkpoint exists.
pub const UPDATE_PREAMBLE: &str = "Update the existing checkpoint in the conversation above into one consolidated summary.\n\nNewer history always takes precedence over the existing checkpoint. Preserve previous information unless newer history clearly contradicts, supersedes, resolves, or makes it stale. If something is no longer relevant to continuing the work, you may remove it.\n\nIncorporate newer requirements, decisions, progress, and context. Reconcile Work State and Next Move: move completed work out of Active, remove resolved blockers and answered questions, and preserve unresolved or pending work.\n\nReturn only the updated Markdown sections. Do not reproduce the `<compacted-summary>` wrapper tags from the previous checkpoint.";

const SUMMARY_BODY: &str = "Summarize only what the user and the assistant said and did. Leave out instructions and setup the assistant was given rather than told by the user: repository conventions, instruction files such as AGENTS.md, and environment details like the session ID. The next agent receives current versions of all of these separately.

You MUST use this format for your response (you may omit sections that aren't applicable). Do not include the <template> tags in your response.
<template>
## Objective
- [one or two brief sentences describing what the user is trying to accomplish]

## Requirements
- [constraints, preferences, requirements, and scope boundaries stated by the user, or \"(none)\"]

## Decisions
- [decisions already made and why, or \"(none)\"]

## Work State
Break the objective into smaller goals and report which are completed, which are being worked on, and which are blocked.
### Completed
- [goals that have been completed; otherwise \"(none)\"]

### Active
- [goals currently being worked on; otherwise \"(none)\"]

### Blocked
- [anything blocking progress, and why; otherwise \"(none)\"]

## Next Move
1. [ordered list of next actions, or \"(none)\"]

## Relevant Files
List the files and directories, other than the current working directory, that another agent would need to open to continue this work. Include at most 15, most important first. Do not list every file that was read or changed. Include paths outside the current working directory when relevant. If none, write \"(none)\".
- `[file or directory path]`: [brief reason it matters]

## Important Context
- [facts the next agent cannot continue without and cannot easily find on its own; or \"(none)\"]
</template>

Rules:
- Keep each section concise. Use terse, single-line bullets, not prose paragraphs or nested lists.
- Prefer short references over detailed restatement. It is fine to leave out information the next agent can recover from the code or the files listed above.
- Preserve exact file paths, symbols, commands, error strings, URLs, and identifiers.
- Carry forward only user questions or requests that remain unanswered or require further action. Do not repeat ones that newer history has answered or resolved. Preserve exact wording when carrying one forward.
- Preserve consequential workflow state, including whether changes are uncommitted, committed, pushed, under review, or merged.
- Do not mention the summary process or that context was compacted.

Do not continue the task or call tools.

Return only the structured summary in the requested format. Do not include a preamble, explanation, or other commentary.";

pub const RETRY_PROMPT: &str = "The previous response did not fill in the required summary template. Do not call tools. Return the summary as text using the exact section headings from the template.";

const HEADINGS: [&str; 7] = [
    "## Objective",
    "## Requirements",
    "## Decisions",
    "## Work State",
    "## Next Move",
    "## Relevant Files",
    "## Important Context",
];

pub fn summary_prompt(update: bool) -> String {
    let preamble = if update {
        UPDATE_PREAMBLE
    } else {
        SUMMARY_PREAMBLE
    };
    format!("{preamble}\n\n{SUMMARY_BODY}")
}

/// The reply must contain at least one template heading on a line of its own.
pub fn has_template_heading(text: &str) -> bool {
    text.lines().any(|line| HEADINGS.contains(&line.trim_end()))
}

/// History as plain text, for a summary request that must be smaller than the
/// conversation (after an overflow). Tool output is clipped at both ends.
pub fn transcript(messages: &[ChatMessage]) -> String {
    let mut out = String::new();
    for message in messages {
        match message {
            ChatMessage::System { .. } => {}
            ChatMessage::User { text, .. } => {
                out.push_str(&format!("[user]\n{}\n\n", clip(text)));
            }
            ChatMessage::Assistant {
                text, tool_calls, ..
            } => {
                if !text.is_empty() {
                    out.push_str(&format!("[assistant]\n{}\n\n", clip(text)));
                }
                for call in tool_calls {
                    out.push_str(&format!(
                        "[tool call {}] {}\n\n",
                        call.name,
                        clip(&call.arguments)
                    ));
                }
            }
            ChatMessage::Tool { content, .. } => {
                out.push_str(&format!("[tool result]\n{}\n\n", clip(content)));
            }
        }
    }
    out
}

fn clip(text: &str) -> String {
    let count = text.chars().count();
    if count <= 2 * TRANSCRIPT_CLIP {
        return text.to_string();
    }
    let head: String = text.chars().take(TRANSCRIPT_CLIP).collect();
    let tail: String = text.chars().skip(count - TRANSCRIPT_CLIP).collect();
    format!(
        "{head}\n[... {} characters omitted ...]\n{tail}",
        count - 2 * TRANSCRIPT_CLIP
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(seq: u64, message: ChatMessage) -> Entry {
        Entry {
            media: Vec::new(),
            first_seq: seq,
            message,
        }
    }

    #[test]
    fn ceiling_formula() {
        assert_eq!(ceiling(0, 1000), None);
        // 200k window, 32k output: reserve is the 32k output cap.
        assert_eq!(ceiling(200_000, 32_000), Some(168_000));
        // 200k window, small output: 15% share.
        assert_eq!(ceiling(200_000, 4_000), Some(170_000));
        // Small window: 15% only.
        assert_eq!(ceiling(20_000, 1_000), Some(17_000));
        // 64k window: the 16k minimum wins over 15%.
        assert_eq!(ceiling(64_000, 1_000), Some(48_000));
    }

    #[test]
    fn output_limit_fits_window() {
        assert_eq!(output_limit(0, 0, 0, 0), 32_000);
        assert_eq!(output_limit(300_000, 0, 0, 0), OUTPUT_TOKEN_MAX);
        assert_eq!(output_limit(8_000, 100_000, 0, 10_000), 8_000);
        assert_eq!(output_limit(8_000, 10_000, 0, 9_000), OUTPUT_TOKEN_MIN);
        // floor(100k × 0.99) − 80k measured − ceil(10k × 1.15) = 7,500: the measured
        // part is taken as is, only the estimate gets the 15% margin.
        assert_eq!(output_limit(32_000, 100_000, 80_000, 10_000), 7_500);
        assert_eq!(output_limit(32_000, 100_000, 0, 90_000), OUTPUT_TOKEN_MIN);
    }

    #[test]
    fn cut_never_splits_tool_pairs() {
        let call = d1v_core::ToolCallRequest {
            id: "a".into(),
            name: "read".into(),
            arguments: "{}".into(),
        };
        let entries = vec![
            entry(
                1,
                ChatMessage::User {
                    text: "x".repeat(400),
                    images: Vec::new(),
                },
            ),
            entry(
                2,
                ChatMessage::Assistant {
                    text: String::new(),
                    reasoning: None,
                    reasoning_meta: Default::default(),
                    tool_calls: vec![call],
                },
            ),
            entry(
                3,
                ChatMessage::Tool {
                    call_id: "a".into(),
                    content: "y".repeat(400),
                    image: None,
                },
            ),
        ];
        // The newest 50 tokens fall inside the tool result: the tail starts at the call.
        assert_eq!(choose_cut(&entries, 50), Some(1));
        assert_eq!(choose_cut(&entries, 100_000), None);
        assert_eq!(choose_cut_forced(&entries), Some(1));
        assert_eq!(choose_cut_forced(&entries[..1]), None);
    }

    #[test]
    fn template_validation() {
        assert!(has_template_heading("## Objective\n- x"));
        assert!(!has_template_heading("Objective: x"));
        assert!(summary_prompt(true).starts_with("Update the existing checkpoint"));
    }
}
