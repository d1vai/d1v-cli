//! Unix: process groups, signals, liveness checks and the process-information calls
//! the resource sampler uses.

use super::Signal;

/// Tasks are their own process groups and keep running when the daemon exits; the
/// next daemon reclaims them.
pub const TASKS_OUTLIVE_DAEMON: bool = true;

/// Sends `signal` (SIGTERM or SIGKILL) to every process in group `pgid`. Returns false
/// when no such group exists (or the call failed for another reason).
pub fn kill_group(pgid: i32, signal: Signal) -> bool {
    if pgid <= 1 {
        // Never signal "every process" (-1) or our own group (0).
        return false;
    }
    let signal = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: kill(2) takes plain integers and has no memory-safety preconditions.
    unsafe { libc::kill(-pgid, signal) == 0 }
}

/// True while at least one process (zombies included) is in group `pgid`.
pub fn group_alive(pgid: i32) -> bool {
    if pgid <= 1 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(-pgid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// True while process `pid` exists (it may belong to another user).
pub fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: kill(2) with signal 0 only checks for existence and permission.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `sysconf(name)`, or `None` when the value is unknown.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn sysconf(name: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf(3) takes an integer and only returns one.
    let value = unsafe { libc::sysconf(name) };
    u64::try_from(value).ok().filter(|value| *value > 0)
}

/// libproc, the process-information interface of macOS (`<libproc.h>`).
#[cfg(target_os = "macos")]
pub mod darwin {
    use std::{
        ffi::{c_int, c_void},
        mem::{MaybeUninit, offset_of, size_of},
        sync::OnceLock,
    };

    /// `PROC_PIDFDSOCKETINFO` from `<sys/proc_info.h>` (not exported by `libc`).
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    /// `soi_kind` of a TCP socket, IPv4 or IPv6.
    const SOCKINFO_TCP: c_int = 2;
    /// `tcpsi_state` of a listening socket.
    const TSI_S_LISTEN: c_int = 1;

    /// `struct socket_fdinfo` from `<sys/proc_info.h>`, cut down to the fields we read
    /// with the rest kept as padding so size and offsets match the kernel's. The
    /// numbers come from `sizeof`/`offsetof` in a C program built against the macOS
    /// SDK; the asserts below keep them honest.
    #[repr(C, align(8))]
    struct SocketFdInfo {
        /// `struct proc_fileinfo pfi` and `struct socket_info` up to `soi_kind`.
        _head: [u8; 256],
        soi_kind: c_int,
        _rfu_1: u32,
        // `soi_proto` is a union; this is its `struct tcp_sockinfo pri_tcp` view, whose
        // first member is `struct in_sockinfo tcpsi_ini`.
        _insi_fport: c_int,
        /// Local port in network byte order, in the low 16 bits.
        insi_lport: c_int,
        _in_sockinfo_rest: [u8; 72],
        tcpsi_state: c_int,
        /// The rest of `struct tcp_sockinfo` and of the union (its largest member is
        /// `struct un_sockinfo`, 528 bytes).
        _tail: [u8; 444],
    }

    const _: () = {
        assert!(size_of::<SocketFdInfo>() == 792);
        assert!(offset_of!(SocketFdInfo, soi_kind) == 256);
        assert!(offset_of!(SocketFdInfo, insi_lport) == 268);
        assert!(offset_of!(SocketFdInfo, tcpsi_state) == 344);
    };

    #[repr(C)]
    struct MachTimebaseInfo {
        numer: u32,
        denom: u32,
    }

    unsafe extern "C" {
        // Declared here because the `libc` binding is deprecated in favour of `mach2`.
        fn mach_timebase_info(info: *mut MachTimebaseInfo) -> c_int;
    }

    /// Converts Mach absolute time (what `ri_user_time` counts in) to nanoseconds.
    /// The ratio is 1/1 on Intel and 125/3 on Apple Silicon.
    pub fn mach_to_ns(ticks: u64) -> u64 {
        static TIMEBASE: OnceLock<(u64, u64)> = OnceLock::new();
        let (numer, denom) = *TIMEBASE.get_or_init(|| {
            let mut info = MachTimebaseInfo { numer: 0, denom: 0 };
            // SAFETY: `info` is a valid, writable struct of the layout the call fills.
            let rc = unsafe { mach_timebase_info(&mut info) };
            if rc != 0 || info.numer == 0 || info.denom == 0 {
                (1, 1)
            } else {
                (u64::from(info.numer), u64::from(info.denom))
            }
        });
        (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
    }

    /// Pids of the members of process group `pgid` (empty when there is none).
    pub fn group_pids(pgid: i32, buf: &mut Vec<i32>) {
        buf.clear();
        if pgid <= 1 {
            return;
        }
        // Sizing with a null buffer would return an estimate for the whole process
        // table, so start small and grow: a full buffer may have been truncated.
        let mut capacity = buf.capacity().max(32);
        loop {
            buf.resize(capacity, 0);
            let bytes = (capacity * size_of::<i32>()) as c_int;
            // SAFETY: `buf` holds `capacity` writable i32s, which is `bytes` bytes;
            // the call writes at most that many and returns how many pids (not
            // bytes, unlike `proc_listpids`) it wrote.
            let n = unsafe { libc::proc_listpgrppids(pgid, buf.as_mut_ptr().cast(), bytes) };
            if n <= 0 {
                buf.clear();
                return;
            }
            let count = (n as usize).min(capacity);
            if count < capacity {
                buf.truncate(count);
                buf.retain(|pid| *pid > 0);
                return;
            }
            capacity *= 2;
        }
    }

    /// Memory footprint (bytes) and cpu time used so far (ns) of `pid`.
    pub fn rusage(pid: i32) -> Option<(u64, u64)> {
        let mut info = MaybeUninit::<libc::rusage_info_v2>::zeroed();
        // SAFETY: the buffer is a `rusage_info_v2`, the struct `RUSAGE_INFO_V2` asks
        // the kernel to fill; it is read only after the call reports success.
        let rc =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
        if rc != 0 {
            return None;
        }
        // SAFETY: zero-initialised plain integers, filled by a successful call.
        let info = unsafe { info.assume_init() };
        let cpu = mach_to_ns(info.ri_user_time) + mach_to_ns(info.ri_system_time);
        Some((info.ri_phys_footprint, cpu))
    }

    /// Start time of `pid` (seconds, microseconds since the epoch), or `None` when it
    /// does not exist, cannot be inspected, or is a zombie.
    pub fn start_time(pid: i32) -> Option<(u64, u64)> {
        if pid <= 0 {
            return None;
        }
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = size_of::<libc::proc_bsdinfo>() as c_int;
        // SAFETY: the buffer is a `proc_bsdinfo` of `size` bytes, the struct
        // PROC_PIDTBSDINFO fills; the call writes at most `size` bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast::<c_void>(),
                size,
            )
        };
        if n != size {
            return None;
        }
        // SAFETY: zero-initialised plain integers, fully written by the call.
        let info = unsafe { info.assume_init() };
        if info.pbi_status == libc::SZOMB {
            return None;
        }
        Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
    }

    /// Adds to `ports` every TCP port `pid` listens on. `fds` is scratch space.
    pub fn listen_ports(pid: i32, fds: &mut Vec<libc::proc_fdinfo>, ports: &mut Vec<u16>) {
        if !list_fds(pid, fds) {
            return;
        }
        for fd in fds.iter() {
            if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            let mut info = MaybeUninit::<SocketFdInfo>::zeroed();
            let size = size_of::<SocketFdInfo>() as c_int;
            // SAFETY: the buffer is `size` writable bytes laid out as the kernel's
            // `socket_fdinfo` (checked above); the call writes at most `size` bytes.
            let n = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            if n != size {
                // Closed since we listed it, or not ours to see.
                continue;
            }
            // SAFETY: zero-initialised plain bytes and integers, written by the call.
            let info = unsafe { info.assume_init() };
            if info.soi_kind == SOCKINFO_TCP && info.tcpsi_state == TSI_S_LISTEN {
                let port = u16::from_be(info.insi_lport as u16);
                if port != 0 {
                    ports.push(port);
                }
            }
        }
    }

    /// Fills `fds` with the open descriptors of `pid`. False when it cannot be read.
    fn list_fds(pid: i32, fds: &mut Vec<libc::proc_fdinfo>) -> bool {
        fds.clear();
        let entry = size_of::<libc::proc_fdinfo>();
        // SAFETY: a null buffer of size 0 only asks for the size needed (with slack).
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return false;
        }
        let mut capacity = needed as usize / entry + 1;
        loop {
            fds.resize(
                capacity,
                libc::proc_fdinfo {
                    proc_fd: 0,
                    proc_fdtype: 0,
                },
            );
            let bytes = (capacity * entry) as c_int;
            // SAFETY: `fds` holds `capacity` writable `proc_fdinfo`s, `bytes` bytes;
            // the call writes at most that many and returns how many it wrote.
            let n = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDLISTFDS,
                    0,
                    fds.as_mut_ptr().cast(),
                    bytes,
                )
            };
            if n <= 0 {
                fds.clear();
                return false;
            }
            let count = n as usize / entry;
            if count < capacity {
                fds.truncate(count);
                return true;
            }
            // The table grew between sizing and reading: try again with more room.
            capacity *= 2;
        }
    }
}
