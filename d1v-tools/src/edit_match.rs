//! Find-and-replace with OpenCode's three matching tiers (spec 4.1): exact, then
//! typographic normalisation, then trailing-whitespace tolerant line matching. Matching
//! runs on an LF view of the file and offsets map back, so CRLF and mixed files keep
//! their line endings (spec section 9, item 1).

/// A successful edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edited {
    pub text: String,
    pub replacements: usize,
}

/// Why an edit did not apply. The `Display` text is what the model sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    Identical,
    EmptyOld,
    NotFound { hint: Option<String> },
    Ambiguous { count: usize },
    SameEndings,
    Unchanged,
}

impl EditError {
    pub fn message(&self, path: &str) -> String {
        match self {
            Self::Identical => "No changes to apply: oldString and newString are identical.".into(),
            Self::EmptyOld => {
                "oldString must not be empty. Use write to create or overwrite a file.".into()
            }
            Self::NotFound { hint } => {
                let mut text = format!(
                    "Could not find oldString in {path}. It must match exactly, including whitespace and indentation."
                );
                if let Some(hint) = hint {
                    text.push_str("\n\n");
                    text.push_str(hint);
                }
                text
            }
            Self::Ambiguous { count } => format!(
                "Found {count} matches for oldString, but expected exactly one. Add more surrounding context to make oldString unique, or set replaceAll to true to replace every occurrence."
            ),
            Self::SameEndings => {
                format!("No changes to apply: {path} already has those line endings.")
            }
            Self::Unchanged => format!(
                "No changes to apply: the edit leaves {path} unchanged. Line endings follow the file; to change them, write \\r explicitly in oldString or newString."
            ),
        }
    }
}

/// Folds typographic quotes, dashes and spaces to ASCII, one character for one.
pub fn normalize_char(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => '\'',
        '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' => '"',
        '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
        | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
        other => other,
    }
}

pub fn normalize(text: &str) -> String {
    text.chars().map(normalize_char).collect()
}

/// Applies one edit to `source`. `replace_all` replaces every match; otherwise there
/// must be exactly one.
pub fn apply_edit(
    source: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<Edited, EditError> {
    if old == new {
        return Err(EditError::Identical);
    }
    if old.is_empty() {
        return Err(EditError::EmptyOld);
    }
    let endings_only = old.replace('\r', "") == new.replace('\r', "");
    if endings_only {
        let matches = find_all(source, old);
        check_count(matches.len(), replace_all, || None)?;
        let text = splice(source, &matches, |_| new.to_string());
        if text == source {
            return Err(EditError::SameEndings);
        }
        return Ok(Edited {
            text,
            replacements: matches.len(),
        });
    }

    let view = View::new(source);
    let search = old.replace("\r\n", "\n");
    let replacement = new.replace("\r\n", "\n");
    let mut matches = find_all(&view.text, &search);
    if matches.is_empty() {
        matches = find_normalized(&view.text, &search);
    }
    if matches.is_empty() {
        matches = find_lines(&view.text, &search);
    }
    check_count(matches.len(), replace_all, || {
        miss_hint(&view.text, &search, &replacement)
    })?;
    let source_ranges: Vec<(usize, usize)> = matches
        .iter()
        .map(|&(start, end)| (view.map_start(start), view.map_end(end)))
        .collect();
    let file_has_cr = source.contains('\r');
    let file_ending = line_ending(source, "\n");
    let text = splice(source, &source_ranges, |(start, end)| {
        if !file_has_cr {
            return replacement.clone();
        }
        with_region_endings(&source[start..end], &replacement, file_ending)
    });
    if text == source {
        return Err(EditError::Unchanged);
    }
    Ok(Edited {
        text,
        replacements: matches.len(),
    })
}

fn check_count(
    count: usize,
    replace_all: bool,
    hint: impl FnOnce() -> Option<String>,
) -> Result<(), EditError> {
    match count {
        0 => Err(EditError::NotFound { hint: hint() }),
        1 => Ok(()),
        count if replace_all => {
            let _ = count;
            Ok(())
        }
        count => Err(EditError::Ambiguous { count }),
    }
}

/// Non-overlapping occurrences, as byte ranges.
fn find_all(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut from = 0;
    while let Some(found) = haystack[from..].find(needle) {
        let start = from + found;
        out.push((start, start + needle.len()));
        from = start + needle.len();
    }
    out
}

/// Replaces `ranges` (sorted, non-overlapping) with what `make` returns for each.
fn splice(
    source: &str,
    ranges: &[(usize, usize)],
    mut make: impl FnMut((usize, usize)) -> String,
) -> String {
    let mut out = String::with_capacity(source.len());
    let mut last = 0;
    for &(start, end) in ranges {
        out.push_str(&source[last..start]);
        out.push_str(&make((start, end)));
        last = end;
    }
    out.push_str(&source[last..]);
    out
}

/// The file with CRLF folded to LF, and the way back to source offsets.
struct View<'a> {
    source: &'a str,
    text: String,
    /// For every byte of `text`, its offset in `source`.
    offsets: Vec<usize>,
}

impl<'a> View<'a> {
    fn new(source: &'a str) -> Self {
        let bytes = source.as_bytes();
        let mut text = Vec::with_capacity(bytes.len());
        let mut offsets = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                index += 1;
                continue;
            }
            text.push(bytes[index]);
            offsets.push(index);
            index += 1;
        }
        // Only `\r` bytes before `\n` were dropped, so this stays valid UTF-8.
        let text = String::from_utf8(text).unwrap_or_default();
        Self {
            source,
            text,
            offsets,
        }
    }

    fn map_start(&self, start: usize) -> usize {
        match self.offsets.get(start) {
            None => self.source.len(),
            Some(&offset) => {
                // A match starting on a CRLF's `\n` takes the `\r` with it.
                if self.text.as_bytes()[start] == b'\n'
                    && offset > 0
                    && self.source.as_bytes()[offset - 1] == b'\r'
                {
                    offset - 1
                } else {
                    offset
                }
            }
        }
    }

    fn map_end(&self, end: usize) -> usize {
        if end == 0 {
            return 0;
        }
        self.offsets
            .get(end - 1)
            .map(|offset| offset + 1)
            .unwrap_or(self.source.len())
    }
}

/// Tier 2: matches after typographic normalisation, as ranges of the original text.
fn find_normalized(text: &str, search: &str) -> Vec<(usize, usize)> {
    let (normal, map) = normalized_with_map(text);
    let needle = normalize(search);
    find_all(&normal, &needle)
        .into_iter()
        .map(|(start, end)| (map[start], map[end]))
        .collect()
}

/// The normalised text, and for every byte of it (plus the end) the offset in `text`
/// of the character it came from.
fn normalized_with_map(text: &str) -> (String, Vec<usize>) {
    let mut normal = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.len() + 1);
    for (offset, c) in text.char_indices() {
        let folded = normalize_char(c);
        for _ in 0..folded.len_utf8() {
            map.push(offset);
        }
        normal.push(folded);
    }
    map.push(text.len());
    // A byte inside a multi-byte character maps to that character; ends of matches
    // fall on character boundaries, which map to the next character's start.
    (normal, map)
}

/// Tier 3: line by line, ignoring trailing whitespace (and typographic variants).
fn find_lines(text: &str, search: &str) -> Vec<(usize, usize)> {
    let mut wanted: Vec<&str> = search.split('\n').collect();
    let wants_newline = search.ends_with('\n');
    if wants_newline {
        wanted.pop();
    }
    if wanted.is_empty() {
        return Vec::new();
    }
    let wanted: Vec<String> = wanted
        .iter()
        .map(|line| normalize(line.trim_end()))
        .collect();
    // (start, end of content, has newline) per line.
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in text.bytes().enumerate() {
        if byte == b'\n' {
            lines.push((start, index, true));
            start = index + 1;
        }
    }
    if start < text.len() {
        lines.push((start, text.len(), false));
    }
    let keys: Vec<String> = lines
        .iter()
        .map(|&(start, end, _)| normalize(text[start..end].trim_end()))
        .collect();
    let mut out = Vec::new();
    let mut index = 0;
    while index + wanted.len() <= lines.len() {
        let fits = (0..wanted.len()).all(|offset| keys[index + offset] == wanted[offset]);
        let last = lines[index + wanted.len() - 1];
        if fits && (!wants_newline || last.2) {
            let end = if wants_newline { last.1 + 1 } else { last.1 };
            out.push((lines[index].0, end));
            index += wanted.len();
        } else {
            index += 1;
        }
    }
    out
}

/// `\r\n` when CRLF is the majority, `\n` when only LF appears, else `fallback`.
fn line_ending<'a>(text: &str, fallback: &'a str) -> &'a str {
    let (crlf, lf) = count_endings(text);
    if crlf == 0 {
        return if lf > 0 { "\n" } else { fallback };
    }
    match crlf.cmp(&lf) {
        std::cmp::Ordering::Greater => "\r\n",
        std::cmp::Ordering::Less => "\n",
        std::cmp::Ordering::Equal => fallback,
    }
}

fn count_endings(text: &str) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut crlf = 0;
    let mut lf = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte == b'\n' {
            if index > 0 && bytes[index - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    (crlf, lf)
}

/// Gives the LF `replacement` the line endings of the `region` it replaces.
fn with_region_endings(region: &str, replacement: &str, file_ending: &str) -> String {
    if !replacement.contains('\n') {
        return replacement.to_string();
    }
    let fallback = line_ending(region, file_ending);
    let (crlf, lf) = count_endings(region);
    if crlf == 0 || lf == 0 {
        let ending = if crlf > 0 {
            "\r\n"
        } else if lf > 0 {
            "\n"
        } else {
            fallback
        };
        return replacement.replace('\n', ending);
    }
    // Mixed: align lines, keep each kept line's ending, give a changed line the ending
    // of the line it replaces, and extra lines the region's majority ending.
    let old_lines = split_keep_endings(region);
    let new_lines: Vec<&str> = replacement.split('\n').collect();
    let old_keys: Vec<&str> = old_lines.iter().map(|(text, _)| text.trim_end()).collect();
    let new_keys: Vec<&str> = new_lines.iter().map(|text| text.trim_end()).collect();
    let pairs = lcs_pairs(&old_keys, &new_keys);
    let mut endings: Vec<Option<&str>> = vec![None; new_lines.len()];
    let mut previous = (0usize, 0usize);
    let mut anchors = pairs.clone();
    anchors.push((old_lines.len(), new_lines.len()));
    for (old_at, new_at) in anchors {
        // Unmatched lines between the previous anchor and this one pair up in order.
        let gap_old = previous.0..old_at;
        for (offset, new_index) in (previous.1..new_at).enumerate() {
            let replaced = gap_old.start + offset;
            if replaced < gap_old.end {
                endings[new_index] = Some(old_lines[replaced].1);
            }
        }
        if old_at < old_lines.len() && new_at < new_lines.len() {
            endings[new_at] = Some(old_lines[old_at].1);
        }
        previous = (old_at + 1, new_at + 1);
    }
    let mut out = String::with_capacity(replacement.len() + new_lines.len());
    let last = new_lines.len() - 1;
    for (index, line) in new_lines.iter().enumerate() {
        out.push_str(line);
        if index < last {
            let ending = match endings[index] {
                Some("") | None => fallback,
                Some(ending) => ending,
            };
            out.push_str(ending);
        }
    }
    out
}

fn split_keep_endings(text: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find('\n') {
            Some(newline) => {
                let (line, ending) = if newline > 0 && rest.as_bytes()[newline - 1] == b'\r' {
                    (&rest[..newline - 1], &rest[newline - 1..=newline])
                } else {
                    (&rest[..newline], &rest[newline..=newline])
                };
                out.push((line, ending));
                rest = &rest[newline + 1..];
            }
            None => {
                out.push((rest, ""));
                rest = "";
            }
        }
    }
    out
}

/// Index pairs of a longest common subsequence.
fn lcs_pairs(left: &[&str], right: &[&str]) -> Vec<(usize, usize)> {
    let (n, m) = (left.len(), right.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > 4_000_000 {
        return Vec::new();
    }
    let mut table = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if left[i] == right[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if left[i] == right[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

const HINT_LINES: usize = 12;
const HINT_LINE_LENGTH: usize = 200;

/// OpenCode's miss hint: "already applied", or the closest lines of the file, limited
/// to the span that actually matched (spec section 9, item 18).
pub fn miss_hint(text: &str, search: &str, replacement: &str) -> Option<String> {
    if replacement.trim().chars().count() >= 20 && normalize(text).contains(&normalize(replacement))
    {
        return Some(
            "newString is already in the file, so this edit may already be applied.".into(),
        );
    }
    let key = |line: &str| -> String {
        normalize(line)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let file_lines: Vec<&str> = text.split('\n').collect();
    let file_keys: Vec<String> = file_lines.iter().map(|line| key(line)).collect();
    let mut votes: std::collections::HashMap<isize, Vec<usize>> = Default::default();
    let mut wanted = 0;
    for (offset, line) in search.split('\n').enumerate() {
        if !line.chars().any(char::is_alphanumeric) {
            continue;
        }
        wanted += 1;
        let line_key = key(line);
        for (index, file_key) in file_keys.iter().enumerate() {
            if *file_key == line_key {
                votes
                    .entry(index as isize - offset as isize)
                    .or_default()
                    .push(index);
            }
        }
    }
    if wanted == 0 {
        return None;
    }
    let (_, matched) = votes
        .into_iter()
        .max_by_key(|(start, lines)| (lines.len(), -start))?;
    if matched.len() * 2 < wanted {
        return None;
    }
    let first = *matched.iter().min()?;
    let last = (*matched.iter().max()?).min(first + HINT_LINES - 1);
    let mut out = String::from("The closest lines in the file:");
    for (index, line) in file_lines.iter().enumerate().take(last + 1).skip(first) {
        let shown: String = line.chars().take(HINT_LINE_LENGTH).collect();
        let cut = if line.chars().count() > HINT_LINE_LENGTH {
            "…"
        } else {
            ""
        };
        out.push_str(&format!("\n{}: {shown}{cut}", index + 1));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(source: &str, old: &str, new: &str) -> Result<String, EditError> {
        apply_edit(source, old, new, false).map(|edited| edited.text)
    }

    #[test]
    fn matching_table() {
        struct Case {
            name: &'static str,
            source: &'static str,
            old: &'static str,
            new: &'static str,
            expected: Result<&'static str, EditError>,
        }
        let cases = [
            Case {
                name: "exact LF",
                source: "a\nb\nc\n",
                old: "b\n",
                new: "B\nB2\n",
                expected: Ok("a\nB\nB2\nc\n"),
            },
            Case {
                name: "CRLF file keeps CRLF in new lines",
                source: "a\r\nb\r\nc\r\n",
                old: "a\nb\n",
                new: "x\ny\nz\n",
                expected: Ok("x\r\ny\r\nz\r\nc\r\n"),
            },
            Case {
                name: "CRLF file, match within a line",
                source: "let a = 1;\r\nlet b = 2;\r\n",
                old: "b = 2",
                new: "b = 3",
                expected: Ok("let a = 1;\r\nlet b = 3;\r\n"),
            },
            Case {
                name: "mixed endings keep each line's ending",
                source: "one\r\ntwo\nthree\r\n",
                old: "one\ntwo\nthree\n",
                new: "one\nTWO\nthree\nfour\n",
                expected: Ok("one\r\nTWO\nthree\r\nfour\r\n"),
            },
            Case {
                name: "curly quotes in file",
                source: "say(\u{201C}hi\u{201D});\n",
                old: "say(\"hi\");",
                new: "say(\"bye\");",
                expected: Ok("say(\"bye\");\n"),
            },
            Case {
                name: "curly quotes in oldString",
                source: "it's fine\n",
                old: "it\u{2019}s fine",
                new: "it is fine",
                expected: Ok("it is fine\n"),
            },
            Case {
                name: "dashes and nbsp",
                source: "a \u{2014} b\u{00A0}c\n",
                old: "a - b c",
                new: "a, b, c",
                expected: Ok("a, b, c\n"),
            },
            Case {
                name: "trailing whitespace in file",
                source: "fn a() {   \n    x();\t\n}\n",
                old: "fn a() {\n    x();\n}",
                new: "fn a() {\n    y();\n}",
                expected: Ok("fn a() {\n    y();\n}\n"),
            },
            Case {
                name: "trailing whitespace in oldString with newline",
                source: "a\nb\nc\n",
                old: "b  \n",
                new: "B\n",
                expected: Ok("a\nB\nc\n"),
            },
            Case {
                name: "leading whitespace must match",
                source: "    x();\n",
                old: "x();\n  ",
                new: "y();",
                expected: Err(EditError::NotFound { hint: None }),
            },
            Case {
                name: "multiple matches",
                source: "x\nx\n",
                old: "x",
                new: "y",
                expected: Err(EditError::Ambiguous { count: 2 }),
            },
            Case {
                name: "identical",
                source: "x",
                old: "x",
                new: "x",
                expected: Err(EditError::Identical),
            },
            Case {
                name: "empty old",
                source: "x",
                old: "",
                new: "y",
                expected: Err(EditError::EmptyOld),
            },
            Case {
                name: "line-ending change applies to exact bytes",
                source: "a\r\nb\r\n",
                old: "a\r\n",
                new: "a\n",
                expected: Ok("a\nb\r\n"),
            },
            Case {
                name: "line-ending change that is already there",
                source: "a\nb\n",
                old: "a\r\n",
                new: "a\n",
                expected: Err(EditError::NotFound { hint: None }),
            },
            Case {
                name: "no-op after normalisation",
                source: "say \u{201C}x\u{201D}\n",
                old: "say \"x\"",
                new: "say \u{201C}x\u{201D}",
                expected: Err(EditError::Unchanged),
            },
            Case {
                name: "no final newline kept",
                source: "a\nb",
                old: "b",
                new: "c",
                expected: Ok("a\nc"),
            },
            Case {
                name: "multibyte text around the match",
                source: "héllo wörld\n",
                old: "wörld",
                new: "welt",
                expected: Ok("héllo welt\n"),
            },
            Case {
                name: "typographic tier with multibyte before match",
                source: "é \u{2018}q\u{2019} z\n",
                old: "'q' z",
                new: "Q",
                expected: Ok("é Q\n"),
            },
        ];
        for case in cases {
            let got = edit(case.source, case.old, case.new);
            let got = match got {
                Ok(text) => Ok(text),
                Err(EditError::NotFound { .. }) => Err(EditError::NotFound { hint: None }),
                Err(other) => Err(other),
            };
            let expected = case.expected.map(str::to_string);
            assert_eq!(got, expected, "case: {}", case.name);
        }
    }

    #[test]
    fn replace_all_counts_every_match() {
        let edited = apply_edit("foo bar foo\nfoo\n", "foo", "baz", true).unwrap();
        assert_eq!(edited.text, "baz bar baz\nbaz\n");
        assert_eq!(edited.replacements, 3);
    }

    #[test]
    fn replace_all_on_crlf_file() {
        let edited = apply_edit("a\r\nx\r\na\r\n", "a\n", "b\nc\n", true).unwrap();
        assert_eq!(edited.text, "b\r\nc\r\nx\r\nb\r\nc\r\n");
    }

    #[test]
    fn miss_hint_shows_closest_lines() {
        let source = "fn main() {\n    let total = 1;\n    println!(\"{total}\");\n}\n";
        let error = apply_edit(
            source,
            "    let total = 2;\n    println!(\"{total}\");",
            "x",
            false,
        )
        .unwrap_err();
        let EditError::NotFound { hint: Some(hint) } = &error else {
            panic!("{error:?}");
        };
        assert!(hint.starts_with("The closest lines in the file:"), "{hint}");
        assert!(hint.contains("3:     println!"), "{hint}");
        assert!(
            error
                .message("f.rs")
                .starts_with("Could not find oldString in f.rs.")
        );
    }

    #[test]
    fn miss_hint_detects_already_applied() {
        let source = "const greeting = \"hello there, world\";\n";
        let error = apply_edit(
            source,
            "const greeting = \"hi\";",
            "const greeting = \"hello there, world\";",
            false,
        )
        .unwrap_err();
        assert_eq!(
            error,
            EditError::NotFound {
                hint: Some(
                    "newString is already in the file, so this edit may already be applied.".into()
                )
            }
        );
    }
}
