//! Exec channel: the guest vsock port the agent serves exec/run sessions
//! and control commands on, plus the readiness dial-out port.
//!
//! ## Frame format
//!
//! Every message (in both directions) is:
//!
//! ```text
//! [u8: msg_type][u32 LE: payload_len][payload_len bytes: payload]
//! ```
//!
//! | Type | Direction   | Payload                                    |
//! |------|-------------|--------------------------------------------|
//! | 0x01 | Host→Agent  | JSON-encoded [`StartCommand`]              |
//! | 0x02 | Host→Agent  | raw stdin bytes                            |
//! | 0x03 | Host→Agent  | `[u16 LE width][u16 LE height]`            |
//! | 0x04 | Host→Agent  | empty — signals stdin EOF                  |
//! | 0x05 | Host→Agent  | `[i64 LE secs][u32 LE nanos]` (12 B) or with `[32 B entropy]` (44 B) — clock sync |
//! | 0x06 | Host→Agent  | JSON `NetReconfigCommand` — re-address eth0 |
//! | 0x07 | Host→Agent  | `[i32 LE signal]` — deliver to workload    |
//! | 0x08 | Host→Agent  | JSON [`WaitPortReq`] — wait for a listener |
//! | 0x10 | Agent→Host  | raw stdout bytes                           |
//! | 0x11 | Agent→Host  | raw stderr bytes                           |
//! | 0x12 | Agent→Host  | `[i32 LE code][i32 LE signal]` (signal 0 = normal exit; old agents send only the 4-byte code). Net-reconfig replies append six `u32 LE` micros. Readers key on payload length. |
//!
//! Agents ignore frame types they do not know, so a new host→agent opcode
//! is a silent no-op against an agent from before it.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// Host-side port the guest agent dials once it is fully serving.
///
/// Firecracker hybrid vsock forwards a guest-initiated connect to host port
/// `P` onto the host Unix socket at `{uds_path}_{P}`, so a pre-bound
/// listener's `accept()` IS the "vm-agent is up" event — no connect
/// polling involved.
pub const READY_PORT: u32 = 51;

/// Guest-side vsock port the agent listens on (exec channel).
pub const AGENT_PORT: u32 = 52;

/// Start a session. Payload: JSON [`StartCommand`].
pub const MSG_START: u8 = 0x01;
/// Raw stdin bytes for the session's process.
pub const MSG_STDIN: u8 = 0x02;
/// Resize the session's pseudo-TTY. Payload: `[u16 LE width][u16 LE height]`.
pub const MSG_RESIZE: u8 = 0x03;
/// Signal EOF on the process's stdin. Empty payload.
pub const MSG_EOF: u8 = 0x04;
/// Synchronise the guest clock to the host and optionally reseed guest entropy.
///
/// Sent after snapshot restore and as the cold-boot agent-readiness gate.
/// Payload: `[i64 LE unix_seconds][u32 LE nanos]` ([`CLOCK_SYNC_LEN`] = 12
/// bytes) or `[i64 LE unix_seconds][u32 LE nanos][32 bytes entropy]`
/// ([`CLOCK_SYNC_WITH_ENTROPY_LEN`] = 44 bytes).
pub const MSG_CLOCK_SYNC: u8 = 0x05;

/// Byte length of the base [`MSG_CLOCK_SYNC`] timestamp payload
/// (`[i64 LE unix_seconds][u32 LE nanos]`).
pub const CLOCK_SYNC_LEN: usize = 12;
/// Byte length of the optional host OS entropy suffix appended to
/// [`MSG_CLOCK_SYNC`] on snapshot restore.
pub const CLOCK_SYNC_ENTROPY_LEN: usize = 32;
/// Byte length of a [`MSG_CLOCK_SYNC`] payload carrying both the timestamp
/// and host entropy (`CLOCK_SYNC_LEN + CLOCK_SYNC_ENTROPY_LEN`).
pub const CLOCK_SYNC_WITH_ENTROPY_LEN: usize = CLOCK_SYNC_LEN + CLOCK_SYNC_ENTROPY_LEN;
/// Re-address the guest network after a fresh-network snapshot restore.
/// Payload: JSON [`NetReconfigCommand`](crate::boot::NetReconfigCommand).
pub const MSG_NET_RECONFIG: u8 = 0x06;
/// Deliver a POSIX signal to the workload's process group.
/// Payload: `[i32 LE signal]` (4 bytes).
pub const MSG_SIGNAL: u8 = 0x07;
/// Wait until the guest's TCP listen table has a listener on a port.
/// Payload: JSON [`WaitPortReq`]; answered with [`MSG_EXIT`] carrying `0`
/// (listening) or `1` (deadline elapsed).
pub const MSG_WAIT_PORT: u8 = 0x08;

/// Raw stdout bytes from the session's process (the merged PTY stream for
/// `tty` sessions).
pub const MSG_STDOUT: u8 = 0x10;
/// Raw stderr bytes from the session's process (never sent for `tty`
/// sessions).
pub const MSG_STDERR: u8 = 0x11;
/// The process terminated, or a control command completed.
/// Payload: `[i32 LE code][i32 LE signal]`; see the module table for the
/// legacy 4-byte form and the net-reconfig timing suffix.
pub const MSG_EXIT: u8 = 0x12;

/// Maximum allowed frame payload size (16 MiB) on every channel.
pub const MAX_FRAME_SIZE: usize = 16 * 1024 * 1024;

/// Parameters forwarded to the guest agent as the session-start frame.
///
/// The host always serializes every field; the defaults exist for the
/// decoder, so an agent reads a start frame from any host generation.
#[derive(Debug, Serialize, Deserialize)]
pub struct StartCommand {
    /// Program and arguments (`argv`), never empty.
    pub cmd: Vec<String>,
    /// Environment for the process, replacing the agent's own.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Working directory; empty leaves the agent's own cwd in place.
    #[serde(default)]
    pub working_dir: String,
    /// Docker-style user spec (`uid`, `uid:gid`, `name`, `name:group`)
    /// resolved against the sandbox rootfs; empty runs as the agent's own
    /// user (root inside the microVM).
    #[serde(default)]
    pub user: String,
    /// Allocate a pseudo-TTY and merge stdout/stderr into it.
    #[serde(default)]
    pub tty: bool,
    /// Initial PTY width in columns.
    #[serde(default = "default_tty_width")]
    pub tty_width: u16,
    /// Initial PTY height in rows.
    #[serde(default = "default_tty_height")]
    pub tty_height: u16,
    /// Kill the process after this many seconds; `0` means no timeout.
    #[serde(default)]
    pub timeout_seconds: u32,
}

const fn default_tty_width() -> u16 {
    80
}

const fn default_tty_height() -> u16 {
    24
}

/// [`MSG_WAIT_PORT`] payload.
#[derive(Debug, Serialize, Deserialize)]
pub struct WaitPortReq {
    /// TCP port a workload is expected to listen on.
    pub port: u16,
    /// Give up after this long (0 = check once and answer immediately).
    pub timeout_ms: u64,
}

/// Decoded [`MSG_CLOCK_SYNC`] frame payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockSyncPayload {
    /// Host wall-clock time in Unix seconds.
    pub secs: i64,
    /// Sub-second nanosecond part (`0..1_000_000_000`).
    pub nanos: u32,
    /// Optional 32 bytes of fresh host OS entropy to mix into and reseed
    /// the guest kernel CSPRNG after snapshot restore.
    pub entropy: Option<[u8; CLOCK_SYNC_ENTROPY_LEN]>,
}

/// Encode a 12-byte [`MSG_CLOCK_SYNC`] timestamp payload without host entropy.
#[must_use]
pub fn encode_clock_sync(secs: i64, nanos: u32) -> [u8; CLOCK_SYNC_LEN] {
    let mut buf = [0u8; CLOCK_SYNC_LEN];
    buf[..8].copy_from_slice(&secs.to_le_bytes());
    buf[8..CLOCK_SYNC_LEN].copy_from_slice(&nanos.to_le_bytes());
    buf
}

/// Encode a 44-byte [`MSG_CLOCK_SYNC`] payload with timestamp and 32-byte host entropy.
#[must_use]
pub fn encode_clock_sync_with_entropy(
    secs: i64,
    nanos: u32,
    entropy: &[u8; CLOCK_SYNC_ENTROPY_LEN],
) -> [u8; CLOCK_SYNC_WITH_ENTROPY_LEN] {
    let mut buf = [0u8; CLOCK_SYNC_WITH_ENTROPY_LEN];
    buf[..8].copy_from_slice(&secs.to_le_bytes());
    buf[8..CLOCK_SYNC_LEN].copy_from_slice(&nanos.to_le_bytes());
    buf[CLOCK_SYNC_LEN..].copy_from_slice(entropy);
    buf
}

/// Decode a [`MSG_CLOCK_SYNC`] frame payload.
///
/// Accepts the 12-byte timestamp-only payload (`entropy == None`) and the
/// 44-byte restore payload (`entropy == Some(..)`). Rejects payloads
/// shorter than [`CLOCK_SYNC_LEN`] or carrying a truncated/malformed
/// suffix (any length other than 12 or 44).
#[must_use]
pub fn decode_clock_sync(payload: &[u8]) -> Option<ClockSyncPayload> {
    let entropy = match payload.len() {
        CLOCK_SYNC_LEN => None,
        CLOCK_SYNC_WITH_ENTROPY_LEN => {
            let mut seed = [0u8; CLOCK_SYNC_ENTROPY_LEN];
            seed.copy_from_slice(&payload[CLOCK_SYNC_LEN..CLOCK_SYNC_WITH_ENTROPY_LEN]);
            Some(seed)
        }
        _ => return None,
    };
    let mut secs_bytes = [0u8; 8];
    secs_bytes.copy_from_slice(&payload[..8]);
    let mut nanos_bytes = [0u8; 4];
    nanos_bytes.copy_from_slice(&payload[8..CLOCK_SYNC_LEN]);
    Some(ClockSyncPayload {
        secs: i64::from_le_bytes(secs_bytes),
        nanos: u32::from_le_bytes(nanos_bytes),
        entropy,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_sync_12_byte_round_trip() {
        assert_eq!(CLOCK_SYNC_LEN, 12);
        let frame = encode_clock_sync(1_700_000_000, 123_456_789);
        assert_eq!(frame.len(), CLOCK_SYNC_LEN);

        let decoded = decode_clock_sync(&frame).expect("valid 12-byte clock sync");
        assert_eq!(
            decoded,
            ClockSyncPayload {
                secs: 1_700_000_000,
                nanos: 123_456_789,
                entropy: None,
            }
        );

        let negative = encode_clock_sync(-42, 999_999_999);
        assert_eq!(
            decode_clock_sync(&negative),
            Some(ClockSyncPayload {
                secs: -42,
                nanos: 999_999_999,
                entropy: None,
            })
        );
    }

    #[test]
    fn clock_sync_44_byte_with_entropy_round_trip() {
        assert_eq!(CLOCK_SYNC_ENTROPY_LEN, 32);
        assert_eq!(CLOCK_SYNC_WITH_ENTROPY_LEN, 44);

        let mut entropy = [0u8; CLOCK_SYNC_ENTROPY_LEN];
        for (idx, byte) in entropy.iter_mut().enumerate() {
            *byte = (idx as u8).wrapping_mul(7).wrapping_add(0xA5);
        }

        let frame = encode_clock_sync_with_entropy(1_725_000_001, 42, &entropy);
        assert_eq!(frame.len(), CLOCK_SYNC_WITH_ENTROPY_LEN);
        // The leading 12 bytes remain byte-identical to a legacy timestamp-only
        // payload so pre-existing snapshot agents parse the timestamp prefix.
        assert_eq!(
            &frame[..CLOCK_SYNC_LEN],
            &encode_clock_sync(1_725_000_001, 42)
        );

        let decoded = decode_clock_sync(&frame).expect("valid 44-byte clock sync");
        assert_eq!(
            decoded,
            ClockSyncPayload {
                secs: 1_725_000_001,
                nanos: 42,
                entropy: Some(entropy),
            }
        );
    }

    #[test]
    fn clock_sync_rejects_malformed_lengths() {
        for bad_len in [0usize, 1, 8, 11, 13, 28, 43, 45, 64] {
            let buf = vec![0x5Au8; bad_len];
            assert_eq!(
                decode_clock_sync(&buf),
                None,
                "length {bad_len} must be rejected"
            );
        }
    }

    #[test]
    fn start_command_decodes_with_only_cmd() {
        // Old hosts (inside restored snapshots the roles invert: a new host
        // talks to an old agent, but the decoder tolerance is the same
        // contract) may omit every field but `cmd`.
        let cmd: StartCommand = serde_json::from_str(r#"{"cmd":["sh"]}"#).unwrap();
        assert_eq!(cmd.cmd, ["sh"]);
        assert!(cmd.env.is_empty());
        assert_eq!(cmd.working_dir, "");
        assert_eq!(cmd.user, "");
        assert!(!cmd.tty);
        assert_eq!((cmd.tty_width, cmd.tty_height), (80, 24));
        assert_eq!(cmd.timeout_seconds, 0);
    }

    #[test]
    fn start_command_round_trips_every_field() {
        let cmd = StartCommand {
            cmd: vec!["env".into()],
            env: HashMap::from([("K".to_owned(), "v".to_owned())]),
            working_dir: "/w".into(),
            user: "1000:1000".into(),
            tty: true,
            tty_width: 120,
            tty_height: 40,
            timeout_seconds: 7,
        };
        let json = serde_json::to_string(&cmd).unwrap();
        let back: StartCommand = serde_json::from_str(&json).unwrap();
        assert_eq!(back.cmd, cmd.cmd);
        assert_eq!(back.env, cmd.env);
        assert_eq!(back.working_dir, cmd.working_dir);
        assert_eq!(back.user, cmd.user);
        assert_eq!(back.tty, cmd.tty);
        assert_eq!((back.tty_width, back.tty_height), (120, 40));
        assert_eq!(back.timeout_seconds, 7);
    }
}
