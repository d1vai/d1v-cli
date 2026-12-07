//! Plain line-based prompts used when the inline TUI cannot start.
//!
//! The inline viewport needs to query the cursor position (`ESC [ 6 n`), and
//! crossterm writes that query to stdout. When stdout is redirected (`| tee`,
//! IDE run panels, CI wrappers) or the terminal never answers the query, the
//! inline prompts cannot work. These fallbacks only need a readable stdin and
//! write everything to stderr, so they keep stdout clean for piped output.

use std::io::{self, BufRead, IsTerminal, Write};

use crossterm::event::{self, KeyCode, KeyModifiers};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use secrecy::SecretString;
use tracing::debug;

use super::Validator;
use crate::error::Error;
use crate::symbols;
use crate::t;

/// Writes `text` to stderr without a trailing newline and flushes it.
fn print(text: &str) -> io::Result<()> {
    let mut err = io::stderr().lock();
    err.write_all(text.as_bytes())?;
    err.flush()
}

/// Reads one line from stdin. End of input counts as a cancel.
fn read_line() -> Result<String, Error> {
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line)? == 0 {
        // Move off the prompt line so later output starts cleanly.
        let _ = print("\n");
        return Err(Error::Canceled);
    }
    Ok(strip_escape_sequences(line.trim_end_matches(['\r', '\n']))
        .trim()
        .to_string())
}

/// Removes ANSI escape sequences from `input`.
///
/// A terminal that answers the cursor position query late leaves the reply
/// (`ESC [ row ; col R`) in stdin, where it would otherwise end up in the
/// first answer typed by the user.
fn strip_escape_sequences(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\x1b' {
            out.push(ch);
            continue;
        }
        if chars.peek() == Some(&'[') {
            chars.next();
            // CSI: parameter/intermediate bytes, then one final byte in `@..=~`.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    out
}

/// Asks a yes/no question. An empty answer picks `default`.
pub fn confirm(label: &str, default: bool) -> Result<bool, Error> {
    let hint = if default { "[Y/n]" } else { "[y/N]" };
    loop {
        print(&format!("{}{label} {hint} ", symbols::PROMPT_PREFIX))?;
        let answer = read_line()?;
        if let Some(choice) = parse_confirm(&answer, default) {
            return Ok(choice);
        }
    }
}

fn parse_confirm(answer: &str, default: bool) -> Option<bool> {
    let answer = answer.to_lowercase();
    match answer.as_str() {
        "" => Some(default),
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ if answer == t!("confirm-yes").to_lowercase() => Some(true),
        _ if answer == t!("confirm-no").to_lowercase() => Some(false),
        _ => None,
    }
}

/// Asks the user to pick one of `options` by number. Returns its index.
pub fn select(
    label: &str,
    description: Option<&str>,
    options: &[(String, Option<String>)],
    default: Option<usize>,
) -> Result<usize, Error> {
    let mut menu = format!("{}{label}\n", symbols::SELECT_PREFIX);
    if let Some(desc) = description {
        menu.push_str(&format!("  {desc}\n"));
    }
    for (i, (option, desc)) in options.iter().enumerate() {
        menu.push_str(&format!("  {}) {option}", i + 1));
        if let Some(desc) = desc {
            menu.push_str(&format!(" - {desc}"));
        }
        menu.push('\n');
    }
    print(&menu)?;

    let default = default.map(|d| d.min(options.len() - 1));
    let hint = match default {
        Some(d) => format!("[1-{}, {}]", options.len(), d + 1),
        None => format!("[1-{}]", options.len()),
    };
    loop {
        print(&format!("  {hint} "))?;
        let answer = read_line()?;
        if let Some(idx) = parse_select(&answer, options.len(), default) {
            return Ok(idx);
        }
    }
}

fn parse_select(answer: &str, n: usize, default: Option<usize>) -> Option<usize> {
    if answer.is_empty() {
        return default;
    }
    match answer.parse::<usize>() {
        Ok(k) if (1..=n).contains(&k) => Some(k - 1),
        _ => None,
    }
}

/// Asks for a single line of text, re-asking until `validator` accepts it.
pub fn text(label: &str, validator: Option<&Validator>) -> Result<String, Error> {
    loop {
        print(&format!("{}{label} ", symbols::PROMPT_PREFIX))?;
        let answer = read_line()?;
        match validator.map(|v| v(&answer)) {
            Some(Err(msg)) => print(&format!("  {}{msg}\n", symbols::ERROR_PREFIX))?,
            _ => return Ok(answer),
        }
    }
}

/// Asks for a secret without echoing it, re-asking until `validator` accepts it.
pub fn password(label: &str, validator: Option<&Validator>) -> Result<SecretString, Error> {
    loop {
        print(&format!("{}{label} ", symbols::PROMPT_PREFIX))?;
        let answer = if io::stdin().is_terminal() {
            read_hidden()?
        } else {
            read_line()?
        };
        match validator.map(|v| v(&answer)) {
            Some(Err(msg)) => print(&format!("  {}{msg}\n", symbols::ERROR_PREFIX))?,
            _ => return Ok(SecretString::from(answer)),
        }
    }
}

/// Reads a line from the terminal in raw mode without echoing it.
///
/// Reading key events does not need the cursor position, so this works even
/// where the inline viewport does not.
fn read_hidden() -> Result<String, Error> {
    enable_raw_mode()?;
    let result = read_hidden_raw();
    if let Err(err) = disable_raw_mode() {
        debug!("failed to disable raw mode: {err}");
    }
    print("\n")?;
    result
}

fn read_hidden_raw() -> Result<String, Error> {
    let mut secret = String::new();
    loop {
        let Some(key) = event::read()?.as_key_press_event() else {
            continue;
        };
        match key.code {
            KeyCode::Enter => return Ok(secret),
            KeyCode::Esc => return Err(Error::Canceled),
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Err(Error::Canceled);
            }
            KeyCode::Backspace => {
                secret.pop();
            }
            KeyCode::Char(ch) => secret.push(ch),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_confirm, parse_select, strip_escape_sequences};

    #[test]
    fn confirm_accepts_common_answers_and_default() {
        assert_eq!(parse_confirm("", false), Some(false));
        assert_eq!(parse_confirm("", true), Some(true));
        assert_eq!(parse_confirm("Y", false), Some(true));
        assert_eq!(parse_confirm("no", true), Some(false));
        assert_eq!(parse_confirm("maybe", true), None);
    }

    #[test]
    fn select_parses_one_based_numbers() {
        assert_eq!(parse_select("2", 3, None), Some(1));
        assert_eq!(parse_select("", 3, Some(0)), Some(0));
        assert_eq!(parse_select("", 3, None), None);
        assert_eq!(parse_select("4", 3, None), None);
        assert_eq!(parse_select("0", 3, None), None);
        assert_eq!(parse_select("x", 3, None), None);
    }

    #[test]
    fn late_cursor_position_reply_is_stripped() {
        assert_eq!(strip_escape_sequences("\x1b[12;1Ry"), "y");
        assert_eq!(strip_escape_sequences("plain"), "plain");
    }
}
