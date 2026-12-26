use std::sync::Arc;
use std::thread;

use d1v_proto::{
    Decision, Effort, Engine, Lifetime, Origin, PermissionPreset, TaskKind, ToolStatus, Usage, Wake,
};

use super::*;

fn new_session(store: &SqliteStore, title: &str) -> SessionInfo {
    store
        .create_session(NewSession {
            title: title.into(),
            cwd: "/tmp/project".into(),
            parent_id: None,
            preset: PermissionPreset::Ask,
            engine: Engine::Native,
            provider: None,
            model: "gpt-x".into(),
            ..NewSession::default()
        })
        .unwrap()
}

/// A plain connection to the store's file, after the crate's process-wide setup (which
/// must not race with another thread opening SQLite).
fn raw_connection(paths: &Paths) -> Connection {
    configure_sqlite();
    Connection::open(paths.database()).unwrap()
}

fn main_path() -> Vec<String> {
    vec!["main".to_string()]
}

fn tool_call(turn: &str, call: &str) -> EventBody {
    EventBody::ToolCall {
        turn_id: turn.into(),
        call_id: call.into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "ls"}),
    }
}

fn tool_result(turn: &str, call: &str) -> EventBody {
    EventBody::ToolResult {
        turn_id: turn.into(),
        call_id: call.into(),
        status: ToolStatus::Ok,
        output: "ok".into(),
        detail: None,
    }
}

fn task(id: &str, session: &str, state: TaskState, ended_at: Option<Millis>) -> TaskRecord {
    TaskRecord {
        info: TaskInfo {
            id: id.into(),
            kind: TaskKind::Shell,
            title: format!("task {id}"),
            origin: Origin {
                session_id: session.into(),
                turn_id: Some("turn_1".into()),
                agent_path: main_path(),
            },
            command: Some("sleep 1".into()),
            cwd: Some("/tmp".into()),
            state,
            exit_code: None,
            pid: Some(42),
            ports: vec![3000],
            cpu: 1.5,
            rss: 1024,
            wake: Wake::Session {
                session_id: session.into(),
            },
            lifetime: Lifetime::Session,
            created_at: now_ms(),
            started_at: Some(now_ms()),
            ended_at,
        },
        pgid: Some(42),
        start_token: Some("token".into()),
        output_path: Some("/tmp/out.log".into()),
        env: vec![("A".into(), "1".into())],
    }
}

#[test]
fn session_round_trip_and_colors() {
    let store = SqliteStore::open_in_memory().unwrap();
    let a = new_session(&store, "a");
    assert!(a.id.starts_with("ses_"));
    assert_eq!(a.state, SessionState::Idle);
    assert_eq!(a.color, 0);
    assert_eq!(store.session(&a.id).unwrap(), a);

    let colors: Vec<u8> = (0..13)
        .map(|i| new_session(&store, &format!("s{i}")).color)
        .collect();
    assert_eq!(colors[0], 1);
    assert_eq!(colors[10], 11);
    assert_eq!(colors[11], 0);
    assert_eq!(colors[12], 1);

    let child = store
        .create_session(NewSession {
            title: "child".into(),
            cwd: "/tmp/project".into(),
            parent_id: Some(a.id.clone()),
            preset: PermissionPreset::ReadOnly,
            engine: Engine::Codex,
            provider: Some("openai".into()),
            model: "m".into(),
            ..NewSession::default()
        })
        .unwrap();
    assert_eq!(store.child_sessions(&a.id).unwrap(), vec![child.clone()]);

    let updated = store
        .update_session(
            &child.id,
            SessionPatch {
                title: Some("renamed".into()),
                state: Some(SessionState::Archived),
                provider: Some(None),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(updated.title, "renamed");
    assert_eq!(updated.provider, None);
    assert_eq!(updated.preset, PermissionPreset::ReadOnly);
    assert_eq!(store.session(&child.id).unwrap(), updated);

    assert_eq!(store.sessions(true).unwrap().len(), 15);
    let live = store.sessions(false).unwrap();
    assert_eq!(live.len(), 14);
    assert!(live.iter().all(|s| s.id != child.id));
    assert_eq!(live[0].id, a.id);

    assert!(matches!(
        store.session("ses_missing"),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        store.update_session("ses_missing", SessionPatch::default()),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn events_round_trip_and_paging() {
    let store = SqliteStore::open_in_memory().unwrap();
    let s = new_session(&store, "a");
    let bodies = vec![
        EventBody::Message {
            source: MessageSource::User,
            text: "hi".into(),
            attachments: Vec::new(),
            mentions: Vec::new(),
        },
        EventBody::TurnStarted {
            turn_id: "turn_1".into(),
            plan: false,
        },
        tool_call("turn_1", "call_1"),
        tool_result("turn_1", "call_1"),
        EventBody::ApprovalResolved {
            approval_id: "apr_1".into(),
            decision: Decision::AllowOnce,
            by: Some(MessageSource::Session {
                session_id: "ses_x".into(),
                title: None,
            }),
            feedback: Some("use make test instead".into()),
        },
        EventBody::TurnFinished {
            turn_id: "turn_1".into(),
            outcome: d1v_proto::TurnOutcome::Completed,
            wrap_up: None,
            usage: Usage {
                input_tokens: 1,
                output_tokens: 2,
                cached_tokens: 3,
            },
        },
    ];
    let mut appended = Vec::new();
    for body in &bodies {
        appended.push(
            store
                .append_event(&s.id, &main_path(), body.clone())
                .unwrap(),
        );
    }
    assert_eq!(
        appended.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 2, 3, 4, 5, 6]
    );
    let info = store.session(&s.id).unwrap();
    assert_eq!(info.last_seq, 6);
    assert!(info.updated_at >= s.updated_at);

    assert_eq!(store.events(&s.id, 0, 0).unwrap(), appended);
    assert_eq!(store.events(&s.id, 2, 2).unwrap(), appended[2..4].to_vec());
    assert!(store.events(&s.id, 6, 0).unwrap().is_empty());
    assert!(store.events("ses_other", 0, 0).unwrap().is_empty());
    assert!(matches!(
        store.append_event("ses_missing", &main_path(), bodies[0].clone()),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn concurrent_appends_have_no_gaps() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&Paths::new(dir.path())).unwrap());
    let s = new_session(&store, "a");
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let store = Arc::clone(&store);
            let id = s.id.clone();
            thread::spawn(move || {
                (0..50)
                    .map(|i| {
                        store
                            .append_event(
                                &id,
                                &main_path(),
                                EventBody::Error {
                                    message: format!("{t}-{i}"),
                                },
                            )
                            .unwrap()
                            .seq
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut seqs: Vec<u64> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    seqs.sort();
    assert_eq!(seqs, (1..=400).collect::<Vec<_>>());
    let events = store.events(&s.id, 0, 0).unwrap();
    assert_eq!(events.len(), 400);
    assert!(events.windows(2).all(|w| w[1].seq == w[0].seq + 1));
    assert_eq!(store.session(&s.id).unwrap().last_seq, 400);
}

#[test]
fn inbox_steer_and_queue() {
    let store = SqliteStore::open_in_memory().unwrap();
    let a = new_session(&store, "a");
    let b = new_session(&store, "b");
    let q1 = store
        .push_inbox(&a.id, MessageSource::User, "queued 1", Delivery::Queue)
        .unwrap();
    let s1 = store
        .push_inbox(&a.id, MessageSource::RemoteUser, "steer 1", Delivery::Steer)
        .unwrap();
    let q2 = store
        .push_inbox(&a.id, MessageSource::System, "queued 2", Delivery::Queue)
        .unwrap();
    let s2 = store
        .push_inbox(
            &a.id,
            MessageSource::Session {
                session_id: b.id.clone(),
                title: None,
            },
            "steer 2",
            Delivery::Steer,
        )
        .unwrap();
    store
        .push_inbox(&b.id, MessageSource::User, "for b", Delivery::Queue)
        .unwrap();
    assert!(q1.id.starts_with("inb_"));
    assert_eq!(
        store.sessions_with_inbox().unwrap(),
        vec![a.id.clone(), b.id.clone()]
    );

    assert_eq!(store.take_inbox(&a.id, true).unwrap(), vec![s1, s2]);
    assert!(store.take_inbox(&a.id, true).unwrap().is_empty());
    assert_eq!(store.take_inbox(&a.id, false).unwrap(), vec![q1, q2]);
    assert!(store.take_inbox(&a.id, false).unwrap().is_empty());
    assert_eq!(store.sessions_with_inbox().unwrap(), vec![b.id.clone()]);
}

#[test]
fn pending_inbox_lists_cancels_and_promotes() {
    let store = SqliteStore::open_in_memory().unwrap();
    let a = new_session(&store, "a");
    let b = new_session(&store, "b");
    let q1 = store
        .push_inbox(&a.id, MessageSource::User, "first", Delivery::Queue)
        .unwrap();
    let q2 = store
        .push_inbox_with(
            &a.id,
            MessageSource::User,
            "second",
            Delivery::Queue,
            MessageExtras {
                target: None,
                attachments: Vec::new(),
                mentions: vec![d1v_proto::Mention::File {
                    path: "src/a.rs".into(),
                    resolved_path: None,
                    exists: Some(true),
                }],
            },
        )
        .unwrap();
    let q3 = store
        .push_inbox(&a.id, MessageSource::User, "third", Delivery::Queue)
        .unwrap();
    store
        .push_inbox(&b.id, MessageSource::User, "for b", Delivery::Queue)
        .unwrap();

    // Listing does not take anything.
    assert_eq!(
        store.pending_inbox(&a.id).unwrap(),
        vec![q1.clone(), q2.clone(), q3.clone()]
    );
    assert_eq!(store.pending_inbox(&a.id).unwrap().len(), 3);
    assert!(store.pending_inbox("ses_none").unwrap().is_empty());

    // Cancel returns the item with its extras; a second cancel, or another session's
    // id, is not found.
    assert_eq!(store.cancel_inbox(&a.id, &q2.id).unwrap(), q2);
    assert!(matches!(
        store.cancel_inbox(&a.id, &q2.id),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        store.cancel_inbox(&b.id, &q1.id),
        Err(CoreError::NotFound(_))
    ));

    // Promote turns a queued item into a steer one, keeping its place.
    let promoted = store.promote_inbox(&a.id, &q3.id).unwrap();
    assert_eq!(promoted.delivery, Delivery::Steer);
    assert_eq!(promoted.text, "third");
    assert_eq!(
        store.pending_inbox(&a.id).unwrap(),
        vec![q1.clone(), promoted.clone()]
    );
    assert_eq!(store.take_inbox(&a.id, true).unwrap(), vec![promoted]);
    // Taken items are gone for cancel and promote alike.
    assert!(matches!(
        store.promote_inbox(&a.id, &q3.id),
        Err(CoreError::NotFound(_))
    ));
    assert_eq!(store.take_inbox(&a.id, false).unwrap(), vec![q1.clone()]);
    assert!(matches!(
        store.cancel_inbox(&a.id, &q1.id),
        Err(CoreError::NotFound(_))
    ));
    assert!(store.pending_inbox(&a.id).unwrap().is_empty());
    assert_eq!(store.pending_inbox(&b.id).unwrap().len(), 1);
}

#[test]
fn tasks_round_trip_filter_and_prune() {
    let store = SqliteStore::open_in_memory().unwrap();
    let running = task("task_1", "ses_a", TaskState::Running, None);
    let mut done_old = task("task_2", "ses_a", TaskState::Succeeded, Some(1_000));
    done_old.info.kind = TaskKind::Build;
    let done_new = task("task_3", "ses_b", TaskState::Failed, Some(5_000));
    let waiting_old = task("task_4", "ses_b", TaskState::Waiting, Some(1_000));
    for record in [&running, &done_old, &done_new, &waiting_old] {
        store.put_task(record).unwrap();
    }
    assert_eq!(store.task("task_1").unwrap(), running);
    assert!(matches!(store.task("task_x"), Err(CoreError::NotFound(_))));

    // Upsert.
    let mut updated = running.clone();
    updated.info.state = TaskState::Stopped;
    updated.info.ended_at = Some(2_000);
    updated.pgid = None;
    store.put_task(&updated).unwrap();
    assert_eq!(store.task("task_1").unwrap(), updated);
    store.put_task(&running).unwrap();

    let ids = |filter: TaskFilter| {
        store
            .tasks(&filter)
            .unwrap()
            .into_iter()
            .map(|t| t.info.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(TaskFilter::default()), vec!["task_1", "task_4"]);
    assert_eq!(
        ids(TaskFilter {
            include_finished: true,
            ..Default::default()
        }),
        vec!["task_1", "task_2", "task_3", "task_4"]
    );
    assert_eq!(
        ids(TaskFilter {
            session_id: Some("ses_a".into()),
            include_finished: true,
            ..Default::default()
        }),
        vec!["task_1", "task_2"]
    );
    assert_eq!(
        ids(TaskFilter {
            kind: Some(TaskKind::Build),
            include_finished: true,
            ..Default::default()
        }),
        vec!["task_2"]
    );
    assert_eq!(
        ids(TaskFilter {
            state: Some(TaskState::Failed),
            ..Default::default()
        }),
        vec!["task_3"]
    );
    assert_eq!(
        ids(TaskFilter {
            turn_id: Some("turn_1".into()),
            session_id: Some("ses_b".into()),
            ..Default::default()
        }),
        vec!["task_4"]
    );

    // Only terminal tasks ended before the cutoff go; the waiting one stays.
    assert_eq!(store.prune_tasks(3_000).unwrap(), vec!["task_2"]);
    assert_eq!(store.prune_tasks(10_000).unwrap(), vec!["task_3"]);
    assert!(store.prune_tasks(10_000).unwrap().is_empty());
    assert_eq!(
        ids(TaskFilter {
            include_finished: true,
            ..Default::default()
        }),
        vec!["task_1", "task_4"]
    );
}

#[test]
fn grants_round_trip() {
    let store = SqliteStore::open_in_memory().unwrap();
    let g1 = Grant {
        id: "grant_1".into(),
        session_id: None,
        cwd: "/p".into(),
        tool: "bash".into(),
        pattern: "npm test*".into(),
        created_at: 1,
    };
    let g2 = Grant {
        id: "grant_2".into(),
        session_id: Some("ses_a".into()),
        cwd: "/p".into(),
        tool: "edit".into(),
        pattern: "src/**".into(),
        created_at: 2,
    };
    store.add_grant(&g1).unwrap();
    store.add_grant(&g2).unwrap();
    assert!(matches!(store.add_grant(&g1), Err(CoreError::Conflict(_))));
    assert_eq!(store.grants().unwrap(), vec![g1.clone(), g2.clone()]);
    store.revoke_grant("grant_1").unwrap();
    assert_eq!(store.grants().unwrap(), vec![g2]);
    assert!(matches!(
        store.revoke_grant("grant_1"),
        Err(CoreError::NotFound(_))
    ));
}

#[test]
fn journal_first_before_wins() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let store = SqliteStore::open(&paths).unwrap();

    store
        .record_change("ses_a", "turn_1", "/p/a.txt", Some(b"v0"), Some(b"v1"))
        .unwrap();
    store
        .record_change("ses_a", "turn_1", "/p/a.txt", Some(b"v1"), Some(b"v2"))
        .unwrap();
    store
        .record_change("ses_a", "turn_1", "/p/new.txt", None, Some(b"fresh"))
        .unwrap();
    store
        .record_change("ses_a", "turn_2", "/p/a.txt", Some(b"v2"), None)
        .unwrap();
    store
        .record_change("ses_b", "turn_9", "/p/a.txt", Some(b"x"), Some(b"y"))
        .unwrap();

    let turn1 = store.journal("ses_a", Some("turn_1")).unwrap();
    assert_eq!(turn1.len(), 2);
    assert_eq!(turn1[0].path, "/p/a.txt");
    assert_eq!(
        store.blob(turn1[0].before_hash.as_ref().unwrap()).unwrap(),
        b"v0"
    );
    assert_eq!(
        store.blob(turn1[0].after_hash.as_ref().unwrap()).unwrap(),
        b"v2"
    );
    assert_eq!(turn1[1].before_hash, None);
    assert_eq!(
        store.blob(turn1[1].after_hash.as_ref().unwrap()).unwrap(),
        b"fresh"
    );

    let all = store.journal("ses_a", None).unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].turn_id, "turn_2");
    assert_eq!(all[2].after_hash, None);
    assert_eq!(
        store.blob(all[2].before_hash.as_ref().unwrap()).unwrap(),
        b"v2"
    );

    // Blobs are content-addressed files under blobs/<first2>/<hash>.
    let hash = store.put_blob(b"v0").unwrap();
    assert_eq!(Some(&hash), turn1[0].before_hash.as_ref());
    assert_eq!(hash, sha256_hex(b"v0"));
    assert!(paths.blobs().join(&hash[..2]).join(&hash).is_file());

    assert!(matches!(
        store.blob(&"0".repeat(64)),
        Err(CoreError::NotFound(_))
    ));
    assert!(matches!(
        store.blob("../../etc/passwd"),
        Err(CoreError::Invalid(_))
    ));
}

#[test]
fn the_journal_says_when_a_content_was_not_seen() {
    let store = SqliteStore::open_in_memory().unwrap();
    store.record_unknown("s", "t", "/p/a", Some(b"1")).unwrap();
    store
        .record_change("s", "t", "/p/b", Some(b"0"), Some(b"1"))
        .unwrap();
    store.record_unknown("s", "t", "/p/b", Some(b"2")).unwrap();
    let rows = store.journal("s", None).unwrap();
    assert_eq!(rows[0].before_hash.as_deref(), Some(UNKNOWN_CONTENT));
    assert!(store.blob(UNKNOWN_CONTENT).is_err());
    // The first content stays, but not for a restore: somebody else was in between.
    assert_ne!(rows[1].before_hash.as_deref(), Some(UNKNOWN_CONTENT));
    assert!(rows[1].foreign);
}

#[test]
fn the_journal_notes_foreign_changes_modes_and_restores() {
    let store = SqliteStore::open_in_memory().unwrap();
    let record = |turn: &str, before: Option<&[u8]>, after: Option<&[u8]>, mode| {
        store
            .record_change_with_mode("s", turn, "/p/a", before, after, mode)
            .unwrap()
    };
    record("t1", Some(b"v0"), Some(b"v1"), Some(0o755));
    record("t1", Some(b"v1"), Some(b"v2"), Some(0o600));
    let row = store.journal("s", Some("t1")).unwrap().remove(0);
    assert_eq!((row.before_mode, row.foreign), (Some(0o755), false));
    // The file held something else than what the turn wrote last.
    record("t1", Some(b"other"), Some(b"v3"), None);
    record("t1", Some(b"v3"), Some(b"v4"), None);
    assert!(store.journal("s", Some("t1")).unwrap()[0].foreign);
    // Deleted and created again within a turn is one unbroken chain.
    record("t2", Some(b"v4"), None, None);
    record("t2", None, Some(b"v5"), None);
    assert!(!store.journal("s", Some("t2")).unwrap()[0].foreign);

    let item = RestoreItem {
        path: "/p/a".into(),
        from_hash: Some(sha256_hex(b"v5")),
        from_mode: Some(0o644),
        to_hash: Some(sha256_hex(b"v4")),
        to_mode: None,
    };
    let intent = RestoreIntent {
        id: "restore_1".into(),
        session_id: "s".into(),
        through_seq: 3,
        conversation: true,
        log_end: 9,
        items: vec![item.clone()],
        report: Default::default(),
    };
    store.begin_restore(&intent).unwrap();
    assert_eq!(store.open_restores().unwrap(), vec![intent]);
    store
        .record_restore("s", "restore_1", &item, item.to_hash.as_deref())
        .unwrap();
    store
        .record_restore("s", "restore_1", &item, item.from_hash.as_deref())
        .unwrap();
    let row = store.journal("s", Some("restore_1")).unwrap().remove(0);
    assert_eq!(row.after_hash, item.from_hash);
    assert!(!row.foreign);
    store.end_restore("restore_1").unwrap();
    assert!(store.open_restores().unwrap().is_empty());
}

#[test]
fn in_memory_blobs() {
    let store = SqliteStore::open_in_memory().unwrap();
    let hash = store.put_blob(b"hello").unwrap();
    assert_eq!(store.blob(&hash).unwrap(), b"hello");
    assert_eq!(store.put_blob(b"hello").unwrap(), hash);
}

#[test]
fn lease_conflict_and_takeover() {
    let store = SqliteStore::open_in_memory().unwrap();
    let a = new_session(&store, "a");
    let b = new_session(&store, "b");
    let c = new_session(&store, "c");

    store.acquire_lease("/p/x", &a.id).unwrap();
    store.acquire_lease("/p/x", &a.id).unwrap(); // renew
    assert_eq!(store.acquire_lease("/p/x", &b.id), Err(a.id.clone()));
    store.acquire_lease("/p/y", &b.id).unwrap();

    // Archived holder: free.
    store
        .update_session(
            &a.id,
            SessionPatch {
                state: Some(SessionState::Archived),
                ..Default::default()
            },
        )
        .unwrap();
    store.acquire_lease("/p/x", &b.id).unwrap();
    assert_eq!(store.acquire_lease("/p/x", &c.id), Err(b.id.clone()));

    // Holder that does not exist: free.
    store.acquire_lease("/p/z", "ses_gone").unwrap();
    store.acquire_lease("/p/z", &c.id).unwrap();

    // Stale holder: free.
    assert_eq!(store.acquire_lease("/p/y", &c.id), Err(b.id.clone()));
    store.age_leases(LEASE_TTL_MS + 1);
    store.acquire_lease("/p/y", &c.id).unwrap();

    // Release frees everything the session holds.
    store.acquire_lease("/p/w", &b.id).unwrap();
    store.release_leases(&b.id).unwrap();
    store.acquire_lease("/p/x", &c.id).unwrap();
    store.acquire_lease("/p/w", &c.id).unwrap();
}

#[test]
fn migration_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path().join("nested/root"));
    let id = {
        let store = SqliteStore::open(&paths).unwrap();
        assert_eq!(store.schema_version().unwrap() as usize, MIGRATIONS.len());
        let s = new_session(&store, "a");
        store
            .append_event(&s.id, &main_path(), tool_call("t", "c"))
            .unwrap();
        s.id
    };
    assert!(paths.database().is_file());
    assert!(paths.blobs().is_dir());

    let store = SqliteStore::open(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap() as usize, MIGRATIONS.len());
    assert_eq!(store.session(&id).unwrap().last_seq, 1);
    assert_eq!(store.events(&id, 0, 0).unwrap().len(), 1);
    // The colour counter survives reopening.
    assert_eq!(new_session(&store, "b").color, 1);

    // Two handles on one file at the same time.
    let second = SqliteStore::open(&paths).unwrap();
    assert_eq!(second.sessions(true).unwrap().len(), 2);
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    drop(SqliteStore::open(&paths).unwrap());
    let conn = raw_connection(&paths);
    conn.pragma_update(None, "user_version", MIGRATIONS.len() as u32 + 1)
        .unwrap();
    drop(conn);
    assert!(matches!(
        SqliteStore::open(&paths),
        Err(CoreError::Storage(_))
    ));
}

#[test]
fn marks_interrupted_sessions() {
    let store = SqliteStore::open_in_memory().unwrap();
    let set = |id: &str, state| {
        store
            .update_session(
                id,
                SessionPatch {
                    state: Some(state),
                    ..Default::default()
                },
            )
            .unwrap()
    };
    let idle = new_session(&store, "idle");
    let running = new_session(&store, "running");
    let waiting = new_session(&store, "waiting");
    let archived = new_session(&store, "archived");
    set(&running.id, SessionState::Running);
    set(&waiting.id, SessionState::Waiting);
    set(&archived.id, SessionState::Archived);

    let marked = store.mark_interrupted_sessions().unwrap();
    assert_eq!(
        marked.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        vec![running.id.clone(), waiting.id.clone()]
    );
    assert!(marked.iter().all(|s| s.state == SessionState::Interrupted));
    assert_eq!(
        store.session(&running.id).unwrap().state,
        SessionState::Interrupted
    );
    assert_eq!(store.session(&idle.id).unwrap().state, SessionState::Idle);
    assert_eq!(
        store.session(&archived.id).unwrap().state,
        SessionState::Archived
    );
    assert!(store.mark_interrupted_sessions().unwrap().is_empty());
}

#[test]
fn detects_open_tool_calls() {
    let store = SqliteStore::open_in_memory().unwrap();
    let a = new_session(&store, "a");
    let b = new_session(&store, "b");
    let path = main_path();
    store
        .append_event(&a.id, &path, tool_call("turn_1", "call_1"))
        .unwrap();
    store
        .append_event(&a.id, &path, tool_call("turn_1", "call_2"))
        .unwrap();
    store
        .append_event(&a.id, &path, tool_result("turn_1", "call_1"))
        .unwrap();
    store
        .append_event(&a.id, &path, tool_call("turn_2", "call_3"))
        .unwrap();
    // A result with the same call id in another session does not close it.
    store
        .append_event(&b.id, &path, tool_result("turn_2", "call_3"))
        .unwrap();

    assert_eq!(
        store.open_tool_calls(&a.id).unwrap(),
        vec![
            ("turn_1".to_string(), "call_2".to_string()),
            ("turn_2".to_string(), "call_3".to_string()),
        ]
    );
    store
        .append_event(&a.id, &path, tool_result("turn_1", "call_2"))
        .unwrap();
    assert_eq!(
        store.open_tool_calls(&a.id).unwrap(),
        vec![("turn_2".to_string(), "call_3".to_string())]
    );
    assert!(store.open_tool_calls(&b.id).unwrap().is_empty());
}

#[test]
fn stored_text_matches_wire_format() {
    let store = SqliteStore::open_in_memory().unwrap();
    let s = new_session(&store, "a");
    store
        .push_inbox(
            &s.id,
            MessageSource::Session {
                session_id: "ses_x".into(),
                title: None,
            },
            "hi",
            Delivery::Steer,
        )
        .unwrap();
    let conn = store.writer.lock();
    let (state, engine): (String, String) = conn
        .query_row("SELECT state, engine FROM sessions", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((state.as_str(), engine.as_str()), ("idle", "native"));
    let (source, delivery): (String, String) = conn
        .query_row("SELECT source, delivery FROM inbox", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(source, r#"{"kind":"session","session_id":"ses_x"}"#);
    assert_eq!(delivery, "steer");
}

#[test]
fn append_events_are_consecutive() {
    let dir = tempfile::tempdir().unwrap();
    let file = SqliteStore::open(&Paths::new(dir.path())).unwrap();
    let memory = SqliteStore::open_in_memory().unwrap();
    for store in [&file, &memory] {
        let s = new_session(store, "a");
        let path = main_path();
        store
            .append_event(&s.id, &path, tool_call("t", "c1"))
            .unwrap();
        let batch = store
            .append_events(
                &s.id,
                &path,
                vec![
                    tool_result("t", "c1"),
                    tool_call("t", "c2"),
                    tool_result("t", "c2"),
                ],
            )
            .unwrap();
        assert_eq!(batch.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 3, 4]);
        assert!(
            batch
                .iter()
                .all(|e| e.at == batch[0].at && e.agent_path == path)
        );
        assert_eq!(store.events(&s.id, 0, 0).unwrap()[1..], batch[..]);
        assert_eq!(store.session(&s.id).unwrap().last_seq, 4);
        assert!(store.open_tool_calls(&s.id).unwrap().is_empty());

        // An empty batch is a no-op; an unknown session is NotFound and writes nothing.
        assert!(
            store
                .append_events(&s.id, &path, vec![])
                .unwrap()
                .is_empty()
        );
        assert!(matches!(
            store.append_events("ses_missing", &path, vec![tool_call("t", "x")]),
            Err(CoreError::NotFound(_))
        ));
        assert_eq!(
            store
                .append_event(&s.id, &path, tool_call("t", "c3"))
                .unwrap()
                .seq,
            5
        );
    }

    // Batches and single appends from several threads interleave without gaps.
    let store = Arc::new(file);
    let s = new_session(&store, "shared");
    let handles: Vec<_> = (0..4)
        .map(|t| {
            let (store, id) = (store.clone(), s.id.clone());
            thread::spawn(move || {
                for i in 0..25 {
                    if t % 2 == 0 {
                        store
                            .append_events(
                                &id,
                                &main_path(),
                                vec![tool_call("t", &format!("{t}-{i}a")); 3],
                            )
                            .unwrap();
                    } else {
                        store
                            .append_event(&id, &main_path(), tool_call("t", &format!("{t}-{i}")))
                            .unwrap();
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    let seqs: Vec<u64> = store
        .events(&s.id, 0, 0)
        .unwrap()
        .iter()
        .map(|e| e.seq)
        .collect();
    assert_eq!(seqs, (1..=2 * 25 * 3 + 2 * 25).collect::<Vec<u64>>());
}

/// A read issued after a write returned sees it, on the same thread and on another one
/// told about the write, while the read pool is busy on every core.
#[test]
fn reads_see_writes_that_returned() {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteStore::open(&Paths::new(dir.path())).unwrap());
    let latest = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let watched = new_session(&store, "watched");

    // Readers on other threads check that a seq published after its write returned is
    // always visible to them.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watchers: Vec<_> = (0..4)
        .map(|_| {
            let (store, latest, stop, id) = (
                store.clone(),
                latest.clone(),
                stop.clone(),
                watched.id.clone(),
            );
            thread::spawn(move || {
                let mut checks = 0;
                while !stop.load(std::sync::atomic::Ordering::Acquire) {
                    let seen = latest.load(std::sync::atomic::Ordering::Acquire);
                    assert!(store.session(&id).unwrap().last_seq >= seen);
                    if seen > 0 {
                        assert_eq!(store.events(&id, seen - 1, 1).unwrap()[0].seq, seen);
                    }
                    checks += 1;
                }
                checks
            })
        })
        .collect();

    let writers: Vec<_> = (0..8)
        .map(|t| {
            let (store, latest, watched) = (store.clone(), latest.clone(), watched.id.clone());
            thread::spawn(move || {
                let s = new_session(&store, &format!("w{t}"));
                for i in 0..150 {
                    let event = store
                        .append_event(&s.id, &main_path(), tool_call("t", &format!("c{i}")))
                        .unwrap();
                    // Same thread, right after the write returned.
                    let page = store.events(&s.id, event.seq - 1, 0).unwrap();
                    assert_eq!(page, vec![event.clone()]);
                    assert_eq!(store.session(&s.id).unwrap().last_seq, event.seq);

                    let id = format!("task_{t}_{i}");
                    store
                        .put_task(&task(&id, &s.id, TaskState::Running, None))
                        .unwrap();
                    assert_eq!(store.task(&id).unwrap().info.state, TaskState::Running);
                    store
                        .put_task(&task(&id, &s.id, TaskState::Succeeded, Some(now_ms())))
                        .unwrap();
                    let open = store
                        .tasks(&TaskFilter {
                            session_id: Some(s.id.clone()),
                            ..Default::default()
                        })
                        .unwrap();
                    assert!(open.is_empty(), "finished task still listed as open");

                    if t == 0 {
                        let event = store
                            .append_event(&watched, &main_path(), tool_call("t", "w"))
                            .unwrap();
                        latest.fetch_max(event.seq, std::sync::atomic::Ordering::Release);
                    }
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Release);
    for watcher in watchers {
        assert!(watcher.join().unwrap() > 0);
    }

    let pool = store.readers.as_ref().unwrap();
    let state = pool.state.lock();
    assert!((2..=MAX_READERS).contains(&pool.max));
    assert!(state.open <= pool.max && state.idle.len() == state.open);
}

#[test]
fn readers_are_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&Paths::new(dir.path())).unwrap();
    let error = store
        .read(|conn| {
            conn.execute("DELETE FROM sessions", [])
                .map_err(db)
                .map(|_| ())
        })
        .unwrap_err();
    assert!(matches!(error, CoreError::Storage(_)), "{error}");
}

#[test]
fn upgrades_a_version_1_database() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    {
        let conn = raw_connection(&paths);
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 1;
             INSERT INTO sessions(id, title, cwd, state, preset, engine, model, color,
                 last_seq, created_at, updated_at)
             VALUES ('ses_1', 't', '/', 'idle', 'ask', 'native', 'm', 0, 1, 0, 0);
             INSERT INTO events(session_id, seq, at, agent_path, kind, turn_id, call_id, body)
             VALUES ('ses_1', 1, 0, '[\"main\"]', 'tool_call', 'turn_1', 'call_1',
                 '{\"type\":\"tool_call\",\"turn_id\":\"turn_1\",\"call_id\":\"call_1\",\"name\":\"bash\",\"arguments\":{}}');",
        )
        .unwrap();
    }
    let store = SqliteStore::open(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap() as usize, MIGRATIONS.len());
    // An existing database keeps its page size.
    assert_eq!(page_size(&store), 4096);
    assert_eq!(
        store.open_tool_calls("ses_1").unwrap(),
        vec![("turn_1".to_string(), "call_1".to_string())]
    );
    let next = store
        .append_event("ses_1", &main_path(), tool_result("turn_1", "call_1"))
        .unwrap();
    assert_eq!(next.seq, 2);
    assert!(store.open_tool_calls("ses_1").unwrap().is_empty());
    let indexes: Vec<String> = store
        .read(|conn| {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name")
                .map_err(db)?;
            let rows = stmt.query_map([], |row| row.get(0)).map_err(db)?;
            rows.collect::<rusqlite::Result<_>>().map_err(db)
        })
        .unwrap();
    assert_eq!(
        indexes,
        [
            "events_kind_call",
            "inbox_session",
            "leases_session",
            "sessions_parent",
            "tasks_session_created",
            "tasks_state"
        ]
    );
}

/// `EXPLAIN QUERY PLAN` lines of `sql` with `args` bound.
fn query_plan(conn: &Connection, sql: &str, args: &[rusqlite::types::Value]) -> Vec<String> {
    let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
    let rows = stmt
        .query_map(rusqlite::params_from_iter(args), |row| {
            row.get::<_, String>(3)
        })
        .unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

/// No query the store issues reads a whole events, tasks, inbox or file_journal
/// table; each is a search on the primary key or an index (or a scan of a covering
/// index, which only `sessions_with_inbox` needs to group the pending items).
#[test]
fn queries_use_indexes() {
    use rusqlite::types::Value;
    let text = |s: &str| Value::Text(s.into());
    let mut queries: Vec<(String, String, Vec<Value>)> = vec![
        (
            "events".into(),
            SQL_EVENTS.into(),
            vec![text("s"), Value::Integer(0), Value::Integer(500)],
        ),
        (
            "open_tool_calls".into(),
            SQL_OPEN_TOOL_CALLS.into(),
            vec![text("s")],
        ),
        (
            "bump_seq".into(),
            SQL_BUMP_SEQ.into(),
            vec![Value::Integer(1), Value::Integer(0), text("s")],
        ),
        (
            "take_inbox".into(),
            SQL_TAKE_INBOX_ALL.into(),
            vec![text("s")],
        ),
        (
            "take_inbox_steer".into(),
            SQL_TAKE_INBOX_STEER.into(),
            vec![text("s"), text("steer")],
        ),
        (
            "sessions_with_inbox".into(),
            SQL_SESSIONS_WITH_INBOX.into(),
            vec![],
        ),
        (
            "pending_inbox".into(),
            SQL_PENDING_INBOX.into(),
            vec![text("s")],
        ),
        (
            "cancel_inbox".into(),
            SQL_CANCEL_INBOX.into(),
            vec![text("s"), text("i")],
        ),
        (
            "promote_inbox".into(),
            SQL_PROMOTE_INBOX.into(),
            vec![text("s"), text("i"), text("steer")],
        ),
        ("task".into(), SQL_TASK.into(), vec![text("t")]),
        (
            "journal_exists".into(),
            SQL_JOURNAL_EXISTS.into(),
            vec![text("s"), text("t"), text("p")],
        ),
        (
            "journal_update".into(),
            SQL_JOURNAL_UPDATE.into(),
            vec![text("h"), text("s"), text("t"), text("p"), text("b")],
        ),
        (
            "journal_session".into(),
            SQL_JOURNAL_SESSION.into(),
            vec![text("s")],
        ),
        (
            "journal_turn".into(),
            SQL_JOURNAL_TURN.into(),
            vec![text("s"), text("t")],
        ),
        ("session".into(), SQL_SESSION.into(), vec![text("s")]),
        (
            "child_sessions".into(),
            SQL_CHILD_SESSIONS.into(),
            vec![text("s")],
        ),
    ];
    // Every task filter the daemon builds, except the unfiltered full listing
    // (`include_finished` alone), which returns every row and so must scan.
    let filters = [
        TaskFilter::default(),
        TaskFilter {
            session_id: Some("s".into()),
            ..Default::default()
        },
        TaskFilter {
            session_id: Some("s".into()),
            include_finished: true,
            ..Default::default()
        },
        TaskFilter {
            session_id: Some("s".into()),
            turn_id: Some("t".into()),
            ..Default::default()
        },
        TaskFilter {
            kind: Some(TaskKind::Shell),
            ..Default::default()
        },
        TaskFilter {
            state: Some(TaskState::Failed),
            include_finished: true,
            ..Default::default()
        },
    ];
    for filter in &filters {
        let (sql, args) = tasks_query(filter).unwrap();
        queries.push((
            format!("tasks {filter:?}"),
            sql,
            args.into_iter().map(Value::Text).collect(),
        ));
    }
    let (clause, args) = prune_clause(1);
    queries.push((
        "prune_tasks select".into(),
        format!("SELECT id FROM tasks WHERE {clause} ORDER BY ended_at, rowid"),
        args.clone(),
    ));
    queries.push((
        "prune_tasks delete".into(),
        format!("DELETE FROM tasks WHERE {clause}"),
        args,
    ));

    let store = SqliteStore::open_in_memory().unwrap();
    let conn = store.writer.lock();
    for (name, sql, args) in &queries {
        let plan = query_plan(&conn, sql, args);
        // `c` and `r` are the aliases of events in open_tool_calls.
        let scanned = ["events", "tasks", "inbox", "file_journal", "c", "r"];
        let full_scan = plan.iter().any(|line| {
            line.strip_prefix("SCAN ")
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|table| scanned.contains(&table))
                && !line.contains("COVERING INDEX")
        });
        assert!(!full_scan, "{name}: full table scan in {plan:#?}");
    }

    // The hot reads use the intended index.
    let plan = query_plan(
        &conn,
        SQL_EVENTS,
        &[text("s"), Value::Integer(0), Value::Integer(500)],
    );
    assert!(
        plan.iter()
            .any(|l| l.contains("USING PRIMARY KEY (session_id=? AND seq>?)")),
        "{plan:#?}"
    );
    let plan = query_plan(&conn, SQL_OPEN_TOOL_CALLS, &[text("s")]);
    assert!(
        plan.iter()
            .all(|l| !l.contains("SEARCH") || l.contains("COVERING INDEX events_kind_call")),
        "{plan:#?}"
    );
    let (sql, args) = tasks_query(&filters[1]).unwrap();
    let plan = query_plan(
        &conn,
        &sql,
        &args.into_iter().map(Value::Text).collect::<Vec<_>>(),
    );
    assert!(
        plan.iter().any(|l| l.contains("tasks_session_created")),
        "{plan:#?}"
    );
}

fn page_size(store: &SqliteStore) -> u32 {
    store
        .read(|conn| {
            conn.query_row("PRAGMA page_size", [], |row| row.get(0))
                .map_err(db)
        })
        .unwrap()
}

#[test]
fn new_databases_use_16k_pages() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let store = SqliteStore::open(&paths).unwrap();
    assert_eq!(page_size(&store), 16384);
    // A 1 KiB tool result stays on its leaf page: no overflow page per event.
    let s = new_session(&store, "a");
    for i in 0..200 {
        store
            .append_event(
                &s.id,
                &main_path(),
                EventBody::ToolResult {
                    turn_id: "t".into(),
                    call_id: format!("c{i}"),
                    status: ToolStatus::Ok,
                    output: "x".repeat(1024),
                    detail: None,
                },
            )
            .unwrap();
    }
    let overflow: i64 = store
        .read(|conn| {
            conn.query_row(
                "SELECT count(*) FROM dbstat WHERE name = 'events' AND pagetype = 'overflow'",
                [],
                |row| row.get(0),
            )
            .map_err(db)
        })
        .unwrap();
    assert_eq!(overflow, 0);
    drop(store);
    // Reopening keeps it.
    assert_eq!(page_size(&SqliteStore::open(&paths).unwrap()), 16384);
}

#[test]
fn stores_titles_and_project_metadata() {
    let store = SqliteStore::open_in_memory().unwrap();
    let created = store
        .create_session(NewSession {
            title: "New session".into(),
            title_source: TitleSource::Placeholder,
            cwd: "/work/repo/web".into(),
            project_root: Some("/work/repo".into()),
            branch: Some("main".into()),
            model: "m".into(),
            ..NewSession::default()
        })
        .unwrap();
    assert_eq!(created.title_source, TitleSource::Placeholder);
    assert_eq!(created.emoji, None);
    assert_eq!(store.session(&created.id).unwrap(), created);

    let auto = store
        .update_session(
            &created.id,
            SessionPatch {
                title: Some("Fix login".into()),
                emoji: Some("🐛".into()),
                title_source: Some(TitleSource::Auto),
                branch: Some(None),
                automatic: true,
                ..SessionPatch::default()
            },
        )
        .unwrap();
    assert_eq!(auto.title, "Fix login");
    assert_eq!(auto.emoji.as_deref(), Some("🐛"));
    assert_eq!(auto.title_source, TitleSource::Auto);
    assert_eq!(auto.branch, None);
    assert_eq!(auto.project_root.as_deref(), Some("/work/repo"));
    assert_eq!(store.session(&created.id).unwrap(), auto);
}

#[test]
fn automatic_patches_keep_what_the_user_set() {
    let store = SqliteStore::open_in_memory().unwrap();
    let id = new_session(&store, "New session").id;
    let automatic = |title: &str, emoji: &str| SessionPatch {
        title: Some(title.into()),
        emoji: Some(emoji.into()),
        title_source: Some(TitleSource::Auto),
        branch: Some(Some("dev".into())),
        automatic: true,
        ..SessionPatch::default()
    };

    // A user-chosen emoji survives a generated title; the title still changes.
    store
        .update_session(
            &id,
            SessionPatch {
                emoji: Some("🎉".into()),
                emoji_by_user: true,
                ..SessionPatch::default()
            },
        )
        .unwrap();
    let after = store.update_session(&id, automatic("Auto", "✨")).unwrap();
    assert_eq!(after.title, "Auto");
    assert_eq!(after.emoji.as_deref(), Some("🎉"));

    // A user title stops every automatic title change; other fields still apply.
    store
        .update_session(
            &id,
            SessionPatch {
                title: Some("Mine".into()),
                title_source: Some(TitleSource::User),
                ..SessionPatch::default()
            },
        )
        .unwrap();
    let after = store.update_session(&id, automatic("Again", "🐛")).unwrap();
    assert_eq!(after.title, "Mine");
    assert_eq!(after.title_source, TitleSource::User);
    assert_eq!(after.emoji.as_deref(), Some("🎉"));
    assert_eq!(after.branch.as_deref(), Some("dev"));

    // Non-automatic patches (the user) always apply.
    let after = store
        .update_session(
            &id,
            SessionPatch {
                emoji: Some("🔥".into()),
                ..SessionPatch::default()
            },
        )
        .unwrap();
    assert_eq!(after.emoji.as_deref(), Some("🔥"));
}

#[test]
fn upgrades_a_version_2_database_keeping_old_titles() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    {
        let conn = raw_connection(&paths);
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 2;
             INSERT INTO sessions(id, title, cwd, state, preset, engine, model, color,
                 last_seq, created_at, updated_at)
             VALUES ('ses_old', 'project-dir', '/p', 'idle', 'ask', 'native', 'm', 3, 0, 5, 6);",
        )
        .unwrap();
    }
    let store = SqliteStore::open(&paths).unwrap();
    assert_eq!(store.schema_version().unwrap() as usize, MIGRATIONS.len());
    assert_eq!(MIGRATIONS.len(), 9);
    let old = store.session("ses_old").unwrap();
    // Version 4: no effort and no worktree for sessions from before.
    assert_eq!(old.effort, None);
    assert!(!old.worktree);
    // Version 7: sessions from before read the project's configuration, as they did.
    assert!(!old.bare);
    assert_eq!(old.title, "project-dir");
    // Titles from before generated titles are kept as the user's.
    assert_eq!(old.title_source, TitleSource::User);
    assert_eq!(old.emoji, None);
    assert_eq!(old.project_root, None);
    assert_eq!(old.branch, None);
    assert_eq!(old.color, 3);

    // New sessions in the upgraded file default to a placeholder.
    let fresh = new_session(&store, "New session");
    assert_eq!(
        store.session(&fresh.id).unwrap().title_source,
        TitleSource::Placeholder
    );
    let after = store
        .update_session(
            "ses_old",
            SessionPatch {
                title: Some("Generated".into()),
                automatic: true,
                ..SessionPatch::default()
            },
        )
        .unwrap();
    assert_eq!(after.title, "project-dir");
}

#[test]
fn stores_effort_and_worktree_sessions() {
    let store = SqliteStore::open_in_memory().unwrap();
    let id = d1v_core::new_id("ses");
    let created = store
        .create_session(NewSession {
            id: Some(id.clone()),
            title: "Isolated".into(),
            cwd: "/data/worktrees/x".into(),
            project_root: Some("/work/repo".into()),
            branch: Some("d1v/isolated".into()),
            model: "m".into(),
            effort: Some(Effort::Medium),
            worktree: true,
            worktree_base: Some("abc123".into()),
            ..NewSession::default()
        })
        .unwrap();
    assert_eq!(created.id, id);
    assert_eq!(created.effort, Some(Effort::Medium));
    assert!(created.worktree);
    assert_eq!(store.session(&id).unwrap(), created);
    assert_eq!(store.worktree_base(&id).unwrap().as_deref(), Some("abc123"));

    let high = store
        .update_session(
            &id,
            SessionPatch {
                effort: Some(Some(Effort::High)),
                ..SessionPatch::default()
            },
        )
        .unwrap();
    assert_eq!(high.effort, Some(Effort::High));
    let cleared = store
        .update_session(
            &id,
            SessionPatch {
                effort: Some(None),
                ..SessionPatch::default()
            },
        )
        .unwrap();
    assert_eq!(cleared.effort, None);
    assert!(cleared.worktree);

    let plain = new_session(&store, "plain");
    assert!(!plain.worktree);
    assert_eq!(plain.effort, None);
    assert_eq!(store.worktree_base(&plain.id).unwrap(), None);
    assert!(store.worktree_base("ses_missing").is_err());
}

#[test]
fn inbox_extras_round_trip_and_old_rows_still_read() {
    use d1v_proto::{Attachment, AttachmentKind, Mention};
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    std::fs::create_dir_all(&paths.root).unwrap();
    {
        // A version-4 database with a queued message.
        let conn = raw_connection(&paths);
        for migration in &MIGRATIONS[..4] {
            conn.execute_batch(migration).unwrap();
        }
        conn.execute_batch(
            "PRAGMA user_version = 4;
             INSERT INTO sessions(id, title, cwd, state, preset, engine, model, color,
                 last_seq, created_at, updated_at)
             VALUES ('ses_old', 't', '/p', 'idle', 'ask', 'native', 'm', 0, 0, 5, 6);
             INSERT INTO inbox(id, session_id, source, text, delivery, created_at)
             VALUES ('inb_old', 'ses_old', '{\"kind\":\"user\"}', 'old', 'queue', 7);",
        )
        .unwrap();
    }
    let store = SqliteStore::open(&paths).unwrap();
    let old = store.session("ses_old").unwrap();
    assert_eq!(old.forked_from, None);
    assert_eq!(old.side_of, None);
    assert_eq!(old.seeded_through, None);
    let extras = MessageExtras {
        target: None,
        attachments: vec![Attachment {
            path: "/h/attachments/ses_old/ab.png".into(),
            name: "shot.png".into(),
            mime: Some("image/png".into()),
            kind: AttachmentKind::Image,
            size: Some(12),
        }],
        mentions: vec![Mention::File {
            path: "src/a.rs".into(),
            resolved_path: Some("/p/src/a.rs".into()),
            exists: Some(true),
        }],
    };
    let new = store
        .push_inbox_with(
            "ses_old",
            MessageSource::User,
            "",
            Delivery::Queue,
            extras.clone(),
        )
        .unwrap();
    let taken = store.take_inbox("ses_old", false).unwrap();
    assert_eq!(taken.len(), 2);
    assert_eq!(taken[0].text, "old");
    assert!(taken[0].attachments.is_empty() && taken[0].mentions.is_empty());
    assert_eq!(taken[1], new);
    assert_eq!(taken[1].attachments, extras.attachments);
    assert_eq!(taken[1].mentions, extras.mentions);
}

#[test]
fn composer_session_links_and_batched_events() {
    let store = SqliteStore::open_in_memory().unwrap();
    let source = new_session(&store, "source");
    let fork = store
        .create_session(NewSession {
            title: "fork".into(),
            cwd: "/tmp/project".into(),
            model: "m".into(),
            forked_from: Some(source.id.clone()),
            side_of: Some(source.id.clone()),
            report_to: Some(source.id.clone()),
            seeded_through: Some(3),
            ..NewSession::default()
        })
        .unwrap();
    let read = store.session(&fork.id).unwrap();
    assert_eq!(read, fork);
    assert_eq!(read.forked_from.as_deref(), Some(source.id.as_str()));
    assert_eq!(read.side_of.as_deref(), Some(source.id.as_str()));
    assert_eq!(read.report_to.as_deref(), Some(source.id.as_str()));
    assert_eq!(read.seeded_through, Some(3));

    let sub = vec!["main".to_string(), "explore#1".to_string()];
    let events = store
        .append_event_batch(
            &fork.id,
            vec![
                (
                    main_path(),
                    EventBody::Error {
                        message: "a".into(),
                    },
                ),
                (
                    sub.clone(),
                    EventBody::Error {
                        message: "b".into(),
                    },
                ),
            ],
        )
        .unwrap();
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2]);
    let stored = store.events(&fork.id, 0, 0).unwrap();
    assert_eq!(stored, events);
    assert_eq!(stored[1].agent_path, sub);
    assert_eq!(store.session(&fork.id).unwrap().last_seq, 2);
}

#[test]
fn import_records_are_kept_per_source_and_replaced_by_the_next_import() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&Paths::new(dir.path())).unwrap();
    let record = ImportRecord {
        source: "claude_code".into(),
        source_id: "abc".into(),
        session_id: "ses_1".into(),
        cursor: 10,
        source_mtime: 20,
        imported_at: 30,
    };
    store.save_import(&record).unwrap();
    store
        .save_import(&ImportRecord {
            source: "codex".into(),
            ..record.clone()
        })
        .unwrap();
    let later = ImportRecord {
        cursor: 11,
        source_mtime: 21,
        ..record.clone()
    };
    store.save_import(&later).unwrap();
    assert_eq!(store.imports("claude_code").unwrap(), vec![later]);
    assert_eq!(store.imports("codex").unwrap().len(), 1);
    assert!(store.imports("other").unwrap().is_empty());
}

#[test]
fn queued_model_changes_split_turns() {
    let store = SqliteStore::open_in_memory().unwrap();
    let s = new_session(&store, "routes");
    let a = store
        .push_inbox(&s.id, MessageSource::User, "a", Delivery::Queue)
        .unwrap();
    store
        .update_session(
            &s.id,
            SessionPatch {
                provider: Some(Some("agent:claude".into())),
                model: Some("opus".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let b = store
        .push_inbox(&s.id, MessageSource::User, "b", Delivery::Steer)
        .unwrap();
    assert!(
        store
            .take_steer_for(&s.id, a.route.as_ref().unwrap())
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.take_inbox(&s.id, false).unwrap(), vec![a]);
    assert_eq!(store.take_inbox(&s.id, false).unwrap(), vec![b]);
}

#[test]
fn stale_client_does_not_send_to_another_provider() {
    let store = SqliteStore::open_in_memory().unwrap();
    let s = new_session(&store, "stale");
    let result = store.push_inbox_with(
        &s.id,
        MessageSource::User,
        "private",
        Delivery::Queue,
        MessageExtras {
            target: Some(d1v_proto::DefaultModel {
                provider: Some("agent:claude".into()),
                model: "sonnet".into(),
            }),
            ..Default::default()
        },
    );
    assert!(matches!(result, Err(CoreError::Conflict(_))));
    assert!(store.pending_inbox(&s.id).unwrap().is_empty());
}
