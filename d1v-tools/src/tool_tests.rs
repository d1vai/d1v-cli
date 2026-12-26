//! End-to-end tests of the tools against the fakes in `testkit`.

use std::time::Duration;

use d1v_proto::{
    Decision, EventBody, Lifetime, PermissionPreset, TaskKind, TodoStatus, ToolStatus, Wake,
};
use serde_json::json;

use crate::{fsx, testkit::Harness};

use PermissionPreset::{AcceptEdits, Ask, FullAccess, ReadOnly};

fn shown(path: &std::path::Path) -> String {
    fsx::display(path)
}

// ---------------------------------------------------------------- read

#[tokio::test]
async fn read_numbers_lines_and_pages() {
    let h = Harness::new(Ask);
    let text: String = (1..=10).map(|n| format!("line {n}\n")).collect();
    let path = h.write("a.txt", &text);
    let out = h
        .call("read", json!({"path": "a.txt", "offset": 3, "limit": 2}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(
        out.output,
        format!(
            "Read file {}, lines 3-4\n3: line 3\n4: line 4\n\n[Output truncated. Continue reading with offset: 5]",
            shown(&path)
        )
    );
    let all = h.call("read", json!({"path": "a.txt"})).await;
    assert!(all.output.starts_with(&format!(
        "Read file {}, lines 1-10\n1: line 1\n",
        shown(&path)
    )));
    assert!(!all.output.contains("truncated"));
    // Reading inside the working directory never asks.
    assert!(h.approvals().is_empty());
}

#[tokio::test]
async fn read_counts_lines_it_does_not_show() {
    let h = Harness::new(Ask);
    // Lines far longer than the read buffer, and a last line with no line feed.
    let long = "y".repeat(100_000);
    let text = format!("{long}\n{long}\n{long}\nlast");
    let path = h.write("long.txt", &text);
    let out = h
        .call("read", json!({"path": "long.txt", "offset": 4, "limit": 1}))
        .await;
    assert_eq!(
        out.output,
        format!("Read file {}, lines 4-4\n4: last", shown(&path))
    );
    let past = h
        .call("read", json!({"path": "long.txt", "offset": 9, "limit": 1}))
        .await;
    assert!(
        past.output
            .contains("offset 9 is past the end; the file has 4 lines"),
        "{}",
        past.output
    );

    // A NUL byte after the page still makes the file binary.
    let tail_nul: String = (1..=3000).map(|n| format!("{n}\n")).collect::<String>() + "\0";
    let binary = h.write("tail.bin", &tail_nul);
    let out = h.call("read", json!({"path": "tail.bin"})).await;
    assert_eq!(out.status, ToolStatus::Error);
    assert_eq!(
        out.output,
        format!("Cannot read binary file: {}", shown(&binary))
    );
    let out = h
        .call("read", json!({"path": "tail.bin", "offset": 2990}))
        .await;
    assert_eq!(out.status, ToolStatus::Error);
}

#[tokio::test]
async fn read_caps_lines_bytes_and_long_lines() {
    let h = Harness::new(Ask);
    let many: String = (1..=2500).map(|n| format!("{n}\n")).collect();
    h.write("many.txt", &many);
    let out = h.call("read", json!({"path": "many.txt"})).await;
    assert!(out.output.contains("\n2000: 2000"));
    assert!(!out.output.contains("\n2001: "));
    assert!(
        out.output
            .ends_with("[Output truncated. Continue reading with offset: 2001]")
    );

    let wide: String = (0..100)
        .map(|_| format!("{}\n", "x".repeat(1000)))
        .collect();
    h.write("wide.txt", &wide);
    let out = h.call("read", json!({"path": "wide.txt"})).await;
    assert!(out.output.len() <= 52 * 1024, "{}", out.output.len());
    assert!(
        out.output
            .contains("[Output truncated. Continue reading with offset: ")
    );

    h.write("long.txt", format!("{}\n", "y".repeat(3000)));
    let out = h.call("read", json!({"path": "long.txt"})).await;
    assert!(out.output.ends_with("... (line truncated to 2000 chars)"));

    let zero = h
        .call("read", json!({"path": "long.txt", "limit": 0}))
        .await;
    assert_eq!(zero.output, "Limit must be a positive integer");
}

#[tokio::test]
async fn read_edge_cases() {
    let h = Harness::new(Ask);
    let empty = h.write("empty.txt", "");
    let out = h.call("read", json!({"path": "empty.txt"})).await;
    assert_eq!(out.output, format!("Read file {}, 0 lines", shown(&empty)));

    let small = h.write("small.txt", "a\nb\nc\n");
    let out = h
        .call("read", json!({"path": "small.txt", "offset": 10}))
        .await;
    assert_eq!(
        out.output,
        format!(
            "Read file {}, lines 1-3 (offset 10 is past the end; the file has 3 lines)\n1: a\n2: b\n3: c",
            shown(&small)
        )
    );

    let binary = h.write("blob.bin", b"abc\0def");
    let out = h.call("read", json!({"path": "blob.bin"})).await;
    assert_eq!(out.status, ToolStatus::Error);
    assert_eq!(
        out.output,
        format!("Cannot read binary file: {}", shown(&binary))
    );

    h.write("Config.toml", "x");
    let out = h.call("read", json!({"path": "config.tml"})).await;
    assert!(out.output.starts_with("File not found:"), "{}", out.output);
    assert!(
        out.output.contains("Did you mean one of these?"),
        "{}",
        out.output
    );
    assert!(out.output.contains("Config.toml"));

    let out = h.call("read", json!({"path": "nope/deeper/x.txt"})).await;
    assert!(out.output.contains("The folder"), "{}", out.output);

    h.write("dir/one.txt", "1");
    h.write("dir/sub/two.txt", "2");
    let out = h.call("read", json!({"path": "dir"})).await;
    assert!(
        out.output.ends_with("entries 1-2\none.txt\nsub/"),
        "{}",
        out.output
    );

    // OC: images and PDFs come back as an attachment with a short text.
    h.write("pic.png", [0x89, b'P', b'N', b'G']);
    let out = h.call("read", json!({"path": "pic.png"})).await;
    assert_eq!(out.status, ToolStatus::Ok);
    assert!(
        out.output.starts_with("Image read successfully: "),
        "{}",
        out.output
    );
    let image = out.image.expect("attached");
    assert_eq!(image.media_type, "image/png");
    assert_eq!(image.data, "iVBORw==");
    h.write("doc.pdf", "%PDF-1.4");
    let out = h.call("read", json!({"path": "doc.pdf"})).await;
    assert!(out.output.starts_with("PDF read successfully: "));
    assert_eq!(out.image.unwrap().media_type, "application/pdf");
    // Formats providers do not take are described only.
    h.write("pic.bmp", "BM");
    let out = h.call("read", json!({"path": "pic.bmp"})).await;
    assert!(out.output.starts_with("Image file"), "{}", out.output);
    assert!(out.image.is_none());

    let crlf = h.write("crlf.txt", "a\r\nb\r\n");
    let out = h.call("read", json!({"file_path": "crlf.txt"})).await;
    assert_eq!(
        out.output,
        format!("Read file {}, lines 1-2\n1: a\n2: b", shown(&crlf))
    );
}

#[tokio::test]
async fn reading_outside_cwd_asks_and_unavailable_refuses() {
    let h = Harness::new(Ask);
    let outside = h.home.join("notes.txt");
    std::fs::write(&outside, "secret-ish").unwrap();
    let out = h.call("read", json!({"path": shown(&outside)})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(
        out.output.contains("could not ask the user; not executed"),
        "{}",
        out.output
    );
    let approvals = h.approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(
        approvals[0].grant_pattern.as_deref(),
        Some(format!("{}/*", shown(&h.home)).as_str())
    );
    h.answer(&[Decision::AllowOnce], Decision::Unavailable);
    let out = h.call("read", json!({"path": "~/notes.txt"})).await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
}

// ---------------------------------------------------------------- versions

#[tokio::test]
async fn edit_requires_a_fresh_read() {
    let h = Harness::new(FullAccess);
    let path = h.write("a.rs", "fn a() {}\n");
    let args = json!({"path": "a.rs", "oldString": "a()", "newString": "b()"});

    let out = h.call("edit", args.clone()).await;
    assert_eq!(out.status, ToolStatus::Error);
    assert!(
        out.output.starts_with("FS_NOT_OBSERVED: cannot edit"),
        "{}",
        out.output
    );
    assert!(out.output.contains("read the file, then retry"));

    h.call("read", json!({"path": "a.rs"})).await;
    std::thread::sleep(Duration::from_millis(5));
    std::fs::write(&path, "fn a() { changed }\n").unwrap();
    let out = h.call("edit", args.clone()).await;
    assert!(
        out.output.starts_with("FS_STALE_VERSION: cannot edit"),
        "{}",
        out.output
    );
    assert_eq!(h.read("a.rs"), "fn a() { changed }\n");

    h.call("read", json!({"path": "a.rs"})).await;
    let out = h.call("edit", args).await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(
        out.output,
        format!("Edited {} (1 replacement)", shown(&path))
    );
    // The tool's own write refreshed the token: a second edit needs no new read.
    let out = h
        .call(
            "edit",
            json!({"path": "a.rs", "oldString": "changed", "newString": "again"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(h.read("a.rs"), "fn b() { again }\n");
}

#[tokio::test]
async fn versions_are_per_session() {
    let mut h = Harness::new(FullAccess);
    h.write("a.txt", "x\n");
    h.call("read", json!({"path": "a.txt"})).await;
    h.session = "ses_other".into();
    let out = h
        .call(
            "edit",
            json!({"path": "a.txt", "oldString": "x", "newString": "y"}),
        )
        .await;
    assert!(out.output.starts_with("FS_NOT_OBSERVED"), "{}", out.output);
}

#[tokio::test]
async fn write_creates_freely_but_overwrites_only_after_read() {
    let h = Harness::new(FullAccess);
    let out = h
        .call("write", json!({"path": "new/file.txt", "content": "hi\n"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert!(out.output.starts_with("Created file successfully: "));
    assert_eq!(h.read("new/file.txt"), "hi\n");
    // Its own write counts as observed.
    let out = h
        .call("write", json!({"path": "new/file.txt", "content": "two\n"}))
        .await;
    assert!(
        out.output.starts_with("Wrote file successfully: "),
        "{}",
        out.output
    );

    h.write("existing.txt", "old");
    let out = h
        .call("write", json!({"path": "existing.txt", "content": "new"}))
        .await;
    assert!(
        out.output.starts_with("FS_NOT_OBSERVED: cannot overwrite"),
        "{}",
        out.output
    );
    assert_eq!(h.read("existing.txt"), "old");
    h.call("read", json!({"path": "existing.txt"})).await;
    let out = h
        .call("write", json!({"path": "existing.txt", "content": "new"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok);
    assert_eq!(h.read("existing.txt"), "new");
}

#[tokio::test]
async fn write_keeps_bom() {
    let h = Harness::new(FullAccess);
    h.write("bom.txt", b"\xEF\xBB\xBFold\n");
    h.call("read", json!({"path": "bom.txt"})).await;
    h.call("write", json!({"path": "bom.txt", "content": "new\n"}))
        .await;
    assert_eq!(
        std::fs::read(h.path("bom.txt")).unwrap(),
        b"\xEF\xBB\xBFnew\n"
    );
}

// ---------------------------------------------------------------- edit

#[tokio::test]
async fn edit_preserves_crlf_and_bom_on_disk() {
    let h = Harness::new(FullAccess);
    h.write("w.txt", b"\xEF\xBB\xBFone\r\ntwo\r\n");
    h.call("read", json!({"path": "w.txt"})).await;
    let out = h
        .call(
            "edit",
            json!({"path": "w.txt", "oldString": "one\ntwo", "newString": "uno\ndos\ntres"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(
        std::fs::read(h.path("w.txt")).unwrap(),
        b"\xEF\xBB\xBFuno\r\ndos\r\ntres\r\n"
    );
}

#[tokio::test]
async fn edit_errors_follow_spec() {
    let h = Harness::new(FullAccess);
    let path = h.write("e.txt", "x\nx\n");
    h.call("read", json!({"path": "e.txt"})).await;
    let out = h
        .call(
            "edit",
            json!({"path": "e.txt", "oldString": "x", "newString": "y"}),
        )
        .await;
    assert!(
        out.output.starts_with("Found 2 matches for oldString"),
        "{}",
        out.output
    );
    let out = h
        .call(
            "edit",
            json!({"path": "e.txt", "oldString": "x", "newString": "y", "replaceAll": true}),
        )
        .await;
    assert_eq!(
        out.output,
        format!("Edited {} (2 replacements)", shown(&path))
    );
    let out = h
        .call(
            "edit",
            json!({"path": "e.txt", "oldString": "zzz", "newString": "y"}),
        )
        .await;
    assert!(
        out.output
            .starts_with(&format!("Could not find oldString in {}.", shown(&path)))
    );
    let out = h
        .call(
            "edit",
            json!({"path": "e.txt", "oldString": "y", "newString": "y"}),
        )
        .await;
    assert_eq!(
        out.output,
        "No changes to apply: oldString and newString are identical."
    );
    let out = h
        .call(
            "edit",
            json!({"path": "missing.txt", "oldString": "a", "newString": "b"}),
        )
        .await;
    assert!(out.output.starts_with("File not found:"));

    h.write("latin1.txt", b"caf\xe9\n");
    h.call("read", json!({"path": "latin1.txt"})).await;
    let out = h
        .call(
            "edit",
            json!({"path": "latin1.txt", "oldString": "caf", "newString": "tea"}),
        )
        .await;
    assert!(
        out.output.contains("file is not valid UTF-8"),
        "{}",
        out.output
    );
    assert_eq!(std::fs::read(h.path("latin1.txt")).unwrap(), b"caf\xe9\n");

    let bad = h.call("edit", json!({"path": "e.txt"})).await;
    assert!(
        bad.output
            .starts_with("Invalid arguments for tool \"edit\"")
    );
}

#[tokio::test]
async fn edit_journals_and_reports_diff() {
    let h = Harness::new(FullAccess);
    let path = h.write("j.txt", "alpha\n");
    h.call("read", json!({"path": "j.txt"})).await;
    let out = h
        .call(
            "edit",
            json!({"path": "j.txt", "oldString": "alpha", "newString": "beta"}),
        )
        .await;
    let changes = h.changes();
    assert_eq!(changes.len(), 1);
    assert_eq!(changes[0].path, shown(&path));
    assert_eq!(changes[0].session, "ses_test");
    assert_eq!(changes[0].turn, "turn_test");
    assert_eq!(changes[0].before.as_deref(), Some(&b"alpha\n"[..]));
    assert_eq!(changes[0].after.as_deref(), Some(&b"beta\n"[..]));
    let detail = out.detail.unwrap();
    assert_eq!(detail["path"], shown(&path));
    let diff = detail["diff"].as_str().unwrap();
    assert!(diff.contains("-alpha") && diff.contains("+beta"), "{diff}");
}

// ---------------------------------------------------------------- approvals

#[tokio::test]
async fn approval_flow_for_file_writes_per_preset() {
    // AcceptEdits: no question for a write inside the project.
    let h = Harness::new(AcceptEdits);
    h.call("write", json!({"path": "a.txt", "content": "x"}))
        .await;
    assert!(h.approvals().is_empty());
    assert!(h.exists("a.txt"));

    // Ask: one question carrying the diff and an exact-file grant pattern.
    let h = Harness::new(Ask);
    h.answer(&[Decision::AllowOnce], Decision::Unavailable);
    let out = h
        .call("write", json!({"path": "a.txt", "content": "hello\n"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    let approvals = h.approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].tool, "write");
    assert_eq!(approvals[0].subject, shown(&h.path("a.txt")));
    assert_eq!(
        approvals[0].grant_pattern.as_deref(),
        Some(shown(&h.path("a.txt")).as_str())
    );
    assert!(approvals[0].diff.as_deref().unwrap().contains("+hello"));
    assert!(!approvals[0].id.is_empty());

    // Reject and Unavailable: nothing written, distinct texts.
    let h = Harness::new(Ask);
    h.answer(&[Decision::Reject], Decision::Unavailable);
    let out = h
        .call("write", json!({"path": "r.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert_eq!(out.output, crate::gate::DECLINED);
    assert!(!h.exists("r.txt"));
    let out = h
        .call("write", json!({"path": "u.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(out.output.contains("could not ask the user; not executed"));
    assert!(!h.exists("u.txt"));
    assert!(h.changes().is_empty());

    // ReadOnly: refused without asking.
    let h = Harness::new(ReadOnly);
    let out = h
        .call("write", json!({"path": "a.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(out.output.starts_with("Permission denied:"));
    assert!(h.approvals().is_empty());
}

#[tokio::test]
async fn grants_settle_asks() {
    let h = Harness::new(Ask);
    let path = h.path("g.txt");
    d1v_core::GrantStore::add_grant(
        h.store.as_ref(),
        &d1v_proto::Grant {
            id: "grant_x".into(),
            session_id: None,
            cwd: shown(&h.cwd),
            tool: "edit".into(),
            pattern: shown(&path),
            created_at: 0,
        },
    )
    .unwrap();
    let out = h
        .call("write", json!({"path": "g.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert!(h.approvals().is_empty());
}

#[tokio::test]
async fn writes_outside_cwd_ask_unless_full_access_and_protected_are_denied() {
    let h = Harness::new(AcceptEdits);
    let outside = h.home.join("elsewhere.txt");
    let out = h
        .call("write", json!({"path": shown(&outside), "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    let approvals = h.approvals();
    assert_eq!(approvals.len(), 1);
    assert!(approvals[0].local_only);
    assert!(
        approvals[0]
            .summary
            .contains("outside the working directory")
    );

    // Bypass Permissions writes there without asking, but never into a protected place.
    let h = Harness::new(FullAccess);
    let out = h
        .call("write", json!({"path": shown(&outside), "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert!(h.approvals().is_empty());

    let out = h
        .call(
            "write",
            json!({"path": "~/.ssh/authorized_keys", "content": "x"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(out.output.contains("protected location"), "{}", out.output);
    assert!(h.approvals().is_empty());
}

#[tokio::test]
async fn read_only_agents_cannot_write() {
    let mut h = Harness::new(FullAccess);
    h.may_write = false;
    let out = h
        .call("write", json!({"path": "a.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(out.output.contains("read-only"));
    let out = h
        .call(
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** Add File: b\n+x\n*** End Patch"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(!h.exists("a.txt") && !h.exists("b"));
}

#[tokio::test]
async fn lease_conflict_names_the_holder() {
    let h = Harness::new(FullAccess);
    let path = h.path("shared.txt");
    d1v_core::Leases::acquire_lease(h.store.as_ref(), &shown(&path), "ses_holder").unwrap();
    let out = h
        .call("write", json!({"path": "shared.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Error);
    assert!(out.output.contains("session ses_holder"), "{}", out.output);
    assert!(!path.exists());
}

// ---------------------------------------------------------------- apply_patch

#[tokio::test]
async fn apply_patch_add_update_delete_move() {
    let h = Harness::new(FullAccess);
    h.write("src/app.py", "def greet():\n    print(\"Hi\")\n");
    h.write("obsolete.txt", "old\n");
    h.write("keep.txt", "a\nb\nc\n");
    for file in ["src/app.py", "obsolete.txt", "keep.txt"] {
        h.call("read", json!({"path": file})).await;
    }
    let patch = "*** Begin Patch
*** Add File: hello.txt
+Hello world
*** Update File: src/app.py
*** Move to: src/main.py
@@ def greet():
-    print(\"Hi\")
+    print(\"Hello, world!\")
*** Update File: keep.txt
 a
-b
+B
*** Delete File: obsolete.txt
*** End Patch";
    let out = h.call("apply_patch", json!({"input": patch})).await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(
        out.output,
        format!(
            "Success. Updated the following files:\nA {}\nM {}\nM {}\nD {}",
            shown(&h.path("hello.txt")),
            shown(&h.path("src/main.py")),
            shown(&h.path("keep.txt")),
            shown(&h.path("obsolete.txt"))
        )
    );
    assert_eq!(h.read("hello.txt"), "Hello world\n");
    assert_eq!(
        h.read("src/main.py"),
        "def greet():\n    print(\"Hello, world!\")\n"
    );
    assert!(!h.exists("src/app.py"));
    assert_eq!(h.read("keep.txt"), "a\nB\nc\n");
    assert!(!h.exists("obsolete.txt"));
    assert_eq!(
        std::fs::read_to_string(h.trash.join("obsolete.txt")).unwrap(),
        "old\n"
    );

    let changes = h.changes();
    let deleted = changes
        .iter()
        .find(|c| c.path.ends_with("obsolete.txt"))
        .unwrap();
    assert_eq!(deleted.after, None);
    assert_eq!(deleted.before.as_deref(), Some(&b"old\n"[..]));
    let moved_from = changes
        .iter()
        .find(|c| std::path::Path::new(&c.path).ends_with("src/app.py"))
        .unwrap();
    assert_eq!(moved_from.after, None);
    let added = changes
        .iter()
        .find(|c| c.path.ends_with("hello.txt"))
        .unwrap();
    assert_eq!(added.before, None);
    assert_eq!(changes.len(), 5);
    assert!(
        out.detail.unwrap()["diff"]
            .as_str()
            .unwrap()
            .contains("+Hello world")
    );
}

#[tokio::test]
async fn apply_patch_fuzzy_seek_and_crlf() {
    let h = Harness::new(FullAccess);
    h.write("f.txt", "start  \r\n  say \u{201C}hi\u{201D};\r\nend\r\n");
    h.call("read", json!({"path": "f.txt"})).await;
    let patch = "*** Begin Patch\n*** Update File: f.txt\n start\n-say \"hi\";\n+say \"bye\";\n*** End Patch";
    let out = h.call("apply_patch", json!({"patchText": patch})).await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    // Like Codex, the matched span (context lines included) is rewritten as the patch
    // states it; the CRLF endings of the file are kept.
    assert_eq!(h.read("f.txt"), "start\r\nsay \"bye\";\r\nend\r\n");
}

#[tokio::test]
async fn invalid_patch_changes_nothing() {
    let h = Harness::new(FullAccess);
    h.write("one.txt", "1\n");
    h.write("two.txt", "2\n");
    h.call("read", json!({"path": "one.txt"})).await;
    h.call("read", json!({"path": "two.txt"})).await;
    let patch = "*** Begin Patch
*** Add File: three.txt
+3
*** Update File: one.txt
-1
+one
*** Delete File: two.txt
*** Update File: two.txt
-nothing like this
+x
*** End Patch";
    let out = h.call("apply_patch", json!({"input": patch})).await;
    assert_eq!(out.status, ToolStatus::Error);
    assert!(
        out.output.starts_with("patch verification failed:"),
        "{}",
        out.output
    );
    assert!(out.output.contains("No files were changed."));
    assert_eq!(h.read("one.txt"), "1\n");
    assert_eq!(h.read("two.txt"), "2\n");
    assert!(!h.exists("three.txt"));
    assert!(h.changes().is_empty());

    let missing_hunk = "*** Begin Patch\n*** Update File: one.txt\n-nope\n+x\n*** End Patch";
    let out = h.call("apply_patch", json!({"input": missing_hunk})).await;
    assert!(
        out.output.contains("Failed to find expected lines in"),
        "{}",
        out.output
    );

    let unread = h.write("unread.txt", "u\n");
    let _ = unread;
    let out = h
        .call(
            "apply_patch",
            json!({"input": "*** Begin Patch\n*** Delete File: unread.txt\n*** End Patch"}),
        )
        .await;
    assert!(out.output.contains("FS_NOT_OBSERVED"), "{}", out.output);
    assert!(h.exists("unread.txt"));

    let out = h
        .call("apply_patch", json!({"input": "no patch here"}))
        .await;
    assert_eq!(
        out.output,
        "The first line of the patch must be '*** Begin Patch'"
    );
}

#[tokio::test]
async fn apply_patch_asks_once_for_all_files() {
    let h = Harness::new(Ask);
    h.answer(&[Decision::Reject], Decision::Unavailable);
    let patch = "*** Begin Patch\n*** Add File: a.txt\n+a\n*** Add File: b.txt\n+b\n*** End Patch";
    let out = h.call("apply_patch", json!({"input": patch})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    let approvals = h.approvals();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].grant_pattern, None);
    let diff = approvals[0].diff.as_deref().unwrap();
    assert!(diff.contains("+a") && diff.contains("+b"));
    assert!(!h.exists("a.txt") && !h.exists("b.txt"));
}

// ---------------------------------------------------------------- glob / grep

#[tokio::test]
async fn glob_and_grep_respect_gitignore() {
    let h = Harness::new(Ask);
    h.write(".gitignore", "ignored/\n*.log\n");
    h.write("src/main.rs", "fn main() { needle(); }\n");
    h.write("src/lib.rs", "pub fn Needle() {}\n");
    h.write("ignored/x.rs", "needle\n");
    h.write("debug.log", "needle\n");
    h.write(".hidden/h.rs", "needle\n");

    let out = h.call("glob", json!({"pattern": "*.rs"})).await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    let mut lines: Vec<&str> = out.output.lines().collect();
    lines.sort();
    assert_eq!(
        lines,
        vec![shown(&h.path("src/lib.rs")), shown(&h.path("src/main.rs"))]
    );

    let out = h
        .call("glob", json!({"pattern": "**/*.rs", "hidden": true}))
        .await;
    let sep = std::path::MAIN_SEPARATOR;
    assert!(out.output.contains(&format!(".hidden{sep}h.rs")));
    assert!(!out.output.contains(&format!("ignored{sep}")));

    let out = h
        .call("glob", json!({"pattern": "*.nothing", "path": "undefined"}))
        .await;
    assert_eq!(out.output, "No files found");

    let out = h.call("grep", json!({"pattern": "needle"})).await;
    assert_eq!(
        out.output,
        format!(
            "Found 1 matches\n{}:\n  Line 1: fn main() {{ needle(); }}",
            shown(&h.path("src/main.rs"))
        )
    );
    let out = h
        .call("grep", json!({"pattern": "needle", "caseSensitive": false}))
        .await;
    assert!(out.output.starts_with("Found 2 matches"), "{}", out.output);
    let out = h
        .call("grep", json!({"pattern": "needle(", "literal": true}))
        .await;
    assert!(out.output.starts_with("Found 1 matches"), "{}", out.output);
    let out = h
        .call("grep", json!({"pattern": "needle(", "literal": false}))
        .await;
    assert!(
        out.output.starts_with("Invalid regex pattern"),
        "{}",
        out.output
    );
    let out = h
        .call("grep", json!({"pattern": "fn", "include": "lib.rs"}))
        .await;
    assert!(out.output.starts_with("Found 1 matches"), "{}", out.output);
    let out = h.call("grep", json!({"pattern": "zzz_absent"})).await;
    assert_eq!(out.output, "No matches found");
    let out = h
        .call("grep", json!({"pattern": "needle", "path": "src/main.rs"}))
        .await;
    assert!(out.output.starts_with("Found 1 matches"), "{}", out.output);
}

#[tokio::test]
async fn grep_limit_truncates() {
    let h = Harness::new(Ask);
    let text: String = (0..20).map(|n| format!("hit {n}\n")).collect();
    h.write("a.txt", &text);
    let out = h.call("grep", json!({"pattern": "hit", "limit": 5})).await;
    assert!(out.output.starts_with("Found 20 matches"));
    assert!(out.output.contains("Line 5: hit 4"));
    assert!(!out.output.contains("Line 6:"));
    assert!(out.output.ends_with("(Results are truncated: showing first 5 results. Consider using a more specific path or pattern.)"));
}

// ---------------------------------------------------------------- shell

#[tokio::test]
async fn shell_foreground_runs_through_the_supervisor() {
    let h = Harness::new(FullAccess);
    let out = h
        .call(
            "shell",
            json!({"command": "echo out; echo err 1>&2", "description": "Print two lines"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    // DSH rendering: stdout, then a `[stderr]` section.
    assert_eq!(out.output, "out\n[stderr]\nerr\n");
    let specs = h.specs();
    assert_eq!(specs.len(), 1);
    assert!(specs[0].split_stderr);
    assert_eq!(specs[0].kind, TaskKind::Shell);
    assert_eq!(specs[0].lifetime, Lifetime::Turn);
    assert_eq!(specs[0].wake, Wake::None);
    assert_eq!(specs[0].title, "Print two lines");
    assert_eq!(specs[0].origin.session_id, "ses_test");
    assert_eq!(specs[0].origin.turn_id.as_deref(), Some("turn_test"));
    assert_eq!(specs[0].origin.agent_path, vec!["main".to_string()]);
    assert_eq!(specs[0].cwd, shown(&h.cwd));

    let out = h
        .call("shell", json!({"command": "echo failing; exit 3"}))
        .await;
    assert_eq!(out.status, ToolStatus::Error);
    assert_eq!(out.output, "failing\n[exit code: 3]");
    let out = h.call("shell", json!({"command": "true"})).await;
    assert_eq!(out.output, "(no output)");
}

#[tokio::test]
async fn shell_timeout_leaves_the_task_running() {
    let h = Harness::new(FullAccess);
    let out = h
        .call(
            "shell",
            json!({"command": "echo started; sleep 5", "timeout": 300}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert!(
        out.output
            .starts_with("started\n[still running after 300ms; moved to background task task_"),
        "{}",
        out.output
    );
    assert!(out.output.contains("task_output"));
    assert!(
        out.output.contains("keeps running after this turn ends"),
        "{}",
        out.output
    );
    assert!(out.output.contains("You will be notified automatically"));
    let detail = out.detail.unwrap();
    assert_eq!(detail["moved_to_background"], json!(true));
    let task_id = detail["task_id"].as_str().unwrap().to_string();
    let info = d1v_core::TaskSupervisor::get(h.tasks.as_ref(), &task_id).unwrap();
    assert_eq!(info.state, d1v_proto::TaskState::Running);
    // It now outlives the turn and wakes the session when it ends.
    assert_eq!(info.lifetime, Lifetime::Session);
    assert_eq!(info.wake, Wake::Origin);

    let read = h.call("task_output", json!({"task_id": task_id})).await;
    assert!(
        read.output
            .starts_with(&format!("Task {task_id} (shell): running")),
        "{}",
        read.output
    );
    assert!(read.output.contains("started"));
    let stop = h.call("task_stop", json!({"task_id": task_id})).await;
    assert!(stop.output.starts_with("Stopped."), "{}", stop.output);
}

#[tokio::test]
async fn task_tools_are_limited_to_the_callers_session() {
    let mut h = Harness::new(FullAccess);
    let out = h
        .call(
            "shell",
            json!({"command": "sleep 5", "run_in_background": true}),
        )
        .await;
    let task_id = out.detail.unwrap()["task_id"].as_str().unwrap().to_string();
    h.session = "ses_intruder".into();
    let read = h.call("task_output", json!({"task_id": task_id})).await;
    assert!(read.output.starts_with("Task not found"), "{}", read.output);
    let stop = h.call("task_stop", json!({"task_id": task_id})).await;
    assert!(stop.output.starts_with("Task not found"));
    h.session = "ses_test".into();
    let stop = h.call("task_stop", json!({"task_id": task_id})).await;
    assert!(stop.output.starts_with("Stopped."), "{}", stop.output);
}

#[tokio::test]
async fn shell_background_returns_at_once() {
    let h = Harness::new(FullAccess);
    let out = h
        .call(
            "shell",
            json!({"command": "npm run dev", "run_in_background": true}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert!(
        out.output.starts_with("Started background task task_"),
        "{}",
        out.output
    );
    let specs = h.specs();
    assert_eq!(specs[0].kind, TaskKind::DevServer);
    assert_eq!(specs[0].lifetime, Lifetime::Session);
    assert_eq!(specs[0].wake, Wake::Origin);
    let out = h
        .call("shell", json!({"command": "sleep 1", "background": "true"}))
        .await;
    assert_eq!(out.status, ToolStatus::Ok);
    assert_eq!(h.specs()[1].kind, TaskKind::Shell);
}

#[tokio::test]
async fn shell_approvals_per_preset() {
    // Ask with nobody to answer: not executed.
    let h = Harness::new(Ask);
    let out = h.call("shell", json!({"command": "npm test"})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert_eq!(
        out.output,
        "Error: tool \"shell\" requires approval, but no approval channel is available: could not ask the user; not executed"
    );
    assert!(h.specs().is_empty());
    let approvals = h.approvals();
    assert_eq!(approvals[0].subject, "npm test");
    #[cfg(not(windows))]
    {
        assert_eq!(approvals[0].grant_pattern.as_deref(), Some("npm test *"));
        assert!(!approvals[0].unsandboxed);
    }
    // Windows has no sandbox: no "always allow", and the approval says why
    // (`permissions::shell_grants_disabled`).
    #[cfg(windows)]
    {
        assert_eq!(approvals[0].grant_pattern, None);
        assert!(approvals[0].unsandboxed);
    }

    // Allowed once: runs.
    h.answer(&[Decision::AllowOnce], Decision::Unavailable);
    let out = h.call("shell", json!({"command": "echo ok"})).await;
    assert_eq!(out.output, "ok\n");

    // Rejected with feedback: refused with the user's words.
    h.answer(&[Decision::Reject], Decision::Unavailable);
    *h.approver.feedback.lock().unwrap() = Some("use make test instead".into());
    let out = h.call("shell", json!({"command": "npm test"})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert_eq!(
        out.output,
        "The user declined this action (tool \"shell\") and said what to do instead:\nuse make test instead"
    );
    // Rejected without feedback: the plain refusal.
    h.answer(&[Decision::Reject], Decision::Unavailable);
    let out = h.call("shell", json!({"command": "npm test"})).await;
    assert_eq!(
        out.output,
        "The user declined this action. Do not retry it or attempt it another way; stop and wait for the user."
    );

    // Read-only asks every time and offers no grant.
    let h = Harness::new(ReadOnly);
    h.answer(&[Decision::Cancelled], Decision::Unavailable);
    let out = h.call("shell", json!({"command": "ls"})).await;
    assert_eq!(
        out.output,
        "Error: approval for tool \"shell\" was cancelled"
    );
    assert_eq!(h.approvals()[0].grant_pattern, None);

    // Protected deletes never reach the approver or the supervisor.
    let h = Harness::new(FullAccess);
    let out = h.call("shell", json!({"command": "rm -rf ~"})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert!(
        out.output.starts_with("Permission denied:"),
        "{}",
        out.output
    );
    assert!(h.approvals().is_empty());
    assert!(h.specs().is_empty());

    // Unknown destructive target asks even in FullAccess.
    let out = h
        .call("shell", json!({"command": "rm -rf $SOMEWHERE"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert_eq!(h.approvals().len(), 1);
    assert!(h.approvals()[0].local_only);
    assert!(h.specs().is_empty());
}

#[tokio::test]
async fn shell_marks_a_cut_stream_at_its_end() {
    let h = Harness::new(FullAccess);
    // 70,000 bytes on stdout, more than the 64,000 kept; a short stderr.
    let out = h
        .call(
            "shell",
            json!({"command": "head -c 70000 /dev/zero | tr '\\0' 'a'; echo; echo bad >&2; exit 2"}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Error);
    let text = out.output;
    let marker = text
        .find("[output truncated; full output: ")
        .expect("marker");
    let stderr = text.find("\n[stderr]\nbad\n").expect("stderr section");
    // The marker closes the stdout section, before stderr; the exit code is last.
    assert!(marker < stderr, "{}", &text[text.len() - 200..]);
    assert!(text.starts_with("aaaa"));
    assert!(
        text.ends_with("bad\n[exit code: 2]"),
        "{}",
        &text[text.len() - 100..]
    );
    assert_eq!(out.detail.unwrap()["truncated"], json!(true));
}

#[tokio::test]
async fn shell_cancel_stops_the_task() {
    let h = Harness::new(FullAccess);
    let cancel = h.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let out = h
        .call("shell", json!({"command": "echo begun; sleep 10"}))
        .await;
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(out.status, ToolStatus::Error);
    assert!(
        out.output
            .starts_with("Command interrupted by the user (task ID: task_"),
        "{}",
        out.output
    );
    let task_id = out.detail.unwrap()["task_id"].as_str().unwrap().to_string();
    let info = d1v_core::TaskSupervisor::get(h.tasks.as_ref(), &task_id).unwrap();
    assert_eq!(info.state, d1v_proto::TaskState::Stopped);
}

#[tokio::test]
async fn shell_is_sandboxed_unless_full_access() {
    let h = Harness::with_config(AcceptEdits, |config| config.sandbox = true);
    h.answer(&[], Decision::AllowOnce);
    let out = h
        .call("shell", json!({"command": "echo inside > made.txt"}))
        .await;
    let spec = &h.specs()[0];
    if cfg!(target_os = "macos") {
        assert!(
            spec.command.starts_with("exec /usr/bin/sandbox-exec -p "),
            "{}",
            spec.command
        );
        assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
        assert!(h.exists("made.txt"));
    } else {
        assert_eq!(spec.command, "echo inside > made.txt");
    }
    let h = Harness::with_config(FullAccess, |config| config.sandbox = true);
    h.call("shell", json!({"command": "true"})).await;
    assert_eq!(h.specs()[0].command, "true");
}

// ---------------------------------------------------------------- todo / question

#[tokio::test]
async fn todo_replaces_the_list() {
    let h = Harness::new(Ask);
    let out = h
        .call(
            "todo",
            json!({"todos": [
                {"content": "Read code", "status": "completed"},
                {"content": "Write fix", "status": "in_progress"},
                {"content": "Test", "status": "pending"}
            ]}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok, "{}", out.output);
    assert_eq!(
        out.output,
        "Todos updated: 1/3 completed, 1 in progress, 1 pending. In progress: \"Write fix\""
    );
    let events = h.sink.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    let EventBody::Todo { turn_id, items } = &events[0].body else {
        panic!("{:?}", events[0]);
    };
    assert_eq!(turn_id, "turn_test");
    assert_eq!(items[1].status, TodoStatus::InProgress);
    assert_eq!(h.store.events.lock().unwrap().len(), 1);

    let out = h
        .call(
            "todo",
            json!({"todos": [
                {"content": "a", "status": "in_progress"},
                {"content": "b", "status": "in_progress"}
            ]}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Error);
    assert!(out.output.contains("at most one may be in_progress"));
    let out = h
        .call(
            "todo",
            json!({"todos": [{"content": "a", "status": "later"}]}),
        )
        .await;
    assert!(out.output.contains("must be one of"));
    let out = h
        .call(
            "todo",
            json!({"todos": [{"content": "  ", "status": "pending"}]}),
        )
        .await;
    assert!(out.output.contains("non-empty"));
    let out = h.call("todo", json!({"todos": []})).await;
    assert_eq!(out.output, "Todos cleared");
    assert_eq!(h.sink.events.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn question_ends_the_turn_with_detail() {
    let h = Harness::new(Ask);
    let out = h
        .call(
            "question",
            json!({"question": "Which database?", "options": [{"label": "SQLite (Recommended)"}, "Postgres"]}),
        )
        .await;
    assert_eq!(out.status, ToolStatus::Ok);
    assert!(out.output.contains("End your turn"));
    let detail = out.detail.unwrap();
    assert_eq!(detail["question"], "Which database?");
    assert_eq!(detail["options"][0]["label"], "SQLite (Recommended)");
    assert_eq!(detail["options"][1]["label"], "Postgres");
    assert!(h.approvals().is_empty());
}

#[test]
fn registry_has_every_builtin_tool() {
    let tools = crate::builtin_tools(crate::ToolsConfig::default());
    let names: Vec<String> = tools.descriptors().into_iter().map(|d| d.name).collect();
    for name in [
        "read",
        "write",
        "edit",
        "apply_patch",
        "glob",
        "grep",
        "shell",
        "task_output",
        "task_stop",
        "todo",
        "question",
    ] {
        assert!(names.contains(&name.to_string()), "{name}");
    }
    assert_eq!(names.len(), 11);
    for descriptor in tools.descriptors() {
        assert_eq!(
            descriptor.parameters["type"], "object",
            "{}",
            descriptor.name
        );
    }
}

/// A session in Full Access that plans: looking runs unasked, the rest is asked or refused.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_planning_session_looks_around_and_changes_nothing() {
    let h = Harness::with_config(FullAccess, |config| config.sandbox = true);
    h.store
        .planning
        .store(true, std::sync::atomic::Ordering::Relaxed);
    h.answer(&[], Decision::Reject);
    h.call("shell", json!({"command": "ls -la | head"})).await;
    assert!(h.approvals().is_empty());
    assert!(h.specs()[0].command.contains("deny network"));

    let out = h.call("shell", json!({"command": "npm install"})).await;
    assert_eq!(out.status, ToolStatus::Denied);
    assert_eq!((h.approvals().len(), h.specs().len()), (1, 1));

    let out = h
        .call("write", json!({"filePath": "a.txt", "content": "x"}))
        .await;
    assert_eq!(out.status, ToolStatus::Denied, "{}", out.output);
    assert!(!h.cwd.join("a.txt").exists());
}
