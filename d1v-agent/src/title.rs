//! Session titles: a short task title with one gitmoji, as shown in the app's sidebar.
//!
//! Pure functions only. The daemon decides when to ask for a title and who answers
//! (an on-device model registered by the app, or the session's model); this module
//! builds the request, reads the answer leniently, validates it strictly, and makes
//! the heuristic title used until (or instead of) a generated one.

use d1v_core::ChatMessage;
use serde_json::{Value, json};

/// Title of a session before its first message.
pub const PLACEHOLDER_TITLE: &str = "New session";

/// Emoji used when nothing more specific fits.
pub const DEFAULT_EMOJI: &str = "💬";

/// Capability provider and tool the app registers to generate titles on-device.
pub const TITLER_PROVIDER: &str = "titler";
pub const TITLER_TOOL: &str = "session_title";

/// Output budget of a model title request.
pub const MAX_OUTPUT_TOKENS: u32 = 400;

/// Width budget of a heuristic title, in columns: CJK and emoji count two.
const HEURISTIC_WIDTH: usize = 40;
/// Most words in a generated title.
const MAX_WORDS: usize = 8;
/// Most characters in a generated title that contains CJK.
const MAX_CJK_CHARS: usize = 16;
/// Hard cap on any title, in characters.
const MAX_CHARS: usize = 60;
/// Message text sent to a generator, in characters.
const MAX_USER_CHARS: usize = 2000;
const MAX_ASSISTANT_CHARS: usize = 1500;

/// The only emojis a session may carry, each with what it stands for. Defined once:
/// the prompt, the provider arguments and the validation all read this list.
pub const GITMOJIS: &[(&str, &str)] = &[
    ("✨", "new feature"),
    ("🐛", "bug fix"),
    ("♻️", "refactor"),
    ("📝", "documentation"),
    ("🎨", "UI or code style"),
    ("⚡️", "performance"),
    ("✅", "tests"),
    ("🔧", "configuration"),
    ("🚀", "deploy or release"),
    ("🔒", "security"),
    ("🔥", "remove code or files"),
    ("🚑", "critical hotfix"),
    ("💄", "styling and CSS"),
    ("🏗️", "architecture"),
    ("📦", "dependencies or build"),
    ("🔍", "research or investigation"),
    ("💬", "chat or question"),
    ("🗃️", "database"),
    ("🌐", "internationalization"),
    ("🧪", "experiment"),
    ("🩹", "small fix"),
    ("👷", "CI"),
    ("📈", "analytics"),
    ("🧹", "cleanup"),
    ("🔀", "merge"),
    ("🚚", "move or rename"),
    ("💡", "idea or plan"),
    ("🧑‍💻", "developer tooling"),
    ("♿️", "accessibility"),
    ("🤖", "agents or automation"),
];

/// Instructions of a model title request.
pub const SYSTEM_PROMPT: &str = "You write the sidebar title of a coding-assistant session. \
Reply with one JSON object and nothing else: {\"emoji\": \"...\", \"title\": \"...\"}.\n\
Rules for the title: write it in the language of the user's message; 3 to 8 words, or at \
most 16 characters for Chinese, Japanese or Korean; describe the task, not the \
conversation (\"Fix login redirect loop\", not \"User asks about login\"); no quotes, no \
trailing punctuation, no emoji inside the title.\n\
Rules for the emoji: exactly one from this list, the one that best fits the task:\n";

/// A validated title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedTitle {
    pub emoji: String,
    pub title: String,
}

/// The allow-list in order.
pub fn allowed_emojis() -> Vec<&'static str> {
    GITMOJIS.iter().map(|(emoji, _)| *emoji).collect()
}

/// The canonical allow-list form of `candidate`, ignoring variation selectors and
/// surrounding whitespace ("⚡" and "⚡️" are the same gitmoji).
pub fn normalize_emoji(candidate: &str) -> Option<&'static str> {
    let key = strip_variation(candidate.trim());
    if key.is_empty() {
        return None;
    }
    GITMOJIS
        .iter()
        .map(|(emoji, _)| *emoji)
        .find(|emoji| strip_variation(emoji) == key)
}

fn strip_variation(text: &str) -> String {
    text.chars()
        .filter(|c| !matches!(c, '\u{FE0E}' | '\u{FE0F}'))
        .collect()
}

/// System prompt and user message of a model title request.
pub fn title_messages(user_text: &str, assistant_text: Option<&str>) -> Vec<ChatMessage> {
    let mut system = SYSTEM_PROMPT.to_string();
    for (emoji, meaning) in GITMOJIS {
        system.push_str(&format!("{emoji} {meaning}\n"));
    }
    let mut user = format!(
        "Language of the user's message: {}.\n\nUser's message:\n{}\n",
        language_hint(user_text),
        excerpt(user_text, MAX_USER_CHARS)
    );
    if let Some(assistant) = assistant_text.filter(|text| !text.trim().is_empty()) {
        user.push_str(&format!(
            "\nAssistant's final reply:\n{}\n",
            excerpt(assistant, MAX_ASSISTANT_CHARS)
        ));
    }
    user.push_str("\nAnswer with the JSON object only.");
    vec![
        ChatMessage::System { text: system },
        ChatMessage::User {
            text: user,
            images: Vec::new(),
        },
    ]
}

/// Arguments of the `titler` provider's `session_title` tool.
pub fn provider_arguments(user_text: &str, assistant_text: Option<&str>) -> Value {
    json!({
        "user_text": excerpt(user_text, MAX_USER_CHARS),
        "assistant_text": assistant_text
            .filter(|text| !text.trim().is_empty())
            .map(|text| excerpt(text, MAX_ASSISTANT_CHARS)),
        "emojis": allowed_emojis(),
        "language_hint": language_hint(user_text),
    })
}

/// A language tag for the text by its script: `zh`, `ja`, `ko`, `ru`, `ar`, `en`, or
/// `und` for Latin text that is not plain ASCII (French, Spanish ...).
pub fn language_hint(text: &str) -> &'static str {
    let (mut han, mut kana, mut hangul, mut cyrillic, mut arabic, mut latin_extended) =
        (0, 0, 0, 0, 0, 0);
    for c in text.chars() {
        match c as u32 {
            0x3040..=0x30FF | 0x31F0..=0x31FF => kana += 1,
            0xAC00..=0xD7AF | 0x1100..=0x11FF | 0x3130..=0x318F => hangul += 1,
            0x0400..=0x04FF => cyrillic += 1,
            0x0600..=0x06FF => arabic += 1,
            0x00C0..=0x024F => latin_extended += 1,
            _ if is_cjk(c) => han += 1,
            _ => {}
        }
    }
    if kana > 0 {
        "ja"
    } else if hangul > 0 {
        "ko"
    } else if han > 0 {
        "zh"
    } else if cyrillic > 0 {
        "ru"
    } else if arabic > 0 {
        "ar"
    } else if latin_extended > 0 {
        "und"
    } else {
        "en"
    }
}

/// Reads a generator's answer. Lenient about the wrapping (code fences, text around
/// the JSON, an emoji written into the title), strict about the result: the title must
/// be non-empty after cleaning, and an emoji outside the allow-list is replaced by the
/// heuristic emoji of `user_text`.
pub fn parse_generated(raw: &str, user_text: &str) -> Option<GeneratedTitle> {
    let object = find_json_object(raw)?;
    let title_raw = object.get("title")?.as_str()?;
    let (leading_emoji, title_rest) = split_leading_emoji(title_raw.trim());
    let title = clean_title(title_rest)?;
    let emoji = object
        .get("emoji")
        .and_then(Value::as_str)
        .and_then(normalize_emoji)
        .or_else(|| leading_emoji.and_then(normalize_emoji))
        .unwrap_or_else(|| heuristic_emoji(user_text));
    Some(GeneratedTitle {
        emoji: emoji.to_string(),
        title,
    })
}

/// The first JSON object in `raw` that parses, skipping code fences and prose.
fn find_json_object(raw: &str) -> Option<serde_json::Map<String, Value>> {
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw.trim()) {
        return Some(map);
    }
    for (start, _) in raw.match_indices('{') {
        let Some(end) = matching_brace(&raw[start..]) else {
            continue;
        };
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw[start..start + end]) {
            return Some(map);
        }
    }
    None
}

/// Byte length of the balanced `{...}` at the start of `text`, honouring strings.
fn matching_brace(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits a leading pictograph cluster ("✨ Add login" → ("✨", "Add login")).
fn split_leading_emoji(text: &str) -> (Option<&str>, &str) {
    let clusters = clusters(text);
    match clusters.first() {
        Some(first) if is_pictograph(first) => {
            let rest = &text[first.len()..];
            (Some(first), rest.trim_start())
        }
        _ => (None, text),
    }
}

/// Cleans and bounds a title: first line only, no wrapping quotes, no `Title:` label,
/// no leading emoji, no trailing punctuation, single spaces, at most 8 words (or 16
/// characters when it contains CJK). `None` when nothing is left.
pub fn clean_title(raw: &str) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut text = line.to_string();
    for label in ["title:", "标题：", "标题:"] {
        if text
            .get(..label.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(label))
        {
            text = text[label.len()..].trim().to_string();
        }
    }
    text = strip_quotes(&text);
    let (_, rest) = split_leading_emoji(&text);
    text = rest.to_string();
    text = strip_quotes(&text);
    let mut text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text = trim_trailing_punctuation(&text);
    if text.is_empty() {
        return None;
    }
    let bounded = if text.chars().any(is_cjk) {
        take_clusters(&text, MAX_CJK_CHARS)
    } else {
        let words: Vec<&str> = text.split(' ').take(MAX_WORDS).collect();
        take_clusters(&words.join(" "), MAX_CHARS)
    };
    let bounded = trim_trailing_punctuation(bounded.trim());
    (!bounded.is_empty()).then_some(bounded)
}

fn strip_quotes(text: &str) -> String {
    const PAIRS: &[(char, char)] = &[
        ('"', '"'),
        ('\'', '\''),
        ('`', '`'),
        ('“', '”'),
        ('‘', '’'),
        ('「', '」'),
        ('『', '』'),
        ('《', '》'),
        ('«', '»'),
    ];
    let mut text = text.trim();
    loop {
        let mut chars = text.chars();
        let (Some(first), Some(last)) = (chars.next(), chars.next_back()) else {
            break;
        };
        match PAIRS.iter().find(|(open, _)| *open == first) {
            Some((_, close)) if *close == last => {
                text = text[first.len_utf8()..text.len() - last.len_utf8()].trim();
            }
            _ => break,
        }
    }
    text.trim_matches(|c| matches!(c, '"' | '“' | '”' | '`'))
        .trim()
        .to_string()
}

fn trim_trailing_punctuation(text: &str) -> String {
    text.trim_end_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '.' | ','
                    | '!'
                    | '?'
                    | ';'
                    | ':'
                    | '…'
                    | '。'
                    | '，'
                    | '！'
                    | '？'
                    | '；'
                    | '：'
                    | '、'
                    | '"'
                    | '\''
                    | '”'
                    | '’'
                    | '」'
                    | '』'
                    | '-'
                    | '—'
            )
    })
    .to_string()
}

/// Title shown right away: the first line of the message, trimmed to about 40 columns
/// on a word boundary (any character boundary for CJK), never inside an emoji.
pub fn heuristic_title(user_text: &str) -> String {
    let line = user_text
        .lines()
        .map(|line| {
            line.trim()
                .trim_start_matches(['#', '>', '-', '*', ' '])
                .trim()
        })
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let clusters = clusters(&line);
    let mut width = 0;
    let mut cut = clusters.len();
    for (index, cluster) in clusters.iter().enumerate() {
        width += cluster_width(cluster);
        if width > HEURISTIC_WIDTH {
            cut = index;
            break;
        }
    }
    let mut kept = &clusters[..cut];
    if cut < clusters.len() {
        // Inside a Latin word: go back to the last space or CJK character.
        let in_word = |cluster: &str| {
            cluster
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && !is_cjk(c))
        };
        if in_word(clusters[cut])
            && let Some(last) = kept.last()
            && in_word(last)
            && let Some(boundary) = kept.iter().rposition(|cluster| {
                cluster.chars().all(char::is_whitespace) || is_cjk_str(cluster)
            })
            && boundary > 0
        {
            let end = if is_cjk_str(kept[boundary]) {
                boundary + 1
            } else {
                boundary
            };
            kept = &kept[..end];
        }
    }
    let title = trim_trailing_punctuation(kept.concat().trim());
    if title.is_empty() {
        PLACEHOLDER_TITLE.to_string()
    } else {
        title
    }
}

/// The emoji of the first keyword group that matches, else [`DEFAULT_EMOJI`].
pub fn heuristic_emoji(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    for (emoji, keywords) in KEYWORDS {
        if keywords
            .iter()
            .any(|keyword| contains_keyword(&lower, keyword))
        {
            return emoji;
        }
    }
    DEFAULT_EMOJI
}

/// Keyword groups in priority order: specific before general. ASCII keywords match at
/// the start of a word (and, when shorter than four letters, as a whole word); others
/// match anywhere.
const KEYWORDS: &[(&str, &[&str])] = &[
    (
        "🚑",
        &["hotfix", "urgent", "outage", "紧急", "线上故障", "事故"],
    ),
    (
        "🩹",
        &[
            "typo",
            "minor fix",
            "small fix",
            "tweak",
            "错别字",
            "小问题",
            "微调",
        ],
    ),
    (
        "🔒",
        &[
            "security",
            "vulnerab",
            "xss",
            "csrf",
            "injection",
            "secret",
            "安全",
            "漏洞",
            "权限",
        ],
    ),
    (
        "🐛",
        &[
            "fix",
            "bug",
            "error",
            "crash",
            "broken",
            "fail",
            "issue",
            "exception",
            "panic",
            "doesn't work",
            "not working",
            "修复",
            "报错",
            "错误",
            "崩溃",
            "异常",
            "失败",
            "问题",
        ],
    ),
    (
        "⚡️",
        &[
            "perf", "slow", "optimiz", "speed up", "faster", "latency", "性能", "优化", "太慢",
            "卡顿",
        ],
    ),
    ("♻️", &["refactor", "restructure", "重构"]),
    ("🧹", &["cleanup", "clean up", "tidy", "清理", "整理"]),
    ("🔥", &["remove", "delete", "drop", "删除", "移除", "去掉"]),
    (
        "🚚",
        &["rename", "move", "relocate", "重命名", "移动", "迁到"],
    ),
    ("🔀", &["merge", "rebase", "conflict", "合并", "冲突"]),
    ("✅", &["test", "spec", "coverage", "测试", "单测", "用例"]),
    (
        "👷",
        &[
            "ci",
            "github action",
            "pipeline",
            "workflow",
            "持续集成",
            "流水线",
        ],
    ),
    (
        "🚀",
        &[
            "deploy", "release", "ship", "publish", "launch", "部署", "发布", "上线",
        ],
    ),
    (
        "🗃️",
        &[
            "database",
            "sql",
            "migration",
            "schema",
            "postgres",
            "sqlite",
            "mysql",
            "数据库",
            "迁移",
            "表结构",
        ],
    ),
    (
        "🌐",
        &[
            "i18n",
            "translat",
            "locali",
            "multilingual",
            "翻译",
            "国际化",
            "多语言",
            "本地化",
        ],
    ),
    (
        "♿️",
        &["accessib", "a11y", "screen reader", "voiceover", "无障碍"],
    ),
    (
        "💄",
        &[
            "css",
            "style",
            "styling",
            "tailwind",
            "theme",
            "dark mode",
            "样式",
            "主题",
            "配色",
        ],
    ),
    (
        "🎨",
        &["ui", "layout", "design", "界面", "布局", "设计", "页面"],
    ),
    (
        "📝",
        &[
            "doc",
            "readme",
            "changelog",
            "comment",
            "文档",
            "注释",
            "说明",
        ],
    ),
    (
        "🔧",
        &["config", "setting", ".env", "env var", "配置", "设置"],
    ),
    (
        "📦",
        &[
            "dependenc",
            "upgrade",
            "bump",
            "npm",
            "cargo",
            "package",
            "build",
            "依赖",
            "升级",
            "构建",
            "打包",
        ],
    ),
    (
        "📈",
        &[
            "analytics",
            "metric",
            "tracking",
            "telemetry",
            "统计",
            "埋点",
            "指标",
        ],
    ),
    (
        "🤖",
        &[
            "agent",
            "automat",
            "bot",
            "cron",
            "自动化",
            "机器人",
            "智能体",
        ],
    ),
    (
        "🧑‍💻",
        &[
            "cli",
            "tooling",
            "script",
            "lint",
            "formatter",
            "devtool",
            "工具",
            "脚本",
        ],
    ),
    (
        "🏗️",
        &["architecture", "architect", "scaffold", "架构", "脚手架"],
    ),
    (
        "🧪",
        &[
            "experiment",
            "prototype",
            "poc",
            "spike",
            "实验",
            "原型",
            "试一下",
        ],
    ),
    (
        "💡",
        &[
            "plan",
            "idea",
            "proposal",
            "brainstorm",
            "roadmap",
            "方案",
            "计划",
            "想法",
            "规划",
            "思路",
        ],
    ),
    (
        "🔍",
        &[
            "investigate",
            "research",
            "look into",
            "explore",
            "find",
            "search",
            "why",
            "debug",
            "调查",
            "研究",
            "排查",
            "为什么",
            "查找",
            "分析",
        ],
    ),
    (
        "✨",
        &[
            "add",
            "implement",
            "create",
            "feature",
            "support",
            "new",
            "introduce",
            "新增",
            "添加",
            "实现",
            "功能",
            "支持",
            "增加",
            "创建",
        ],
    ),
];

fn contains_keyword(lower: &str, keyword: &str) -> bool {
    if !keyword.is_ascii() {
        return lower.contains(keyword);
    }
    let whole_word = keyword.len() < 4;
    let starts_alnum = keyword.chars().next().is_some_and(|c| c.is_alphanumeric());
    lower.match_indices(keyword).any(|(start, _)| {
        let before_ok = !starts_alnum
            || lower[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        let after_ok = !whole_word
            || lower[start + keyword.len()..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        before_ok && after_ok
    })
}

fn excerpt(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut cut = take_clusters(text, max_chars);
    cut.push('…');
    cut
}

/// At most `max` clusters of `text`.
fn take_clusters(text: &str, max: usize) -> String {
    clusters(text).into_iter().take(max).collect()
}

/// Splits text into user-perceived characters, close enough for titles: a base
/// character with its combining marks, variation selectors, skin tones, keycaps, tag
/// characters, and ZWJ-joined followers stays together.
fn clusters(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut joined = false;
    for (index, c) in text.char_indices() {
        let continues = start.is_some() && (joined || is_extender(c));
        if !continues {
            if let Some(begin) = start {
                out.push(&text[begin..index]);
            }
            start = Some(index);
        }
        joined = c == '\u{200D}';
    }
    if let Some(begin) = start {
        out.push(&text[begin..]);
    }
    out
}

fn is_extender(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F      // combining diacritics
        | 0x1AB0..=0x1AFF
        | 0x20D0..=0x20FF    // combining marks for symbols, keycap
        | 0xFE00..=0xFE0F    // variation selectors
        | 0x1F3FB..=0x1F3FF  // skin tones
        | 0xE0020..=0xE007F  // tag characters
        | 0x200D             // zero-width joiner
    )
}

fn is_pictograph(cluster: &str) -> bool {
    cluster.chars().next().is_some_and(|c| {
        matches!(c as u32,
            0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2300..=0x23FF | 0x2B00..=0x2BFF | 0x2190..=0x21FF)
    })
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F
        | 0x3040..=0x30FF | 0xAC00..=0xD7AF)
}

fn is_cjk_str(cluster: &str) -> bool {
    cluster.chars().next().is_some_and(is_cjk)
}

fn cluster_width(cluster: &str) -> usize {
    match cluster.chars().next() {
        Some(c)
            if is_cjk(c)
                || is_pictograph(cluster)
                || matches!(c as u32, 0x3000..=0x303F | 0xFF00..=0xFF60) =>
        {
            2
        }
        Some(_) => 1,
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_allow_list_has_thirty_distinct_entries() {
        let emojis = allowed_emojis();
        assert_eq!(emojis.len(), 30);
        let mut keys: Vec<String> = emojis.iter().map(|e| strip_variation(e)).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), 30);
        for (emoji, _) in KEYWORDS {
            assert!(normalize_emoji(emoji).is_some(), "{emoji} not allowed");
        }
    }

    #[test]
    fn emojis_match_with_or_without_variation_selectors() {
        assert_eq!(normalize_emoji("⚡"), Some("⚡️"));
        assert_eq!(normalize_emoji("⚡️"), Some("⚡️"));
        assert_eq!(normalize_emoji("♻"), Some("♻️"));
        assert_eq!(normalize_emoji(" 🏗 "), Some("🏗️"));
        assert_eq!(normalize_emoji("🧑‍💻"), Some("🧑‍💻"));
        // ZWJ parts alone are not the sequence.
        assert_eq!(normalize_emoji("🧑"), None);
        assert_eq!(normalize_emoji("💻"), None);
        assert_eq!(normalize_emoji("🎉"), None);
        assert_eq!(normalize_emoji(""), None);
        assert_eq!(normalize_emoji("✨✨"), None);
    }

    #[test]
    fn parses_plain_json() {
        let parsed = parse_generated(r#"{"emoji":"🐛","title":"Fix login redirect loop"}"#, "x");
        assert_eq!(
            parsed,
            Some(GeneratedTitle {
                emoji: "🐛".into(),
                title: "Fix login redirect loop".into()
            })
        );
    }

    #[test]
    fn parses_fenced_json_with_prose_around_it() {
        let raw = "Sure! Here it is:\n```json\n{\"emoji\": \"⚡\", \"title\": \"Speed up {cache} lookups.\"}\n```\nHope that helps.";
        let parsed = parse_generated(raw, "x").unwrap();
        assert_eq!(parsed.emoji, "⚡️");
        assert_eq!(parsed.title, "Speed up {cache} lookups");
    }

    #[test]
    fn skips_a_broken_object_before_a_good_one() {
        let raw = "{not json} then {\"title\": \"Add dark mode\", \"emoji\": \"✨\"}";
        assert_eq!(parse_generated(raw, "x").unwrap().title, "Add dark mode");
    }

    #[test]
    fn an_unknown_emoji_falls_back_to_the_heuristic() {
        let parsed = parse_generated(
            r#"{"emoji":"🎉","title":"Fix the crash"}"#,
            "fix the crash on start",
        )
        .unwrap();
        assert_eq!(parsed.emoji, "🐛");
        let parsed = parse_generated(r#"{"emoji":3,"title":"Hello there"}"#, "hello").unwrap();
        assert_eq!(parsed.emoji, DEFAULT_EMOJI);
    }

    #[test]
    fn an_emoji_inside_the_title_is_moved_out() {
        let parsed = parse_generated(r#"{"title":"🧑‍💻 Build a CLI"}"#, "x").unwrap();
        assert_eq!(parsed.emoji, "🧑‍💻");
        assert_eq!(parsed.title, "Build a CLI");
        // A given emoji wins over the one in the title; the title one is still removed.
        let parsed = parse_generated(r#"{"emoji":"📝","title":"✨ Write docs"}"#, "x").unwrap();
        assert_eq!(parsed.emoji, "📝");
        assert_eq!(parsed.title, "Write docs");
    }

    #[test]
    fn rejects_missing_or_empty_titles() {
        assert_eq!(parse_generated("no json here", "x"), None);
        assert_eq!(parse_generated(r#"{"emoji":"✨"}"#, "x"), None);
        assert_eq!(
            parse_generated(r#"{"emoji":"✨","title":"  \"\" "}"#, "x"),
            None
        );
        assert_eq!(parse_generated(r#"{"emoji":"✨","title":"✨"}"#, "x"), None);
        assert_eq!(parse_generated(r#"["✨","Title"]"#, "x"), None);
    }

    #[test]
    fn cleans_titles() {
        assert_eq!(clean_title("\"Fix the build.\"").unwrap(), "Fix the build");
        assert_eq!(
            clean_title("Title: Add OAuth login!").unwrap(),
            "Add OAuth login"
        );
        assert_eq!(clean_title("「修复登录跳转」").unwrap(), "修复登录跳转");
        assert_eq!(clean_title("修复登录页面。").unwrap(), "修复登录页面");
        assert_eq!(
            clean_title("first line\nsecond line").unwrap(),
            "first line"
        );
        assert_eq!(
            clean_title("one two three four five six seven eight nine ten").unwrap(),
            "one two three four five six seven eight"
        );
        let long_cjk = "为本地守护进程的会话列表生成带表情符号的简短标题并持久化";
        let cleaned = clean_title(long_cjk).unwrap();
        assert_eq!(cleaned.chars().count(), 16);
        assert!(long_cjk.starts_with(&cleaned));
        let long_word = "a".repeat(200);
        assert_eq!(clean_title(&long_word).unwrap().len(), MAX_CHARS);
    }

    #[test]
    fn heuristic_title_cuts_latin_text_on_a_word_boundary() {
        let title = heuristic_title(
            "Please add a dark mode toggle to the settings page and remember the choice",
        );
        assert_eq!(title, "Please add a dark mode toggle to the");
        assert!(title.len() <= HEURISTIC_WIDTH);
        assert_eq!(heuristic_title("Fix the build"), "Fix the build");
        assert_eq!(
            heuristic_title("\n\n# Fix the build?\nmore"),
            "Fix the build"
        );
        assert_eq!(heuristic_title("   "), PLACEHOLDER_TITLE);
        let unbroken = "x".repeat(100);
        assert_eq!(heuristic_title(&unbroken).len(), HEURISTIC_WIDTH);
    }

    #[test]
    fn heuristic_title_cuts_cjk_text_on_characters() {
        let title =
            heuristic_title("帮我把会话列表按项目目录分组显示并且给每个会话生成一个带表情的标题");
        assert_eq!(title.chars().count(), 20);
        assert!(title.starts_with("帮我把会话列表"));
        // Mixed text: cut after a CJK character instead of inside the Latin word.
        let mixed =
            heuristic_title("修复登录页面在 Safari 浏览器上的重定向循环问题 redirect_loop_handler");
        assert!(!mixed.ends_with("redirect"), "{mixed}");
        assert!(mixed.chars().all(|c| c != '\u{FFFD}'));
    }

    #[test]
    fn heuristic_title_never_splits_an_emoji() {
        // 19 family emojis (ZWJ sequences, width 2 each) then more: the cut must fall
        // between whole sequences.
        let family = "👨‍👩‍👧";
        let text = family.repeat(25);
        let title = heuristic_title(&text);
        assert_eq!(title, family.repeat(20));
        let flags = format!("{}{}", "a".repeat(39), "❤️");
        let title = heuristic_title(&flags);
        assert_eq!(title, "a".repeat(39));
        let thumbs = format!("{} 👍🏽 done", "b".repeat(37));
        let title = heuristic_title(&thumbs);
        assert!(title.ends_with("👍🏽") || title.ends_with('b'), "{title}");
        assert!(!title.contains('\u{1F44D}') || title.contains("👍🏽"));
    }

    #[test]
    fn clusters_keep_sequences_together() {
        assert_eq!(clusters("a🧑‍💻b"), vec!["a", "🧑‍💻", "b"]);
        assert_eq!(clusters("⚡️x"), vec!["⚡️", "x"]);
        assert_eq!(clusters("👍🏽"), vec!["👍🏽"]);
        assert_eq!(clusters("é"), vec!["é"]);
        assert_eq!(clusters("1️⃣"), vec!["1️⃣"]);
    }

    #[test]
    fn heuristic_emoji_by_keywords() {
        assert_eq!(heuristic_emoji("Fix the crash when saving"), "🐛");
        assert_eq!(heuristic_emoji("修复登录报错"), "🐛");
        assert_eq!(heuristic_emoji("Add a dark mode toggle"), "💄");
        assert_eq!(heuristic_emoji("Implement OAuth login"), "✨");
        assert_eq!(heuristic_emoji("新增导出功能"), "✨");
        assert_eq!(heuristic_emoji("refactor the store module"), "♻️");
        assert_eq!(heuristic_emoji("Update the README"), "📝");
        assert_eq!(heuristic_emoji("Deploy to production"), "🚀");
        assert_eq!(heuristic_emoji("部署到生产环境"), "🚀");
        assert_eq!(heuristic_emoji("Fix a typo"), "🩹");
        assert_eq!(heuristic_emoji("make the query faster"), "⚡️");
        assert_eq!(heuristic_emoji("write tests for the parser"), "✅");
        assert_eq!(heuristic_emoji("set up CI"), "👷");
        assert_eq!(heuristic_emoji("hello there"), DEFAULT_EMOJI);
        assert_eq!(heuristic_emoji("你好"), DEFAULT_EMOJI);
        // "ci" inside a word and "ui" inside a word do not count.
        assert_eq!(heuristic_emoji("decide quickly"), DEFAULT_EMOJI);
        assert_eq!(heuristic_emoji("a quiet guitar"), DEFAULT_EMOJI);
    }

    #[test]
    fn language_hints() {
        assert_eq!(language_hint("fix the build"), "en");
        assert_eq!(language_hint("修复构建"), "zh");
        assert_eq!(language_hint("ビルドを直して"), "ja");
        assert_eq!(language_hint("빌드 수정"), "ko");
        assert_eq!(language_hint("исправь сборку"), "ru");
        assert_eq!(language_hint("répare la compilation"), "und");
    }

    #[test]
    fn requests_carry_the_allow_list_and_the_texts() {
        let messages = title_messages("修复登录", Some("已修复。"));
        let ChatMessage::System { text: system } = &messages[0] else {
            panic!("system first");
        };
        assert!(system.starts_with(SYSTEM_PROMPT));
        for emoji in allowed_emojis() {
            assert!(system.contains(emoji));
        }
        let ChatMessage::User { text: user, .. } = &messages[1] else {
            panic!("user second");
        };
        assert!(user.contains("修复登录") && user.contains("已修复。") && user.contains("zh"));
        let without = title_messages("x", Some("  "));
        let ChatMessage::User { text, .. } = &without[1] else {
            panic!()
        };
        assert!(!text.contains("Assistant"));

        let args = provider_arguments("hello", None);
        assert_eq!(args["user_text"], "hello");
        assert!(args["assistant_text"].is_null());
        assert_eq!(args["emojis"].as_array().unwrap().len(), 30);
        assert_eq!(args["language_hint"], "en");
        let long = "z".repeat(5000);
        let args = provider_arguments(&long, Some(&long));
        assert_eq!(
            args["user_text"].as_str().unwrap().chars().count(),
            MAX_USER_CHARS + 1
        );
    }
}
