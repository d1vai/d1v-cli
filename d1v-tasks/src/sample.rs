//! The resource sampler: cpu, memory and listening TCP ports of process groups, and
//! the start-time tokens that tell a live process from a reused pid. It reads the
//! kernel directly (libproc on macOS, `/proc` on Linux); no helper processes.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
use crate::sys::darwin;

/// Resource use of one process group.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GroupUsage {
    /// Memory in bytes. On macOS this is the physical footprint (`ri_phys_footprint`,
    /// the "Memory" column of Activity Monitor), which, unlike the resident size,
    /// counts compressed and swapped pages and leaves out shared, clean ones. On
    /// Linux it is the resident set size.
    pub rss: u64,
    /// Percent of one core, summed over the group: 250 means two and a half cores.
    pub cpu: f32,
    /// Listening TCP ports, sorted and without duplicates.
    pub ports: Vec<u16>,
}

/// Samples process groups. One instance keeps the previous cpu totals, so cpu
/// percentages come from the second sample of a process on.
pub trait Sampler: Send {
    /// Usage of each group in `pgids`; a group with no live members reads as zero.
    fn sample(&mut self, pgids: &[i32]) -> HashMap<i32, GroupUsage>;
    /// An opaque string that changes when `pid` is reused by another process, or
    /// `None` when there is no such (non-zombie) process we can inspect.
    fn start_token(&self, pid: i32) -> Option<String>;
}

/// The sampler for this OS.
pub fn system_sampler() -> Box<dyn Sampler> {
    #[cfg(target_os = "macos")]
    return Box::new(DarwinSampler::default());
    #[cfg(target_os = "linux")]
    return Box::new(ProcfsSampler::new("/proc"));
    #[cfg(windows)]
    return Box::new(WindowsSampler::default());
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    return Box::new(NoopSampler);
}

/// Rounds a cpu percentage to one decimal, so tiny jitter is not a change.
pub fn round_cpu(cpu: f32) -> f32 {
    (cpu * 10.0).round() / 10.0
}

/// Turns cumulative cpu time per pid into a percentage over the time since the
/// previous sample. A pid seen for the first time contributes nothing yet; one whose
/// total went down is a reused pid and starts over.
struct CpuTracker {
    prev: HashMap<i32, (u64, Instant)>,
    next: HashMap<i32, (u64, Instant)>,
    /// All cores busy: the most one process or group can use.
    cap: f32,
}

impl Default for CpuTracker {
    fn default() -> Self {
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
        Self {
            prev: HashMap::new(),
            next: HashMap::new(),
            cap: cores as f32 * 100.0,
        }
    }
}

impl CpuTracker {
    /// Records `cpu_ns` for `pid` at `now` and returns its usage since last time.
    fn percent(&mut self, pid: i32, cpu_ns: u64, now: Instant) -> f32 {
        self.next.insert(pid, (cpu_ns, now));
        let Some(&(before, then)) = self.prev.get(&pid) else {
            return 0.0;
        };
        let wall = now.saturating_duration_since(then);
        if cpu_ns < before || wall < Duration::from_millis(1) {
            return 0.0;
        }
        let percent = (cpu_ns - before) as f64 / wall.as_nanos() as f64 * 100.0;
        (percent as f32).clamp(0.0, self.cap)
    }

    /// Ends a sample: pids not seen in it are forgotten.
    fn finish(&mut self) {
        self.prev = std::mem::take(&mut self.next);
    }

    fn group_total(&self, cpu: f32) -> f32 {
        round_cpu(cpu.clamp(0.0, self.cap))
    }
}

/// libproc: the group's members from `proc_listpgrppids`, then per member
/// `proc_pid_rusage` and its socket descriptors.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct DarwinSampler {
    cpu: CpuTracker,
    pids: Vec<i32>,
    fds: Vec<libc::proc_fdinfo>,
}

#[cfg(target_os = "macos")]
impl Sampler for DarwinSampler {
    fn sample(&mut self, pgids: &[i32]) -> HashMap<i32, GroupUsage> {
        let now = Instant::now();
        let mut usage = HashMap::new();
        for &pgid in pgids {
            darwin::group_pids(pgid, &mut self.pids);
            let mut group = GroupUsage::default();
            let mut cpu = 0.0;
            for &pid in &self.pids {
                if let Some((memory, cpu_ns)) = darwin::rusage(pid) {
                    group.rss += memory;
                    cpu += self.cpu.percent(pid, cpu_ns, now);
                }
                darwin::listen_ports(pid, &mut self.fds, &mut group.ports);
            }
            group.cpu = self.cpu.group_total(cpu);
            group.ports.sort_unstable();
            group.ports.dedup();
            usage.insert(pgid, group);
        }
        self.cpu.finish();
        usage
    }

    fn start_token(&self, pid: i32) -> Option<String> {
        darwin::start_time(pid).map(|(secs, micros)| format!("{secs}.{micros:06}"))
    }
}

/// Job objects: cpu from the job's accounting (which counts processes that already
/// exited, so it never goes down), memory as the working sets of its live members,
/// ports from the TCP listener table matched against them.
#[cfg(windows)]
#[derive(Default)]
pub struct WindowsSampler {
    cpu: CpuTracker,
}

#[cfg(windows)]
impl Sampler for WindowsSampler {
    fn sample(&mut self, pgids: &[i32]) -> HashMap<i32, GroupUsage> {
        use crate::sys;
        let now = Instant::now();
        let mut listeners: Option<HashMap<i32, Vec<u16>>> = None;
        let mut usage = HashMap::new();
        for &pgid in pgids {
            let mut group = GroupUsage::default();
            let members = sys::group_pids(pgid);
            if !members.is_empty() {
                let listeners = listeners.get_or_insert_with(sys::listening_ports);
                for pid in &members {
                    group.rss += sys::memory(*pid).unwrap_or(0);
                    if let Some(ports) = listeners.get(pid) {
                        group.ports.extend(ports);
                    }
                }
                if let Some(cpu_ns) = sys::group_cpu_ns(pgid) {
                    let percent = self.cpu.percent(pgid, cpu_ns, now);
                    group.cpu = self.cpu.group_total(percent);
                }
            }
            group.ports.sort_unstable();
            group.ports.dedup();
            usage.insert(pgid, group);
        }
        self.cpu.finish();
        usage
    }

    fn start_token(&self, pid: i32) -> Option<String> {
        crate::sys::start_time(pid).map(|time| time.to_string())
    }
}

/// Reports nothing, on systems we have no sampler for.
#[cfg_attr(
    any(target_os = "macos", target_os = "linux", windows),
    allow(dead_code)
)]
pub struct NoopSampler;

impl Sampler for NoopSampler {
    fn sample(&mut self, pgids: &[i32]) -> HashMap<i32, GroupUsage> {
        pgids
            .iter()
            .map(|pgid| (*pgid, GroupUsage::default()))
            .collect()
    }

    fn start_token(&self, _pid: i32) -> Option<String> {
        None
    }
}

#[cfg(unix)]
/// Linux, from a procfs root (`/proc`; a fake tree in tests). Members are found by
/// reading every `<pid>/stat`, since Linux has no per-group listing; listening ports
/// come from `net/tcp{,6}` joined with each member's socket descriptors.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct ProcfsSampler {
    root: std::path::PathBuf,
    cpu: CpuTracker,
    tick_ns: u64,
    page: u64,
}

#[cfg(unix)]
/// The fields of `/proc/<pid>/stat` we use.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, PartialEq)]
struct ProcStat {
    state: char,
    pgrp: i32,
    /// utime + stime, in clock ticks.
    cpu_ticks: u64,
    /// Start time after boot, in clock ticks.
    start: u64,
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
impl ProcfsSampler {
    pub fn new(root: impl Into<std::path::PathBuf>) -> Self {
        let ticks = crate::sys::sysconf(libc::_SC_CLK_TCK).unwrap_or(100);
        Self {
            root: root.into(),
            cpu: CpuTracker::default(),
            tick_ns: 1_000_000_000 / ticks,
            page: crate::sys::sysconf(libc::_SC_PAGESIZE).unwrap_or(4096),
        }
    }

    fn stat(&self, pid: i32) -> Option<ProcStat> {
        let text = std::fs::read_to_string(self.root.join(pid.to_string()).join("stat")).ok()?;
        parse_stat(&text)
    }

    fn rss(&self, pid: i32) -> u64 {
        std::fs::read_to_string(self.root.join(pid.to_string()).join("statm"))
            .ok()
            .and_then(|text| text.split_whitespace().nth(1)?.parse::<u64>().ok())
            .map_or(0, |pages| pages * self.page)
    }

    /// Socket inode -> port of every listening TCP socket.
    fn listeners(&self) -> HashMap<u64, u16> {
        let mut listeners = HashMap::new();
        for table in ["net/tcp", "net/tcp6"] {
            if let Ok(text) = std::fs::read_to_string(self.root.join(table)) {
                listeners.extend(parse_net_tcp(&text));
            }
        }
        listeners
    }

    fn socket_inodes(&self, pid: i32) -> Vec<u64> {
        let Ok(dir) = std::fs::read_dir(self.root.join(pid.to_string()).join("fd")) else {
            return Vec::new();
        };
        dir.filter_map(|entry| {
            let target = std::fs::read_link(entry.ok()?.path()).ok()?;
            let target = target.to_str()?;
            target
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect()
    }
}

#[cfg(unix)]
impl Sampler for ProcfsSampler {
    fn sample(&mut self, pgids: &[i32]) -> HashMap<i32, GroupUsage> {
        let now = Instant::now();
        let wanted: BTreeSet<i32> = pgids.iter().copied().collect();
        let mut usage: HashMap<i32, GroupUsage> = wanted
            .iter()
            .map(|pgid| (*pgid, GroupUsage::default()))
            .collect();
        if wanted.is_empty() {
            return usage;
        }
        let mut members: Vec<(i32, i32)> = Vec::new();
        if let Ok(dir) = std::fs::read_dir(&self.root) {
            for entry in dir.flatten() {
                let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                    continue;
                };
                if let Some(stat) = self.stat(pid)
                    && stat.state != 'Z'
                    && wanted.contains(&stat.pgrp)
                {
                    members.push((pid, stat.pgrp));
                    let percent = self.cpu.percent(pid, stat.cpu_ticks * self.tick_ns, now);
                    let group = usage.get_mut(&stat.pgrp).expect("wanted group");
                    group.cpu += percent;
                }
            }
        }
        let listeners = if members.is_empty() {
            HashMap::new()
        } else {
            self.listeners()
        };
        for (pid, pgrp) in members {
            let rss = self.rss(pid);
            let inodes = self.socket_inodes(pid);
            let group = usage.get_mut(&pgrp).expect("wanted group");
            group.rss += rss;
            group
                .ports
                .extend(inodes.iter().filter_map(|inode| listeners.get(inode)));
        }
        for group in usage.values_mut() {
            group.cpu = self.cpu.group_total(group.cpu);
            group.ports.sort_unstable();
            group.ports.dedup();
        }
        self.cpu.finish();
        usage
    }

    fn start_token(&self, pid: i32) -> Option<String> {
        if pid <= 0 {
            return None;
        }
        self.stat(pid)
            .filter(|stat| stat.state != 'Z')
            .map(|stat| stat.start.to_string())
    }
}

#[cfg(unix)]
/// Parses `/proc/<pid>/stat`. The command name is in parentheses and may itself
/// contain spaces and parentheses, so fields are counted from the last `)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_stat(text: &str) -> Option<ProcStat> {
    let (_, rest) = text.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // `fields[0]` is field 3 of proc(5).
    let field = |n: usize| fields.get(n - 3).copied();
    let state = field(3)?.chars().next()?;
    let pgrp = field(5)?.parse().ok()?;
    let utime: u64 = field(14)?.parse().ok()?;
    let stime: u64 = field(15)?.parse().ok()?;
    let start = field(22)?.parse().ok()?;
    Some(ProcStat {
        state,
        pgrp,
        cpu_ticks: utime + stime,
        start,
    })
}

#[cfg(unix)]
/// Parses `/proc/net/tcp` or `tcp6` into socket inode -> port, listening sockets only.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_net_tcp(text: &str) -> HashMap<u64, u16> {
    const LISTEN: &str = "0A";
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let (_, port) = fields.get(1)?.rsplit_once(':')?;
            if *fields.get(3)? != LISTEN {
                return None;
            }
            let port = u16::from_str_radix(port, 16).ok().filter(|p| *p != 0)?;
            let inode = fields.get(9)?.parse().ok().filter(|i| *i != 0)?;
            Some((inode, port))
        })
        .collect()
}

/// True when a stored token predates the libproc sampler: those were `ps -o lstart=`
/// strings such as `"Fri Dec 11 09:19:00 2026"`; current tokens are digits and dots.
pub fn is_legacy_token(token: &str) -> bool {
    !token.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// True when `pid` is alive, not a zombie, and (when known) still the process whose
/// start token is `token`. `current` is the sampler's token for `pid` now.
pub async fn same_process_alive(pid: i32, token: Option<&str>, current: Option<String>) -> bool {
    if !crate::sys::pid_alive(pid) {
        return false;
    }
    match token {
        None => current.is_some(),
        Some(token) if is_legacy_token(token) => {
            legacy_start(pid).await.is_some_and(|now| now == token)
        }
        Some(token) => current.as_deref() == Some(token),
    }
}

/// How long the one-off `ps` call for a legacy token may take.
#[cfg_attr(windows, allow(dead_code))]
const LEGACY_PS_TIMEOUT: Duration = Duration::from_secs(5);

/// The start time of `pid` the way tokens used to be written (`ps -o lstart=`, with
/// runs of spaces collapsed), or `None` for a zombie or when `ps` cannot tell. Only
/// used to match tasks stored before the switch to libproc.
#[cfg(not(windows))]
pub async fn legacy_start(pid: i32) -> Option<String> {
    let output = tokio::process::Command::new("ps")
        .args(["-o", "stat=,lstart=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(LEGACY_PS_TIMEOUT, output)
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let (token, zombie) = parse_stat_lstart(&String::from_utf8_lossy(&output.stdout))?;
    (!zombie).then_some(token)
}

/// Windows never wrote such tokens.
#[cfg(windows)]
pub async fn legacy_start(_pid: i32) -> Option<String> {
    None
}

/// Parses one line of `ps -o stat=,lstart=`: `"Ss   Fri Dec 11 09:19:00 2026"`.
#[cfg_attr(windows, allow(dead_code))]
fn parse_stat_lstart(out: &str) -> Option<(String, bool)> {
    let line = out.lines().find(|line| !line.trim().is_empty())?.trim();
    let (stat, lstart) = line.split_once(char::is_whitespace)?;
    let token = lstart.split_whitespace().collect::<Vec<_>>().join(" ");
    if token.is_empty() {
        return None;
    }
    Some((token, stat.starts_with('Z')))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_cpu() {
        assert_eq!(round_cpu(1.04), 1.0);
        assert_eq!(round_cpu(1.06), 1.1);
    }

    #[test]
    fn parses_stat_and_start() {
        assert_eq!(
            parse_stat_lstart("Ss   Fri Dec 11 09:19:00 2026\n"),
            Some(("Fri Dec 11 09:19:00 2026".to_string(), false))
        );
        assert_eq!(
            parse_stat_lstart("Z+ Thu Dec  3 01:02:03 2026"),
            Some(("Thu Dec 3 01:02:03 2026".to_string(), true))
        );
        assert_eq!(parse_stat_lstart(""), None);
        assert_eq!(parse_stat_lstart("S"), None);
    }

    #[test]
    fn tells_legacy_tokens_apart() {
        assert!(is_legacy_token("Fri Dec 11 09:19:00 2026"));
        assert!(!is_legacy_token("1765444740.123456"));
        assert!(!is_legacy_token("123456"));
    }

    #[test]
    fn cpu_tracker_handles_new_reused_and_gone_pids() {
        let mut cpu = CpuTracker {
            cap: 200.0,
            ..CpuTracker::default()
        };
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(1);
        let t2 = t1 + Duration::from_secs(1);
        // First sight: nothing yet.
        assert_eq!(cpu.percent(1, 1_000_000_000, t0), 0.0);
        assert_eq!(cpu.percent(2, 5_000_000_000, t0), 0.0);
        cpu.finish();
        // Half a core over one second.
        assert_eq!(cpu.percent(1, 1_500_000_000, t1), 50.0);
        // Pid 2 now belongs to a younger process with less cpu time.
        assert_eq!(cpu.percent(2, 1_000, t1), 0.0);
        // A brand-new pid.
        assert_eq!(cpu.percent(3, 9_000_000_000, t1), 0.0);
        cpu.finish();
        // More than all cores is clamped; pid 1 vanished and is forgotten.
        assert_eq!(cpu.percent(3, 19_000_000_000, t2), 200.0);
        cpu.finish();
        assert!(!cpu.prev.contains_key(&1));
        assert_eq!(cpu.group_total(450.04), 200.0);
    }

    #[cfg(unix)]
    #[test]
    fn parses_proc_stat() {
        let line = "4242 (my (odd) cmd) S 1 4200 4200 0 -1 4194560 100 0 0 0 \
                    25 17 0 0 20 0 1 0 123456 1000000 300 18446744073709551615";
        assert_eq!(
            parse_stat(line),
            Some(ProcStat {
                state: 'S',
                pgrp: 4200,
                cpu_ticks: 42,
                start: 123456,
            })
        );
        assert_eq!(parse_stat("garbage"), None);
    }

    #[cfg(unix)]
    #[test]
    fn parses_proc_net_tcp() {
        let text = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:0BB8 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 5551 1 0 100 0 0 10 0
   1: 0100007F:1F90 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 5552 1 0 100 0 0 10 0
   2: 00000000:0050 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 0 1 0 100 0 0 10 0
";
        assert_eq!(parse_net_tcp(text), HashMap::from([(5551, 3000)]));
    }

    /// A fake `/proc` with one group of two processes, one listening on port 3000.
    #[cfg(unix)]
    #[test]
    fn procfs_sampler_reads_a_fake_tree() {
        let root = tempfile::tempdir().unwrap();
        let proc = |pid: i32, pgrp: i32, ticks: u64, socket: Option<u64>| {
            let dir = root.path().join(pid.to_string());
            std::fs::create_dir_all(dir.join("fd")).unwrap();
            std::fs::write(
                dir.join("stat"),
                format!(
                    "{pid} (sh) S 1 {pgrp} {pgrp} 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 777 0 0"
                ),
            )
            .unwrap();
            std::fs::write(dir.join("statm"), "1000 10 5 1 0 50 0\n").unwrap();
            if let Some(inode) = socket {
                std::os::unix::fs::symlink(format!("socket:[{inode}]"), dir.join("fd/3")).unwrap();
            }
            std::os::unix::fs::symlink("/dev/null", dir.join("fd/0")).unwrap();
        };
        proc(100, 100, 5, None);
        proc(101, 100, 5, Some(9001));
        proc(200, 200, 5, Some(9002));
        std::fs::create_dir_all(root.path().join("net")).unwrap();
        std::fs::write(
            root.path().join("net/tcp"),
            "header\n 0: 00000000:0BB8 00000000:0000 0A 0:0 0:0 0 0 0 9001 1\n",
        )
        .unwrap();

        let mut sampler = ProcfsSampler::new(root.path());
        sampler.page = 4096;
        let usage = sampler.sample(&[100, 300]);
        assert_eq!(usage[&100].rss, 2 * 10 * 4096);
        assert_eq!(usage[&100].ports, vec![3000]);
        assert_eq!(usage[&300], GroupUsage::default());
        assert!(!usage.contains_key(&200));
        assert_eq!(sampler.start_token(101).as_deref(), Some("777"));
        assert_eq!(sampler.start_token(555), None);
    }

    #[cfg(target_os = "macos")]
    mod darwin {
        use std::{
            process::{Child, Command},
            time::Duration,
        };

        use super::super::*;
        use std::os::unix::process::CommandExt;

        /// A child in its own process group, killed (group and all) on drop.
        struct Group(Child);

        impl Group {
            fn spawn(script: &str) -> Self {
                let child = Command::new("/bin/sh")
                    .args(["-c", script])
                    .process_group(0)
                    .spawn()
                    .unwrap();
                Self(child)
            }

            fn pgid(&self) -> i32 {
                self.0.id() as i32
            }
        }

        impl Drop for Group {
            fn drop(&mut self) {
                crate::sys::kill_group(self.pgid(), crate::sys::Signal::Kill);
                let _ = self.0.wait();
            }
        }

        fn sample_until(
            sampler: &mut DarwinSampler,
            pgid: i32,
            what: &str,
            check: impl Fn(&GroupUsage) -> bool,
        ) -> GroupUsage {
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let usage = sampler.sample(&[pgid]).remove(&pgid).unwrap();
                if check(&usage) {
                    return usage;
                }
                assert!(Instant::now() < deadline, "timed out: {what}: {usage:?}");
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        #[test]
        fn busy_loop_uses_cpu_and_memory() {
            let group = Group::spawn("while :; do :; done");
            let mut sampler = DarwinSampler::default();
            let first = sampler.sample(&[group.pgid()]);
            assert_eq!(
                first[&group.pgid()].cpu,
                0.0,
                "no delta on the first sample"
            );
            assert!(first[&group.pgid()].rss > 0);
            std::thread::sleep(Duration::from_millis(300));
            let second = sampler
                .sample(&[group.pgid()])
                .remove(&group.pgid())
                .unwrap();
            assert!(second.cpu > 20.0, "{second:?}");
            let cores = std::thread::available_parallelism().unwrap().get() as f32;
            assert!(second.cpu <= cores * 100.0, "{second:?}");
            // One single-threaded loop: about one core, not a unit-conversion slip.
            assert!(second.cpu < 150.0, "{second:?}");
            assert!(second.rss > 0);
        }

        #[test]
        fn listening_port_is_reported_until_stopped() {
            // Let the kernel pick a free port, then hand it to nc.
            let port = {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                listener.local_addr().unwrap().port()
            };
            let group = Group::spawn(&format!("/usr/bin/nc -l 127.0.0.1 {port}; :"));
            let pgid = group.pgid();
            let mut sampler = DarwinSampler::default();
            let usage = sample_until(&mut sampler, pgid, "port listed", |u| {
                u.ports.contains(&port)
            });
            assert_eq!(usage.ports, vec![port]);
            drop(group);
            let usage = sampler.sample(&[pgid]).remove(&pgid).unwrap();
            assert_eq!(usage, GroupUsage::default());
        }

        #[test]
        fn start_tokens_identify_processes() {
            let a = Group::spawn("sleep 30");
            let b = Group::spawn("sleep 30");
            let sampler = DarwinSampler::default();
            let token = sampler.start_token(a.pgid()).unwrap();
            assert!(!is_legacy_token(&token), "{token}");
            assert_eq!(sampler.start_token(a.pgid()), Some(token.clone()));
            // Started within the same microsecond is not plausible.
            assert_ne!(sampler.start_token(b.pgid()), Some(token));
        }

        #[test]
        fn missing_processes_read_as_nothing() {
            let mut child = Command::new("/usr/bin/true").spawn().unwrap();
            let dead = child.id() as i32;
            child.wait().unwrap();
            let mut sampler = DarwinSampler::default();
            assert_eq!(sampler.start_token(dead), None);
            assert_eq!(sampler.start_token(-5), None);
            let usage = sampler.sample(&[dead, 0, 1]);
            assert_eq!(usage.len(), 3);
            assert!(usage.values().all(|u| *u == GroupUsage::default()));
        }

        #[tokio::test]
        async fn legacy_tokens_still_match_their_process() {
            let group = Group::spawn("sleep 30");
            let pid = group.pgid();
            let legacy = legacy_start(pid).await.unwrap();
            assert!(is_legacy_token(&legacy), "{legacy}");
            let current = DarwinSampler::default().start_token(pid);
            assert!(same_process_alive(pid, Some(&legacy), current.clone()).await);
            assert!(same_process_alive(pid, current.as_deref(), current.clone()).await);
            assert!(same_process_alive(pid, None, current.clone()).await);
            assert!(
                !same_process_alive(pid, Some("Thu Jan 1 00:00:00 1970"), current.clone()).await
            );
            assert!(!same_process_alive(pid, Some("1.000000"), current).await);
        }
    }
}
