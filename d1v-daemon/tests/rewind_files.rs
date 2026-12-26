//! `sessions.rewind` with files and `sessions.rewind_preview`, over the daemon's socket.
//! Turns are written straight into the store the way the edit tools leave them, so each
//! case controls exactly what the journal, the log and the disk say. The real tools are
//! covered in `e2e.rs`.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use d1v_core::{
    EventLog, Journal, Leases, NewSession, Paths, RestoreIntent, SessionStore, Store, new_id,
};
use d1v_daemon::{Daemon, DaemonConfig};
use d1v_proto::{EventBody, MessageSource, PermissionPreset, ToolStatus, TurnOutcome, Usage};
use d1v_store::SqliteStore;
use d1v_tools::restore;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};

struct Fx {
    home: tempfile::TempDir,
    _project: tempfile::TempDir,
    root: PathBuf,
    store: SqliteStore,
    id: String,
    daemon: Option<(Daemon, Client)>,
}

struct Client {
    write: d1v_daemon::ipc::WriteHalf,
    lines: Lines<BufReader<d1v_daemon::ipc::ReadHalf>>,
}

impl Client {
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let line = json!({"jsonrpc":"2.0","id":7,"method":method,"params":params});
        self.write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line())
                .await
                .expect("an answer in time")
                .unwrap()
                .expect("connection open");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame.get("method").is_some() {
                continue;
            }
            return match frame.get("error") {
                Some(error) if !error.is_null() => Err(error.clone()),
                _ => Ok(frame["result"].clone()),
            };
        }
    }
}

impl Fx {
    /// A session in an empty folder; the daemon is not running yet.
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let root = d1v_core::paths::simplify_verbatim(project.path().canonicalize().unwrap());
        let store = SqliteStore::open(&Paths::new(home.path())).unwrap();
        let id = session(&store, &root);
        Self {
            home,
            _project: project,
            root,
            store,
            id,
            daemon: None,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn text(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.path(name)).ok()
    }

    fn put(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn trash(&self) -> PathBuf {
        self.home.path().join("trash")
    }

    fn push(&self, body: EventBody) -> u64 {
        self.store
            .append_event(&self.id, &["main".to_string()], body)
            .unwrap()
            .seq
    }

    fn call_event(&self, turn: &str, name: &str, arguments: Value) -> String {
        let call = new_id("call");
        self.push(EventBody::ToolCall {
            turn_id: turn.into(),
            call_id: call.clone(),
            name: name.into(),
            arguments,
        });
        self.push(EventBody::ToolStarted {
            turn_id: turn.into(),
            call_id: call.clone(),
        });
        call
    }

    fn result_event(&self, turn: &str, call: &str, status: ToolStatus, detail: Value) -> u64 {
        self.push(EventBody::ToolResult {
            turn_id: turn.into(),
            call_id: call.into(),
            status,
            output: "done".into(),
            detail: Some(detail),
        })
    }

    /// One journaled change, as `write` and `apply_patch` make it. `None` deletes.
    fn change(&self, turn: &str, path: &Path, after: Option<&str>) {
        let call = self.call_event(turn, "apply_patch", json!({}));
        let shown = path.to_string_lossy().into_owned();
        let before = fs::read(path).ok();
        self.store
            .record_change_with_mode(
                &self.id,
                turn,
                &shown,
                before.as_deref(),
                after.map(str::as_bytes),
                mode(path),
            )
            .unwrap();
        match after {
            Some(text) => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            None => fs::remove_file(path).unwrap(),
        }
        self.result_event(turn, &call, ToolStatus::Ok, json!({"paths": [shown]}));
    }

    /// Starts a turn with a message from the user. Returns the turn and the point just
    /// before the message.
    fn begin(&self, text: &str) -> (String, u64) {
        let seq = self.push(EventBody::Message {
            source: MessageSource::User,
            text: text.into(),
            attachments: vec![],
            mentions: vec![],
        });
        let turn = new_id("turn");
        self.push(EventBody::TurnStarted {
            turn_id: turn.clone(),
            plan: false,
        });
        (turn, seq - 1)
    }

    fn end(&self, turn: String) {
        self.push(EventBody::TurnFinished {
            turn_id: turn,
            outcome: TurnOutcome::Completed,
            wrap_up: None,
            usage: Usage::default(),
        });
    }

    /// A whole turn that makes `changes`; returns the point before it.
    fn turn(&self, changes: &[(&str, Option<&str>)]) -> u64 {
        let (turn, before) = self.begin("go");
        for (name, after) in changes {
            self.change(&turn, &self.path(name), *after);
        }
        self.end(turn);
        before
    }

    async fn start(&mut self) {
        let daemon = Daemon::start(DaemonConfig {
            paths: Paths::new(self.home.path()),
            user_home: None,
            trash_dir: Some(self.trash()),
            ..DaemonConfig::default()
        })
        .await
        .unwrap();
        let stream = d1v_daemon::ipc::connect(&daemon.paths.endpoint())
            .await
            .unwrap();
        let (read, write) = stream.split();
        let mut client = Client {
            write,
            lines: BufReader::new(read).lines(),
        };
        client
            .call(
                "hello",
                json!({"protocol": 1, "client": "test", "client_version": "0"}),
            )
            .await
            .unwrap();
        self.daemon = Some((daemon, client));
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        if self.daemon.is_none() {
            self.start().await;
        }
        self.daemon.as_mut().unwrap().1.call(method, params).await
    }

    async fn preview(&mut self, through: u64) -> Value {
        let params = json!({"session_id": self.id, "through_seq": through});
        self.call("sessions.rewind_preview", params).await.unwrap()
    }

    async fn rewind(&mut self, through: u64, restore: &str) -> Result<Value, Value> {
        let params = json!({"session_id": self.id, "through_seq": through, "restore": restore});
        self.call("sessions.rewind", params).await
    }

    fn log(&self) -> Vec<d1v_proto::Event> {
        self.store.events(&self.id, 0, 0).unwrap()
    }

    fn last_seq(&self) -> u64 {
        self.log().last().unwrap().seq
    }

    /// `(name, action)` of the report's files.
    fn files(&self, report: &Value) -> Vec<(String, String)> {
        self.pairs(&report["files"]["files"], "action")
    }

    fn skipped(&self, report: &Value) -> Vec<(String, String)> {
        self.pairs(&report["files"]["skipped"], "reason")
    }

    fn pairs(&self, list: &Value, field: &str) -> Vec<(String, String)> {
        list.as_array()
            .unwrap()
            .iter()
            .map(|item| {
                let path = Path::new(item["path"].as_str().unwrap());
                let name = path.strip_prefix(&self.root).unwrap_or(path);
                (
                    name.to_string_lossy().into_owned(),
                    item[field].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }
}

fn session(store: &SqliteStore, cwd: &Path) -> String {
    store
        .create_session(NewSession {
            title: "Files".into(),
            title_source: d1v_proto::TitleSource::User,
            cwd: cwd.to_string_lossy().into_owned(),
            preset: PermissionPreset::AcceptEdits,
            model: "m".into(),
            ..NewSession::default()
        })
        .unwrap()
        .id
}

fn pair(name: &str, what: &str) -> (String, String) {
    (name.into(), what.into())
}

#[cfg(unix)]
fn mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(fs::metadata(path).ok()?.permissions().mode() & 0o777)
}

#[cfg(not(unix))]
fn mode(_: &Path) -> Option<u32> {
    None
}

#[tokio::test(flavor = "multi_thread")]
async fn both_restores_edits_deletes_creations_and_recreates_deletions() {
    let mut fx = Fx::new();
    fx.put("edited.txt", "one");
    fx.put("dir/deleted.sh", "#!/bin/sh");
    fx.put("untouched.txt", "mine");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(fx.path("edited.txt"), fs::Permissions::from_mode(0o600)).unwrap();
        fs::set_permissions(fx.path("dir/deleted.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let point = fx.turn(&[
        ("edited.txt", Some("two")),
        ("edited.txt", Some("three")),
        ("created.txt", Some("new")),
        ("dir/deleted.sh", None),
        ("brief.txt", Some("came")),
        ("brief.txt", None),
    ]);
    fs::remove_dir(fx.path("dir")).unwrap();
    let expected = vec![
        pair("created.txt", "delete"),
        pair("dir/deleted.sh", "recreate"),
        pair("edited.txt", "restore"),
    ];

    let end = fx.last_seq();
    let preview = fx.preview(point).await;
    assert_eq!(fx.files(&preview), expected);
    assert_eq!(preview["files"]["skipped"], json!([]));
    assert_eq!(preview["conversation"], true);
    assert_eq!(preview["through_seq"], point);
    // The preview changed nothing.
    assert_eq!(fx.text("edited.txt").unwrap(), "three");
    assert_eq!(fx.last_seq(), end);

    let result = fx.rewind(point, "both").await.unwrap();
    assert_eq!(result["type"], "rewound");
    assert_eq!(fx.files(&result), expected);
    assert_eq!(fx.text("edited.txt").unwrap(), "one");
    assert_eq!(fx.text("created.txt"), None);
    assert_eq!(fx.text("dir/deleted.sh").unwrap(), "#!/bin/sh");
    assert_eq!(fx.text("untouched.txt").unwrap(), "mine");
    #[cfg(unix)]
    {
        assert_eq!(mode(&fx.path("edited.txt")), Some(0o600));
        assert_eq!(mode(&fx.path("dir/deleted.sh")), Some(0o755));
    }
    // A deleted file can be taken from the Trash.
    assert_eq!(
        fs::read_to_string(fx.trash().join("created.txt")).unwrap(),
        "new"
    );
    let log = fx.log();
    assert!(matches!(
        log[end as usize].body,
        EventBody::Rewound { through_seq } if through_seq == point
    ));
    assert!(matches!(
        &log[end as usize + 1].body,
        EventBody::FilesRestored { conversation: true, report, .. } if report.files.len() == 3
    ));
    // No temporary file is left behind.
    let names: Vec<_> = fs::read_dir(&fx.root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.contains(".tmp"))
        .collect();
    assert!(names.is_empty(), "{names:?}");
    assert!(fx.store.open_restores().unwrap().is_empty());
    // The conversation has nothing left to rewind there.
    assert_eq!(
        fx.rewind(point, "both").await.unwrap_err()["code"],
        "invalid_params"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_old_request_shape_leaves_files_alone() {
    let mut fx = Fx::new();
    fx.put("a.txt", "one");
    let point = fx.turn(&[("a.txt", Some("two"))]);
    let end = fx.last_seq();
    let params = json!({"session_id": fx.id, "through_seq": point});
    let result = fx.call("sessions.rewind", params).await.unwrap();
    assert_eq!(result["type"], "rewound");
    assert!(result.get("files").is_none(), "{result}");
    assert_eq!(fx.text("a.txt").unwrap(), "two");
    assert_eq!(fx.last_seq(), end + 1);

    let error = fx.rewind(point, "everything").await.unwrap_err();
    assert_eq!(error["code"], "invalid_params");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_somebody_else_changed_are_left_alone() {
    let mut fx = Fx::new();
    for name in ["since", "between", "within", "gone", "back", "fine"] {
        fx.put(name, "0");
    }
    let point = fx.turn(&[
        ("since", Some("1")),
        ("between", Some("1")),
        ("gone", Some("1")),
        ("back", Some("1")),
        ("fine", Some("1")),
    ]);
    fx.put("between", "user");
    let (turn, _) = fx.begin("again");
    fx.change(&turn, &fx.path("between"), Some("2"));
    fx.change(&turn, &fx.path("within"), Some("1"));
    fx.put("within", "formatted");
    fx.change(&turn, &fx.path("within"), Some("2"));
    fx.end(turn);
    fx.put("since", "user");
    fs::remove_file(fx.path("gone")).unwrap();
    // Already as it was: nothing to do, whoever did it.
    fx.put("back", "0");

    let skipped = vec![
        pair("between", "changed_between"),
        pair("gone", "changed_since"),
        pair("since", "changed_since"),
        pair("within", "changed_between"),
    ];
    let preview = fx.preview(point).await;
    assert_eq!(fx.skipped(&preview), skipped);
    let result = fx.rewind(point, "files").await.unwrap();
    assert_eq!(result["type"], "files_restored");
    assert_eq!(fx.files(&result), vec![pair("fine", "restore")]);
    assert_eq!(fx.skipped(&result), skipped);
    assert_eq!(fx.text("since").unwrap(), "user");
    assert_eq!(fx.text("between").unwrap(), "2");
    assert_eq!(fx.text("within").unwrap(), "2");
    assert_eq!(fx.text("gone"), None);
    assert_eq!(fx.text("fine").unwrap(), "0");

    // Only skipped files are left: a files-only rewind has nothing to do and says so.
    let end = fx.last_seq();
    let error = fx.rewind(point, "files").await.unwrap_err();
    assert_eq!(error["code"], "invalid_params", "{error}");
    assert_eq!(fx.last_seq(), end);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_and_nested_rewinds_keep_computing_the_right_state() {
    let mut fx = Fx::new();
    fx.put("a", "v0");
    let first = fx.turn(&[("a", Some("v1"))]);
    let second = fx.turn(&[("a", Some("v2")), ("b", Some("b2"))]);
    let third = fx.turn(&[("a", Some("v3")), ("b", None)]);

    fx.rewind(third, "both").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v2");
    assert_eq!(fx.text("b").unwrap(), "b2");
    // A new turn after the rewind, then a rewind further back.
    let fourth = fx.turn(&[("a", Some("v4"))]);
    fx.rewind(second, "both").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v1");
    assert_eq!(fx.text("b"), None);
    // Undo: the files as they were just before that restore.
    let restored = fx.last_seq();
    fx.rewind(restored - 1, "files").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v4");
    assert_eq!(fx.text("b").unwrap(), "b2");
    // Points inside the hidden part still name a moment in time.
    fx.rewind(fourth, "files").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v2");
    // A conversation-only rewind leaves files; the next turn starts from them.
    let fifth = fx.turn(&[("a", Some("v5"))]);
    fx.rewind(fifth, "conversation").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v5");
    let sixth = fx.turn(&[("a", Some("v6"))]);
    fx.rewind(sixth, "both").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v5");
    fx.rewind(first, "both").await.unwrap();
    assert_eq!(fx.text("a").unwrap(), "v0");
    assert_eq!(fx.text("b"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_and_damaged_contents_are_skipped() {
    let mut fx = Fx::new();
    fx.put("lost", "lost before");
    fx.put("damaged", "damaged before");
    let point = fx.turn(&[("lost", Some("x")), ("damaged", Some("y"))]);
    let blob = |text: &str| {
        let hash = fx.store.put_blob(text.as_bytes()).unwrap();
        fx.home.path().join("blobs").join(&hash[..2]).join(hash)
    };
    fs::remove_file(blob("lost before")).unwrap();
    fs::write(blob("damaged before"), "dam").unwrap();
    let skipped = vec![
        pair("damaged", "content_missing"),
        pair("lost", "content_missing"),
    ];
    let result = fx.rewind(point, "both").await.unwrap();
    assert_eq!(fx.skipped(&result), skipped);
    assert_eq!(fx.text("lost").unwrap(), "x");
    assert_eq!(fx.text("damaged").unwrap(), "y");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn links_folders_and_paths_outside_the_folder_are_not_written() {
    use std::os::unix::fs::symlink;
    let mut fx = Fx::new();
    let outside = tempfile::tempdir().unwrap();
    let outside = outside.path().canonicalize().unwrap();
    for name in ["link", "dangling", "sub/file", "folder"] {
        fx.put(name, "0");
    }
    fs::write(outside.join("approved"), "0").unwrap();
    let (turn, point) = fx.begin("go");
    for name in ["link", "dangling", "sub/file", "folder"] {
        fx.change(&turn, &fx.path(name), Some("1"));
    }
    fx.change(&turn, &outside.join("approved"), Some("1"));
    fx.end(turn);
    // Each path now leads somewhere else, to files holding what the session last wrote.
    fs::write(outside.join("target"), "1").unwrap();
    fs::write(outside.join("file"), "1").unwrap();
    fs::remove_file(fx.path("link")).unwrap();
    symlink(outside.join("target"), fx.path("link")).unwrap();
    fs::remove_file(fx.path("dangling")).unwrap();
    symlink(outside.join("nowhere"), fx.path("dangling")).unwrap();
    fs::remove_dir_all(fx.path("sub")).unwrap();
    symlink(&outside, fx.path("sub")).unwrap();
    fs::remove_file(fx.path("folder")).unwrap();
    fs::create_dir(fx.path("folder")).unwrap();

    let result = fx.rewind(point, "both").await.unwrap();
    let mut skipped = fx.skipped(&result);
    skipped.sort();
    let mut expected = vec![
        pair("dangling", "symlink"),
        pair("folder", "not_a_file"),
        pair("link", "symlink"),
        pair("sub/file", "symlink"),
        pair(outside.join("approved").to_str().unwrap(), "outside_root"),
    ];
    expected.sort();
    assert_eq!(skipped, expected);
    assert!(fx.files(&result).is_empty());
    for name in ["target", "file", "approved"] {
        assert_eq!(fs::read_to_string(outside.join(name)).unwrap(), "1");
    }
    assert!(!outside.join("nowhere").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_point_inside_a_turn_splits_by_call_and_skips_what_it_cannot() {
    let mut fx = Fx::new();
    for name in ["before", "after", "both"] {
        fx.put(name, "0");
    }
    let (turn, _) = fx.begin("go");
    fx.change(&turn, &fx.path("before"), Some("1"));
    fx.change(&turn, &fx.path("both"), Some("1"));
    let steer = fx.push(EventBody::Message {
        source: MessageSource::User,
        text: "and also".into(),
        attachments: vec![],
        mentions: vec![],
    });
    fx.change(&turn, &fx.path("both"), Some("2"));
    fx.change(&turn, &fx.path("after"), Some("1"));
    fx.end(turn);

    let result = fx.rewind(steer - 1, "both").await.unwrap();
    assert_eq!(fx.files(&result), vec![pair("after", "restore")]);
    assert_eq!(fx.skipped(&result), vec![pair("both", "split_turn")]);
    assert_eq!(fx.text("before").unwrap(), "1");
    assert_eq!(fx.text("both").unwrap(), "2");
    assert_eq!(fx.text("after").unwrap(), "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_and_foreign_tools_after_the_point_are_counted() {
    let mut fx = Fx::new();
    let shell = |fx: &Fx, status: ToolStatus, arguments: Value, detail: Value| {
        let (turn, before) = fx.begin("run");
        let call = fx.call_event(&turn, "shell", arguments);
        fx.result_event(&turn, &call, status, detail);
        fx.end(turn);
        before
    };
    shell(&fx, ToolStatus::Ok, json!({}), json!({"background": false}));
    let point = fx.turn(&[("a", Some("1"))]);
    shell(&fx, ToolStatus::Ok, json!({}), json!({"background": false}));
    shell(
        &fx,
        ToolStatus::Error,
        json!({}),
        json!({"background": false}),
    );
    shell(&fx, ToolStatus::Denied, json!({}), json!({}));
    let quiet = shell(
        &fx,
        ToolStatus::Ok,
        json!({"run_in_background": "true"}),
        json!({"background": true}),
    );
    let (turn, _) = fx.begin("tool");
    for name in ["mcp__files__move", "read"] {
        let call = fx.call_event(&turn, name, json!({}));
        fx.result_event(&turn, &call, ToolStatus::Ok, json!({}));
    }
    fx.end(turn);

    let preview = fx.preview(point).await;
    assert_eq!(preview["files"]["shell_commands"], 2);
    assert_eq!(preview["files"]["background_tasks"], 1);
    assert_eq!(preview["files"]["other_tools"], 1);
    let later = fx.preview(quiet).await;
    assert_eq!(later["files"]["shell_commands"], 0);
    assert_eq!(later["files"]["background_tasks"], 1);
    // No file to restore after that point.
    assert_eq!(later["files"]["files"], json!([]));
    let error = fx.rewind(quiet, "files").await.unwrap_err();
    assert_eq!(error["code"], "invalid_params");
    let result = fx.rewind(point, "both").await.unwrap();
    assert_eq!(result["files"]["shell_commands"], 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_another_session_is_changing_is_skipped() {
    let mut fx = Fx::new();
    fx.put("a", "0");
    let point = fx.turn(&[("a", Some("1"))]);
    let other = session(&fx.store, &fx.root);
    fx.store
        .acquire_lease(&fx.path("a").to_string_lossy(), &other)
        .unwrap();
    let result = fx.rewind(point, "files").await.unwrap();
    assert_eq!(fx.skipped(&result), vec![pair("a", "in_use")]);
    assert_eq!(fx.text("a").unwrap(), "1");
    // The journal does not claim the restore happened, so it works once the file is free.
    fx.store.release_leases(&other).unwrap();
    let result = fx.rewind(point, "files").await.unwrap();
    assert_eq!(fx.files(&result), vec![pair("a", "restore")]);
    assert_eq!(fx.text("a").unwrap(), "0");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_refusals_of_a_rewind_hold_for_files_and_previews() {
    let mut fx = Fx::new();
    let point = fx.turn(&[("a", Some("1"))]);
    let end = fx.last_seq();
    let side = fx
        .store
        .create_session(NewSession {
            cwd: fx.root.to_string_lossy().into_owned(),
            side_of: Some(fx.id.clone()),
            ..NewSession::default()
        })
        .unwrap()
        .id;
    let busy = session(&fx.store, &fx.root);
    for (id, through, code) in [
        ("ses_none".to_string(), 0, "not_found"),
        (side, 0, "invalid_params"),
        (fx.id.clone(), end, "invalid_params"),
    ] {
        for (method, params) in [
            ("sessions.rewind_preview", json!({})),
            ("sessions.rewind", json!({"restore": "files"})),
            ("sessions.rewind", json!({"restore": "both"})),
        ] {
            let mut params = params;
            params["session_id"] = json!(id);
            params["through_seq"] = json!(through);
            let error = fx.call(method, params).await.unwrap_err();
            assert_eq!(error["code"], code, "{method} {id}: {error}");
        }
    }
    let state = |fx: &Fx, id: &str, state| {
        let patch = d1v_core::SessionPatch {
            state: Some(state),
            ..Default::default()
        };
        fx.store.update_session(id, patch).unwrap();
    };
    state(&fx, &busy, d1v_proto::SessionState::Archived);
    let id = fx.id.clone();
    state(&fx, &id, d1v_proto::SessionState::Running);
    for method in ["sessions.rewind_preview", "sessions.rewind"] {
        let params = json!({"session_id": id, "through_seq": point, "restore": "files"});
        let error = fx.call(method, params).await.unwrap_err();
        assert_eq!(error["code"], "conflict", "{method}: {error}");
    }
    assert_eq!(fx.text("a").unwrap(), "1");
}

/// Plans a restore to `point` and stores its intent, as the daemon does before the first
/// file is touched.
fn intend(fx: &Fx, point: u64, conversation: bool) -> RestoreIntent {
    let session = fx.store.session(&fx.id).unwrap();
    let store: &dyn Store = &fx.store;
    let plan = restore::plan(store, &session, &fx.log(), &[], point).unwrap();
    let intent = RestoreIntent {
        id: new_id("restore"),
        session_id: fx.id.clone(),
        through_seq: point,
        conversation,
        log_end: fx.last_seq(),
        items: plan.items,
        report: plan.report,
    };
    fx.store.begin_restore(&intent).unwrap();
    intent
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restore_the_daemon_died_in_is_finished_at_the_next_start() {
    let mut fx = Fx::new();
    for name in ["a", "b", "c", "d"] {
        fx.put(name, "0");
    }
    let point = fx.turn(&[
        ("a", Some("1")),
        ("b", Some("1")),
        ("c", Some("1")),
        ("d", Some("1")),
    ]);
    let end = fx.last_seq();
    let intent = intend(&fx, point, true);
    let session = fx.store.session(&fx.id).unwrap();
    // `a` is done; `b` is journaled but not written; `c` is journaled and then changed
    // by the user before the daemon comes back; `d` was not reached.
    let done = restore::apply(
        &fx.store,
        &session,
        &intent.id,
        &intent.items[0],
        &fx.trash(),
        false,
    );
    assert!(matches!(done, restore::Applied::Done(_)));
    for item in &intent.items[1..3] {
        fx.store
            .record_restore(&fx.id, &intent.id, item, item.to_hash.as_deref())
            .unwrap();
    }
    fx.put("c", "user");

    fx.start().await;
    let texts: Vec<_> = ["a", "b", "c", "d"]
        .map(|name| fx.text(name).unwrap())
        .into();
    assert_eq!(texts, ["0", "0", "user", "0"]);
    assert!(fx.store.open_restores().unwrap().is_empty());
    let log = fx.log();
    assert_eq!(log.len() as u64, end + 2);
    assert!(matches!(
        log[end as usize].body,
        EventBody::Rewound { through_seq } if through_seq == point
    ));
    let EventBody::FilesRestored {
        restore_id, report, ..
    } = &log[end as usize + 1].body
    else {
        panic!("{log:?}");
    };
    assert_eq!(*restore_id, intent.id);
    assert_eq!((report.files.len(), report.skipped.len()), (3, 1));

    // And the finished restore can be undone like any other.
    let result = fx.rewind(end, "files").await.unwrap();
    assert_eq!(
        fx.files(&result),
        ["a", "b", "d"].map(|name| pair(name, "restore")).to_vec()
    );
    assert_eq!(fx.skipped(&result), vec![pair("c", "changed_since")]);
    assert_eq!(fx.text("a").unwrap(), "1");
    assert_eq!(fx.text("c").unwrap(), "user");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_logged_restore_is_not_repeated_and_a_late_one_hides_no_new_messages() {
    // The events are in the log and only the intent was left behind.
    let mut fx = Fx::new();
    fx.put("a", "0");
    let point = fx.turn(&[("a", Some("1"))]);
    let intent = intend(&fx, point, false);
    fx.push(EventBody::FilesRestored {
        restore_id: intent.id.clone(),
        through_seq: point,
        conversation: false,
        report: intent.report.clone(),
    });
    let end = fx.last_seq();
    fx.start().await;
    assert_eq!(fx.last_seq(), end);
    assert_eq!(fx.text("a").unwrap(), "1");
    assert!(fx.store.open_restores().unwrap().is_empty());

    // The session went on before the restore could be finished.
    let mut fx = Fx::new();
    fx.put("a", "0");
    let point = fx.turn(&[("a", Some("1"))]);
    intend(&fx, point, true);
    fx.turn(&[]);
    fx.start().await;
    assert_eq!(fx.text("a").unwrap(), "0");
    let log = fx.log();
    assert!(
        !log.iter()
            .any(|event| matches!(event.body, EventBody::Rewound { .. }))
    );
    assert!(matches!(
        log.last().unwrap().body,
        EventBody::FilesRestored {
            conversation: false,
            ..
        }
    ));
}
