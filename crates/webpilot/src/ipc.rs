//! Unix Domain Socket IPC between CLI (client) and Host (server).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

use crate::protocol::{Command, Request};

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    /// Nothing listens on the socket. Chrome starts the host for the extension and
    /// takes it along when it quits, leaving the socket file behind.
    #[error("Chrome is not running, or its WebPilot extension is not connected")]
    HostNotRunning,
    #[error("connection closed")]
    ConnectionClosed,
    #[error("request outcome unconfirmed: {source}")]
    Unconfirmed { source: Box<IpcError> },
    #[error("timed out")]
    Timeout,
}

pub fn socket_path() -> PathBuf {
    crate::dirs::socket_path()
}

/// How long to wait for the reply to `command`, its own time limit included.
pub fn reply_timeout(command: &Command) -> Duration {
    crate::settings::timeouts().ipc_response + command.time_limit().unwrap_or_default()
}

async fn send_to(
    path: &Path,
    request: &serde_json::Value,
    timeout: Duration,
) -> Result<serde_json::Value, IpcError> {
    let mut dispatched = false;
    let outcome = tokio::time::timeout(timeout, async {
        let stream = UnixStream::connect(path)
            .await
            .map_err(|e| match e.kind() {
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => IpcError::HostNotRunning,
                _ => IpcError::Io(e),
            })?;
        let (reader, mut writer) = stream.into_split();

        let mut payload = serde_json::to_vec(request)?;
        payload.push(b'\n');
        dispatched = true;
        writer.write_all(&payload).await?;
        writer.shutdown().await?;

        // Bound the response read in SIZE as well as the time bound above. An
        // unbounded `read_line` lets a peer that never sends a newline — or
        // streams a giant late-newline body — grow client memory toward OOM; the
        // timeout caps the wait, not the bytes. Mirror the host's inbound request
        // cap (`host.rs`), which already does this for the other direction. The
        // ceiling sits above the 100 MiB an extension can hand the host
        // (`native_messaging::MAX_READ_SIZE`) — the largest a real response can be
        // — so no legitimate reply is rejected. The socket is 0600 (same user), so
        // this is robustness/hygiene, not a trust boundary.
        const MAX_RESPONSE_BYTES: u64 = 128 * 1024 * 1024;
        let mut reader = BufReader::new(reader).take(MAX_RESPONSE_BYTES + 1);
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Err(IpcError::ConnectionClosed);
        }
        if line.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(IpcError::Io(std::io::Error::new(
                ErrorKind::InvalidData,
                format!("host response exceeds the {MAX_RESPONSE_BYTES}-byte limit"),
            )));
        }

        let response = serde_json::from_str(line.trim())?;
        Ok(response)
    })
    .await;
    let error = match outcome {
        Ok(Ok(response)) => return Ok(response),
        Ok(Err(error)) => error,
        Err(_) => IpcError::Timeout,
    };
    if dispatched {
        Err(IpcError::Unconfirmed {
            source: Box::new(error),
        })
    } else {
        Err(error)
    }
}

pub async fn send_request(request: &Request) -> Result<serde_json::Value, IpcError> {
    let timeout = reply_timeout(&request.command);
    send_to(&socket_path(), &serde_json::to_value(request)?, timeout).await
}

/// Bind the IPC server (Host side), replacing the socket an exited host left. The
/// caller holds the lock that makes it the only host to do so.
pub async fn start_server() -> Result<UnixListener, IpcError> {
    let path = socket_path();

    // Ensure parent dir exists with restrictive perms.
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }

    // Clear a stale socket — and ONLY a socket. The path derives from the
    // (env-overridable) runtime root, so unlinking whatever sits there would
    // let a mispointed WEBPILOT_HOME delete a file we do not own.
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            return Err(IpcError::Io(std::io::Error::other(format!(
                "refusing to replace non-socket file at {}",
                path.display()
            ))));
        }
        let _ = std::fs::remove_file(&path);
    }

    let listener = UnixListener::bind(&path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }

    tracing::info!(path = %path.display(), "IPC server listening");
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lost_responses_are_distinct_from_requests_that_never_reach_a_host() {
        let path = std::env::temp_dir().join(format!("webpilot-ipc-{}.sock", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let peer = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
                serde_json::json!({"request": 1})
            );
        });
        let timeout = Duration::from_secs(5);
        let error = send_to(&path, &serde_json::json!({"request": 1}), timeout)
            .await
            .unwrap_err();
        assert!(
            matches!(error, IpcError::Unconfirmed { source } if matches!(*source, IpcError::ConnectionClosed))
        );
        peer.await.unwrap();
        // The host is gone, and with it the listener: first its socket stays behind.
        for _ in 0..2 {
            assert!(matches!(
                send_to(&path, &serde_json::json!({}), timeout).await,
                Err(IpcError::HostNotRunning)
            ));
            let _ = std::fs::remove_file(&path);
        }
    }
}
