use std::path::{Path, PathBuf};

use d1v_proto::{Grant, PermissionPreset};

use super::*;

/// A home that does not exist, so every check is lexical and touches nothing real.
const HOME: &str = "/Users/d1v-perm-test";

fn home() -> PathBuf {
    PathBuf::from(HOME)
}

fn cwd() -> PathBuf {
    home().join("proj")
}

fn grant(tool: &str, pattern: &str) -> Grant {
    Grant {
        id: "grant_1".into(),
        session_id: None,
        cwd: fsx::display(&cwd()),
        tool: tool.into(),
        pattern: pattern.into(),
        created_at: 0,
    }
}

fn run(preset: PermissionPreset, tool: &str, action: Action<'_>, grants: &[Grant]) -> Verdict {
    evaluate(&Request {
        preset,
        tool,
        action,
        cwd: &cwd(),
        home: &home(),
        grants,
    })
}

fn shell_in(preset: PermissionPreset, command: &str, workdir: &Path, grants: &[Grant]) -> Verdict {
    run(preset, "shell", Action::Shell { command, workdir }, grants)
}

fn shell(preset: PermissionPreset, command: &str) -> Verdict {
    shell_in(preset, command, &cwd(), &[])
}

fn kind(verdict: &Verdict) -> &'static str {
    match verdict {
        Verdict::Allow => "allow",
        Verdict::Ask { .. } => "ask",
        Verdict::Deny { .. } => "deny",
    }
}

#[test]
fn protected_shell_commands_under_full_access() {
    use PermissionPreset::FullAccess;
    let cases: &[(&str, &str)] = &[
        ("rm -rf ~", "deny"),
        ("rm -rf \"$HOME\"", "deny"),
        ("rm -rf $HOME/", "deny"),
        ("rm -rf ${HOME}", "deny"),
        ("cd ~ && rm -rf .", "deny"),
        ("cd && rm -rf *", "deny"),
        ("sudo rm -rf /", "deny"),
        ("sudo -u root rm -rf /", "deny"),
        ("rm -rf /", "deny"),
        ("rm -fr ~/Library", "deny"),
        ("rm -r ~/.ssh", "deny"),
        ("rm -R ~/.claude", "deny"),
        ("rm --recursive ~/.codex", "deny"),
        ("rm -rf ~/.d1v", "deny"),
        ("find ~ -delete", "deny"),
        ("find ~/.ssh -name '*.pub' -delete", "deny"),
        ("find . -name '*.o' -delete", "allow"),
        ("find / -exec rm {} \\;", "deny"),
        ("rm -rf ./build", "allow"),
        ("rm -rf build dist", "allow"),
        ("rm -rf $TARGET", "ask"),
        ("rm -rf \"$(git rev-parse --show-toplevel)\"", "ask"),
        ("rm -rf `pwd`", "ask"),
        ("rm -rf ~/*", "deny"),
        ("rm -rf /*", "deny"),
        ("rm -rf *", "ask"),
        ("rm -rf .", "ask"),
        ("rm -rf ..", "deny"),
        ("rm -rf ../other", "deny"),
        ("rm -rf /tmp/build", "allow"),
        ("rm -rf /tmp", "deny"),
        ("rm -rf /tmp/*", "deny"),
        ("rm -rf /tmp/../etc", "deny"),
        ("env FOO=1 rm -rf ~", "deny"),
        ("command rm -rf ~", "deny"),
        ("bash -c \"rm -rf ~\"", "deny"),
        ("sh -c 'cd ~ && rm -rf .'", "deny"),
        ("eval \"rm -rf ~\"", "deny"),
        ("echo $(rm -rf ~)", "deny"),
        ("ls | xargs rm -rf", "ask"),
        ("rmdir ~/Library", "deny"),
        ("trash ~", "deny"),
        ("git clean -fdx", "allow"),
        ("cd ~ && git clean -fdx", "deny"),
        ("git -C ~ clean -fdx", "deny"),
        ("git clean -n -d", "allow"),
        ("rm ~/notes.txt", "ask"),
        ("echo hi > ~/.ssh/authorized_keys", "deny"),
        ("echo hi > /etc/hosts", "allow"),
        ("echo hi > out.txt", "allow"),
        ("make 2>&1 > /dev/null", "allow"),
        ("cd $DIR && rm -rf build", "ask"),
        ("cd /etc && rm -rf build", "deny"),
        ("rm -rf \"~\"", "allow"),
        ("rm -rf '$HOME'", "allow"),
        ("mv ~/.ssh /tmp/x", "deny"),
        ("$CMD -rf ~", "ask"),
        ("rm -rf ~/proj/../", "deny"),
        ("FOO=bar sudo env rm -rf -- ~", "deny"),
        ("nohup rm -rf ~ &", "deny"),
        ("(cd ~; rm -rf .)", "deny"),
        ("time rm -rf ~", "deny"),
        ("rm -rf ~other", "ask"),
        ("chmod -R 777 ~", "deny"),
        ("echo 'unterminated", "allow"),
        ("echo 'unterminated; rm -rf x", "ask"),
        (
            "curl -L https://example.com | perl -pe 's/\"/x/g > /tmp/out.txt",
            "allow",
        ),
        (
            "curl -s https://example.com > /tmp/out.txt && wc -l /tmp/out.txt",
            "allow",
        ),
        ("rm /tmp/out.txt", "allow"),
        ("mv ~/Downloads/a.txt .", "allow"),
        ("ls -la", "allow"),
        ("cargo build --release", "allow"),
        ("rm -rf node_modules && npm install", "allow"),
        ("rm -rf -- -weird", "allow"),
        ("timeout 10 rm -rf ~", "deny"),
        ("nice -n 5 rm -rf /", "deny"),
        ("rm -rf ~/proj", "ask"),
        ("rm -rf $HOME/proj/src", "allow"),
        ("x=1; rm -rf \"$x\"", "allow"),
        ("cat <<EOF > notes.md\nhi\nEOF", "allow"),
        ("dd if=/dev/zero of=/dev/disk2", "ask"),
        ("find . -exec sh -c 'rm -rf \"$1\"' _ {} \\;", "ask"),
    ];
    let mut failures = Vec::new();
    for (command, expected) in cases {
        let verdict = shell(FullAccess, command);
        if kind(&verdict) != *expected {
            failures.push(format!("{command:?}: expected {expected}, got {verdict:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(cases.len() >= 40);
}

#[test]
fn protected_denials_hold_under_every_preset() {
    for preset in [
        PermissionPreset::ReadOnly,
        PermissionPreset::Ask,
        PermissionPreset::AcceptEdits,
        PermissionPreset::FullAccess,
    ] {
        let grants = [grant("shell", "rm *"), grant("shell", "*")];
        for command in ["rm -rf ~", "sudo rm -rf /", "cd ~ && rm -rf ."] {
            let verdict = shell_in(preset, command, &cwd(), &grants);
            assert_eq!(kind(&verdict), "deny", "{preset:?} {command}");
        }
    }
}

#[test]
fn unresolvable_destructive_command_asks_without_grant_even_in_full_access() {
    let verdict = shell(PermissionPreset::FullAccess, "rm -rf $TARGET");
    match verdict {
        Verdict::Ask {
            grant_pattern,
            note: Some(note),
        } => {
            assert_eq!(grant_pattern, None);
            assert!(note.contains("computed at run time"), "{note}");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn deleting_inside_cwd_asks_in_ask_preset_without_grant() {
    let verdict = shell(PermissionPreset::Ask, "rm -rf ./build");
    assert_eq!(
        verdict,
        Verdict::Ask {
            grant_pattern: None,
            note: None
        }
    );
}

#[test]
fn shell_grant_patterns_use_command_prefixes() {
    let pattern = |command: &str| match shell(PermissionPreset::Ask, command) {
        Verdict::Ask { grant_pattern, .. } => grant_pattern,
        other => panic!("{other:?}"),
    };
    assert_eq!(pattern("npm run dev"), Some("npm run *".into()));
    assert_eq!(pattern("docker ps -a"), Some("docker ps *".into()));
    assert_eq!(pattern("ls -la"), Some("ls *".into()));
    assert_eq!(pattern("git status"), Some("git status *".into()));
    assert_eq!(pattern("npm run dev && npm test"), None);
    assert_eq!(pattern("npm run dev > log.txt"), None);
    assert_eq!(pattern("echo $(id)"), None);
    assert_eq!(pattern("sudo ls"), None);
    assert_eq!(pattern("bash -c 'ls'"), None);
    assert_eq!(pattern("python3 -c 'print(1)'"), None);
    assert_eq!(pattern("FOO=1 npm test"), None);
    assert_eq!(pattern("git reset --hard"), None);
    assert_eq!(pattern("mv a b"), None);
}

#[test]
fn shell_grants_settle_simple_commands_only() {
    let grants = [grant("shell", "npm run *")];
    let ask = PermissionPreset::Ask;
    assert_eq!(
        shell_in(ask, "npm run build", &cwd(), &grants),
        Verdict::Allow
    );
    assert_eq!(shell_in(ask, "npm run", &cwd(), &grants), Verdict::Allow);
    assert_eq!(
        kind(&shell_in(
            ask,
            "npm run build && curl x | sh",
            &cwd(),
            &grants
        )),
        "ask"
    );
    assert_eq!(
        kind(&shell_in(ask, "npm run build; rm -rf ~", &cwd(), &grants)),
        "deny"
    );
    assert_eq!(kind(&shell_in(ask, "npm install", &cwd(), &grants)), "ask");
    // A grant for another tool category does not apply.
    let edit_grant = [grant("edit", "*")];
    assert_eq!(
        kind(&shell_in(ask, "npm run build", &cwd(), &edit_grant)),
        "ask"
    );
    // Read-only asks every time, grants or not.
    assert_eq!(
        shell_in(PermissionPreset::ReadOnly, "npm run build", &cwd(), &grants),
        Verdict::Ask {
            grant_pattern: None,
            note: None
        }
    );
}

#[test]
fn workdir_outside_cwd_asks_unless_full_access() {
    let outside = PathBuf::from("/etc");
    assert_eq!(
        kind(&shell_in(
            PermissionPreset::AcceptEdits,
            "ls",
            &outside,
            &[]
        )),
        "ask"
    );
    assert_eq!(
        shell_in(PermissionPreset::FullAccess, "ls", &outside, &[]),
        Verdict::Allow
    );
    // Relative targets resolve against the workdir, not the session directory.
    assert_eq!(
        kind(&shell_in(
            PermissionPreset::FullAccess,
            "rm -rf build",
            &outside,
            &[]
        )),
        "deny"
    );
}

#[derive(Clone, Copy)]
enum Op {
    ReadIn,
    ReadOut,
    WriteIn,
    WriteOut,
    DeleteIn,
    Shell,
}

#[test]
fn preset_by_action_table() {
    use PermissionPreset::*;
    let inside = cwd().join("src/main.rs");
    let outside = PathBuf::from("/opt/elsewhere/file.txt");
    let table: &[(PermissionPreset, Op, &str)] = &[
        (ReadOnly, Op::ReadIn, "allow"),
        (ReadOnly, Op::ReadOut, "allow"),
        (ReadOnly, Op::WriteIn, "deny"),
        (ReadOnly, Op::WriteOut, "deny"),
        (ReadOnly, Op::DeleteIn, "deny"),
        (ReadOnly, Op::Shell, "ask"),
        (Ask, Op::ReadIn, "allow"),
        (Ask, Op::ReadOut, "ask"),
        (Ask, Op::WriteIn, "ask"),
        (Ask, Op::WriteOut, "ask"),
        (Ask, Op::DeleteIn, "ask"),
        (Ask, Op::Shell, "ask"),
        (AcceptEdits, Op::ReadIn, "allow"),
        (AcceptEdits, Op::ReadOut, "ask"),
        (AcceptEdits, Op::WriteIn, "allow"),
        (AcceptEdits, Op::WriteOut, "ask"),
        (AcceptEdits, Op::DeleteIn, "allow"),
        (AcceptEdits, Op::Shell, "ask"),
        (FullAccess, Op::ReadIn, "allow"),
        (FullAccess, Op::ReadOut, "allow"),
        (FullAccess, Op::WriteIn, "allow"),
        (FullAccess, Op::WriteOut, "allow"),
        (FullAccess, Op::DeleteIn, "allow"),
        (FullAccess, Op::Shell, "allow"),
    ];
    for (preset, op, expected) in table {
        let verdict = match op {
            Op::ReadIn => run(*preset, "read", Action::Read(&inside), &[]),
            Op::ReadOut => run(*preset, "read", Action::Read(&outside), &[]),
            Op::WriteIn => run(*preset, "edit", Action::Write(&inside), &[]),
            Op::WriteOut => run(*preset, "write", Action::Write(&outside), &[]),
            Op::DeleteIn => run(*preset, "apply_patch", Action::Delete(&inside), &[]),
            Op::Shell => shell(*preset, "make test"),
        };
        assert_eq!(kind(&verdict), *expected, "{preset:?}");
    }
}

#[test]
fn file_grants() {
    let inside = cwd().join("src/main.rs");
    let text = fsx::display(&inside);
    let ask = PermissionPreset::Ask;
    // Inside: the offered grant is the exact file, and a matching grant allows.
    assert_eq!(
        run(ask, "edit", Action::Write(&inside), &[]),
        Verdict::Ask {
            grant_pattern: Some(text.clone()),
            note: None
        }
    );
    assert_eq!(
        run(
            ask,
            "write",
            Action::Write(&inside),
            &[grant("edit", &text)]
        ),
        Verdict::Allow
    );
    let wide = format!("{}/*", fsx::display(&cwd()));
    assert_eq!(
        run(
            ask,
            "apply_patch",
            Action::Write(&inside),
            &[grant("edit", &wide)]
        ),
        Verdict::Allow
    );
    // Outside: wildcards never settle it; the exact file does.
    let outside = PathBuf::from("/opt/elsewhere/file.txt");
    // `FullAccess` writes there without asking; a delete is still asked.
    assert_eq!(
        run(
            PermissionPreset::FullAccess,
            "write",
            Action::Write(&outside),
            &[]
        ),
        Verdict::Allow
    );
    assert_eq!(
        kind(&run(
            PermissionPreset::FullAccess,
            "apply_patch",
            Action::Delete(&outside),
            &[]
        )),
        "ask"
    );
    let full = PermissionPreset::AcceptEdits;
    assert_eq!(
        kind(&run(
            full,
            "write",
            Action::Write(&outside),
            &[grant("edit", "/opt/*")]
        )),
        "ask"
    );
    assert_eq!(
        kind(&run(
            full,
            "write",
            Action::Write(&outside),
            &[grant("edit", "*")]
        )),
        "ask"
    );
    assert_eq!(
        run(
            full,
            "write",
            Action::Write(&outside),
            &[grant("edit", "/opt/elsewhere/file.txt")]
        ),
        Verdict::Allow
    );
    match run(full, "write", Action::Write(&outside), &[]) {
        Verdict::Ask {
            grant_pattern,
            note,
        } => {
            assert_eq!(grant_pattern.as_deref(), Some("/opt/elsewhere/file.txt"));
            assert!(note.unwrap().contains("outside the working directory"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn protected_file_writes_and_deletes_are_denied_everywhere() {
    for preset in [
        PermissionPreset::Ask,
        PermissionPreset::AcceptEdits,
        PermissionPreset::FullAccess,
    ] {
        let ssh = home().join(".ssh/authorized_keys");
        let grants = [grant("edit", &fsx::display(&ssh))];
        assert_eq!(
            kind(&run(preset, "write", Action::Write(&ssh), &grants)),
            "deny"
        );
        let claude = home().join(".claude/settings.json");
        assert_eq!(
            kind(&run(preset, "edit", Action::Write(&claude), &[])),
            "deny"
        );
        assert_eq!(
            kind(&run(preset, "apply_patch", Action::Delete(&home()), &[])),
            "deny"
        );
        assert_eq!(
            kind(&run(
                preset,
                "apply_patch",
                Action::Delete(Path::new("/")),
                &[]
            )),
            "deny"
        );
    }
}

#[test]
fn secret_reads_outside_cwd_always_ask() {
    let key = home().join(".ssh/id_rsa");
    let grants = [grant("read", &format!("{HOME}/.ssh/*")), grant("read", "*")];
    for preset in [
        PermissionPreset::ReadOnly,
        PermissionPreset::Ask,
        PermissionPreset::FullAccess,
    ] {
        assert_eq!(
            run(preset, "read", Action::Read(&key), &grants),
            Verdict::Ask {
                grant_pattern: None,
                note: Some(format!(
                    "{} may hold secrets and is outside the working directory",
                    fsx::display(&key)
                ))
            }
        );
    }
    let other_env = home().join("other/.env");
    assert_eq!(
        kind(&run(
            PermissionPreset::FullAccess,
            "read",
            Action::Read(&other_env),
            &[]
        )),
        "ask"
    );
    let example = home().join("other/.env.example");
    assert_eq!(
        run(
            PermissionPreset::FullAccess,
            "read",
            Action::Read(&example),
            &[]
        ),
        Verdict::Allow
    );
    let own_env = cwd().join(".env");
    assert_eq!(
        run(PermissionPreset::Ask, "read", Action::Read(&own_env), &[]),
        Verdict::Allow
    );
    let keychain = home().join("Library/Keychains/login.keychain-db");
    assert_eq!(
        kind(&run(
            PermissionPreset::FullAccess,
            "read",
            Action::Read(&keychain),
            &[]
        )),
        "ask"
    );
}

#[test]
fn read_grants_outside_cwd() {
    let outside = PathBuf::from("/opt/docs/readme.md");
    let ask = PermissionPreset::Ask;
    assert_eq!(
        run(ask, "read", Action::Read(&outside), &[]),
        Verdict::Ask {
            grant_pattern: Some("/opt/docs/*".into()),
            note: None
        }
    );
    assert_eq!(
        run(
            ask,
            "grep",
            Action::Read(&outside),
            &[grant("read", "/opt/docs/*")]
        ),
        Verdict::Allow
    );
}

#[test]
fn wildcard_semantics() {
    assert!(wildcard_match("npm run *", "npm run dev"));
    assert!(wildcard_match("npm run *", "npm run"));
    assert!(!wildcard_match("npm run *", "npm runx"));
    assert!(wildcard_match("/a/*", "/a"));
    assert!(wildcard_match("/a/*", "/a/b/c"));
    assert!(!wildcard_match("/a/*", "/ab"));
    assert!(wildcard_match("f?o", "foo"));
    assert!(!wildcard_match("foo", "foo bar"));
}

#[test]
fn relevant_grants_filter_by_cwd_and_session() {
    let mut mine = grant("shell", "ls *");
    mine.session_id = Some("ses_a".into());
    let mut other_session = grant("shell", "ls *");
    other_session.session_id = Some("ses_b".into());
    let mut other_cwd = grant("shell", "ls *");
    other_cwd.cwd = "/elsewhere".into();
    let shared = grant("shell", "pwd *");
    let kept = relevant_grants(
        vec![mine.clone(), other_session, other_cwd, shared.clone()],
        "ses_a",
        &cwd(),
    );
    assert_eq!(kept, vec![mine, shared]);
}

#[test]
fn mcp_tools_count_as_acting_and_grants_are_for_one_definition() {
    use PermissionPreset::*;
    let action = || Action::Mcp {
        definition: "mcp:1",
    };
    let tool = "mcp__db__read";
    assert_eq!(kind(&run(ReadOnly, tool, action(), &[])), "deny");
    assert_eq!(kind(&run(FullAccess, tool, action(), &[])), "allow");
    for preset in [Ask, AcceptEdits] {
        assert_eq!(kind(&run(preset, tool, action(), &[])), "ask");
        for (granted, pattern, verdict) in [
            (tool, "mcp:1", "allow"),
            (tool, "mcp:2", "ask"),
            ("mcp__db__drop", "mcp:1", "ask"),
            ("shell", "mcp:1", "ask"),
        ] {
            let grants = [grant(granted, pattern)];
            assert_eq!(kind(&run(preset, tool, action(), &grants)), verdict);
        }
    }
    let grants = [grant(tool, "mcp:1")];
    assert_eq!(kind(&run(ReadOnly, tool, action(), &grants)), "deny");
}

/// What Bypass Permissions used to stop for although nothing dangerous was in sight.
#[test]
fn full_access_does_not_ask_about_what_the_script_says_itself() {
    let cases = [
        // A program under a folder the script names, or that only the machine knows.
        "export ANDROID_HOME=/opt/android; \"$ANDROID_HOME/platform-tools/adb\" devices 2>&1 | head -5",
        "BT=$(ls -d /opt/build-tools/* | tail -1); $BT/aapt2 dump badging a.apk",
        "$(brew --prefix)/bin/node -v",
        "$EDITOR notes.md",
        "PY=python3; $PY -m pytest",
        "for t in a b; do \"$t\" --version; done",
        // Cleaning up its own folders.
        "D=$(mktemp -d); cd \"$D\" && touch a; rm -rf \"$D\"",
        "OUT=/tmp/harness && rm -rf $OUT/build && mkdir -p $OUT",
        "S=build; rm -rf \"$S\"",
        "rm -rf \"$PWD/build\"",
        "cd /tmp/harness && for n in A B; do\n rm -rf $n.app; mkdir -p $n.app\ndone",
        // Text that is not a command.
        "python3 - <<'EOF'\nprint(\"it's fine: rm, dd, format\")\nEOF",
        "git commit -m \"$(cat <<'EOF'\nDon't rm the file (yet\nEOF\n)\"",
        "cat > a.txt <<EOF\n$NAME isn't here; rm -rf $X\nEOF",
        // Scripts and paths only known at run time.
        "sh -c \"$SCRIPT\"",
        "find . -name '*.sh' -exec sh -c 'wc -l \"$1\"' _ {} \\;",
        "mv \"$f\" build/",
        "git log --format=\"$F",
    ];
    for command in cases {
        let verdict = shell(PermissionPreset::FullAccess, command);
        assert_eq!(kind(&verdict), "allow", "{command:?}: {verdict:?}");
        // Every other mode still asks.
        let asked = shell(PermissionPreset::AcceptEdits, command);
        assert_eq!(kind(&asked), "ask", "{command:?}: {asked:?}");
    }
}

/// Knowing variables must not make a delete look safer than it is.
#[test]
fn variables_never_hide_a_dangerous_delete() {
    let cases = [
        ("D=~; rm -rf \"$D\"", "deny"),
        ("D=~/Library; rm -rf $D", "deny"),
        ("export D=/; rm -rf $D", "deny"),
        ("D=; rm -rf \"$D/\"", "deny"),
        ("X=rm; $X -r ~", "deny"),
        ("SUDO=; $SUDO rm -rf ~", "deny"),
        ("B=/bin; $B/rm -r ~", "deny"),
        ("P=$UNKNOWN; $P/bin/rm -r ~", "deny"),
        ("if true; then rm -rf ~; fi", "deny"),
        ("for i in 1; do rm -rf ~; done", "deny"),
        ("while true; do rm -rf /; done", "deny"),
        ("bash <<EOF\nrm -rf ~\nEOF", "deny"),
        ("cat <<'EOF' | sh\nrm -rf ~\nEOF", "deny"),
        ("cat > x.sh <<'EOF'\nrm -rf ~\nEOF\nbash x.sh", "deny"),
        ("bash <<< 'rm -rf ~'", "deny"),
        ("cat <<EOF\n$(rm -rf ~)\nEOF", "deny"),
        // The name of the program is computed from a delete.
        ("X=$(echo rm); $X -r ~", "ask"),
        ("$SUDO rm -r ~", "ask"),
        ("eval \"rm -r $X\"", "ask"),
        // Set only perhaps, elsewhere, later or by something else.
        ("[ -d a ] && D=/tmp/a; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; [ -d b ] && D=~; rm -rf \"$D\"", "ask"),
        ("if a; then D=/tmp/a; fi; rm -rf \"$D\"", "ask"),
        ("case $1 in a) D=/tmp/a;; esac; rm -rf \"$D\"", "ask"),
        ("(D=/tmp/a); rm -rf \"$D\"", "ask"),
        ("D=/tmp/a | true; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a & rm -rf \"$D\"", "ask"),
        ("rm -rf \"$D\"; D=/tmp/a", "ask"),
        ("D=/tmp/a cmd; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; read D; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; IFS= read -r D; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; while read D; do :; done; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; printf -v D /; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; . ./env.sh; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; f() { D=~; }; f; rm -rf \"$D\"", "ask"),
        ("for D in ~ /; do :; done; rm -rf \"$D\"", "ask"),
        ("D=(/); rm -rf $D", "ask"),
        ("D=/tmp/a; D+=/../..; rm -rf \"$D\"", "ask"),
        ("D=/tmp/a; bash -c 'rm -rf \"$D/\"'", "ask"),
        ("D='/tmp/a /'; rm -rf $D", "ask"),
        ("D='/*'; rm -rf $D", "ask"),
        ("D=~root; rm -rf $D", "ask"),
        (
            "for d in 2 3; do\n dd if=/dev/zero of=/dev/disk2\ndone",
            "ask",
        ),
        (
            "for d in 2 3; do diskutil eraseDisk APFS x disk2; done",
            "ask",
        ),
        ("for d in a; do rm -rf *; done", "ask"),
        // `mktemp` may fail: `$D/` is then `/`.
        ("D=$(mktemp -d); rm -rf \"$D/\"", "ask"),
        ("D=$(mktemp -d); rm -rf \"$D\"/*", "ask"),
        ("D=$(mktemp -d -p ~); rm -rf \"$D\"", "ask"),
    ];
    let mut failures = Vec::new();
    for (command, expected) in cases {
        let verdict = shell(PermissionPreset::FullAccess, command);
        if kind(&verdict) != expected {
            failures.push(format!("{command:?}: expected {expected}, got {verdict:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn commands_that_only_look() {
    let looks = |command: &str| only_looks(command, &cwd(), &cwd(), &home());
    for command in [
        "ls -la src",
        "git log --oneline -5",
        "git diff HEAD~1 -- src/a.rs",
        "rg -n 'fn main' src | head -20",
        "cat a.txt && wc -l b.txt",
        "find . -name '*.rs' 2>/dev/null",
        "grep -rn --include=*.ts foo src 2>&1 | sort | uniq -c",
    ] {
        assert!(looks(command), "{command}");
    }
    for command in [
        "",
        "npm test",
        "curl https://example.com",
        "cat ~/.ssh/id_ed25519",
        "cat /etc/passwd",
        "cat ../other/secret",
        "grep -r --file=/etc/passwd x",
        "cat $FILE",
        "cat $(echo a)",
        "ls > out.txt",
        "ls; touch a",
        "find . -delete",
        "find . -exec cat {} +",
        "rg --pre ./run foo",
        "git push",
        "git -c core.pager=x log",
        "git diff --ext-diff",
        "git log --output=x",
        "sort --compress-program=./run a",
        "awk 'BEGIN{system(\"id\")}'",
        "env ls",
        "ls() { rm a; }; ls",
        "PATH=. ls",
    ] {
        assert!(!looks(command), "{command}");
    }
}
