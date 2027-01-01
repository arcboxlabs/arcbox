//! `sync_clock`: synchronise the guest clock (and post-restore entropy) after
//! a boot or restore.

use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use arcbox_vm_driver::Vsock;
use arcbox_vm_proto::exec::{
    CLOCK_SYNC_ENTROPY_LEN, encode_clock_sync, encode_clock_sync_with_entropy,
};
use tracing::info;

use super::{MSG_CLOCK_SYNC, MSG_EXIT, connect_to_agent, read_frame, write_frame};
use crate::agent::ClockSync;
use crate::error::{ComputerError, Result};

const HOST_URANDOM_PATH: &str = "/dev/urandom";

/// Read 32 bytes of cryptographic random entropy from the host OS CSPRNG
/// (`/dev/urandom`). Returns a hard error if `/dev/urandom` cannot be opened
/// or read completely.
pub fn read_host_entropy() -> Result<[u8; CLOCK_SYNC_ENTROPY_LEN]> {
    read_host_entropy_from(Path::new(HOST_URANDOM_PATH))
}

fn read_host_entropy_from(path: &Path) -> Result<[u8; CLOCK_SYNC_ENTROPY_LEN]> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| ComputerError::Vsock(format!("open host CSPRNG {}: {e}", path.display())))?;
    let mut entropy = [0u8; CLOCK_SYNC_ENTROPY_LEN];
    file.read_exact(&mut entropy).map_err(|e| {
        ComputerError::Vsock(format!(
            "read {CLOCK_SYNC_ENTROPY_LEN}B host entropy from {}: {e}",
            path.display()
        ))
    })?;
    Ok(entropy)
}

/// Synchronise the guest clock to the current host time (12-byte frame).
///
/// Sends [`MSG_CLOCK_SYNC`] to the exec channel (vsock port 52) and waits for
/// `MSG_EXIT`. Used by the cold-boot path and readiness probe. `Err` means the
/// round trip itself failed (connect, transport, malformed reply); an agent
/// that answered-but-failed is `Ok(ClockSync::AgentError)` so callers can
/// separate liveness from the clock side effect.
pub async fn sync_clock(vsock: &dyn Vsock) -> Result<ClockSync> {
    sync_clock_inner(vsock, None).await
}

/// Synchronise the guest clock to the current host time and reseed guest
/// kernel entropy using 32 bytes from `/dev/urandom` (44-byte frame, `V-08`).
pub async fn sync_clock_with_entropy(vsock: &dyn Vsock) -> Result<ClockSync> {
    let entropy = read_host_entropy()?;
    sync_clock_inner(vsock, Some(&entropy)).await
}

async fn sync_clock_inner(
    vsock: &dyn Vsock,
    entropy: Option<&[u8; CLOCK_SYNC_ENTROPY_LEN]>,
) -> Result<ClockSync> {
    // Split connect vs frame RTT: on a just-resumed guest these have very
    // different causes (vsock handshake vs guest-side processing), and the
    // CORE-75 settle-window investigation needs them attributable.
    let started = std::time::Instant::now();
    let mut stream = connect_to_agent(vsock).await?;
    let connected = std::time::Instant::now();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| ComputerError::Vsock(format!("system time error: {e}")))?;

    let secs = i64::try_from(now.as_secs())
        .map_err(|e| ComputerError::Vsock(format!("unix timestamp overflow: {e}")))?;
    let nanos = now.subsec_nanos();

    let result = sync_clock_on_stream(&mut stream, secs, nanos, entropy).await;
    info!(
        connect_ms = connected.duration_since(started).as_millis() as u64,
        rpc_ms = connected.elapsed().as_millis() as u64,
        with_entropy = entropy.is_some(),
        "clock sync"
    );
    result
}

/// Send a clock-sync frame and validate the agent response.
///
/// Extracted from [`sync_clock`] so the wire protocol can be tested with
/// `tokio::io::duplex` without needing a real vsock connection.
async fn sync_clock_on_stream<S: tokio::io::AsyncReadExt + tokio::io::AsyncWriteExt + Unpin>(
    stream: &mut S,
    secs: i64,
    nanos: u32,
    entropy: Option<&[u8; CLOCK_SYNC_ENTROPY_LEN]>,
) -> Result<ClockSync> {
    match entropy {
        Some(seed) => {
            let payload = encode_clock_sync_with_entropy(secs, nanos, seed);
            write_frame(stream, MSG_CLOCK_SYNC, &payload).await
        }
        None => {
            let payload = encode_clock_sync(secs, nanos);
            write_frame(stream, MSG_CLOCK_SYNC, &payload).await
        }
    }
    .map_err(|e| ComputerError::Vsock(format!("write MSG_CLOCK_SYNC: {e}")))?;

    let (msg_type, payload) = tokio::time::timeout(Duration::from_secs(5), read_frame(stream))
        .await
        .map_err(|_| ComputerError::Vsock("clock sync: timed out waiting for response".into()))?
        .map_err(|e| ComputerError::Vsock(format!("read clock sync response: {e}")))?;

    if msg_type != MSG_EXIT {
        return Err(ComputerError::Vsock(format!(
            "clock sync: unexpected response type 0x{msg_type:02x}"
        )));
    }
    if payload.len() < 4 {
        return Err(ComputerError::Vsock(format!(
            "clock sync: payload too short ({} bytes, expected 4)",
            payload.len()
        )));
    }
    let code = i32::from_le_bytes(payload[..4].try_into().unwrap());
    if code != 0 {
        return Ok(ClockSync::AgentError(code));
    }
    Ok(ClockSync::Synced)
}

#[cfg(test)]
mod tests {
    use arcbox_vm_proto::exec::{CLOCK_SYNC_WITH_ENTROPY_LEN, decode_clock_sync};

    use super::super::MSG_STDOUT;
    use super::*;

    /// Simulate a successful 12-byte clock sync exchange.
    #[tokio::test]
    async fn test_sync_clock_success() {
        let (mut agent, mut host) = tokio::io::duplex(256);

        let agent_handle = tokio::spawn(async move {
            let (ty, payload) = read_frame(&mut agent).await.unwrap();
            assert_eq!(ty, MSG_CLOCK_SYNC);
            assert_eq!(payload.len(), 12);

            let secs = i64::from_le_bytes(payload[..8].try_into().unwrap());
            let nanos = u32::from_le_bytes(payload[8..12].try_into().unwrap());
            assert_eq!(secs, 1_700_000_000);
            assert_eq!(nanos, 123_456_789);

            write_frame(&mut agent, MSG_EXIT, &0i32.to_le_bytes())
                .await
                .unwrap();
        });

        let result = sync_clock_on_stream(&mut host, 1_700_000_000, 123_456_789, None).await;
        assert_eq!(result.unwrap(), ClockSync::Synced);
        agent_handle.await.unwrap();
    }

    /// Restore clock sync sends the 44-byte payload carrying 32B host entropy.
    #[tokio::test]
    async fn test_sync_clock_with_entropy_encodes_44_byte_frame() {
        let (mut agent, mut host) = tokio::io::duplex(256);
        let seed = read_host_entropy().expect("/dev/urandom must yield 32 bytes");
        assert!(seed.iter().any(|&b| b != 0));

        let agent_handle = tokio::spawn(async move {
            let (ty, payload) = read_frame(&mut agent).await.unwrap();
            assert_eq!(ty, MSG_CLOCK_SYNC);
            assert_eq!(payload.len(), CLOCK_SYNC_WITH_ENTROPY_LEN);
            let decoded = decode_clock_sync(&payload).unwrap();
            assert_eq!(decoded.secs, 1_700_000_000);
            assert_eq!(decoded.nanos, 42);
            assert_eq!(decoded.entropy, Some(seed));

            write_frame(&mut agent, MSG_EXIT, &0i32.to_le_bytes())
                .await
                .unwrap();
        });

        let result = sync_clock_on_stream(&mut host, 1_700_000_000, 42, Some(&seed)).await;
        assert_eq!(result.unwrap(), ClockSync::Synced);
        agent_handle.await.unwrap();
    }

    #[test]
    fn test_read_host_entropy_fails_hard_on_missing_or_short_source() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read_host_entropy_from(&dir.path().join("missing")).is_err());

        let short = dir.path().join("short-urandom");
        std::fs::write(&short, [0xAA; 16]).unwrap();
        assert!(read_host_entropy_from(&short).is_err());
    }

    /// Agent answers with a non-zero exit code: liveness proven, clock not
    /// set — `Ok(AgentError)`, not `Err`, so the boot gate can pass on it,
    /// whereas restore converts `AgentError` into a hard restore failure.
    #[tokio::test]
    async fn test_sync_clock_agent_error() {
        let (mut agent, mut host) = tokio::io::duplex(256);

        let agent_handle = tokio::spawn(async move {
            let _ = read_frame(&mut agent).await.unwrap();
            write_frame(&mut agent, MSG_EXIT, &(-1i32).to_le_bytes())
                .await
                .unwrap();
        });

        let result = sync_clock_on_stream(&mut host, 1_700_000_000, 0, None).await;
        assert_eq!(result.unwrap(), ClockSync::AgentError(-1));
        agent_handle.await.unwrap();
    }

    /// Agent returns a short payload (< 4 bytes).
    #[tokio::test]
    async fn test_sync_clock_short_payload() {
        let (mut agent, mut host) = tokio::io::duplex(256);

        let agent_handle = tokio::spawn(async move {
            let _ = read_frame(&mut agent).await.unwrap();
            write_frame(&mut agent, MSG_EXIT, &[0u8; 2]).await.unwrap();
        });

        let result = sync_clock_on_stream(&mut host, 1_700_000_000, 0, None).await;
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("too short"), "unexpected error: {msg}");
        agent_handle.await.unwrap();
    }

    /// Agent responds with an unexpected frame type.
    #[tokio::test]
    async fn test_sync_clock_unexpected_frame() {
        let (mut agent, mut host) = tokio::io::duplex(256);

        let agent_handle = tokio::spawn(async move {
            let _ = read_frame(&mut agent).await.unwrap();
            write_frame(&mut agent, MSG_STDOUT, b"oops").await.unwrap();
        });

        let result = sync_clock_on_stream(&mut host, 1_700_000_000, 0, None).await;
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("unexpected response type"),
            "unexpected error: {msg}"
        );
        agent_handle.await.unwrap();
    }
}
