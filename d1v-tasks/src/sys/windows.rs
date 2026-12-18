//! Windows: every task runs in its own job object, created with kill-on-close, so the
//! whole process tree goes when the task is stopped or when the daemon exits. The job
//! handles live in a process-wide table keyed by the leader's pid (what the supervisor
//! calls the `pgid`), so the supervisor code is the same on every system.
//!
//! A polite stop is Ctrl+Break to the task's process group. Tasks are started with
//! `CREATE_NEW_PROCESS_GROUP`, so a Ctrl+C typed in the daemon's console never reaches
//! them. When the daemon has a console, tasks share it (a hidden one, for a daemon the
//! app starts with `CREATE_NO_WINDOW`) and the event is sent directly. A daemon with no
//! console starts each task with its own hidden console and attaches to it for the
//! moment it takes to send the event.

use std::{
    collections::HashMap,
    io,
    os::windows::io::RawHandle,
    sync::{LazyLock, Mutex, OnceLock},
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE, WAIT_TIMEOUT},
    NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID,
        TCP_TABLE_OWNER_PID_LISTENER,
    },
    Networking::WinSock::{AF_INET, AF_INET6},
    System::{
        Console::{
            AttachConsole, CTRL_BREAK_EVENT, FreeConsole, GenerateConsoleCtrlEvent, GetConsoleCP,
            GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        },
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        },
        JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
            JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject,
            TerminateJobObject,
        },
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::{
            GetProcessTimes, OpenProcess, OpenThread, PROCESS_QUERY_LIMITED_INFORMATION,
            PROCESS_SYNCHRONIZE, ResumeThread, THREAD_SUSPEND_RESUME, WaitForSingleObject,
        },
    },
};

use super::Signal;

/// Tasks live in kill-on-close job objects: they end with the daemon. A daemon that
/// shuts down stops them politely first; one that crashes takes them along at once.
pub const TASKS_OUTLIVE_DAEMON: bool = false;

/// An owned kernel handle, closed on drop.
struct Owned(HANDLE);

impl Owned {
    fn open_process(pid: i32, access: u32) -> Option<Self> {
        if pid <= 0 {
            return None;
        }
        // SAFETY: plain call; a null result is checked.
        let handle = unsafe { OpenProcess(access, 0, pid as u32) };
        (!handle.is_null()).then_some(Self(handle))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: an open handle owned by this value, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: kernel handles may be used and closed from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// A task's job object.
struct Job {
    handle: Owned,
}

static JOBS: LazyLock<Mutex<HashMap<i32, Job>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn jobs() -> std::sync::MutexGuard<'static, HashMap<i32, Job>> {
    JOBS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether the daemon had a console when the first task started. Decided once: the
/// console dance in [`break_group`] would otherwise change the answer.
fn daemon_has_console() -> bool {
    static HAS: OnceLock<bool> = OnceLock::new();
    // SAFETY: GetConsoleCP takes nothing and returns 0 without a console.
    *HAS.get_or_init(|| unsafe { GetConsoleCP() } != 0)
}

/// Process-creation flags for a task: suspended until it is in its job, its own
/// process group, and its own hidden console when the daemon has none to share.
pub fn creation_flags() -> u32 {
    use windows_sys::Win32::System::Threading::{
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED,
    };
    let mut flags = CREATE_SUSPENDED | CREATE_NEW_PROCESS_GROUP;
    if !daemon_has_console() {
        flags |= CREATE_NO_WINDOW;
    }
    flags
}

/// Puts the just-created, suspended process `pid` into a new kill-on-close job and
/// lets it run. On error the caller kills the process.
pub fn adopt_suspended(pid: i32, process: RawHandle) -> io::Result<()> {
    // SAFETY: no attributes and no name: an anonymous job, checked for null.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = Owned(job);
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: `limits` is the struct this information class takes, of the given size.
    if unsafe {
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both handles are open; the process is suspended, so it has started
    // nothing that could escape the job.
    if unsafe { AssignProcessToJobObject(job.0, process as HANDLE) } == 0 {
        return Err(io::Error::last_os_error());
    }
    jobs().insert(pid, Job { handle: job });
    resume(pid)
}

/// Resumes the threads of the suspended process `pid` (a new process has one).
fn resume(pid: i32) -> io::Result<()> {
    // SAFETY: a thread snapshot, closed by `Owned`; checked for failure.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let snapshot = Owned(snapshot);
    let mut entry = THREADENTRY32 {
        dwSize: size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = 0;
    // SAFETY: `entry` has its size set, as Thread32First/Next require.
    let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
    while more {
        if entry.th32OwnerProcessID == pid as u32 {
            // SAFETY: plain call; a null result is checked.
            let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
            if !thread.is_null() {
                let thread = Owned(thread);
                // SAFETY: an open thread handle with THREAD_SUSPEND_RESUME.
                if unsafe { ResumeThread(thread.0) } != u32::MAX {
                    resumed += 1;
                }
            }
        }
        // SAFETY: as above.
        more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
    }
    if resumed == 0 {
        return Err(io::Error::other(format!("could not resume process {pid}")));
    }
    Ok(())
}

/// Stops the task whose leader is `pgid`: Ctrl+Break to its group, or the whole job
/// terminated. False when there is no such task (or the call failed).
pub fn kill_group(pgid: i32, signal: Signal) -> bool {
    if pgid <= 0 {
        // Group 0 would be every process on our console, the daemon included.
        return false;
    }
    match signal {
        Signal::Term => break_group(pgid),
        Signal::Kill => {
            let jobs = jobs();
            match jobs.get(&pgid) {
                // SAFETY: an open job handle.
                Some(job) => unsafe { TerminateJobObject(job.handle.0, 1) != 0 },
                None => {
                    drop(jobs);
                    terminate_process(pgid)
                }
            }
        }
    }
}

/// A task not started by this daemon (none survive a restart, so this is a pid we
/// were handed): end the process itself.
fn terminate_process(pid: i32) -> bool {
    use windows_sys::Win32::System::Threading::{PROCESS_TERMINATE, TerminateProcess};
    let Some(process) = Owned::open_process(pid, PROCESS_TERMINATE) else {
        return false;
    };
    // SAFETY: an open process handle with PROCESS_TERMINATE.
    unsafe { TerminateProcess(process.0, 1) != 0 }
}

/// Serialises the console dance: a process has one console at a time.
static CONSOLE: Mutex<()> = Mutex::new(());

fn break_group(pgid: i32) -> bool {
    if !group_alive(pgid) {
        return false;
    }
    if daemon_has_console() {
        // SAFETY: plain call; `pgid` is a task's group, never 0 (checked above).
        return unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pgid as u32) } != 0;
    }
    // No console of our own: borrow the task's for the moment it takes. The standard
    // handles AttachConsole fills in are put back afterwards.
    let _guard = CONSOLE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let members = group_pids(pgid);
    let candidates = std::iter::once(pgid).chain(members.into_iter().filter(|pid| *pid != pgid));
    for pid in candidates {
        // SAFETY: reading the standard handles has no preconditions.
        let saved = unsafe {
            [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|which| GetStdHandle(which))
        };
        // SAFETY: plain calls; we detach again before returning.
        let sent = unsafe {
            if AttachConsole(pid as u32) == 0 {
                continue;
            }
            let sent = GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pgid as u32) != 0;
            FreeConsole();
            sent
        };
        for (which, handle) in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE]
            .into_iter()
            .zip(saved)
        {
            // SAFETY: restores the handle values read above.
            unsafe { SetStdHandle(which, handle) };
        }
        return sent;
    }
    false
}

/// Releases the job of a finished task. Closing the last handle of a kill-on-close job
/// ends whatever is still in it.
pub fn forget_group(pgid: i32) {
    jobs().remove(&pgid);
}

fn accounting(job: HANDLE) -> Option<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION> {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: `info` is the struct this class fills, of the given size.
    let ok = unsafe {
        QueryInformationJobObject(
            job,
            JobObjectBasicAccountingInformation,
            (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
            size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
            std::ptr::null_mut(),
        )
    } != 0;
    ok.then_some(info)
}

/// True while at least one process is in the task's job. A task we hold no job for
/// (none survive a daemon restart) is alive while its leader is.
pub fn group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    let jobs = jobs();
    match jobs.get(&pgid) {
        Some(job) => accounting(job.handle.0).is_some_and(|info| info.ActiveProcesses > 0),
        None => {
            drop(jobs);
            pid_alive(pgid)
        }
    }
}

/// True while process `pid` has not exited.
pub fn pid_alive(pid: i32) -> bool {
    let Some(process) =
        Owned::open_process(pid, PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)
    else {
        // Gone, or not ours to open: an access error still means it exists.
        return io::Error::last_os_error().raw_os_error() == Some(5);
    };
    // SAFETY: an open process handle with SYNCHRONIZE; a zero timeout only polls.
    unsafe { WaitForSingleObject(process.0, 0) == WAIT_TIMEOUT }
}

/// Pids in the task's job (empty when unknown).
pub fn group_pids(pgid: i32) -> Vec<i32> {
    let jobs = jobs();
    let Some(job) = jobs.get(&pgid) else {
        return Vec::new();
    };
    let mut capacity = 64usize;
    loop {
        // Two u32 counts, then the list, laid out as JOBOBJECT_BASIC_PROCESS_ID_LIST.
        let words = 1 + capacity;
        let mut buf = vec![0usize; words];
        let bytes = (words * size_of::<usize>()) as u32;
        // SAFETY: `buf` has `bytes` writable, pointer-aligned bytes.
        let ok = unsafe {
            QueryInformationJobObject(
                job.handle.0,
                JobObjectBasicProcessIdList,
                buf.as_mut_ptr().cast(),
                bytes,
                std::ptr::null_mut(),
            )
        } != 0;
        let assigned = (buf[0] & 0xFFFF_FFFF) as usize;
        let listed = ((buf[0] as u64) >> 32) as usize;
        if !ok && assigned <= capacity {
            return Vec::new();
        }
        if assigned > capacity {
            capacity = assigned + 16;
            continue;
        }
        return buf[1..1 + listed.min(capacity)]
            .iter()
            .map(|pid| *pid as i32)
            .collect();
    }
}

/// Cumulative user plus kernel time of everything the job ever ran, in nanoseconds.
pub fn group_cpu_ns(pgid: i32) -> Option<u64> {
    let jobs = jobs();
    let info = accounting(jobs.get(&pgid)?.handle.0)?;
    let total = info.TotalUserTime.saturating_add(info.TotalKernelTime);
    Some((total.max(0) as u64).saturating_mul(100))
}

/// Working set of `pid` in bytes.
pub fn memory(pid: i32) -> Option<u64> {
    let process = Owned::open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: `counters` has its size set and is the struct the call fills.
    let ok = unsafe { K32GetProcessMemoryInfo(process.0, &mut counters, counters.cb) } != 0;
    ok.then_some(counters.WorkingSetSize as u64)
}

fn filetime(time: FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

/// Creation time of `pid` (100 ns units since 1601), or `None` when it has exited or
/// cannot be inspected.
pub fn start_time(pid: i32) -> Option<u64> {
    if !pid_alive(pid) {
        return None;
    }
    let process = Owned::open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION)?;
    let mut times = [FILETIME::default(); 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: four writable FILETIMEs.
    let ok = unsafe { GetProcessTimes(process.0, created, exited, kernel, user) } != 0;
    ok.then(|| filetime(times[0]))
}

/// Listening TCP ports (IPv4 and IPv6) by owning pid.
pub fn listening_ports() -> HashMap<i32, Vec<u16>> {
    let mut out: HashMap<i32, Vec<u16>> = HashMap::new();
    for family in [AF_INET, AF_INET6] {
        let Some(table) = tcp_table(u32::from(family)) else {
            continue;
        };
        let count = table.first().copied().unwrap_or(0) as usize;
        let rows = &table[1..];
        if family == AF_INET {
            let row_words = size_of::<MIB_TCPROW_OWNER_PID>() / 4;
            for row in rows.chunks_exact(row_words).take(count) {
                // dwState, dwLocalAddr, dwLocalPort, dwRemoteAddr, dwRemotePort, pid.
                push_port(&mut out, row[5], row[2]);
            }
        } else {
            let row_words = size_of::<MIB_TCP6ROW_OWNER_PID>() / 4;
            for row in rows.chunks_exact(row_words).take(count) {
                // ucLocalAddr[16], dwLocalScopeId, dwLocalPort, ucRemoteAddr[16],
                // dwRemoteScopeId, dwRemotePort, dwState, dwOwningPid.
                push_port(&mut out, row[row_words - 1], row[5]);
            }
        }
    }
    out
}

fn push_port(out: &mut HashMap<i32, Vec<u16>>, pid: u32, port: u32) {
    let port = u16::from_be((port & 0xFFFF) as u16);
    if port != 0 {
        out.entry(pid as i32).or_default().push(port);
    }
}

/// The listener table of one address family as u32 words: the row count, then rows.
fn tcp_table(family: u32) -> Option<Vec<u32>> {
    let mut size = 0u32;
    // SAFETY: a size query with a null buffer.
    unsafe {
        GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            family,
            TCP_TABLE_OWNER_PID_LISTENER,
            0,
        )
    };
    for _ in 0..4 {
        let mut buf = vec![0u32; (size as usize).div_ceil(4) + 64];
        let mut bytes = (buf.len() * 4) as u32;
        // SAFETY: `buf` has `bytes` writable, 4-aligned bytes.
        let rc = unsafe {
            GetExtendedTcpTable(
                buf.as_mut_ptr().cast(),
                &mut bytes,
                0,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if rc == 0 {
            return Some(buf);
        }
        // ERROR_INSUFFICIENT_BUFFER: the table grew; try again with the new size.
        if rc != 122 {
            return None;
        }
        size = bytes;
    }
    None
}
