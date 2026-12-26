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
//!   tool), a program, script or moved path that is known only at run time (with the
//!   same exception), a write, move or permission change outside the working directory,
//!   a delete below a temporary directory.
//! - Under every preset: a file write or delete outside the working directory is asked
//!   at best (and only an exact-file grant can settle it); writes into `~/.ssh`,
//!   `~/.claude`, `~/.codex`, `~/.d1v` and the keychains are denied; a recursive
//!   delete of `~`, `~/Library`, `~/.ssh`, `~/.claude`, `~/.codex`, `~/.d1v`, `/`,
//!   anything above them, or anything outside the working directory (but for folders
//!   below a temporary directory, which are asked) is denied; a
//!   destructive command whose target cannot be known without running it is asked
//!   with no grant offered; reading a likely secret outside the working directory is
//!   asked regardless of grants.
//! - A call of an MCP tool: denied under `ReadOnly`, allowed under `FullAccess`, else
//!   asked unless granted for exactly this tool of this server definition.
//!
//! Evaluation reads the file system only to resolve symlinks and to tell a directory
//! from a file; it never changes anything.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use d1v_proto::{Grant, PermissionPreset};

use crate::{
    fsx,
    shell_parse::{self, Parsed, Simple, Word},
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
    /// A call of an MCP server's tool. `definition` identifies the server's definition:
    /// a grant counts only for the definition it was given for.
    Mcp {
        definition: &'a str,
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
    // `%LOCALAPPDATA%` and `%APPDATA%` may be redirected away from the home folder;
    // both spellings count.
    let mut locals = vec![local.clone()];
    let mut roamings = vec![roaming.clone()];
    if let Some(dir) = var("LOCALAPPDATA").map(|dir| fsx::resolve(Path::new(&dir), Path::new("/")))
        && !locals
            .iter()
            .any(|known| within(&dir, known) && within(known, &dir))
    {
        locals.push(dir);
    }
    if let Some(dir) = var("APPDATA").map(|dir| fsx::resolve(Path::new(&dir), Path::new("/")))
        && !roamings
            .iter()
            .any(|known| within(&dir, known) && within(known, &dir))
    {
        roamings.push(dir);
    }
    for local in &locals {
        write_protected.extend([
            // The daemon's state and the Windows app's settings (`%LOCALAPPDATA%\D1V`).
            local.join("ai.d1v"),
            local.join("D1V"),
            local.join(r"Microsoft\Credentials"),
            // Windows Terminal settings (a profile's `commandline` runs at its next
            // start): the Store package, its Preview, and the unpackaged install.
            local.join(r"Packages\Microsoft.WindowsTerminal_8wekyb3d8bbwe\LocalState"),
            local.join(r"Packages\Microsoft.WindowsTerminalPreview_8wekyb3d8bbwe\LocalState"),
            local.join(r"Microsoft\Windows Terminal"),
        ]);
        secret_dirs.extend([
            local.join(r"Microsoft\Credentials"),
            local.join(r"Google\Chrome\User Data"),
            local.join(r"Microsoft\Edge\User Data"),
        ]);
    }
    for roaming in &roamings {
        write_protected.extend([
            roaming.join(r"Microsoft\Credentials"),
            roaming.join(r"Microsoft\Protect"),
            // Programs here start at every sign-in.
            roaming.join(r"Microsoft\Windows\Start Menu\Programs\Startup"),
        ]);
        secret_dirs.extend([
            roaming.join(r"Microsoft\Credentials"),
            roaming.join(r"Microsoft\Protect"),
            roaming.join("gh"),
            // PowerShell's command history keeps whatever was typed, tokens included.
            roaming.join(r"Microsoft\Windows\PowerShell\PSReadLine"),
        ]);
    }
    // PowerShell profiles run in every PowerShell the user starts (the daemon starts
    // its own with -NoProfile). Documents may be redirected (OneDrive), so the known
    // folder counts as well as `~\Documents`.
    let mut documents = vec![home.join("Documents")];
    if let Some(dir) = windows_documents_folder()
        && !documents
            .iter()
            .any(|known| within(&dir, known) && within(known, &dir))
    {
        documents.push(dir);
    }
    for dir in &documents {
        write_protected.extend([dir.join("PowerShell"), dir.join("WindowsPowerShell")]);
    }
    // Git Bash reads these at every start, and git runs what `.gitconfig` names.
    write_protected.extend([
        home.join(".bashrc"),
        home.join(".bash_profile"),
        home.join(".bash_login"),
        home.join(".bash_logout"),
        home.join(".profile"),
        home.join(".gitconfig"),
        home.join(r".config\git"),
    ]);
    (protected, write_protected, secret_dirs)
}

/// The Documents known folder (`FOLDERID_Documents`), which OneDrive and group policy
/// may move away from `~\Documents`.
#[cfg(windows)]
fn windows_documents_folder() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        System::Com::CoTaskMemFree,
        UI::Shell::{FOLDERID_Documents, KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath},
    };
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: a valid folder id and out pointer; no token (the current user). The
    // returned string is freed below whether or not the call succeeded.
    let hr = unsafe {
        SHGetKnownFolderPath(
            &FOLDERID_Documents,
            KF_FLAG_DONT_VERIFY as u32,
            std::ptr::null_mut(),
            &mut raw,
        )
    };
    let path = (hr >= 0 && !raw.is_null()).then(|| {
        // SAFETY: on success `raw` is a NUL-terminated UTF-16 string.
        let len = (0..).take_while(|&i| unsafe { *raw.add(i) } != 0).count();
        // SAFETY: `len` units are readable.
        let wide = unsafe { std::slice::from_raw_parts(raw, len) };
        PathBuf::from(std::ffi::OsString::from_wide(wide))
    });
    // SAFETY: allocated by SHGetKnownFolderPath (null is allowed).
    unsafe { CoTaskMemFree(raw as *const _) };
    path.map(|dir| fsx::resolve(&dir, Path::new("/")))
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
        Action::Mcp { definition } => mcp_verdict(request, definition),
    }
}

/// What an MCP tool does is unknown (its own claims, such as `readOnlyHint`, are not
/// evidence), so every one counts as acting.
fn mcp_verdict(request: &Request<'_>, definition: &str) -> Verdict {
    match request.preset {
        PermissionPreset::ReadOnly => Verdict::Deny {
            reason: "MCP tools may change things and this session is read-only".into(),
        },
        PermissionPreset::FullAccess => Verdict::Allow,
        PermissionPreset::Ask | PermissionPreset::AcceptEdits => {
            if request
                .grants
                .iter()
                .any(|grant| grant.tool == request.tool && grant.pattern == definition)
            {
                Verdict::Allow
            } else {
                Verdict::ask(Some(definition.to_string()))
            }
        }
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

    /// A folder of its own below a temporary directory: made to be thrown away.
    fn is_below_temp(&self, path: &Path) -> bool {
        cfg!(not(windows))
            && self.is_temp(path)
            && !self.temp.iter().any(|root| within(root, path))
            && !within(path, &self.home)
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
    #[cfg(windows)]
    if let Some(verdict) = windows::path_verdict(&path, windows::Access::Read) {
        return verdict;
    }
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
            #[cfg(all(windows, test))]
            fsx::windows::probe::touched(&path);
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
    #[cfg(windows)]
    if let Some(verdict) = windows::path_verdict(
        &path,
        if delete {
            windows::Access::Delete
        } else {
            windows::Access::Write
        },
    ) {
        return verdict;
    }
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
    // Windows: Git's own folder and names that cannot be resolved ask under every
    // preset, with no grant offered.
    #[cfg(windows)]
    if let Some(note) = windows::write_note(&path) {
        return Verdict::ask_because(note);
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
    // Windows without Git Bash: the command is PowerShell or cmd. It is read by the
    // Windows analysis instead (deletes of protected folders are refused, delete words
    // and anything it cannot read ask under every preset), and never counts as fully
    // checked, so every other preset asks.
    #[cfg(windows)]
    {
        let system = windows::system_dialect();
        if let Some((dialect, label)) = &system {
            analysis = analyze_native(command, *dialect, &workdir, env);
            analysis
                .uncertain
                .push(format!("{label} commands cannot be checked"));
        }
        // The shell that runs the command may not be the one assumed here (an alias,
        // a wrapper, a changed default): what any of Git Bash, PowerShell or cmd
        // would refuse is refused whichever runs it.
        let system = system.map(|(dialect, _)| dialect);
        for other in [None, Some(Dialect::PowerShell), Some(Dialect::Cmd)] {
            if other == system {
                continue;
            }
            let refused = match other {
                None => analyze_shell(command, &workdir, env).deny,
                Some(dialect) => analyze_native(command, dialect, &workdir, env).deny,
            };
            for reason in refused {
                if !analysis.deny.contains(&reason) {
                    analysis.deny.push(reason);
                }
            }
        }
        for notes in [&mut analysis.ask, &mut analysis.uncertain] {
            let mut seen = std::collections::HashSet::new();
            notes.retain(|note| seen.insert(note.clone()));
        }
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
    // Windows: no sandbox, so no grants (see `shell_grants_disabled`).
    #[cfg(windows)]
    if shell_grants_disabled() {
        return match request.preset {
            PermissionPreset::FullAccess => Verdict::Allow,
            _ => Verdict::ask(None),
        };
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

/// Whether every command of the line is a well-known one that only looks at files. Programs
/// and options that can start others are left out. It still belongs in
/// [`crate::sandbox::looking_command`]: this list is the first of two fences.
pub fn only_looks(command: &str, cwd: &Path, workdir: &Path, home: &Path) -> bool {
    let verdict = |action: Action<'_>| {
        evaluate(&Request {
            preset: PermissionPreset::ReadOnly,
            tool: "shell",
            action,
            cwd,
            home,
            grants: &[],
        })
    };
    // Anything the rules have a remark about is for the user.
    if verdict(Action::Shell { command, workdir }) != Verdict::ask(None) {
        return false;
    }
    let Ok(parsed) = shell_parse::parse(command, &fsx::display(home)) else {
        return false;
    };
    if parsed.commands.is_empty() || parsed.has_substitutions || parsed.defines_function {
        return false;
    }
    parsed.commands.iter().all(|simple| {
        let redirected = simple.redirects.iter().any(|redirect| {
            let to = redirect.target.as_ref().and_then(|to| to.value.as_deref());
            redirect.heredoc.is_some()
                || redirect.op.starts_with('<')
                || redirect.writes_file() && to != Some("/dev/null")
        });
        let words: Option<Vec<&str>> = simple
            .words
            .iter()
            .map(|word| word.value.as_deref())
            .collect();
        !redirected
            && words.is_some_and(|words| {
                looks(&words)
                    && words[1..].iter().all(|word| {
                        let path = word.split_once('=').map_or(*word, |(_, value)| value);
                        !path.starts_with(['/', '~'])
                            && !path.split('/').any(|part| part == "..")
                            && verdict(Action::Read(&workdir.join(path))) == Verdict::Allow
                    })
            })
    })
}

fn looks(words: &[&str]) -> bool {
    let has = |starts: &[&str]| {
        words
            .iter()
            .any(|word| starts.iter().any(|start| word.starts_with(start)))
    };
    match words {
        [
            "ls" | "cat" | "head" | "tail" | "wc" | "grep" | "egrep" | "fgrep" | "tree" | "file"
            | "stat" | "du" | "pwd" | "cut" | "tr" | "uniq" | "nl" | "echo" | "basename"
            | "dirname",
            ..,
        ] => true,
        ["sort", ..] => !has(&["--co"]),
        ["rg", ..] => !has(&["--pre", "--hostname-bin", "-z", "--search-zip"]),
        ["find", ..] => !has(&["-exec", "-ok", "-delete", "-fprint", "-fls"]),
        [
            "git",
            "status" | "log" | "diff" | "show" | "blame" | "ls-files" | "rev-parse" | "shortlog",
            ..,
        ] => !has(&["--ext", "--textconv", "--ou"]),
        _ => false,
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
        variables: HashMap::new(),
        nested: false,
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
    #[cfg(windows)]
    if windows::NO_GRANT.contains(&base) {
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

#[cfg(not(windows))]
fn basename(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// Windows: `C:\Git\usr\bin\RM.exe` runs `rm`. The name is split on both separators;
/// a program the rules know is returned in its canonical spelling (lower case, no
/// `.exe`/`.cmd`/`.bat`/`.com`/`.ps1`, no trailing dots or spaces), any other name as
/// written.
#[cfg(windows)]
fn basename(program: &str) -> &str {
    let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    windows::known_program(name).unwrap_or(name)
}

fn is_assignment(text: &str) -> bool {
    let Some((name, _)) = text.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

struct Analyzer<'a> {
    env: &'a Env,
    out: ShellAnalysis,
    depth: usize,
    /// What the script set so far.
    variables: HashMap<String, Variable>,
    /// Inside a loop or a condition.
    nested: bool,
}

/// A variable the script sets.
#[derive(Clone)]
struct Variable {
    /// Nothing when it depends on run time.
    value: Option<String>,
    /// As written: what a name computed from it might be.
    raw: String,
    /// The chain it was set in; set for certain, it is known everywhere after.
    chain: usize,
    certain: bool,
    /// The value stands for a fresh `mktemp` path. It is empty when that failed, so it
    /// is only good on its own: `"$DIR/"` could be `/`.
    temporary: bool,
}

const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "fish"];

/// Words in front of a command inside a loop, a condition or a group.
const RESERVED: &[&str] = &[
    "if", "then", "elif", "else", "while", "until", "do", "{", "}", "!",
];

const DELETE_VERBS: &[&str] = &["rm", "rmdir", "unlink", "trash", "shred", "srm"];

/// `text` names a tool that deletes or erases.
fn names_eraser(text: &str) -> bool {
    let named = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
        .any(|word| {
            DELETE_VERBS.contains(&word)
                || matches!(word, "dd" | "mkfs" | "newfs" | "fdisk" | "diskutil")
                || word.starts_with("mkfs.")
                || word.starts_with("newfs_")
        });
    // Windows: the PowerShell and cmd delete and wipe words too, in any case.
    #[cfg(windows)]
    let named = named || windows::risky_word(text).is_some();
    named
}

impl Analyzer<'_> {
    fn deny(&mut self, reason: String) {
        self.out.destructive = true;
        self.out.deny.push(reason);
    }

    fn ask(&mut self, reason: String) {
        self.out.ask.push(reason);
    }

    /// A delete whose target is not known. Loops run over names that are only known then:
    /// asking about each `rm "$file"` in one would ask all the time.
    fn unknown_target(&mut self, reason: String) {
        if self.nested {
            self.uncertain(reason);
        } else {
            self.ask(reason);
        }
    }

    /// Like `ask`, but `FullAccess` goes ahead without asking.
    fn uncertain(&mut self, reason: String) {
        self.out.uncertain.push(reason);
    }

    /// A script that cannot be read at all. It is only `uncertain` when nothing in it
    /// names a tool that deletes or erases.
    fn unreadable(&mut self, script: &str, reason: String) {
        if names_eraser(script) {
            self.out.destructive = true;
            self.ask(reason);
        } else {
            self.uncertain(reason);
        }
    }

    /// Checks a script that starts with this one's variables and keeps its own to itself.
    fn subscript(&mut self, script: &str, cwd: Option<PathBuf>, chain: usize) {
        let outer = self.variables.clone();
        for variable in self.variables.values_mut() {
            if !variable.certain && variable.chain != chain {
                variable.value = None;
            }
            variable.certain = true;
        }
        self.script(script, cwd);
        self.variables = outer;
    }

    /// Checks a script another shell runs: it sees only what was exported, so nothing
    /// is taken as known.
    fn other_shell(&mut self, script: &str, cwd: Option<PathBuf>) {
        let outer = std::mem::take(&mut self.variables);
        self.script(script, cwd);
        self.variables = outer;
    }

    /// Checks a whole script; returns the parse for the caller to inspect.
    fn script(&mut self, script: &str, cwd: Option<PathBuf>) -> Option<Parsed> {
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
        // A here-document may reach a shell by a pipe or through a file.
        let runs_text = parsed
            .commands
            .iter()
            .flat_map(|command| &command.words)
            .filter_map(|word| word.value.as_deref())
            .any(|word| SHELLS.contains(&basename(word)) || matches!(word, "source" | "."));
        let mut cwd = cwd;
        for command in &parsed.commands {
            for heredoc in command.redirects.iter().filter_map(|r| r.heredoc.as_ref()) {
                for inner in &heredoc.substitutions {
                    self.subscript(inner, cwd.clone(), command.chain);
                }
                if runs_text {
                    self.other_shell(&heredoc.body, cwd.clone());
                }
            }
            let mut filled = command.clone();
            self.fill(&mut filled, cwd.as_deref());
            let outer = self.nested;
            self.nested |= command.nested;
            cwd = self.simple(&filled, cwd);
            self.nested = outer;
            self.remember(&filled, parsed.defines_function);
        }
        self.depth -= 1;
        Some(parsed)
    }

    /// Puts in the variables whose value is known here.
    fn fill(&self, command: &mut Simple, cwd: Option<&Path>) {
        let chain = command.chain;
        let known = |name: &str| {
            self.variables
                .get(name)
                .filter(|variable| variable.certain || variable.chain == chain)
        };
        let fill = |word: &mut Word| {
            let alone = word.partial.is_empty() && word.holes.len() == 1;
            word.fill(|name| match known(name) {
                Some(variable) if variable.temporary && !alone => None,
                Some(variable) => variable.value.clone(),
                None if name == "PWD" && !self.variables.contains_key(name) => {
                    cwd.map(fsx::display)
                }
                None => None,
            });
        };
        command.words.iter_mut().for_each(fill);
        for redirect in &mut command.redirects {
            redirect.target.iter_mut().for_each(fill);
        }
        // An empty variable without quotes is no word at all: `$SUDO rm …`.
        command.words.retain(|word| {
            word.value.as_deref() != Some("")
                || !word.partial.is_empty()
                || word.holes.is_empty()
                || word.holes.iter().any(|hole| hole.quoted)
                || word.raw.contains(['"', '\''])
        });
    }

    /// Keeps what `command` does to the script's variables.
    fn remember(&mut self, command: &Simple, defines_function: bool) {
        // Behind `then` or `do`: set, but nobody knows whether.
        let skip = command
            .words
            .iter()
            .take_while(|word| RESERVED.contains(&word.raw.as_str()))
            .count();
        let words = &command.words[skip..];
        // `IFS= read -r name` too.
        let first = words
            .iter()
            .map(|word| word.raw.as_str())
            .find(|word| !is_assignment(word) && !matches!(*word, "builtin" | "command"));
        let declares = matches!(
            first,
            Some("export" | "readonly" | "local" | "declare" | "typeset")
        );
        let assigns = declares || words.iter().all(|word| is_assignment(&word.raw));
        if defines_function
            || matches!(
                first,
                Some(
                    "read"
                        | "unset"
                        | "source"
                        | "."
                        | "eval"
                        | "mapfile"
                        | "readarray"
                        | "getopts"
                        | "let"
                )
            )
            || (first == Some("printf") && words.iter().any(|word| word.raw == "-v"))
            || (declares && words[1..].iter().any(|word| word.raw.starts_with('-')))
        {
            for variable in self.variables.values_mut() {
                variable.value = None;
            }
            if !assigns {
                return;
            }
        }
        // `for name in …`
        if matches!(first, Some("for" | "select")) {
            if let Some(name) = words.get(1) {
                let raw = words[2..].iter().map(|word| word.raw.as_str());
                let raw = raw.collect::<Vec<_>>().join(" ");
                self.set(command, &name.raw, None, raw, false);
            }
            return;
        }
        if !declares && !words.iter().all(|word| is_assignment(&word.raw)) {
            return;
        }
        for word in words {
            let Some((name, raw)) = word.raw.split_once('=') else {
                continue;
            };
            let unknown = defines_function
                || skip > 0
                || name.ends_with('+')
                || (declares && command.words.iter().any(|word| word.raw.starts_with('-')));
            let name = name.trim_end_matches('+');
            let mut value = word
                .value
                .as_deref()
                .and_then(|value| value.split_once('='))
                .map(|(_, value)| value.to_string());
            // The shell expands `~` after the `=` and after a `:`.
            if let Some(rest) = raw.strip_prefix('~') {
                value = (rest.is_empty() || rest.starts_with('/'))
                    .then(|| value.map(|value| value.replacen('~', &self.env.home_text, 1)))
                    .flatten();
            }
            if raw.contains(":~") {
                value = None;
            }
            let temporary = value.is_none() && self.makes_temporary(word, name);
            if temporary {
                let folder = self.env.temp.last().map(|path| path.join("mktemp.d1v"));
                value = folder.map(|path| fsx::display(&path));
            }
            if unknown {
                value = None;
            }
            self.set(command, name, value, raw.to_string(), temporary);
        }
    }

    fn set(
        &mut self,
        command: &Simple,
        name: &str,
        value: Option<String>,
        raw: String,
        temporary: bool,
    ) {
        let earlier = self.variables.get(name).map(|variable| &variable.raw);
        // A name computed from it may still be the earlier one.
        let raw = earlier.map_or(raw.clone(), |earlier| format!("{earlier} {raw}"));
        self.variables.insert(
            name.to_string(),
            Variable {
                value,
                raw,
                chain: command.chain,
                certain: command.certain,
                temporary,
            },
        );
    }

    /// `NAME=$(mktemp -d)`, with nothing that puts it elsewhere.
    fn makes_temporary(&self, word: &Word, name: &str) -> bool {
        let [script] = word.substitutions.as_slice() else {
            return false;
        };
        if word.holes.len() != 1 || word.partial.len() != name.len() + 1 {
            return false;
        }
        let Ok(parsed) = shell_parse::parse(script, &self.env.home_text) else {
            return false;
        };
        let [command] = parsed.commands.as_slice() else {
            return false;
        };
        command
            .words
            .first()
            .is_some_and(|word| word.is_literal("mktemp"))
            && command.words[1..].iter().all(|word| {
                matches!(
                    word.value.as_deref(),
                    Some("-d" | "-q" | "-dq" | "-qd" | "-u")
                )
            })
    }

    /// Everything `words` may turn into, as far as the script says.
    fn possible_text(&self, words: &[&Word]) -> String {
        let mut text = String::new();
        for word in words {
            text.push_str(&word.raw);
            text.push(' ');
            for hole in &word.holes {
                if let Some(variable) = hole.name.as_ref().and_then(|n| self.variables.get(n)) {
                    text.push_str(&variable.raw);
                    text.push(' ');
                }
            }
        }
        text
    }

    /// Checks one simple command; returns the working directory after it.
    fn simple(&mut self, command: &Simple, cwd: Option<PathBuf>) -> Option<PathBuf> {
        // Windows: a share or device named anywhere in the command asks.
        #[cfg(windows)]
        self.remote_words(command);
        for word in command
            .words
            .iter()
            .chain(command.redirects.iter().filter_map(|r| r.target.as_ref()))
        {
            for inner in &word.substitutions {
                self.subscript(inner, cwd.clone(), command.chain);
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
            .skip_while(|word| RESERVED.contains(&word.raw.as_str()))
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
        let Some(program) = program_word
            .value
            .as_deref()
            .or_else(|| program_word.literal_name())
        else {
            let reason = format!(
                "the program to run is computed at run time ({})",
                program_word.raw
            );
            // `$CMD -rf ~` is a delete, whatever the script calls it.
            let forced = args
                .iter()
                .any(|word| matches!(word.value.as_deref(), Some("-rf" | "-fr" | "-Rf" | "-fR")));
            if forced {
                self.out.destructive = true;
                self.ask(reason);
            } else {
                self.unreadable(&self.possible_text(&words[index..]), reason);
            }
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
                            ..Word::default()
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
                for text in command.redirects.iter().filter(|r| r.op == "<<<") {
                    if let Some(word) = &text.target {
                        match &word.value {
                            Some(script) => self.other_shell(script, cwd.clone()),
                            None => self.unreadable(
                                &self.possible_text(&[word]),
                                format!("{program} runs a script computed at run time"),
                            ),
                        }
                    }
                }
                let mut iter = args.iter();
                while let Some(word) = iter.next() {
                    let Some(value) = word.value.as_deref() else {
                        break;
                    };
                    if value.starts_with('-') && !value.starts_with("--") && value.contains('c') {
                        if let Some(script) = iter.next() {
                            match &script.value {
                                Some(text) => self.other_shell(text, cwd.clone()),
                                None => self.unreadable(
                                    &self.possible_text(&[*script]),
                                    format!("{program} runs a script computed at run time"),
                                ),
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
                        self.subscript(&parts.join(" "), cwd.clone(), command.chain);
                    }
                    None => self.unreadable(
                        &self.possible_text(&args),
                        "eval runs a command computed at run time".into(),
                    ),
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
            // A PowerShell or cmd command name met in another shell (Git Bash, `env`,
            // `bash -c`): it reaches PowerShell or cmd through an alias, a wrapper or a
            // different default shell, so their rules apply too.
            #[cfg(windows)]
            other if !windows::native_dialects(other).is_empty() => {
                self.foreign_verb(other, &words[index..], cwd.as_deref());
            }
            #[cfg(windows)]
            "cmd" | "powershell" | "pwsh" | "wsl" | "start" | "start-process" | "saps"
            | "cscript" | "wscript" | "mshta" | "rundll32" | "regsvr32" | "schtasks" | "reg"
            | "invoke-item" | "ii" | "invoke-command" | "icm" | "cipher" | "diskpart"
            | "vssadmin" | "format-volume" | "clear-disk" | "initialize-disk"
            | "remove-partition" | "sdelete" => {
                self.windows_program(&program, &args, cwd.as_deref());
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
                                self.unreadable(
                                    &self.possible_text(&expressions[position + 1..]),
                                    "find runs a shell for every match".into(),
                                );
                            }
                            None => self.unreadable(
                                &self.possible_text(&expressions[position + 1..]),
                                "find runs a program computed at run time".into(),
                            ),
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
                ..Word::default()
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
            // Windows: `C:\dir\*` as well as `C:/dir/*`.
            #[cfg(windows)]
            let slash = prefix.rfind(['/', '\\']);
            #[cfg(not(windows))]
            let slash = prefix.rfind('/');
            let dir = match slash {
                Some(0) => "/",
                Some(slash) => &prefix[..slash],
                None => ".",
            };
            // Windows: `C:\*` globs the drive root, not the drive's current folder.
            #[cfg(windows)]
            let drive_root = format!("{dir}\\");
            #[cfg(windows)]
            let dir = if dir.len() == 2 && dir.ends_with(':') {
                drive_root.as_str()
            } else {
                dir
            };
            let dir_word = Word {
                raw: dir.to_string(),
                value: Some(dir.to_string()),
                glob_at: None,
                ..Word::default()
            };
            let dir = match self.resolve_word(&dir_word, cwd) {
                Ok(dir) => dir,
                Err(reason) => {
                    self.unknown_target(format!("the command {verb} {}: {reason}", word.raw));
                    return;
                }
            };
            let shown = fsx::display(&dir);
            #[cfg(windows)]
            self.windows_target(&dir, verb);
            if self.env.is_protected_root(&dir) {
                self.deny(format!(
                    "the command {verb} everything matching {} in {shown}, a protected location",
                    word.raw
                ));
            } else if !self.env.inside_cwd(&dir) {
                if self.env.is_below_temp(&dir) {
                    self.uncertain(format!(
                        "the command {verb} {} in {shown}, outside the working directory",
                        word.raw
                    ));
                } else if recursive {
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
                self.unknown_target(format!(
                    "the command {verb} a path that cannot be checked: {reason}"
                ));
                return;
            }
        };
        let shown = fsx::display(&path);
        #[cfg(windows)]
        self.windows_target(&path, verb);
        if self.env.is_protected_root(&path) {
            self.deny(format!("the command {verb} {shown}, a protected location"));
        } else if !self.env.inside_cwd(&path) {
            if recursive && !self.env.is_below_temp(&path) {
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
                self.uncertain(format!(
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
        // Windows' null device: `> NUL` (cmd), `> $null` (PowerShell).
        #[cfg(windows)]
        if word.raw.eq_ignore_ascii_case("$null")
            || word
                .value
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case("nul"))
        {
            return;
        }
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
        #[cfg(windows)]
        self.windows_target(&path, "writes to");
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

/// The no-sandbox policy for shell commands. Windows has no command sandbox
/// (`sandbox::available()` is false there), so a shell command the user approves runs
/// with all of the user's rights and can rewrite the daemon's own state (its grants,
/// settings and models). Until there is one, every shell command on Windows is
/// approved one at a time: no "always allow" is offered, grants stored earlier are not
/// honoured, and the approval says so (`Approval::unsandboxed`). macOS and Linux keep
/// their grants exactly as before (this is false there).
pub fn shell_grants_disabled() -> bool {
    cfg!(windows)
}

/// Windows: true for a drive path, a relative path or `\\?\C:\…`, which may be opened;
/// false for a share, a device or an NT path, which must not be opened before the
/// user agrees (opening `\\host\share` signs in to `host`). Decided from the text.
#[cfg(windows)]
pub fn is_local_path(path: &Path) -> bool {
    fsx::windows::is_local(path)
}

/// A PowerShell or cmd command line, analysed by the Windows rules.
#[cfg(windows)]
fn analyze_native(command: &str, dialect: Dialect, workdir: &Path, env: &Env) -> ShellAnalysis {
    let mut analyzer = Analyzer {
        env,
        out: ShellAnalysis::default(),
        depth: 0,
        variables: HashMap::new(),
        nested: false,
    };
    analyzer.native(command, dialect, Some(workdir.to_path_buf()));
    analyzer.out
}

#[cfg(windows)]
use crate::win_shell::{self, Dialect};

/// Windows rules that have no Unix counterpart.
#[cfg(windows)]
mod windows {
    use std::path::{Component, Path};

    use super::{DELETE_VERBS, INLINE_CODE, NO_GRANT as POSIX_NO_GRANT, TWO_WORD, Verdict};
    use crate::{fsx, win_shell::Dialect};

    /// Programs for which no grant is offered on Windows, on top of the POSIX ones:
    /// they run other commands, start programs, or change the system.
    pub const NO_GRANT: &[&str] = &[
        "cmd",
        "powershell",
        "pwsh",
        "wsl",
        "start",
        "start-process",
        "saps",
        "cscript",
        "wscript",
        "mshta",
        "rundll32",
        "regsvr32",
        "schtasks",
        "reg",
        "invoke-expression",
        "iex",
        "invoke-command",
        "icm",
        "invoke-item",
        "ii",
    ];

    /// Words that delete, wipe or erase, in any shell. A PowerShell or cmd command
    /// holding one asks under every preset; so does a POSIX script that cannot be read.
    const RISKY: &[&str] = &[
        "rm",
        "rmdir",
        "unlink",
        "trash",
        "shred",
        "srm",
        "dd",
        "mkfs",
        "newfs",
        "fdisk",
        "diskutil",
        "format",
        "rd",
        "del",
        "erase",
        "remove-item",
        "ri",
        "cipher",
        "diskpart",
        "format-volume",
        "clear-disk",
        "initialize-disk",
        "remove-partition",
        "vssadmin",
        "sdelete",
    ];

    /// Every other program name the rules match on.
    const OTHER: &[&str] = &[
        "noglob",
        "caffeinate",
        "stdbuf",
        "gtimeout",
        "cd",
        "pushd",
        "popd",
        "find",
        "mv",
        "chmod",
        "chown",
        "chgrp",
        "kill",
        "killall",
        "pkill",
        "truncate",
        "launchctl",
        "defaults",
        "crontab",
        "chflags",
        "ln",
        "chdir",
        "set-location",
        "sl",
        "push-location",
        "pop-location",
        "set-content",
        "add-content",
        "ac",
        "out-file",
        "new-item",
        "ni",
        "tee-object",
        "tee",
        "copy-item",
        "cp",
        "copy",
        "cpi",
        "move-item",
        "mi",
        "move",
        "xcopy",
        "robocopy",
        "if",
        "for",
        "call",
    ];

    /// The canonical spelling of a program the rules know: `RM.exe`, `rm.` and `Rm`
    /// all run `rm` (NTFS ignores case, Win32 drops trailing dots and spaces, and
    /// `PATHEXT` supplies the extension).
    pub fn known_program(name: &str) -> Option<&'static str> {
        let lower = name.trim_end_matches(['.', ' ']).to_ascii_lowercase();
        let stem = [".exe", ".com", ".cmd", ".bat", ".ps1"]
            .iter()
            .find_map(|ext| lower.strip_suffix(ext))
            .unwrap_or(&lower)
            .trim_end_matches(['.', ' ']);
        if stem.starts_with("mkfs.") {
            return Some("mkfs.");
        }
        if stem.starts_with("newfs_") {
            return Some("newfs_");
        }
        [
            POSIX_NO_GRANT,
            INLINE_CODE,
            TWO_WORD,
            DELETE_VERBS,
            NO_GRANT,
            RISKY,
            OTHER,
        ]
        .iter()
        .flat_map(|list| list.iter())
        .find(|known| **known == stem)
        .copied()
    }

    /// The first word in `text` that deletes, wipes or erases.
    pub fn risky_word(text: &str) -> Option<String> {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
            .find(|word| {
                known_program(word).is_some_and(|name| {
                    RISKY.contains(&name) || name == "mkfs." || name == "newfs_"
                })
            })
            .map(str::to_string)
    }

    /// The PowerShell and cmd rules a command name falls under when another shell
    /// meets it. Only names with their own rules there are listed, so those rules
    /// never hand the command back.
    pub fn native_dialects(name: &str) -> &'static [Dialect] {
        match name {
            "remove-item" | "ri" | "set-content" | "add-content" | "ac" | "out-file"
            | "new-item" | "ni" | "tee-object" | "copy-item" | "cpi" | "move-item" | "mi"
            | "iex" | "invoke-expression" => &[Dialect::PowerShell],
            "del" | "erase" | "rd" | "copy" | "move" => &[Dialect::PowerShell, Dialect::Cmd],
            "xcopy" | "robocopy" => &[Dialect::Cmd],
            _ => &[],
        }
    }

    /// The system shell when it is not POSIX (Git Bash is analysed as POSIX).
    pub fn system_dialect() -> Option<(Dialect, String)> {
        #[cfg(test)]
        if let Some(forced) = FORCED.with(|forced| forced.get()) {
            return forced.map(|dialect| (dialect, dialect.label().to_string()));
        }
        let shell = d1v_core::Shell::system();
        match shell.kind {
            d1v_core::ShellKind::Posix => None,
            d1v_core::ShellKind::PowerShell => Some((Dialect::PowerShell, shell.label.clone())),
            d1v_core::ShellKind::Cmd => Some((Dialect::Cmd, shell.label.clone())),
        }
    }

    #[cfg(test)]
    thread_local! {
        /// Tests pick the shell: `Some(None)` is Git Bash.
        pub static FORCED: std::cell::Cell<Option<Option<Dialect>>> = const { std::cell::Cell::new(None) };
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Access {
        Read,
        Write,
        Delete,
    }

    /// Shares, devices and streams, decided from the path's text before anything else
    /// (`fsx::resolve` has not opened them either).
    pub fn path_verdict(path: &Path, access: Access) -> Option<Verdict> {
        let shown = fsx::display(path);
        match fsx::windows::locate(path) {
            fsx::windows::Location::Local => {}
            fsx::windows::Location::Network { host } => {
                return Some(match access {
                    Access::Read => Verdict::ask_because(format!(
                        "{shown} is a network path on another computer ({host}); opening it sends your Windows sign-in to that computer"
                    )),
                    Access::Write | Access::Delete => Verdict::Deny {
                        reason: format!(
                            "{shown} is a network path on another computer ({host}); files on network paths are not changed"
                        ),
                    },
                });
            }
            fsx::windows::Location::ThisComputer { local } => {
                return Some(Verdict::Deny {
                    reason: match local {
                        Some(local) => format!(
                            "{shown} reaches this computer through a network share; use {} instead",
                            fsx::display(&local)
                        ),
                        None => format!(
                            "{shown} reaches this computer through a network share; use the local path instead"
                        ),
                    },
                });
            }
            fsx::windows::Location::Device => {
                return Some(Verdict::Deny {
                    reason: format!("{shown} is a device or NT object path"),
                });
            }
        }
        if has_stream(path) {
            return Some(match access {
                Access::Read => {
                    Verdict::ask_because(format!("{shown} names an alternate data stream"))
                }
                Access::Write | Access::Delete => Verdict::Deny {
                    reason: format!("{shown} names an alternate data stream, which is not written"),
                },
            });
        }
        None
    }

    /// A component with a `:` after the drive: `file.txt:stream`, `dir::$DATA`.
    pub fn has_stream(path: &Path) -> bool {
        path.components().any(|component| {
            matches!(component, Component::Normal(name) if name.to_string_lossy().contains(':'))
        })
    }

    /// Why a write to `path` asks under every preset with no grant: Git's own folder
    /// (`.git/config` can set `core.fsmonitor`, `.git/hooks` holds programs, and git
    /// runs both, the daemon's own `git status` included), or a name that may be the
    /// 8.3 short name of a folder that does not exist yet.
    pub fn write_note(path: &Path) -> Option<String> {
        let shown = fsx::display(path);
        let names = || {
            path.components().filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
                _ => None,
            })
        };
        if names().any(|name| name.eq_ignore_ascii_case(".git")) {
            return Some(format!(
                "changes {shown} inside Git's own folder (.git), whose config and hooks make git run programs"
            ));
        }
        if names().any(|name| fsx::windows::looks_short_name(&name)) {
            return Some(format!(
                "changes {shown}, whose name may be a short (8.3) name that cannot be checked"
            ));
        }
        None
    }
}

#[cfg(windows)]
impl Analyzer<'_> {
    /// A share, device or NT path named anywhere in the command: asked under every
    /// preset, with no grant (reaching a share signs in to it).
    fn remote_words(&mut self, command: &Simple) {
        let computer = std::env::var("COMPUTERNAME").ok();
        for word in command
            .words
            .iter()
            .chain(command.redirects.iter().filter_map(|r| r.target.as_ref()))
        {
            let text = word.value.as_deref().unwrap_or(&word.raw);
            if let Some((name, location)) = fsx::windows::mentions_remote(text, computer.as_deref())
            {
                self.out.destructive = true;
                self.ask(match location {
                    fsx::windows::Location::Network { host } => format!(
                        "the command names {name}, a network path on another computer ({host}); opening it sends your Windows sign-in to that computer"
                    ),
                    fsx::windows::Location::ThisComputer { .. } => format!(
                        "the command names {name}, this computer reached through a network share"
                    ),
                    _ => format!("the command names {name}, a device or NT object path"),
                });
            }
        }
    }

    /// `program` is a PowerShell or cmd command met in another shell. Its words are
    /// checked by those rules twice: as the other shell passes them on (already
    /// expanded), and as text re-read by PowerShell or cmd (an alias or a different
    /// default shell sees the original text, `%USERPROFILE%` included).
    fn foreign_verb(&mut self, program: &str, words: &[&Word], cwd: Option<&Path>) {
        self.out.destructive = true;
        let text = words
            .iter()
            .map(|word| word.raw.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        for dialect in windows::native_dialects(program) {
            self.native_simple(
                &Simple {
                    words: words.iter().map(|word| (*word).clone()).collect(),
                    redirects: Vec::new(),
                    ..Simple::default()
                },
                *dialect,
                cwd.map(Path::to_path_buf),
            );
            self.native(&text, *dialect, cwd.map(Path::to_path_buf));
        }
    }

    /// Windows checks on a path a command deletes or writes: streams, `.git`, short
    /// names, and this computer's administrative shares (`\\localhost\c$\…`).
    fn windows_target(&mut self, path: &Path, verb: &str) {
        let shown = fsx::display(path);
        if windows::has_stream(path) {
            self.out.destructive = true;
            self.ask(format!(
                "the command {verb} {shown}, an alternate data stream"
            ));
        }
        if let Some(note) = windows::write_note(path) {
            self.out.destructive = true;
            self.ask(format!("the command {note}"));
        }
        if let fsx::windows::Location::ThisComputer { local: Some(local) } =
            fsx::windows::locate(path)
        {
            let local = self.env.resolve(&local, Path::new("/"));
            if self.env.is_protected_root(&local) || self.env.is_write_protected(&local) {
                self.deny(format!(
                    "the command {verb} {shown}, which is {}, a protected location",
                    fsx::display(&local)
                ));
            }
        }
    }

    /// Windows programs met in a POSIX command line (Git Bash) or delegated from a
    /// PowerShell or cmd one.
    fn windows_program(&mut self, program: &str, args: &[&Word], cwd: Option<&Path>) {
        self.out.destructive = true;
        let joined = || {
            args.iter()
                .map(|word| word.value.clone().unwrap_or_else(|| word.raw.clone()))
                .collect::<Vec<_>>()
                .join(" ")
        };
        match program {
            "cmd" => self.nested_cmd(args, cwd),
            "powershell" | "pwsh" => self.nested_powershell(program, args, cwd),
            "wsl" => self.ask("wsl runs a Linux command, which is not checked".into()),
            "start" => {
                // `start "title" /b /wait /d dir program args`: the program it starts
                // is checked like any other command.
                let mut index = 0;
                if args.first().is_some_and(|word| word.raw.starts_with('"')) {
                    index += 1;
                }
                while let Some(value) = args.get(index).and_then(|word| word.value.as_deref()) {
                    if !value.starts_with('/') {
                        break;
                    }
                    index += if value.eq_ignore_ascii_case("/d") {
                        2
                    } else {
                        1
                    };
                }
                let rest: Vec<Word> = args[index.min(args.len())..]
                    .iter()
                    .map(|word| (*word).clone())
                    .collect();
                if !rest.is_empty() {
                    self.simple(
                        &Simple {
                            words: rest,
                            redirects: Vec::new(),
                            ..Simple::default()
                        },
                        cwd.map(Path::to_path_buf),
                    );
                }
                self.unreadable(
                    &joined(),
                    "start runs another program, which is not checked".into(),
                );
            }
            "cipher" => {
                if args.iter().any(|word| {
                    word.value
                        .as_deref()
                        .is_none_or(|value| value.to_ascii_lowercase().starts_with("/w"))
                }) {
                    self.ask("cipher /w overwrites the free space of a disk".into());
                } else {
                    self.uncertain("cipher changes the encryption of files".into());
                }
            }
            "diskpart" | "vssadmin" | "format-volume" | "clear-disk" | "initialize-disk"
            | "remove-partition" | "sdelete" => {
                self.ask(format!("{program} can erase disks, partitions or backups"));
            }
            _ => self.unreadable(
                &joined(),
                format!(
                    "{program} runs other programs or changes the system, which is not checked"
                ),
            ),
        }
    }

    /// `cmd [/d /s /q /v:on …] /c <command>` (Git Bash writes `//c`).
    fn nested_cmd(&mut self, args: &[&Word], cwd: Option<&Path>) {
        let mut delayed = false;
        for (index, word) in args.iter().enumerate() {
            let Some(value) = word.value.as_deref() else {
                self.ask(format!(
                    "cmd runs a command computed at run time ({})",
                    word.raw
                ));
                return;
            };
            let Some(flag) = value
                .strip_prefix('/')
                .map(|flag| flag.trim_start_matches('/'))
            else {
                break;
            };
            let lower = flag.to_ascii_lowercase();
            if lower.starts_with(['c', 'k', 'r']) {
                let mut parts = Vec::new();
                if flag.len() > 1 {
                    parts.push(flag[1..].to_string());
                }
                for word in &args[index + 1..] {
                    match &word.value {
                        Some(value) => parts.push(value.clone()),
                        None => {
                            self.ask(format!(
                                "cmd runs a command computed at run time ({})",
                                word.raw
                            ));
                            return;
                        }
                    }
                }
                let text = parts.join(" ");
                let text = text.trim();
                let text = text
                    .strip_prefix('"')
                    .and_then(|inner| inner.strip_suffix('"'))
                    .unwrap_or(text);
                if delayed {
                    self.ask("cmd /v expands !variables! that cannot be checked".into());
                }
                self.native(text, Dialect::Cmd, cwd.map(Path::to_path_buf));
                return;
            }
            if lower.starts_with('v') && !lower.ends_with("off") {
                delayed = true;
            }
        }
        self.ask("cmd reads commands that cannot be checked".into());
    }

    /// `powershell|pwsh [options] -Command <script>`, `-EncodedCommand`, `-File`.
    fn nested_powershell(&mut self, program: &str, args: &[&Word], cwd: Option<&Path>) {
        const WITH_VALUE: &[&str] = &[
            "executionpolicy",
            "ep",
            "windowstyle",
            "w",
            "workingdirectory",
            "wd",
            "version",
            "v",
            "inputformat",
            "if",
            "outputformat",
            "of",
            "o",
            "configurationname",
            "settingsfile",
            "custompipename",
            "psconsolefile",
        ];
        let mut index = 0;
        while let Some(word) = args.get(index) {
            let Some(value) = word.value.as_deref() else {
                self.ask(format!(
                    "{program} runs a command computed at run time ({})",
                    word.raw
                ));
                return;
            };
            let Some(option) = value.strip_prefix(['-', '/']).filter(|o| !o.is_empty()) else {
                // A bare word starts the command (powershell) or names a script (pwsh);
                // both are read as a command, which checks the most.
                self.powershell_command(program, &args[index..], cwd);
                return;
            };
            let name = option
                .split(':')
                .next()
                .unwrap_or(option)
                .to_ascii_lowercase();
            if matches!(name.as_str(), "e" | "ec")
                || (name.len() >= 2 && "encodedcommand".starts_with(&name))
            {
                self.ask(format!(
                    "{program} runs an encoded command, which cannot be checked"
                ));
                return;
            }
            if name == "f" || (name.len() >= 2 && "file".starts_with(&name)) {
                self.uncertain(format!(
                    "{program} runs a script file, which is not checked"
                ));
                return;
            }
            if name == "c" || (name.len() >= 3 && "command".starts_with(&name)) || name == "co" {
                self.powershell_command(program, &args[index + 1..], cwd);
                return;
            }
            index += if WITH_VALUE.iter().any(|known| {
                *known == name || (name.len() >= 3 && known.starts_with(name.as_str()))
            }) {
                2
            } else {
                1
            };
        }
        self.ask(format!("{program} reads commands that cannot be checked"));
    }

    fn powershell_command(&mut self, program: &str, words: &[&Word], cwd: Option<&Path>) {
        let parts: Option<Vec<&str>> = words.iter().map(|word| word.value.as_deref()).collect();
        match parts {
            None => self.ask(format!("{program} runs a command computed at run time")),
            Some(parts) if parts == ["-"] || parts.is_empty() => {
                self.ask(format!("{program} reads commands that cannot be checked"))
            }
            Some(parts) => self.native(
                &parts.join(" "),
                Dialect::PowerShell,
                cwd.map(Path::to_path_buf),
            ),
        }
    }

    /// A PowerShell or cmd script.
    fn native(&mut self, script: &str, dialect: Dialect, cwd: Option<PathBuf>) {
        if self.depth > 8 {
            self.out.destructive = true;
            self.ask("the command nests too deeply to check".into());
            return;
        }
        self.depth += 1;
        match win_shell::parse(script, dialect, &self.env.home_text) {
            Ok(parsed) => {
                let mut cwd = cwd;
                for command in &parsed.commands {
                    cwd = self.native_simple(command, dialect, cwd);
                }
            }
            Err(error) => {
                self.out.destructive = true;
                self.ask(format!(
                    "the {} command could not be checked ({error})",
                    dialect.label()
                ));
            }
        }
        self.depth -= 1;
        if let Some(word) = windows::risky_word(script) {
            self.out.destructive = true;
            self.ask(format!(
                "the {} command uses {word}, which deletes or erases data",
                dialect.label()
            ));
        }
    }

    /// One PowerShell or cmd statement; returns the working directory after it.
    fn native_simple(
        &mut self,
        command: &Simple,
        dialect: Dialect,
        cwd: Option<PathBuf>,
    ) -> Option<PathBuf> {
        for redirect in &command.redirects {
            if redirect.writes_file()
                && let Some(target) = &redirect.target
            {
                self.write_target(target, cwd.as_deref());
            }
        }
        let mut words = command.words.clone();
        let Some(first) = words.first() else {
            self.remote_words(command);
            return cwd;
        };
        let Some(value) = first.value.clone() else {
            self.remote_words(command);
            self.out.destructive = true;
            self.ask(format!(
                "the program to run is computed at run time ({})",
                first.raw
            ));
            return cwd;
        };
        // cmd reads `rd/s/q x` as `rd /s/q x`.
        if dialect == Dialect::Cmd
            && let Some(at) = value
                .get(1..)
                .and_then(|rest| rest.find('/'))
                .map(|at| at + 1)
            && value[..at].chars().all(|c| c.is_ascii_alphabetic())
        {
            let (name, option) = value.split_at(at);
            words[0] = literal(name);
            words.insert(1, literal(option));
        }
        let program = basename(words[0].value.as_deref().unwrap_or_default()).to_string();
        let args: Vec<&Word> = words[1..].iter().collect();
        let cwd_ref = cwd.as_deref();
        match (dialect, program.as_str()) {
            (_, "cd" | "chdir" | "set-location" | "sl" | "pushd" | "push-location") => {
                self.remote_words(command);
                let target = args.iter().find(|word| {
                    !word.value.as_deref().is_some_and(|value| {
                        value.len() > 1
                            && (value.starts_with('-')
                                || (dialect == Dialect::Cmd && value.starts_with('/')))
                    })
                });
                return match (target.and_then(|word| word.value.as_deref()), &cwd) {
                    (Some(value), Some(base)) if value != "-" => {
                        Some(self.env.resolve(Path::new(value), base))
                    }
                    (Some(value), None) if Path::new(value).is_absolute() => {
                        Some(self.env.resolve(Path::new(value), Path::new("/")))
                    }
                    _ => None,
                };
            }
            (_, "popd" | "pop-location") => {
                self.remote_words(command);
                return None;
            }
            (
                Dialect::PowerShell,
                "remove-item" | "ri" | "rm" | "rmdir" | "rd" | "del" | "erase",
            ) => {
                self.remote_words(command);
                self.powershell_delete(&args, cwd_ref);
            }
            (Dialect::Cmd, "rd" | "rmdir" | "del" | "erase") => {
                self.remote_words(command);
                self.out.destructive = true;
                let recursive = args.iter().any(|word| {
                    word.value.as_deref().is_some_and(|value| {
                        value.starts_with('/')
                            && value
                                .to_ascii_lowercase()
                                .split('/')
                                .any(|flag| flag == "s")
                    })
                });
                for word in &args {
                    if !word
                        .value
                        .as_deref()
                        .is_some_and(|value| value.starts_with('/'))
                    {
                        self.delete_target(word, recursive, cwd_ref);
                    }
                }
            }
            (
                Dialect::PowerShell,
                "set-content" | "add-content" | "ac" | "out-file" | "new-item" | "ni"
                | "tee-object" | "tee",
            ) => {
                self.remote_words(command);
                let parsed = powershell_args(
                    &args,
                    &[
                        "path",
                        "literalpath",
                        "filepath",
                        "value",
                        "encoding",
                        "itemtype",
                        "name",
                        "variable",
                    ],
                );
                for (name, word) in &parsed.named {
                    if matches!(*name, "path" | "literalpath" | "filepath") {
                        self.write_target(&powershell_path(word, *name == "literalpath"), cwd_ref);
                    }
                }
                for word in &parsed.positional {
                    self.write_target(&powershell_path(word, false), cwd_ref);
                }
            }
            (
                Dialect::PowerShell,
                "copy-item" | "cp" | "copy" | "cpi" | "move-item" | "mi" | "mv" | "move",
            ) => {
                self.remote_words(command);
                self.out.destructive = true;
                let moves = matches!(program.as_str(), "move-item" | "mi" | "mv" | "move");
                let parsed = powershell_args(
                    &args,
                    &[
                        "path",
                        "literalpath",
                        "destination",
                        "filter",
                        "include",
                        "exclude",
                    ],
                );
                let mut sources = Vec::new();
                let mut destination = None;
                for (name, word) in &parsed.named {
                    match *name {
                        "path" | "literalpath" => {
                            sources.push(powershell_path(word, *name == "literalpath"))
                        }
                        "destination" => destination = Some(powershell_path(word, true)),
                        _ => {}
                    }
                }
                let mut positional = parsed.positional.iter();
                if sources.is_empty()
                    && let Some(word) = positional.next()
                {
                    sources.push(powershell_path(word, false));
                }
                if destination.is_none()
                    && let Some(word) = positional.next()
                {
                    destination = Some(powershell_path(word, true));
                }
                if moves {
                    for source in &sources {
                        self.modify_target(source, cwd_ref);
                    }
                }
                match destination {
                    Some(destination) => self.write_target(&destination, cwd_ref),
                    None => self.write_target(&literal("."), cwd_ref),
                }
            }
            (Dialect::Cmd, "copy" | "move" | "xcopy" | "robocopy") => {
                self.remote_words(command);
                self.out.destructive = true;
                let operands: Vec<&Word> = args
                    .iter()
                    .copied()
                    .filter(|word| !word.value.as_deref().is_some_and(|v| v.starts_with('/')))
                    .collect();
                let options: Vec<String> = args
                    .iter()
                    .filter_map(|word| word.value.as_deref())
                    .filter(|value| value.starts_with('/'))
                    .map(str::to_ascii_lowercase)
                    .collect();
                let destination = if program == "robocopy" {
                    operands.get(1).copied()
                } else if operands.len() > 1 {
                    operands.last().copied()
                } else {
                    None
                };
                if program == "move" {
                    for source in &operands[..operands.len().saturating_sub(1)] {
                        self.modify_target(source, cwd_ref);
                    }
                }
                let destination = destination.cloned().unwrap_or_else(|| literal("."));
                // robocopy /MIR and /PURGE delete whatever the source lacks.
                if program == "robocopy"
                    && options
                        .iter()
                        .any(|option| matches!(option.as_str(), "/mir" | "/purge"))
                {
                    self.delete_target(&destination, true, cwd_ref);
                }
                self.write_target(&destination, cwd_ref);
            }
            (Dialect::PowerShell, "iex" | "invoke-expression") => {
                self.remote_words(command);
                self.out.destructive = true;
                let parts: Option<Vec<&str>> = args
                    .iter()
                    .filter(|word| {
                        !word.value.as_deref().is_some_and(|value| {
                            value.len() > 1 && "-command".starts_with(&value.to_ascii_lowercase())
                        })
                    })
                    .map(|word| word.value.as_deref())
                    .collect();
                match parts {
                    Some(parts) if !parts.is_empty() => {
                        self.native(&parts.join(" "), Dialect::PowerShell, cwd.clone())
                    }
                    _ => self.ask(format!("{program} runs a command that cannot be checked")),
                }
            }
            (Dialect::Cmd, "if" | "for") => {
                self.remote_words(command);
                self.out.destructive = true;
                self.ask(format!("cmd's {program} cannot be checked"));
            }
            (Dialect::Cmd, "call") => {
                let rest = Simple {
                    words: words[1..].to_vec(),
                    redirects: Vec::new(),
                    ..Simple::default()
                };
                return self.native_simple(&rest, dialect, cwd);
            }
            _ => {
                // Programs that mean the same in every shell (git, bash -c, cmd /c,
                // dd, format …) go through the POSIX rules.
                return self.simple(
                    &Simple {
                        words,
                        redirects: Vec::new(),
                        ..Simple::default()
                    },
                    cwd,
                );
            }
        }
        cwd
    }

    /// `Remove-Item` and its aliases.
    fn powershell_delete(&mut self, args: &[&Word], cwd: Option<&Path>) {
        self.out.destructive = true;
        let parsed = powershell_args(
            args,
            &[
                "path",
                "literalpath",
                "filter",
                "include",
                "exclude",
                "credential",
                "stream",
            ],
        );
        // `-r`, `-rec`, `-Recurse`; `-rf` too (PowerShell rejects it, but reading it as
        // recursive only checks more).
        let recursive = parsed.switches.iter().any(|name| name.starts_with('r'));
        let selective = parsed
            .named
            .iter()
            .any(|(name, _)| matches!(*name, "filter" | "include" | "exclude"));
        for (name, word) in &parsed.named {
            if matches!(*name, "path" | "literalpath") {
                let target = powershell_path(word, *name == "literalpath");
                self.delete_target_with(&target, recursive, selective, cwd);
            }
        }
        for word in &parsed.positional {
            let target = powershell_path(word, false);
            self.delete_target_with(&target, recursive, selective, cwd);
        }
    }
}

/// A literal word.
#[cfg(windows)]
fn literal(text: &str) -> Word {
    Word {
        raw: text.to_string(),
        value: Some(text.to_string()),
        glob_at: None,
        ..Word::default()
    }
}

/// A PowerShell item path as a file-system path: the `FileSystem::` provider prefix
/// dropped; a path on another provider's drive (`HKCU:`, `Env:`, `Temp:`) cannot be
/// checked. `-LiteralPath` has no wildcards.
#[cfg(windows)]
fn powershell_path(word: &Word, literal_path: bool) -> Word {
    let mut word = word.clone();
    if let Some(value) = word.value.clone() {
        let lower = value.to_ascii_lowercase();
        let value = match lower.find("filesystem::") {
            Some(at) => value[at + "filesystem::".len()..].to_string(),
            None => value,
        };
        let drive_len = value.find(':').unwrap_or(0);
        if drive_len > 1
            && value[..drive_len]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            word.value = None;
            word.glob_at = None;
            return word;
        }
        word.glob_at = if literal_path {
            None
        } else {
            value.find(['*', '?', '['])
        };
        word.value = Some(value);
    }
    word
}

/// PowerShell arguments: `-Name value` and `-Name:value` for the parameters in
/// `with_value` (an unambiguous prefix of two letters or more counts), switches, and
/// positional words. A parameter not recognised is read as a switch, so its value
/// becomes a positional word, which is checked as a path: the safe direction.
#[cfg(windows)]
struct PowerShellArgs {
    named: Vec<(&'static str, Word)>,
    switches: Vec<String>,
    positional: Vec<Word>,
}

#[cfg(windows)]
fn powershell_args(args: &[&Word], with_value: &[&'static str]) -> PowerShellArgs {
    let mut out = PowerShellArgs {
        named: Vec::new(),
        switches: Vec::new(),
        positional: Vec::new(),
    };
    let mut iter = args.iter();
    while let Some(word) = iter.next() {
        let parameter = word.value.as_deref().filter(|value| {
            value.len() > 1
                && value.starts_with('-')
                && !value[1..].starts_with(|c: char| c.is_ascii_digit())
        });
        let Some(parameter) = parameter else {
            out.positional.push((*word).clone());
            continue;
        };
        let (name, inline) = match parameter[1..].split_once(':') {
            Some((name, value)) => (name.to_ascii_lowercase(), Some(value)),
            None => (parameter[1..].to_ascii_lowercase(), None),
        };
        let matches: Vec<&'static str> = with_value
            .iter()
            .copied()
            .filter(|full| *full == name || (name.len() >= 2 && full.starts_with(name.as_str())))
            .collect();
        let full = match matches.as_slice() {
            [one] => Some(*one),
            many => many.iter().copied().find(|full| *full == name),
        };
        match full {
            Some(full) => {
                let value = match inline {
                    Some(text) => Some(literal(text)),
                    None => iter.next().map(|word| (*word).clone()),
                };
                if let Some(value) = value {
                    out.named.push((full, value));
                }
            }
            None => out.switches.push(name),
        }
    }
    out
}

// The rules for Unix paths (`/`, `~/Library`, `/dev`); Windows has its own below.
#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests;
