//! `glob` and `grep` (spec 3.5, 3.6), in process, respecting `.gitignore`.
//!
//! Both walk the tree on several threads with `ignore`'s parallel walker. `grep`
//! searches a file with ripgrep's searcher (`grep-searcher` and `grep-regex`) when that
//! is sure to give the answer matching the `regex` crate against each line gives, which
//! is what the tool has always done: a file that is not UTF-8 or holds a carriage
//! return, and a pattern `grep-regex` refuses (one naming a line feed), take that
//! line-by-line path instead. Results are sorted by modification time (newest first),
//! then path, so the output does not depend on the order the threads finish in.

use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap},
    fs::{self, File, Metadata},
    io::{self, Read},
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use d1v_core::{CancellationToken, Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use globset::{Glob, GlobBuilder, GlobMatcher};
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, sinks};
use ignore::{DirEntry, ParallelVisitor, ParallelVisitorBuilder, WalkState};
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
/// A file with a NUL byte this close to its start is binary and not searched. This is
/// what `grep-searcher` checks for a slice with `BinaryDetection::quit(0)`; the
/// line-by-line path checks the same.
const BINARY_HEAD: usize = 64 * 1024;
/// Most walker threads. Measured on an Apple M4 (4 performance and 6 efficiency
/// cores; `benches/search.rs`, group `*-threads`): over a 16k-file tree `grep` and
/// `glob` get faster up to about 8 threads and no faster at 10, and the daemon shares
/// the machine with builds.
const MAX_WALK_THREADS: usize = 8;
/// Most lines one `grep` can show: a shown line takes at least 11 bytes
/// (`"  Line 1: \n"`) of [`OUTPUT_BUDGET`]. Lines past this are counted but not kept.
const MAX_SHOWN: usize = OUTPUT_BUDGET / 11 + 1;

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

/// Threads for one walk: the cores there are, at most [`MAX_WALK_THREADS`].
fn walk_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(1, NonZeroUsize::get)
        .min(MAX_WALK_THREADS)
}

fn walk_builder(root: &Path, hidden: bool, threads: usize) -> ignore::WalkBuilder {
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!hidden)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .threads(threads.max(1))
        .filter_entry(|entry| entry.file_name() != ".git");
    builder
}

/// When a walk stops early: the call was cancelled or ran past [`SEARCH_TIMEOUT`].
struct Stop<'a> {
    cancel: &'a CancellationToken,
    started: Instant,
    cancelled: AtomicBool,
    timed_out: AtomicBool,
}

impl<'a> Stop<'a> {
    fn new(cancel: &'a CancellationToken) -> Self {
        Self {
            cancel,
            started: Instant::now(),
            cancelled: AtomicBool::new(false),
            timed_out: AtomicBool::new(false),
        }
    }

    /// Checked before each entry, as the serial walk did.
    fn should_stop(&self) -> bool {
        if self.cancel.is_cancelled() {
            self.cancelled.store(true, Ordering::Relaxed);
            return true;
        }
        if self.started.elapsed() > SEARCH_TIMEOUT {
            self.timed_out.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    fn timed_out(&self) -> bool {
        self.timed_out.load(Ordering::Relaxed)
    }
}

/// Walks `root` on `threads` threads. Each thread folds the regular files it meets into
/// its own state, made by `init`; the states of all threads come back at the end.
fn walk_files<T, I, V>(
    root: &Path,
    hidden: bool,
    threads: usize,
    stop: &Stop<'_>,
    init: I,
    visit: V,
) -> Vec<T>
where
    T: Send,
    I: Fn() -> T + Sync,
    V: Fn(&mut T, &DirEntry) + Sync,
{
    let done = Mutex::new(Vec::new());
    let mut builder = Visitors {
        init: &init,
        visit: &visit,
        stop,
        done: &done,
    };
    walk_builder(root, hidden, threads)
        .build_parallel()
        .visit(&mut builder);
    done.into_inner().unwrap_or_else(PoisonError::into_inner)
}

struct Visitors<'s, T, I, V> {
    init: &'s I,
    visit: &'s V,
    stop: &'s Stop<'s>,
    done: &'s Mutex<Vec<T>>,
}

impl<'s, T, I, V> ParallelVisitorBuilder<'s> for Visitors<'s, T, I, V>
where
    T: Send + 's,
    I: Fn() -> T + Sync,
    V: Fn(&mut T, &DirEntry) + Sync,
{
    fn build(&mut self) -> Box<dyn ParallelVisitor + 's> {
        Box::new(Visitor {
            state: Some((self.init)()),
            visit: self.visit,
            stop: self.stop,
            done: self.done,
        })
    }
}

struct Visitor<'s, T, V> {
    state: Option<T>,
    visit: &'s V,
    stop: &'s Stop<'s>,
    done: &'s Mutex<Vec<T>>,
}

impl<T, V> ParallelVisitor for Visitor<'_, T, V>
where
    T: Send,
    V: Fn(&mut T, &DirEntry) + Sync,
{
    fn visit(&mut self, entry: Result<DirEntry, ignore::Error>) -> WalkState {
        if self.stop.should_stop() {
            return WalkState::Quit;
        }
        if let Ok(entry) = entry
            && entry.file_type().is_some_and(|kind| kind.is_file())
            && let Some(state) = self.state.as_mut()
        {
            (self.visit)(state, &entry);
        }
        WalkState::Continue
    }
}

impl<T, V> Drop for Visitor<'_, T, V> {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            self.done
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(state);
        }
    }
}

/// Modification time, or the epoch when it cannot be read, so such files sort last.
fn modified(meta: Option<&Metadata>) -> SystemTime {
    meta.and_then(|meta| meta.modified().ok())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Sort key of a result: newest first, then by path.
type Key = (Reverse<SystemTime>, PathBuf);

/// The glob tool's matcher: a pattern without a slash matches names at any depth.
fn glob_matcher(pattern: &str) -> Result<GlobMatcher, String> {
    let pattern = pattern.trim().trim_start_matches("./").to_string();
    let pattern = if pattern.contains('/') {
        pattern
    } else {
        format!("**/{pattern}")
    };
    GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map(|glob| glob.compile_matcher())
        .map_err(|error| format!("Invalid glob pattern: {error}"))
}

fn include_matcher(include: Option<&str>) -> Result<Option<GlobMatcher>, String> {
    match include.map(str::trim) {
        None | Some("") => Ok(None),
        Some(glob) => {
            let pattern = if glob.contains('/') {
                glob.to_string()
            } else {
                format!("**/{glob}")
            };
            match Glob::new(&pattern) {
                Ok(glob) => Ok(Some(glob.compile_matcher())),
                Err(error) => Err(format!("Invalid glob in include {glob}: {error}")),
            }
        }
    }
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
        let matcher = match glob_matcher(&args.pattern) {
            Ok(matcher) => matcher,
            Err(error) => return ToolOutput::error(error),
        };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT as u64).max(1) as usize;
        let hidden = args.hidden.unwrap_or(false);
        let cancel = ctx.cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            glob_files(&root, &matcher, hidden, limit, &cancel, walk_threads())
        })
        .await;
        match result {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(text)) => ToolOutput::error(text),
            Err(error) => ToolOutput::error(format!("glob failed: {error}")),
        }
    }
}

/// The `limit` paths that sort first, and how many matched in all.
struct Newest {
    limit: usize,
    /// A max-heap: the top is the path that would be shown last.
    heap: BinaryHeap<Key>,
    total: usize,
}

impl Newest {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::new(),
            total: 0,
        }
    }

    fn push(&mut self, key: Key) {
        self.total += 1;
        self.heap.push(key);
        if self.heap.len() > self.limit {
            self.heap.pop();
        }
    }
}

fn glob_files(
    root: &Path,
    matcher: &GlobMatcher,
    hidden: bool,
    limit: usize,
    cancel: &CancellationToken,
    threads: usize,
) -> Result<String, String> {
    let stop = Stop::new(cancel);
    let parts = walk_files(
        root,
        hidden,
        threads,
        &stop,
        || Newest::new(limit),
        |found, entry| {
            let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
            if matcher.is_match(relative) {
                let modified = modified(entry.metadata().ok().as_ref());
                found.push((Reverse(modified), entry.path().to_path_buf()));
            }
        },
    );
    if stop.cancelled() {
        return Err("glob was cancelled".into());
    }
    let total: usize = parts.iter().map(|part| part.total).sum();
    if total == 0 {
        return Ok("No files found".into());
    }
    let mut found: Vec<Key> = parts.into_iter().flat_map(|part| part.heap).collect();
    found.sort();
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
        let pattern = match grep_pattern(
            &args.pattern,
            args.literal.unwrap_or(false),
            args.case_sensitive.unwrap_or(true),
        ) {
            Ok(pattern) => pattern,
            Err(error) => return ToolOutput::error(error),
        };
        let include = match include_matcher(args.include.as_deref()) {
            Ok(include) => include,
            Err(error) => return ToolOutput::error(error),
        };
        let root =
            match search_root(&self.0, ctx, "grep", args.path.as_deref(), &args.pattern).await {
                Ok(root) => root,
                Err(refusal) => return refusal,
            };
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT as u64).max(1) as usize;
        let cancel = ctx.cancel.clone();
        let result = tokio::task::spawn_blocking(move || {
            grep_files(
                &root,
                &pattern,
                include.as_ref(),
                limit,
                &cancel,
                walk_threads(),
            )
        })
        .await;
        match result {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(text)) => ToolOutput::error(text),
            Err(error) => ToolOutput::error(format!("grep failed: {error}")),
        }
    }
}

/// How `grep` matches lines.
struct GrepPattern {
    /// The `regex` crate's reading of the pattern: it decides which patterns are
    /// accepted, and it is the line-by-line path.
    regex: regex::Regex,
    /// ripgrep's matcher for the same pattern, when it reads it the same way.
    matcher: Option<RegexMatcher>,
}

fn grep_pattern(pattern: &str, literal: bool, case_sensitive: bool) -> Result<GrepPattern, String> {
    let source = if literal {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    let regex = regex::RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .size_limit(64 * 1024 * 1024)
        .build()
        .map_err(|error| format!("Invalid regex pattern: {error}"))?;
    // `grep-regex` refuses patterns that name a line feed; those take the
    // line-by-line path.
    let matcher = RegexMatcherBuilder::new()
        .case_insensitive(!case_sensitive)
        .multi_line(true)
        .line_terminator(Some(b'\n'))
        .size_limit(64 * 1024 * 1024)
        .build(&source)
        .ok();
    Ok(GrepPattern { regex, matcher })
}

/// What one or more threads of `grep` found. Only lines that can still be shown are
/// kept: at most `cap` per file, and no file that sorts after files that already hold
/// `cap` lines between them. `total` counts every matching line.
struct Found {
    cap: usize,
    files: BTreeMap<Key, Vec<(usize, String)>>,
    kept: usize,
    total: usize,
}

impl Found {
    fn new(cap: usize) -> Self {
        Self {
            cap,
            files: BTreeMap::new(),
            kept: 0,
            total: 0,
        }
    }

    fn insert(&mut self, key: Key, lines: Vec<(usize, String)>) {
        if lines.is_empty() {
            return;
        }
        self.kept += lines.len();
        self.files.insert(key, lines);
    }

    /// Drops files from the end while the files before them hold `cap` lines.
    fn prune(&mut self) {
        while let Some(last) = self.files.last_entry() {
            let lines = last.get().len();
            if self.kept - lines < self.cap {
                break;
            }
            self.kept -= lines;
            last.remove();
        }
    }

    fn merge(&mut self, other: Found) {
        self.total += other.total;
        for (key, lines) in other.files {
            self.insert(key, lines);
        }
        self.prune();
    }
}

/// One thread's `grep` state.
struct GrepPart {
    searcher: Searcher,
    buffer: Vec<u8>,
    found: Found,
}

impl GrepPart {
    fn new(cap: usize) -> Self {
        let searcher = SearcherBuilder::new()
            .line_number(true)
            .binary_detection(BinaryDetection::quit(0))
            .bom_sniffing(false)
            .build();
        Self {
            searcher,
            buffer: Vec::new(),
            found: Found::new(cap),
        }
    }

    /// Searches one file; binary, too large and unreadable files are skipped.
    fn search(&mut self, pattern: &GrepPattern, path: &Path, meta: Option<Metadata>) {
        let Some(meta) = meta else { return };
        if meta.len() > MAX_GREP_FILE {
            return;
        }
        self.buffer.clear();
        if read_into(path, &mut self.buffer).is_err() {
            return;
        }
        let bytes = self.buffer.as_slice();
        if memchr::memchr(0, &bytes[..bytes.len().min(BINARY_HEAD)]).is_some() {
            return;
        }
        let cap = self.found.cap;
        let mut lines = Vec::new();
        let mut count = 0usize;
        let fast = pattern.matcher.as_ref().filter(|_| {
            memchr::memchr(b'\r', bytes).is_none() && std::str::from_utf8(bytes).is_ok()
        });
        if let Some(matcher) = fast {
            let sink = sinks::Bytes(|number, line: &[u8]| {
                count += 1;
                if lines.len() < cap {
                    lines.push((number as usize, shown_line(line)));
                }
                Ok(true)
            });
            if self.searcher.search_slice(matcher, bytes, sink).is_err() {
                return;
            }
        } else {
            let text = String::from_utf8_lossy(bytes);
            for (index, line) in text.lines().enumerate() {
                if !pattern.regex.is_match(line) {
                    continue;
                }
                // As `BinaryDetection::quit(0)` does past the head: a matching line with
                // a NUL ends the search of the file.
                if line.contains('\0') {
                    break;
                }
                count += 1;
                if lines.len() < cap {
                    let line = line.strip_suffix('\r').unwrap_or(line);
                    lines.push((index + 1, line.chars().take(MAX_LINE_CHARS).collect()));
                }
            }
        }
        self.found.total += count;
        self.found
            .insert((Reverse(modified(Some(&meta))), path.to_path_buf()), lines);
        self.found.prune();
    }
}

/// Reads the whole file into `buffer`, which keeps its allocation between files.
fn read_into(path: &Path, buffer: &mut Vec<u8>) -> io::Result<()> {
    File::open(path)?.read_to_end(buffer).map(drop)
}

/// A matching line as shown: without its line ending, at most [`MAX_LINE_CHARS`] chars.
fn shown_line(line: &[u8]) -> String {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    String::from_utf8_lossy(line)
        .chars()
        .take(MAX_LINE_CHARS)
        .collect()
}

fn grep_files(
    root: &Path,
    pattern: &GrepPattern,
    include: Option<&GlobMatcher>,
    limit: usize,
    cancel: &CancellationToken,
    threads: usize,
) -> Result<String, String> {
    let stop = Stop::new(cancel);
    let cap = limit.min(MAX_SHOWN);
    let parts = if root.is_file() {
        if stop.should_stop() {
            return Err("grep was cancelled".into());
        }
        let mut part = GrepPart::new(cap);
        part.search(pattern, root, fs::metadata(root).ok());
        vec![part]
    } else {
        walk_files(
            root,
            false,
            threads,
            &stop,
            || GrepPart::new(cap),
            |part, entry| {
                if let Some(include) = include {
                    let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
                    if !include.is_match(relative) {
                        return;
                    }
                }
                part.search(pattern, entry.path(), entry.metadata().ok());
            },
        )
    };
    if stop.cancelled() {
        return Err("grep was cancelled".into());
    }
    let timed_out = stop.timed_out();
    let mut found = Found::new(cap);
    for part in parts {
        found.merge(part.found);
    }
    let total = found.total;
    if total == 0 {
        return Ok(if timed_out {
            "No matches found (the search stopped after 30 seconds)".into()
        } else {
            "No matches found".into()
        });
    }
    let mut body = String::new();
    let mut shown = 0usize;
    'files: for ((_, path), lines) in &found.files {
        let mut block = format!("{}:\n", fsx::display(path));
        let mut any = false;
        for (number, line) in lines {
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

/// Entry points for the benchmarks: the tools without argument parsing and permissions.
#[doc(hidden)]
pub mod bench {
    use std::path::Path;

    use d1v_core::CancellationToken;

    /// `glob` over `root`; the text the tool returns.
    pub fn glob(root: &Path, pattern: &str, hidden: bool, limit: usize) -> Result<String, String> {
        glob_with_threads(root, pattern, hidden, limit, super::walk_threads())
    }

    /// [`glob`] on a given number of walker threads.
    pub fn glob_with_threads(
        root: &Path,
        pattern: &str,
        hidden: bool,
        limit: usize,
        threads: usize,
    ) -> Result<String, String> {
        let matcher = super::glob_matcher(pattern)?;
        super::glob_files(
            root,
            &matcher,
            hidden,
            limit,
            &CancellationToken::new(),
            threads,
        )
    }

    /// `grep` over `root`; the text the tool returns.
    pub fn grep(
        root: &Path,
        pattern: &str,
        include: Option<&str>,
        literal: bool,
        case_sensitive: bool,
        limit: usize,
    ) -> Result<String, String> {
        grep_with_threads(
            root,
            pattern,
            include,
            literal,
            case_sensitive,
            limit,
            super::walk_threads(),
        )
    }

    /// [`grep`] on a given number of walker threads.
    pub fn grep_with_threads(
        root: &Path,
        pattern: &str,
        include: Option<&str>,
        literal: bool,
        case_sensitive: bool,
        limit: usize,
        threads: usize,
    ) -> Result<String, String> {
        let pattern = super::grep_pattern(pattern, literal, case_sensitive)?;
        let include = super::include_matcher(include)?;
        super::grep_files(
            root,
            &pattern,
            include.as_ref(),
            limit,
            &CancellationToken::new(),
            threads,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::Read,
        path::{Path, PathBuf},
        time::{Duration, Instant, SystemTime},
    };

    use d1v_core::CancellationToken;
    use globset::GlobMatcher;

    use super::*;

    // ------------------------------------------------ the serial version, as it was

    fn serial_walker(root: &Path, hidden: bool) -> ignore::Walk {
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

    fn serial_mtime(path: &Path) -> SystemTime {
        fs::metadata(path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH)
    }

    fn serial_glob(
        root: &Path,
        matcher: &GlobMatcher,
        hidden: bool,
        limit: usize,
    ) -> Result<String, String> {
        let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in serial_walker(root, hidden) {
            let Ok(entry) = entry else { continue };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let relative = entry.path().strip_prefix(root).unwrap_or(entry.path());
            if matcher.is_match(relative) {
                found.push((serial_mtime(entry.path()), entry.path().to_path_buf()));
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

    fn serial_read_text(path: &Path) -> Option<String> {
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

    fn serial_grep(
        root: &Path,
        regex: &regex::Regex,
        include: Option<&GlobMatcher>,
        limit: usize,
    ) -> Result<String, String> {
        struct FileMatches {
            path: PathBuf,
            modified: SystemTime,
            lines: Vec<(usize, String)>,
        }
        let mut files: Vec<FileMatches> = Vec::new();
        let mut total = 0usize;
        let single_file = root.is_file();
        let entries: Box<dyn Iterator<Item = PathBuf>> = if single_file {
            Box::new(std::iter::once(root.to_path_buf()))
        } else {
            Box::new(
                serial_walker(root, false)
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
            if let Some(include) = include
                && !single_file
            {
                let relative = path.strip_prefix(root).unwrap_or(&path);
                if !include.is_match(relative) {
                    continue;
                }
            }
            let Some(text) = serial_read_text(&path) else {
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
                    modified: serial_mtime(&path),
                    path,
                    lines,
                });
            }
        }
        if total == 0 {
            return Ok("No matches found".into());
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
        Ok(out)
    }

    // ------------------------------------------------ a generated tree

    /// A small deterministic generator, so the tree is the same on every run.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    const WORDS: &[&str] = &[
        "import",
        "foo",
        "bar",
        "needle(",
        "Needle",
        "fn",
        "test_case",
        "école",
        "ÉCOLE",
        "x",
        "",
        " ",
        "\t",
        "a",
        "b",
        "日本語",
        "foo$",
        "IMPORT",
    ];

    fn write_file(root: &Path, relative: &str, bytes: &[u8], mtime: SystemTime) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
    }

    fn generated_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut rng = Lcg(42);
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        // Few distinct times, so many files tie and sort by path.
        let mtime = |rng: &mut Lcg| base + Duration::from_secs(rng.below(7) * 60);
        fs::write(root.join(".gitignore"), "ignored/\n*.log\n").unwrap();
        for n in 0..240 {
            let dir = [
                "",
                "src/",
                "src/deep/er/",
                "sub/",
                "sub/x/",
                ".hidden/",
                "ignored/",
            ][rng.below(7) as usize];
            let ext = ["rs", "txt", "ts", "log", "md"][rng.below(5) as usize];
            // Most files take the searcher's path; one in six has CRLF line endings.
            let crlf = rng.below(6) == 0;
            let mut text = String::new();
            for _ in 0..rng.below(40) {
                for _ in 0..rng.below(8) {
                    text.push_str(WORDS[rng.below(WORDS.len() as u64) as usize]);
                    if rng.below(3) == 0 {
                        text.push(' ');
                    }
                }
                text.push_str(if crlf && rng.below(2) == 0 {
                    "\r\n"
                } else {
                    "\n"
                });
            }
            if rng.below(4) == 0 {
                text.pop(); // no line ending at the end
            }
            write_file(
                root,
                &format!("{dir}f{n}.{ext}"),
                text.as_bytes(),
                mtime(&mut rng),
            );
        }
        let t = mtime(&mut rng);
        write_file(root, "special/empty.txt", b"", t);
        write_file(root, "special/blank.txt", b"\n\n", t);
        write_file(root, "special/cr.txt", b"foo\rimport\r\r\nfoo\r", t);
        write_file(root, "special/crlf.txt", b"import x\r\nfoo\r\n\r\nfoo", t);
        write_file(
            root,
            "special/latin1.txt",
            b"caf\xe9 import\nfoo \xff\xfe bar\nplain foo\n",
            t,
        );
        write_file(
            root,
            "special/bom.txt",
            "\u{feff}foo import\nfoo\n".as_bytes(),
            t,
        );
        let mut binary = b"import foo\n".to_vec();
        binary.extend_from_slice(&[0, 1, 2, 3]);
        binary.extend_from_slice(b"\nimport\n");
        write_file(root, "special/binary.bin", &binary, t);
        let long = format!("import {}\n{}foo\n", "é".repeat(3000), "y".repeat(2500));
        write_file(root, "special/long.txt", long.as_bytes(), t);
        let many: String = (0..3000).map(|n| format!("import line {n}\n")).collect();
        write_file(root, "special/many.ts", many.as_bytes(), base);
        dir
    }

    const PATTERNS: &[(&str, bool, bool)] = &[
        ("import", false, true),
        ("import", false, false),
        ("needle(", true, true),
        ("needle(", true, false),
        (r"fn\s+\w+", false, true),
        ("^$", false, true),
        ("^", false, true),
        ("$", false, true),
        ("x*", false, true),
        ("foo$", false, true),
        ("^foo", false, true),
        (r"\Afoo", false, true),
        (r"foo\z", false, true),
        ("(?-m)^foo$", false, true),
        (r"\A\w", false, true),
        (r"\w\z", false, true),
        (r"(?-m)^\w+$", false, true),
        (r"\A", false, true),
        (r"(?s).\z", false, true),
        (r"foo\nbar", false, true),
        ("foo$", true, true),
        (".", false, true),
        (r"[^a]$", false, true),
        (r"\s$", false, true),
        ("école", false, false),
        ("\u{fffd}", false, true),
        ("caf.", false, true),
        ("日本", false, true),
        (r"\bimport\b", false, true),
        ("zzz_absent", false, true),
    ];

    #[test]
    fn parallel_grep_matches_the_serial_version() {
        let dir = generated_tree();
        let root = d1v_core::paths::simplify_verbatim(fs::canonicalize(dir.path()).unwrap());
        let cancel = CancellationToken::new();
        let mut checked = 0;
        for &(source, literal, case_sensitive) in PATTERNS {
            let pattern = grep_pattern(source, literal, case_sensitive).unwrap();
            for include in [None, Some("*.rs"), Some("sub/**/*.txt"), Some("*.{ts,txt}")] {
                let include = include_matcher(include).unwrap();
                for limit in [1, 100, 100_000] {
                    let expected =
                        serial_grep(&root, &pattern.regex, include.as_ref(), limit).unwrap();
                    for threads in [1, 8] {
                        let got =
                            grep_files(&root, &pattern, include.as_ref(), limit, &cancel, threads)
                                .unwrap();
                        assert_eq!(
                            got, expected,
                            "pattern {source:?} literal {literal} case {case_sensitive} limit {limit} threads {threads}"
                        );
                        checked += 1;
                    }
                }
            }
            // A single file as the root.
            for file in ["special/crlf.txt", "special/latin1.txt", "special/many.ts"] {
                let path = root.join(file);
                let expected = serial_grep(&path, &pattern.regex, None, 100).unwrap();
                let got = grep_files(&path, &pattern, None, 100, &cancel, 4).unwrap();
                assert_eq!(got, expected, "pattern {source:?} file {file}");
            }
        }
        assert!(checked > 500);
    }

    #[test]
    fn parallel_glob_matches_the_serial_version() {
        let dir = generated_tree();
        let root = d1v_core::paths::simplify_verbatim(fs::canonicalize(dir.path()).unwrap());
        let cancel = CancellationToken::new();
        for pattern in ["*.rs", "**/*", "sub/**", "src/**/*.ts", "*.nothing", "f1*"] {
            let matcher = glob_matcher(pattern).unwrap();
            for hidden in [false, true] {
                for limit in [1, 7, 100, 100_000] {
                    let expected = serial_glob(&root, &matcher, hidden, limit).unwrap();
                    for threads in [1, 3, 8] {
                        let got =
                            glob_files(&root, &matcher, hidden, limit, &cancel, threads).unwrap();
                        assert_eq!(
                            got, expected,
                            "pattern {pattern} hidden {hidden} limit {limit} threads {threads}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_utf8_lines_are_matched_and_shown_as_before() {
        let dir = generated_tree();
        let path = d1v_core::paths::simplify_verbatim(
            fs::canonicalize(dir.path().join("special/latin1.txt")).unwrap(),
        );
        let cancel = CancellationToken::new();
        let pattern = grep_pattern("\u{fffd}", false, true).unwrap();
        let out = grep_files(&path, &pattern, None, 100, &cancel, 1).unwrap();
        assert_eq!(
            out,
            format!(
                "Found 2 matches\n{}:\n  Line 1: caf\u{fffd} import\n  Line 2: foo \u{fffd}\u{fffd} bar",
                fsx::display(&path)
            )
        );
    }

    fn grep_text(root: &Path, source: &str) -> String {
        let pattern = grep_pattern(source, false, true).unwrap();
        grep_files(root, &pattern, None, 100, &CancellationToken::new(), 4).unwrap()
    }

    #[test]
    fn binary_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let root = d1v_core::paths::simplify_verbatim(fs::canonicalize(dir.path()).unwrap());
        // A NUL near the start: the whole file is binary.
        fs::write(root.join("head.bin"), b"needle\n\0needle\n").unwrap();
        let mut late = b"needle\n".to_vec();
        late.resize(40 * 1024, b'.');
        late.extend_from_slice(b"\n\0\nneedle\n");
        fs::write(root.join("within_64k.bin"), &late).unwrap();
        // invalid UTF-8 takes the line-by-line path, which checks the same.
        let mut late_latin1 = late.clone();
        late_latin1.extend_from_slice(b"\xff\n");
        fs::write(root.join("within_64k_latin1.bin"), &late_latin1).unwrap();
        assert_eq!(grep_text(&root, "needle"), "No matches found");

        // A NUL further in: lines before it are searched, a matching line with the NUL
        // ends the search of the file.
        for (name, tail) in [("late.txt", &b""[..]), ("late_latin1.txt", &b"\xff\n"[..])] {
            let dir = tempfile::tempdir().unwrap();
            let root = d1v_core::paths::simplify_verbatim(fs::canonicalize(dir.path()).unwrap());
            let mut text = b"needle 1\n".to_vec();
            text.resize(100 * 1024, b'.');
            text.extend_from_slice(b"\nneedle 3\nneedle \0 4\nneedle 5\n");
            text.extend_from_slice(tail);
            fs::write(root.join(name), &text).unwrap();
            assert_eq!(
                grep_text(&root, "needle"),
                format!(
                    "Found 2 matches\n{}:\n  Line 1: needle 1\n  Line 3: needle 3",
                    fsx::display(&root.join(name))
                ),
                "{name}"
            );
        }
    }

    #[test]
    fn cancellation_stops_the_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = d1v_core::paths::simplify_verbatim(fs::canonicalize(dir.path()).unwrap());
        for d in 0..50 {
            for f in 0..100 {
                let path = root.join(format!("d{d}/f{f}.txt"));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, "needle\n".repeat(50)).unwrap();
            }
        }
        let pattern = grep_pattern("needle", false, true).unwrap();
        let matcher = glob_matcher("*.txt").unwrap();

        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let started = Instant::now();
        assert_eq!(
            grep_files(&root, &pattern, None, 100, &cancelled, 8),
            Err("grep was cancelled".into())
        );
        assert_eq!(
            glob_files(&root, &matcher, false, 100, &cancelled, 8),
            Err("glob was cancelled".into())
        );
        assert!(started.elapsed() < Duration::from_millis(500));

        // Cancelled while the walk runs: the search over 5000 files stops early.
        let started = Instant::now();
        let full = grep_files(&root, &pattern, None, 100, &CancellationToken::new(), 2).unwrap();
        let full_time = started.elapsed();
        assert!(full.starts_with("Found 250000 matches"), "{full}");
        let cancel = CancellationToken::new();
        let canceller = {
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1));
                cancel.cancel();
            })
        };
        let started = Instant::now();
        let out = grep_files(&root, &pattern, None, 100, &cancel, 2);
        let cancelled_time = started.elapsed();
        canceller.join().unwrap();
        assert_eq!(out, Err("grep was cancelled".into()));
        assert!(
            cancelled_time < full_time,
            "cancelled {cancelled_time:?}, full {full_time:?}"
        );
    }

    #[test]
    fn found_keeps_only_lines_that_can_be_shown() {
        let base = SystemTime::UNIX_EPOCH;
        let lines = |n: usize| (1..=n).map(|i| (i, format!("line {i}"))).collect();
        let mut found = Found::new(5);
        for n in 0..1000u64 {
            let key = (
                Reverse(base + Duration::from_secs(n % 10)),
                PathBuf::from(format!("/f{n}")),
            );
            found.total += 3;
            found.insert(key, lines(3));
            found.prune();
            assert!(found.files.len() <= 3, "{}", found.files.len());
        }
        assert_eq!(found.total, 3000);
        // The newest files, ties by path: /f109, /f119 and /f129 hold mtime 9.
        let kept: Vec<_> = found.files.keys().map(|(_, path)| path.clone()).collect();
        assert_eq!(kept, ["/f109", "/f119"].map(PathBuf::from));
    }

    #[test]
    fn walk_threads_is_bounded() {
        let threads = walk_threads();
        assert!((1..=MAX_WALK_THREADS).contains(&threads));
    }
}
