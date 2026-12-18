//! The permission engine: preset × tool × subject → allow, ask or deny.
//!
//! Rules (ARCHITECTURE rule 5 and the d1v-tools brief):
//!
//! - `ReadOnly`: reads allowed, every write denied, every shell command asked, no
//!   grants honoured.
//! - `Ask`: reads inside the working directory allowed, outside asked; file writes and
//!   shell commands asked; a matching grant turns an ask into an allow.
//! - `AcceptEdits`: like `Ask`, but file writes inside the working directory allowed.
//! - `FullAccess` ("Bypass Permissions"): everything allowed except what follows. It
//!   does not ask about what merely cannot be checked or lies outside the working
//!   directory: a command the parser cannot read (unless it names a delete or disk
//!   tool), a write, move or permission change outside the working directory, a
//!   single-file delete in a temporary directory.
//! - Under every preset: a file write or delete outside the working directory is asked
//!   at best (and only an exact-file grant can settle it); writes into `~/.ssh`,
//!   `~/.claude`, `~/.codex`, `~/.d1v` and the keychains are denied; a recursive
//!   delete of `~`, `~/Library`, `~/.ssh`, `~/.claude`, `~/.codex`, `~/.d1v`, `/`,
//!   anything above them, or anything outside the working directory is denied; a
//!   destructive command whose target cannot be known without running it is asked
//!   with no grant offered; reading a likely secret outside the working directory is
//!   asked regardless of grants.
//!
//! Evaluation reads the file system only to resolve symlinks and to tell a directory
//! from a file; it never changes anything.

use std::path::{Path, PathBuf};

use d1v_proto::{Grant, PermissionPreset};

use crate::{
    fsx,
    shell_parse::{self, Simple, Word},
};

/// What a tool is about to do.
#[derive(Debug, Clone, Copy)]
pub enum Action<'a> {
    Read(&'a Path),
    Write(&'a Path),
    Delete(&'a Path),
    /// `workdir` is where the command starts; it may differ from the session's `cwd`.
    Shell {
        command: &'a str,
        workdir: &'a Path,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub preset: PermissionPreset,
    /// The tool's name; grants match by category (`read`, `edit`, `shell`).
    pub tool: &'a str,
    pub action: Action<'a>,
    /// The session's working directory.
    pub cwd: &'a Path,
    pub home: &'a Path,
    /// Grants for this working directory (and session); others are ignored anyway.
    pub grants: &'a [Grant],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    /// Ask the user. `grant_pattern` is what an "always allow" answer would store,
    /// when one may be offered; `note` says why this one is special.
    Ask {
        grant_pattern: Option<String>,
        note: Option<String>,
    },
    Deny {
        reason: String,
    },
}

impl Verdict {
    fn ask(grant_pattern: Option<String>) -> Self {
        Self::Ask {
            grant_pattern,
            note: None,
        }
    }

    fn ask_because(note: impl Into<String>) -> Self {
        Self::Ask {
            grant_pattern: None,
            note: Some(note.into()),
        }
    }
}

/// Which grants apply to a tool: `read`, `glob` and `grep` share one; `write`, `edit`
/// and `apply_patch` share one.
pub fn category(tool: &str) -> &str {
    match tool {
        "read" | "glob" | "grep" => "read",
        "write" | "edit" | "apply_patch" | "patch" => "edit",
        "shell" | "bash" => "shell",
        other => other,
    }
}

/// Windows additions to the protected locations: the roots of the drives the home
/// folder and the working directory are on, the system folders, and the daemon's and
/// the credential stores' folders under `AppData`.
#[cfg(windows)]
fn windows_locations(
    home: &Path,
    cwd: &Path,
    mut protected: Vec<PathBuf>,
    mut write_protected: Vec<PathBuf>,
    mut secret_dirs: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    use std::path::Component;
    for path in [home, cwd] {
        if let Some(Component::Prefix(prefix)) = path.components().next() {
            let mut root = PathBuf::from(prefix.as_os_str());
            root.push(std::path::MAIN_SEPARATOR_STR);
            if !protected.contains(&root) {
                protected.push(root);
            }
        }
    }
    let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
    let windir = var("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    protected.push(windir.clone());
    write_protected.push(windir);
    for name in ["ProgramFiles", "ProgramFiles(x86)", "ProgramData"] {
        if let Some(dir) = var(name) {
            protected.push(PathBuf::from(&dir));
            write_protected.push(PathBuf::from(dir));
        }
    }
    let local = home.join(r"AppData\Local");
    let roaming = home.join(r"AppData\Roaming");
    protected.extend([home.join("AppData"), local.clone(), roaming.clone()]);
    write_protected.extend([
        local.join("ai.d1v"),
        local.join(r"Microsoft\Credentials"),
        roaming.join(r"Microsoft\Credentials"),
        roaming.join(r"Microsoft\Protect"),
    ]);
    secret_dirs.extend([
        local.join(r"Microsoft\Credentials"),
        roaming.join(r"Microsoft\Credentials"),
        roaming.join(r"Microsoft\Protect"),
        roaming.join("gh"),
        local.join(r"Google\Chrome\User Data"),
        local.join(r"Microsoft\Edge\User Data"),
    ]);
    (protected, write_protected, secret_dirs)
}

/// The grants that apply to `session_id` working in `cwd`.
pub fn relevant_grants(all: Vec<Grant>, session_id: &str, cwd: &Path) -> Vec<Grant> {
    let resolved = fsx::resolve(cwd, Path::new("/"));
    all.into_iter()
        .filter(|grant| {
            grant
                .session_id
                .as_deref()
                .is_none_or(|session| session == session_id)
        })
        .filter(|grant| {
            let grant_cwd = Path::new(&grant.cwd);
            grant_cwd == cwd || fsx::resolve(grant_cwd, Path::new("/")) == resolved
        })
        .collect()
}

pub fn evaluate(request: &Request<'_>) -> Verdict {
    let env = Env::new(request.cwd, request.home);
    match request.action {
        Action::Read(path) => read_verdict(request, &env, path),
        Action::Write(path) => write_verdict(request, &env, path, false),
        Action::Delete(path) => write_verdict(request, &env, path, true),
        Action::Shell { command, workdir } => shell_verdict(request, &env, command, workdir),
    }
}

/// Resolved locations the rules refer to.
struct Env {
    cwd: PathBuf,
    home: PathBuf,
    home_text: String,
    /// Recursive deletion of these, or of anything above them, is always refused.
    protected: Vec<PathBuf>,
    /// File writes into these from outside the working directory are refused.
    write_protected: Vec<PathBuf>,
    /// Locations a command may write to without that being "outside".
    temp: Vec<PathBuf>,
    /// Directories whose contents count as secrets.
    secret_dirs: Vec<PathBuf>,
}

impl Env {
    fn new(cwd: &Path, home: &Path) -> Self {
        let cwd = fsx::resolve(cwd, Path::new("/"));
        let home = fsx::resolve(home, Path::new("/"));
        let under = |relative: &str| home.join(relative);
        let protected = vec![
            home.clone(),
            under("Library"),
            under(".ssh"),
            under(".claude"),
            under(".codex"),
            under(".d1v"),
            PathBuf::from("/"),
        ];
        let write_protected = vec![
            under(".ssh"),
            under(".claude"),
            under(".codex"),
            under(".d1v"),
            under("Library/Keychains"),
            under("Library/Application Support/ai.d1v"),
            under(".gnupg"),
        ];
        let mut temp = vec![
            fsx::resolve(Path::new("/tmp"), Path::new("/")),
            fsx::resolve(&std::env::temp_dir(), Path::new("/")),
        ];
        temp.dedup();
        let secret_dirs = vec![
            under(".ssh"),
            under(".gnupg"),
            under(".aws"),
            under(".kube"),
            under(".config/gh"),
            under(".config/gcloud"),
            under(".docker"),
            under("Library/Keychains"),
            PathBuf::from("/Library/Keychains"),
        ];
        #[cfg(windows)]
        let (protected, write_protected, secret_dirs) =
            windows_locations(&home, &cwd, protected, write_protected, secret_dirs);
        Self {
            home_text: fsx::display(&home),
            cwd,
            home,
            protected,
            write_protected,
            temp,
            secret_dirs,
        }
    }

    fn resolve(&self, path: &Path, base: &Path) -> PathBuf {
        fsx::resolve(path, base)
    }

    fn inside_cwd(&self, path: &Path) -> bool {
        within(path, &self.cwd)
    }

    /// `path` is a protected root or above one.
    fn is_protected_root(&self, path: &Path) -> bool {
        self.protected.iter().any(|root| within(root, path))
    }

    fn is_write_protected(&self, path: &Path) -> bool {
        self.write_protected.iter().any(|root| within(path, root))
    }

    fn is_temp(&self, path: &Path) -> bool {
        self.temp.iter().any(|root| within(path, root))
    }

    fn looks_secret(&self, path: &Path) -> bool {
        if self.secret_dirs.iter().any(|dir| within(path, dir)) {
            return true;
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if name == ".env" {
            return true;
        }
        if let Some(rest) = name.strip_prefix(".env.") {
            return !matches!(rest, "example" | "sample" | "template" | "dist");
        }
        let exact = [
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            "credentials",
            "credentials.json",
            "id_rsa",
            "id_dsa",
            "id_ecdsa",
            "id_ed25519",
        ];
        if exact.contains(&name.as_str()) {
            return true;
        }
        let suffixes = [
            ".pem",
            ".key",
            ".p12",
            ".pfx",
            ".keychain",
            ".keychain-db",
            ".mobileprovision",
        ];
        suffixes.iter().any(|suffix| name.ends_with(suffix))
    }
}

/// `path` is `root` or below it. Case-insensitive on macOS and Windows, whose file
/// systems usually are.
pub fn within(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    for root_component in root.components() {
        match path_components.next() {
            Some(component) if same_name(component.as_os_str(), root_component.as_os_str()) => {}
            _ => return false,
        }
    }
    true
}

fn same_name(left: &std::ffi::OsStr, right: &std::ffi::OsStr) -> bool {
    if cfg!(target_os = "macos") || cfg!(windows) {
        left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

/// Wildcard match: `*` is any run of characters, `?` one character. A pattern ending
/// in ` *` also matches the text without that tail (`npm run *` matches `npm run`), and
/// one ending in `/*` also matches the directory itself.
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    if let Some(base) = pattern.strip_suffix(" *")
        && !base.contains(['*', '?'])
        && text == base
    {
        return true;
    }
    if let Some(base) = pattern.strip_suffix("/*")
        && !base.contains(['*', '?'])
        && text == base
    {
        return true;
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0, 0);
    let (mut star, mut mark) = (None, 0);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some(p);
            mark = t;
            p += 1;
        } else if let Some(position) = star {
            p = position + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == '*' {
        p += 1;
    }
    p == pattern.len()
}

fn has_wildcard(text: &str) -> bool {
    text.contains(['*', '?'])
}

fn grants_for<'a>(request: &'a Request<'_>) -> impl Iterator<Item = &'a Grant> {
    let wanted = category(request.tool);
    request
        .grants
        .iter()
        .filter(move |grant| category(&grant.tool) == wanted)
}

fn read_verdict(request: &Request<'_>, env: &Env, path: &Path) -> Verdict {
    let path = env.resolve(path, &env.cwd);
    let inside = env.inside_cwd(&path);
    if !inside && env.looks_secret(&path) {
        return Verdict::ask_because(format!(
            "{} may hold secrets and is outside the working directory",
            fsx::display(&path)
        ));
    }
    if inside {
        return Verdict::Allow;
    }
    match request.preset {
        PermissionPreset::ReadOnly | PermissionPreset::FullAccess => Verdict::Allow,
        PermissionPreset::Ask | PermissionPreset::AcceptEdits => {
            let text = fsx::display(&path);
            if grants_for(request).any(|grant| wildcard_match(&grant.pattern, &text)) {
                return Verdict::Allow;
            }
            let dir = if path.is_dir() {
                path.clone()
            } else {
                path.parent().map(Path::to_path_buf).unwrap_or(path.clone())
            };
            let dir_text = fsx::display(&dir);
            let pattern = (!has_wildcard(&dir_text) && dir != Path::new("/"))
                .then(|| format!("{}/*", dir_text.trim_end_matches('/')));
            Verdict::ask(pattern)
        }
    }
}

fn write_verdict(request: &Request<'_>, env: &Env, path: &Path, delete: bool) -> Verdict {
    let path = env.resolve(path, &env.cwd);
    let text = fsx::display(&path);
    // Windows maps these names to devices in every folder: writing `con.txt` would
    // print to a console, `nul` would swallow the content.
    #[cfg(windows)]
    if path
        .file_name()
        .is_some_and(|name| fsx::windows::is_reserved_name(&name.to_string_lossy()))
    {
        return Verdict::Deny {
            reason: format!("{text} is a reserved device name on Windows"),
        };
    }
    if delete && env.is_protected_root(&path) {
        return Verdict::Deny {
            reason: format!("{text} is a protected location and is never deleted"),
        };
    }
    let inside = env.inside_cwd(&path);
    if !inside && env.is_write_protected(&path) {
        return Verdict::Deny {
            reason: format!("{text} is in a protected location"),
        };
    }
    if request.preset == PermissionPreset::ReadOnly {
        return Verdict::Deny {
            reason: "the session is read-only".into(),
        };
    }
    let exact = (!has_wildcard(&text)).then(|| text.clone());
    if inside {
        return match request.preset {
            PermissionPreset::AcceptEdits | PermissionPreset::FullAccess => Verdict::Allow,
            _ => {
                if grants_for(request).any(|grant| wildcard_match(&grant.pattern, &text)) {
                    Verdict::Allow
                } else {
                    Verdict::ask(exact)
                }
            }
        };
    }
    if request.preset == PermissionPreset::FullAccess && !delete {
        return Verdict::Allow;
    }
    // Outside the working directory only a grant for exactly this file counts.
    if grants_for(request).any(|grant| !has_wildcard(&grant.pattern) && grant.pattern == text) {
        return Verdict::Allow;
    }
    Verdict::Ask {
        grant_pattern: exact,
        note: Some(format!(
            "{} {text}, outside the working directory",
            if delete { "deletes" } else { "writes" }
        )),
    }
}

fn shell_verdict(request: &Request<'_>, env: &Env, command: &str, workdir: &Path) -> Verdict {
    let workdir = env.resolve(workdir, &env.cwd);
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut analysis = analyze_shell(command, &workdir, env);
    // Windows without Git Bash: the command is PowerShell or cmd, which the POSIX
    // analysis cannot read, so it never counts as checked.
    #[cfg(windows)]
    if d1v_core::Shell::system().kind != d1v_core::ShellKind::Posix {
        analysis.simple = false;
        analysis.uncertain.push(format!(
            "{} commands cannot be checked",
            d1v_core::Shell::system().label
        ));
    }
    if let Some(reason) = analysis.deny.first() {
        return Verdict::Deny {
            reason: reason.clone(),
        };
    }
    let mut notes = analysis.ask.clone();
    if request.preset != PermissionPreset::FullAccess {
        notes.extend(analysis.uncertain.iter().cloned());
    }
    if !env.inside_cwd(&workdir) && request.preset != PermissionPreset::FullAccess {
        notes.push(format!(
            "runs in {}, outside the working directory",
            fsx::display(&workdir)
        ));
    }
    if !notes.is_empty() {
        return Verdict::ask_because(notes.join("; "));
    }
    match request.preset {
        PermissionPreset::FullAccess => Verdict::Allow,
        PermissionPreset::ReadOnly => Verdict::ask(None),
        PermissionPreset::Ask | PermissionPreset::AcceptEdits => {
            let text = command.trim();
            if analysis.simple
                && !analysis.destructive
                && grants_for(request).any(|grant| wildcard_match(&grant.pattern, text))
            {
                return Verdict::Allow;
            }
            Verdict::ask(analysis.grant_pattern)
        }
    }
}

/// What a command line would do, as far as can be told without running it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellAnalysis {
    /// Reasons to refuse outright.
    pub deny: Vec<String>,
    /// Reasons to ask even under `FullAccess`.
    pub ask: Vec<String>,
    /// Reasons to ask under every preset but `FullAccess`: the command cannot be fully
    /// checked, or reaches outside the working directory, without being destructive.
    pub uncertain: Vec<String>,
    /// One command with no operators, redirects or substitutions.
    pub simple: bool,
    /// Deletes, moves or rewrites things: never offered a grant.
    pub destructive: bool,
    /// The command-prefix grant an "always allow" may store.
    pub grant_pattern: Option<String>,
}

/// Analyses `command` as started in `workdir`, against the session's `cwd`.
pub fn analyze(command: &str, workdir: &Path, cwd: &Path, home: &Path) -> ShellAnalysis {
    let env = Env::new(cwd, home);
    analyze_shell(command, &env.resolve(workdir, &env.cwd), &env)
}

fn analyze_shell(command: &str, workdir: &Path, env: &Env) -> ShellAnalysis {
    let mut analyzer = Analyzer {
        env,
        out: ShellAnalysis::default(),
        depth: 0,
    };
    let parsed = analyzer.script(command, Some(workdir.to_path_buf()));
    if let Some(parsed) = parsed
        && parsed.is_simple()
        && !analyzer.out.destructive
        && analyzer.out.deny.is_empty()
        && analyzer.out.ask.is_empty()
    {
        analyzer.out.simple = true;
        analyzer.out.grant_pattern = grant_prefix(&parsed.commands[0]);
    }
    analyzer.out
}

/// Programs whose second word is a subcommand worth keeping in a grant (OC's
/// `TWO_WORD`, plus the JavaScript and Python package managers).
const TWO_WORD: &[&str] = &[
    "bazel",
    "brew",
    "bun",
    "cargo",
    "cdk",
    "cf",
    "cmake",
    "composer",
    "consul",
    "crictl",
    "d1v",
    "deno",
    "docker",
    "eksctl",
    "firebase",
    "flyctl",
    "gh",
    "git",
    "go",
    "gradle",
    "helm",
    "heroku",
    "hugo",
    "ip",
    "kind",
    "kubectl",
    "kustomize",
    "make",
    "mc",
    "npm",
    "pnpm",
    "yarn",
    "pip",
    "pip3",
    "poetry",
    "uv",
    "rustup",
    "swift",
    "xcrun",
    "pod",
    "terraform",
    "vercel",
    "wrangler",
];

/// Programs for which no grant is offered: they run arbitrary other commands.
const NO_GRANT: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "fish",
    "eval",
    "exec",
    "source",
    ".",
    "sudo",
    "doas",
    "su",
    "env",
    "xargs",
    "nohup",
    "command",
    "builtin",
    "time",
    "nice",
    "timeout",
    "osascript",
    "open",
    "curl",
    "wget",
    "ssh",
    "scp",
    "rsync",
];

/// Interpreters that run inline code with `-c` / `-e`.
const INLINE_CODE: &[&str] = &[
    "python", "python3", "node", "ruby", "perl", "php", "deno", "bun", "lua", "swift",
];

fn grant_prefix(command: &Simple) -> Option<String> {
    let values: Option<Vec<&str>> = command
        .words
        .iter()
        .map(|word| word.value.as_deref())
        .collect();
    let values = values?;
    let first = *values.first()?;
    if is_assignment(first) {
        return None;
    }
    let base = basename(first);
    if NO_GRANT.contains(&base) || has_wildcard(first) {
        return None;
    }
    if INLINE_CODE.contains(&base)
        && values[1..]
            .iter()
            .any(|arg| matches!(*arg, "-c" | "-e" | "--eval" | "-p" | "--print"))
    {
        return None;
    }
    let mut prefix = first.to_string();
    if TWO_WORD.contains(&base)
        && let Some(second) = values.get(1)
        && !second.starts_with('-')
        && !has_wildcard(second)
    {
        prefix.push(' ');
        prefix.push_str(second);
    }
    Some(format!("{prefix} *"))
}

fn basename(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

fn is_assignment(text: &str) -> bool {
    let Some((name, _)) = text.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

struct Analyzer<'a> {
    env: &'a Env,
    out: ShellAnalysis,
    depth: usize,
}

const DELETE_VERBS: &[&str] = &["rm", "rmdir", "unlink", "trash", "shred", "srm"];

impl Analyzer<'_> {
    fn deny(&mut self, reason: String) {
        self.out.destructive = true;
        self.out.deny.push(reason);
    }

    fn ask(&mut self, reason: String) {
        self.out.ask.push(reason);
    }

    /// Like `ask`, but `FullAccess` goes ahead without asking.
    fn uncertain(&mut self, reason: String) {
        self.out.uncertain.push(reason);
    }

    /// A script that cannot be read at all. It is only `uncertain` when nothing in it
    /// names a tool that deletes or erases.
    fn unreadable(&mut self, script: &str, reason: String) {
        let risky = script
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .any(|word| {
                DELETE_VERBS.contains(&word)
                    || matches!(
                        word,
                        "dd" | "mkfs" | "newfs" | "fdisk" | "diskutil" | "format"
                    )
                    || word.starts_with("mkfs.")
                    || word.starts_with("newfs_")
            });
        if risky {
            self.out.destructive = true;
            self.ask(reason);
        } else {
            self.uncertain(reason);
        }
    }

    /// Checks a whole script; returns the parse for the caller to inspect.
    fn script(&mut self, script: &str, cwd: Option<PathBuf>) -> Option<shell_parse::Parsed> {
        if self.depth > 8 {
            self.unreadable(script, "the command nests too deeply to check".into());
            return None;
        }
        self.depth += 1;
        let parsed = match shell_parse::parse(script, &self.env.home_text) {
            Ok(parsed) => parsed,
            Err(error) => {
                self.unreadable(
                    script,
                    format!("the command could not be checked ({error})"),
                );
                self.depth -= 1;
                return None;
            }
        };
        let mut cwd = cwd;
        for command in &parsed.commands {
            cwd = self.simple(command, cwd);
        }
        self.depth -= 1;
        Some(parsed)
    }

    /// Checks one simple command; returns the working directory after it.
    fn simple(&mut self, command: &Simple, cwd: Option<PathBuf>) -> Option<PathBuf> {
        for word in command
            .words
            .iter()
            .chain(command.redirects.iter().filter_map(|r| r.target.as_ref()))
        {
            for inner in &word.substitutions {
                self.script(inner, cwd.clone());
            }
        }
        for redirect in &command.redirects {
            if redirect.writes_file()
                && let Some(target) = &redirect.target
            {
                self.write_target(target, cwd.as_deref());
            }
        }

        let words: Vec<&Word> = command
            .words
            .iter()
            .filter(|word| !matches!(word.raw.as_str(), "{" | "}" | "!"))
            .collect();
        let mut index = 0;
        let mut from_input = false;
        // Assignments and wrappers in front of the real program.
        while let Some(word) = words.get(index) {
            let raw_assignment = is_assignment(&word.raw);
            if raw_assignment {
                index += 1;
                continue;
            }
            let Some(value) = word.value.as_deref() else {
                break;
            };
            match basename(value) {
                "sudo" | "doas" => {
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if option == "--" {
                            index += 1;
                            break;
                        }
                        if !option.starts_with('-') {
                            break;
                        }
                        index += if matches!(
                            option,
                            "-u" | "-g" | "-C" | "-D" | "-h" | "-p" | "-r" | "-t" | "-U" | "-T"
                        ) {
                            2
                        } else {
                            1
                        };
                    }
                }
                "env" => {
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if option == "--" {
                            index += 1;
                            break;
                        } else if matches!(option, "-u" | "-C" | "-P") {
                            index += 2;
                        } else if option == "-S" || option.starts_with("--split-string") {
                            self.uncertain(
                                "env -S runs a command line that could not be checked".into(),
                            );
                            return cwd;
                        } else if option.starts_with('-') || is_assignment(option) {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                }
                "command" | "builtin" | "exec" | "nohup" | "noglob" | "time" | "caffeinate"
                | "stdbuf" => {
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if !option.starts_with('-') {
                            break;
                        }
                        index += if matches!(option, "-t" | "-w") { 2 } else { 1 };
                    }
                }
                "nice" => {
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if option == "-n" {
                            index += 2;
                        } else if option.starts_with('-') {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                }
                "timeout" | "gtimeout" => {
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if matches!(option, "-s" | "-k" | "--signal" | "--kill-after") {
                            index += 2;
                        } else if option.starts_with('-') {
                            index += 1;
                        } else {
                            break;
                        }
                    }
                    index += 1; // the duration
                }
                "xargs" => {
                    from_input = true;
                    index += 1;
                    while let Some(option) = words.get(index).and_then(|w| w.value.as_deref()) {
                        if !option.starts_with('-') {
                            break;
                        }
                        index += if matches!(
                            option,
                            "-n" | "-I"
                                | "-L"
                                | "-P"
                                | "-d"
                                | "-E"
                                | "-s"
                                | "-a"
                                | "-J"
                                | "-R"
                                | "-S"
                        ) {
                            2
                        } else {
                            1
                        };
                    }
                }
                _ => break,
            }
        }
        let Some(program_word) = words.get(index) else {
            return cwd;
        };
        let args: Vec<&Word> = words[index + 1..].to_vec();
        let Some(program) = program_word.value.as_deref() else {
            self.out.destructive = true;
            self.ask(format!(
                "the program to run is computed at run time ({})",
                program_word.raw
            ));
            return cwd;
        };
        let program = basename(program).to_string();
        match program.as_str() {
            "cd" | "pushd" => {
                let target = args.iter().find(|word| {
                    !word
                        .value
                        .as_deref()
                        .is_some_and(|value| value.starts_with('-') && value.len() > 1)
                });
                return match target {
                    None => Some(self.env.home.clone()),
                    Some(word) => match (&word.value, &cwd) {
                        (Some(value), _) if value == "-" => None,
                        (Some(value), Some(base)) => Some(self.env.resolve(Path::new(value), base)),
                        (Some(value), None) if value.starts_with('/') => {
                            Some(self.env.resolve(Path::new(value), Path::new("/")))
                        }
                        _ => None,
                    },
                };
            }
            "popd" => return None,
            "rm" | "rmdir" | "unlink" | "trash" | "shred" | "srm" => {
                self.out.destructive = true;
                let mut recursive = matches!(program.as_str(), "rmdir" | "trash");
                let mut targets = Vec::new();
                let mut options_done = false;
                for word in &args {
                    match word.value.as_deref() {
                        Some("--") if !options_done => options_done = true,
                        Some(option)
                            if !options_done && option.starts_with('-') && option.len() > 1 =>
                        {
                            if option == "--recursive"
                                || (!option.starts_with("--") && option.contains(['r', 'R']))
                            {
                                recursive = true;
                            }
                        }
                        _ => targets.push(*word),
                    }
                }
                if from_input {
                    self.ask(format!(
                        "{program} deletes paths read from its input, which cannot be checked"
                    ));
                }
                for target in targets {
                    self.delete_target(target, recursive, cwd.as_deref());
                }
            }
            "find" => self.find(&args, cwd.as_deref()),
            "git" => self.git(&args, cwd.as_deref()),
            "mv" => self.mv(&args, cwd.as_deref()),
            "dd" => {
                self.out.destructive = true;
                for word in &args {
                    if let Some(value) = word.value.as_deref()
                        && let Some(target) = value.strip_prefix("of=")
                    {
                        let target_word = Word {
                            raw: target.to_string(),
                            value: Some(target.to_string()),
                            glob_at: None,
                            substitutions: Vec::new(),
                        };
                        self.write_target(&target_word, cwd.as_deref());
                    } else if word.value.is_none() && word.raw.starts_with("of=") {
                        self.ask(format!(
                            "dd writes to a path computed at run time ({})",
                            word.raw
                        ));
                    }
                }
            }
            "chmod" | "chown" | "chgrp" => {
                let recursive = args.iter().any(|word| {
                    word.value
                        .as_deref()
                        .is_some_and(|v| v.starts_with('-') && v.contains('R'))
                });
                if recursive {
                    self.out.destructive = true;
                    for word in args
                        .iter()
                        .skip_while(|w| w.value.as_deref().is_some_and(|v| v.starts_with('-')))
                        .skip(1)
                    {
                        self.modify_target(word, cwd.as_deref());
                    }
                }
            }
            "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish" => {
                let mut iter = args.iter();
                while let Some(word) = iter.next() {
                    let Some(value) = word.value.as_deref() else {
                        break;
                    };
                    if value.starts_with('-') && !value.starts_with("--") && value.contains('c') {
                        if let Some(script) = iter.next() {
                            match &script.value {
                                Some(text) => {
                                    self.script(text, cwd.clone());
                                }
                                None => {
                                    self.out.destructive = true;
                                    self.ask(format!(
                                        "{program} runs a script computed at run time"
                                    ));
                                }
                            }
                        }
                        break;
                    }
                    if !value.starts_with('-') {
                        break;
                    }
                }
            }
            "eval" => {
                let parts: Option<Vec<&str>> =
                    args.iter().map(|word| word.value.as_deref()).collect();
                match parts {
                    Some(parts) => {
                        self.script(&parts.join(" "), cwd.clone());
                    }
                    None => {
                        self.out.destructive = true;
                        self.ask("eval runs a command computed at run time".into());
                    }
                }
            }
            "mkfs" | "newfs" | "fdisk" | "diskutil" | "format" => {
                self.out.destructive = true;
                self.ask(format!("{program} can erase disks"));
            }
            other if other.starts_with("mkfs.") || other.starts_with("newfs_") => {
                self.out.destructive = true;
                self.ask(format!("{program} can erase disks"));
            }
            "kill" | "killall" | "pkill" | "truncate" | "launchctl" | "defaults" | "crontab"
            | "chflags" | "ln" => {
                self.out.destructive = true;
            }
            _ => {
                if from_input && DELETE_VERBS.contains(&program.as_str()) {
                    self.out.destructive = true;
                }
            }
        }
        cwd
    }

    fn find(&mut self, args: &[&Word], cwd: Option<&Path>) {
        let mut index = 0;
        while let Some(value) = args.get(index).and_then(|w| w.value.as_deref()) {
            match value {
                "-H" | "-L" | "-P" | "-E" | "-X" | "-d" | "-s" | "-x" => index += 1,
                "-f" => index += 2,
                _ => break,
            }
        }
        let is_expression = |word: &Word| {
            word.value.as_deref().is_some_and(|value| {
                value.starts_with('-') || matches!(value, "(" | ")" | "!" | ",")
            })
        };
        let mut starts = Vec::new();
        while let Some(word) = args.get(index) {
            if is_expression(word) {
                break;
            }
            starts.push(*word);
            index += 1;
        }
        let expressions = &args[index.min(args.len())..];
        let mut deletes = false;
        for (position, word) in expressions.iter().enumerate() {
            match word.value.as_deref() {
                Some("-delete") => deletes = true,
                Some("-exec" | "-execdir" | "-ok" | "-okdir") => {
                    if let Some(next) = expressions.get(position + 1) {
                        match next.value.as_deref() {
                            Some(program) if DELETE_VERBS.contains(&basename(program)) => {
                                deletes = true
                            }
                            Some(program) if matches!(basename(program), "sh" | "bash" | "zsh") => {
                                self.out.destructive = true;
                                self.ask("find runs a shell for every match".into());
                            }
                            None => {
                                self.out.destructive = true;
                                self.ask("find runs a program computed at run time".into());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        if !deletes {
            return;
        }
        self.out.destructive = true;
        let mut selective = false;
        let mut skip = false;
        for word in expressions {
            if skip {
                skip = false;
                continue;
            }
            match word.value.as_deref() {
                Some("-delete" | "-depth" | "-print" | "-xdev" | "-mount" | "-d" | "-x") => {}
                Some("-maxdepth" | "-mindepth") => skip = true,
                _ => selective = true,
            }
        }
        if starts.is_empty() {
            let here = Word {
                raw: ".".into(),
                value: Some(".".into()),
                glob_at: None,
                substitutions: Vec::new(),
            };
            self.delete_target_with(&here, true, selective, cwd);
        } else {
            for start in starts {
                self.delete_target_with(start, true, selective, cwd);
            }
        }
    }

    fn git(&mut self, args: &[&Word], cwd: Option<&Path>) {
        let mut git_cwd = cwd.map(Path::to_path_buf);
        let mut index = 0;
        while let Some(word) = args.get(index) {
            let Some(value) = word.value.as_deref() else {
                self.uncertain(format!("git option computed at run time ({})", word.raw));
                return;
            };
            match value {
                "-C" => {
                    git_cwd = match (
                        args.get(index + 1).and_then(|w| w.value.as_deref()),
                        &git_cwd,
                    ) {
                        (Some(dir), Some(base)) => Some(self.env.resolve(Path::new(dir), base)),
                        (Some(dir), None) if dir.starts_with('/') => {
                            Some(self.env.resolve(Path::new(dir), Path::new("/")))
                        }
                        _ => None,
                    };
                    index += 2;
                }
                "-c" => index += 2,
                option if option.starts_with('-') => index += 1,
                _ => break,
            }
        }
        let Some(subcommand) = args.get(index).and_then(|w| w.value.as_deref()) else {
            return;
        };
        let rest = &args[index + 1..];
        let flags: Vec<&str> = rest.iter().filter_map(|w| w.value.as_deref()).collect();
        match subcommand {
            "clean" => {
                let dry_run = flags.iter().any(|flag| {
                    *flag == "--dry-run"
                        || (flag.starts_with('-') && !flag.starts_with("--") && flag.contains('n'))
                });
                if dry_run {
                    return;
                }
                self.out.destructive = true;
                let mut pathspecs = Vec::new();
                let mut skip_next = false;
                for word in rest {
                    if skip_next {
                        skip_next = false;
                        continue;
                    }
                    match word.value.as_deref() {
                        Some("-e" | "--exclude") => skip_next = true,
                        Some(flag) if flag.starts_with('-') => {}
                        _ => pathspecs.push(*word),
                    }
                }
                let Some(base) = git_cwd else {
                    self.ask("git clean runs in a directory that cannot be determined".into());
                    return;
                };
                let roots: Vec<Option<PathBuf>> = if pathspecs.is_empty() {
                    vec![Some(base.clone())]
                } else {
                    pathspecs
                        .iter()
                        .map(|word| {
                            word.value
                                .as_deref()
                                .filter(|_| word.glob_at.is_none())
                                .map(|value| self.env.resolve(Path::new(value), &base))
                        })
                        .collect()
                };
                for root in roots {
                    match root {
                        None => self.ask("git clean pathspec computed at run time".into()),
                        Some(root) => {
                            if self.env.is_protected_root(&root) {
                                self.deny(format!(
                                    "git clean would delete files in {}, a protected location",
                                    fsx::display(&root)
                                ));
                            } else if !self.env.inside_cwd(&root) {
                                self.deny(format!(
                                    "git clean would delete files in {}, outside the working directory",
                                    fsx::display(&root)
                                ));
                            }
                        }
                    }
                }
            }
            "reset" if flags.contains(&"--hard") => self.out.destructive = true,
            "push" if flags.iter().any(|f| f.starts_with("--force") || *f == "-f") => {
                self.out.destructive = true
            }
            "filter-branch" | "rm" | "mv" | "stash" | "rebase" => self.out.destructive = true,
            "checkout" | "restore" | "gc" | "prune" | "branch" | "tag" | "worktree"
                if flags.iter().any(|f| {
                    matches!(*f, "--" | "." | "-D" | "-d" | "--delete" | "-f" | "--force")
                }) =>
            {
                self.out.destructive = true
            }
            _ => {}
        }
    }

    fn mv(&mut self, args: &[&Word], cwd: Option<&Path>) {
        self.out.destructive = true;
        let mut operands = Vec::new();
        let mut target_dir = None;
        let mut options_done = false;
        let mut iter = args.iter();
        while let Some(word) = iter.next() {
            match word.value.as_deref() {
                Some("--") if !options_done => options_done = true,
                Some("-t") if !options_done => target_dir = iter.next().copied(),
                Some(option) if !options_done && option.starts_with('-') && option.len() > 1 => {}
                _ => operands.push(*word),
            }
        }
        let (sources, destination) = match target_dir {
            Some(dir) => (operands.as_slice(), Some(dir)),
            None => match operands.split_last() {
                Some((last, rest)) => (rest, Some(*last)),
                None => (&[][..], None),
            },
        };
        for source in sources {
            self.modify_target(source, cwd);
        }
        if let Some(destination) = destination {
            self.write_target(destination, cwd);
        }
    }

    /// The resolved path of `word`, or the reason it cannot be known.
    fn resolve_word(&self, word: &Word, cwd: Option<&Path>) -> Result<PathBuf, String> {
        let Some(value) = word.value.as_deref() else {
            return Err(format!("its target is computed at run time ({})", word.raw));
        };
        if value.is_empty() {
            return Err("its target is an empty string".into());
        }
        // Git Bash spells `C:\dir` as `/c/dir`.
        #[cfg(windows)]
        let translated = fsx::windows::from_shell_path(value);
        #[cfg(windows)]
        let path = translated.as_path();
        #[cfg(not(windows))]
        let path = Path::new(value);
        match cwd {
            Some(base) => Ok(self.env.resolve(path, base)),
            None if path.is_absolute() => Ok(self.env.resolve(path, Path::new("/"))),
            None => Err(format!(
                "its target {value} is relative to a directory that cannot be determined"
            )),
        }
    }

    fn delete_target(&mut self, word: &Word, recursive: bool, cwd: Option<&Path>) {
        self.delete_target_with(word, recursive, false, cwd);
    }

    /// `selective`: only some entries under the target go (a filtered `find`), so
    /// naming the working directory itself is not a whole-directory delete.
    fn delete_target_with(
        &mut self,
        word: &Word,
        recursive: bool,
        selective: bool,
        cwd: Option<&Path>,
    ) {
        let verb = if recursive {
            "recursively deletes"
        } else {
            "deletes"
        };
        if let (Some(value), Some(glob_at)) = (word.value.as_deref(), word.glob_at) {
            let prefix = &value[..glob_at];
            let dir = match prefix.rfind('/') {
                Some(0) => "/",
                Some(slash) => &prefix[..slash],
                None => ".",
            };
            let dir_word = Word {
                raw: dir.to_string(),
                value: Some(dir.to_string()),
                glob_at: None,
                substitutions: Vec::new(),
            };
            let dir = match self.resolve_word(&dir_word, cwd) {
                Ok(dir) => dir,
                Err(reason) => {
                    self.ask(format!("the command {verb} {}: {reason}", word.raw));
                    return;
                }
            };
            let shown = fsx::display(&dir);
            if self.env.is_protected_root(&dir) {
                self.deny(format!(
                    "the command {verb} everything matching {} in {shown}, a protected location",
                    word.raw
                ));
            } else if !self.env.inside_cwd(&dir) {
                if recursive {
                    self.deny(format!(
                        "the command {verb} {} in {shown}, outside the working directory",
                        word.raw
                    ));
                } else {
                    self.ask(format!(
                        "the command {verb} {} in {shown}, outside the working directory",
                        word.raw
                    ));
                }
            } else if dir == self.env.cwd && !selective {
                self.ask(format!(
                    "the command {verb} {} at the top of the working directory",
                    word.raw
                ));
            }
            return;
        }
        let path = match self.resolve_word(word, cwd) {
            Ok(path) => path,
            Err(reason) => {
                self.ask(format!(
                    "the command {verb} a path that cannot be checked: {reason}"
                ));
                return;
            }
        };
        let shown = fsx::display(&path);
        if self.env.is_protected_root(&path) {
            self.deny(format!("the command {verb} {shown}, a protected location"));
        } else if !self.env.inside_cwd(&path) {
            if recursive {
                self.deny(format!(
                    "the command {verb} {shown}, outside the working directory"
                ));
            } else if self.env.is_temp(&path) {
                self.uncertain(format!(
                    "the command {verb} {shown}, outside the working directory"
                ));
            } else {
                self.ask(format!(
                    "the command {verb} {shown}, outside the working directory"
                ));
            }
        } else if path == self.env.cwd && !selective {
            self.ask(format!(
                "the command {verb} the whole working directory {shown}"
            ));
        }
    }

    /// A path that is moved away or changed in place (mv source, chmod -R target).
    fn modify_target(&mut self, word: &Word, cwd: Option<&Path>) {
        let path = match self.resolve_word(word, cwd) {
            Ok(path) => path,
            Err(reason) => {
                self.ask(format!(
                    "the command changes a path that cannot be checked: {reason}"
                ));
                return;
            }
        };
        let shown = fsx::display(&path);
        if self.env.is_protected_root(&path) {
            self.deny(format!(
                "the command moves or changes {shown}, a protected location"
            ));
        } else if !self.env.inside_cwd(&path) && !self.env.is_temp(&path) {
            self.uncertain(format!(
                "the command moves or changes {shown}, outside the working directory"
            ));
        }
    }

    /// A file the command writes (redirect, dd of=, mv destination).
    fn write_target(&mut self, word: &Word, cwd: Option<&Path>) {
        if let Some(value) = word.value.as_deref()
            && (matches!(
                value,
                "/dev/null" | "/dev/stdout" | "/dev/stderr" | "/dev/tty"
            ) || value.starts_with("/dev/fd/"))
        {
            return;
        }
        let path = match self.resolve_word(word, cwd) {
            Ok(path) => path,
            Err(reason) => {
                self.uncertain(format!(
                    "the command writes to a path that cannot be checked: {reason}"
                ));
                return;
            }
        };
        let shown = fsx::display(&path);
        if self.env.is_write_protected(&path) && !self.env.inside_cwd(&path) {
            self.deny(format!(
                "the command writes to {shown}, a protected location"
            ));
        } else if path.starts_with("/dev") {
            // A raw device: overwriting one erases it.
            self.out.destructive = true;
            self.ask(format!("the command writes to the device {shown}"));
        } else if !self.env.inside_cwd(&path) && !self.env.is_temp(&path) {
            self.uncertain(format!(
                "the command writes to {shown}, outside the working directory"
            ));
        }
    }
}

// The rules for Unix paths (`/`, `~/Library`, `/dev`); Windows has its own below.
#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests;
