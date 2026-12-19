//! Reading the lines of a large file from its end, without loading it.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

/// Bytes read per step.
const CHUNK: usize = 256 * 1024;

/// Lines longer than this are skipped (yielded empty): in these logs they are tool
/// output, never a message worth importing.
pub const MAX_LINE: usize = 8 * 1024 * 1024;

/// The lines of a file, last first, without their `\n`.
pub struct Backward {
    file: File,
    /// Bytes before this offset are still to be read.
    pos: u64,
    /// The start of the earliest line read so far, in reverse order of reading (the
    /// last element is the earliest bytes); its beginning is still before `pos`.
    carry: Vec<Vec<u8>>,
    carry_len: usize,
    /// Complete lines waiting to be returned; `pop` gives the next.
    ready: Vec<Vec<u8>>,
}

impl Backward {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let mut file = File::open(path)?;
        let pos = file.seek(SeekFrom::End(0))?;
        Ok(Self {
            file,
            pos,
            carry: Vec::new(),
            carry_len: 0,
            ready: Vec::new(),
        })
    }

    fn take_carry(&mut self, head: &[u8]) -> Vec<u8> {
        let oversize = self.carry_len + head.len() > MAX_LINE;
        let mut line = Vec::new();
        if !oversize {
            line.reserve(self.carry_len + head.len());
            line.extend_from_slice(head);
            for part in self.carry.iter().rev() {
                line.extend_from_slice(part);
            }
        }
        self.carry.clear();
        self.carry_len = 0;
        line
    }

    fn push_carry(&mut self, part: Vec<u8>) {
        self.carry_len += part.len();
        if self.carry_len <= MAX_LINE {
            self.carry.push(part);
        } else {
            // Too long to keep: only its length is tracked from here on.
            self.carry.clear();
        }
    }
}

impl Iterator for Backward {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Some(line) = self.ready.pop() {
                return Some(line);
            }
            if self.pos == 0 {
                if self.carry_len == 0 {
                    return None;
                }
                return Some(self.take_carry(&[]));
            }
            let size = CHUNK.min(self.pos as usize);
            self.pos -= size as u64;
            let mut chunk = vec![0u8; size];
            if self.file.seek(SeekFrom::Start(self.pos)).is_err()
                || self.file.read_exact(&mut chunk).is_err()
            {
                self.pos = 0;
                self.carry.clear();
                self.carry_len = 0;
                return None;
            }
            let Some(last) = chunk.iter().rposition(|&byte| byte == b'\n') else {
                self.push_carry(chunk);
                continue;
            };
            // The bytes after the last newline end the line carried so far.
            let tail = self.take_carry(&chunk[last + 1..]);
            let mut lines = vec![tail];
            let mut end = last;
            while let Some(start) = chunk[..end].iter().rposition(|&byte| byte == b'\n') {
                lines.push(chunk[start + 1..end].to_vec());
                end = start;
            }
            // `lines` is last-first; `ready.pop` must give the last line first.
            lines.reverse();
            self.ready = lines;
            self.push_carry(chunk[..end].to_vec());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn reads_lines_last_first_across_chunks_and_skips_huge_ones() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let long = "x".repeat(CHUNK * 2 + 17);
        let huge = "y".repeat(MAX_LINE + 5);
        write!(file, "first\n{long}\nmiddle\n{huge}\nlast\n").unwrap();
        let lines: Vec<String> = Backward::open(file.path())
            .unwrap()
            .map(|line| String::from_utf8(line).unwrap())
            .collect();
        assert_eq!(
            lines,
            vec!["", "last", "", "middle", long.as_str(), "first"]
        );
    }
}
