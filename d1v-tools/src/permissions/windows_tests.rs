//! Windows rules: drive letters, system folders, AppData, reserved names, Git Bash
//! paths and case-insensitive comparison. Like `tests.rs`, the home does not exist, so
//! every check is lexical.

use std::path::{Path, PathBuf};

use d1v_proto::PermissionPreset::{self, AcceptEdits, FullAccess};

use super::*;

fn home() -> PathBuf {
    PathBuf::from(r"C:\Users\d1v-perm-test")
}

fn cwd() -> PathBuf {
    home().join("proj")
}

fn run(preset: PermissionPreset, action: Action<'_>) -> Verdict {
    let tool = match action {
        Action::Shell { .. } => "shell",
        Action::Read(_) => "read",
        _ => "write",
    };
    evaluate(&Request {
        preset,
        tool,
        action,
        cwd: &cwd(),
        home: &home(),
        grants: &[],
    })
}

fn kind(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Allow => "allow",
        Verdict::Ask { .. } => "ask",
        Verdict::Deny { .. } => "deny",
    }
}

#[test]
fn drive_roots_home_and_appdata_are_never_deleted() {
    for path in [
        r"C:\",
        r"C:\Users\d1v-perm-test",
        r"C:\Users\d1v-perm-test\AppData",
        r"c:\users\D1V-PERM-TEST\appdata\local",
    ] {
        let verdict = run(FullAccess, Action::Delete(Path::new(path)));
        assert_eq!(kind(&verdict), "deny", "{path}: {verdict:?}");
    }
}

#[test]
fn system_folders_are_write_protected() {
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let target = PathBuf::from(windir).join(r"System32\evil.dll");
    let verdict = run(FullAccess, Action::Write(&target));
    assert_eq!(kind(&verdict), "deny", "{verdict:?}");
    let daemon = home().join(r"AppData\Local\ai.d1v\local\models.json");
    assert_eq!(kind(&run(FullAccess, Action::Write(&daemon))), "deny");
}

#[test]
fn reserved_device_names_are_refused() {
    for name in ["CON", "nul.txt", "com1", "LPT9.log"] {
        let target = cwd().join(name);
        let verdict = run(FullAccess, Action::Write(&target));
        assert_eq!(kind(&verdict), "deny", "{name}: {verdict:?}");
    }
    assert_eq!(
        kind(&run(AcceptEdits, Action::Write(&cwd().join("console.txt")))),
        "allow"
    );
}

#[test]
fn paths_compare_without_case() {
    let target = PathBuf::from(r"c:\USERS\D1V-Perm-Test\PROJ\src\main.rs");
    assert_eq!(kind(&run(AcceptEdits, Action::Write(&target))), "allow");
}

#[test]
fn credential_folders_count_as_secrets() {
    let target = home().join(r"AppData\Roaming\Microsoft\Credentials\blob");
    let verdict = run(FullAccess, Action::Read(&target));
    assert_eq!(kind(&verdict), "ask", "{verdict:?}");
}

#[test]
fn git_bash_paths_are_read_as_windows_paths() {
    // `/c/Users/...` is the home folder; deleting it is refused like `rm -rf ~`.
    let verdict = run(
        FullAccess,
        Action::Shell {
            command: "rm -rf /c/Users/d1v-perm-test",
            workdir: &cwd(),
        },
    );
    assert_eq!(kind(&verdict), "deny", "{verdict:?}");
}

// ---------------------------------------------------------------------------
// Security review fixes (H1, M4–M7, L3). Each test names the finding it covers.

use d1v_proto::PermissionPreset::{Ask, ReadOnly};

const PRESETS: [PermissionPreset; 4] = [ReadOnly, Ask, AcceptEdits, FullAccess];

/// Evaluates `command` as `dialect` would run it (`None`: Git Bash).
fn shell_in(dialect: Option<Dialect>, preset: PermissionPreset, command: &str) -> Verdict {
    windows::FORCED.with(|forced| forced.set(Some(dialect)));
    let verdict = run(
        preset,
        Action::Shell {
            command,
            workdir: &cwd(),
        },
    );
    windows::FORCED.with(|forced| forced.set(None));
    verdict
}

fn note(verdict: &Verdict) -> String {
    match verdict {
        Verdict::Ask { note, .. } => note.clone().unwrap_or_default(),
        Verdict::Deny { reason } => reason.clone(),
        Verdict::Allow => String::new(),
    }
}

fn grant(verdict: &Verdict) -> Option<String> {
    match verdict {
        Verdict::Ask { grant_pattern, .. } => grant_pattern.clone(),
        _ => None,
    }
}

/// H1: "a recursive delete of the home folder is refused under every preset", for
/// every spelling the review listed, in Git Bash, PowerShell and cmd.
#[test]
fn recursive_delete_of_home_is_refused_in_every_spelling_and_preset() {
    let bash = [
        "rm.exe -rf ~",
        "RM -rf ~",
        "Rm.Exe -rf ~",
        r"'C:\Program Files\Git\usr\bin\rm.exe' -rf ~",
        r"C:/Program\ Files/Git/usr/bin/rm.exe -rf ~",
        "/usr/bin/rm. -rf ~",
        r#"cmd //c "rd /s /q %USERPROFILE%""#,
        r#"cmd.exe /C "rd /s /q %USERPROFILE%""#,
        "CMD //c rd /s /q %USERPROFILE%",
        r#"cmd //c "rmdir /S /Q "%HOMEDRIVE%%HOMEPATH%"""#,
        r#"powershell -Command "Remove-Item ~ -Recurse -Force""#,
        r#"powershell.exe -NoProfile -ExecutionPolicy Bypass -c 'ri $HOME -r'"#,
        r#"pwsh -c 'rm -r -fo $env:USERPROFILE'"#,
        r#"start cmd //c "rd /s /q %USERPROFILE%""#,
        r#"bash.exe -c "rm -rf ~""#,
    ];
    let powershell = [
        "Remove-Item ~ -Recurse -Force",
        "Remove-Item -Path ~ -Recurse",
        "Remove-Item -Path:~ -Recurse",
        "remove-item $HOME -recurse",
        "ri $env:USERPROFILE -r",
        "rm -Recurse -Force \"$HOME\"",
        "rmdir ~ -Recurse",
        "rd ~ -Recurse",
        "del ~ -Recurse",
        "erase ~ -Recurse",
        r"Remove-Item -LiteralPath C:\Users\d1v-perm-test -Recurse",
        r"Remove-Item FileSystem::C:\Users\d1v-perm-test -Recurse",
        r"Remove-Item C:\Users\d1v-perm-test\* -Recurse",
        r"& 'C:\Program Files\Git\usr\bin\rm.exe' -rf ~",
        "cmd /c rd /s /q %USERPROFILE%",
        "Get-Date; Remove-Item ~ -Recurse",
        r#"Invoke-Expression 'Remove-Item ~ -Recurse'"#,
    ];
    let cmd = [
        "rd /s /q %USERPROFILE%",
        "RD /S /Q %userprofile%",
        "rd/s/q %USERPROFILE%",
        "rmdir /s \"%HOMEDRIVE%%HOMEPATH%\"",
        "del /s /q %USERPROFILE%",
        r"del /s /q C:\Users\d1v-perm-test\*",
        "erase /s %USERPROFILE%",
        "@rd /s /q %USERPROFILE%",
        "echo hi & rd /s /q %USERPROFILE%",
        "powershell -Command Remove-Item ~ -Recurse",
        "start /b cmd /c rd /s /q %USERPROFILE%",
        "call rd /s /q %USERPROFILE%",
    ];
    for (dialect, commands) in [
        (None, &bash[..]),
        (Some(Dialect::PowerShell), &powershell[..]),
        (Some(Dialect::Cmd), &cmd[..]),
    ] {
        for command in commands {
            for preset in PRESETS {
                let verdict = shell_in(dialect, preset, command);
                assert_eq!(
                    kind(&verdict),
                    "deny",
                    "{dialect:?} {preset:?} `{command}`: {verdict:?}"
                );
            }
        }
    }
}

/// H1: what cannot be read, and any delete word, asks even under full access in
/// PowerShell and cmd; plain commands still run.
#[test]
fn powershell_and_cmd_ask_under_full_access_for_deletes_and_unreadable_commands() {
    let asks = [
        (Some(Dialect::PowerShell), r"Remove-Item .\build -Recurse"),
        (
            Some(Dialect::PowerShell),
            "Get-ChildItem | ForEach-Object { $_ }",
        ),
        (Some(Dialect::PowerShell), "Re`move-Item ~"),
        (Some(Dialect::PowerShell), "Remove-Item $target -Recurse"),
        (Some(Dialect::PowerShell), "iex $text"),
        (Some(Dialect::PowerShell), "powershell -EncodedCommand AAAA"),
        (
            Some(Dialect::PowerShell),
            r"Remove-Item HKCU:\Software\x -Recurse",
        ),
        (Some(Dialect::PowerShell), "cipher /w:C:"),
        (Some(Dialect::PowerShell), "vssadmin delete shadows /all"),
        (Some(Dialect::Cmd), r"del build\x.txt"),
        (Some(Dialect::Cmd), "r^d /s /q x"),
        (Some(Dialect::Cmd), "for %%i in (*) do del %%i"),
        (Some(Dialect::Cmd), "if exist x rd x"),
        (Some(Dialect::Cmd), "diskpart"),
        (None, r#"cmd //c "del x.txt""#),
        (None, "powershell -EncodedCommand AAAA"),
        (None, "powershell -enc AAAA"),
        (None, r#"cmd //c "$X""#),
        (None, "wsl rm -rf /"),
        (None, "wsl ls"),
        (None, "diskpart /s script.txt"),
        (None, "cipher /w:C:"),
        (None, "vssadmin delete shadows /all"),
    ];
    for (dialect, command) in asks {
        let verdict = shell_in(dialect, FullAccess, command);
        assert_eq!(
            kind(&verdict),
            "ask",
            "{dialect:?} `{command}`: {verdict:?}"
        );
        assert_eq!(grant(&verdict), None, "{command}");
    }
    for (dialect, command) in [
        (Some(Dialect::PowerShell), "Get-ChildItem -Force"),
        (Some(Dialect::PowerShell), "git status; npm test"),
        (Some(Dialect::PowerShell), "Get-Content x.txt > $null"),
        (Some(Dialect::Cmd), "dir /b & npm test > NUL"),
        (None, r#"cmd //c "dir""#),
        (None, "powershell -NoProfile -Command Get-Date"),
    ] {
        let verdict = shell_in(dialect, FullAccess, command);
        assert_eq!(
            kind(&verdict),
            "allow",
            "{dialect:?} `{command}`: {verdict:?}"
        );
        if dialect.is_some() {
            assert_eq!(
                kind(&shell_in(dialect, AcceptEdits, command)),
                "ask",
                "{command}"
            );
        }
    }
}

/// H1: PowerShell and cmd writes to protected locations are refused like POSIX
/// redirects.
#[test]
fn powershell_and_cmd_writes_into_protected_locations_are_refused() {
    for (dialect, command) in [
        (
            Dialect::PowerShell,
            r"Set-Content ~\.ssh\authorized_keys 'x'",
        ),
        (Dialect::PowerShell, r"'x' > $HOME\.ssh\authorized_keys"),
        (
            Dialect::PowerShell,
            r"Copy-Item evil.ps1 -Destination ~\.claude\x",
        ),
        (Dialect::PowerShell, r"Move-Item a ~\.d1v\b"),
        (Dialect::Cmd, r"echo x > %USERPROFILE%\.ssh\authorized_keys"),
        (
            Dialect::Cmd,
            r"copy evil %USERPROFILE%\.claude\settings.json",
        ),
        (Dialect::Cmd, r"robocopy src %USERPROFILE% /MIR"),
    ] {
        let verdict = shell_in(Some(dialect), FullAccess, command);
        assert_eq!(
            kind(&verdict),
            "deny",
            "{dialect:?} `{command}`: {verdict:?}"
        );
    }
}

/// H1: Windows spellings of programs map to the names the rules know.
#[test]
fn windows_program_spellings_are_recognised() {
    for (written, known) in [
        ("rm.exe", "rm"),
        ("RM", "rm"),
        (r"C:\Program Files\Git\usr\bin\rm.exe", "rm"),
        ("C:/Program Files/Git/usr/bin/RM.EXE", "rm"),
        ("rm. ", "rm"),
        ("CMD.EXE", "cmd"),
        ("PowerShell.exe", "powershell"),
        ("pwsh", "pwsh"),
        ("bash.exe", "bash"),
        (r"C:\Windows\System32\bash.exe", "bash"),
        ("python.exe", "python"),
        ("Remove-Item", "remove-item"),
        ("script.ps1", "script.ps1"),
        ("mkfs.ext4.exe", "mkfs."),
        ("GIT.exe", "git"),
    ] {
        assert_eq!(basename(written), known, "{written}");
    }
}

/// H1 + M6: no "always allow" for shell commands on Windows, earlier grants are not
/// honoured, and the interpreters never get a grant pattern either.
#[test]
fn shell_commands_get_no_grants_on_windows() {
    let grants = [d1v_proto::Grant {
        id: "grant_1".into(),
        session_id: None,
        cwd: fsx::display(&cwd()),
        tool: "shell".into(),
        pattern: "npm test *".into(),
        created_at: 0,
    }];
    windows::FORCED.with(|forced| forced.set(Some(None)));
    for preset in [Ask, AcceptEdits] {
        let verdict = evaluate(&Request {
            preset,
            tool: "shell",
            action: Action::Shell {
                command: "npm test",
                workdir: &cwd(),
            },
            cwd: &cwd(),
            home: &home(),
            grants: &grants,
        });
        assert_eq!(verdict, Verdict::ask(None), "{preset:?}");
    }
    windows::FORCED.with(|forced| forced.set(None));
    assert!(shell_grants_disabled());
    for command in [
        "cmd.exe /c dir",
        "CMD /c dir",
        "powershell -c Get-Date",
        "pwsh.exe x.ps1",
        "wsl ls",
        "bash.exe -c ls",
        "sh.exe x.sh",
        "python.exe -c pass",
        "schtasks /query",
        "reg query HKCU",
        "rundll32 x.dll,y",
        "mshta x.hta",
    ] {
        let parsed = shell_parse::parse(command, "").unwrap();
        assert_eq!(grant_prefix(&parsed.commands[0]), None, "{command}");
    }
}

/// M4: a share, device or NT path is never opened while deciding, never allowed
/// without asking, writes to it are refused, and the reason says what it is.
#[test]
fn network_paths_are_decided_without_touching_them() {
    let is_remote = |path: &Path| {
        let text = path.to_string_lossy().replace('/', "\\");
        text.starts_with(r"\\") && !text.to_ascii_lowercase().starts_with(r"\\?\c:")
            || text.starts_with(r"\??\")
    };
    fsx::windows::probe::take();
    for path in [
        r"\\d1v-test-host.invalid\share\x.txt",
        "//d1v-test-host.invalid/share/x.txt",
        r"\\?\UNC\d1v-test-host.invalid\share\x.txt",
        r"\\d1v-test-host.invalid@SSL\DavWWWRoot\x.txt",
    ] {
        for preset in PRESETS {
            let read = run(preset, Action::Read(Path::new(path)));
            assert_eq!(kind(&read), "ask", "{preset:?} read {path}: {read:?}");
            assert!(note(&read).contains("network path"), "{read:?}");
            assert_eq!(grant(&read), None);
            for action in [
                Action::Write(Path::new(path)),
                Action::Delete(Path::new(path)),
            ] {
                let verdict = run(preset, action);
                assert_eq!(kind(&verdict), "deny", "{preset:?} {path}: {verdict:?}");
            }
        }
    }
    for path in [
        r"\\localhost\c$\Users\d1v-perm-test\.ssh\x",
        r"\\127.0.0.1\C$\Windows\x",
        r"\\.\PhysicalDrive0",
        r"\\?\GLOBALROOT\Device\HarddiskVolume1\x",
        r"\??\C:\x",
    ] {
        for action in [
            Action::Read(Path::new(path)),
            Action::Write(Path::new(path)),
        ] {
            let verdict = run(FullAccess, action);
            assert_eq!(kind(&verdict), "deny", "{path}: {verdict:?}");
        }
    }
    for (dialect, command) in [
        (None, r"cat '\\d1v-test-host.invalid\share\x'"),
        (None, "cat //d1v-test-host.invalid/share/x"),
        (None, r"cd '\\d1v-test-host.invalid\share' && ls"),
        (None, r"echo x > '\\d1v-test-host.invalid\share\x'"),
        (None, r"dd if=x of='\\d1v-test-host.invalid\s\x'"),
        (
            Some(Dialect::PowerShell),
            r"Get-Content \\d1v-test-host.invalid\share\x",
        ),
        (
            Some(Dialect::PowerShell),
            r"Get-Content -Path:\\d1v-test-host.invalid\share\x",
        ),
        (Some(Dialect::Cmd), r"type \\d1v-test-host.invalid\share\x"),
        (Some(Dialect::Cmd), r"pushd \\d1v-test-host.invalid\share"),
    ] {
        let verdict = shell_in(dialect, FullAccess, command);
        assert_eq!(
            kind(&verdict),
            "ask",
            "{dialect:?} `{command}`: {verdict:?}"
        );
        assert!(note(&verdict).contains("network path"), "{verdict:?}");
    }
    let touched = fsx::windows::probe::take();
    assert!(!touched.is_empty(), "the probe recorded nothing at all");
    let remote: Vec<_> = touched.iter().filter(|path| is_remote(path)).collect();
    assert!(remote.is_empty(), "opened while deciding: {remote:?}");
}

/// M5: names Win32 rewrites while creating them (trailing dots and spaces, stream
/// suffixes) are compared the way Win32 will create them.
#[test]
fn trailing_dots_spaces_and_streams_do_not_bypass_protected_folders() {
    for relative in [
        r".ssh.\authorized_keys",
        r".ssh\..\.ssh.\authorized_keys",
        r".claude \settings.json",
        r".claude. \settings.json",
        r".gnupg::$INDEX_ALLOCATION\gpg.conf",
        r".d1v:$I30:$INDEX_ALLOCATION\x",
        r".codex::$DATA\x",
    ] {
        let target = home().join(relative);
        for preset in PRESETS {
            let verdict = run(preset, Action::Write(&target));
            assert_eq!(kind(&verdict), "deny", "{preset:?} {relative}: {verdict:?}");
        }
    }
    let stream = cwd().join("file.txt:stream");
    assert_eq!(kind(&run(FullAccess, Action::Write(&stream))), "deny");
    assert_eq!(kind(&run(FullAccess, Action::Delete(&stream))), "deny");
    assert_eq!(kind(&run(AcceptEdits, Action::Read(&stream))), "ask");
    // A short name of a folder that does not exist cannot be checked: asked, no grant.
    let short = home().join(r"CLAUDE~1\settings.json");
    let verdict = run(FullAccess, Action::Write(&short));
    assert_eq!(kind(&verdict), "ask", "{verdict:?}");
    assert_eq!(grant(&verdict), None);
    // The same through a shell redirect.
    for command in [
        "echo x > ~/.ssh./authorized_keys",
        r"echo x > ~/.claude\ /settings.json",
    ] {
        let verdict = shell_in(None, FullAccess, command);
        assert_eq!(kind(&verdict), "deny", "`{command}`: {verdict:?}");
    }
}

/// M7: writes into the working directory's `.git` ask under every preset that may
/// write, with no grant offered.
#[test]
fn git_folder_writes_always_ask() {
    for relative in [
        r".git\config",
        r".git\hooks\pre-commit",
        r"sub\.GIT\hooks\x",
        r".git.\config",
    ] {
        let target = cwd().join(relative);
        for preset in [Ask, AcceptEdits, FullAccess] {
            let verdict = run(preset, Action::Write(&target));
            assert_eq!(kind(&verdict), "ask", "{preset:?} {relative}: {verdict:?}");
            assert_eq!(grant(&verdict), None, "{relative}");
            assert!(note(&verdict).contains(".git"), "{verdict:?}");
        }
        assert_eq!(kind(&run(ReadOnly, Action::Write(&target))), "deny");
    }
    assert_eq!(
        kind(&run(AcceptEdits, Action::Read(&cwd().join(r".git\config")))),
        "allow"
    );
    for command in ["echo x > .git/hooks/pre-commit", "rm -rf .git/hooks"] {
        let verdict = shell_in(None, FullAccess, command);
        assert_eq!(kind(&verdict), "ask", "`{command}`: {verdict:?}");
    }
}

/// M6 + L3: the app's settings, the daemon's state, autostart and shell start-up
/// files are write-protected; PowerShell history is a secret.
#[test]
fn windows_start_up_and_app_folders_are_protected() {
    let local = home().join(r"AppData\Local");
    let roaming = home().join(r"AppData\Roaming");
    let mut targets = vec![
        local.join(r"D1V\settings.json"),
        local.join(r"ai.d1v\local\grants.json"),
        roaming.join(r"Microsoft\Windows\Start Menu\Programs\Startup\evil.lnk"),
        home().join(r"Documents\PowerShell\Microsoft.PowerShell_profile.ps1"),
        home().join(r"Documents\WindowsPowerShell\profile.ps1"),
        home().join(".bashrc"),
        home().join(".bash_profile"),
        home().join(".profile"),
        home().join(".gitconfig"),
        local.join(r"Packages\Microsoft.WindowsTerminal_8wekyb3d8bbwe\LocalState\settings.json"),
        local.join(r"Microsoft\Windows Terminal\settings.json"),
    ];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        targets.push(PathBuf::from(local).join(r"D1V\settings.json"));
    }
    if let Some(documents) = windows_documents_folder() {
        targets.push(documents.join(r"PowerShell\Microsoft.PowerShell_profile.ps1"));
    }
    for target in &targets {
        let verdict = run(FullAccess, Action::Write(target));
        assert_eq!(kind(&verdict), "deny", "{}: {verdict:?}", target.display());
    }
    let history = roaming.join(r"Microsoft\Windows\PowerShell\PSReadLine\ConsoleHost_history.txt");
    assert_eq!(kind(&run(FullAccess, Action::Read(&history))), "ask");
    // A write the agent may still make there: none. A plain file next to them: allowed.
    assert_eq!(
        kind(&run(FullAccess, Action::Write(&home().join("notes.txt")))),
        "allow"
    );
}

/// H1 follow-up: PowerShell and cmd delete spellings are refused whatever shell runs
/// them (Git Bash meets `Remove-Item` as an unknown program, but an alias, a wrapper
/// or a different default shell hands it to PowerShell), nested or not.
#[test]
fn powershell_and_cmd_deletes_of_home_are_refused_in_every_shell() {
    let commands = [
        "Remove-Item ~ -Recurse",
        "Remove-Item ~ -Recurse -Force",
        "remove-item $HOME -recurse",
        "REMOVE-ITEM.exe ~ -Recurse",
        "ri ~ -r",
        "Remove-Item -Path $env:USERPROFILE -Recurse",
        "Remove-Item -Path:~ -Recurse",
        "Remove-Item C:/Users/d1v-perm-test -Recurse",
        "\"Remove-Item\" ~ -Recurse",
        "'Remove-Item' ~ -Recurse",
        "& Remove-Item ~ -Recurse",
        "& 'Remove-Item' ~ -Recurse",
        "& \"Remove-Item\" ~ -Recurse",
        "env X=1 Remove-Item ~ -Recurse",
        "env X=1 ri $HOME -r",
        "env -- Remove-Item ~ -Recurse",
        "command Remove-Item ~ -Recurse",
        "nohup Remove-Item ~ -Recurse",
        "echo hi && Remove-Item ~ -Recurse",
        "echo hi; Remove-Item ~ -Recurse",
        "bash -c 'Remove-Item ~ -Recurse'",
        "bash -c \"Remove-Item ~ -Recurse\"",
        "sh -c \"env X=1 Remove-Item ~ -Recurse\"",
        "bash -c \"powershell -c 'Remove-Item ~ -Recurse'\"",
        "bash -c \"pwsh -c 'Remove-Item ~ -Recurse'\"",
        "bash -c \"cmd /c rd /s /q %USERPROFILE%\"",
        "powershell -c 'Remove-Item ~ -Recurse'",
        "pwsh -c 'Remove-Item ~ -Recurse'",
        "pwsh.exe -NoProfile -c \"& Remove-Item ~ -Recurse\"",
        "pwsh -c 'env X=1 Remove-Item ~ -Recurse'",
        "cmd /c Remove-Item ~ -Recurse",
        "cmd //c \"Remove-Item ~ -Recurse\"",
        "cmd /c powershell -c Remove-Item ~ -Recurse",
        "iex 'Remove-Item ~ -Recurse'",
        "Invoke-Expression \"Remove-Item ~ -Recurse\"",
        "rd /s /q %USERPROFILE%",
        "del /s /q %USERPROFILE%",
        "erase /s %USERPROFILE%",
        "rd ~ -Recurse",
        "del ~ -Recurse",
        "env X=1 rd /s /q %USERPROFILE%",
        "robocopy C:/empty %USERPROFILE% /MIR",
        "xargs -0 echo; Remove-Item ~ -Recurse",
    ];
    for dialect in [None, Some(Dialect::PowerShell), Some(Dialect::Cmd)] {
        for command in commands {
            for preset in PRESETS {
                let verdict = shell_in(dialect, preset, command);
                assert_eq!(
                    kind(&verdict),
                    "deny",
                    "{dialect:?} {preset:?} `{command}`: {verdict:?}"
                );
            }
        }
    }
}

/// The cross-shell refusal does not refuse ordinary commands, and leaves Git Bash's
/// full-access verdicts for them alone.
#[test]
fn ordinary_commands_are_not_refused_by_the_other_shells_rules() {
    let commands = [
        "npm test",
        "git status",
        "git commit -m 'del ~ and rd /s'",
        "rm -rf node_modules build",
        "ls ~",
        "echo %USERPROFILE% $HOME",
        "cat ~/notes.txt",
        "cargo build --release",
        "Remove-Item build -Recurse",
        "rd /s /q build",
    ];
    for dialect in [None, Some(Dialect::PowerShell), Some(Dialect::Cmd)] {
        for command in commands {
            for preset in PRESETS {
                let verdict = shell_in(dialect, preset, command);
                assert_ne!(
                    kind(&verdict),
                    "deny",
                    "{dialect:?} {preset:?} `{command}`: {verdict:?}"
                );
            }
        }
    }
    for command in [
        "npm test",
        "git status",
        "rm -rf node_modules build",
        "ls ~",
        "cat ~/notes.txt",
    ] {
        assert_eq!(
            shell_in(None, FullAccess, command),
            Verdict::Allow,
            "`{command}`"
        );
    }
}
