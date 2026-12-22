//! Built-in tools of the d1v local daemon, the permission engine and the macOS sandbox.
//!
//! See docs/local-daemon/ARCHITECTURE.md for the rules these follow and
//! docs/local-daemon/agent-loop-spec.md (sections 3, 4, 7 and 9) for where the tool
//! schemas, descriptions, limits and error texts come from.
//!
//! [`builtin_tools`] builds a [`ToolRegistry`] holding `read`, `write`, `edit`,
//! `apply_patch`, `glob`, `grep`, `shell`, `task_output`, `task_stop`, `todo` and
//! `question`. All of them share one [`FileVersions`] tracker, so an edit can tell
//! whether the file changed since this session read it.

use std::{path::PathBuf, sync::Arc};

use d1v_core::{Paths, ToolRegistry};

mod apply_patch;
mod args;
mod edit;
pub mod edit_match;
mod fsx;
mod gate;
pub mod patch;
pub mod permissions;
mod question;
mod read;
pub mod restore;
pub mod sandbox;
mod search;
#[doc(hidden)]
pub use search::bench as search_bench;
mod shell;
pub mod shell_parse;
mod task_tools;
mod todo;
pub mod versions;
/// PowerShell and cmd tokenizer for the Windows permission checks (also built for
/// tests, which run on every platform).
#[cfg(any(windows, test))]
mod win_shell;
mod write;

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tool_tests;

pub use fsx::unified_diff;
pub use gate::authorize_mcp;
pub use permissions::{Action, Request, Verdict, evaluate};
pub use sandbox::{sandboxed_command, sandboxed_read_only_command, seatbelt_profile};
pub use versions::FileVersions;

/// Knobs of the built-in tools. [`ToolsConfig::default`] is what the daemon uses when
/// it has nothing better; [`ToolsConfig::for_paths`] adds the daemon's task directory.
#[derive(Debug, Clone)]
pub struct ToolsConfig {
    /// Wrap shell commands in the macOS Seatbelt sandbox when the preset is not
    /// `FullAccess`. Has no effect on other systems.
    pub sandbox: bool,
    /// The user's home directory: `~`, `$HOME` and the protected paths derive from it.
    pub home: PathBuf,
    /// Where deleted files go. `None`: `~/.Trash` on macOS, the XDG trash elsewhere.
    pub trash_dir: Option<PathBuf>,
    /// The supervisor's task directory root (`<root>/tasks`); writable inside the
    /// sandbox and used to tell the model where full output lives.
    pub task_root: Option<PathBuf>,
    /// More directories a sandboxed command may write to (tool caches and the like).
    pub extra_writable: Vec<PathBuf>,
}

impl Default for ToolsConfig {
    fn default() -> Self {
        #[cfg(not(windows))]
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_else(|| "/".into()));
        #[cfg(windows)]
        let home = d1v_core::home_dir().unwrap_or_else(|| PathBuf::from(r"C:\"));
        let extra_writable = default_cache_dirs(&home);
        Self {
            sandbox: true,
            home,
            trash_dir: None,
            task_root: None,
            extra_writable,
        }
    }
}

impl ToolsConfig {
    pub fn for_paths(paths: &Paths) -> Self {
        Self {
            task_root: Some(paths.root.join("tasks")),
            ..Self::default()
        }
    }

    /// The folder deleted files are moved to.
    pub fn trash(&self) -> PathBuf {
        self.trash_dir
            .clone()
            .unwrap_or_else(|| fsx::default_trash_dir(&self.home))
    }
}

/// Package-manager and compiler caches outside the project that ordinary builds write
/// to. Without them `npm install` or `cargo build` would fail inside the sandbox.
fn default_cache_dirs(home: &std::path::Path) -> Vec<PathBuf> {
    [
        "Library/Caches",
        ".cache",
        ".npm",
        ".pnpm-store",
        "Library/pnpm",
        ".yarn",
        ".bun/install/cache",
        ".cargo/registry",
        ".cargo/git",
        "go/pkg/mod",
        ".gradle/caches",
    ]
    .iter()
    .map(|relative| home.join(relative))
    .collect()
}

/// State shared by every tool of one registry.
pub(crate) struct Shared {
    pub config: ToolsConfig,
    pub versions: FileVersions,
}

/// The built-in tools, sharing one file-version tracker.
pub fn builtin_tools(config: ToolsConfig) -> ToolRegistry {
    let shared = Arc::new(Shared {
        config,
        versions: FileVersions::default(),
    });
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(read::ReadTool(shared.clone())));
    registry.register(Arc::new(write::WriteTool(shared.clone())));
    registry.register(Arc::new(edit::EditTool(shared.clone())));
    registry.register(Arc::new(apply_patch::ApplyPatchTool(shared.clone())));
    registry.register(Arc::new(search::GlobTool(shared.clone())));
    registry.register(Arc::new(search::GrepTool(shared.clone())));
    registry.register(Arc::new(shell::ShellTool(shared)));
    registry.register(Arc::new(task_tools::TaskOutputTool));
    registry.register(Arc::new(task_tools::TaskStopTool));
    registry.register(Arc::new(todo::TodoTool));
    registry.register(Arc::new(question::QuestionTool));
    registry
}
