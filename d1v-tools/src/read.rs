//! `read` (spec 3.1): OpenCode's tool for files and directories, with DSH's per-line cap.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    sync::Arc,
};

use async_trait::async_trait;
use d1v_core::{ImagePart, Tool, ToolContext, ToolOutput};
use d1v_proto::ToolDescriptor;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Shared, args, fsx,
    gate::{self, Subject},
};

pub const MAX_READ_LINES: usize = 2_000;
pub const MAX_READ_BYTES: usize = 50 * 1024;
pub const MAX_LINE_CHARS: usize = 2_000;
/// OC `MAX_MEDIA_INGEST_BYTES`: larger images and PDFs are described, not attached.
pub const MAX_MEDIA_BYTES: u64 = 20 * 1024 * 1024;

/// The media OC attaches (png, jpeg, gif, webp, pdf), by extension.
fn media_type(extension: &str) -> Option<&'static str> {
    Some(match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "pdf" => "application/pdf",
        _ => return None,
    })
}

const DESCRIPTION: &str = "Read the contents of a file or directory. Each text line is prefixed by its 1-based line number as <line>: <content>. The prefix is for reference and is not part of the file content. Directory entries are returned one per line. Use offset and limit to read large files or directories in sections. Prefer one larger read over many small slices, and use grep to find specific content in large files. PNG, JPEG, GIF and WebP images and PDFs are returned as attachments you can look at, when the model accepts them.";

const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tif", "tiff", "heic", "heif",
];

pub struct ReadTool(pub Arc<Shared>);

#[derive(Deserialize)]
struct ReadArgs {
    #[serde(alias = "file_path", alias = "filePath")]
    path: String,
    #[serde(default, deserialize_with = "args::opt_u64")]
    offset: Option<u64>,
    #[serde(default, deserialize_with = "args::opt_u64")]
    limit: Option<u64>,
}

#[async_trait]
impl Tool for ReadTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "read".into(),
            description: DESCRIPTION.into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File or directory to read"},
                    "offset": {"type": "integer", "minimum": 1, "description": "The line or directory entry to start reading from (1-based)"},
                    "limit": {"type": "integer", "minimum": 1, "description": "The maximum number of lines or directory entries to read (defaults to and capped at 2000)"}
                },
                "required": ["path"],
                "additionalProperties": false
            }),
            read_only: true,
        }
    }

    async fn call(&self, ctx: &ToolContext, arguments: Value) -> ToolOutput {
        let args: ReadArgs = match args::parse("read", &arguments) {
            Ok(args) => args,
            Err(error) => return error,
        };
        if args.limit == Some(0) {
            return ToolOutput::error("Limit must be a positive integer");
        }
        let path = gate::resolve_arg(&self.0, ctx, &args.path);
        let shown = fsx::display(&path);
        let ask = gate::Ask {
            summary: format!("Read {shown}"),
            diff: None,
            preset: gate::effective_preset(ctx),
            tool: "read",
        };
        if let Err(refusal) =
            gate::authorize(ctx, &self.0, &[Subject::Read(path.clone())], ask).await
        {
            return refusal;
        }
        if ctx.cancel.is_cancelled() {
            return gate::cancelled("read");
        }
        let offset = args.offset.unwrap_or(1).max(1) as usize;
        let limit = (args.limit.unwrap_or(MAX_READ_LINES as u64) as usize).min(MAX_READ_LINES);
        let meta = match fs::metadata(&path) {
            Ok(meta) => meta,
            Err(_) => return ToolOutput::error(not_found(&path)),
        };
        if meta.is_dir() {
            return read_dir(&path, offset, limit);
        }
        let extension = path
            .extension()
            .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let token = fsx::version_of(&meta);
        if IMAGE_EXTENSIONS.contains(&extension.as_str()) || extension == "pdf" {
            // Seen, even if not shown: it may be deleted or replaced afterwards.
            self.0.versions.observe(&ctx.session_id, &path, token);
            let kind = if extension == "pdf" { "PDF" } else { "Image" };
            let Some(mime) = media_type(&extension) else {
                return ToolOutput::ok(format!(
                    "{kind} file {shown} ({} bytes). This image format cannot be shown; only PNG, JPEG, GIF and WebP images can.",
                    meta.len()
                ));
            };
            if meta.len() > MAX_MEDIA_BYTES {
                return ToolOutput::ok(format!(
                    "{kind} file {shown} ({} bytes) is larger than {} MiB, so it is not attached.",
                    meta.len(),
                    MAX_MEDIA_BYTES / (1024 * 1024)
                ));
            }
            return match fs::read(&path) {
                // OC: a short text plus the file itself; the loop attaches it for models
                // that accept pictures and says so for those that do not.
                Ok(bytes) => ToolOutput::ok(format!("{kind} read successfully: {shown}"))
                    .with_image(ImagePart {
                        media_type: mime.to_string(),
                        data: fsx::base64(&bytes),
                    })
                    .with_detail(json!({ "media_type": mime, "bytes": bytes.len() })),
                Err(error) => ToolOutput::error(format!("Cannot read {shown}: {error}")),
            };
        }
        match read_lines(&path, offset, limit) {
            Ok(page) => {
                self.0.versions.observe(&ctx.session_id, &path, token);
                // Paged to 2000 lines / 50 KiB already: the generic cap leaves it alone.
                let truncated = page.next.is_some();
                ToolOutput::ok(render(&shown, offset, limit, &path, page))
                    .with_detail(json!({ "truncated": truncated }))
            }
            Err(ReadError::Binary) => {
                self.0.versions.observe(&ctx.session_id, &path, token);
                ToolOutput::error(format!("Cannot read binary file: {shown}"))
            }
            Err(ReadError::Io(error)) => ToolOutput::error(format!("Cannot read {shown}: {error}")),
        }
    }
}

enum ReadError {
    Binary,
    Io(std::io::Error),
}

struct Page {
    /// (line number, rendered line)
    lines: Vec<(usize, String)>,
    /// The line to continue from, when the page stopped early.
    next: Option<usize>,
    /// Total lines, when the whole file was read.
    total: Option<usize>,
}

fn read_lines(path: &Path, offset: usize, limit: usize) -> Result<Page, ReadError> {
    let file = fs::File::open(path).map_err(ReadError::Io)?;
    let mut reader = BufReader::with_capacity(SCAN_BUFFER, file);
    let mut buffer = Vec::new();
    // Lines before the page are only counted, not copied.
    let (skipped, partial) = pass_lines(&mut reader, offset - 1)?;
    let mut number = skipped + usize::from(partial);
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut next = None;
    loop {
        buffer.clear();
        let read = reader
            .read_until(b'\n', &mut buffer)
            .map_err(ReadError::Io)?;
        if read == 0 {
            break;
        }
        if buffer.contains(&0) {
            return Err(ReadError::Binary);
        }
        number += 1;
        if lines.len() >= limit {
            next = Some(number);
            break;
        }
        let mut text = String::from_utf8_lossy(&buffer).into_owned();
        if text.ends_with('\n') {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        if number == 1 && text.starts_with('\u{FEFF}') {
            text.remove(0);
        }
        if text.chars().count() > MAX_LINE_CHARS {
            let head: String = text.chars().take(MAX_LINE_CHARS).collect();
            text = format!("{head}... (line truncated to {MAX_LINE_CHARS} chars)");
        }
        let rendered = format!("{number}: {text}");
        if bytes + rendered.len() + 1 > MAX_READ_BYTES && !lines.is_empty() {
            next = Some(number);
            break;
        }
        bytes += rendered.len() + 1;
        lines.push((number, rendered));
    }
    if next.is_some() {
        // The rest of the file is only counted, for the total.
        let (rest, partial) = pass_lines(&mut reader, usize::MAX)?;
        number += rest + usize::from(partial);
    }
    Ok(Page {
        lines,
        next,
        total: Some(number),
    })
}

/// Read buffer for `read`: large enough that counting the lines of a big file takes few
/// system calls.
const SCAN_BUFFER: usize = 64 * 1024;

/// Moves `reader` past up to `count` whole lines without copying them. Returns how many
/// line feeds it passed and whether it then met the end of the file in the middle of a
/// line (a last line with no line feed). A NUL byte makes the file binary, as it does for
/// the lines that are shown.
fn pass_lines(reader: &mut impl BufRead, count: usize) -> Result<(usize, bool), ReadError> {
    let mut passed = 0;
    let mut mid_line = false;
    while passed < count {
        let chunk = reader.fill_buf().map_err(ReadError::Io)?;
        if chunk.is_empty() {
            return Ok((passed, mid_line));
        }
        let mut used = chunk.len();
        for (found, at) in memchr::memchr_iter(b'\n', chunk).enumerate() {
            if passed + found + 1 == count {
                used = at + 1;
                break;
            }
        }
        let taken = &chunk[..used];
        if memchr::memchr(0, taken).is_some() {
            return Err(ReadError::Binary);
        }
        passed += memchr::memchr_iter(b'\n', taken).count();
        mid_line = taken.last() != Some(&b'\n');
        reader.consume(used);
    }
    Ok((passed, false))
}

fn render(shown: &str, offset: usize, limit: usize, path: &Path, page: Page) -> String {
    let total = page.total.unwrap_or(0);
    if total == 0 {
        return format!("Read file {shown}, 0 lines");
    }
    if page.lines.is_empty() && offset > total {
        // Past the end: show the tail, and say so.
        let start = total.saturating_sub(limit.min(MAX_READ_LINES)) + 1;
        let tail = read_lines(path, start, limit).ok();
        let lines = tail.map(|page| page.lines).unwrap_or_default();
        let end = lines.last().map(|(n, _)| *n).unwrap_or(total);
        let mut out = format!(
            "Read file {shown}, lines {start}-{end} (offset {offset} is past the end; the file has {total} lines)"
        );
        for (_, line) in lines {
            out.push('\n');
            out.push_str(&line);
        }
        return out;
    }
    let start = page.lines.first().map(|(n, _)| *n).unwrap_or(offset);
    let end = page.lines.last().map(|(n, _)| *n).unwrap_or(offset);
    let mut out = format!("Read file {shown}, lines {start}-{end}");
    for (_, line) in &page.lines {
        out.push('\n');
        out.push_str(line);
    }
    if let Some(next) = page.next {
        out.push_str(&format!(
            "\n\n[Output truncated. Continue reading with offset: {next}]"
        ));
    }
    out
}

fn read_dir(path: &Path, offset: usize, limit: usize) -> ToolOutput {
    let shown = fsx::display(path);
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => return ToolOutput::error(format!("Cannot read directory {shown}: {error}")),
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            if is_dir { format!("{name}/") } else { name }
        })
        .collect();
    names.sort();
    if names.is_empty() {
        return ToolOutput::ok(format!("Read directory {shown}, 0 entries"));
    }
    let total = names.len();
    let start = offset.min(total);
    let end = (start + limit - 1).min(total);
    let mut out = format!("Read directory {shown}, entries {start}-{end}");
    for name in &names[start - 1..end] {
        out.push('\n');
        out.push_str(name);
    }
    if end < total {
        out.push_str(&format!(
            "\n\n[Output truncated. Continue reading with offset: {}]",
            end + 1
        ));
    }
    ToolOutput::ok(out).with_detail(json!({ "truncated": end < total }))
}

/// `File not found`, with OpenCode's did-you-mean suggestions.
fn not_found(path: &Path) -> String {
    let shown = fsx::display(path);
    let mut text = format!("File not found: {shown}");
    let Some(parent) = path.parent() else {
        return text;
    };
    if !parent.is_dir() {
        let mut nearest = parent;
        while let Some(up) = nearest.parent() {
            nearest = up;
            if nearest.is_dir() {
                break;
            }
        }
        text.push_str(&format!(
            "\nThe folder {} does not exist. The nearest folder that does is {}.",
            fsx::display(parent),
            fsx::display(nearest)
        ));
        return text;
    }
    let wanted = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let wanted_lower = wanted.to_lowercase();
    let wanted_stem = wanted_lower
        .rsplit_once('.')
        .map(|(stem, _)| stem.to_string())
        .unwrap_or(wanted_lower.clone());
    let mut scored: Vec<(u8, String)> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_lowercase();
            let stem = lower
                .rsplit_once('.')
                .map(|(stem, _)| stem.to_string())
                .unwrap_or(lower.clone());
            let score = if lower == wanted_lower {
                0
            } else if stem == wanted_stem {
                1
            } else if lower.contains(&wanted_lower) || wanted_lower.contains(&lower) {
                2
            } else if edit_distance(&lower, &wanted_lower) <= 2 {
                3
            } else {
                return None;
            };
            Some((score, name))
        })
        .collect();
    scored.sort();
    if !scored.is_empty() {
        text.push_str("\nDid you mean one of these?");
        for (_, name) in scored.into_iter().take(3) {
            text.push_str(&format!("\n{}", fsx::display(&parent.join(name))));
        }
    }
    text
}

fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    if left.len().abs_diff(right.len()) > 2 {
        return usize::MAX;
    }
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    for (i, a) in left.iter().enumerate() {
        let mut current = vec![i + 1; right.len() + 1];
        for (j, b) in right.iter().enumerate() {
            current[j + 1] = (previous[j] + usize::from(a != b))
                .min(previous[j + 1] + 1)
                .min(current[j] + 1);
        }
        previous = current;
    }
    previous[right.len()]
}
