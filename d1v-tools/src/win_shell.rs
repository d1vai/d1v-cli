//! A conservative tokenizer for PowerShell and cmd.exe command lines, for the
//! Windows permission checks (`permissions.rs`). Like `shell_parse` it runs nothing:
//! it splits a command line into statements and words, removes quotes, expands the
//! spellings of the home folder it knows (`~`, `$HOME`, `$env:USERPROFILE`,
//! `%USERPROFILE%`, `%HOMEDRIVE%%HOMEPATH%`), and marks a word computed at run time
//! when it holds any other variable.
//!
//! Anything it cannot read with certainty is an error, so the caller asks the user:
//! PowerShell script blocks, subexpressions, splatting, escapes (a backtick can hide a
//! word: ``Re`move-Item``), type literals, here-strings, `--%`; cmd parentheses, `^`
//! escapes and batch arguments (`%1`, `%~dp0`, `%%i`).
//!
//! The result reuses [`Parsed`], so the analyser treats both kinds of shell alike.

#![cfg_attr(not(windows), allow(dead_code))]

use crate::shell_parse::{Parsed, Redirect, Simple, Word};

/// The language of a Windows shell other than Git Bash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    PowerShell,
    Cmd,
}

impl Dialect {
    pub fn label(self) -> &'static str {
        match self {
            Self::PowerShell => "PowerShell",
            Self::Cmd => "cmd",
        }
    }
}

enum Token {
    Word(Word),
    Op,
    Redirect(String),
}

/// Parses `script` as `dialect`. `home` replaces the home folder's spellings.
pub fn parse(script: &str, dialect: Dialect, home: &str) -> Result<Parsed, String> {
    if script.len() > 64 * 1024 {
        return Err("the command is too long to check".into());
    }
    let tokens = Lexer {
        chars: script.chars().collect(),
        pos: 0,
        home,
        dialect,
        at_start: true,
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
                if target.is_none() && op != "<" {
                    return Err(format!("a redirect ({op}) has no target"));
                }
                current.redirects.push(Redirect {
                    op,
                    target,
                    heredoc: None,
                });
            }
            Token::Word(word) => current.words.push(word),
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
    dialect: Dialect,
    /// No word yet in this statement (PowerShell's `&` call operator, cmd's `@`).
    at_start: bool,
}

/// A word being built.
#[derive(Default)]
struct Building {
    raw: String,
    value: String,
    computed: bool,
    glob_at: Option<usize>,
}

impl Building {
    fn finish(self) -> Word {
        Word {
            raw: self.raw,
            value: (!self.computed).then_some(self.value),
            glob_at: if self.computed { None } else { self.glob_at },
            ..Word::default()
        }
    }
}

impl Lexer<'_> {
    fn peek(&self, ahead: usize) -> Option<char> {
        self.chars.get(self.pos + ahead).copied()
    }

    fn run(mut self) -> Result<Vec<Token>, String> {
        let mut tokens = Vec::new();
        while let Some(c) = self.peek(0) {
            match c {
                ' ' | '\t' | '\r' => self.pos += 1,
                '\n' => {
                    self.pos += 1;
                    self.op(&mut tokens);
                }
                '|' => {
                    self.pos += if self.peek(1) == Some('|') { 2 } else { 1 };
                    self.op(&mut tokens);
                }
                '&' => {
                    if self.peek(1) == Some('&') {
                        self.pos += 2;
                        self.op(&mut tokens);
                    } else if self.dialect == Dialect::PowerShell && self.at_start {
                        // The call operator: `& "C:\x\rm.exe" -r ~` runs the next word.
                        self.pos += 1;
                    } else {
                        self.pos += 1;
                        self.op(&mut tokens);
                    }
                }
                ';' if self.dialect == Dialect::PowerShell => {
                    self.pos += 1;
                    self.op(&mut tokens);
                }
                ',' | ';' | '=' if self.dialect == Dialect::Cmd => self.pos += 1,
                ',' if self.dialect == Dialect::PowerShell => self.pos += 1,
                '@' if self.dialect == Dialect::Cmd && self.at_start => self.pos += 1,
                '>' | '<' => self.redirect(&mut tokens, String::new())?,
                '*' if self.dialect == Dialect::PowerShell && self.peek(1) == Some('>') => {
                    self.pos += 1;
                    self.redirect(&mut tokens, String::new())?;
                }
                '0'..='9' if self.peek(1) == Some('>') => {
                    self.pos += 1;
                    self.redirect(&mut tokens, String::new())?;
                }
                '#' if self.dialect == Dialect::PowerShell => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.pos += 1;
                    }
                }
                _ => {
                    let word = self.word()?;
                    self.at_start = false;
                    tokens.push(Token::Word(word));
                }
            }
        }
        Ok(tokens)
    }

    fn op(&mut self, tokens: &mut Vec<Token>) {
        self.at_start = true;
        tokens.push(Token::Op);
    }

    /// `>`, `>>`, `>&` (a descriptor copy such as `2>&1`) or `<`.
    fn redirect(&mut self, tokens: &mut Vec<Token>, mut op: String) -> Result<(), String> {
        match self.peek(0) {
            Some('<') => {
                if self.dialect == Dialect::PowerShell {
                    return Err("PowerShell reserves `<`".into());
                }
                self.pos += 1;
                op.push('<');
            }
            _ => {
                self.pos += 1;
                op.push('>');
                if self.peek(0) == Some('>') {
                    self.pos += 1;
                    op.push('>');
                } else if self.peek(0) == Some('&') {
                    self.pos += 1;
                    op.push('&');
                }
            }
        }
        tokens.push(Token::Redirect(op));
        Ok(())
    }

    fn ends_word(&self, c: char) -> bool {
        if c.is_whitespace() || matches!(c, '|' | '&' | '>' | '<') {
            return true;
        }
        match self.dialect {
            Dialect::PowerShell => matches!(c, ';' | ','),
            Dialect::Cmd => matches!(c, ',' | ';' | '='),
        }
    }

    fn word(&mut self) -> Result<Word, String> {
        let mut word = Building::default();
        let start = self.pos;
        // `~` alone or before a separator is the home folder (PowerShell).
        if self.dialect == Dialect::PowerShell
            && self.peek(0) == Some('~')
            && self
                .peek(1)
                .is_none_or(|c| matches!(c, '\\' | '/') || self.ends_word(c))
        {
            self.pos += 1;
            word.value.push_str(self.home);
        }
        while let Some(c) = self.peek(0) {
            if self.ends_word(c) {
                break;
            }
            match (self.dialect, c) {
                (Dialect::PowerShell, '\'') => {
                    self.pos += 1;
                    loop {
                        match self.peek(0) {
                            None => return Err("a quote is not closed".into()),
                            Some('\'') if self.peek(1) == Some('\'') => {
                                word.value.push('\'');
                                self.pos += 2;
                            }
                            Some('\'') => {
                                self.pos += 1;
                                break;
                            }
                            Some(other) => {
                                word.value.push(other);
                                self.pos += 1;
                            }
                        }
                    }
                }
                (_, '"') => {
                    self.pos += 1;
                    loop {
                        match self.peek(0) {
                            None => return Err("a quote is not closed".into()),
                            Some('"')
                                if self.dialect == Dialect::PowerShell
                                    && self.peek(1) == Some('"') =>
                            {
                                word.value.push('"');
                                self.pos += 2;
                            }
                            Some('"') => {
                                self.pos += 1;
                                break;
                            }
                            Some('$') if self.dialect == Dialect::PowerShell => {
                                self.variable(&mut word)?
                            }
                            Some('%') if self.dialect == Dialect::Cmd => self.percent(&mut word)?,
                            Some('`') => return Err("PowerShell escapes cannot be checked".into()),
                            Some(other) => {
                                word.value.push(other);
                                self.pos += 1;
                            }
                        }
                    }
                }
                (Dialect::PowerShell, '`') => {
                    return Err("PowerShell escapes cannot be checked".into());
                }
                (Dialect::PowerShell, '$') => self.variable(&mut word)?,
                (Dialect::PowerShell, '(' | ')' | '{' | '}') => {
                    return Err("PowerShell expressions and script blocks cannot be checked".into());
                }
                (Dialect::PowerShell, '@' | '[') if self.pos == start => {
                    return Err(
                        "PowerShell arrays, splatting and type literals cannot be checked".into(),
                    );
                }
                (Dialect::PowerShell, '-')
                    if self.pos == start
                        && self.peek(1) == Some('-')
                        && self.peek(2) == Some('%') =>
                {
                    return Err("PowerShell's stop-parsing token cannot be checked".into());
                }
                (Dialect::Cmd, '^') => return Err("cmd escapes cannot be checked".into()),
                (Dialect::Cmd, '(' | ')') => {
                    return Err("cmd blocks cannot be checked".into());
                }
                (Dialect::Cmd, '%') => self.percent(&mut word)?,
                // `-Path:~` is the home folder too.
                (Dialect::PowerShell, '~')
                    if self.pos > start
                        && self.chars[self.pos - 1] == ':'
                        && self.chars[start] == '-'
                        && self.chars[start + 1..self.pos - 1]
                            .iter()
                            .all(|c| c.is_ascii_alphabetic())
                        && self
                            .peek(1)
                            .is_none_or(|c| matches!(c, '\\' | '/') || self.ends_word(c)) =>
                {
                    self.pos += 1;
                    word.value.push_str(self.home);
                }
                (_, '*' | '?') | (Dialect::PowerShell, '[') => {
                    word.glob_at.get_or_insert(word.value.len());
                    word.value.push(c);
                    self.pos += 1;
                }
                _ => {
                    word.value.push(c);
                    self.pos += 1;
                }
            }
        }
        word.raw = self.chars[start..self.pos].iter().collect();
        Ok(word.finish())
    }

    /// `$name`, `$env:NAME`; `$HOME` and `$env:USERPROFILE` are the home folder.
    fn variable(&mut self, word: &mut Building) -> Result<(), String> {
        match self.peek(1) {
            Some('(') => return Err("PowerShell subexpressions cannot be checked".into()),
            Some('{') => return Err("PowerShell braced variables cannot be checked".into()),
            Some(c) if c.is_ascii_alphanumeric() || c == '_' => {}
            _ => {
                word.value.push('$');
                self.pos += 1;
                return Ok(());
            }
        }
        self.pos += 1;
        let mut name = String::new();
        while let Some(c) = self.peek(0) {
            if c.is_ascii_alphanumeric()
                || c == '_'
                || (c == ':' && name.eq_ignore_ascii_case("env"))
            {
                name.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        let name = name.to_ascii_lowercase();
        if matches!(name.as_str(), "home" | "env:userprofile") {
            word.value.push_str(self.home);
        } else {
            word.computed = true;
        }
        Ok(())
    }

    /// `%NAME%`; `%USERPROFILE%` and `%HOMEDRIVE%%HOMEPATH%` are the home folder.
    fn percent(&mut self, word: &mut Building) -> Result<(), String> {
        let rest: String = self.chars[self.pos + 1..].iter().collect();
        if rest.starts_with(['%', '~']) || rest.starts_with(|c: char| c.is_ascii_digit()) {
            return Err("cmd batch arguments cannot be checked".into());
        }
        let Some(end) = rest.find('%') else {
            word.value.push('%');
            self.pos += 1;
            return Ok(());
        };
        let name = rest[..end].to_ascii_lowercase();
        if name.contains(['"', ' ', '\n']) && !name.contains(':') {
            // Not a variable after all: `50% off`.
            word.value.push('%');
            self.pos += 1;
            return Ok(());
        }
        self.pos += end + 2;
        if name == "userprofile" {
            word.value.push_str(self.home);
        } else if name == "homedrive" {
            let next: String = self.chars[self.pos..].iter().take(10).collect();
            if next.eq_ignore_ascii_case("%homepath%") {
                self.pos += 10;
                word.value.push_str(self.home);
            } else {
                word.computed = true;
            }
        } else {
            word.computed = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = r"C:\Users\me";

    fn words(script: &str, dialect: Dialect) -> Vec<Vec<Option<String>>> {
        parse(script, dialect, HOME)
            .unwrap()
            .commands
            .into_iter()
            .map(|command| command.words.into_iter().map(|w| w.value).collect())
            .collect()
    }

    fn some(items: &[&str]) -> Vec<Option<String>> {
        items.iter().map(|item| Some(item.to_string())).collect()
    }

    #[test]
    fn powershell_statements_and_home_spellings() {
        assert_eq!(
            words(
                "Remove-Item ~ -Recurse -Force; rm $HOME\\x",
                Dialect::PowerShell
            ),
            vec![
                some(&["Remove-Item", HOME, "-Recurse", "-Force"]),
                some(&["rm", r"C:\Users\me\x"]),
            ]
        );
        assert_eq!(
            words("ri \"$env:USERPROFILE\" -r | Out-Null", Dialect::PowerShell),
            vec![some(&["ri", HOME, "-r"]), some(&["Out-Null"])]
        );
        assert_eq!(
            words("& 'C:\\Git\\usr\\bin\\rm.exe' -rf ~/x", Dialect::PowerShell),
            vec![some(&[r"C:\Git\usr\bin\rm.exe", "-rf", r"C:\Users\me/x"])]
        );
        assert_eq!(
            words("Remove-Item -Path:~ -LiteralPath:~/x", Dialect::PowerShell),
            vec![some(&[
                "Remove-Item",
                r"-Path:C:\Users\me",
                r"-LiteralPath:C:\Users\me/x"
            ])]
        );
        assert_eq!(
            words("Remove-Item a,b", Dialect::PowerShell),
            vec![some(&["Remove-Item", "a", "b"])]
        );
        assert_eq!(
            words("rm $target -Recurse", Dialect::PowerShell),
            vec![vec![Some("rm".into()), None, Some("-Recurse".into())]]
        );
    }

    #[test]
    fn powershell_constructs_that_hide_words_are_refused() {
        for script in [
            "Re`move-Item ~",
            "Remove-Item $(Get-Location)",
            "Get-ChildItem | ForEach-Object { Remove-Item $_ }",
            "@args",
            "[IO.Directory]::Delete('C:\\x', $true)",
            "Remove-Item \"${HOME}\"",
            "cmd --% /c rd /s /q x",
            "'open",
            "Get-Content < x",
        ] {
            assert!(
                parse(script, Dialect::PowerShell, HOME).is_err(),
                "{script}"
            );
        }
    }

    #[test]
    fn cmd_statements_and_home_spellings() {
        assert_eq!(
            words("rd /s /q %USERPROFILE% & del /s x", Dialect::Cmd),
            vec![some(&["rd", "/s", "/q", HOME]), some(&["del", "/s", "x"])]
        );
        assert_eq!(
            words("@rmdir /S /Q \"%HOMEDRIVE%%HOMEPATH%\"", Dialect::Cmd),
            vec![some(&["rmdir", "/S", "/Q", HOME])]
        );
        assert_eq!(
            words("del %TEMP%\\x", Dialect::Cmd),
            vec![vec![Some("del".into()), None]]
        );
        let parsed = parse("echo hi > %USERPROFILE%\\.ssh\\x 2>&1", Dialect::Cmd, HOME).unwrap();
        let targets: Vec<_> = parsed.commands[0]
            .redirects
            .iter()
            .map(|r| {
                (
                    r.op.clone(),
                    r.target.as_ref().and_then(|t| t.value.clone()),
                )
            })
            .collect();
        assert_eq!(
            targets,
            vec![
                (">".into(), Some(r"C:\Users\me\.ssh\x".into())),
                (">&".into(), Some("1".into()))
            ]
        );
    }

    #[test]
    fn cmd_constructs_that_hide_words_are_refused() {
        for script in [
            "r^d /s /q x",
            "(rd /s /q x)",
            "del %1",
            "del %~dp0x",
            "for %%i in (*) do del %%i",
        ] {
            assert!(parse(script, Dialect::Cmd, HOME).is_err(), "{script}");
        }
    }
}
