//! A conservative POSIX-shell tokenizer for permission checks.
//!
//! It does not try to run anything: it splits a command line into simple commands
//! (on `;`, `&&`, `||`, `|`, `&`, newlines and parentheses), removes quotes, expands
//! `~` and `$HOME`, and marks every word whose value depends on run time (other
//! variables, command substitution, arithmetic) so the caller can refuse to guess.
//! It keeps where the unknown parts go ([`Hole`]), so a caller that knows a variable
//! can fill it in, and keeps here-document bodies apart from the commands.

/// A part of a word that is not known without running the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hole {
    /// Where it goes: a byte offset in [`Word::partial`].
    pub at: usize,
    /// The variable, when it is a plain `$NAME` or `${NAME}`.
    pub name: Option<String>,
    pub quoted: bool,
}

/// One word after quote removal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Word {
    /// The word as written.
    pub raw: String,
    /// The value the shell would pass, when it is known without running anything.
    pub value: Option<String>,
    /// Byte offset in `value` of the first unquoted glob character (`*`, `?`, `[`, `{`).
    pub glob_at: Option<usize>,
    /// Scripts inside `$(…)` and backticks, to be checked as commands too.
    pub substitutions: Vec<String>,
    /// The word without its unknown parts.
    pub partial: String,
    pub holes: Vec<Hole>,
}

impl Word {
    pub fn is_literal(&self, text: &str) -> bool {
        self.value.as_deref() == Some(text)
    }

    fn hole(&mut self, name: Option<String>, quoted: bool) {
        self.holes.push(Hole {
            at: self.partial.len(),
            name,
            quoted,
        });
    }

    /// The last path component when it is written out: `adb` in `"$SDK/bin/adb"`.
    pub fn literal_name(&self) -> Option<&str> {
        let slash = self.partial.rfind('/')?;
        let name = &self.partial[slash + 1..];
        let known = !name.is_empty()
            && self.holes.iter().all(|hole| hole.at <= slash)
            && self.glob_at.is_none_or(|at| at <= slash);
        known.then_some(name)
    }

    /// Fills the holes `lookup` knows. The word stays as it is unless all are known, and
    /// unless the shell would keep the result one word.
    pub fn fill(&mut self, lookup: impl Fn(&str) -> Option<String>) {
        if self.value.is_some() || self.holes.is_empty() {
            return;
        }
        let mut value = String::new();
        let mut glob_at = self.glob_at;
        let mut from = 0;
        for hole in &self.holes {
            let Some(text) = hole.name.as_deref().and_then(&lookup) else {
                return;
            };
            if !hole.quoted
                && text.contains(|c: char| c.is_whitespace() || matches!(c, '*' | '?' | '[' | '{'))
            {
                return;
            }
            value.push_str(&self.partial[from..hole.at]);
            from = hole.at;
            if self.glob_at.is_some_and(|at| at >= hole.at) {
                glob_at = glob_at.map(|at| at + text.len());
            }
            value.push_str(&text);
        }
        value.push_str(&self.partial[from..]);
        self.value = Some(value);
        self.glob_at = glob_at;
    }
}

/// A here-document's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heredoc {
    pub body: String,
    /// What the shell runs while it reads the body (none when the delimiter is quoted).
    pub substitutions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// `>`, `>>`, `>|`, `&>`, `&>>`, `<`, `<<`, `<<<`, `>&`, `<&`, `<>`, with any fd
    /// number in front dropped.
    pub op: String,
    pub target: Option<Word>,
    pub heredoc: Option<Heredoc>,
}

impl Redirect {
    /// True when the redirect writes to the file named by its target.
    pub fn writes_file(&self) -> bool {
        let Some(target) = &self.target else {
            return false;
        };
        match self.op.as_str() {
            ">" | ">>" | ">|" | "&>" | "&>>" | "<>" => true,
            // `>&2` duplicates a descriptor; `>&file` writes a file.
            ">&" => !target
                .value
                .as_deref()
                .is_some_and(|value| value == "-" || value.chars().all(|c| c.is_ascii_digit())),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Simple {
    pub words: Vec<Word>,
    pub redirects: Vec<Redirect>,
    /// Commands joined by `&&` alone share a chain: a later one runs only after the
    /// earlier ones did.
    pub chain: usize,
    /// It runs whatever the commands before it did, in the shell itself: not after `&&`,
    /// `||` or in a pipeline, a subshell, the background, a group, a loop or a condition.
    pub certain: bool,
    /// Inside a loop or a condition.
    pub nested: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub commands: Vec<Simple>,
    /// Any list, pipeline, background or subshell operator, or a newline.
    pub has_operators: bool,
    pub has_redirects: bool,
    pub has_substitutions: bool,
    /// A function is defined: what a later command does cannot be told from its name.
    pub defines_function: bool,
}

impl Parsed {
    /// One command, no operators, redirects or substitutions.
    pub fn is_simple(&self) -> bool {
        self.commands.len() == 1
            && !self.has_operators
            && !self.has_redirects
            && !self.has_substitutions
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(Word),
    Op(Op),
    /// The operator, and the index of its here-document.
    Redirect(String, Option<usize>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    /// `;` or a newline.
    Next,
    And,
    Or,
    /// `|` or `&`: what stands before it runs in a process of its own.
    Aside,
    Open,
    Close,
}

/// A here-document whose body has not been read yet.
struct Awaited {
    delimiter: String,
    quoted: bool,
    /// `<<-`: tabs in front of the lines do not count.
    dash: bool,
}

/// Parses `script`. `home` replaces `~` and `$HOME`.
pub fn parse(script: &str, home: &str) -> Result<Parsed, String> {
    if script.len() > 64 * 1024 {
        return Err("the command is too long to check".into());
    }
    let (tokens, mut heredocs) = Lexer {
        chars: script.chars().collect(),
        pos: 0,
        home,
        awaited: Vec::new(),
        heredocs: Vec::new(),
    }
    .run()?;
    let mut parsed = Parsed::default();
    let mut current = Simple::default();
    let mut place = Place::default();
    let mut iter = tokens.into_iter().peekable();
    while let Some(token) = iter.next() {
        match token {
            Token::Op(op) => {
                parsed.has_operators = true;
                if op == Op::Open {
                    // `name()` defines a function; `name=(…)` is an array, not an empty text.
                    if iter.peek() == Some(&Token::Op(Op::Close)) {
                        parsed.defines_function = true;
                    }
                    if let Some(word) = current.words.last_mut()
                        && word.raw.ends_with('=')
                    {
                        word.value = None;
                        word.holes.push(Hole {
                            at: word.partial.len(),
                            name: None,
                            quoted: false,
                        });
                    }
                }
                if !current.words.is_empty() || !current.redirects.is_empty() {
                    place.put(&mut current, op);
                    parsed.commands.push(std::mem::take(&mut current));
                }
                place.after(op);
            }
            Token::Redirect(op, heredoc) => {
                parsed.has_redirects = true;
                let target = match iter.peek() {
                    Some(Token::Word(_)) => match iter.next() {
                        Some(Token::Word(word)) => Some(word),
                        _ => None,
                    },
                    _ => None,
                };
                let heredoc = heredoc.and_then(|index| heredocs[index].take());
                if target.iter().any(|word| !word.substitutions.is_empty())
                    || heredoc.iter().any(|text| !text.substitutions.is_empty())
                {
                    parsed.has_substitutions = true;
                }
                current.redirects.push(Redirect {
                    op,
                    target,
                    heredoc,
                });
            }
            Token::Word(word) => {
                if !word.substitutions.is_empty() {
                    parsed.has_substitutions = true;
                }
                if current.words.is_empty() && word.raw == "function" {
                    parsed.defines_function = true;
                }
                current.words.push(word);
            }
        }
    }
    if !current.words.is_empty() || !current.redirects.is_empty() {
        place.put(&mut current, Op::Next);
        parsed.commands.push(current);
    }
    Ok(parsed)
}

/// Where in the script's structure the next command stands.
#[derive(Default)]
struct Place {
    chain: usize,
    /// The next command runs only if the one before it went a certain way.
    conditional: bool,
    /// Open loops and conditions.
    depth: usize,
    /// Open braces.
    groups: usize,
    /// Open parentheses. A `case` pattern closes one that was never opened.
    parens: usize,
}

impl Place {
    fn put(&mut self, command: &mut Simple, next: Op) {
        let first = command.words.first().map(|word| word.raw.as_str());
        if matches!(
            first,
            Some("if" | "while" | "until" | "for" | "select" | "case")
        ) {
            self.depth += 1;
        } else if first == Some("{") {
            self.groups += 1;
        }
        command.nested = self.depth > 0;
        command.chain = self.chain;
        command.certain =
            self.depth + self.groups + self.parens == 0 && !self.conditional && next != Op::Aside;
        if matches!(first, Some("fi" | "done" | "esac")) {
            self.depth = self.depth.saturating_sub(1);
        } else if first == Some("}") {
            self.groups = self.groups.saturating_sub(1);
        }
        if next == Op::Aside {
            // Nothing it sets is seen by any other command.
            self.chain += 1;
        }
    }

    fn after(&mut self, op: Op) {
        match op {
            Op::Open => self.parens += 1,
            Op::Close => self.parens = self.parens.saturating_sub(1),
            _ => {}
        }
        if op != Op::And {
            self.chain += 1;
        }
        self.conditional = matches!(op, Op::And | Op::Or | Op::Aside);
    }
}

struct Lexer<'a> {
    chars: Vec<char>,
    pos: usize,
    home: &'a str,
    awaited: Vec<(usize, Awaited)>,
    heredocs: Vec<Option<Heredoc>>,
}

fn is_meta(c: char) -> bool {
    matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>' | '\n')
}

impl Lexer<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn run(mut self) -> Result<(Vec<Token>, Vec<Option<Heredoc>>), String> {
        let mut tokens = Vec::new();
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\r' => self.pos += 1,
                '\\' if self.peek_at(1) == Some('\n') => self.pos += 2,
                '#' => {
                    while let Some(c) = self.peek() {
                        if c == '\n' {
                            break;
                        }
                        self.pos += 1;
                    }
                }
                '\n' => {
                    self.pos += 1;
                    tokens.push(Token::Op(Op::Next));
                    self.read_heredocs()?;
                }
                ';' | '(' | ')' => {
                    self.pos += 1;
                    tokens.push(Token::Op(match c {
                        '(' => Op::Open,
                        ')' => Op::Close,
                        _ => Op::Next,
                    }));
                }
                '&' => {
                    if self.peek_at(1) == Some('&') {
                        self.pos += 2;
                        tokens.push(Token::Op(Op::And));
                    } else if self.peek_at(1) == Some('>') {
                        self.pos += 2;
                        let op = if self.peek() == Some('>') {
                            self.pos += 1;
                            "&>>"
                        } else {
                            "&>"
                        };
                        tokens.push(Token::Redirect(op.into(), None));
                    } else {
                        self.pos += 1;
                        tokens.push(Token::Op(Op::Aside));
                    }
                }
                '|' => {
                    self.pos += 1;
                    let op = if self.peek() == Some('|') {
                        Op::Or
                    } else {
                        Op::Aside
                    };
                    if matches!(self.peek(), Some('|') | Some('&')) {
                        self.pos += 1;
                    }
                    tokens.push(Token::Op(op));
                }
                '<' | '>' => tokens.push(self.redirect()),
                _ => {
                    let start = self.pos;
                    let word = self.word()?;
                    // `2>file`: digits directly before a redirect are its fd.
                    if matches!(self.peek(), Some('<') | Some('>'))
                        && !word.raw.is_empty()
                        && word.raw.chars().all(|c| c.is_ascii_digit())
                        && self.pos > start
                    {
                        tokens.push(self.redirect());
                    } else {
                        tokens.push(Token::Word(word));
                    }
                }
            }
        }
        // Without a newline after it the here-document is empty.
        self.read_heredocs()?;
        Ok((tokens, self.heredocs))
    }

    fn redirect(&mut self) -> Token {
        let op = self.redirect_op();
        if op != "<<" {
            return Token::Redirect(op, None);
        }
        let index = self.heredocs.len();
        self.heredocs.push(None);
        let awaited = self.awaited_heredoc();
        self.awaited.push((index, awaited));
        Token::Redirect(op, Some(index))
    }

    /// The here-document announced just before `self.pos`, which stays where it is.
    fn awaited_heredoc(&self) -> Awaited {
        let dash = self.pos > 0 && self.chars[self.pos - 1] == '-';
        let mut at = self.pos;
        while matches!(self.chars.get(at), Some(' ' | '\t')) {
            at += 1;
        }
        let mut delimiter = String::new();
        let mut quoted = false;
        let mut quote = None;
        while let Some(&c) = self.chars.get(at) {
            at += 1;
            match (quote, c) {
                (Some(open), c) if c == open => quote = None,
                (None, '\'' | '"') => {
                    quote = Some(c);
                    quoted = true;
                }
                (None, '\\') => {
                    quoted = true;
                    if let Some(&next) = self.chars.get(at) {
                        delimiter.push(next);
                        at += 1;
                    }
                }
                (None, c) if c.is_whitespace() || is_meta(c) => break,
                (_, c) => delimiter.push(c),
            }
        }
        Awaited {
            delimiter,
            quoted,
            dash,
        }
    }

    /// Reads one body that starts at `self.pos`, up to and past its delimiter line.
    fn heredoc_body(&mut self, awaited: &Awaited) -> String {
        let mut body = String::new();
        while self.pos < self.chars.len() {
            let mut line = String::new();
            while let Some(c) = self.peek() {
                self.pos += 1;
                if c == '\n' {
                    break;
                }
                line.push(c);
            }
            let text = if awaited.dash {
                line.trim_start_matches('\t')
            } else {
                line.as_str()
            };
            if text == awaited.delimiter {
                break;
            }
            body.push_str(text);
            body.push('\n');
        }
        body
    }

    fn read_heredocs(&mut self) -> Result<(), String> {
        for (index, awaited) in std::mem::take(&mut self.awaited) {
            let body = self.heredoc_body(&awaited);
            let substitutions = if awaited.quoted {
                Vec::new()
            } else {
                Lexer {
                    chars: body.chars().collect(),
                    pos: 0,
                    home: self.home,
                    awaited: Vec::new(),
                    heredocs: Vec::new(),
                }
                .expansions()?
            };
            self.heredocs[index] = Some(Heredoc {
                body,
                substitutions,
            });
        }
        Ok(())
    }

    /// The scripts run while a text with `$` and backticks in it is expanded.
    fn expansions(mut self) -> Result<Vec<String>, String> {
        let mut word = Word::default();
        while let Some(c) = self.peek() {
            match c {
                '\\' => self.pos += 2,
                '$' => self.dollar(&mut word, true)?,
                '`' => word.substitutions.push(self.backtick()?),
                _ => self.pos += 1,
            }
        }
        Ok(word.substitutions)
    }

    fn redirect_op(&mut self) -> String {
        let mut op = String::new();
        let first = self.peek().unwrap_or('>');
        op.push(first);
        self.pos += 1;
        match (first, self.peek()) {
            ('>', Some('>')) | ('>', Some('|')) | ('>', Some('&')) => {
                op.push(self.peek().unwrap_or('>'));
                self.pos += 1;
            }
            ('<', Some('<')) => {
                op.push('<');
                self.pos += 1;
                if self.peek() == Some('<') {
                    op.push('<');
                    self.pos += 1;
                } else if self.peek() == Some('-') {
                    self.pos += 1;
                }
            }
            ('<', Some('&')) | ('<', Some('>')) => {
                op.push(self.peek().unwrap_or('&'));
                self.pos += 1;
            }
            _ => {}
        }
        op
    }

    fn word(&mut self) -> Result<Word, String> {
        let start = self.pos;
        let mut word = Word::default();
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' || c == '\r' || is_meta(c) {
                break;
            }
            match c {
                '\\' => {
                    self.pos += 1;
                    match self.peek() {
                        Some('\n') => self.pos += 1,
                        Some(next) => {
                            word.partial.push(next);
                            self.pos += 1;
                        }
                        None => {}
                    }
                }
                '\'' => {
                    self.pos += 1;
                    loop {
                        match self.peek() {
                            None => return Err("unterminated single quote".into()),
                            Some('\'') => {
                                self.pos += 1;
                                break;
                            }
                            Some(other) => {
                                word.partial.push(other);
                                self.pos += 1;
                            }
                        }
                    }
                }
                '"' => {
                    self.pos += 1;
                    loop {
                        match self.peek() {
                            None => return Err("unterminated double quote".into()),
                            Some('"') => {
                                self.pos += 1;
                                break;
                            }
                            Some('\\') => {
                                self.pos += 1;
                                match self.peek() {
                                    Some(next @ ('$' | '`' | '"' | '\\')) => {
                                        word.partial.push(next);
                                        self.pos += 1;
                                    }
                                    Some('\n') => self.pos += 1,
                                    _ => word.partial.push('\\'),
                                }
                            }
                            Some('$') => self.dollar(&mut word, true)?,
                            Some('`') => {
                                word.substitutions.push(self.backtick()?);
                                word.hole(None, true);
                            }
                            Some(other) => {
                                word.partial.push(other);
                                self.pos += 1;
                            }
                        }
                    }
                }
                '$' => self.dollar(&mut word, false)?,
                '`' => {
                    word.substitutions.push(self.backtick()?);
                    word.hole(None, false);
                }
                '~' if self.pos == start => {
                    self.pos += 1;
                    let mut user = String::new();
                    while let Some(next) = self.peek() {
                        if next == '/' || next == ' ' || next == '\t' || is_meta(next) {
                            break;
                        }
                        user.push(next);
                        self.pos += 1;
                    }
                    if user.is_empty() {
                        word.partial.push_str(self.home);
                    } else {
                        // `~user` or `~+`: someone else's home or a shell variable.
                        word.hole(None, false);
                        word.partial.push('~');
                        word.partial.push_str(&user);
                    }
                }
                '*' | '?' | '[' | '{' => {
                    if word.glob_at.is_none() {
                        word.glob_at = Some(word.partial.len());
                    }
                    word.partial.push(c);
                    self.pos += 1;
                }
                other => {
                    word.partial.push(other);
                    self.pos += 1;
                }
            }
        }
        word.raw = self.chars[start..self.pos].iter().collect();
        // A lone `{` or `}` is a group marker, not a brace expansion.
        if word.raw == "{" || word.raw == "}" {
            word.glob_at = None;
        }
        word.value = word.holes.is_empty().then(|| word.partial.clone());
        Ok(word)
    }

    /// Handles a `$` at `self.pos`.
    fn dollar(&mut self, word: &mut Word, quoted: bool) -> Result<(), String> {
        self.pos += 1;
        match self.peek() {
            Some('(') if self.peek_at(1) == Some('(') => {
                self.pos += 2;
                self.balanced('(', ')', 2)?;
                word.hole(None, quoted);
            }
            Some('(') => {
                self.pos += 1;
                let inner = self.balanced('(', ')', 1)?;
                word.substitutions.push(inner);
                word.hole(None, quoted);
            }
            Some('{') => {
                self.pos += 1;
                let inner = self.balanced('{', '}', 1)?;
                if inner == "HOME" {
                    word.partial.push_str(self.home);
                } else {
                    let plain = !inner.is_empty()
                        && !inner.starts_with(|c: char| c.is_ascii_digit())
                        && inner.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                    word.hole(plain.then_some(inner), quoted);
                }
            }
            Some('\'') => {
                // ANSI-C quoting: escapes we do not interpret.
                self.pos += 1;
                loop {
                    match self.peek() {
                        None => return Err("unterminated $'…' quote".into()),
                        Some('\\') => self.pos += 2,
                        Some('\'') => {
                            self.pos += 1;
                            break;
                        }
                        Some(_) => self.pos += 1,
                    }
                }
                word.hole(None, quoted);
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(c) = self.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        name.push(c);
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if name == "HOME" {
                    word.partial.push_str(self.home);
                } else {
                    word.hole(Some(name), quoted);
                }
            }
            Some(c) if c.is_ascii_digit() || "@*#?$!-".contains(c) => {
                self.pos += 1;
                word.hole(None, quoted);
            }
            _ => word.partial.push('$'),
        }
        Ok(())
    }

    /// Reads up to the closer that brings `depth` to zero; returns the text inside.
    fn balanced(&mut self, open: char, close: char, mut depth: usize) -> Result<String, String> {
        let start = self.pos;
        let mut awaited = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(format!("unterminated {open}…{close}"));
            };
            match c {
                // `$(cat <<'EOF' … EOF)`: quotes and parentheses in the body mean nothing.
                // Two parentheses are arithmetic, where `<<` shifts.
                '<' if open == '(' && depth == 1 && self.peek_at(1) == Some('<') => {
                    if self.redirect_op() == "<<" {
                        awaited.push(self.awaited_heredoc());
                    }
                }
                '\n' if !awaited.is_empty() => {
                    self.pos += 1;
                    for heredoc in std::mem::take(&mut awaited) {
                        self.heredoc_body(&heredoc);
                    }
                }
                '\\' => self.pos += 2,
                '\'' => {
                    self.pos += 1;
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\'' {
                            break;
                        }
                    }
                }
                '"' => {
                    self.pos += 1;
                    while let Some(c) = self.peek() {
                        self.pos += 1;
                        if c == '\\' {
                            self.pos += 1;
                        } else if c == '"' {
                            break;
                        }
                    }
                }
                c if c == open => {
                    depth += 1;
                    self.pos += 1;
                }
                c if c == close => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        let end = (self.pos - 1).max(start);
                        return Ok(self.chars[start..end].iter().collect());
                    }
                }
                _ => self.pos += 1,
            }
        }
    }

    fn backtick(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut inner = String::new();
        loop {
            match self.peek() {
                None => return Err("unterminated backtick".into()),
                Some('\\') => {
                    if let Some(next) = self.peek_at(1) {
                        inner.push(next);
                    }
                    self.pos += 2;
                }
                Some('`') => {
                    self.pos += 1;
                    return Ok(inner);
                }
                Some(c) => {
                    inner.push(c);
                    self.pos += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(script: &str) -> Vec<Vec<Option<String>>> {
        parse(script, "/home/u")
            .unwrap()
            .commands
            .into_iter()
            .map(|command| command.words.into_iter().map(|word| word.value).collect())
            .collect()
    }

    fn s(text: &str) -> Option<String> {
        Some(text.to_string())
    }

    #[test]
    fn splits_lists_and_pipelines() {
        assert_eq!(
            values("cd ~ && rm -rf . ; ls | wc -l"),
            vec![
                vec![s("cd"), s("/home/u")],
                vec![s("rm"), s("-rf"), s(".")],
                vec![s("ls")],
                vec![s("wc"), s("-l")],
            ]
        );
    }

    #[test]
    fn quotes_and_expansion() {
        assert_eq!(
            values(r#"echo "$HOME/x" '$HOME' ${HOME}/y \~ "a b""#),
            vec![vec![
                s("echo"),
                s("/home/u/x"),
                s("$HOME"),
                s("/home/u/y"),
                s("~"),
                s("a b")
            ]]
        );
        assert_eq!(values("rm -rf $TARGET")[0][2], None);
        assert_eq!(values("rm -rf \"$(pwd)\"")[0][2], None);
    }

    #[test]
    fn substitutions_are_collected() {
        let parsed = parse("echo $(rm -rf ~) `id`", "/h").unwrap();
        assert!(parsed.has_substitutions);
        let subs: Vec<_> = parsed.commands[0]
            .words
            .iter()
            .flat_map(|word| word.substitutions.clone())
            .collect();
        assert_eq!(subs, vec!["rm -rf ~".to_string(), "id".to_string()]);
    }

    #[test]
    fn redirects_are_recognised() {
        let parsed = parse("make 2>&1 > out.log >> ~/x", "/h").unwrap();
        let redirects = &parsed.commands[0].redirects;
        assert_eq!(redirects.len(), 3);
        assert!(!redirects[0].writes_file());
        assert!(redirects[1].writes_file());
        assert_eq!(
            redirects[2].target.as_ref().unwrap().value.as_deref(),
            Some("/h/x")
        );
        assert!(!parsed.is_simple());
    }

    #[test]
    fn globs_are_marked_only_when_unquoted() {
        let parsed = parse("rm -rf ~/* '*'", "/h").unwrap();
        let words = &parsed.commands[0].words;
        assert_eq!(words[2].glob_at, Some(3));
        assert_eq!(words[3].glob_at, None);
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        assert!(parse("echo 'oops", "/h").is_err());
    }
}
