use d1v_core::{NewSession, Paths, SessionStore};
use d1v_store::SqliteStore;

use super::*;

/// Every method the daemon dispatches, with the least level that may call it. A new
/// method fails this test until someone decides here what devices may do with it.
const EXPECTED: &[(&str, Option<RemoteAccess>)] = &[
    ("hello", Some(View)),
    ("remote.self", Some(View)),
    ("sessions.list", Some(View)),
    ("sessions.get", Some(View)),
    ("events.subscribe", Some(View)),
    ("events.list", Some(View)),
    ("tasks.list", Some(View)),
    ("tasks.get", Some(View)),
    ("tasks.tail", Some(View)),
    ("inbox.list", Some(View)),
    ("models.list", Some(View)),
    ("usage.list", Some(View)),
    ("sessions.create", Some(Control)),
    ("sessions.send", Some(Control)),
    ("sessions.interrupt", Some(Control)),
    ("sessions.update", Some(Control)),
    ("sessions.archive", Some(Control)),
    ("sessions.compact", Some(Control)),
    ("sessions.side", Some(Control)),
    ("approvals.respond", Some(Control)),
    ("inbox.cancel", Some(Control)),
    ("inbox.promote", Some(Control)),
    ("tasks.stop", Some(Control)),
    ("files.search", Some(Control)),
    ("commands.list", Some(Control)),
    ("commands.expand", Some(Control)),
    ("schedules.list", None),
    ("schedules.save", None),
    ("schedules.delete", None),
    ("schedules.run", None),
    ("tasks.stop_session", None),
    ("tasks.restart", None),
    ("tasks.pin", None),
    ("grants.list", None),
    ("grants.revoke", None),
    ("providers.register", None),
    ("providers.save", None),
    ("providers.remove", None),
    ("providers.test", None),
    ("chrome.status", None),
    ("chrome.connect", None),
    ("account.switch", Some(Control)),
    ("account.set_default_env", None),
    ("account.clear_default_env", None),
    ("account.status", None),
    ("env.status", None),
    ("env.merge", None),
    ("sessions.fork", Some(Control)),
    ("sessions.rewind", None),
    ("sessions.rewind_preview", None),
    ("sessions.import_scan", None),
    ("sessions.import", None),
    ("mcp.list", None),
    ("mcp.add", None),
    ("mcp.remove", None),
    ("mcp.set_enabled", None),
    ("mcp.approve", None),
    ("mcp.revoke", None),
    ("agent_tools.list", None),
    ("agent_tools.call", None),
    ("remote.status", None),
    ("remote.enable", None),
    ("remote.disable", None),
    ("remote.set", None),
    ("remote.respond", None),
    ("remote.update_device", None),
    ("remote.remove_device", None),
];

/// The task `t_full` belongs to the Full Access session, `t_ask` to the other.
fn owner(computer: &Computer) -> impl Fn(&str) -> Result<String> {
    move |id| match id {
        "t_full" => Ok(computer.full.clone()),
        "t_ask" => Ok(computer.ask.clone()),
        _ => Err(CoreError::NotFound(id.into())),
    }
}

struct Computer {
    _home: tempfile::TempDir,
    project: tempfile::TempDir,
    store: SqliteStore,
    ask: String,
    full: String,
}

fn computer() -> Computer {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&Paths::new(home.path())).unwrap();
    let session = |preset| {
        store
            .create_session(NewSession {
                cwd: project.path().to_string_lossy().into_owned(),
                preset,
                ..NewSession::default()
            })
            .unwrap()
            .id
    };
    let ask = session(PermissionPreset::Ask);
    let full = session(PermissionPreset::FullAccess);
    Computer {
        _home: home,
        project,
        store,
        ask,
        full,
    }
}

impl Computer {
    fn admit(&self, access: RemoteAccess, method: &str, params: Value) -> Result<Value> {
        admit(Some(access), method, params, &self.store, &owner(self))
    }

    fn cwd(&self) -> String {
        self.project.path().to_string_lossy().into_owned()
    }

    /// The level needed to do it: the least that is let through.
    fn needs(&self, method: &str, params: Value) -> Option<RemoteAccess> {
        [View, Control, Full]
            .into_iter()
            .find(|access| self.admit(*access, method, params.clone()).is_ok())
    }
}

#[test]
fn every_dispatched_method_has_a_decided_level() {
    let mut expected: Vec<&str> = EXPECTED.iter().map(|(method, _)| *method).collect();
    let mut dispatched: Vec<&str> = crate::rpc::all_methods().to_vec();
    expected.sort_unstable();
    dispatched.sort_unstable();
    assert_eq!(dispatched, expected, "decide what devices may do with it");
    for (method, least) in EXPECTED {
        assert_eq!(minimum(method), *least, "{method}");
    }
    assert_eq!(minimum("something.new"), None);
}

#[test]
fn levels_refuse_what_is_not_theirs() {
    let computer = computer();
    let params = json!({"session_id": computer.ask, "cwd": computer.cwd(), "text": "hi",
        "approval_id": "a", "decision": "allow_once", "id": "i", "task_id": "t_ask"});
    for (method, least) in EXPECTED {
        for access in [View, Control, Full] {
            let refused = matches!(
                computer.admit(access, method, params.clone()),
                Err(CoreError::Denied(_))
            );
            let may = least.is_some_and(|least| access >= least);
            assert_eq!(!refused, may, "{method} at {access:?}");
        }
        // A removed device may call nothing at all.
        assert!(matches!(
            admit(
                None,
                method,
                params.clone(),
                &computer.store,
                &owner(&computer)
            ),
            Err(CoreError::Denied(_))
        ));
    }
    assert!(!methods_for(Some(View)).contains(&"sessions.send".to_string()));
    assert!(methods_for(Some(Control)).contains(&"sessions.send".to_string()));
    assert!(!methods_for(Some(Full)).contains(&"remote.status".to_string()));
    assert!(methods_for(None).is_empty());
}

#[test]
fn full_access_is_for_full_control() {
    let computer = computer();
    let (ask, full, cwd) = (&computer.ask, &computer.full, computer.cwd());
    for (method, params) in [
        (
            "sessions.create",
            json!({"cwd": cwd, "preset": "full_access"}),
        ),
        ("sessions.create", json!({"cwd": cwd, "report_to": full})),
        (
            "sessions.update",
            json!({"session_id": ask, "preset": "full_access"}),
        ),
        ("sessions.update", json!({"session_id": full, "title": "t"})),
        (
            "sessions.update",
            json!({"session_id": full, "preset": "ask"}),
        ),
        ("sessions.send", json!({"session_id": full, "text": "hi"})),
        ("sessions.interrupt", json!({"session_id": full})),
        ("sessions.archive", json!({"session_id": full})),
        (
            "sessions.fork",
            json!({"session_id": full, "through_seq": 1}),
        ),
        ("tasks.stop", json!({"task_id": "t_full"})),
        ("sessions.compact", json!({"session_id": full})),
        ("sessions.side", json!({"session_id": full, "text": "hi"})),
        ("inbox.cancel", json!({"session_id": full, "id": "i"})),
        ("inbox.promote", json!({"session_id": full, "id": "i"})),
        (
            "approvals.respond",
            json!({"session_id": full, "approval_id": "a", "decision": "allow_once"}),
        ),
        (
            "approvals.respond",
            json!({"session_id": ask, "approval_id": "a", "decision": "allow_always"}),
        ),
    ] {
        assert_eq!(computer.needs(method, params), Some(Full), "{method}");
    }
    for (method, params) in [
        (
            "sessions.create",
            json!({"cwd": cwd, "preset": "accept_edits"}),
        ),
        (
            "sessions.update",
            json!({"session_id": ask, "preset": "accept_edits"}),
        ),
        ("sessions.send", json!({"session_id": ask, "text": "hi"})),
        (
            "approvals.respond",
            json!({"session_id": ask, "approval_id": "a", "decision": "reject"}),
        ),
    ] {
        assert_eq!(computer.needs(method, params), Some(Control), "{method}");
    }
    // Reading a Full Access session is reading.
    let read = json!({"session_id": full});
    assert_eq!(computer.needs("sessions.get", read), Some(View));
    // What cannot be checked is refused.
    assert!(computer.admit(Control, "sessions.send", json!({})).is_err());
    let unknown = json!({"session_id": "ses_none", "text": "hi"});
    assert!(computer.admit(Control, "sessions.send", unknown).is_err());
}

#[test]
fn params_are_an_object() {
    let computer = computer();
    for params in [json!([computer.cwd()]), json!("x"), json!(1)] {
        for method in ["files.search", "sessions.create", "sessions.send"] {
            assert!(computer.admit(Full, method, params.clone()).is_err());
        }
    }
}

#[test]
fn folders_must_be_known() {
    let computer = computer();
    let other = tempfile::tempdir().unwrap();
    let inner = computer.project.path().join("sub");
    std::fs::create_dir(&inner).unwrap();
    for method in [
        "sessions.create",
        "files.search",
        "commands.list",
        "commands.expand",
        "models.list",
    ] {
        let at = |cwd: &Path| json!({"cwd": cwd, "name": "n"});
        assert!(
            computer
                .admit(Full, method, at(computer.project.path()))
                .is_ok()
        );
        for refused in [other.path(), inner.as_path(), Path::new("sub")] {
            assert!(
                matches!(
                    computer.admit(Full, method, at(refused)),
                    Err(CoreError::Denied(_))
                ),
                "{method} {refused:?}"
            );
        }
    }
    assert!(computer.admit(View, "models.list", json!({})).is_ok());
    // `..` and links are resolved, and the real path is what is passed on.
    let around = json!({"cwd": inner.join("..")});
    let passed = computer.admit(Control, "files.search", around).unwrap();
    assert_eq!(
        Path::new(passed["cwd"].as_str().unwrap()),
        real(computer.project.path()).unwrap()
    );
}

#[test]
fn sends_stay_in_the_folder() {
    let computer = computer();
    let other = tempfile::tempdir().unwrap();
    std::fs::write(other.path().join("secret"), "s").unwrap();
    std::fs::write(computer.project.path().join("a.rs"), "a").unwrap();
    let send = |mention: &Path| {
        computer.admit(
            Full,
            "sessions.send",
            json!({"session_id": computer.ask, "text": "hi",
                "mentions": [{"kind": "file", "path": mention}]}),
        )
    };
    let inside = computer.project.path().join("a.rs");
    for allowed in [Path::new("a.rs"), Path::new("new/file.rs"), &inside] {
        assert!(send(allowed).is_ok(), "{allowed:?}");
    }
    let outside = other.path().join("secret");
    for refused in [Path::new("../secret"), Path::new("new/../../x"), &outside] {
        assert!(send(refused).is_err(), "{refused:?}");
    }
    #[cfg(unix)]
    {
        let link = |to: &Path, name: &str| {
            std::os::unix::fs::symlink(to, computer.project.path().join(name)).unwrap()
        };
        link(other.path(), "out");
        link(&other.path().join("not-yet"), "dangling");
        for refused in ["out/secret", "out/new", "dangling", "dangling/x"] {
            assert!(send(Path::new(refused)).is_err(), "{refused}");
        }
    }
    let attached = json!({"session_id": computer.ask, "text": "hi",
        "attachments": [{"path": "a.rs", "kind": "file"}]});
    assert!(computer.admit(Full, "sessions.send", attached).is_err());
}
