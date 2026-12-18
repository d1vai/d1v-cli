//! Git worktrees the daemon creates for sessions that ask for isolation.
//!
//! A worktree lives at `<local root>/worktrees/<session id>`, on a new branch
//! `d1v/<slug>` started from the current HEAD of the repository. Creating and removing
//! one runs the `git` binary; reading where a directory sits in git stays file-based
//! ([`crate::titles::git_meta`]). Archiving removes a worktree only when nothing would
//! be lost: no uncommitted or untracked changes and no commits on top of where it
//! started. Otherwise it stays on disk and the caller is told where.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use d1v_core::{CoreError, Result};

/// Longest branch slug taken from a title.
const MAX_SLUG: usize = 40;

/// A worktree made for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Created {
    /// The session's working directory inside the worktree (same subdirectory as the
    /// original `cwd` inside its repository).
    pub cwd: PathBuf,
    pub branch: String,
    /// The commit the branch starts from.
    pub base: String,
}

/// What archiving did with a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    Removed,
    /// Kept on disk at `path` because removing it would lose `reason`.
    Kept {
        path: PathBuf,
        reason: String,
    },
}

/// Windows: options that keep a repository's own configuration from making the
/// daemon's git run programs. The agent can write files in the working tree, and on
/// Windows nothing sandboxes it, so `.git/config` (`core.fsmonitor` runs a program on
/// every `git status`) and `.git/hooks` (`post-checkout` runs on `worktree add`) are
/// not trusted. The system-wide config is skipped as well; the user's own
/// `~/.gitconfig` (write-protected for the agent) still applies.
#[cfg(windows)]
const HARDENING: &[&str] = &["-c", "core.fsmonitor=false", "-c", "core.hooksPath=NUL"];

fn git(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let mut command = Command::new("git");
    #[cfg(windows)]
    command
        .args(HARDENING)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT");
    let output = command
        .arg("-C")
        .arg(dir)
        .args(args)
        // Never wait for a credential prompt or an editor.
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// `fix-login-redirect` from "Fix login redirect!", ASCII only; empty when nothing
/// usable is left.
pub fn slug(text: &str) -> String {
    let mut slug = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
        if slug.len() >= MAX_SLUG {
            break;
        }
    }
    slug.trim_matches('-').to_string()
}

/// Creates the worktree for `session_id` under `worktrees_dir`. `repo_root` is the top
/// of the git work tree containing `cwd`; `title` names the branch when given.
pub fn create(
    worktrees_dir: &Path,
    session_id: &str,
    title: Option<&str>,
    repo_root: &Path,
    cwd: &Path,
) -> Result<Created> {
    let base = git(repo_root, &["rev-parse", "--verify", "HEAD^{commit}"]).map_err(|_| {
        CoreError::Invalid(format!(
            "{} has no commit yet, so a worktree cannot be made from it",
            repo_root.display()
        ))
    })?;
    let stem = title
        .map(slug)
        .filter(|slug| !slug.is_empty())
        .unwrap_or_else(|| slug(session_id));
    let mut branch = format!("d1v/{stem}");
    let exists = |name: &str| {
        git(
            repo_root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ],
        )
        .is_ok()
    };
    if exists(&branch) {
        let tail = session_id.rsplit('_').next().unwrap_or(session_id);
        let tail = &tail[tail.len().saturating_sub(8)..];
        branch = format!("d1v/{stem}-{tail}");
        if exists(&branch) {
            return Err(CoreError::Conflict(format!(
                "the branch {branch} already exists"
            )));
        }
    }
    std::fs::create_dir_all(worktrees_dir)?;
    let worktrees_dir = worktrees_dir.canonicalize()?;
    #[cfg(windows)]
    let worktrees_dir = d1v_core::paths::simplify_verbatim(worktrees_dir);
    let path = worktrees_dir.join(session_id);
    if path.exists() {
        return Err(CoreError::Conflict(format!(
            "{} already exists",
            path.display()
        )));
    }
    let path_text = path.to_string_lossy().into_owned();
    git(
        repo_root,
        &[
            "worktree", "add", "--quiet", "-b", &branch, &path_text, &base,
        ],
    )
    .map_err(|error| CoreError::Other(format!("git worktree add failed: {error}")))?;
    let relative = cwd.strip_prefix(repo_root).unwrap_or(Path::new(""));
    let session_cwd = if relative.as_os_str().is_empty() {
        path.clone()
    } else {
        path.join(relative)
    };
    // A subdirectory git does not track (empty, or ignored) is not in the checkout.
    std::fs::create_dir_all(&session_cwd)?;
    Ok(Created {
        cwd: session_cwd,
        branch,
        base,
    })
}

/// Removes a session's worktree when that loses nothing; see [`Removal`]. `worktree`
/// is the worktree's top directory, `repo_root` the original repository, `base` the
/// commit the branch started from (`None`: unknown, so the worktree is kept).
pub fn remove_if_clean(
    repo_root: &Path,
    worktree: &Path,
    branch: Option<&str>,
    base: Option<&str>,
) -> Removal {
    let kept = |reason: String| Removal::Kept {
        path: worktree.to_path_buf(),
        reason,
    };
    if !worktree.exists() {
        return Removal::Removed;
    }
    match git(worktree, &["status", "--porcelain"]) {
        Ok(status) if !status.is_empty() => {
            return kept("it has uncommitted changes".into());
        }
        Ok(_) => {}
        Err(error) => return kept(format!("its state could not be read: {error}")),
    }
    let Some(base) = base else {
        return kept("the commit it started from is unknown".into());
    };
    match git(worktree, &["rev-list", "--count", &format!("{base}..HEAD")]) {
        Ok(count) if count == "0" => {}
        Ok(count) => return kept(format!("it has {count} commit(s) not in its base")),
        Err(error) => return kept(format!("its history could not be read: {error}")),
    }
    let path_text = worktree.to_string_lossy().into_owned();
    if let Err(error) = git(repo_root, &["worktree", "remove", &path_text]) {
        return kept(format!("git worktree remove failed: {error}"));
    }
    // The branch holds nothing beyond its base: delete it too, but only when it still
    // points exactly there.
    if let Some(branch) = branch {
        let reference = format!("refs/heads/{branch}");
        if git(repo_root, &["rev-parse", "--verify", "--quiet", &reference]).as_deref() == Ok(base)
            && let Err(error) = git(repo_root, &["branch", "-D", "--quiet", branch])
        {
            tracing::warn!(branch, %error, "could not delete the worktree branch");
        }
    }
    Removal::Removed
}

/// The top directory of a session's worktree: `<worktrees_dir>/<session id>`.
pub fn top(worktrees_dir: &Path, session_id: &str) -> PathBuf {
    worktrees_dir.join(session_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Fix login redirect!"), "fix-login-redirect");
        assert_eq!(slug("  --修复--  "), "");
        assert_eq!(slug("ses_0193ABC"), "ses-0193abc");
        assert!(slug(&"a".repeat(100)).len() <= MAX_SLUG);
    }

    /// Windows: a repository whose `.git/config` names an fsmonitor program and whose
    /// hooks write a marker. The daemon's `git status` and `worktree add` run neither.
    #[cfg(windows)]
    #[test]
    fn the_repository_cannot_make_the_daemons_git_run_programs() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let plain = |args: &[&str]| {
            let status = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(status.status.success(), "{args:?}: {status:?}");
        };
        plain(&["init", "-q"]);
        plain(&["config", "user.email", "t@example.com"]);
        plain(&["config", "user.name", "t"]);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        plain(&["add", "a.txt"]);
        plain(&["commit", "-qm", "a"]);
        let marker = dir.path().join("ran.txt");
        let marker_text = marker.to_string_lossy().replace('\\', "/");
        let hook = format!("#!/bin/sh\necho ran >> \"{marker_text}\"\n");
        let hooks = repo.join(".git").join("hooks");
        std::fs::write(hooks.join("post-checkout"), &hook).unwrap();
        let monitor = dir.path().join("monitor.sh");
        std::fs::write(&monitor, &hook).unwrap();
        plain(&[
            "config",
            "core.fsmonitor",
            &monitor.to_string_lossy().replace('\\', "/"),
        ]);
        // The trap works: plain git runs the hook.
        plain(&["checkout", "-q", "-b", "probe"]);
        assert!(marker.exists(), "the hook did not run for plain git");
        std::fs::remove_file(&marker).unwrap();

        git(&repo, &["status", "--porcelain"]).unwrap();
        let worktrees = dir.path().join("worktrees");
        create(&worktrees, "ses_hardening", Some("t"), &repo, &repo).unwrap();
        assert!(
            !marker.exists(),
            "the daemon's git ran a repository program"
        );
    }
}
