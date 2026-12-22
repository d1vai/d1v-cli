//! Rewinding files that a whole-turn agent wrote itself: a real daemon and a fake agent.
#![cfg(unix)]

mod fake_agent;

use std::{fs, path::Path, process::Command, thread::sleep, time::Duration};

use fake_agent::World;
use serde_json::{Value, json};

fn git(work: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(work)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn put(world: &World, name: &str, text: &str) {
    let path = world.work.join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn text(world: &World, name: &str) -> Option<String> {
    fs::read_to_string(world.work.join(name)).ok()
}

/// A call as it starts, or with `status` completed as the only word on it.
fn call(id: &str, status: &str, kind: &str, input: Value, content: Value) -> String {
    let call = json!({"sessionUpdate":"tool_call","toolCallId":id,"name":kind,"title":kind,
        "kind":kind,"status":status,"rawInput":input,"content":content});
    format!("update '{call}'\n")
}

fn end(id: &str, status: &str) -> String {
    let call = json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":status});
    format!("update '{call}'\n")
}

/// Announced, done, reported. The pause stands for the time a tool takes to begin.
fn write(id: &str, name: &str, text: &str) -> String {
    let input = json!({"path":name,"content":text});
    format!(
        "{}sleep 0.3\nprintf '%s' '{text}' > {name}\n{}",
        call(id, "in_progress", "edit", input, json!([])),
        end(id, "completed"),
    )
}

/// Done before the only word on it.
fn replaced(id: &str, name: &str, old: Option<&str>, new: &str) -> String {
    let diff = json!([{"type":"diff","path":name,"oldText":old,"newText":new}]);
    format!(
        "printf '%s' '{new}' > {name}\n{}",
        call(id, "completed", "edit", json!({"path":name}), diff)
    )
}

fn pairs(world: &World, list: &Value, field: &str) -> Vec<(String, String)> {
    let mut found: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let path = Path::new(item["path"].as_str().unwrap());
            let name = path.strip_prefix(&world.work).unwrap();
            (
                name.to_str().unwrap().to_owned(),
                item[field].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

fn rewind(world: &mut World, through: u64) -> Value {
    let params = json!({"session_id":world.session,"through_seq":through,"restore":"files"});
    let result = world.client.call("sessions.rewind", params);
    result["files"].clone()
}

fn preview(world: &mut World, through: u64) -> Value {
    let params = json!({"session_id":world.session,"through_seq":through});
    let result = world.client.call("sessions.rewind_preview", params);
    result["files"].clone()
}

fn list(items: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut list: Vec<_> = items
        .iter()
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect();
    list.sort();
    list
}

/// What a turn needs before it: something to rewind to.
fn begin(world: &mut World) -> u64 {
    world.create("full_access");
    world.turn("");
    world.events().last().unwrap()["seq"].as_u64().unwrap()
}

#[test]
fn edits_without_a_question_are_taken_back_in_a_repository() {
    let mut world = World::new();
    let work = world.work.clone();
    git(&work, &["init", "-q"]);
    for (name, text) in [
        ("clean", "one\ntwo\n"),
        ("dirty", "0"),
        ("deleted.sh", "#!/bin/sh"),
        ("twice", "a"),
        ("shell", "s"),
        ("pair", "1 2"),
        ("sub/part", "x y x\n"),
        (".gitignore", "ignored\n"),
    ] {
        put(&world, name, text);
    }
    use std::os::unix::fs::PermissionsExt;
    let executable = fs::Permissions::from_mode(0o755);
    fs::set_permissions(work.join("deleted.sh"), executable).unwrap();
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "start"]);
    put(&world, "dirty", "not committed");
    put(&world, "untracked", "u");
    put(&world, "staged", "in the index");
    git(&work, &["add", "staged"]);
    put(&world, "staged", "and later");
    let point = begin(&mut world);
    let index = fs::read(work.join(".git/index")).unwrap();
    let refs = git(&work, &["for-each-ref"]);

    let part = json!({"path":"sub/part","old_string":"x","new_string":"z"});
    let script = [
        // Only reported once they are done.
        replaced("1", "clean", Some("one\ntwo\n"), "one\nTWO\n"),
        replaced("2", "dirty", Some("not committed"), "1"),
        replaced("3", "untracked", Some("u"), "v"),
        replaced("4", "staged", Some("and later"), "w"),
        replaced("5", "new", None, "n"),
        format!(
            "printf 'z y x\\n' > sub/part\n{}",
            call("6", "completed", "edit", part, json!([]))
        ),
        // Announced first.
        call(
            "7",
            "in_progress",
            "delete",
            json!({"path":"deleted.sh"}),
            json!([]),
        ),
        "sleep 0.3; rm deleted.sh\n".into(),
        end("7", "completed"),
        write("8", "twice", "b"),
        write("9", "twice", "c"),
        write("10", "made/later", "m").replace("printf", "mkdir -p made; printf"),
        write("11", "ignored", "i"),
        // Two calls announced together.
        call(
            "14",
            "in_progress",
            "edit",
            json!({"path":"pair"}),
            json!([]),
        ),
        call(
            "15",
            "in_progress",
            "edit",
            json!({"path":"pair"}),
            json!([]),
        ),
        "sleep 0.3; printf 'x 2' > pair\n".into(),
        end("14", "completed"),
        "sleep 0.3; printf 'x y' > pair\n".into(),
        end("15", "completed"),
        // Tried and failed: nothing changed.
        call(
            "12",
            "in_progress",
            "edit",
            json!({"path":".gitignore"}),
            json!([]),
        ),
        end("12", "failed"),
        call(
            "13",
            "in_progress",
            "execute",
            json!({"command":"echo t > shell"}),
            json!([]),
        ),
        "echo t > shell\n".into(),
        end("13", "completed"),
    ]
    .concat();
    world.turn(&script);

    let report = preview(&mut world, point);
    assert_eq!(report["skipped"], json!([]));
    assert_eq!(
        pairs(&world, &report["files"], "action"),
        list(&[
            ("clean", "restore"),
            ("dirty", "restore"),
            ("untracked", "restore"),
            ("staged", "restore"),
            ("new", "delete"),
            ("sub/part", "restore"),
            ("deleted.sh", "recreate"),
            ("twice", "restore"),
            ("pair", "restore"),
            ("made/later", "delete"),
            ("ignored", "delete"),
        ])
    );
    // Said, but not taken back.
    assert_eq!(report["shell_commands"], 1);
    assert_eq!(report["other_tools"], 0);
    rewind(&mut world, point);
    for (name, was) in [
        ("clean", Some("one\ntwo\n")),
        ("dirty", Some("not committed")),
        ("untracked", Some("u")),
        ("staged", Some("and later")),
        ("new", None),
        ("sub/part", Some("x y x\n")),
        ("deleted.sh", Some("#!/bin/sh")),
        ("twice", Some("a")),
        ("pair", Some("1 2")),
        ("made/later", None),
        ("ignored", None),
        ("shell", Some("t\n")),
    ] {
        assert_eq!(text(&world, name).as_deref(), was, "{name}");
    }
    let mode = fs::metadata(work.join("deleted.sh")).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o755);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), index);
    assert_eq!(git(&work, &["for-each-ref"]), refs);
    assert_eq!(git(&work, &["stash", "list"]), "");
}

#[test]
fn what_is_not_certain_is_left_alone() {
    let mut world = World::new();
    for name in ["after", "between", "unsure", "during", "unseen", "big"] {
        put(&world, name, "0");
    }
    let large = "x".repeat(2 * 1024 * 1024);
    put(&world, "big", &large);
    let point = begin(&mut world);
    sleep(Duration::from_millis(2_600));
    world.turn(&[write("1", "after", "1"), write("2", "between", "1")].concat());
    // The user, between two turns and within one.
    put(&world, "after", "mine");
    put(&world, "between", "mine");
    let script = [
        write("1", "between", "2"),
        // Somebody else had changed it since the turn began, and the only word comes late.
        "printf mine > unsure\n".into(),
        replaced("2", "unsure", Some("mine"), "2"),
        // Changed after the call was announced, as the agent's own report shows.
        call(
            "3",
            "in_progress",
            "edit",
            json!({"path":"during"}),
            json!([]),
        ),
        "sleep 0.3; printf mine > during; printf 2 > during\n".into(),
        call(
            "3",
            "completed",
            "edit",
            json!({"path":"during"}),
            json!([{"type":"diff","path":"during","oldText":"mine","newText":"2"}]),
        )
        .replace("tool_call", "tool_call_update"),
        // Nothing says what was in them.
        "printf 2 > unseen; printf 2 > big\n".into(),
        call(
            "4",
            "completed",
            "edit",
            json!({"path":"unseen"}),
            json!([]),
        ),
        call("5", "completed", "edit", json!({"path":"big"}), json!([])),
    ]
    .concat();
    world.turn(&script);
    let report = preview(&mut world, point);
    assert_eq!(report["files"], json!([]));
    assert_eq!(
        pairs(&world, &report["skipped"], "reason"),
        list(&[
            ("after", "changed_since"),
            ("between", "changed_between"),
            ("unsure", "content_missing"),
            ("during", "content_missing"),
            ("unseen", "content_missing"),
            ("big", "content_missing"),
        ])
    );
}

#[test]
fn a_folder_without_git_and_an_answered_question_work_too() {
    let mut world = World::new();
    put(&world, "a", "0");
    put(&world, "sub/b", "0");
    put(&world, "node_modules/c", "0");
    world.create("ask");
    world.turn("");
    let point = world.events().last().unwrap()["seq"].as_u64().unwrap();
    let asked = json!({"toolCallId":"1","name":"edit","kind":"edit","title":"a",
        "rawInput":{"path":"a","content":"2"}});
    world.send(
        &[
            format!("ask '{asked}'\nprintf 2 > a\n"),
            end("1", "completed"),
            replaced("2", "sub/b", Some("0"), "1"),
            replaced("3", "sub/new", None, "1"),
            // Never looked into, so nobody knows that it was not there.
            replaced("4", "node_modules/new", None, "1"),
        ]
        .concat(),
    );
    let question = world.wait("approval_requested", 1);
    // The user edits the file and then agrees.
    put(&world, "a", "1");
    fs::File::open(world.work.join("a"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(60))
        .unwrap();
    world.answer(&question[0], "allow_once");
    world.wait("turn_finished", 2);
    let report = rewind(&mut world, point);
    assert_eq!(
        pairs(&world, &report["skipped"], "reason"),
        list(&[("node_modules/new", "content_missing")])
    );
    assert_eq!(text(&world, "a").as_deref(), Some("1"));
    assert_eq!(text(&world, "sub/b").as_deref(), Some("0"));
    assert_eq!(text(&world, "sub/new"), None);
}

#[test]
fn a_call_that_was_stopped_is_not_forgotten() {
    let mut world = World::new();
    put(&world, "a", "0");
    let point = begin(&mut world);
    sleep(Duration::from_millis(2_600));
    world.send(
        &[
            call("1", "in_progress", "edit", json!({"path":"a"}), json!([])),
            "sleep 0.3; printf 1 > a; touch \"$HOME/wrote\"; sleep 20\n".into(),
        ]
        .concat(),
    );
    while !world.home.join("wrote").exists() {
        sleep(Duration::from_millis(20));
    }
    let params = json!({"session_id":world.session});
    world.client.call("sessions.interrupt", params);
    world.wait("turn_finished", 2);
    rewind(&mut world, point);
    assert_eq!(text(&world, "a").as_deref(), Some("0"));
}

/// `cargo test -p d1v-daemon --test whole_rewind -- --ignored --nocapture`
#[test]
#[ignore = "takes a while; prints how long a turn takes to start"]
fn a_big_repository_hardly_delays_a_turn() {
    let mut world = World::new();
    let work = world.work.clone();
    let measure = |world: &mut World, what: &str| {
        world.create("full_access");
        let mut times = vec![];
        for _ in 0..7 {
            let from = std::time::Instant::now();
            world.turn("");
            times.push(from.elapsed().as_millis());
        }
        times.sort();
        println!("{what}: {times:?} ms");
        times[3]
    };
    let small = measure(&mut world, "empty folder");
    for index in 0..24_000 {
        let name = format!("d{}/s{}/f{index}.txt", index % 60, index % 700);
        put(&world, &name, &format!("file {index}\n").repeat(20));
    }
    git(&work, &["init", "-q"]);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-qm", "start"]);
    for index in 0..100 {
        put(&world, &format!("new{index}"), "n");
    }
    let big = measure(&mut world, "24,000 files");
    assert!(big < small + 1_000, "{small} {big}");
}
