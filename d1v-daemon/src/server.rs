//! The endpoint (a Unix socket, or a named pipe on Windows): one task reading and one
//! writing per connection.

use std::{path::Path, sync::Arc};

use d1v_core::{
    CancellationToken, CoreError,
    ipc::{self, Listener},
};
use d1v_proto::{ErrorCode, Frame, JsonRpc, Response, RpcError};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    sync::OwnedSemaphorePermit,
};

use crate::{
    hub::{Conn, Hub},
    rpc::Rpc,
};

/// Starts listening on `endpoint`: the Unix socket with mode 0600 (replacing a stale
/// file from a previous run), or on Windows a named pipe only this user can open.
pub fn bind(endpoint: &Path) -> std::io::Result<Listener> {
    Listener::bind(endpoint)
}

pub async fn serve(mut listener: Listener, hub: Arc<Hub>, rpc: Arc<Rpc>, stop: CancellationToken) {
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(%error, "accept failed");
                    // A pipe instance that could not be created stays broken: back off
                    // rather than spin.
                    #[cfg(windows)]
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    continue;
                }
            },
            _ = stop.cancelled() => return,
        };
        if !admit(&stream) {
            continue;
        }
        tokio::spawn(connection(stream, hub.clone(), rpc.clone(), stop.clone()));
    }
}

#[cfg(unix)]
fn admit(stream: &ipc::Stream) -> bool {
    match peer_uid(stream.as_unix()) {
        Some(uid) if uid == current_uid() => true,
        Some(uid) => {
            tracing::warn!(uid, "refused a connection from another user");
            false
        }
        // Gone before it could be identified: a client checking that the socket listens.
        None => {
            tracing::debug!("a connection closed before it could be identified");
            false
        }
    }
}

/// The socket is 0600 already; this also covers a root process connecting.
#[cfg(unix)]
fn peer_uid(stream: &tokio::net::UnixStream) -> Option<u32> {
    stream.peer_cred().ok().map(|cred| cred.uid())
}

#[cfg(unix)]
fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// The pipe's DACL admits this user alone; the client's process is checked as well:
/// its user, and an integrity level no lower than the daemon's (and never below
/// medium). A client that cannot be identified is refused too. The only legitimate
/// one is an elevated client of an unelevated daemon (an administrator terminal),
/// whose token the daemon may not read; it can run unelevated instead.
#[cfg(windows)]
fn admit(stream: &ipc::Stream) -> bool {
    match stream.peer() {
        ipc::Peer::OtherUser(who) => {
            tracing::warn!(peer = %who, "refused a connection");
            false
        }
        ipc::Peer::Unknown => {
            tracing::warn!("refused a connection from a client that could not be identified");
            false
        }
        ipc::Peer::SameUser => true,
    }
}

async fn connection(stream: ipc::Stream, hub: Arc<Hub>, rpc: Arc<Rpc>, stop: CancellationToken) {
    let (read, mut write) = stream.split();
    let (conn, mut outgoing) = hub.open();
    let closed = conn.closed.clone();

    let writer = tokio::spawn({
        let closed = closed.clone();
        async move {
            loop {
                let line = tokio::select! {
                    line = outgoing.recv() => line,
                    _ = closed.cancelled() => None,
                };
                let Some(mut line) = line else { break };
                line.push('\n');
                if write.write_all(line.as_bytes()).await.is_err() {
                    closed.cancel();
                    break;
                }
            }
            let _ = write.shutdown().await;
        }
    });

    let mut lines = BufReader::new(read).lines();
    loop {
        let line = tokio::select! {
            line = lines.next_line() => line,
            _ = closed.cancelled() => break,
            _ = stop.cancelled() => break,
        };
        let Ok(Some(line)) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        dispatch(&line, &conn, &rpc, None);
    }

    finish(&conn, &hub, &rpc);
    let _ = writer.await;
}

/// One line a client sent, on the socket or from a paired device. A request runs on its
/// own task, which holds `permit` until it is answered.
pub(crate) fn dispatch(
    line: &str,
    conn: &Arc<Conn>,
    rpc: &Arc<Rpc>,
    permit: Option<OwnedSemaphorePermit>,
) {
    match serde_json::from_str::<Frame>(line) {
        Ok(Frame::Request(request)) => {
            let (conn, rpc) = (conn.clone(), rpc.clone());
            tokio::spawn(async move {
                let _permit = permit;
                let outcome = rpc.handle(&conn, &request.method, request.params).await;
                let (result, error) = match outcome {
                    Ok(value) => (Some(value), None),
                    Err(error) => (None, Some(to_rpc_error(&request.method, &error))),
                };
                conn.send_frame(&Frame::Response(Response {
                    jsonrpc: JsonRpc,
                    id: request.id,
                    result,
                    error,
                }));
            });
        }
        Ok(Frame::Response(response)) => {
            let outcome = match (response.result, response.error) {
                (_, Some(error)) => Err(error),
                (result, None) => Ok(result.unwrap_or_default()),
            };
            conn.resolve(response.id, outcome);
        }
        Ok(Frame::Notification(_)) => {}
        Err(error) => {
            tracing::debug!(%error, "unreadable frame");
        }
    }
}

/// Takes a connection that ended out of the daemon.
pub(crate) fn finish(conn: &Conn, hub: &Hub, rpc: &Rpc) {
    rpc.externals.drop_connection(conn.id);
    hub.close(conn.id);
}

fn to_rpc_error(method: &str, error: &CoreError) -> RpcError {
    let mut rpc_error = RpcError::from(error);
    if let CoreError::NotFound(what) = error
        && what == &format!("method {method}")
    {
        rpc_error.code = ErrorCode::MethodNotFound;
    }
    if let CoreError::Conflict(what) = error
        && (what.starts_with("protocol ") || what == "send hello first")
    {
        rpc_error.code = ErrorCode::VersionMismatch;
    }
    rpc_error
}
