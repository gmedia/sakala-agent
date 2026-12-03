//! The hold handler: HTTP/1.1 on a unix socket, answering every request with
//! 204 once its hold ends. Only Caddy connects to it, through the routes
//! file; it is not a TCP port.

use std::{
    convert::Infallible,
    io,
    os::unix::fs::{FileTypeExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

use http_body_util::Empty;
use hyper::{
    Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::HOST,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use tokio::{net::UnixListener, sync::watch};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::{debug, info, warn};

use super::{
    HoldIndex,
    registry::{HoldBackend, Registry},
};

/// Mode of the socket file: Caddy runs as another user and must connect.
/// The directory around it (`RuntimeDirectoryMode=0755`) keeps anyone from
/// replacing it.
pub const SOCKET_MODE: u32 = 0o666;
/// How long a stop waits for released holds to be answered.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);
/// Pause after a failed accept, such as running out of file descriptors, so
/// the loop does not spin and flood the log while the condition lasts.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(100);

/// A bound socket, ready to serve.
pub struct HoldListener {
    listener: UnixListener,
    path: PathBuf,
}

impl HoldListener {
    /// Removes a socket left by an earlier run, binds, and opens the socket
    /// to every user. Refuses to remove anything at `path` that is not a
    /// socket.
    pub fn bind(path: &Path) -> io::Result<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(path)?,
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
        Ok(Self {
            listener,
            path: path.to_path_buf(),
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Serves until `shutdown` is cancelled, then answers the holds the
    /// registry released, closes idle connections, and removes the socket.
    /// The registry must use the same `shutdown`.
    pub async fn serve<B: HoldBackend>(
        self,
        registry: Registry<B>,
        index: watch::Receiver<HoldIndex>,
        shutdown: CancellationToken,
    ) {
        let connections = TaskTracker::new();
        info!(socket = %self.path.display(), "hold handler listening");
        loop {
            let stream = tokio::select! {
                () = shutdown.cancelled() => break,
                accepted = self.listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        warn!(error = %error, "hold handler could not accept a connection");
                        tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                        continue;
                    }
                },
            };
            let registry = registry.clone();
            let index = index.clone();
            let shutdown = shutdown.clone();
            connections.spawn(async move {
                let service = service_fn(move |request| {
                    let registry = registry.clone();
                    let index = index.clone();
                    async move { Ok::<_, Infallible>(handle(&registry, &index, &request).await) }
                });
                let connection =
                    http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                tokio::pin!(connection);
                tokio::select! {
                    result = connection.as_mut() => {
                        match result {
                            Ok(()) => {}
                            // Caddy hung up during a hold; the hold logged
                            // itself as cancelled.
                            Err(error) if error.is_incomplete_message() => {
                                debug!(error = %error, "hold connection closed by Caddy");
                            }
                            Err(error) => warn!(error = %error, "hold connection failed"),
                        }
                    }
                    () = shutdown.cancelled() => {
                        connection.as_mut().graceful_shutdown();
                        let _ = connection.await;
                    }
                }
            });
        }
        connections.close();
        if tokio::time::timeout(SHUTDOWN_GRACE, connections.wait())
            .await
            .is_err()
        {
            warn!("hold connections still open at shutdown");
        }
        if let Err(error) = std::fs::remove_file(&self.path) {
            warn!(error = %error, socket = %self.path.display(), "hold socket not removed");
        }
        info!("hold handler stopped");
    }
}

async fn handle<B: HoldBackend>(
    registry: &Registry<B>,
    index: &watch::Receiver<HoldIndex>,
    request: &Request<Incoming>,
) -> Response<Empty<Bytes>> {
    let host = request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    // A snapshot of the served table, so a sync in the meantime does not
    // hold a lock for the whole hold.
    let index = index.borrow().clone();
    registry.hold(host, index.get(host)).await;
    let mut response = Response::new(Empty::new());
    *response.status_mut() = StatusCode::NO_CONTENT;
    response
}
