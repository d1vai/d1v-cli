//! Cost of one resource sample: the libproc sampler over 1, 10 and 50 live process
//! groups, against the `ps` + `lsof` pair the supervisor used to run.
//!
//! `cargo bench -p d1v-tasks -- --warm-up-time 1 --measurement-time 3`

#[cfg(unix)]
use std::{
    hint::black_box,
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    time::Duration,
};

#[cfg(unix)]
use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};

#[cfg(unix)]
/// `sleep 60` children, each the leader of its own process group; killed on drop.
struct Groups(Vec<Child>);

#[cfg(unix)]
impl Groups {
    fn spawn(count: usize) -> Self {
        let children = (0..count)
            .map(|_| {
                Command::new("/bin/sleep")
                    .arg("60")
                    .process_group(0)
                    .spawn()
                    .expect("spawn sleep")
            })
            .collect();
        Self(children)
    }

    fn pgids(&self) -> Vec<i32> {
        self.0.iter().map(|child| child.id() as i32).collect()
    }
}

#[cfg(unix)]
impl Drop for Groups {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
fn run(program: &str, args: &[&str]) -> Vec<u8> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .expect("run helper")
        .stdout
}

#[cfg(unix)]
fn sampler(c: &mut Criterion) {
    let mut group = c.benchmark_group("sample");
    for count in [1, 10, 50] {
        let groups = Groups::spawn(count);
        let pgids = groups.pgids();
        let mut sampler = d1v_tasks::system_sampler();
        // Let the children start, and give the sampler its first cpu baseline.
        std::thread::sleep(Duration::from_millis(100));
        let usage = sampler.sample(&pgids);
        assert!(usage.values().all(|u| u.rss > 0), "children not sampled");
        group.bench_with_input(BenchmarkId::new("libproc", count), &pgids, |b, pgids| {
            b.iter(|| black_box(sampler.sample(black_box(pgids))))
        });
        drop(groups);
    }
    group.finish();

    let mut old = c.benchmark_group("sample_old");
    // The old pair is slow; fewer samples keep the run short.
    old.sample_size(10);
    old.bench_function("ps_and_lsof", |b| {
        b.iter(|| {
            let ps = run("ps", &["-axo", "pid=,pgid=,rss=,%cpu="]);
            let lsof = run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"]);
            black_box((ps, lsof))
        })
    });
    old.finish();

    let token_groups = Groups::spawn(1);
    let pid = token_groups.pgids()[0];
    let sampler = d1v_tasks::system_sampler();
    c.bench_function("start_token", |b| {
        b.iter(|| black_box(sampler.start_token(black_box(pid))))
    });
}

#[cfg(unix)]
criterion_group!(benches, sampler);
#[cfg(unix)]
criterion_main!(benches);

/// The sampler measured here is the Unix one; Windows has no bench.
#[cfg(not(unix))]
fn main() {}
