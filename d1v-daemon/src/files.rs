//! `files.search`: fuzzy file and folder names for `@` mentions in the composer.
//!
//! One index per folder, paths only, kept in memory. The first query of a folder walks
//! it (respecting `.gitignore`, `.ignore` and the global git excludes, and always
//! skipping `.git`); later queries answer from the index at once and, when it is older
//! than [`REFRESH_AFTER`], start one background walk that replaces it. At most
//! [`MAX_FOLDERS`] folders are kept; the least recently used goes first.
//!
//! Ranking, best first: the query is a substring of the file name (a prefix ranks
//! higher), then the query's characters appear in order in the file name, then a
//! substring of the whole path, then characters in order in the whole path. Within a
//! tier fewer gaps, then shorter paths, then alphabetical order. Matching is
//! case-insensitive.

use std::{
    collections::{BinaryHeap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use d1v_core::{CoreError, Result};
use d1v_proto::{FileItem, FileItemKind, FilesSearchResult};

/// An index older than this is refreshed in the background on the next query.
pub const REFRESH_AFTER: Duration = Duration::from_secs(10);
/// Folders kept in memory.
pub const MAX_FOLDERS: usize = 8;
/// Entries one index holds; a larger tree is cut off (and says so in `truncated`).
pub const MAX_ENTRIES: usize = 500_000;
pub const DEFAULT_LIMIT: usize = 50;
pub const MAX_LIMIT: usize = 200;

/// The paths of one folder, relative and `/`-separated; directories end with `/`.
pub struct Index {
    paths: Vec<Box<str>>,
    /// Lowercase copies, for matching.
    lower: Vec<Box<str>>,
    /// Byte offset of the last component in each path (a directory's own name).
    name_at: Vec<u32>,
    /// More entries existed than [`MAX_ENTRIES`].
    pub capped: bool,
}

impl Index {
    /// Walks `root`. Blocking.
    pub fn build(root: &Path) -> Self {
        let mut found: Vec<String> = Vec::new();
        let mut capped = false;
        let walker = ignore::WalkBuilder::new(root)
            .hidden(false)
            .parents(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .ignore(true)
            // `.gitignore` applies in a folder that is not (yet) a git repository too.
            .require_git(false)
            .follow_links(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();
        for entry in walker.flatten() {
            if entry.depth() == 0 {
                continue;
            }
            let Ok(relative) = entry.path().strip_prefix(root) else {
                continue;
            };
            let Some(relative) = relative.to_str() else {
                continue;
            };
            if found.len() >= MAX_ENTRIES {
                capped = true;
                break;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            let mut path = relative.replace(std::path::MAIN_SEPARATOR, "/");
            if is_dir {
                path.push('/');
            }
            found.push(path);
        }
        found.sort_unstable();
        Self::from_paths(found, capped)
    }

    fn from_paths(paths: Vec<String>, capped: bool) -> Self {
        let name_at = paths
            .iter()
            .map(|path| {
                let trimmed = path.strip_suffix('/').unwrap_or(path);
                trimmed.rfind('/').map_or(0, |slash| slash + 1) as u32
            })
            .collect();
        let lower = paths
            .iter()
            .map(|path| path.to_lowercase().into_boxed_str())
            .collect();
        Self {
            paths: paths.into_iter().map(String::into_boxed_str).collect(),
            lower,
            name_at,
            capped,
        }
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    fn contains_dir(&self, dir: &str) -> bool {
        self.paths
            .binary_search_by(|path| (**path).cmp(dir))
            .is_ok()
    }

    /// The best `limit` matches of `query`, and whether more matched.
    pub fn search(&self, query: &str, limit: usize) -> (Vec<FileItem>, bool) {
        let query = query.trim();
        let limit = limit.clamp(1, MAX_LIMIT);
        // A query naming a folder (`src/`, `src/pa`) searches inside it.
        let (scope, rest) = match query.rfind('/') {
            Some(slash) if self.contains_dir(&query[..=slash]) => {
                (&query[..=slash], &query[slash + 1..])
            }
            _ => ("", query),
        };
        if rest.is_empty() {
            return self.children(scope, limit);
        }
        let needle = rest.to_lowercase();
        let needle = needle.as_bytes();
        let mut best: BinaryHeap<Ranked> = BinaryHeap::with_capacity(limit + 1);
        let mut matched = 0usize;
        let start = if scope.is_empty() {
            0
        } else {
            self.paths.partition_point(|path| **path <= *scope)
        };
        for index in start..self.paths.len() {
            let path = &self.paths[index];
            if !path.starts_with(scope) {
                break;
            }
            let lower = self.lower[index].as_bytes();
            let name_at = (self.name_at[index] as usize).max(scope.len());
            let Some((tier, gaps)) = score(&lower[scope.len()..], name_at - scope.len(), needle)
            else {
                continue;
            };
            matched += 1;
            let ranked = Ranked {
                tier,
                gaps,
                len: path.len() as u32,
                index: index as u32,
            };
            if best.len() < limit {
                best.push(ranked);
            } else if best.peek().is_some_and(|worst| ranked < *worst) {
                best.pop();
                best.push(ranked);
            }
        }
        let items = best
            .into_sorted_vec()
            .into_iter()
            .map(|ranked| self.item(ranked.index as usize))
            .collect();
        (items, matched > limit || self.capped)
    }

    /// Direct children of `dir` (`""` for the top), folders first, then by name.
    fn children(&self, dir: &str, limit: usize) -> (Vec<FileItem>, bool) {
        let start = if dir.is_empty() {
            0
        } else {
            self.paths.partition_point(|path| **path <= *dir)
        };
        let mut items: Vec<FileItem> = Vec::new();
        for index in start..self.paths.len() {
            let path = &self.paths[index];
            if !path.starts_with(dir) {
                break;
            }
            let below = &path[dir.len()..];
            let trimmed = below.strip_suffix('/').unwrap_or(below);
            if trimmed.is_empty() || trimmed.contains('/') {
                continue;
            }
            items.push(self.item(index));
        }
        items.sort_by(|a, b| {
            (a.kind != FileItemKind::Dir, a.path.to_lowercase())
                .cmp(&(b.kind != FileItemKind::Dir, b.path.to_lowercase()))
        });
        let truncated = items.len() > limit || self.capped;
        items.truncate(limit);
        (items, truncated)
    }

    fn item(&self, index: usize) -> FileItem {
        let path = self.paths[index].to_string();
        let kind = if path.ends_with('/') {
            FileItemKind::Dir
        } else {
            FileItemKind::File
        };
        FileItem { path, kind }
    }
}

/// Lower is better: tier, then gaps, then length, then index (alphabetical order).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Ranked {
    tier: u8,
    gaps: u32,
    len: u32,
    index: u32,
}

/// How well `needle` matches `path` (lowercase), whose file name starts at `name_at`.
/// `None` when its characters do not all appear in order.
fn score(path: &[u8], name_at: usize, needle: &[u8]) -> Option<(u8, u32)> {
    let name = path[name_at..]
        .strip_suffix(b"/")
        .unwrap_or(&path[name_at..]);
    if name.starts_with(needle) {
        return Some((0, 0));
    }
    if let Some(at) = find(name, needle) {
        // A match at a word start (`parse` in `my_parser`) ranks before one inside a word.
        let boundary = !name[at - 1].is_ascii_alphanumeric();
        return Some((if boundary { 1 } else { 2 }, 0));
    }
    if let Some(gaps) = subsequence(name, needle) {
        return Some((3, gaps));
    }
    if find(path, needle).is_some() {
        return Some((4, 0));
    }
    subsequence(path, needle).map(|gaps| (5, gaps))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > haystack.len() {
        return None;
    }
    let first = needle[0];
    let last = haystack.len() - needle.len();
    let mut at = 0;
    while at <= last {
        let offset = haystack[at..=last].iter().position(|&byte| byte == first)?;
        at += offset;
        if &haystack[at..at + needle.len()] == needle {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// Characters skipped between the first and last matched character, when every
/// character of `needle` appears in `haystack` in order.
fn subsequence(haystack: &[u8], needle: &[u8]) -> Option<u32> {
    let mut wanted = needle.iter();
    let mut next = wanted.next()?;
    let mut first = None;
    for (at, byte) in haystack.iter().enumerate() {
        if byte == next {
            first.get_or_insert(at);
            match wanted.next() {
                Some(byte) => next = byte,
                None => return Some((at + 1 - first? - needle.len()) as u32),
            }
        }
    }
    None
}

struct Cached {
    index: Arc<Index>,
    built: Instant,
    used: Instant,
    refreshing: bool,
}

/// Indexes by folder, shared by every connection.
#[derive(Default)]
pub struct FileIndex {
    folders: Mutex<HashMap<PathBuf, Cached>>,
    refresh_after: Option<Duration>,
}

impl FileIndex {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    #[cfg(test)]
    fn with_refresh(refresh_after: Duration) -> Arc<Self> {
        Arc::new(Self {
            refresh_after: Some(refresh_after),
            ..Self::default()
        })
    }

    pub async fn search(
        self: &Arc<Self>,
        cwd: &str,
        query: &str,
        limit: Option<u32>,
    ) -> Result<FilesSearchResult> {
        let root = PathBuf::from(cwd);
        if !root.is_absolute() || !root.is_dir() {
            return Err(CoreError::Invalid(format!("{cwd} is not a directory")));
        }
        let limit = limit.map_or(DEFAULT_LIMIT, |limit| limit as usize);
        let index = self.index(&root).await?;
        let query = query.to_string();
        let (items, truncated) = tokio::task::spawn_blocking(move || index.search(&query, limit))
            .await
            .map_err(|error| CoreError::Other(format!("search failed: {error}")))?;
        Ok(FilesSearchResult { items, truncated })
    }

    /// The folder's index: cached, or built now on first use. A stale one is returned
    /// as is while a fresh one is built in the background.
    async fn index(self: &Arc<Self>, root: &Path) -> Result<Arc<Index>> {
        let refresh_after = self.refresh_after.unwrap_or(REFRESH_AFTER);
        {
            let mut folders = self.folders.lock().unwrap();
            if let Some(cached) = folders.get_mut(root) {
                cached.used = Instant::now();
                if cached.built.elapsed() >= refresh_after && !cached.refreshing {
                    cached.refreshing = true;
                    let me = self.clone();
                    let root = root.to_path_buf();
                    tokio::task::spawn_blocking(move || {
                        let index = Arc::new(Index::build(&root));
                        me.store(&root, index);
                    });
                }
                return Ok(cached.index.clone());
            }
        }
        let path = root.to_path_buf();
        let index = tokio::task::spawn_blocking(move || Arc::new(Index::build(&path)))
            .await
            .map_err(|error| CoreError::Other(format!("indexing failed: {error}")))?;
        self.store(root, index.clone());
        Ok(index)
    }

    fn store(&self, root: &Path, index: Arc<Index>) {
        let mut folders = self.folders.lock().unwrap();
        let now = Instant::now();
        folders.insert(
            root.to_path_buf(),
            Cached {
                index,
                built: now,
                used: now,
                refreshing: false,
            },
        );
        while folders.len() > MAX_FOLDERS {
            let Some(oldest) = folders
                .iter()
                .min_by_key(|(_, cached)| cached.used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            folders.remove(&oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(paths: &[&str]) -> Index {
        let mut paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        paths.sort();
        Index::from_paths(paths, false)
    }

    fn names(items: &[FileItem]) -> Vec<&str> {
        items.iter().map(|item| item.path.as_str()).collect()
    }

    #[test]
    fn file_name_matches_rank_before_path_matches_and_shorter_first() {
        let index = index(&[
            "src/",
            "src/parser.rs",
            "src/parse/",
            "src/parse/mod.rs",
            "src/deep/nested/parser.rs",
            "docs/",
            "docs/parsing-notes.md",
            "src/my_parser_test.rs",
            "spark.rs",
            "README.md",
        ]);
        let (items, truncated) = index.search("pars", 50);
        assert!(!truncated);
        assert_eq!(
            names(&items),
            vec![
                // Name starts with the query, shorter paths first.
                "src/parse/",
                "src/parser.rs",
                "docs/parsing-notes.md",
                "src/deep/nested/parser.rs",
                // At a word start inside the name.
                "src/my_parser_test.rs",
                // Characters in order in the name.
                "spark.rs",
                // Only through the folder name.
                "src/parse/mod.rs",
            ]
        );
        assert_eq!(items[0].kind, FileItemKind::Dir);
        assert_eq!(items[1].kind, FileItemKind::File);
        // Characters in order, case-insensitive.
        let (items, _) = index.search("RDM", 50);
        assert_eq!(names(&items)[0], "README.md");
        let (items, _) = index.search("sprk", 50);
        assert_eq!(names(&items)[0], "spark.rs");
        let (items, truncated) = index.search("pars", 2);
        assert_eq!(items.len(), 2);
        assert!(truncated);
        assert!(index.search("zzz", 50).0.is_empty());
    }

    #[test]
    fn empty_and_folder_queries_list_and_rank_inside() {
        let index = index(&[
            "b.txt",
            "a/",
            "a/x.rs",
            "a/inner/",
            "a/inner/y.rs",
            "Z/",
            "c.md",
        ]);
        let (items, _) = index.search("", 50);
        assert_eq!(names(&items), vec!["a/", "Z/", "b.txt", "c.md"]);
        let (items, _) = index.search("a/", 50);
        assert_eq!(names(&items), vec!["a/inner/", "a/x.rs"]);
        let (items, _) = index.search("a/y", 50);
        assert_eq!(names(&items), vec!["a/inner/y.rs"]);
        // Not a folder: matched against whole paths.
        let (items, _) = index.search("inner/y", 50);
        assert_eq!(names(&items), vec!["a/inner/y.rs"]);
    }

    #[test]
    fn the_walk_respects_gitignore_and_skips_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for path in [
            ".git/config",
            "src/main.rs",
            "node_modules/pkg/index.js",
            "target/debug/app",
            "notes/keep.md",
            "notes/skip.log",
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "x").unwrap();
        }
        std::fs::write(root.join(".gitignore"), "node_modules/\ntarget\n*.log\n").unwrap();
        let index = Index::build(root);
        let mut all: Vec<&str> = index.paths.iter().map(|path| &**path).collect();
        all.sort();
        assert_eq!(
            all,
            vec![
                ".gitignore",
                "notes/",
                "notes/keep.md",
                "src/",
                "src/main.rs"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_query_on_a_large_tree_is_fast_and_refreshes_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // 50,000 files in 500 folders.
        for folder in 0..500 {
            let path = root.join(format!("pkg{folder:03}/src"));
            std::fs::create_dir_all(&path).unwrap();
            for file in 0..100 {
                std::fs::write(path.join(format!("module_{file:03}.rs")), "").unwrap();
            }
        }
        let cwd = root.to_string_lossy().into_owned();
        let files = FileIndex::with_refresh(Duration::from_millis(200));
        let cold = Instant::now();
        let first = files.search(&cwd, "mod042", Some(50)).await.unwrap();
        let cold = cold.elapsed();
        assert_eq!(first.items.len(), 50);
        assert!(first.truncated);

        let mut warm = Duration::MAX;
        for query in ["module_042", "pkg123/src/mod", "m42", "zzz", ""] {
            let start = Instant::now();
            let result = files.search(&cwd, query, Some(50)).await.unwrap();
            warm = warm.min(start.elapsed());
            if query == "pkg123/src/mod" {
                assert!(
                    result
                        .items
                        .iter()
                        .all(|item| item.path.starts_with("pkg123/src/"))
                );
            }
        }
        // The best of a few: one run also measures what else the machine is doing.
        let mut warm_named = Duration::MAX;
        for _ in 0..5 {
            let start = Instant::now();
            files.search(&cwd, "module_042.rs", Some(50)).await.unwrap();
            warm_named = warm_named.min(start.elapsed());
        }
        eprintln!(
            "files.search over 50,500 entries: cold {cold:?}, warm {warm:?} (best), named {warm_named:?}"
        );
        // Generous for an unoptimised build on a busy machine.
        assert!(warm_named < Duration::from_millis(200), "{warm_named:?}");

        // A new file shows up after a refresh, which never blocks a query.
        std::fs::write(root.join("pkg000/src/fresh_file.rs"), "").unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        files.search(&cwd, "x", None).await.unwrap();
        let mut seen = false;
        for _ in 0..100 {
            let result = files.search(&cwd, "fresh_file", None).await.unwrap();
            if !result.items.is_empty() {
                seen = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(seen, "the background refresh did not pick up the new file");
    }
}
