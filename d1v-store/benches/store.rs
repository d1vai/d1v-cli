//! Store benchmarks. Run with
//! `cargo bench -p d1v-store --bench store -- --warm-up-time 1 --measurement-time 3`.
//!
//! Criterion measures the single-operation benches. The mixed read/write workload is
//! measured by hand first (reader latency percentiles do not fit Criterion's model) and
//! printed as plain text. Set `D1V_BENCH_UPGRADE_DB=<path to d1vd.sqlite>` to also time
//! one open (with migrations) of a copy of an existing database.

use std::hint::black_box;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use criterion::{BenchmarkId, Criterion, Throughput};
use d1v_core::{
    EventLog, NewSession, Paths, SessionStore, TaskFilter, TaskRecord, TaskStore, now_ms,
};
use d1v_proto::{
    Engine, EventBody, Lifetime, Origin, PermissionPreset, TaskInfo, TaskKind, TaskState,
    ToolStatus, Wake,
};
use d1v_store::SqliteStore;

const BIG_EVENTS: u64 = 50_000;
const TASK_ROWS: usize = 2_000;
const TASK_SESSIONS: usize = 20;
const PAGE: u32 = 500;

fn main_path() -> Vec<String> {
    vec!["main".to_string()]
}

/// About 1 KiB of tool output, like a short `ls -la` listing.
fn output_1k() -> String {
    let mut out = String::with_capacity(1100);
    let mut i = 0;
    while out.len() < 1000 {
        out.push_str(&format!(
            "-rw-r--r--  1 user  staff  {:>6} Dec 11 10:{:02} file_{i:03}.rs\n",
            1000 + i * 37,
            i % 60
        ));
        i += 1;
    }
    out
}

fn result_body(output: &str, i: u64) -> EventBody {
    EventBody::ToolResult {
        turn_id: format!("turn_{}", i / 20),
        call_id: format!("call_{i}"),
        status: ToolStatus::Ok,
        output: output.to_string(),
        detail: None,
    }
}

fn new_session(store: &SqliteStore, title: &str) -> String {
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
        .id
}

fn task_record(id: &str, session: &str, state: TaskState) -> TaskRecord {
    let now = now_ms();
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
            command: Some("npm run dev".into()),
            cwd: Some("/tmp/project".into()),
            state,
            exit_code: None,
            pid: Some(4242),
            ports: vec![3000],
            cpu: 1.5,
            rss: 1 << 20,
            wake: Wake::Session {
                session_id: session.into(),
            },
            lifetime: Lifetime::Session,
            created_at: now,
            started_at: Some(now),
            ended_at: state.is_terminal().then_some(now),
        },
        pgid: Some(4242),
        start_token: Some("token".into()),
        output_path: Some("/tmp/out.log".into()),
        env: vec![("PORT".into(), "3000".into())],
    }
}

/// A database with one 50k-event session and 2,000 tasks over 20 sessions.
struct Fixture {
    _dir: tempfile::TempDir,
    paths: Paths,
    big: String,
    task_sessions: Vec<String>,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    let started = Instant::now();
    let (big, task_sessions) = {
        let store = SqliteStore::open(&paths).unwrap();
        let big = new_session(&store, "big");
        let output = output_1k();
        for i in 0..BIG_EVENTS {
            store
                .append_event(&big, &main_path(), result_body(&output, i))
                .unwrap();
        }
        let sessions: Vec<String> = (0..TASK_SESSIONS)
            .map(|i| new_session(&store, &format!("tasks {i}")))
            .collect();
        for i in 0..TASK_ROWS {
            // One in four tasks still running.
            let state = if i % 4 == 0 {
                TaskState::Running
            } else {
                TaskState::Succeeded
            };
            let session = &sessions[i % TASK_SESSIONS];
            store
                .put_task(&task_record(&format!("task_{i:05}"), session, state))
                .unwrap();
        }
        (big, sessions)
    };
    println!(
        "fixture: {BIG_EVENTS} events + {TASK_ROWS} tasks built in {:.2?}",
        started.elapsed()
    );
    Fixture {
        _dir: dir,
        paths,
        big,
        task_sessions,
    }
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    if sorted.is_empty() {
        return Duration::ZERO;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx]
}

fn report(name: &str, mut samples: Vec<Duration>, wall: Duration) {
    samples.sort_unstable();
    println!(
        "mixed/{name:<14} n={:>7}  ops/s={:>9.0}  p50={:>10.2?}  p99={:>10.2?}  max={:>10.2?}",
        samples.len(),
        samples.len() as f64 / wall.as_secs_f64(),
        percentile(&samples, 0.50),
        percentile(&samples, 0.99),
        samples.last().copied().unwrap_or_default(),
    );
}

/// Pages per second with `n` readers and no writer: how far reads scale on this machine.
fn read_scaling(fx: &Fixture) {
    const RUN: Duration = Duration::from_millis(1500);
    let store = Arc::new(SqliteStore::open(&fx.paths).unwrap());
    for n in [1, 2, 4, 8] {
        let stop = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let handles: Vec<_> = (0..n)
            .map(|r| {
                let (store, stop, big) = (store.clone(), stop.clone(), fx.big.clone());
                thread::spawn(move || {
                    let mut pages = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        let after = (pages * 7919 + r * 104_729) % (BIG_EVENTS - PAGE as u64);
                        black_box(store.events(&big, after, PAGE).unwrap());
                        pages += 1;
                    }
                    pages
                })
            })
            .collect();
        thread::sleep(RUN);
        stop.store(true, Ordering::Relaxed);
        let pages: u64 = handles.into_iter().map(|h| h.join().unwrap()).sum();
        println!(
            "read_scaling/{n}_readers  pages/s={:>7.0}",
            pages as f64 / started.elapsed().as_secs_f64()
        );
    }
}

/// One writer appending continuously while 8 readers page events and list tasks.
fn mixed(fx: &Fixture) {
    const READERS: usize = 8;
    const RUN: Duration = Duration::from_secs(3);
    let store = Arc::new(SqliteStore::open(&fx.paths).unwrap());
    let write_session = new_session(&store, "writer");
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let started = Instant::now();

    let writer = {
        let (store, stop, written) = (store.clone(), stop.clone(), written.clone());
        thread::spawn(move || {
            let output = output_1k();
            let mut latencies = Vec::new();
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let t = Instant::now();
                store
                    .append_event(&write_session, &main_path(), result_body(&output, i))
                    .unwrap();
                latencies.push(t.elapsed());
                i += 1;
            }
            written.store(i, Ordering::Relaxed);
            latencies
        })
    };
    let readers: Vec<_> = (0..READERS)
        .map(|r| {
            let (store, stop) = (store.clone(), stop.clone());
            let big = fx.big.clone();
            let session = fx.task_sessions[r % fx.task_sessions.len()].clone();
            thread::spawn(move || {
                let mut rng = 0x9e37_79b9_7f4a_7c15_u64 ^ r as u64;
                let filter = TaskFilter {
                    session_id: Some(session),
                    ..TaskFilter::default()
                };
                let (mut pages, mut lists) = (Vec::new(), Vec::new());
                while !stop.load(Ordering::Relaxed) {
                    rng = rng
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    let after = (rng >> 33) % (BIG_EVENTS - PAGE as u64);
                    let t = Instant::now();
                    black_box(store.events(&big, after, PAGE).unwrap());
                    pages.push(t.elapsed());
                    let t = Instant::now();
                    black_box(store.tasks(&filter).unwrap());
                    lists.push(t.elapsed());
                }
                (pages, lists)
            })
        })
        .collect();
    thread::sleep(RUN);
    stop.store(true, Ordering::Relaxed);
    let write_lat = writer.join().unwrap();
    let (mut pages, mut lists) = (Vec::new(), Vec::new());
    for reader in readers {
        let (p, l) = reader.join().unwrap();
        pages.extend(p);
        lists.extend(l);
    }
    let wall = started.elapsed();
    println!(
        "mixed: 1 writer + {READERS} readers for {:.1?}, writer appended {} events",
        wall,
        written.load(Ordering::Relaxed)
    );
    report("append_event", write_lat, wall);
    report("events_page", pages, wall);
    report("tasks_filter", lists, wall);
}

/// Times one open of a copy of an existing database (migrations included).
fn upgrade_open(source: &Path) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths::new(dir.path());
    std::fs::copy(source, paths.database()).unwrap();
    let t = Instant::now();
    let store = SqliteStore::open(&paths).unwrap();
    let elapsed = t.elapsed();
    println!(
        "upgrade_open: {} -> schema {} in {elapsed:.2?}",
        source.display(),
        store.schema_version().unwrap()
    );
}

fn bench_append(c: &mut Criterion) {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&Paths::new(dir.path())).unwrap();
    let output = output_1k();
    let mut group = c.benchmark_group("append_event");
    group.throughput(Throughput::Elements(1));
    let session = new_session(&store, "single");
    let mut i = 0;
    group.bench_function("single_thread_1KiB", |b| {
        b.iter(|| {
            i += 1;
            store
                .append_event(&session, &main_path(), result_body(&output, i))
                .unwrap()
        })
    });

    // Ten events per call, one transaction (`SqliteStore::append_events`).
    group.throughput(Throughput::Elements(10));
    let batch_session = new_session(&store, "batch");
    group.bench_function("append_events_batch10_1KiB", |b| {
        b.iter(|| {
            i += 10;
            let bodies = (0..10).map(|k| result_body(&output, i + k)).collect();
            store
                .append_events(&batch_session, &main_path(), bodies)
                .unwrap()
        })
    });

    const THREADS: usize = 8;
    let sessions: Vec<String> = (0..THREADS)
        .map(|t| new_session(&store, &format!("thread {t}")))
        .collect();
    group.throughput(Throughput::Elements(THREADS as u64));
    group.bench_function("8_threads_8_sessions_1KiB", |b| {
        b.iter_custom(|iters| {
            let t = Instant::now();
            thread::scope(|scope| {
                for session in &sessions {
                    let (store, output) = (&store, &output);
                    scope.spawn(move || {
                        for i in 0..iters {
                            store
                                .append_event(session, &main_path(), result_body(output, i))
                                .unwrap();
                        }
                    });
                }
            });
            t.elapsed()
        })
    });
    group.finish();
}

fn bench_reads(c: &mut Criterion, fx: &Fixture) {
    let store = SqliteStore::open(&fx.paths).unwrap();
    let mut group = c.benchmark_group("events_page_500_of_50k");
    group.throughput(Throughput::Elements(PAGE as u64));
    for (name, after) in [
        ("start", 0),
        ("middle", BIG_EVENTS / 2),
        ("end", BIG_EVENTS - PAGE as u64),
    ] {
        group.bench_with_input(BenchmarkId::from_parameter(name), &after, |b, &after| {
            b.iter(|| {
                let page = store.events(&fx.big, after, PAGE).unwrap();
                assert_eq!(page.len(), PAGE as usize);
                page
            })
        });
    }
    group.finish();

    let mut group = c.benchmark_group("tasks_2000_rows");
    let filters = [
        (
            "session_open",
            TaskFilter {
                session_id: Some(fx.task_sessions[3].clone()),
                ..TaskFilter::default()
            },
        ),
        ("all_open", TaskFilter::default()),
        (
            "all",
            TaskFilter {
                include_finished: true,
                ..TaskFilter::default()
            },
        ),
    ];
    for (name, filter) in &filters {
        group.bench_function(*name, |b| b.iter(|| store.tasks(filter).unwrap()));
    }
    let mut i = 0;
    group.bench_function("put_task_upsert", |b| {
        b.iter(|| {
            i += 1;
            let session = &fx.task_sessions[i % TASK_SESSIONS];
            store
                .put_task(&task_record(
                    &format!("task_{:05}", i % TASK_ROWS),
                    session,
                    TaskState::Running,
                ))
                .unwrap()
        })
    });
    group.finish();
    drop(store);

    let mut group = c.benchmark_group("open");
    group.bench_function("existing_50k_events", |b| {
        b.iter(|| SqliteStore::open(&fx.paths).unwrap())
    });
    group.finish();
}

fn main() {
    if let Some(path) = std::env::var_os("D1V_BENCH_UPGRADE_DB") {
        upgrade_open(Path::new(&path));
    }
    let fx = fixture();
    println!(
        "fixture file: {} bytes",
        std::fs::metadata(fx.paths.database()).unwrap().len()
    );
    if let Some(path) = std::env::var_os("D1V_BENCH_SAVE_DB") {
        std::fs::copy(fx.paths.database(), path).unwrap();
    }
    read_scaling(&fx);
    mixed(&fx);

    let mut c = Criterion::default().configure_from_args();
    bench_append(&mut c);
    bench_reads(&mut c, &fx);
    c.final_summary();
}
