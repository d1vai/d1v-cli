//! The `*** Begin Patch` format (spec 4.5): parser and the four-pass seek.

use crate::edit_match::normalize;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Add {
        path: String,
        contents: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        chunks: Vec<Chunk>,
    },
}

impl Operation {
    pub fn path(&self) -> &str {
        match self {
            Self::Add { path, .. } | Self::Delete { path } | Self::Update { path, .. } => path,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chunk {
    /// `@@ context` lines to find first, in order.
    pub contexts: Vec<String>,
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// `*** End of File`: the old lines end the file.
    pub eof: bool,
}

const BEGIN: &str = "*** Begin Patch";
const END: &str = "*** End Patch";
const ADD: &str = "*** Add File: ";
const DELETE: &str = "*** Delete File: ";
const UPDATE: &str = "*** Update File: ";
const MOVE: &str = "*** Move to: ";
const EOF_MARK: &str = "*** End of File";

fn strip_heredoc(text: &str) -> &str {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() >= 4 {
        let first = lines[0].trim();
        let first = first.strip_prefix("cat ").map(str::trim).unwrap_or(first);
        if let Some(tag) = first.strip_prefix("<<") {
            let tag = tag.trim_matches(|c| c == '\'' || c == '"');
            if !tag.is_empty()
                && tag.chars().all(|c| c.is_alphanumeric() || c == '_')
                && lines[lines.len() - 1].trim() == tag
            {
                let start = text.find('\n').map(|i| i + 1).unwrap_or(0);
                let end = text.rfind('\n').unwrap_or(text.len());
                if start <= end {
                    return &text[start..end];
                }
            }
        }
    }
    text
}

/// Parses a whole patch.
pub fn parse(text: &str) -> Result<Vec<Operation>, String> {
    let text = strip_heredoc(text.trim()).trim();
    let lines: Vec<&str> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if lines.first().map(|line| line.trim()) != Some(BEGIN) {
        return Err("The first line of the patch must be '*** Begin Patch'".into());
    }
    if lines.len() < 2 || lines.last().map(|line| line.trim()) != Some(END) {
        return Err("The last line of the patch must be '*** End Patch'".into());
    }
    let body = &lines[1..lines.len() - 1];
    let mut operations = Vec::new();
    let mut index = 0;
    if body
        .first()
        .is_some_and(|line| line.starts_with("*** Environment ID:"))
    {
        index += 1;
    }
    while index < body.len() {
        let line = body[index];
        let number = index + 2;
        if let Some(path) = line.strip_prefix(ADD) {
            index += 1;
            let mut contents = String::new();
            while index < body.len() && !is_header(body[index]) {
                let Some(added) = body[index].strip_prefix('+') else {
                    return Err(format!(
                        "Invalid add file line {}: '{}'. Every line of an added file must start with '+'",
                        index + 2,
                        body[index]
                    ));
                };
                contents.push_str(added);
                contents.push('\n');
                index += 1;
            }
            operations.push(Operation::Add {
                path: path.trim().to_string(),
                contents,
            });
        } else if let Some(path) = line.strip_prefix(DELETE) {
            operations.push(Operation::Delete {
                path: path.trim().to_string(),
            });
            index += 1;
        } else if let Some(path) = line.strip_prefix(UPDATE) {
            let path = path.trim().to_string();
            index += 1;
            let mut move_to = None;
            if let Some(target) = body.get(index).and_then(|line| line.strip_prefix(MOVE)) {
                move_to = Some(target.trim().to_string());
                index += 1;
            }
            let mut chunks: Vec<Chunk> = Vec::new();
            let mut current = Chunk::default();
            while index < body.len() && !is_header(body[index]) {
                let line = body[index];
                if line == EOF_MARK {
                    current.eof = true;
                    chunks.push(std::mem::take(&mut current));
                } else if let Some(context) = line.strip_prefix("@@") {
                    if !current.old_lines.is_empty() || !current.new_lines.is_empty() {
                        chunks.push(std::mem::take(&mut current));
                    }
                    let context = context.strip_prefix(' ').unwrap_or(context);
                    if !context.trim().is_empty() {
                        current.contexts.push(context.to_string());
                    }
                } else if line.is_empty() {
                    current.old_lines.push(String::new());
                    current.new_lines.push(String::new());
                } else if let Some(kept) = line.strip_prefix(' ') {
                    current.old_lines.push(kept.to_string());
                    current.new_lines.push(kept.to_string());
                } else if let Some(removed) = line.strip_prefix('-') {
                    current.old_lines.push(removed.to_string());
                } else if let Some(added) = line.strip_prefix('+') {
                    current.new_lines.push(added.to_string());
                } else {
                    return Err(format!(
                        "Unexpected line found in update hunk: '{line}'. Every line should start with ' ' (context line), '+' (added line), or '-' (removed line)"
                    ));
                }
                index += 1;
            }
            if !current.old_lines.is_empty()
                || !current.new_lines.is_empty()
                || !current.contexts.is_empty()
            {
                chunks.push(current);
            }
            if chunks.is_empty() && move_to.is_none() {
                return Err(format!("Update file hunk for path '{path}' is empty"));
            }
            operations.push(Operation::Update {
                path,
                move_to,
                chunks,
            });
        } else {
            return Err(format!(
                "Invalid hunk at line {number}: '{line}' is not a valid hunk header. Valid hunk headers: '*** Add File: {{path}}', '*** Delete File: {{path}}', '*** Update File: {{path}}'"
            ));
        }
    }
    if operations.is_empty() {
        return Err("The patch contains no file operations".into());
    }
    Ok(operations)
}

fn is_header(line: &str) -> bool {
    line.starts_with(ADD) || line.starts_with(DELETE) || line.starts_with(UPDATE) || line == END
}

type Compare = fn(&str, &str) -> bool;

const PASSES: [Compare; 4] = [
    |left, right| left == right,
    |left, right| left.trim_end() == right.trim_end(),
    |left, right| left.trim() == right.trim(),
    |left, right| normalize(left.trim()) == normalize(right.trim()),
];

/// Finds `pattern` in `lines` at or after `start`: exact, then ignoring trailing
/// whitespace, then surrounding whitespace, then typographic variants. With `eof` the
/// position that ends the file is tried first.
pub fn seek(lines: &[String], pattern: &[String], start: usize, eof: bool) -> Option<usize> {
    if pattern.is_empty() {
        return Some(start.min(lines.len()));
    }
    if pattern.len() > lines.len() {
        return None;
    }
    let last = lines.len() - pattern.len();
    let fits = |at: usize, compare: Compare| {
        lines[at..at + pattern.len()]
            .iter()
            .zip(pattern)
            .all(|(line, wanted)| compare(line, wanted))
    };
    if eof && last >= start {
        for compare in PASSES {
            if fits(last, compare) {
                return Some(last);
            }
        }
    }
    for compare in PASSES {
        for at in start..=last {
            if fits(at, compare) {
                return Some(at);
            }
        }
    }
    None
}

/// Applies the chunks of one update to `text` (LF line endings).
pub fn apply_chunks(text: &str, chunks: &[Chunk], path: &str) -> Result<String, String> {
    let mut lines: Vec<String> = text.split('\n').map(str::to_string).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    let mut replacements: Vec<(usize, usize, Vec<String>)> = Vec::new();
    let mut index = 0;
    for chunk in chunks {
        for context in &chunk.contexts {
            match seek(&lines, std::slice::from_ref(context), index, false) {
                Some(found) => index = found + 1,
                None => return Err(format!("Failed to find context '{context}' in {path}")),
            }
        }
        if chunk.old_lines.is_empty() {
            replacements.push((lines.len(), 0, chunk.new_lines.clone()));
            continue;
        }
        let mut old = chunk.old_lines.clone();
        let mut new = chunk.new_lines.clone();
        let mut found = seek(&lines, &old, index, chunk.eof);
        if found.is_none() && old.last().is_some_and(String::is_empty) {
            old.pop();
            if new.last().is_some_and(String::is_empty) {
                new.pop();
            }
            found = seek(&lines, &old, index, chunk.eof);
        }
        let Some(found) = found else {
            if old.iter().all(|line| line.trim().is_empty()) {
                return Err(format!(
                    "Failed to find expected lines in {path}: the hunk's expected lines are all blank; add a non-blank context line"
                ));
            }
            return Err(format!(
                "Failed to find expected lines in {path}:\n{}",
                old.join("\n")
            ));
        };
        index = found + old.len();
        replacements.push((found, old.len(), new));
    }
    replacements.sort_by_key(|(start, _, _)| *start);
    for (start, length, new) in replacements.into_iter().rev() {
        let end = (start + length).min(lines.len());
        lines.splice(start.min(lines.len())..end, new);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|line| line.to_string()).collect()
    }

    #[test]
    fn parses_every_operation() {
        let patch = "*** Begin Patch\n*** Add File: hello.txt\n+Hello world\n*** Update File: src/app.py\n*** Move to: src/main.py\n@@ def greet():\n-print(\"Hi\")\n+print(\"Hello, world!\")\n*** Delete File: obsolete.txt\n*** End Patch";
        let operations = parse(patch).unwrap();
        assert_eq!(
            operations,
            vec![
                Operation::Add {
                    path: "hello.txt".into(),
                    contents: "Hello world\n".into()
                },
                Operation::Update {
                    path: "src/app.py".into(),
                    move_to: Some("src/main.py".into()),
                    chunks: vec![Chunk {
                        contexts: vec!["def greet():".into()],
                        old_lines: strings(&["print(\"Hi\")"]),
                        new_lines: strings(&["print(\"Hello, world!\")"]),
                        eof: false,
                    }]
                },
                Operation::Delete {
                    path: "obsolete.txt".into()
                },
            ]
        );
    }

    #[test]
    fn parser_is_lenient_where_the_spec_says() {
        let patch = "cat <<'EOF'\n*** Begin Patch\r\n*** Update File: a.txt\r\n x\r\n-y\r\n+z\r\n*** End Patch\r\nEOF";
        let operations = parse(patch).unwrap();
        let Operation::Update { chunks, .. } = &operations[0] else {
            panic!();
        };
        assert_eq!(chunks[0].old_lines, strings(&["x", "y"]));
        assert_eq!(chunks[0].new_lines, strings(&["x", "z"]));
    }

    #[test]
    fn parser_errors_quote_the_spec() {
        assert_eq!(
            parse("nope\n*** End Patch").unwrap_err(),
            "The first line of the patch must be '*** Begin Patch'"
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Add File: a\n+x").unwrap_err(),
            "The last line of the patch must be '*** End Patch'"
        );
        assert!(
            parse("*** Begin Patch\n*** Frobnicate: a\n*** End Patch")
                .unwrap_err()
                .starts_with("Invalid hunk at line 2:")
        );
        assert_eq!(
            parse("*** Begin Patch\n*** Update File: a\n*** End Patch").unwrap_err(),
            "Update file hunk for path 'a' is empty"
        );
        assert!(
            parse("*** Begin Patch\n*** Update File: a\n?x\n*** End Patch")
                .unwrap_err()
                .starts_with("Unexpected line found in update hunk: '?x'")
        );
    }

    #[test]
    fn seek_passes_in_order() {
        let lines = strings(&["fn a() {  ", "  let x = \u{201C}q\u{201D};", "}"]);
        assert_eq!(seek(&lines, &strings(&["fn a() {  "]), 0, false), Some(0));
        assert_eq!(seek(&lines, &strings(&["fn a() {"]), 0, false), Some(0));
        assert_eq!(
            seek(&lines, &strings(&["let x = \u{201C}q\u{201D};"]), 0, false),
            Some(1)
        );
        assert_eq!(
            seek(&lines, &strings(&["let x = \"q\";"]), 0, false),
            Some(1)
        );
        assert_eq!(seek(&lines, &strings(&["nothing"]), 0, false), None);
        let repeated = strings(&["x", "y", "x"]);
        assert_eq!(seek(&repeated, &strings(&["x"]), 0, true), Some(2));
        assert_eq!(seek(&repeated, &strings(&["x"]), 1, false), Some(2));
    }

    #[test]
    fn applies_chunks_in_file_order() {
        let text = "a\nb\nc\nd\ne\n";
        let chunks = vec![
            Chunk {
                old_lines: strings(&["b"]),
                new_lines: strings(&["B"]),
                ..Chunk::default()
            },
            Chunk {
                contexts: vec!["d".into()],
                old_lines: strings(&["e"]),
                new_lines: strings(&["E", "F"]),
                ..Chunk::default()
            },
        ];
        assert_eq!(
            apply_chunks(text, &chunks, "f").unwrap(),
            "a\nB\nc\nd\nE\nF\n"
        );
        let missing = vec![Chunk {
            old_lines: strings(&["zzz"]),
            new_lines: strings(&["y"]),
            ..Chunk::default()
        }];
        assert_eq!(
            apply_chunks(text, &missing, "f").unwrap_err(),
            "Failed to find expected lines in f:\nzzz"
        );
        let pure_insert = vec![Chunk {
            new_lines: strings(&["z"]),
            ..Chunk::default()
        }];
        assert_eq!(apply_chunks("a\n", &pure_insert, "f").unwrap(), "a\nz\n");
    }

    #[test]
    fn trailing_empty_line_retry() {
        let chunks = vec![Chunk {
            old_lines: strings(&["b", ""]),
            new_lines: strings(&["B", ""]),
            ..Chunk::default()
        }];
        assert_eq!(apply_chunks("a\nb", &chunks, "f").unwrap(), "a\nB\n");
    }
}
