use std::sync::Arc;
use std::thread;

use d1v_proto::{
    Decision, Engine, Lifetime, Origin, PermissionPreset, TaskKind, ToolStatus, Usage, Wake,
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
        })
        .unwrap()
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
        },
        EventBody::TurnStarted {
            turn_id: "turn_1".into(),
        },
        tool_call("turn_1", "call_1"),
        tool_result("turn_1", "call_1"),
        EventBody::ApprovalResolved {
            approval_id: "apr_1".into(),
            decision: Decision::AllowOnce,
            by: Some(MessageSource::Session {
                session_id: "ses_x".into(),
            }),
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
    let conn = Connection::open(paths.database()).unwrap();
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
            },
            "hi",
            Delivery::Steer,
        )
        .unwrap();
    let conn = store.conn.lock();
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
