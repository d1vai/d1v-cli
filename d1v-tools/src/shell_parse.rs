//! A conservative POSIX-shell tokenizer for permission checks.
//!
//! It does not try to run anything: it splits a command line into simple commands
//! (on `;`, `&&`, `||`, `|`, `&`, newlines and parentheses), removes quotes, expands
//! `~` and `$HOME`, and marks every word whose value depends on run time (other
//! variables, command substitution, arithmetic) so the caller can refuse to guess.

/// One word after quote removal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// The word as written.
    pub raw: String,
    /// The value the shell would pass, when it is known without running anything.
    pub value: Option<String>,
    /// Byte offset in `value` of the first unquoted glob character (`*`, `?`, `[`, `{`).
    pub glob_at: Option<usize>,
    /// Scripts inside `$(…)` and backticks, to be checked as commands too.
    pub substitutions: Vec<String>,
}

impl Word {
    pub fn is_literal(&self, text: &str) -> bool {
        self.value.as_deref() == Some(text)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    /// `>`, `>>`, `>|`, `&>`, `&>>`, `<`, `<<`, `<<<`, `>&`, `<&`, `<>`, with any fd
    /// number in front dropped.
    pub op: String,
    pub target: Option<Word>,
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
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub commands: Vec<Simple>,
    /// Any list, pipeline, background or subshell operator, or a newline.
    pub has_operators: bool,
    pub has_redirects: bool,
    pub has_substitutions: bool,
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
    Op,
    Redirect(String),
}

/// Parses `script`. `home` replaces `~` and `$HOME`.
pub fn parse(script: &str, home: &str) -> Result<Parsed, String> {
    if script.len() > 64 * 1024 {
        return Err("the command is too long to check".into());
    }
    let tokens = Lexer {
        chars: script.chars().collect(),
        pos: 0,
        home,
    }
    .run()?;
    let mut parsed = Parsed::default();
    let mut current = Simple::default();
    let mut iter = tokens.into_iter().peekable();
    while let Some(token) = iter.next() {
        match token {
            Token::Op => {
                parsed.has_operators = true;
                if !current.words.is_empty() || !current.redirects.is_empty() {
                    parsed.commands.push(std::mem::take(&mut current));
                }
            }
            Token::Redirect(op) => {
                parsed.has_redirects = true;
                let target = match iter.peek() {
                    Some(Token::Word(_)) => match iter.next() {
                        Some(Token::Word(word)) => Some(word),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(word) = &target
                    && !word.substitutions.is_empty()
                {
                    parsed.has_substitutions = true;
                }
                current.redirects.push(Redirect { op, target });
            }
            Token::Word(word) => {
                if !word.substitutions.is_empty() {
                    parsed.has_substitutions = true;
                }
                current.words.push(word);
            }
        }
    }
    if !current.words.is_empty() || !current.redirects.is_empty() {
        parsed.commands.push(current);
    }
    Ok(parsed)
}

struct Lexer<'a> {
    chars: Vec<char>,
    pos: usize,
    home: &'a str,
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

    fn run(mut self) -> Result<Vec<Token>, String> {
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
                '\n' | ';' | '(' | ')' => {
                    self.pos += 1;
                    tokens.push(Token::Op);
                }
                '&' => {
                    if self.peek_at(1) == Some('&') {
                        self.pos += 2;
                        tokens.push(Token::Op);
                    } else if self.peek_at(1) == Some('>') {
                        self.pos += 2;
                        let op = if self.peek() == Some('>') {
                            self.pos += 1;
                            "&>>"
                        } else {
                            "&>"
                        };
                        tokens.push(Token::Redirect(op.into()));
                    } else {
                        self.pos += 1;
                        tokens.push(Token::Op);
                    }
                }
                '|' => {
                    self.pos += 1;
                    if matches!(self.peek(), Some('|') | Some('&')) {
                        self.pos += 1;
                    }
                    tokens.push(Token::Op);
                }
                '<' | '>' => tokens.push(Token::Redirect(self.redirect_op())),
                _ => {
                    let start = self.pos;
                    let word = self.word()?;
                    // `2>file`: digits directly before a redirect are its fd.
                    if matches!(self.peek(), Some('<') | Some('>'))
                        && !word.raw.is_empty()
                        && word.raw.chars().all(|c| c.is_ascii_digit())
                        && self.pos > start
                    {
                        tokens.push(Token::Redirect(self.redirect_op()));
                    } else {
                        tokens.push(Token::Word(word));
                    }
                }
            }
        }
        Ok(tokens)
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
        let mut value = String::new();
        let mut known = true;
        let mut glob_at = None;
        let mut substitutions = Vec::new();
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
                            value.push(next);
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
                                value.push(other);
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
                                        value.push(next);
                                        self.pos += 1;
                                    }
                                    Some('\n') => self.pos += 1,
                                    _ => value.push('\\'),
                                }
                            }
                            Some('$') => self.dollar(&mut value, &mut known, &mut substitutions)?,
                            Some('`') => {
                                substitutions.push(self.backtick()?);
                                known = false;
                            }
                            Some(other) => {
                                value.push(other);
                                self.pos += 1;
                            }
                        }
                    }
                }
                '$' => self.dollar(&mut value, &mut known, &mut substitutions)?,
                '`' => {
                    substitutions.push(self.backtick()?);
                    known = false;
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
                        value.push_str(self.home);
                    } else {
                        // `~user` or `~+`: someone else's home or a shell variable.
                        known = false;
                        value.push('~');
                        value.push_str(&user);
                    }
                }
                '*' | '?' | '[' | '{' => {
                    if glob_at.is_none() {
                        glob_at = Some(value.len());
                    }
                    value.push(c);
                    self.pos += 1;
                }
                other => {
                    value.push(other);
                    self.pos += 1;
                }
            }
        }
        let raw: String = self.chars[start..self.pos].iter().collect();
        // A lone `{` or `}` is a group marker, not a brace expansion.
        if raw == "{" || raw == "}" {
            glob_at = None;
        }
        Ok(Word {
            raw,
            value: known.then_some(value),
            glob_at,
            substitutions,
        })
    }

    /// Handles a `$` at `self.pos`.
    fn dollar(
        &mut self,
        value: &mut String,
        known: &mut bool,
        substitutions: &mut Vec<String>,
    ) -> Result<(), String> {
        self.pos += 1;
        match self.peek() {
            Some('(') if self.peek_at(1) == Some('(') => {
                self.pos += 2;
                self.balanced('(', ')', 2)?;
                *known = false;
            }
            Some('(') => {
                self.pos += 1;
                let inner = self.balanced('(', ')', 1)?;
                substitutions.push(inner);
                *known = false;
            }
            Some('{') => {
                self.pos += 1;
                let inner = self.balanced('{', '}', 1)?;
                if inner == "HOME" {
                    value.push_str(self.home);
                } else {
                    *known = false;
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
                *known = false;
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
                    value.push_str(self.home);
                } else {
                    *known = false;
                }
            }
            Some(c) if c.is_ascii_digit() || "@*#?$!-".contains(c) => {
                self.pos += 1;
                *known = false;
            }
            _ => value.push('$'),
        }
        Ok(())
    }

    /// Reads up to the closer that brings `depth` to zero; returns the text inside.
    fn balanced(&mut self, open: char, close: char, mut depth: usize) -> Result<String, String> {
        let start = self.pos;
        loop {
            let Some(c) = self.peek() else {
                return Err(format!("unterminated {open}…{close}"));
            };
            match c {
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
