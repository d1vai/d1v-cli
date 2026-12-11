//! Reading a task's output log and exit file.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

use d1v_proto::TasksTailResult;

/// What `tail` reads when the caller asks for 0 bytes.
pub const DEFAULT_TAIL_BYTES: u32 = 64 * 1024;
/// The most `tail` reads at once.
pub const MAX_TAIL_BYTES: u32 = 1024 * 1024;

/// The status the wrapper wrote to `<dir>/exit`, if it got that far.
pub fn read_exit(dir: &Path) -> Option<i32> {
    std::fs::read_to_string(dir.join("exit"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Reads up to `max_bytes` from `offset`, or the last `max_bytes` when `offset` is
/// `None`. Text starts and ends on UTF-8 boundaries where it can; anything else is
/// decoded lossily. A missing file reads as empty.
pub fn tail(path: &Path, offset: Option<u64>, max_bytes: u32) -> std::io::Result<TasksTailResult> {
    let max = match max_bytes {
        0 => DEFAULT_TAIL_BYTES,
        n => n.min(MAX_TAIL_BYTES),
    } as u64;
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(TasksTailResult {
                text: String::new(),
                next_offset: offset.unwrap_or(0),
            });
        }
        Err(error) => return Err(error),
    };
    let len = file.metadata()?.len();
    let start = match offset {
        Some(offset) => offset.min(len),
        None => len.saturating_sub(max),
    };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(max.min(len - start) as usize);
    file.take(max).read_to_end(&mut buf)?;

    let mut skip = 0;
    if offset.is_none() && start > 0 {
        // Starting mid-file: drop continuation bytes of a character cut in half.
        skip = buf
            .iter()
            .take(3)
            .take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000)
            .count();
    }
    let body = &buf[skip..];
    let (text, used) = match std::str::from_utf8(body) {
        Ok(text) => (text.to_string(), body.len()),
        // Only an unfinished character at the very end: leave it for the next read.
        Err(error) if error.error_len().is_none() => {
            let valid = error.valid_up_to();
            (String::from_utf8_lossy(&body[..valid]).into_owned(), valid)
        }
        Err(_) => (String::from_utf8_lossy(body).into_owned(), body.len()),
    };
    Ok(TasksTailResult {
        text,
        next_offset: start + (skip + used) as u64,
    })
}

/// The last `lines` lines of the output, at most `bytes` long, for a finished note.
pub fn note_tail(path: &Path, lines: usize, bytes: usize) -> String {
    let Ok(read) = tail(path, None, (bytes * 4) as u32) else {
        return String::new();
    };
    let text = read.text.trim_end();
    // Text after the `lines`-th newline from the end holds the last `lines` lines.
    let start = text
        .rmatch_indices('\n')
        .nth(lines.saturating_sub(1))
        .map_or(0, |(index, _)| index + 1);
    let mut kept = &text[start..];
    if kept.len() > bytes {
        let mut cut = kept.len() - bytes;
        while !kept.is_char_boundary(cut) {
            cut += 1;
        }
        kept = &kept[cut..];
    }
    kept.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, bytes: &[u8]) -> std::path::PathBuf {
        let path = dir.join("output.log");
        std::fs::write(&path, bytes).unwrap();
        path
    }

    #[test]
    fn tail_reads_from_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), b"hello\nworld\n");
        let all = tail(&path, Some(0), 0).unwrap();
        assert_eq!(all.text, "hello\nworld\n");
        assert_eq!(all.next_offset, 12);
        let part = tail(&path, Some(6), 3).unwrap();
        assert_eq!(part.text, "wor");
        assert_eq!(part.next_offset, 9);
        let end = tail(&path, Some(100), 10).unwrap();
        assert_eq!(end.text, "");
        assert_eq!(end.next_offset, 12);
        let last = tail(&path, None, 6).unwrap();
        assert_eq!(last.text, "world\n");
        assert_eq!(last.next_offset, 12);
    }

    #[test]
    fn tail_respects_utf8_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        // "é" is two bytes, "€" three.
        let path = write(dir.path(), "aé€b".as_bytes());
        // The last 4 bytes start inside "é": the stray byte is skipped.
        let last = tail(&path, None, 4).unwrap();
        assert_eq!(last.text, "€b");
        assert_eq!(last.next_offset, 7);
        // Reading 3 bytes from 0 ends inside "é": it is left for the next read.
        let first = tail(&path, Some(0), 3).unwrap();
        assert_eq!(first.text, "aé");
        assert_eq!(first.next_offset, 3);
        let cut = tail(&path, Some(0), 2).unwrap();
        assert_eq!(cut.text, "a");
        assert_eq!(cut.next_offset, 1);
        // Invalid bytes in the middle are decoded lossily.
        let bad = write(dir.path(), b"a\xffb");
        assert_eq!(tail(&bad, Some(0), 0).unwrap().text, "a\u{fffd}b");
    }

    #[test]
    fn tail_of_missing_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let read = tail(&dir.path().join("nope"), None, 0).unwrap();
        assert_eq!(read.text, "");
        assert_eq!(read.next_offset, 0);
    }

    #[test]
    fn note_tail_keeps_last_lines_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let text: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let path = write(dir.path(), text.as_bytes());
        let kept = note_tail(&path, 20, 2000);
        assert!(kept.starts_with("line 11\n"), "{kept}");
        assert!(kept.ends_with("line 30"));
        let short = note_tail(&path, 20, 10);
        assert_eq!(short, "29\nline 30");
        let few = write(dir.path(), b"one\ntwo\n");
        assert_eq!(note_tail(&few, 20, 2000), "one\ntwo");
    }

    #[test]
    fn reads_exit_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_exit(dir.path()), None);
        std::fs::write(dir.path().join("exit"), "3\n").unwrap();
        assert_eq!(read_exit(dir.path()), Some(3));
    }
}
