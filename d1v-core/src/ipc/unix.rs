//! Unix socket transport. The bind is the daemon's former `server::bind`, moved here
//! unchanged; the peer-uid check stays in the daemon.

use std::{io, os::unix::fs::PermissionsExt, path::Path};

use tokio::net::{UnixListener, UnixStream};

pub type Stream = UnixStream;
pub type ReadHalf = tokio::net::unix::OwnedReadHalf;
pub type WriteHalf = tokio::net::unix::OwnedWriteHalf;

pub fn split(stream: Stream) -> (ReadHalf, WriteHalf) {
    stream.into_split()
}

pub struct Listener(UnixListener);

impl Listener {
    /// Binds the socket with mode 0600, replacing a stale file from a previous run.
    pub fn bind(path: &Path) -> io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self(listener))
    }

    pub async fn accept(&mut self) -> io::Result<Stream> {
        let (stream, _) = self.0.accept().await?;
        Ok(stream)
    }
}

pub fn cleanup(path: &Path) {
    let _ = std::fs::remove_file(path);
}

pub async fn connect(path: &Path) -> io::Result<Stream> {
    UnixStream::connect(path).await
}

pub fn endpoint_exists(path: &Path) -> bool {
    path.exists()
}
