//! Guest clock synchronization and post-restore kernel CRNG reseeding.
//!
//! Snapshot clones resume from identical VM memory and therefore share the
//! exact same Linux ChaCha20 CRNG state until fresh host entropy is credited
//! and mixed via `RNDADDENTROPY` and an immediate reseed is forced via
//! `RNDRESEEDCRNG`.

use arcbox_vm_proto::exec::{CLOCK_SYNC_ENTROPY_LEN, decode_clock_sync};

/// Maximum valid sub-second nanosecond field (`0..1_000_000_000`).
const NANOS_PER_SEC: u32 = 1_000_000_000;

/// Bits of entropy credited for a 32-byte host OS CSPRNG seed.
pub const ENTROPY_CREDIT_BITS: libc::c_int = (CLOCK_SYNC_ENTROPY_LEN * 8) as libc::c_int;

/// Linux `<linux/random.h>` `RNDADDENTROPY` = `_IOW('R', 0x03, int[2])`.
///
/// Note that the historical UAPI encodes `sizeof(int[2])` (8 bytes) in the
/// ioctl size field rather than the variable-length `rand_pool_info` tail.
pub const RNDADDENTROPY: u32 =
    (1 << 30) | ((2 * std::mem::size_of::<libc::c_int>() as u32) << 16) | ((b'R' as u32) << 8) | 3;

/// Linux `<linux/random.h>` `RNDRESEEDCRNG` = `_IO('R', 0x07)`.
pub const RNDRESEEDCRNG: u32 = ((b'R' as u32) << 8) | 7;

/// Fixed-32-byte `struct rand_pool_info` (`<linux/random.h>`).
///
/// Aligned to 4 bytes so `buf` matches the kernel's `__u32 buf[0]` layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, align(4))]
pub struct RandPoolInfo32 {
    /// Entropy credit in bits (256 bits for 32 bytes).
    pub entropy_count: libc::c_int,
    /// Payload size in bytes (32).
    pub buf_size: libc::c_int,
    /// Raw entropy bytes mixed into the kernel input pool.
    pub buf: [u8; CLOCK_SYNC_ENTROPY_LEN],
}

const _: () = assert!(std::mem::size_of::<RandPoolInfo32>() == 40);

impl RandPoolInfo32 {
    /// Construct a `rand_pool_info` crediting all 256 bits of `entropy`.
    #[must_use]
    pub const fn new(entropy: &[u8; CLOCK_SYNC_ENTROPY_LEN]) -> Self {
        Self {
            entropy_count: ENTROPY_CREDIT_BITS,
            buf_size: CLOCK_SYNC_ENTROPY_LEN as libc::c_int,
            buf: *entropy,
        }
    }
}

/// Decode a `MSG_CLOCK_SYNC` payload, apply the wall-clock update, and — when
/// the 32-byte restore entropy suffix is present — credit and reseed the CRNG.
///
/// Returns exit code `0` on success or `1` on any validation, clock, or CRNG
/// failure so the host aborts snapshot restore rather than running with stale
/// time or cloned entropy.
pub fn apply_clock_sync_with<C, R>(payload: &[u8], set_clock: C, reseed: R) -> Result<(), String>
where
    C: FnOnce(i64, u32) -> Result<(), String>,
    R: FnOnce(&[u8; CLOCK_SYNC_ENTROPY_LEN]) -> Result<(), String>,
{
    let Some(sync) = decode_clock_sync(payload) else {
        return Err(format!(
            "invalid MSG_CLOCK_SYNC payload length ({} bytes; expected 12 or 44)",
            payload.len()
        ));
    };
    if sync.nanos >= NANOS_PER_SEC {
        return Err(format!("nanoseconds out of range: {}", sync.nanos));
    }
    set_clock(sync.secs, sync.nanos)?;
    if let Some(ref entropy) = sync.entropy {
        reseed(entropy)?;
    }
    Ok(())
}

/// Execute `MSG_CLOCK_SYNC` against the live Linux kernel clock and CRNG.
#[cfg(target_os = "linux")]
pub fn apply_clock_sync(payload: &[u8]) -> Result<(), String> {
    apply_clock_sync_with(payload, set_realtime_clock, reseed_crng)
}

#[cfg(target_os = "linux")]
fn set_realtime_clock(secs: i64, nanos: u32) -> Result<(), String> {
    let ts = libc::timespec {
        tv_sec: secs,
        tv_nsec: libc::c_long::from(nanos),
    };
    // SAFETY: `ts` is a valid initialized timespec on the stack; `vm-agent`
    // runs as PID 1 with `CAP_SYS_TIME` inside the sandbox microVM.
    if unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &raw const ts) } != 0 {
        return Err(format!(
            "clock_settime: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

/// Credit 32 bytes of host entropy to the Linux RNG and force an immediate
/// ChaCha20 CRNG reseed.
#[cfg(target_os = "linux")]
pub fn reseed_crng(entropy: &[u8; CLOCK_SYNC_ENTROPY_LEN]) -> Result<(), String> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};

    let open_rng = |path: &std::ffi::CStr| -> Option<OwnedFd> {
        for flags in [
            libc::O_RDWR | libc::O_CLOEXEC,
            libc::O_WRONLY | libc::O_CLOEXEC,
        ] {
            // SAFETY: `path` is a valid NUL-terminated C string.
            let raw = unsafe { libc::open(path.as_ptr(), flags) };
            if raw >= 0 {
                // SAFETY: `raw` is a freshly opened file descriptor owned here.
                return Some(unsafe { OwnedFd::from_raw_fd(raw) });
            }
        }
        None
    };

    let fd = open_rng(c"/dev/urandom")
        .or_else(|| open_rng(c"/dev/random"))
        .ok_or_else(|| format!("open /dev/urandom: {}", std::io::Error::last_os_error()))?;

    let info = RandPoolInfo32::new(entropy);
    #[allow(
        clippy::cast_possible_wrap,
        reason = "RNDADDENTROPY fits musl's signed c_int ioctl request type"
    )]
    let add_req = RNDADDENTROPY as libc::Ioctl;
    // SAFETY: `fd` is a live `/dev/urandom` (or `/dev/random`) descriptor and
    // `info` matches the kernel's `struct rand_pool_info` layout with a 32-byte
    // payload (`buf_size == 32`).
    if unsafe { libc::ioctl(fd.as_raw_fd(), add_req, &raw const info) } < 0 {
        return Err(format!(
            "ioctl(RNDADDENTROPY): {}",
            std::io::Error::last_os_error()
        ));
    }

    #[allow(
        clippy::cast_possible_wrap,
        reason = "RNDRESEEDCRNG fits musl's signed c_int ioctl request type"
    )]
    let reseed_req = RNDRESEEDCRNG as libc::Ioctl;
    // SAFETY: `RNDRESEEDCRNG` takes no pointer argument (`_IO('R', 0x07)`).
    if unsafe { libc::ioctl(fd.as_raw_fd(), reseed_req, 0) } < 0 {
        return Err(format!(
            "ioctl(RNDRESEEDCRNG): {}",
            std::io::Error::last_os_error()
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use arcbox_vm_proto::exec::{encode_clock_sync, encode_clock_sync_with_entropy};

    use super::*;

    /// Non-root unit-test helper: writes entropy into a device/file sink when
    /// `CAP_SYS_ADMIN` ioctls are unavailable outside a Linux guest VM.
    fn mix_entropy_to_path(
        path: &std::path::Path,
        entropy: &[u8; CLOCK_SYNC_ENTROPY_LEN],
    ) -> Result<(), String> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        file.write_all(entropy)
            .map_err(|e| format!("write {}: {e}", path.display()))
    }

    #[test]
    fn ioctl_numbers_and_pool_layout_match_linux_random_uapi() {
        assert_eq!(RNDADDENTROPY, 0x4008_5203);
        assert_eq!(RNDRESEEDCRNG, 0x0000_5207);

        let seed = [0xA5u8; CLOCK_SYNC_ENTROPY_LEN];
        let info = RandPoolInfo32::new(&seed);
        assert_eq!(info.entropy_count, 256);
        assert_eq!(info.buf_size, 32);
        assert_eq!(info.buf, seed);
        assert_eq!(std::mem::align_of::<RandPoolInfo32>(), 4);
    }

    #[test]
    fn timestamp_only_sync_sets_clock_without_reseed() {
        let frame = encode_clock_sync(1_730_000_000, 123_456);
        let mut observed_clock = None;
        let mut reseed_called = false;

        apply_clock_sync_with(
            &frame,
            |secs, nanos| {
                observed_clock = Some((secs, nanos));
                Ok(())
            },
            |_entropy| {
                reseed_called = true;
                Ok(())
            },
        )
        .expect("12-byte clock sync must succeed");

        assert_eq!(observed_clock, Some((1_730_000_000, 123_456)));
        assert!(!reseed_called);
    }

    #[test]
    fn restore_sync_sets_clock_and_mixes_32_byte_entropy() {
        let mut seed = [0u8; CLOCK_SYNC_ENTROPY_LEN];
        for (idx, byte) in seed.iter_mut().enumerate() {
            *byte = (idx as u8).wrapping_mul(13).wrapping_add(7);
        }
        let frame = encode_clock_sync_with_entropy(1_735_000_000, 999_999_999, &seed);
        let sink = tempfile::NamedTempFile::new().unwrap();
        let mut observed_clock = None;
        let mut observed_seed = None;

        apply_clock_sync_with(
            &frame,
            |secs, nanos| {
                observed_clock = Some((secs, nanos));
                Ok(())
            },
            |entropy| {
                mix_entropy_to_path(sink.path(), entropy)?;
                observed_seed = Some(*entropy);
                Ok(())
            },
        )
        .expect("44-byte restore sync must succeed");

        assert_eq!(observed_clock, Some((1_735_000_000, 999_999_999)));
        assert_eq!(observed_seed, Some(seed));
        assert_eq!(std::fs::read(sink.path()).unwrap(), seed);
    }

    #[test]
    fn malformed_payload_invalid_nanos_or_reseed_failure_aborts() {
        // Bad frame lengths (neither 12 nor 44).
        for bad_len in [0usize, 8, 11, 13, 43, 45] {
            let err = apply_clock_sync_with(&vec![0u8; bad_len], |_, _| Ok(()), |_| Ok(()));
            assert!(err.is_err(), "length {bad_len} must fail");
        }

        // Nanoseconds >= 1_000_000_000 must fail before calling syscalls.
        let bad_nanos = encode_clock_sync(1_700_000_000, 1_000_000_000);
        assert!(apply_clock_sync_with(&bad_nanos, |_, _| Ok(()), |_| Ok(())).is_err());

        // Clock failure propagates and skips CRNG reseed.
        let seed = [0x11u8; CLOCK_SYNC_ENTROPY_LEN];
        let frame = encode_clock_sync_with_entropy(1_700_000_000, 0, &seed);
        let mut reseeded = false;
        let err = apply_clock_sync_with(
            &frame,
            |_, _| Err("EPERM".into()),
            |_| {
                reseeded = true;
                Ok(())
            },
        )
        .unwrap_err();
        assert!(err.contains("EPERM"));
        assert!(!reseeded);

        // CRNG reseed failure propagates so restore fails closed.
        let err = apply_clock_sync_with(
            &frame,
            |_, _| Ok(()),
            |_| Err("ioctl(RNDRESEEDCRNG): EPERM".into()),
        )
        .unwrap_err();
        assert!(err.contains("RNDRESEEDCRNG"));
    }
}
