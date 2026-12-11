//! `glob` and `grep` (spec 3.5, 3.6), in process, respecting `.gitignore`.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use d1v_core::{CancellationToken, Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use globset::{Glob, GlobBuilder, GlobMatcher};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args, fsx,
    gate::{self, Subject},
};

pub const DEFAULT_LIMIT: usize = 100;
pub const MAX_LINE_CHARS: usize = 2_000;
pub const OUTPUT_BUDGET: usize = 50 * 1024;
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Files larger than this are not searched.
const MAX_GREP_FILE: u64 = 16 * 1024 * 1024;

pub struct GlobTool(pub Arc<Shared>);
pub struct GrepTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default, deserialize_with = "args::opt_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "args::opt_bool")]
    hidden: Option<bool>,
    #[serde(default, deserialize_with = "args::opt_u64")]
    limit: Option<u64>,
}

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default, deserialize_with = "args::opt_string")]
    path: Option<String>,
    #[serde(default, deserialize_with = "args::opt_string")]
    include: Option<String>,
    #[serde(default, deserialize_with = "args::opt_bool")]
    literal: Option<bool>,
    #[serde(
        rename = "caseSensitive",
        alias = "case_sensitive",
        default,
        deserialize_with = "args::opt_bool"
    )]
    case_sensitive: Option<bool>,
    #[serde(default, deserialize_with = "args::opt_u64")]
    limit: Option<u64>,
}

/// Resolves the search root and checks read permission for it.
async fn search_root(
    shared: &Shared,
    ctx: &ToolContext,
    tool: &str,
    path: Option<&str>,
    what: &str,
) -> Result<PathBuf, ToolOutput> {
    let root = match path {
        Some(path) => gate::resolve_arg(shared, ctx, path),
        None => fsx::resolve(&ctx.cwd, Path::new("/")),
    };
    let shown = fsx::display(&root);
    let ask = gate::Ask {
        summary: format!("Search {shown} for {what}"),
        diff: None,
        preset: gate::effective_preset(ctx),
        tool,
    };
    gate::authorize(ctx, shared, &[Subject::Read(root.clone())], ask).await?;
    if !root.exists() {
        return Err(ToolOutput::error(format!("Path not found: {shown}")));
    }
    Ok(root)
}

fn walker(root: &Path, hidden: bool) -> ignore::Walk {
    ignore::WalkBuilder::new(root)
        .hidden(!hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build()
}

fn mtime(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

#[async_trait]
impl Tool for GlobTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "glob".into(),
            description: "Search file paths using a glob pattern (examples: \"**/*.ts\", \"src/**/*.tsx\"). A pattern without a slash matches file names at any depth. Files ignored by .gitignore are skipped. Returns absolute paths, most recently modified first.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern to match files against"},
                    "path": {"type": "string", "description": "Directory to search. Defaults to the current working directory."},
                    "hidden": {"type": "boolean", "description": "Include hidden files and directories (default: false)."},
                    "limit": {"type": "integer", "minimum": 1, "description": "Maximum number of matching files to return (default: 100)"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: GlobArgs = match args::parse("glob", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if args.pattern.trim().is_empty() {
            return ToolOutput::error("pattern must be a non-empty string");
        }
        let root =
            match search_root(&self.0, ctx, "glob", args.path.as_deref(), &args.pattern).await {
                Ok(root) => root,
                Err(refusal) => return refusal,
            };
        let pattern = args.pattern.trim().trim_start_matches("./").to_string();
        let pattern = if pattern.contains('/') {
            pattern
        } else {
            format!("**/{pattern}")
        };
        let matcher = match GlobBuilder::new(&pattern).literal_separator(true).build() {
            Ok(glob) => glob.compile_matcher(),
            Err(error) => return ToolOutput::error(format!("Invalid glob pattern: {error}")),
        };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT as u64).max(1) as usize;
        let hidden = args.hidden.unwrap_or(false);
        let cancel = ctx.cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            glob_files(&root, &matcher, hidden, limit, &cancel)
        })
        .await;
        match result {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(text)) => ToolOutput::error(text),
            Err(error) => ToolOutput::error(format!("glob failed: {error}")),
        }
    }
}

fn glob_files(
    root: &Path,
    matcher: &GlobMatcher,
    hidden: bool,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let started = Instant::now();
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in walker(root, hidden) {
        if cancel.is_cancelled() {
            return Err("glob was cancelled".into());
        }
        if started.elapsed() > SEARCH_TIMEOUT {
            break;
        }
        let Ok(entry) = entry else { continue };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
        if matcher.is_match(relative) {
            found.push((mtime(entry.path()), entry.path().to_path_buf()));
        }
    }
    if found.is_empty() {
        return Ok("No files found".into());
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = found.len();
    let mut out: Vec<String> = found
        .into_iter()
        .take(limit)
        .map(|(_, path)| fsx::display(&path))
        .collect();
    if total > limit {
        out.push(String::new());
        out.push(format!(
            "(Results are truncated: showing first {limit} results. Consider using a more specific path or pattern.)"
        ));
    }
    Ok(out.join("\n"))
}

#[async_trait]
impl Tool for GrepTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "grep".into(),
            description: "Search file contents using ripgrep's regular expression syntax or literal text matching. Use it to locate specific code, symbols, or text patterns, and narrow searches with `path` or `include`. Returns matching file paths, line numbers, and line previews. Files ignored by .gitignore, hidden files and binary files are skipped.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "minLength": 1, "description": "Regular expression or literal text to match in file contents."},
                    "path": {"type": "string", "description": "File or directory to search. Defaults to the current working directory."},
                    "include": {"type": "string", "description": "Glob pattern to filter files (for example, \"*.js\" or \"*.{ts,tsx}\")"},
                    "literal": {"type": "boolean", "description": "Treat `pattern` as exact text instead of a regular expression (default: false)."},
                    "caseSensitive": {"type": "boolean", "description": "Use case-sensitive matching (default: true)."},
                    "limit": {"type": "integer", "minimum": 1, "description": "Maximum number of matching lines to return (default: 100)"}
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: GrepArgs = match args::parse("grep", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if args.pattern.is_empty() {
            return ToolOutput::error("pattern must be a non-empty string");
        }
        let source = if args.literal.unwrap_or(false) {
            regex::escape(&args.pattern)
        } else {
            args.pattern.clone()
        };
        let regex = match regex::RegexBuilder::new(&source)
            .case_insensitive(!args.case_sensitive.unwrap_or(true))
            .size_limit(64 * 1024 * 1024)
            .build()
        {
            Ok(regex) => regex,
            Err(error) => return ToolOutput::error(format!("Invalid regex pattern: {error}")),
        };
        let include = match args.include.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(glob) => {
                let pattern = if glob.contains('/') {
                    glob.to_string()
                } else {
                    format!("**/{glob}")
                };
                match Glob::new(&pattern) {
                    Ok(glob) => Some(glob.compile_matcher()),
                    Err(error) => {
                        return ToolOutput::error(format!(
                            "Invalid glob in include {glob}: {error}"
                        ));
                    }
                }
            }
        };
        let root =
            match search_root(&self.0, ctx, "grep", args.path.as_deref(), &args.pattern).await {
                Ok(root) => root,
                Err(refusal) => return refusal,
            };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT as u64).max(1) as usize;
        let cancel = ctx.cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            grep_files(&root, &regex, include.as_ref(), limit, &cancel)
        })
        .await;
        match result {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(text)) => ToolOutput::error(text),
            Err(error) => ToolOutput::error(format!("grep failed: {error}")),
        }
    }
}

struct FileMatches {
    path: PathBuf,
    modified: SystemTime,
    lines: Vec<(usize, String)>,
}

fn grep_files(
    root: &Path,
    regex: &regex::Regex,
    include: Option<&GlobMatcher>,
    limit: usize,
    cancel: &CancellationToken,
) -> Result<String, String> {
    let started = Instant::now();
    let mut files: Vec<FileMatches> = Vec::new();
    let mut total = 0usize;
    let mut timed_out = false;
    let single_file = root.is_file();
    let entries: Box<dyn Iterator<Item = PathBuf>> = if single_file {
        Box::new(std::iter::once(root.to_path_buf()))
    } else {
        Box::new(
            walker(root, false)
                .filter_map(Result::ok)
                .filter_map(|entry| {
                    entry
                        .file_type()
                        .is_some_and(|kind| kind.is_file())
                        .then(|| entry.into_path())
                }),
        )
    };
    for path in entries {
        if cancel.is_cancelled() {
            return Err("grep was cancelled".into());
        }
        if started.elapsed() > SEARCH_TIMEOUT {
            timed_out = true;
            break;
        }
        if let Some(include) = include
            && !single_file
        {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if !include.is_match(relative) {
                continue;
            }
        }
        let Some(text) = read_text(&path) else {
            continue;
        };
        let mut lines = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                total += 1;
                let line = line.strip_suffix('\r').unwrap_or(line);
                let shown: String = line.chars().take(MAX_LINE_CHARS).collect();
                lines.push((index + 1, shown));
            }
        }
        if !lines.is_empty() {
            files.push(FileMatches {
                modified: mtime(&path),
                path,
                lines,
            });
        }
    }
    if total == 0 {
        return Ok(if timed_out {
            "No matches found (the search stopped after 30 seconds)".into()
        } else {
            "No matches found".into()
        });
    }
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut body = String::new();
    let mut shown = 0usize;
    'files: for file in &files {
        let mut block = format!("{}:\n", fsx::display(&file.path));
        let mut any = false;
        for (number, line) in &file.lines {
            if shown >= limit {
                break;
            }
            let entry = format!("  Line {number}: {line}\n");
            if body.len() + block.len() + entry.len() > OUTPUT_BUDGET {
                if any {
                    body.push_str(&block);
                }
                break 'files;
            }
            block.push_str(&entry);
            shown += 1;
            any = true;
        }
        if any {
            body.push_str(&block);
            body.push('\n');
        }
        if shown >= limit {
            break;
        }
    }
    let mut out = format!("Found {total} matches\n{}", body.trim_end());
    if shown < total {
        out.push_str(&format!(
            "\n\n(Results are truncated: showing first {shown} results. Consider using a more specific path or pattern.)"
        ));
    }
    if timed_out {
        out.push_str("\n\n(The search stopped after 30 seconds; results may be incomplete.)");
    }
    Ok(out)
}

/// The file as text, or `None` when it is binary, too large or unreadable.
fn read_text(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if meta.len() > MAX_GREP_FILE {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.read_to_end(&mut bytes).ok()?;
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}
