//! Which shell runs the agent's commands. One answer for the whole daemon: the task
//! supervisor starts commands with it, and the `shell` tool and the system prompt tell
//! the model which one it is.
//!
//! - macOS: `/bin/zsh -lc` (`/bin/sh -c` when zsh is missing). Linux: `/bin/sh -c`.
//! - Windows: Git Bash when installed (`D1V_GIT_BASH` names it explicitly), else
//!   PowerShell 7 (`pwsh`), else Windows PowerShell 5.1, else `cmd.exe`. Git Bash comes
//!   first because models write POSIX shell best and the permission analyser parses
//!   POSIX shell: protected-path and delete checks keep working. WSL's
//!   `System32\bash.exe` is never used.

use std::path::{Path, PathBuf};

/// The language a shell speaks, which decides how a command line is passed to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    /// `sh`, `bash`, `zsh`: `<shell> -c <command>` (on Windows the command goes in a
    /// script file instead, since MSYS re-parses its command line).
    Posix,
    /// `pwsh` or `powershell.exe`: `-Command <command>`.
    PowerShell,
    /// `cmd.exe /d /s /c "<command>"`.
    Cmd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    pub kind: ShellKind,
    pub program: PathBuf,
    /// Arguments before the command (`-lc`, `-NoProfile …`, `/d /s /c`).
    pub args: Vec<String>,
    /// What the model is told, such as `zsh`, `Git Bash (bash)`, `PowerShell 7 (pwsh)`.
    pub label: String,
}

impl Shell {
    /// A POSIX shell with the given flags (tests use `/bin/sh -c`).
    pub fn posix(program: impl Into<PathBuf>, args: &[&str]) -> Self {
        let program = program.into();
        let label = program
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "sh".into());
        Self {
            kind: ShellKind::Posix,
            program,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            label,
        }
    }

    /// Guesses the kind from the program's file name.
    pub fn from_program(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        let program = program.into();
        let stem = program
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let kind = match stem.as_str() {
            "pwsh" | "powershell" => ShellKind::PowerShell,
            "cmd" => ShellKind::Cmd,
            _ => ShellKind::Posix,
        };
        Self {
            kind,
            program,
            args,
            label: stem,
        }
    }

    /// The shell of this machine, found once.
    pub fn system() -> &'static Shell {
        static SHELL: std::sync::OnceLock<Shell> = std::sync::OnceLock::new();
        SHELL.get_or_init(detect)
    }

    /// One sentence for the model: which shell runs its commands and how to write them.
    pub fn guidance(&self) -> String {
        match self.kind {
            ShellKind::Posix if cfg!(windows) => format!(
                "Commands run on Windows in {} (POSIX shell syntax; Windows paths work as C:/dir or /c/dir; `cmd //c` or `powershell -Command` reach Windows built-ins).",
                self.label
            ),
            ShellKind::Posix => format!("Commands run in {}.", self.label),
            ShellKind::PowerShell => format!(
                "Commands run on Windows in {}: write PowerShell, not bash (use `;` or a new line between statements, `$env:NAME` for variables, `Remove-Item`, `Get-ChildItem`); a native program's non-zero exit code is the command's exit code.",
                self.label
            ),
            ShellKind::Cmd => format!(
                "Commands run on Windows in {}: write cmd.exe syntax (`&&`, `%NAME%`, `dir`, `del`), not bash.",
                self.label
            ),
        }
    }
}

fn detect() -> Shell {
    if cfg!(windows) {
        detect_windows(&|name| std::env::var_os(name), &|path| path.is_file())
    } else if cfg!(target_os = "macos") && Path::new("/bin/zsh").exists() {
        Shell::posix("/bin/zsh", &["-lc"])
    } else {
        Shell::posix("/bin/sh", &["-c"])
    }
}

/// Windows choice, with the environment and file checks passed in for tests.
#[cfg_attr(not(windows), allow(dead_code))]
fn detect_windows(
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Shell {
    if let Some(bash) = git_bash(var, exists) {
        return Shell {
            kind: ShellKind::Posix,
            program: bash,
            args: Vec::new(),
            label: "Git Bash (bash)".into(),
        };
    }
    let powershell_args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
    ]
    .map(String::from)
    .to_vec();
    if let Some(pwsh) = find_on_path("pwsh.exe", var, exists).or_else(|| {
        var("ProgramFiles")
            .map(|dir| PathBuf::from(dir).join(r"PowerShell\7\pwsh.exe"))
            .filter(|path| exists(path))
    }) {
        return Shell {
            kind: ShellKind::PowerShell,
            program: pwsh,
            args: powershell_args,
            label: "PowerShell 7 (pwsh)".into(),
        };
    }
    let system = var("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if exists(&powershell) {
        return Shell {
            kind: ShellKind::PowerShell,
            program: powershell,
            args: powershell_args,
            label: "Windows PowerShell 5.1 (powershell.exe)".into(),
        };
    }
    let cmd = var("ComSpec")
        .map(PathBuf::from)
        .unwrap_or_else(|| system.join(r"System32\cmd.exe"));
    Shell {
        kind: ShellKind::Cmd,
        program: cmd,
        args: ["/d", "/s", "/c"].map(String::from).to_vec(),
        label: "cmd.exe".into(),
    }
}

/// `bin\bash.exe` of Git for Windows: `D1V_GIT_BASH`, then next to `git.exe` on
/// `PATH` (`<git>\cmd\git.exe` or `<git>\bin\git.exe`), then the default install
/// folders. `bin\bash.exe` sets up `PATH` for the MSYS tools; `usr\bin\bash.exe`
/// would not.
#[cfg_attr(not(windows), allow(dead_code))]
fn git_bash(
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(explicit) = var("D1V_GIT_BASH").filter(|value| !value.is_empty()) {
        let explicit = PathBuf::from(explicit);
        return exists(&explicit).then_some(explicit);
    }
    let from_git = find_on_path("git.exe", var, exists).and_then(|git| {
        let root = git.parent()?.parent()?.to_path_buf();
        Some(root.join(r"bin\bash.exe"))
    });
    let defaults = ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"]
        .iter()
        .filter_map(|name| var(name))
        .map(|dir| {
            let dir = PathBuf::from(dir);
            if dir.ends_with("Local") || dir.to_string_lossy().contains("AppData") {
                dir.join(r"Programs\Git\bin\bash.exe")
            } else {
                dir.join(r"Git\bin\bash.exe")
            }
        });
    from_git
        .into_iter()
        .chain(defaults)
        .find(|candidate| exists(candidate) && !is_wsl_launcher(candidate))
}

#[cfg_attr(not(windows), allow(dead_code))]
fn is_wsl_launcher(path: &Path) -> bool {
    let text = path.to_string_lossy().to_ascii_lowercase();
    text.contains(r"\system32\") || text.contains(r"\windowsapps\")
}

#[cfg_attr(not(windows), allow(dead_code))]
fn find_on_path(
    file: &str,
    var: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    exists: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let path = var("PATH").or_else(|| var("Path"))?;
    path.to_string_lossy()
        .split(';')
        .filter(|dir| !dir.trim().is_empty())
        .map(|dir| PathBuf::from(dir.trim().trim_matches('"')).join(file))
        .find(|candidate| exists(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    use std::collections::HashMap;

    #[cfg(windows)]
    fn pick(vars: &[(&str, &str)], files: &[&str]) -> Shell {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let files: Vec<String> = files.iter().map(|f| f.to_ascii_lowercase()).collect();
        detect_windows(&|name| vars.get(name).map(Into::into), &|path| {
            files.contains(&path.to_string_lossy().to_ascii_lowercase())
        })
    }

    #[cfg(windows)]
    #[test]
    fn windows_prefers_git_bash_then_pwsh_then_windows_powershell_then_cmd() {
        let root = [
            ("SystemRoot", r"C:\Windows"),
            ("ProgramFiles", r"C:\Program Files"),
        ];
        let ps51 = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        let pwsh = r"C:\Program Files\PowerShell\7\pwsh.exe";
        let bash = r"C:\Program Files\Git\bin\bash.exe";

        let shell = pick(&root, &[bash, pwsh, ps51]);
        assert_eq!(shell.kind, ShellKind::Posix);
        assert_eq!(shell.program, PathBuf::from(bash));

        let shell = pick(&root, &[pwsh, ps51]);
        assert_eq!(shell.kind, ShellKind::PowerShell);
        assert_eq!(shell.program, PathBuf::from(pwsh));
        assert_eq!(shell.args.last().map(String::as_str), Some("-Command"));

        let shell = pick(&root, &[ps51]);
        assert_eq!(shell.kind, ShellKind::PowerShell);
        assert!(shell.label.contains("5.1"));

        let shell = pick(&root, &[]);
        assert_eq!(shell.kind, ShellKind::Cmd);
        assert_eq!(shell.args, ["/d", "/s", "/c"]);
    }

    #[cfg(windows)]
    #[test]
    fn git_bash_is_found_next_to_git_on_path_but_never_wsl() {
        let vars = [
            ("SystemRoot", r"C:\Windows"),
            ("PATH", r"C:\Windows\System32;D:\Tools\Git\cmd"),
        ];
        let shell = pick(
            &vars,
            &[
                r"C:\Windows\System32\bash.exe",
                r"D:\Tools\Git\cmd\git.exe",
                r"D:\Tools\Git\bin\bash.exe",
            ],
        );
        assert_eq!(shell.program, PathBuf::from(r"D:\Tools\Git\bin\bash.exe"));

        let shell = pick(
            &[
                ("SystemRoot", r"C:\Windows"),
                ("PATH", r"C:\Windows\System32"),
            ],
            &[r"C:\Windows\System32\bash.exe"],
        );
        assert_eq!(shell.kind, ShellKind::Cmd);
    }

    #[test]
    fn the_guidance_names_the_shell() {
        let shell = Shell::from_program("/opt/x/pwsh", vec!["-Command".into()]);
        assert_eq!(shell.kind, ShellKind::PowerShell);
        assert!(shell.guidance().contains("PowerShell"));
        assert_eq!(Shell::posix("/bin/zsh", &["-lc"]).label, "zsh");
    }
}
