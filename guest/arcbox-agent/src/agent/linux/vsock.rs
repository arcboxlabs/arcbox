//! vsock listener helpers shared by the Agent and the API proxies.

use std::time::Duration;

use anyhow::Result;
use tokio_vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VsockAddr, VsockListener, VsockStream};

/// True only when `cid` identifies the hypervisor host (`VMADDR_CID_HOST == 2`).
pub const fn is_host_cid(cid: u32) -> bool {
    cid == VMADDR_CID_HOST
}

trait HostAccept {
    type Stream;
    type Addr;

    fn accept_peer(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<(Self::Stream, Self::Addr)>>;
    fn peer_cid(addr: &Self::Addr) -> u32;
}

impl HostAccept for VsockListener {
    type Stream = VsockStream;
    type Addr = VsockAddr;

    fn accept_peer(
        &mut self,
    ) -> impl std::future::Future<Output = std::io::Result<(Self::Stream, Self::Addr)>> {
        self.accept()
    }

    fn peer_cid(addr: &Self::Addr) -> u32 {
        addr.cid()
    }
}

/// Accept the next vsock connection originating from the host (`CID == 2`).
///
/// Any connection from a non-host peer (e.g. `VMADDR_CID_LOCAL == 1` via
/// `vsock_loopback` from an unprivileged guest user or container) is logged and
/// closed immediately before any framing or proxy work begins.
pub async fn accept_host_only(
    listener: &mut VsockListener,
    component: &str,
) -> std::io::Result<(VsockStream, VsockAddr)> {
    accept_host_only_from(listener, component).await
}

async fn accept_host_only_from<L: HostAccept>(
    listener: &mut L,
    component: &str,
) -> std::io::Result<(L::Stream, L::Addr)> {
    loop {
        let (stream, peer_addr) = listener.accept_peer().await?;
        let peer_cid = L::peer_cid(&peer_addr);
        if !is_host_cid(peer_cid) {
            tracing::warn!(
                component,
                peer_cid,
                expected_cid = VMADDR_CID_HOST,
                "rejected non-host vsock connection"
            );
            drop(stream);
            continue;
        }
        return Ok((stream, peer_addr));
    }
}

pub(super) async fn bind_vsock_listener_with_retry(
    port: u32,
    component: &str,
) -> Result<VsockListener> {
    const INITIAL_DELAY_MS: u64 = 120;
    const MAX_DELAY_MS: u64 = 2_000;

    let mut delay_ms = INITIAL_DELAY_MS;

    loop {
        let addr = VsockAddr::new(VMADDR_CID_ANY, port);
        match VsockListener::bind(addr) {
            Ok(listener) => {
                tracing::info!(port, component, "vsock listener bound");
                return Ok(listener);
            }
            Err(e) => {
                tracing::warn!(
                    port,
                    component,
                    retry_delay_ms = delay_ms,
                    error = %e,
                    "failed to bind vsock listener, retrying"
                );
            }
        }

        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        delay_ms = (delay_ms * 3 / 2).min(MAX_DELAY_MS);
    }
}

/// True when `err`'s chain contains an `io::Error` whose kind indicates
/// that the peer closed the socket. These are routine during daemon
/// shutdown or retry-driven teardown, not agent-side faults.
pub(super) fn is_peer_closed_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| {
                matches!(
                    io_err.kind(),
                    std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::UnexpectedEof
                )
            })
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_vsock::{VMADDR_CID_ANY, VMADDR_CID_HOST, VMADDR_CID_LOCAL};

    use super::{HostAccept, accept_host_only_from, is_host_cid};

    impl<S> HostAccept for VecDeque<(S, u32)> {
        type Stream = S;
        type Addr = u32;

        fn accept_peer(
            &mut self,
        ) -> impl std::future::Future<Output = std::io::Result<(Self::Stream, Self::Addr)>>
        {
            std::future::ready(self.pop_front().ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "empty test queue")
            }))
        }

        fn peer_cid(addr: &Self::Addr) -> u32 {
            *addr
        }
    }

    #[test]
    fn host_cid_check_accepts_only_cid_two() {
        assert!(is_host_cid(VMADDR_CID_HOST));
        assert!(!is_host_cid(0));
        assert!(!is_host_cid(VMADDR_CID_LOCAL));
        assert!(!is_host_cid(3));
        assert!(!is_host_cid(VMADDR_CID_ANY));
    }

    #[tokio::test]
    async fn accept_host_only_drops_non_host_peers_immediately() {
        let (mut local_client, local_server) = tokio::io::duplex(64);
        let (mut guest_client, guest_server) = tokio::io::duplex(64);
        let (mut host_client, host_server) = tokio::io::duplex(64);

        let mut queue = VecDeque::from([
            (local_server, VMADDR_CID_LOCAL),
            (guest_server, 3_u32),
            (host_server, VMADDR_CID_HOST),
        ]);

        let (mut accepted, accepted_cid) = accept_host_only_from(&mut queue, "test-listener")
            .await
            .expect("host connection accepted");

        assert_eq!(accepted_cid, VMADDR_CID_HOST);

        // Non-host peers must observe immediate EOF with zero bytes read/written.
        let mut buf = [0u8; 8];
        assert_eq!(local_client.read(&mut buf).await.unwrap(), 0);
        assert_eq!(guest_client.read(&mut buf).await.unwrap(), 0);

        // The admitted host stream remains live.
        host_client.write_all(b"ping").await.unwrap();
        assert_eq!(accepted.read(&mut buf).await.unwrap(), 4);
        assert_eq!(&buf[..4], b"ping");
    }
}
