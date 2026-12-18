//! Custom slash commands: Markdown prompt files in the project and the user's home.
//!
//! Folders, in order; a command found earlier shadows a later one of the same name:
//! `<cwd>/.d1v/commands/`, `<cwd>/.claude/commands/`, `<cwd>/.opencode/command/`,
//! `~/.d1v/commands/`, `~/.claude/commands/`. Every `*.md` below them counts; a file in
//! a subfolder is named `folder:name`. An optional `---` frontmatter gives
//! `description` and `argument-hint`; without a description the first non-empty line of
//! the body is used (cut to 80 characters).
//!
//! Expansion substitutes `$ARGUMENTS` (the whole argument string) and `$1` … `$9`
//! (whitespace-split). A body with no placeholder gets the arguments appended after a
//! blank line. Nothing is executed: `!` lines and `@file` references stay text.

use std::path::{Path, PathBuf};

use d1v_core::{CoreError, Result};
use d1v_proto::{CommandInfo, CommandSource};

/// The longest description taken from a body line.
const DESCRIPTION_CHARS: usize = 80;
/// Files larger than this are not commands.
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// How deep subfolders are followed.
const MAX_DEPTH: usize = 4;

fn folders(cwd: &Path, home: Option<&Path>) -> Vec<(PathBuf, CommandSource)> {
    let mut out = vec![
        (cwd.join(".d1v/commands"), CommandSource::Project),
        (cwd.join(".claude/commands"), CommandSource::Project),
        (cwd.join(".opencode/command"), CommandSource::Project),
    ];
    if let Some(home) = home {
        out.push((home.join(".d1v/commands"), CommandSource::User));
        out.push((home.join(".claude/commands"), CommandSource::User));
    }
    out
}

/// A command and its file's body, without the frontmatter.
struct Found {
    info: CommandInfo,
    body: String,
}

fn scan(cwd: &Path, home: Option<&Path>) -> Vec<Found> {
    let mut found: Vec<Found> = Vec::new();
    for (folder, source) in folders(cwd, home) {
        let mut files = Vec::new();
        collect(&folder, &folder, 0, &mut files);
        files.sort();
        for (name, path) in files {
            if found.iter().any(|command| command.info.name == name) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            let (meta, body) = split_frontmatter(&text);
            let description = meta
                .iter()
                .find(|(key, _)| key == "description")
                .map(|(_, value)| value.clone())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| first_line(body));
            let argument_hint = meta
                .iter()
                .find(|(key, _)| key == "argument-hint" || key == "argument_hint")
                .map(|(_, value)| value.clone())
                .filter(|value| !value.is_empty());
            // Windows: one separator style (the roots are joined from `.claude/commands`).
            #[cfg(windows)]
            let path = PathBuf::from(path.to_string_lossy().replace('/', "\\"));
            found.push(Found {
                info: CommandInfo {
                    name,
                    description,
                    argument_hint,
                    source,
                    path: path.to_string_lossy().into_owned(),
                },
                body: body.to_string(),
            });
        }
    }
    found.sort_by(|a, b| a.info.name.cmp(&b.info.name));
    found
}

/// `(name, path)` of every `*.md` below `dir`.
fn collect(top: &Path, dir: &Path, depth: usize, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        // Symlinked files count; symlinked folders are not followed.
        let is_file = kind.is_file()
            || (kind.is_symlink() && std::fs::metadata(&path).is_ok_and(|meta| meta.is_file()));
        if kind.is_dir() {
            if depth < MAX_DEPTH && !entry.file_name().to_string_lossy().starts_with('.') {
                collect(top, &path, depth + 1, out);
            }
            continue;
        }
        if !is_file
            || path.extension().is_none_or(|ext| ext != "md")
            || std::fs::metadata(&path).is_ok_and(|meta| meta.len() > MAX_FILE_BYTES)
        {
            continue;
        }
        let Ok(relative) = path
            .with_extension("")
            .strip_prefix(top)
            .map(Path::to_path_buf)
        else {
            continue;
        };
        let name = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");
        if !name.is_empty() && !name.contains(char::is_whitespace) {
            out.push((name, path));
        }
    }
}

/// `key: value` pairs of a leading `---` block, and the rest of the text.
fn split_frontmatter(text: &str) -> (Vec<(String, String)>, &str) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
    else {
        return (Vec::new(), text);
    };
    let mut offset = 0;
    let mut meta = Vec::new();
    for line in rest.split_inclusive('\n') {
        offset += line.len();
        let trimmed = line.trim();
        if trimmed == "---" {
            return (meta, &rest[offset..]);
        }
        if let Some((key, value)) = trimmed.split_once(':') {
            let value = value.trim();
            let value = value
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    value
                        .strip_prefix('\'')
                        .and_then(|value| value.strip_suffix('\''))
                })
                .unwrap_or(value);
            meta.push((key.trim().to_ascii_lowercase(), value.to_string()));
        }
    }
    // No closing line: not frontmatter.
    (Vec::new(), text)
}

fn first_line(body: &str) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let line = line.trim_start_matches('#').trim();
    if line.chars().count() <= DESCRIPTION_CHARS {
        return line.to_string();
    }
    let cut: String = line.chars().take(DESCRIPTION_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// `commands.list`.
pub fn list(cwd: &Path, home: Option<&Path>) -> Vec<CommandInfo> {
    scan(cwd, home)
        .into_iter()
        .map(|command| command.info)
        .collect()
}

/// `commands.expand`.
pub fn expand(cwd: &Path, home: Option<&Path>, name: &str, arguments: &str) -> Result<String> {
    let name = name.trim().trim_start_matches('/');
    let Some(command) = scan(cwd, home)
        .into_iter()
        .find(|command| command.info.name == name)
    else {
        return Err(CoreError::NotFound(format!("command /{name}")));
    };
    Ok(substitute(command.body.trim(), arguments.trim()))
}

/// `$ARGUMENTS` and `$1` … `$9`; arguments are appended when the body has neither.
pub fn substitute(body: &str, arguments: &str) -> String {
    let words: Vec<&str> = arguments.split_whitespace().collect();
    let mut out = String::with_capacity(body.len() + arguments.len());
    let mut placeholder = false;
    let mut rest = body;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(tail) = after.strip_prefix("ARGUMENTS") {
            out.push_str(arguments);
            placeholder = true;
            rest = tail;
        } else if let Some(digit) = after.chars().next().filter(|c| ('1'..='9').contains(c)) {
            let index = digit as usize - '1' as usize;
            out.push_str(words.get(index).copied().unwrap_or_default());
            placeholder = true;
            rest = &after[1..];
        } else {
            out.push('$');
            rest = after;
        }
    }
    out.push_str(rest);
    if !placeholder && !arguments.is_empty() {
        out.push_str("\n\n");
        out.push_str(arguments);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn project_commands_shadow_user_ones_and_subfolders_get_a_prefix() {
        let project = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (cwd, home) = (project.path(), home.path());
        write(
            &cwd.join(".claude/commands/review.md"),
            "---\ndescription: Review the diff\nargument-hint: \"[path]\"\n---\nReview $ARGUMENTS carefully.\n",
        );
        write(
            &cwd.join(".d1v/commands/deploy.md"),
            "# Deploy to staging\n\nRun the deploy for $1 on $2.\n",
        );
        write(
            &cwd.join(".opencode/command/git/sync.md"),
            "Pull and push.\n",
        );
        write(&cwd.join(".claude/commands/notes.txt"), "not a command");
        // Shadowed: the project's `review` wins; `deploy` from .d1v wins over .claude.
        write(&home.join(".claude/commands/review.md"), "User review.");
        write(&cwd.join(".claude/commands/deploy.md"), "Other deploy.");
        write(&home.join(".d1v/commands/standup.md"), &"x".repeat(120));

        let commands = list(cwd, Some(home));
        let summary: Vec<(&str, &str, CommandSource)> = commands
            .iter()
            .map(|c| (c.name.as_str(), c.description.as_str(), c.source))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("deploy", "Deploy to staging", CommandSource::Project),
                ("git:sync", "Pull and push.", CommandSource::Project),
                ("review", "Review the diff", CommandSource::Project),
                (
                    "standup",
                    format!("{}…", "x".repeat(79)).as_str(),
                    CommandSource::User
                ),
            ]
        );
        let review = commands.iter().find(|c| c.name == "review").unwrap();
        assert_eq!(review.argument_hint.as_deref(), Some("[path]"));
        assert!(Path::new(&review.path).ends_with(".claude/commands/review.md"));
        assert!(Path::new(&commands[0].path).ends_with(".d1v/commands/deploy.md"));

        assert_eq!(
            expand(cwd, Some(home), "review", "src/").unwrap(),
            "Review src/ carefully."
        );
        assert_eq!(
            expand(cwd, Some(home), "/deploy", "web prod").unwrap(),
            "# Deploy to staging\n\nRun the deploy for web on prod."
        );
        assert_eq!(
            expand(cwd, Some(home), "git:sync", "--rebase").unwrap(),
            "Pull and push.\n\n--rebase"
        );
        assert!(matches!(
            expand(cwd, Some(home), "missing", ""),
            Err(CoreError::NotFound(_))
        ));
        assert!(
            list(cwd, None)
                .iter()
                .all(|c| c.source == CommandSource::Project)
        );
    }

    #[test]
    fn placeholders() {
        assert_eq!(
            substitute("Fix $1 in $2", "bug main.rs"),
            "Fix bug in main.rs"
        );
        assert_eq!(substitute("Missing $3.", "a b"), "Missing .");
        assert_eq!(substitute("All: $ARGUMENTS", "a  b"), "All: a  b");
        assert_eq!(substitute("No placeholder", ""), "No placeholder");
        assert_eq!(substitute("Cost $5 and $x", "a b c d e"), "Cost e and $x");
        assert_eq!(substitute("Say $", "x"), "Say $\n\nx");
        assert_eq!(
            substitute("!git status\nSee @src/a.rs", "now"),
            "!git status\nSee @src/a.rs\n\nnow"
        );
        let (meta, body) = split_frontmatter("---\ndescription: d\n---\nbody");
        assert_eq!(meta, vec![("description".to_string(), "d".to_string())]);
        assert_eq!(body, "body");
        let (meta, body) = split_frontmatter("---\nno end\nbody");
        assert!(meta.is_empty());
        assert_eq!(body, "---\nno end\nbody");
    }
}
