//! `glob` and `grep` benchmarks on real source trees, read-only. Run with
//! `cargo bench -p d1v-tools --bench search`.
//!
//! The trees are a large TypeScript repository (set `D1V_BENCH_TS_TREE`, default the
//! scratch clone used when this bench was written) and this workspace. A tree that does
//! not exist is skipped. Files are read through the page cache, so these are warm
//! numbers.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Duration;

use criterion::Criterion;
use d1v_tools::search_bench as search;

struct Tree {
    name: &'static str,
    root: PathBuf,
    rare: &'static str,
    regex: &'static str,
    include: &'static str,
}

fn trees() -> Vec<Tree> {
    let ts = std::env::var_os("D1V_BENCH_TS_TREE").map_or_else(
        || PathBuf::from("/private/tmp/claude-501/s/709502153732/scratchpad/opencode"),
        PathBuf::from,
    );
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
        .to_path_buf();
    vec![
        Tree {
            name: "ts",
            root: ts,
            rare: "MAX_LINES",
            regex: r"export\s+(async\s+)?function\s+\w+",
            include: "*.ts",
        },
        Tree {
            name: "d1v",
            root: workspace,
            rare: "SEARCH_TIMEOUT",
            regex: r"pub\s+(async\s+)?fn\s+\w+",
            include: "*.rs",
        },
    ]
    .into_iter()
    .filter(|tree| {
        let exists = tree.root.is_dir();
        if !exists {
            eprintln!(
                "skipping {}: {} does not exist",
                tree.name,
                tree.root.display()
            );
        }
        exists
    })
    .collect()
}

fn bench(c: &mut Criterion) {
    for tree in trees() {
        let root = tree.root.as_path();
        let mut group = c.benchmark_group(tree.name);
        group
            .sample_size(20)
            .warm_up_time(Duration::from_secs(1))
            .measurement_time(Duration::from_secs(5));
        group.bench_function("glob **/*.ts", |b| {
            b.iter(|| black_box(search::glob(root, "**/*.ts", false, 100)))
        });
        group.bench_function("grep rare literal", |b| {
            b.iter(|| black_box(search::grep(root, tree.rare, None, true, true, 100)))
        });
        group.bench_function("grep import", |b| {
            b.iter(|| black_box(search::grep(root, "import", None, false, true, 100)))
        });
        group.bench_function("grep regex", |b| {
            b.iter(|| black_box(search::grep(root, tree.regex, None, false, true, 100)))
        });
        group.bench_function("grep import -i", |b| {
            b.iter(|| black_box(search::grep(root, "import", None, false, false, 100)))
        });
        group.bench_function("grep import include", |b| {
            b.iter(|| {
                black_box(search::grep(
                    root,
                    "import",
                    Some(tree.include),
                    false,
                    true,
                    100,
                ))
            })
        });
        group.finish();
    }
}

/// Walker threads against time, on the first tree only: how `MAX_WALK_THREADS` was
/// chosen.
fn threads(c: &mut Criterion) {
    let Some(tree) = trees().into_iter().next() else {
        return;
    };
    let root = tree.root.as_path();
    let mut group = c.benchmark_group(format!("{}-threads", tree.name));
    group
        .sample_size(10)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(3));
    for threads in [1, 2, 4, 6, 8, 10] {
        group.bench_function(format!("glob **/*.ts x{threads}"), |b| {
            b.iter(|| {
                black_box(search::glob_with_threads(
                    root, "**/*.ts", false, 100, threads,
                ))
            })
        });
        group.bench_function(format!("grep import x{threads}"), |b| {
            b.iter(|| {
                black_box(search::grep_with_threads(
                    root, "import", None, false, true, 100, threads,
                ))
            })
        });
    }
    group.finish();
}

fn main() {
    let mut criterion = Criterion::default().configure_from_args();
    bench(&mut criterion);
    threads(&mut criterion);
    criterion.final_summary();
}
