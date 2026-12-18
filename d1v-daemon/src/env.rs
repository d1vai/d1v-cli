//! The project environment of a folder: its `.env` file.
//!
//! [`status`] reports key names only. [`merge`] follows the rules of the CLI's
//! `merge_provisioned_env` (`d1v-cli/src/workspace.rs`): every line it does not change
//! (comments, blank lines, unrelated local entries) stays as it was and where it was; a
//! changed key is rewritten in place (keeping an `export ` prefix); new keys are
//! appended in the order given. On top of that: `fill` never overwrites a non-empty
//! value, values are quoted when they need it, CRLF files stay CRLF, the file is
//! written atomically with mode 0600, a symlinked `.env` is refused, and `.env` is kept
//! out of git the way `d1v create` does it (a line in `.git/info/exclude`, unless an
//! ignore file already covers it).
//!
//! Values never reach logs, events or error messages.

use std::{
    collections::{BTreeSet, HashMap},
    io::Write,
    path::{Path, PathBuf},
};

use d1v_core::{CoreError, Result};
use d1v_proto::{EnvMergeMode, EnvMergeResult, EnvStatusResult, EnvVariable};

use crate::models::PAI_KEY_ENV;

pub const PROJECT_ID_ENV: &str = "D1V_PROJECT_ID";

/// One parsed assignment line.
struct Assignment<'a> {
    key: &'a str,
    value: String,
    export: bool,
}

/// `KEY=value`, `export KEY=value`, quoted values with `\"` and `\\` escapes in double
/// quotes; an unquoted value ends at ` #`. `None` for comments, blanks and anything
/// else.
fn parse_line(line: &str) -> Option<Assignment<'_>> {
    let trimmed = line.trim_start();
    let (export, rest) = match trimmed.strip_prefix("export ") {
        Some(rest) => (true, rest.trim_start()),
        None => (false, trimmed),
    };
    if rest.starts_with('#') {
        return None;
    }
    let (key, value) = rest.split_once('=')?;
    let key = key.trim();
    if !valid_key(key) {
        return None;
    }
    let value = value.trim();
    let value = if let Some(inner) = value.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => break,
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some(other) => out.push(other),
                    None => break,
                },
                other => out.push(other),
            }
        }
        out
    } else if let Some(inner) = value.strip_prefix('\'') {
        inner.split('\'').next().unwrap_or_default().to_string()
    } else {
        value.split(" #").next().unwrap_or(value).trim().to_string()
    };
    Some(Assignment { key, value, export })
}

fn valid_key(key: &str) -> bool {
    let mut chars = key.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `value`, quoted when a dotenv parser would otherwise read it differently.
fn quote(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|ch| !ch.is_whitespace() && !matches!(ch, '#' | '"' | '\'' | '\\' | '`' | '$'));
    if plain || value.is_empty() {
        value.to_string()
    } else {
        format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

fn env_path(cwd: &str) -> Result<PathBuf> {
    let dir = Path::new(cwd);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(CoreError::Invalid(format!("{cwd} is not a directory")));
    }
    Ok(dir.join(".env"))
}

/// Reads `.env`, refusing a symlink. `None` when there is no file.
fn read_env(path: &Path) -> Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CoreError::Denied(format!(
            "{} is a symbolic link; refusing to use it",
            path.display()
        ))),
        Ok(meta) if !meta.is_file() => Err(CoreError::Invalid(format!(
            "{} is not a regular file",
            path.display()
        ))),
        Ok(_) => Ok(Some(std::fs::read_to_string(path).map_err(|error| {
            CoreError::Other(format!(
                "could not read {}: {}",
                path.display(),
                error.kind()
            ))
        })?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CoreError::Other(format!(
            "could not read {}: {}",
            path.display(),
            error.kind()
        ))),
    }
}

/// Key names, the project id and whether a PAI key is set, for the folder's `.env`.
pub fn status(cwd: &str) -> Result<EnvStatusResult> {
    let path = env_path(cwd)?;
    let Some(text) = read_env(&path)? else {
        return Ok(EnvStatusResult {
            env_file: false,
            project_id: None,
            has_pai_key: false,
            keys: Vec::new(),
        });
    };
    let mut keys = Vec::new();
    let mut seen = BTreeSet::new();
    let mut project_id = None;
    let mut has_pai_key = false;
    for line in text.lines() {
        let Some(assignment) = parse_line(line) else {
            continue;
        };
        if seen.insert(assignment.key.to_string()) {
            keys.push(assignment.key.to_string());
        }
        if assignment.key == PROJECT_ID_ENV && !assignment.value.is_empty() {
            project_id.get_or_insert(assignment.value.clone());
        }
        if assignment.key == PAI_KEY_ENV && !assignment.value.is_empty() {
            has_pai_key = true;
        }
    }
    Ok(EnvStatusResult {
        env_file: true,
        project_id,
        has_pai_key,
        keys,
    })
}

/// Merges `variables` into the folder's `.env`; see the module docs.
pub fn merge(cwd: &str, variables: &[EnvVariable], mode: EnvMergeMode) -> Result<EnvMergeResult> {
    let path = env_path(cwd)?;
    // Validate everything before touching the file. Messages name keys, never values.
    let mut wanted: HashMap<&str, &str> = HashMap::new();
    let mut order: Vec<&str> = Vec::new();
    for variable in variables {
        let key = variable.key.as_str();
        if !valid_key(key) {
            return Err(CoreError::Invalid(format!(
                "\"{}\" is not a valid variable name",
                key.chars().take(64).collect::<String>()
            )));
        }
        if variable.value.contains(['\n', '\r', '\0']) {
            return Err(CoreError::Invalid(format!(
                "the value of {key} spans several lines, which .env cannot hold"
            )));
        }
        if wanted.insert(key, variable.value.as_str()).is_none() {
            order.push(key);
        }
    }

    let existing = read_env(&path)?;
    let text = existing.clone().unwrap_or_default();
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut result = EnvMergeResult::default();
    let mut handled: BTreeSet<&str> = BTreeSet::new();
    let mut output = String::with_capacity(text.len() + 64);
    for line in text.lines() {
        if let Some(assignment) = parse_line(line)
            && let Some(value) = wanted.get(assignment.key)
            && !handled.contains(assignment.key)
        {
            let key = assignment.key;
            handled.insert(key);
            // Only the first assignment of a key is considered, as dotenv loaders do.
            let overwrite = match mode {
                EnvMergeMode::Fill => assignment.value.is_empty() && !value.is_empty(),
                EnvMergeMode::Replace => assignment.value != *value,
            };
            if overwrite {
                let prefix = if assignment.export { "export " } else { "" };
                output.push_str(&format!("{prefix}{key}={}{newline}", quote(value)));
                result.replaced.push(key.to_string());
            } else {
                output.push_str(line);
                output.push_str(newline);
                result.kept.push(key.to_string());
            }
            continue;
        }
        output.push_str(line);
        output.push_str(newline);
    }
    for key in order {
        if !handled.contains(key) {
            output.push_str(&format!("{key}={}{newline}", quote(wanted[key])));
            result.added.push(key.to_string());
        }
    }
    if existing.is_some() && result.added.is_empty() && result.replaced.is_empty() {
        // Nothing to write; still make sure the file is private and kept out of git.
        let _ = d1v_core::secure::make_private(&path);
        exclude_from_git(&path);
        return Ok(result);
    }
    write_atomically(&path, output.as_bytes())?;
    exclude_from_git(&path);
    Ok(result)
}

/// Temp file in the same directory (private, created exclusively), fsync, rename.
fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let temp = dir.join(format!(".env.d1v.{}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&temp);
    let write = || -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&temp)?;
        // Windows: owner-only before any secret is written (drops the folder's
        // inherited entries); the rename keeps it.
        #[cfg(windows)]
        d1v_core::secure::make_private(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        // `mode` is filtered by the umask; set it exactly.
        #[cfg(unix)]
        std::fs::set_permissions(&temp, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        // Windows cannot rename a file that is still open without delete sharing.
        #[cfg(windows)]
        drop(file);
        // A symlink planted since the check is replaced, never followed.
        std::fs::rename(&temp, path)
    };
    write().map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        CoreError::Other(format!(
            "could not write {}: {}",
            path.display(),
            error.kind()
        ))
    })
}

/// The git directories for `dir`: the work tree's top and the common git directory
/// (where `info/exclude` lives, shared by all worktrees). File-based, no git binary.
fn git_dirs(dir: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut current = Some(dir);
    while let Some(candidate) = current {
        let dot_git = candidate.join(".git");
        if dot_git.is_dir() {
            return Some((candidate.to_path_buf(), dot_git));
        }
        if dot_git.is_file() {
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let target = text
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))?
                .trim();
            let git_dir = if Path::new(target).is_absolute() {
                PathBuf::from(target)
            } else {
                candidate.join(target)
            };
            // A linked worktree names its common directory in `commondir`.
            let common = std::fs::read_to_string(git_dir.join("commondir"))
                .ok()
                .map(|common| {
                    let common = common.trim();
                    if Path::new(common).is_absolute() {
                        PathBuf::from(common)
                    } else {
                        git_dir.join(common)
                    }
                })
                .unwrap_or(git_dir);
            return Some((candidate.to_path_buf(), common));
        }
        current = candidate.parent();
    }
    None
}

/// Whether an ignore file's lines already cover a `.env` at `relative` (a path from
/// the work tree's top, `/`-separated).
fn covers(lines: &str, relative: &str) -> bool {
    lines.lines().any(|line| {
        let pattern = line.trim();
        matches!(pattern, ".env" | ".env*" | "*.env" | ".env.*" | "**/.env")
            || pattern.trim_start_matches('/') == relative
    })
}

/// Keeps `.env` out of commits: appends `.env` to `<git common dir>/info/exclude`
/// (local only, as `d1v create` does) unless the repository's top `.gitignore`, the
/// directory's own `.gitignore` or the exclude file already covers it. Failures are
/// logged, not fatal.
fn exclude_from_git(env_file: &Path) {
    let Some(dir) = env_file.parent() else { return };
    let Some((top, common)) = git_dirs(dir) else {
        return;
    };
    let relative = env_file
        .strip_prefix(&top)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| ".env".into());
    let read = |path: PathBuf| std::fs::read_to_string(path).unwrap_or_default();
    if covers(&read(top.join(".gitignore")), &relative)
        || covers(&read(dir.join(".gitignore")), ".env")
    {
        return;
    }
    let exclude = common.join("info").join("exclude");
    let mut current = read(exclude.clone());
    if covers(&current, &relative) {
        return;
    }
    if !current.is_empty() && !current.ends_with('\n') {
        current.push('\n');
    }
    current.push_str("\n# d1v\n.env\n");
    let written = std::fs::create_dir_all(exclude.parent().expect("has a parent"))
        .and_then(|_| std::fs::write(&exclude, current));
    if let Err(error) = written {
        tracing::warn!(path = %exclude.display(), %error, "could not add .env to the git exclude file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<EnvVariable> {
        pairs
            .iter()
            .map(|(key, value)| EnvVariable {
                key: key.to_string(),
                value: value.to_string(),
            })
            .collect()
    }

    fn dir() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = d1v_core::paths::simplify_verbatim(dir.path().canonicalize().unwrap())
            .to_string_lossy()
            .into_owned();
        (dir, path)
    }

    /// Mode 0600 on Unix; the owner-only DACL on Windows.
    fn assert_private(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        assert!(d1v_core::secure::is_private(path).unwrap());
    }

    #[test]
    fn fill_adds_and_fills_but_never_overwrites() {
        let (_guard, cwd) = dir();
        let file = Path::new(&cwd).join(".env");
        std::fs::write(
            &file,
            "# local settings\nLOCAL_ONLY=yes\n\nexport D1V_PAI_API_KEY=mine\nEMPTY=\n",
        )
        .unwrap();
        let result = merge(
            &cwd,
            &vars(&[
                ("D1V_PAI_API_KEY", "cloud"),
                ("EMPTY", "filled"),
                ("DATABASE_URL", "postgres://u:p@h/db"),
                ("D1V_PROJECT_ID", "prj_1"),
            ]),
            EnvMergeMode::Fill,
        )
        .unwrap();
        assert_eq!(result.added, vec!["DATABASE_URL", "D1V_PROJECT_ID"]);
        assert_eq!(result.replaced, vec!["EMPTY"]);
        assert_eq!(result.kept, vec!["D1V_PAI_API_KEY"]);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# local settings\nLOCAL_ONLY=yes\n\nexport D1V_PAI_API_KEY=mine\nEMPTY=filled\n\
             DATABASE_URL=postgres://u:p@h/db\nD1V_PROJECT_ID=prj_1\n"
        );
        assert_private(&file);
    }

    #[test]
    fn replace_updates_cloud_keys_and_keeps_local_entries() {
        // The CLI's own test case, plus a comment and an unchanged key.
        let (_guard, cwd) = dir();
        let file = Path::new(&cwd).join(".env");
        std::fs::write(
            &file,
            "LOCAL_ONLY=yes\n# keep me\nD1V_PAI_API_KEY=old\nSAME=1\n",
        )
        .unwrap();
        let result = merge(
            &cwd,
            &vars(&[
                ("D1V_PAI_API_KEY", "new"),
                ("DATABASE_URL", "postgres://example"),
                ("SAME", "1"),
            ]),
            EnvMergeMode::Replace,
        )
        .unwrap();
        assert_eq!(result.replaced, vec!["D1V_PAI_API_KEY"]);
        assert_eq!(result.added, vec!["DATABASE_URL"]);
        assert_eq!(result.kept, vec!["SAME"]);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "LOCAL_ONLY=yes\n# keep me\nD1V_PAI_API_KEY=new\nSAME=1\nDATABASE_URL=postgres://example\n"
        );
    }

    #[test]
    fn quotes_values_and_reads_them_back() {
        let (_guard, cwd) = dir();
        let tricky = r#"two words # "quoted" \ $HOME"#;
        merge(
            &cwd,
            &vars(&[("A", tricky), ("B", "plain"), ("C", "")]),
            EnvMergeMode::Fill,
        )
        .unwrap();
        let text = std::fs::read_to_string(Path::new(&cwd).join(".env")).unwrap();
        assert!(text.contains("B=plain\n"));
        assert!(text.contains("C=\n"));
        let parsed: HashMap<String, String> = text
            .lines()
            .filter_map(parse_line)
            .map(|a| (a.key.to_string(), a.value))
            .collect();
        assert_eq!(parsed["A"], tricky);
        // The daemon's own reader (for the PAI key) agrees on simple values.
        let simple = crate::models::parse_env(&text);
        assert_eq!(simple["B"], "plain");
    }

    #[test]
    fn crlf_files_stay_crlf() {
        let (_guard, cwd) = dir();
        let file = Path::new(&cwd).join(".env");
        std::fs::write(&file, "# win\r\nA=1\r\nB=2\r\n").unwrap();
        let result = merge(
            &cwd,
            &vars(&[("B", "3"), ("C", "4")]),
            EnvMergeMode::Replace,
        )
        .unwrap();
        assert_eq!(result.replaced, vec!["B"]);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "# win\r\nA=1\r\nB=3\r\nC=4\r\n"
        );
    }

    #[test]
    fn refuses_a_symlinked_env_and_bad_input() {
        let (_guard, cwd) = dir();
        let target = Path::new(&cwd).join("elsewhere");
        std::fs::write(&target, "A=1\n").unwrap();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, Path::new(&cwd).join(".env")).is_ok();
        // Windows needs Developer Mode or elevation for a symlink; skip without them.
        #[cfg(windows)]
        let linked =
            std::os::windows::fs::symlink_file(&target, Path::new(&cwd).join(".env")).is_ok();
        if linked {
            let error =
                merge(&cwd, &vars(&[("A", "secret-value")]), EnvMergeMode::Replace).unwrap_err();
            assert!(matches!(error, CoreError::Denied(_)), "{error}");
            assert!(!error.to_string().contains("secret-value"));
            assert!(status(&cwd).is_err());
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "A=1\n");
        }

        let (_guard2, cwd) = dir();
        let error = merge(&cwd, &vars(&[("A", "x\ny-secret")]), EnvMergeMode::Fill).unwrap_err();
        assert!(matches!(error, CoreError::Invalid(_)));
        assert!(!error.to_string().contains("y-secret"));
        assert!(merge(&cwd, &vars(&[("1BAD", "v")]), EnvMergeMode::Fill).is_err());
        assert!(!Path::new(&cwd).join(".env").exists());
        assert!(merge("relative/dir", &[], EnvMergeMode::Fill).is_err());
    }

    #[test]
    fn status_reports_names_only() {
        let (_guard, cwd) = dir();
        assert_eq!(
            status(&cwd).unwrap(),
            EnvStatusResult {
                env_file: false,
                project_id: None,
                has_pai_key: false,
                keys: vec![],
            }
        );
        std::fs::write(
            Path::new(&cwd).join(".env"),
            "# c\nD1V_PROJECT_ID=\"prj_9\"\nexport D1V_PAI_API_KEY=sk-secret\nX=1\nX=2\n",
        )
        .unwrap();
        let result = status(&cwd).unwrap();
        assert_eq!(result.project_id.as_deref(), Some("prj_9"));
        assert!(result.has_pai_key);
        assert_eq!(result.keys, vec!["D1V_PROJECT_ID", "D1V_PAI_API_KEY", "X"]);
        assert!(
            !serde_json::to_string(&result)
                .unwrap()
                .contains("sk-secret")
        );
    }

    #[test]
    fn keeps_env_out_of_git_once() {
        let (_guard, cwd) = dir();
        let root = Path::new(&cwd);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::create_dir_all(root.join("web")).unwrap();
        let web = root.join("web").to_string_lossy().into_owned();
        merge(&web, &vars(&[("A", "1")]), EnvMergeMode::Fill).unwrap();
        merge(&web, &vars(&[("B", "2")]), EnvMergeMode::Fill).unwrap();
        let exclude = std::fs::read_to_string(root.join(".git/info/exclude")).unwrap();
        assert_eq!(exclude.matches(".env").count(), 1, "{exclude}");

        // A .gitignore that already covers it leaves the exclude file alone.
        let (_guard, cwd) = dir();
        let root = Path::new(&cwd);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "node_modules\n.env\n").unwrap();
        merge(&cwd, &vars(&[("A", "1")]), EnvMergeMode::Fill).unwrap();
        assert!(!root.join(".git/info/exclude").exists());
    }
}
