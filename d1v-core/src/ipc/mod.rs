//! The local transport between the daemon and its clients: a Unix socket, or a named
//! pipe on Windows. Both carry the same newline-delimited JSON-RPC bytes; only the
//! endpoint differs. [`crate::Paths::endpoint`] names it.
//!
//! Only the current user may connect. On Unix the socket is mode 0600 in a 0700
//! directory and the server checks the peer's uid; on Windows the pipe's DACL grants
//! the current user's SID alone, remote clients are rejected, and each side checks
//! that the process at the other end runs as the same user (so a pipe squatted by
//! another account is refused by the client).

use std::{io, path::Path};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as sys;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

#[cfg(windows)]
pub use windows::{StopSignal, current_user_sid_string, is_elevated, request_stop};

/// Owner-only security for files, shared with [`crate::secure`].
#[cfg(windows)]
pub(crate) mod windows_security {
    pub use super::windows::{is_private, make_private};
}

/// The halves of a split [`Stream`]: `tokio::net::unix::Owned{Read,Write}Half` on Unix
/// (exactly what `UnixStream::into_split` gives), `tokio::io::{ReadHalf, WriteHalf}`
/// of the pipe on Windows.
pub use sys::{ReadHalf, WriteHalf};

/// Who is at the other end of an accepted connection (Windows; on Unix the daemon
/// checks the peer's uid itself, see [`Stream::as_unix`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Peer {
    /// The same user as the daemon.
    SameUser,
    /// Someone else, described for the log.
    OtherUser(String),
    /// Could not be identified (an elevated client of an unelevated daemon, or one
    /// already gone). Refused: what cannot be checked is not admitted.
    Unknown,
}

/// One connection, either side.
pub struct Stream(sys::Stream);

impl Stream {
    /// Splits into a read half and a write half that can move to separate tasks.
    pub fn split(self) -> (ReadHalf, WriteHalf) {
        sys::split(self.0)
    }

    /// The Unix socket underneath.
    #[cfg(unix)]
    pub fn as_unix(&self) -> &tokio::net::UnixStream {
        &self.0
    }

    /// Who connected, checked when the connection was accepted (server side).
    #[cfg(windows)]
    pub fn peer(&self) -> Peer {
        self.0.peer()
    }
}

impl std::fmt::Debug for Stream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ipc::Stream")
    }
}

/// The server side. Accepts any number of concurrent clients.
pub struct Listener(sys::Listener);

impl Listener {
    /// Starts listening on `endpoint`. On Unix a stale socket file is replaced; on
    /// Windows the pipe is created as the first instance, so a second daemon on the
    /// same root fails here with `AddrInUse`.
    pub fn bind(endpoint: &Path) -> io::Result<Self> {
        sys::Listener::bind(endpoint).map(Self)
    }

    /// Waits for the next client. The caller decides whether to serve it (the daemon
    /// checks the peer's user).
    pub async fn accept(&mut self) -> io::Result<Stream> {
        self.0.accept().await.map(Stream)
    }

    /// Removes what [`Listener::bind`] left on disk (the Unix socket file). The pipe
    /// goes away by itself when its last handle closes.
    pub fn cleanup(endpoint: &Path) {
        sys::cleanup(endpoint);
    }
}

/// Connects to the daemon at `endpoint`. `NotFound` / `ConnectionRefused` mean no
/// daemon is listening; on Windows a pipe served by another user's process is refused
/// with `PermissionDenied`.
pub async fn connect(endpoint: &Path) -> io::Result<Stream> {
    sys::connect(endpoint).await.map(Stream)
}

/// True when something listens at `endpoint` (without connecting on Windows).
pub fn endpoint_exists(endpoint: &Path) -> bool {
    sys::endpoint_exists(endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn endpoint(dir: &Path) -> std::path::PathBuf {
        crate::Paths::new(dir).endpoint()
    }

    #[tokio::test]
    async fn clients_round_trip_lines_concurrently_and_see_the_same_user() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let mut listener = Listener::bind(&endpoint).unwrap();
        assert!(endpoint_exists(&endpoint));
        let server = tokio::spawn(async move {
            let mut handles = Vec::new();
            for _ in 0..3 {
                let stream = listener.accept().await.unwrap();
                #[cfg(windows)]
                assert_eq!(stream.peer(), Peer::SameUser);
                handles.push(tokio::spawn(async move {
                    let (read, mut write) = stream.split();
                    let mut lines = BufReader::new(read).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        write
                            .write_all(format!("echo {line}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }));
            }
            for handle in handles {
                handle.await.unwrap();
            }
        });
        let mut clients = Vec::new();
        for n in 0..3 {
            let endpoint = endpoint.clone();
            clients.push(tokio::spawn(async move {
                let stream = connect(&endpoint).await.unwrap();
                let (read, mut write) = stream.split();
                let mut lines = BufReader::new(read).lines();
                for i in 0..20 {
                    write
                        .write_all(format!("{n}-{i}\n").as_bytes())
                        .await
                        .unwrap();
                    assert_eq!(
                        lines.next_line().await.unwrap().unwrap(),
                        format!("echo {n}-{i}")
                    );
                }
            }));
        }
        for client in clients {
            client.await.unwrap();
        }
        server.await.unwrap();
        Listener::cleanup(&endpoint);
    }

    #[tokio::test]
    async fn nothing_listening_is_not_found_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        assert!(!endpoint_exists(&endpoint));
        let error = connect(&endpoint).await.unwrap_err();
        assert!(
            matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ),
            "{error:?}"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_second_listener_on_the_same_pipe_fails() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = endpoint(dir.path());
        let _first = Listener::bind(&endpoint).unwrap();
        let error = Listener::bind(&endpoint).err().expect("second bind fails");
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error:?}");
    }
}
