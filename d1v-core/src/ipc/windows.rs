//! Named-pipe transport, and the stop event of a daemon started without a console.
//! Every `unsafe` block of the Windows transport lives here.

use std::{
    ffi::OsStr,
    io,
    os::windows::{ffi::OsStrExt, io::AsRawHandle},
    path::Path,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, GetLastError,
        HANDLE, LocalFree, WAIT_OBJECT_0,
    },
    Security::{
        ACL,
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
        },
        DACL_SECURITY_INFORMATION, GetLengthSid, GetSecurityDescriptorDacl, GetTokenInformation,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::{
        Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId},
        Threading::{
            CreateEventW, EVENT_MODIFY_STATE, GetCurrentProcess, INFINITE, OpenEventW, OpenProcess,
            OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, ResetEvent, SetEvent,
            WaitForSingleObject,
        },
    },
};

use super::Peer;

pub enum Stream {
    Server(NamedPipeServer, Peer),
    Client(NamedPipeClient),
}

pub type ReadHalf = tokio::io::ReadHalf<Stream>;
pub type WriteHalf = tokio::io::WriteHalf<Stream>;

pub fn split(stream: Stream) -> (ReadHalf, WriteHalf) {
    tokio::io::split(stream)
}

impl Stream {
    pub fn peer(&self) -> Peer {
        match self {
            Stream::Server(_, peer) => peer.clone(),
            Stream::Client(_) => Peer::SameUser,
        }
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe, _) => Pin::new(pipe).poll_read(cx, buf),
            Stream::Client(pipe) => Pin::new(pipe).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Stream::Server(pipe, _) => Pin::new(pipe).poll_write(cx, buf),
            Stream::Client(pipe) => Pin::new(pipe).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe, _) => Pin::new(pipe).poll_flush(cx),
            Stream::Client(pipe) => Pin::new(pipe).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Stream::Server(pipe, _) => Pin::new(pipe).poll_shutdown(cx),
            Stream::Client(pipe) => Pin::new(pipe).poll_shutdown(cx),
        }
    }
}

fn wide(text: &OsStr) -> Vec<u16> {
    text.encode_wide().chain(std::iter::once(0)).collect()
}

/// An owned kernel handle, closed on drop.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was returned open by the API that created it and is closed
        // once, here.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: kernel handles may be used and closed from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

/// The user SID of a process token, as raw SID bytes.
fn token_user_sid(process: HANDLE) -> io::Result<Vec<u8>> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: `process` is a valid process handle; `token` receives a new handle.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = Owned(token);
    let mut needed = 0u32;
    // SAFETY: a size query with a null buffer; only `needed` is written.
    unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    // u64 storage keeps the TOKEN_USER header aligned.
    let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: `buf` has at least `needed` writable bytes, suitably aligned.
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call filled a TOKEN_USER at the start of `buf`; its SID points into
    // `buf` and is valid for `GetLengthSid` bytes.
    let sid = unsafe {
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let len = GetLengthSid(user.User.Sid) as usize;
        std::slice::from_raw_parts(user.User.Sid as *const u8, len).to_vec()
    };
    Ok(sid)
}

fn current_user_sid() -> io::Result<Vec<u8>> {
    // SAFETY: the pseudo handle of the current process needs no closing.
    token_user_sid(unsafe { GetCurrentProcess() })
}

fn process_user_sid(pid: u32) -> io::Result<Vec<u8>> {
    // SAFETY: plain call; a null result is checked.
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = Owned(process);
    token_user_sid(process.0)
}

/// The current user's SID in string form (`S-1-5-21-…`).
pub fn current_user_sid_string() -> io::Result<String> {
    let mut sid = current_user_sid()?;
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` holds a valid SID; the call allocates `text`, freed below.
    if unsafe { ConvertSidToStringSidW(sid.as_mut_ptr().cast(), &mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `text` is a NUL-terminated UTF-16 string from LocalAlloc.
    let out = unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        out
    };
    Ok(out)
}

/// A self-relative security descriptor that grants the current user alone (protected
/// DACL, nothing inherited), kept alive for as long as objects are created with it.
pub(crate) struct OwnerOnly {
    descriptor: PSECURITY_DESCRIPTOR,
}

// SAFETY: the descriptor is immutable after creation and freed once, on drop.
unsafe impl Send for OwnerOnly {}
unsafe impl Sync for OwnerOnly {}

/// Owner and only ACE: the current user. The owner is explicit because an elevated
/// administrator's objects are otherwise owned by Administrators, and .NET clients
/// using `PipeOptions.CurrentUserOnly` require the pipe's owner to be the user.
fn owner_only_sddl() -> io::Result<String> {
    let sid = current_user_sid_string()?;
    Ok(format!("O:{sid}D:P(A;;FA;;;{sid})"))
}

impl OwnerOnly {
    pub(crate) fn new() -> io::Result<Self> {
        let sddl = owner_only_sddl()?;
        let sddl = wide(OsStr::new(&sddl));
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; the call allocates `descriptor`.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { descriptor })
    }

    pub(crate) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor,
            bInheritHandle: 0,
        }
    }
}

/// Replaces the DACL of `path` with the owner-only one, protected from inheritance.
pub fn make_private(path: &Path) -> io::Result<()> {
    let security = OwnerOnly::new()?;
    let mut present = 0;
    let mut defaulted = 0;
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: a valid descriptor from OwnerOnly; `dacl` points into it and stays valid
    // while `security` lives.
    if unsafe {
        GetSecurityDescriptorDacl(security.descriptor, &mut present, &mut dacl, &mut defaulted)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let name = wide(path.as_os_str());
    // SAFETY: NUL-terminated name; a DACL owned by `security`, alive for the call.
    let rc = unsafe {
        SetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            dacl,
            std::ptr::null(),
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    Ok(())
}

/// True when the DACL of `path` is exactly the one [`make_private`] sets. Both are
/// compared as the system writes them back as SDDL, which spells well-known SIDs
/// with an alias (`SY` for SYSTEM) and may add control flags (`PAI`).
pub fn is_private(path: &Path) -> io::Result<bool> {
    let name = wide(path.as_os_str());
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: NUL-terminated name; the call allocates `descriptor`, freed below.
    let rc = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }
    let actual = dacl_sddl(descriptor);
    // SAFETY: allocated by GetNamedSecurityInfoW.
    unsafe { LocalFree(descriptor) };
    let expected = dacl_sddl(OwnerOnly::new()?.descriptor)?;
    let split = |sddl: &str| -> Option<(bool, String)> {
        let rest = sddl.strip_prefix("D:")?;
        let (flags, aces) = rest.split_at(rest.find('(').unwrap_or(rest.len()));
        Some((flags.contains('P'), aces.to_string()))
    };
    Ok(match (split(&actual?), split(&expected)) {
        (Some((true, actual)), Some((_, expected))) => actual == expected,
        _ => false,
    })
}

/// The DACL part of `descriptor` as SDDL (`D:…`).
fn dacl_sddl(descriptor: PSECURITY_DESCRIPTOR) -> io::Result<String> {
    let mut text: *mut u16 = std::ptr::null_mut();
    // SAFETY: a valid descriptor; the call allocates `text`, freed below.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a NUL-terminated UTF-16 string from LocalAlloc, freed here.
    Ok(unsafe {
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        out
    })
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
        unsafe { LocalFree(self.descriptor) };
    }
}

pub struct Listener {
    name: std::ffi::OsString,
    security: OwnerOnly,
    me: Vec<u8>,
    next: NamedPipeServer,
}

impl Listener {
    pub fn bind(endpoint: &Path) -> io::Result<Self> {
        let name = endpoint.as_os_str().to_os_string();
        let security = OwnerOnly::new()?;
        let me = current_user_sid()?;
        let next = create(&name, &security, true).map_err(|error| {
            // FILE_FLAG_FIRST_PIPE_INSTANCE: someone already serves this name.
            if error.raw_os_error() == Some(5) {
                io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} is already in use", endpoint.display()),
                )
            } else {
                error
            }
        })?;
        Ok(Self {
            name,
            security,
            me,
            next,
        })
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        self.next.connect().await?;
        // A fresh instance takes the next client before this one is handed out.
        let fresh = create(&self.name, &self.security, false)?;
        let connected = std::mem::replace(&mut self.next, fresh);
        let mut pid = 0u32;
        // SAFETY: a connected server handle; `pid` is written on success.
        let known =
            unsafe { GetNamedPipeClientProcessId(connected.as_raw_handle() as HANDLE, &mut pid) }
                != 0;
        let peer = match known.then(|| process_user_sid(pid)) {
            Some(Ok(sid)) if sid == self.me => Peer::SameUser,
            Some(Ok(_)) => Peer::OtherUser(format!("pid {pid}")),
            // The DACL admits only this user; an unreadable client (an elevated one,
            // or one already gone) is still this user.
            _ => Peer::Unknown,
        };
        Ok(Stream::Server(connected, peer))
    }
}

fn create(name: &OsStr, security: &OwnerOnly, first: bool) -> io::Result<NamedPipeServer> {
    let mut attributes = security.attributes();
    // SAFETY: `attributes` points at a valid SECURITY_ATTRIBUTES whose descriptor
    // outlives the call.
    unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .reject_remote_clients(true)
            .max_instances(254)
            .create_with_security_attributes_raw(
                name,
                (&mut attributes as *mut SECURITY_ATTRIBUTES).cast(),
            )
    }
}

pub fn cleanup(_endpoint: &Path) {}

pub async fn connect(endpoint: &Path) -> io::Result<Stream> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let client = loop {
        match ClientOptions::new().open(endpoint) {
            Ok(client) => break client,
            Err(error)
                if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(error),
        }
    };
    // Refuse a pipe that another account created first under our name.
    let mut pid = 0u32;
    // SAFETY: a connected client handle; `pid` is written on success.
    if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle() as HANDLE, &mut pid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let theirs = process_user_sid(pid).map_err(|error| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "cannot check who serves {} (pid {pid}): {error}",
                endpoint.display()
            ),
        )
    })?;
    if theirs != current_user_sid()? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is served by another user's process (pid {pid})",
                endpoint.display()
            ),
        ));
    }
    Ok(Stream::Client(client))
}

pub fn endpoint_exists(endpoint: &Path) -> bool {
    // Listing the pipe file system takes no instance, unlike opening the pipe.
    let Some(name) = endpoint
        .file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase())
    else {
        return false;
    };
    std::fs::read_dir(r"\\.\pipe\").is_ok_and(|dir| {
        dir.flatten()
            .any(|entry| entry.file_name().to_string_lossy().to_ascii_lowercase() == name)
    })
}

/// The named event a console-less daemon waits on to stop (`Paths::stop_event`).
/// Manual reset, owner-only DACL.
pub struct StopSignal {
    event: std::sync::Arc<Owned>,
}

impl StopSignal {
    pub fn create(name: &str) -> io::Result<Self> {
        let security = OwnerOnly::new()?;
        let attributes = security.attributes();
        let name = wide(OsStr::new(name));
        // SAFETY: valid attributes and a NUL-terminated name.
        let event = unsafe { CreateEventW(&attributes, 1, 0, name.as_ptr()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event = Owned(event);
        // SAFETY: reads the thread's last error, set by CreateEventW.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // Left behind by a daemon that is still shutting down: start unsignalled.
            // SAFETY: an open event handle.
            unsafe { ResetEvent(event.0) };
        }
        Ok(Self {
            event: std::sync::Arc::new(event),
        })
    }

    /// Resolves once someone calls [`request_stop`] on this name. Waits on a plain
    /// thread, so a pending wait never holds up the runtime's shutdown.
    pub async fn wait(&self) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let event = self.event.clone();
        std::thread::spawn(move || {
            // SAFETY: the Arc keeps the handle open for the whole wait.
            let rc = unsafe { WaitForSingleObject(event.0, INFINITE) };
            if rc == WAIT_OBJECT_0 {
                let _ = tx.send(());
            }
        });
        let _ = rx.await;
    }
}

/// Signals the stop event `name`. `Ok(false)` when no daemon created it.
pub fn request_stop(name: &str) -> io::Result<bool> {
    let name = wide(OsStr::new(name));
    // SAFETY: a NUL-terminated name; a null result is checked.
    let event = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr()) };
    if event.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
            Ok(false)
        } else {
            Err(error)
        };
    }
    let event = Owned(event);
    // SAFETY: an open event handle with EVENT_MODIFY_STATE.
    if unsafe { SetEvent(event.0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_file_is_recognised_and_a_plain_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f");
        std::fs::write(&path, "x").unwrap();
        assert!(!is_private(&path).unwrap());
        make_private(&path).unwrap();
        assert!(is_private(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x");
    }

    /// What .NET's `PipeOptions.CurrentUserOnly` checks on the client side.
    #[tokio::test]
    async fn the_pipe_is_owned_by_the_current_user() {
        use windows_sys::Win32::Security::{
            Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
            EqualSid, OWNER_SECURITY_INFORMATION, PSID,
        };
        let name = format!(r"\\.\pipe\d1vd-test-owner-{}", std::process::id());
        let _listener = Listener::bind(Path::new(&name)).unwrap();
        let client = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&name)
            .unwrap();
        let mut owner: PSID = std::ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: a live pipe handle; the call allocates `descriptor`, freed below.
        let rc = unsafe {
            GetSecurityInfo(
                client.as_raw_handle() as _,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(rc, 0);
        let me = current_user_sid().unwrap();
        // SAFETY: both SIDs are valid for the duration of the call.
        let same = unsafe { EqualSid(owner, me.as_ptr() as PSID) } != 0;
        // SAFETY: allocated by GetSecurityInfo.
        unsafe { LocalFree(descriptor) };
        assert!(same);
    }

    #[test]
    fn the_current_user_has_a_sid() {
        let sid = current_user_sid_string().unwrap();
        assert!(sid.starts_with("S-1-"), "{sid}");
    }

    #[tokio::test]
    async fn a_stop_request_reaches_the_waiter() {
        let name = format!(r"Local\d1vd-stop-test-{}", std::process::id());
        assert!(!request_stop(&name).unwrap());
        let signal = StopSignal::create(&name).unwrap();
        let waiter = tokio::spawn(async move { signal.wait().await });
        assert!(request_stop(&name).unwrap());
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
    }
}
