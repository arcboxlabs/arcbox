//! Bounded-memory streaming file read and atomic mode-preserving file write.
//!
//! `vm-agent` runs as PID 1 inside every sandbox microVM, where an unbounded
//! whole-file allocation (or blocking open of a FIFO / reading `/dev/zero`)
//! would trigger a guest OOM kernel panic or wedge the connection pool.
//! Both directions stream in [`FILE_STREAM_CHUNK_SIZE`] (`64 KiB`) chunks so
//! per-transfer heap usage stays under `128 KiB`.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use arcbox_vm_proto::exec::MAX_FRAME_SIZE;
use arcbox_vm_proto::file::{
    ERR_FILE_TOO_LARGE, ERR_INVALID_INPUT, ERR_NOT_A_DIRECTORY, ERR_NOT_EMPTY, ERR_NOT_FOUND,
    FILE_ACK, FILE_DATA, FILE_DONE, FILE_ERR, FILE_STREAM_CHUNK_SIZE, MAX_FILE_SIZE,
};
use serde::Deserialize;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Maximum bytes drained from an already-failed write stream so small uploads
/// receive the typed `FILE_ERR` frame cleanly without stalling a worker thread.
const ERROR_DRAIN_LIMIT: usize = 1024 * 1024;

#[derive(Deserialize)]
struct WriteReq {
    path: String,
    #[serde(default)]
    mode: u32,
}

#[derive(Deserialize)]
struct ReadReq {
    path: String,
}

/// Format a file-op failure with the machine-readable errno prefix the host
/// maps onto typed errors.
#[must_use]
pub fn path_err_payload(op: &str, path: &str, err: &io::Error) -> String {
    match err.raw_os_error() {
        Some(libc::ENOENT) => format!("{ERR_NOT_FOUND}{path}"),
        Some(libc::ENOTDIR) => format!("{ERR_NOT_A_DIRECTORY}{path}"),
        Some(libc::ENOTEMPTY) => format!("{ERR_NOT_EMPTY}{path}"),
        _ => format!("{op} '{path}': {err}"),
    }
}

/// Write a single `[u8 type][u32 LE len][payload]` wire frame atomically.
pub fn write_frame(writer: &mut impl Write, msg_type: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame payload exceeds u32"))?;
    let mut buf = Vec::with_capacity(5 + payload.len());
    buf.push(msg_type);
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(payload);
    writer.write_all(&buf)
}

fn send_err(writer: &mut impl Write, msg: &str) {
    let _ = write_frame(writer, FILE_ERR, msg.as_bytes());
}

fn send_too_large(writer: &mut impl Write, path: &str) {
    send_err(
        writer,
        &format!("{ERR_FILE_TOO_LARGE}{path} exceeds {MAX_FILE_SIZE} bytes"),
    );
}

fn read_frame_header(reader: &mut impl Read) -> io::Result<(u8, usize)> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("frame too large: {len} bytes (max {MAX_FRAME_SIZE})"),
        ));
    }
    Ok((header[0], len))
}

fn clear_nonblock(file: &File) {
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is a valid open descriptor owned by `file`; `F_GETFL` and
    // `F_SETFL` only inspect and clear `O_NONBLOCK` on that descriptor.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 && (flags & libc::O_NONBLOCK) != 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
        }
    }
}

/// Handle `FILE_READ_REQ` with `fstat` validation and `64 KiB` chunked streaming.
pub fn handle_file_read(writer: &mut impl Write, header_payload: &[u8]) {
    let req: ReadReq = match serde_json::from_slice(header_payload) {
        Ok(r) => r,
        Err(e) => return send_err(writer, &format!("parse ReadReq: {e}")),
    };

    // Open with O_NONBLOCK so a FIFO never blocks PID 1 before fstat rejects it.
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&req.path)
    {
        Ok(f) => f,
        Err(e) => return send_err(writer, &path_err_payload("read", &req.path, &e)),
    };

    let md = match file.metadata() {
        Ok(md) => md,
        Err(e) => return send_err(writer, &path_err_payload("read", &req.path, &e)),
    };
    if !md.file_type().is_file() {
        return send_err(
            writer,
            &format!("{ERR_INVALID_INPUT}{}: not a regular file", req.path),
        );
    }
    if md.len() > MAX_FILE_SIZE as u64 {
        return send_too_large(writer, &req.path);
    }

    clear_nonblock(&file);

    let mut buf = vec![0u8; FILE_STREAM_CHUNK_SIZE];
    let mut total_read: usize = 0;

    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return send_err(writer, &path_err_payload("read", &req.path, &e)),
        };

        let Some(next_total) = total_read.checked_add(n).filter(|&t| t <= MAX_FILE_SIZE) else {
            return send_too_large(writer, &req.path);
        };
        total_read = next_total;

        if write_frame(writer, FILE_DATA, &buf[..n]).is_err() {
            return;
        }
    }

    let _ = write_frame(writer, FILE_DONE, &[]);
}

struct TempFileGuard {
    path: PathBuf,
    armed: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn open_sibling_temp(parent: &Path) -> io::Result<(File, TempFileGuard)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".arcbox-tmp-{pid}-{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&candidate)
        {
            Ok(file) => {
                return Ok((
                    file,
                    TempFileGuard {
                        path: candidate,
                        armed: true,
                    },
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "exhausted sibling temporary file attempts",
    ))
}

fn drain_failed_write_stream(reader: &mut impl Read, scratch: &mut [u8]) {
    let mut drained = 0usize;
    while let Ok((msg_type, mut remaining)) = read_frame_header(reader) {
        if msg_type == FILE_DONE && remaining == 0 {
            break;
        }
        if msg_type != FILE_DATA || drained.saturating_add(remaining) > ERROR_DRAIN_LIMIT {
            break;
        }
        while remaining > 0 {
            let step = remaining.min(scratch.len());
            if reader.read_exact(&mut scratch[..step]).is_err() {
                return;
            }
            remaining -= step;
            drained += step;
        }
    }
}

fn resolve_target_mode(path: &Path, requested_mode: u32) -> Result<u32, String> {
    let effective = |fallback: u32| {
        if requested_mode == 0 {
            fallback
        } else {
            requested_mode & 0o7777
        }
    };
    match std::fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_file() => Ok(effective(md.mode() & 0o7777)),
        Ok(md) if md.file_type().is_symlink() => Ok(effective(0o644)),
        Ok(_) => Err(format!(
            "{ERR_INVALID_INPUT}{}: destination is not a regular file",
            path.display()
        )),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(effective(0o644)),
        Err(e) => Err(path_err_payload("write", &path.to_string_lossy(), &e)),
    }
}

/// Handle `FILE_WRITE_REQ` via a `64 KiB`-streamed sibling temporary file.
///
/// Preserves existing regular-file permission bits when `req.mode == 0`,
/// applies `fchmod` to the temporary descriptor, and atomically renames over
/// `req.path`.
pub fn handle_file_write(reader: &mut impl Read, writer: &mut impl Write, header_payload: &[u8]) {
    let req: WriteReq = match serde_json::from_slice(header_payload) {
        Ok(r) => r,
        Err(e) => return send_err(writer, &format!("parse WriteReq: {e}")),
    };

    let mut scratch = vec![0u8; FILE_STREAM_CHUNK_SIZE];
    let path = Path::new(&req.path);
    if req.path.is_empty() || path.file_name().is_none() {
        drain_failed_write_stream(reader, &mut scratch);
        return send_err(
            writer,
            &format!("{ERR_INVALID_INPUT}{}: invalid file path", req.path),
        );
    }

    let target_mode = match resolve_target_mode(path, req.mode) {
        Ok(mode) => mode,
        Err(msg) => {
            drain_failed_write_stream(reader, &mut scratch);
            return send_err(writer, &msg);
        }
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(e) = std::fs::create_dir_all(parent) {
        drain_failed_write_stream(reader, &mut scratch);
        return send_err(writer, &path_err_payload("create dirs", &req.path, &e));
    }

    let (mut temp_file, mut temp_guard) = match open_sibling_temp(parent) {
        Ok(pair) => pair,
        Err(e) => {
            drain_failed_write_stream(reader, &mut scratch);
            return send_err(writer, &path_err_payload("write", &req.path, &e));
        }
    };

    let mut total_written: usize = 0;
    loop {
        let (msg_type, mut remaining) = match read_frame_header(reader) {
            Ok(h) => h,
            Err(e) => return send_err(writer, &format!("read data: {e}")),
        };

        match msg_type {
            FILE_DATA => {
                let Some(next_total) = total_written
                    .checked_add(remaining)
                    .filter(|&t| t <= MAX_FILE_SIZE)
                else {
                    return send_too_large(writer, &req.path);
                };
                while remaining > 0 {
                    let step = remaining.min(scratch.len());
                    if let Err(e) = reader.read_exact(&mut scratch[..step]) {
                        return send_err(writer, &format!("read data: {e}"));
                    }
                    if let Err(e) = temp_file.write_all(&scratch[..step]) {
                        return send_err(writer, &path_err_payload("write", &req.path, &e));
                    }
                    remaining -= step;
                }
                total_written = next_total;
            }
            FILE_DONE => {
                if remaining != 0 {
                    return send_err(writer, "FILE_DONE must carry an empty payload");
                }
                break;
            }
            other => {
                return send_err(
                    writer,
                    &format!("expected FILE_DATA/DONE, got 0x{other:02x}"),
                );
            }
        }
    }

    let finalize = temp_file
        .flush()
        .and_then(|()| temp_file.set_permissions(Permissions::from_mode(target_mode)))
        .and_then(|()| {
            drop(temp_file);
            std::fs::rename(&temp_guard.path, path)
        });

    match finalize {
        Ok(()) => {
            temp_guard.armed = false;
            let _ = write_frame(writer, FILE_ACK, &[]);
        }
        Err(e) => send_err(writer, &path_err_payload("write", &req.path, &e)),
    }
}

#[cfg(test)]
mod tests;
