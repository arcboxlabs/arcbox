//! tarpc server: accept loop, launchd integration, idle shutdown.

pub mod fs_root;
mod handler;
mod launchd;
mod mutations;
mod peer_auth;

#[cfg(test)]
mod lease_tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::Poll;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use futures::prelude::*;
use tarpc::server::{BaseChannel, Channel};
use tarpc::tokio_serde::formats::Json;
use tokio::task::JoinSet;

use arcbox_helper::HelperService as _;
use handler::HelperServer;

pub use mutations::dns::maintenance::{check_resolvers, prepare_install};

/// Exit after this many seconds with zero active connections.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Check interval for the idle watchdog.
const IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// Tracks active connections for idle-exit decisions.
struct ConnectionTracker {
    active: AtomicU32,
}

impl ConnectionTracker {
    fn new() -> Self {
        Self {
            active: AtomicU32::new(0),
        }
    }

    fn connect(&self) {
        self.active.fetch_add(1, Ordering::Relaxed);
    }

    fn disconnect(&self) {
        self.active.fetch_sub(1, Ordering::Relaxed);
    }

    fn is_idle(&self) -> bool {
        self.active.load(Ordering::Relaxed) == 0
    }
}

/// Watches for idle timeout and signals shutdown so the log guard can
/// flush before the process exits. launchd will re-launch on next connect.
async fn idle_watchdog(tracker: Arc<ConnectionTracker>, shutdown: CancellationToken) {
    let mut idle_since: Option<tokio::time::Instant> = None;

    loop {
        tokio::time::sleep(IDLE_CHECK_INTERVAL).await;

        if tracker.is_idle() {
            let start = *idle_since.get_or_insert_with(tokio::time::Instant::now);
            if start.elapsed() >= IDLE_TIMEOUT {
                tracing::info!("idle timeout, shutting down");
                shutdown.cancel();
                return;
            }
        } else {
            idle_since = None;
        }
    }
}

/// Accept loop: dispatches incoming connections to the tarpc handler and
/// tracks connection count for idle-exit.
async fn accept_loop(
    listener: tokio::net::UnixListener,
    tracker: Arc<ConnectionTracker>,
    shutdown: CancellationToken,
) -> Result<(), arcbox_helper::HelperError> {
    let resolvers = Arc::new(mutations::dns::ResolverStore::new(fs_root::resolve(
        mutations::dns::RESOLVER_DIR,
    )));
    resolvers.recover()?;

    loop {
        let conn = tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((conn, _addr)) => conn,
                    Err(e) => {
                        tracing::warn!("accept error: {e}");
                        continue;
                    }
                }
            }
            () = shutdown.cancelled() => {
                return Ok(());
            }
        };

        let Some(peer) = peer_auth::verify(&conn) else {
            continue;
        };

        tracker.connect();
        let tracker_clone = Arc::clone(&tracker);
        let server = HelperServer::new(peer, Arc::clone(&resolvers));

        tokio::spawn(async move {
            if let Err(error) = serve_connection(conn, server).await {
                tracing::error!(%error, "helper connection cleanup failed");
            }
            tracker_clone.disconnect();
        });
    }
}

async fn serve_connection(
    conn: tokio::net::UnixStream,
    server: HelperServer,
) -> Result<(), arcbox_helper::HelperError> {
    let codec = tarpc::tokio_util::codec::length_delimited::LengthDelimitedCodec::builder();
    let transport = tarpc::serde_transport::new(codec.new_framed(conn), Json::default());
    let mut in_flight = JoinSet::new();
    {
        let mut requests = Box::pin(BaseChannel::with_defaults(transport.fuse()).requests());
        loop {
            let request = futures::future::poll_fn(|cx| {
                let next = requests.as_mut().poll_next(cx);
                // tarpc can remain pending after EOF while an unchanged watch is in flight.
                if requests.channel().get_ref().is_done()
                    || matches!(&next, Poll::Ready(Some(Err(_))))
                {
                    server.retire();
                }
                next
            })
            .await;
            match request {
                Some(Ok(request)) => {
                    in_flight.spawn(request.execute(server.clone().serve()));
                }
                Some(Err(error)) => {
                    tracing::warn!(%error, "helper request stream failed");
                    break;
                }
                None => break,
            }
        }
    }
    finish_connection(server, in_flight).await
}

async fn finish_connection(
    server: HelperServer,
    mut in_flight: JoinSet<()>,
) -> Result<(), arcbox_helper::HelperError> {
    server.retire();
    // Drain accepted mutations before lease release and the idle-watchdog decrement.
    let mut errors = Vec::new();
    while let Some(result) = in_flight.join_next().await {
        if let Err(error) = result {
            errors.push(format!("request task failed: {error}"));
        }
    }
    if let Err(error) = server.release() {
        errors.push(format!("resolver lease cleanup failed: {error}"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(arcbox_helper::HelperError::other(errors.join("; ")))
    }
}

/// Starts the tarpc server.
///
/// Uses launchd socket activation if available, otherwise falls back to
/// binding its own socket (for development).
pub async fn run(idle_exit: bool) -> Result<(), Box<dyn std::error::Error>> {
    let listener = if let Some(l) = launchd::listener() {
        tracing::info!("using launchd socket activation");
        l
    } else {
        let path = arcbox_helper::socket_path();
        // SAFETY: geteuid has no arguments or failure modes.
        let euid = unsafe { libc::geteuid() };
        let l = bind_manual_listener(std::path::Path::new(&path), euid)?;
        tracing::info!("listening on {path} (manual mode)");
        l
    };

    let tracker = Arc::new(ConnectionTracker::new());
    let shutdown = CancellationToken::new();
    if idle_exit {
        tracing::info!("idle-exit enabled ({}s timeout)", IDLE_TIMEOUT.as_secs());
        tokio::spawn(idle_watchdog(Arc::clone(&tracker), shutdown.clone()));
    }
    accept_loop(listener, tracker, shutdown).await?;

    Ok(())
}

/// Binds the manual-mode Unix socket with restricted parent/socket permissions.
///
/// When running as root (`euid == 0`), socket mode `0o666` matches the
/// production launchd plist (`SockPathMode` 438) so non-root ArcBox clients can
/// connect and pass `peer_auth::verify`. When running unprivileged (`euid != 0`,
/// e.g. local dev / E2E tests), the socket is restricted to `0o600` (and any
/// newly created parent directory to `0o700`) so other local users cannot connect.
fn bind_manual_listener(
    path: &std::path::Path,
    euid: u32,
) -> Result<tokio::net::UnixListener, arcbox_helper::HelperError> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        if !parent.exists() {
            std::fs::create_dir_all(parent)
                .map_err(|e| arcbox_helper::HelperError::io("create_dir", parent, e))?;
            let dir_mode = if euid == 0 { 0o755 } else { 0o700 };
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(dir_mode))
                .map_err(|e| arcbox_helper::HelperError::io("chmod", parent, e))?;
        }
        let parent_meta = std::fs::metadata(parent)
            .map_err(|e| arcbox_helper::HelperError::io("stat", parent, e))?;
        // Reject world-writable parent directories without sticky bit.
        if parent_meta.mode() & 0o002 != 0 && parent_meta.mode() & 0o1000 == 0 {
            return Err(arcbox_helper::HelperError::validation(format!(
                "refusing to bind helper socket in world-writable non-sticky directory '{}'",
                parent.display()
            )));
        }
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.file_type().is_socket() {
                return Err(arcbox_helper::HelperError::validation(format!(
                    "refusing to unlink non-socket path '{}'",
                    path.display()
                )));
            }
            std::fs::remove_file(path)
                .map_err(|e| arcbox_helper::HelperError::io("remove", path, e))?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(arcbox_helper::HelperError::io("stat", path, e)),
    }

    let sock_mode = if euid == 0 { 0o666 } else { 0o600 };
    let listener = tokio::net::UnixListener::bind(path)
        .map_err(|e| arcbox_helper::HelperError::io("bind", path, e))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(sock_mode))
        .map_err(|e| arcbox_helper::HelperError::io("chmod", path, e))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::bind_manual_listener;

    #[tokio::test]
    async fn manual_listener_restricts_unprivileged_socket_and_parent_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let nested_parent = dir.path().join("run");
        let sock = nested_parent.join("helper.sock");
        // SAFETY: geteuid has no preconditions.
        let uid = unsafe { libc::geteuid() };

        let listener = bind_manual_listener(&sock, uid).unwrap();
        assert_eq!(
            std::fs::metadata(&nested_parent)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::symlink_metadata(&sock)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Re-binding replaces an existing socket cleanly.
        drop(listener);
        let _rebound = bind_manual_listener(&sock, uid).unwrap();

        // Refuses to delete a regular file occupying the socket path.
        let regular = dir.path().join("not-a-socket");
        std::fs::write(&regular, b"keep").unwrap();
        assert!(bind_manual_listener(&regular, uid).is_err());
        assert_eq!(std::fs::read(&regular).unwrap(), b"keep");
    }
}
