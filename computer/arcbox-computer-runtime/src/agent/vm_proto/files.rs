//! Host-side file I/O client over the file channel (`FILE_PORT` = 53).
//!
//! The wire vocabulary — frame opcodes, request payloads, the stat/event
//! DTOs, and the per-verb flows — is [`arcbox_vm_proto::file`], re-exported
//! here as [`proto`], and from the crate root as [`crate::file_proto`] —
//! the path consumers name. This module is the tokio client the
//! manager drives: one vsock connection per operation, dialed through the
//! driver port's [`Vsock`] capability, timeouts, and the mapping of the
//! agent's errno-prefixed `FILE_ERR` payloads onto typed [`ComputerError`]
//! variants (`decode_file_err`).

use std::time::Duration;

use arcbox_vm_driver::Vsock;
use serde::Serialize;
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;

use super::{MAX_FRAME_SIZE, connect_to_port, read_frame, write_frame};
use crate::agent::{DirWatch, FileReadStream, FileReader, FileWriteStream, FileWriter, FsEvents};
use crate::error::{ComputerError, Result};

/// Per-operation timeout for file I/O over vsock.
const FILE_IO_TIMEOUT: Duration = Duration::from_mins(1);

/// The file-channel wire vocabulary, shared with `vm-agent`.
pub use arcbox_vm_proto::file as proto;

pub use proto::FILE_PORT;
use proto::{
    FILE_ACK, FILE_DATA, FILE_DONE, FILE_ERR, FILE_EVENT, FILE_LIST, FILE_LIST_REQ, FILE_MKDIR_REQ,
    FILE_MOVE_REQ, FILE_READ_REQ, FILE_REMOVE_REQ, FILE_STAT, FILE_STAT_REQ,
    FILE_STREAM_CHUNK_SIZE, FILE_WATCH_REQ, FILE_WRITE_REQ, FileStatDto, FsEventDto, ListDirReq,
    MAX_FILE_SIZE, MakeDirReq, MoveReq, RemoveReq, StatReq, WatchReq,
};

#[derive(Serialize)]
struct WriteReq<'a> {
    path: &'a str,
    mode: u32,
}

#[derive(Serialize)]
struct ReadReq<'a> {
    path: &'a str,
}

/// Open a streaming file writer to `path` inside the sandbox (`V-09`).
///
/// `mode` is passed verbatim to `vm-agent` (`0` preserves an existing file's
/// `st_mode` on overwrite and defaults newly created files to `0o644`).
pub(super) async fn open_write_file(
    vsock: &dyn Vsock,
    path: &str,
    mode: u32,
) -> Result<FileWriter> {
    let req = serde_json::to_vec(&WriteReq { path, mode })
        .map_err(|e| ComputerError::Vsock(format!("serialize WriteReq: {e}")))?;
    let setup = async {
        let mut stream = connect_to_port(vsock, FILE_PORT).await?;
        write_frame(&mut stream, FILE_WRITE_REQ, &req)
            .await
            .map_err(|e| ComputerError::Vsock(format!("write FILE_WRITE_REQ: {e}")))?;
        Ok(FileWriter::new(Box::new(VsockFileWriter {
            stream,
            written_bytes: 0,
        })))
    };
    tokio::time::timeout(FILE_IO_TIMEOUT, setup)
        .await
        .map_err(|_| ComputerError::Vsock("file write open: timed out".into()))?
}

struct VsockFileWriter {
    stream: UnixStream,
    written_bytes: usize,
}

#[async_trait::async_trait]
impl FileWriteStream for VsockFileWriter {
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        let next_total = self
            .written_bytes
            .checked_add(data.len())
            .filter(|&total| total <= MAX_FILE_SIZE)
            .ok_or_else(|| {
                ComputerError::Config(format!("file exceeds the {MAX_FILE_SIZE}-byte write limit"))
            })?;
        for slice in data.chunks(FILE_STREAM_CHUNK_SIZE) {
            tokio::time::timeout(
                FILE_IO_TIMEOUT,
                write_frame(&mut self.stream, FILE_DATA, slice),
            )
            .await
            .map_err(|_| ComputerError::Vsock("file write chunk: timed out".into()))?
            .map_err(|e| ComputerError::Vsock(format!("write FILE_DATA: {e}")))?;
        }
        self.written_bytes = next_total;
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<()> {
        let finalize = async {
            write_frame(&mut self.stream, FILE_DONE, &[])
                .await
                .map_err(|e| ComputerError::Vsock(format!("write FILE_DONE: {e}")))?;
            let (resp_type, payload) = read_frame(&mut self.stream)
                .await
                .map_err(|e| ComputerError::Vsock(format!("read write response: {e}")))?;
            match resp_type {
                FILE_ACK => Ok(()),
                FILE_ERR => Err(decode_file_err(&payload)),
                other => Err(ComputerError::Vsock(format!(
                    "file write: unexpected response type 0x{other:02x}"
                ))),
            }
        };
        tokio::time::timeout(FILE_IO_TIMEOUT, finalize)
            .await
            .map_err(|_| ComputerError::Vsock("file write finish: timed out".into()))?
    }
}

/// Open a streaming file reader from `path` inside the sandbox (`V-09`).
pub(super) async fn open_read_file(vsock: &dyn Vsock, path: &str) -> Result<FileReader> {
    let req = serde_json::to_vec(&ReadReq { path })
        .map_err(|e| ComputerError::Vsock(format!("serialize ReadReq: {e}")))?;
    let setup = async {
        let mut stream = connect_to_port(vsock, FILE_PORT).await?;
        write_frame(&mut stream, FILE_READ_REQ, &req)
            .await
            .map_err(|e| ComputerError::Vsock(format!("write FILE_READ_REQ: {e}")))?;
        Ok(FileReader::new(Box::new(VsockFileReader {
            stream,
            pending: Vec::new(),
            pending_offset: 0,
            total_bytes: 0,
            done: false,
        })))
    };
    tokio::time::timeout(FILE_IO_TIMEOUT, setup)
        .await
        .map_err(|_| ComputerError::Vsock("file read open: timed out".into()))?
}

struct VsockFileReader {
    stream: UnixStream,
    pending: Vec<u8>,
    pending_offset: usize,
    total_bytes: usize,
    done: bool,
}

#[async_trait::async_trait]
impl FileReadStream for VsockFileReader {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.pending_offset < self.pending.len() {
            let end = (self.pending_offset + FILE_STREAM_CHUNK_SIZE).min(self.pending.len());
            let chunk = self.pending[self.pending_offset..end].to_vec();
            self.pending_offset = end;
            if self.pending_offset == self.pending.len() {
                self.pending.clear();
                self.pending_offset = 0;
            }
            return Ok(Some(chunk));
        }
        if self.done {
            return Ok(None);
        }
        loop {
            let (frame_type, mut payload) =
                tokio::time::timeout(FILE_IO_TIMEOUT, read_frame(&mut self.stream))
                    .await
                    .map_err(|_| ComputerError::Vsock("file read: timed out".into()))?
                    .map_err(|e| ComputerError::Vsock(format!("read file data: {e}")))?;
            match frame_type {
                FILE_DATA => {
                    if payload.is_empty() {
                        continue;
                    }
                    self.total_bytes = self
                        .total_bytes
                        .checked_add(payload.len())
                        .filter(|&total| total <= MAX_FILE_SIZE)
                        .ok_or_else(|| {
                            ComputerError::Config(format!(
                                "file exceeds the {MAX_FILE_SIZE}-byte read limit"
                            ))
                        })?;
                    if payload.len() <= FILE_STREAM_CHUNK_SIZE {
                        return Ok(Some(payload));
                    }
                    let rest = payload.split_off(FILE_STREAM_CHUNK_SIZE);
                    self.pending = rest;
                    self.pending_offset = 0;
                    return Ok(Some(payload));
                }
                FILE_DONE => {
                    self.done = true;
                    return Ok(None);
                }
                FILE_ERR => return Err(decode_file_err(&payload)),
                other => {
                    return Err(ComputerError::Vsock(format!(
                        "file read: unexpected frame type 0x{other:02x}"
                    )));
                }
            }
        }
    }
}

/// Write `data` to `path` inside the sandbox (convenience wrapper over streaming).
#[cfg(test)]
pub(super) async fn write_file(
    vsock: &dyn Vsock,
    path: &str,
    mode: u32,
    data: &[u8],
) -> Result<()> {
    let mut writer = open_write_file(vsock, path, mode).await?;
    writer.write_chunk(data).await?;
    writer.finish().await
}

/// Read the file at `path` inside the sandbox (convenience wrapper over streaming).
#[cfg(test)]
pub(super) async fn read_file(vsock: &dyn Vsock, path: &str) -> Result<Vec<u8>> {
    let mut reader = open_read_file(vsock, path).await?;
    let mut out = Vec::new();
    while let Some(chunk) = reader.next_chunk().await? {
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// Map a `FILE_ERR` payload onto a typed error.
///
/// Every verb — path verbs and read/write alike — carries the errno
/// prefixes from [`proto`]; anything else (including all errors from old
/// vm-agents) stays a vsock error.
fn decode_file_err(payload: &[u8]) -> ComputerError {
    let text = String::from_utf8_lossy(payload).into_owned();
    if let Some(path) = text.strip_prefix(proto::ERR_NOT_FOUND) {
        ComputerError::PathNotFound(path.to_owned())
    } else if let Some(path) = text.strip_prefix(proto::ERR_NOT_A_DIRECTORY) {
        ComputerError::NotADirectory(path.to_owned())
    } else if let Some(path) = text.strip_prefix(proto::ERR_NOT_EMPTY) {
        ComputerError::DirectoryNotEmpty(path.to_owned())
    } else if let Some(detail) = text
        .strip_prefix(proto::ERR_INVALID_INPUT)
        .or_else(|| text.strip_prefix(proto::ERR_FILE_TOO_LARGE))
    {
        ComputerError::Config(detail.to_owned())
    } else {
        ComputerError::Vsock(text)
    }
}

/// One request frame, one response frame. Returns the response payload when
/// the type matches `ok_type`; decodes `FILE_ERR` into a typed error.
async fn unary_file_op(
    vsock: &dyn Vsock,
    req_type: u8,
    req: &(impl Serialize + Sync),
    ok_type: u8,
) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(req)
        .map_err(|e| ComputerError::Vsock(format!("serialize request: {e}")))?;
    let op = async {
        let mut stream = connect_to_port(vsock, FILE_PORT).await?;
        write_frame(&mut stream, req_type, &payload)
            .await
            .map_err(|e| ComputerError::Vsock(format!("write request 0x{req_type:02x}: {e}")))?;
        let (resp_type, resp) = read_frame(&mut stream)
            .await
            .map_err(|e| ComputerError::Vsock(format!("read response: {e}")))?;
        match resp_type {
            t if t == ok_type => Ok(resp),
            FILE_ERR => Err(decode_file_err(&resp)),
            other => Err(ComputerError::Vsock(format!(
                "unexpected response type 0x{other:02x}"
            ))),
        }
    };
    tokio::time::timeout(FILE_IO_TIMEOUT, op)
        .await
        .map_err(|_| ComputerError::Vsock("file operation timed out".into()))?
}

fn parse_json<T: serde::de::DeserializeOwned>(payload: &[u8]) -> Result<T> {
    serde_json::from_slice(payload)
        .map_err(|e| ComputerError::Vsock(format!("malformed agent response: {e}")))
}

/// Stat one path inside the sandbox (symlinks reported, not followed).
pub(super) async fn stat_file(vsock: &dyn Vsock, path: &str) -> Result<FileStatDto> {
    let req = StatReq {
        path: path.to_owned(),
    };
    let payload = unary_file_op(vsock, FILE_STAT_REQ, &req, FILE_STAT).await?;
    parse_json(&payload)
}

/// List a directory inside the sandbox, non-recursively, entries sorted by
/// name with full metadata.
pub(super) async fn list_dir(vsock: &dyn Vsock, path: &str) -> Result<Vec<FileStatDto>> {
    let req = ListDirReq {
        path: path.to_owned(),
    };
    let payload = unary_file_op(vsock, FILE_LIST_REQ, &req, FILE_LIST).await?;
    parse_json(&payload)
}

/// Create a directory (and missing parents) inside the sandbox. Succeeds
/// when the directory already exists. `mode` is the Unix permission bits;
/// `0` defaults to `0o755` on the agent side.
pub(super) async fn make_dir(vsock: &dyn Vsock, path: &str, mode: u32) -> Result<()> {
    let req = MakeDirReq {
        path: path.to_owned(),
        mode,
    };
    unary_file_op(vsock, FILE_MKDIR_REQ, &req, FILE_ACK).await?;
    Ok(())
}

/// Remove a file, symlink, or directory inside the sandbox. A non-empty
/// directory requires `recursive` and fails with
/// [`ComputerError::DirectoryNotEmpty`] otherwise.
pub(super) async fn remove_entry(vsock: &dyn Vsock, path: &str, recursive: bool) -> Result<()> {
    let req = RemoveReq {
        path: path.to_owned(),
        recursive,
    };
    unary_file_op(vsock, FILE_REMOVE_REQ, &req, FILE_ACK).await?;
    Ok(())
}

/// Rename / move an entry within the sandbox.
pub(super) async fn move_entry(vsock: &dyn Vsock, from: &str, to: &str) -> Result<()> {
    let req = MoveReq {
        from: from.to_owned(),
        to: to.to_owned(),
    };
    unary_file_op(vsock, FILE_MOVE_REQ, &req, FILE_ACK).await?;
    Ok(())
}

/// A live directory watch over the sandbox's vsock file channel.
///
/// The connection streams `FILE_EVENT` frames until either side closes it.
/// Dropping this closes the connection, which is the cancellation signal
/// the vm-agent tears its inotify watch down on.
struct VsockWatch {
    stream: UnixStream,
}

#[async_trait::async_trait]
impl FsEvents for VsockWatch {
    async fn next_event(&mut self) -> Result<Option<FsEventDto>> {
        // Read the frame-type byte manually: a clean EOF is only clean at a
        // frame boundary, which `read_frame`'s `read_exact` cannot express.
        let mut ty = [0u8; 1];
        let n = self
            .stream
            .read(&mut ty)
            .await
            .map_err(|e| ComputerError::Vsock(format!("watch read: {e}")))?;
        if n == 0 {
            return Ok(None);
        }
        let len = self
            .stream
            .read_u32_le()
            .await
            .map_err(|e| ComputerError::Vsock(format!("watch read: {e}")))?
            as usize;
        if len > MAX_FRAME_SIZE {
            return Err(ComputerError::Vsock(format!(
                "watch frame too large: {len}"
            )));
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            self.stream
                .read_exact(&mut payload)
                .await
                .map_err(|e| ComputerError::Vsock(format!("watch read: {e}")))?;
        }
        match ty[0] {
            FILE_EVENT => Ok(Some(parse_json(&payload)?)),
            FILE_ERR => Err(decode_file_err(&payload)),
            other => Err(ComputerError::Vsock(format!(
                "unexpected watch frame type 0x{other:02x}"
            ))),
        }
    }
}

/// Open a directory watch inside the sandbox. The setup handshake (connect,
/// request, `FILE_ACK`) is bounded by [`FILE_IO_TIMEOUT`]; the returned
/// stream itself is long-lived and unbounded.
pub(super) async fn watch_dir(vsock: &dyn Vsock, path: &str, recursive: bool) -> Result<DirWatch> {
    let req = WatchReq {
        path: path.to_owned(),
        recursive,
    };
    let payload = serde_json::to_vec(&req)
        .map_err(|e| ComputerError::Vsock(format!("serialize WatchReq: {e}")))?;
    let setup = async {
        let mut stream = connect_to_port(vsock, FILE_PORT).await?;
        write_frame(&mut stream, FILE_WATCH_REQ, &payload)
            .await
            .map_err(|e| ComputerError::Vsock(format!("write FILE_WATCH_REQ: {e}")))?;
        let (resp_type, resp) = read_frame(&mut stream)
            .await
            .map_err(|e| ComputerError::Vsock(format!("read watch ack: {e}")))?;
        match resp_type {
            FILE_ACK => Ok(DirWatch::new(Box::new(VsockWatch { stream }))),
            FILE_ERR => Err(decode_file_err(&resp)),
            other => Err(ComputerError::Vsock(format!(
                "unexpected watch ack type 0x{other:02x}"
            ))),
        }
    };
    tokio::time::timeout(FILE_IO_TIMEOUT, setup)
        .await
        .map_err(|_| ComputerError::Vsock("watch setup timed out".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use arcbox_vm_driver::{IoMode, Vsock, VsockConn};
    use async_trait::async_trait;

    use super::super::{read_frame as async_read_frame, write_frame as async_write_frame};

    /// A [`Vsock`] over a plain Unix socket: every dial connects to the one
    /// path, whatever the port — the file protocol under test does not care
    /// how the connection came about.
    struct UnixVsock(PathBuf);

    #[async_trait]
    impl Vsock for UnixVsock {
        async fn dial(&self, _port: u32) -> arcbox_vm_driver::Result<VsockConn> {
            let stream = UnixStream::connect(&self.0).await?;
            Ok(VsockConn {
                fd: stream.into_std()?.into(),
                mode: IoMode::Async,
            })
        }
    }

    #[test]
    fn test_write_req_serializes() {
        let req = WriteReq {
            path: "/tmp/test.txt",
            mode: 0o644,
        };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("/tmp/test.txt"));
        assert!(json.contains("420")); // 0o644 == 420 decimal
    }

    #[test]
    fn test_read_req_serializes() {
        let req = ReadReq { path: "/etc/hosts" };
        let json = serde_json::to_string(&req).unwrap();
        assert!(json.contains("/etc/hosts"));
    }

    /// Simulate a successful write: host sends WRITE_REQ + DATA + DONE,
    /// agent replies FILE_ACK.
    #[tokio::test]
    async fn test_write_file_protocol_success() {
        let (mut agent, host) = tokio::io::duplex(8192);

        // Spawn a mock agent that reads the write protocol and responds.
        let agent_handle = tokio::spawn(async move {
            // Read FILE_WRITE_REQ header.
            let (ty, payload) = async_read_frame(&mut agent).await.unwrap();
            assert_eq!(ty, FILE_WRITE_REQ);
            let parsed: serde_json::Value = serde_json::from_slice(&payload).unwrap();
            assert_eq!(parsed["path"], "/tmp/hello.txt");

            // Read FILE_DATA chunks.
            let mut data = Vec::new();
            loop {
                let (ty, chunk) = async_read_frame(&mut agent).await.unwrap();
                match ty {
                    FILE_DATA => data.extend_from_slice(&chunk),
                    FILE_DONE => break,
                    _ => panic!("unexpected frame type 0x{ty:02x}"),
                }
            }
            assert_eq!(data, b"hello world");

            // Send FILE_ACK.
            async_write_frame(&mut agent, FILE_ACK, &[]).await.unwrap();
        });

        // Drive the host side directly on the duplex stream.
        let mut stream = host;
        let req = serde_json::to_vec(&WriteReq {
            path: "/tmp/hello.txt",
            mode: 0o644,
        })
        .unwrap();
        async_write_frame(&mut stream, FILE_WRITE_REQ, &req)
            .await
            .unwrap();
        for chunk in b"hello world".chunks(MAX_FRAME_SIZE) {
            async_write_frame(&mut stream, FILE_DATA, chunk)
                .await
                .unwrap();
        }
        async_write_frame(&mut stream, FILE_DONE, &[])
            .await
            .unwrap();
        let (resp_type, _) = async_read_frame(&mut stream).await.unwrap();
        assert_eq!(resp_type, FILE_ACK);

        agent_handle.await.unwrap();
    }

    /// Simulate a write error: agent replies FILE_ERR.
    #[tokio::test]
    async fn test_write_file_protocol_error() {
        let (mut agent, host) = tokio::io::duplex(8192);

        let agent_handle = tokio::spawn(async move {
            // Consume WRITE_REQ + DATA + DONE.
            let _ = async_read_frame(&mut agent).await.unwrap();
            loop {
                let (ty, _) = async_read_frame(&mut agent).await.unwrap();
                if ty == FILE_DONE {
                    break;
                }
            }
            async_write_frame(&mut agent, FILE_ERR, b"permission denied")
                .await
                .unwrap();
        });

        let mut stream = host;
        let req = serde_json::to_vec(&WriteReq {
            path: "/root/secret",
            mode: 0o600,
        })
        .unwrap();
        async_write_frame(&mut stream, FILE_WRITE_REQ, &req)
            .await
            .unwrap();
        async_write_frame(&mut stream, FILE_DONE, &[])
            .await
            .unwrap();
        let (resp_type, payload) = async_read_frame(&mut stream).await.unwrap();
        assert_eq!(resp_type, FILE_ERR);
        assert_eq!(std::str::from_utf8(&payload).unwrap(), "permission denied");

        agent_handle.await.unwrap();
    }

    /// Simulate a successful read: agent sends DATA chunks then DONE.
    #[tokio::test]
    async fn test_read_file_protocol_success() {
        let (mut agent, host) = tokio::io::duplex(8192);

        let agent_handle = tokio::spawn(async move {
            let (ty, _payload) = async_read_frame(&mut agent).await.unwrap();
            assert_eq!(ty, FILE_READ_REQ);

            // Send file content in two chunks.
            async_write_frame(&mut agent, FILE_DATA, b"part1")
                .await
                .unwrap();
            async_write_frame(&mut agent, FILE_DATA, b"part2")
                .await
                .unwrap();
            async_write_frame(&mut agent, FILE_DONE, &[]).await.unwrap();
        });

        let mut stream = host;
        let req = serde_json::to_vec(&ReadReq {
            path: "/tmp/test.txt",
        })
        .unwrap();
        async_write_frame(&mut stream, FILE_READ_REQ, &req)
            .await
            .unwrap();

        // Collect chunks.
        let mut buf = Vec::new();
        loop {
            let (ty, payload) = async_read_frame(&mut stream).await.unwrap();
            match ty {
                FILE_DATA => buf.extend_from_slice(&payload),
                FILE_DONE => break,
                _ => panic!("unexpected frame type 0x{ty:02x}"),
            }
        }
        assert_eq!(buf, b"part1part2");

        agent_handle.await.unwrap();
    }

    /// Simulate a read error: agent replies FILE_ERR.
    #[tokio::test]
    async fn test_read_file_protocol_error() {
        let (mut agent, host) = tokio::io::duplex(8192);

        let agent_handle = tokio::spawn(async move {
            let _ = async_read_frame(&mut agent).await.unwrap();
            async_write_frame(&mut agent, FILE_ERR, b"no such file")
                .await
                .unwrap();
        });

        let mut stream = host;
        let req = serde_json::to_vec(&ReadReq {
            path: "/nonexistent",
        })
        .unwrap();
        async_write_frame(&mut stream, FILE_READ_REQ, &req)
            .await
            .unwrap();
        let (ty, payload) = async_read_frame(&mut stream).await.unwrap();
        assert_eq!(ty, FILE_ERR);
        assert_eq!(std::str::from_utf8(&payload).unwrap(), "no such file");

        agent_handle.await.unwrap();
    }

    #[test]
    fn file_err_prefixes_decode_to_typed_errors() {
        assert!(matches!(
            decode_file_err(b"ENOENT: /a/b"),
            ComputerError::PathNotFound(p) if p == "/a/b"
        ));
        assert!(matches!(
            decode_file_err(b"ENOTDIR: /a/file"),
            ComputerError::NotADirectory(p) if p == "/a/file"
        ));
        assert!(matches!(
            decode_file_err(b"ENOTEMPTY: /a/dir"),
            ComputerError::DirectoryNotEmpty(p) if p == "/a/dir"
        ));
        assert!(matches!(
            decode_file_err(b"EINVAL: /dev/zero: not a regular file"),
            ComputerError::Config(m) if m == "/dev/zero: not a regular file"
        ));
        assert!(matches!(
            decode_file_err(b"EFBIG: /tmp/big exceeds limit"),
            ComputerError::Config(m) if m == "/tmp/big exceeds limit"
        ));
        // Old-agent / free-form errors stay vsock errors.
        assert!(matches!(
            decode_file_err(b"read file: boom"),
            ComputerError::Vsock(m) if m == "read file: boom"
        ));
    }

    /// Bind a mock guest agent: accept one connection and hand the stream
    /// to `script`. The returned [`UnixVsock`] dials it.
    async fn mock_vsock_server<F, Fut>(script: F) -> (tempfile::TempDir, UnixVsock)
    where
        F: FnOnce(UnixStream) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            script(stream).await;
        });
        (dir, UnixVsock(path))
    }

    #[tokio::test]
    async fn stat_file_round_trips_the_dto() {
        let dto = FileStatDto {
            name: "b".into(),
            kind: proto::KIND_FILE.into(),
            size: 42,
            mode: 0o644,
            mtime_secs: 1_700_000_000,
            mtime_nanos: 5,
            uid: 0,
            gid: 0,
            symlink_target: String::new(),
        };
        let expected = dto.clone();
        let (_dir, vsock) = mock_vsock_server(move |mut stream| async move {
            let (ty, payload) = async_read_frame(&mut stream).await.unwrap();
            assert_eq!(ty, FILE_STAT_REQ);
            let req: StatReq = serde_json::from_slice(&payload).unwrap();
            assert_eq!(req.path, "/a/b");
            let body = serde_json::to_vec(&dto).unwrap();
            async_write_frame(&mut stream, FILE_STAT, &body)
                .await
                .unwrap();
        })
        .await;

        let got = stat_file(&vsock, "/a/b").await.unwrap();
        assert_eq!(got, expected);
    }

    #[tokio::test]
    async fn remove_entry_surfaces_directory_not_empty() {
        let (_dir, vsock) = mock_vsock_server(|mut stream| async move {
            let (ty, _) = async_read_frame(&mut stream).await.unwrap();
            assert_eq!(ty, FILE_REMOVE_REQ);
            async_write_frame(&mut stream, FILE_ERR, b"ENOTEMPTY: /full")
                .await
                .unwrap();
        })
        .await;

        let err = remove_entry(&vsock, "/full", false).await.unwrap_err();
        assert!(matches!(err, ComputerError::DirectoryNotEmpty(p) if p == "/full"));
    }

    #[tokio::test]
    async fn read_file_error_is_classified() {
        let (_dir, vsock) = mock_vsock_server(|mut stream| async move {
            let _ = async_read_frame(&mut stream).await.unwrap();
            async_write_frame(&mut stream, FILE_ERR, b"ENOENT: /missing")
                .await
                .unwrap();
        })
        .await;

        let err = read_file(&vsock, "/missing").await.unwrap_err();
        assert!(matches!(err, ComputerError::PathNotFound(p) if p == "/missing"));
    }

    #[tokio::test]
    async fn write_file_error_is_classified() {
        let (_dir, vsock) = mock_vsock_server(|mut stream| async move {
            // Consume WRITE_REQ, then the data frames until DONE.
            let _ = async_read_frame(&mut stream).await.unwrap();
            loop {
                let (ty, _) = async_read_frame(&mut stream).await.unwrap();
                if ty == FILE_DONE {
                    break;
                }
            }
            async_write_frame(&mut stream, FILE_ERR, b"ENOTDIR: /plain.txt/sub")
                .await
                .unwrap();
        })
        .await;

        let err = write_file(&vsock, "/plain.txt/sub", 0, b"x")
            .await
            .unwrap_err();
        assert!(matches!(err, ComputerError::NotADirectory(p) if p == "/plain.txt/sub"));
    }

    #[tokio::test]
    async fn watch_dir_streams_events_until_clean_eof() {
        let (_dir, vsock) = mock_vsock_server(|mut stream| async move {
            let (ty, payload) = async_read_frame(&mut stream).await.unwrap();
            assert_eq!(ty, FILE_WATCH_REQ);
            let req: WatchReq = serde_json::from_slice(&payload).unwrap();
            assert!(req.recursive);
            async_write_frame(&mut stream, FILE_ACK, &[]).await.unwrap();
            let event = FsEventDto {
                kind: proto::EVENT_CREATED.into(),
                path: "/w/new".into(),
                renamed_to: String::new(),
            };
            let body = serde_json::to_vec(&event).unwrap();
            async_write_frame(&mut stream, FILE_EVENT, &body)
                .await
                .unwrap();
            // Dropping the stream is the clean end (sandbox stopped).
        })
        .await;

        let mut watch = watch_dir(&vsock, "/w", true).await.unwrap();
        let event = watch.next_event().await.unwrap().unwrap();
        assert_eq!(event.kind, proto::EVENT_CREATED);
        assert_eq!(event.path, "/w/new");
        assert!(watch.next_event().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn watch_dir_setup_error_is_typed() {
        let (_dir, vsock) = mock_vsock_server(|mut stream| async move {
            let _ = async_read_frame(&mut stream).await.unwrap();
            async_write_frame(&mut stream, FILE_ERR, b"ENOENT: /missing")
                .await
                .unwrap();
        })
        .await;

        let err = watch_dir(&vsock, "/missing", false).await.unwrap_err();
        assert!(matches!(err, ComputerError::PathNotFound(p) if p == "/missing"));
    }

    #[tokio::test]
    async fn streaming_reader_and_writer_bound_chunks_to_64_kib_and_forward_zero_mode() {
        let payload: Vec<u8> = (0..(FILE_STREAM_CHUNK_SIZE * 2 + 1234))
            .map(|i| (i % 251) as u8)
            .collect();
        let expected_write = payload.clone();
        let (_dir, write_vsock) = mock_vsock_server(move |mut stream| async move {
            let (ty, req_bytes) = async_read_frame(&mut stream).await.unwrap();
            assert_eq!(ty, FILE_WRITE_REQ);
            let parsed: serde_json::Value = serde_json::from_slice(&req_bytes).unwrap();
            assert_eq!(parsed["path"], "/tmp/stream.bin");
            assert_eq!(parsed["mode"], 0);

            let mut received = Vec::new();
            loop {
                let (ty, chunk) = async_read_frame(&mut stream).await.unwrap();
                match ty {
                    FILE_DATA => {
                        assert!(chunk.len() <= FILE_STREAM_CHUNK_SIZE);
                        received.extend_from_slice(&chunk);
                    }
                    FILE_DONE => break,
                    other => panic!("unexpected write frame 0x{other:02x}"),
                }
            }
            assert_eq!(received, expected_write);
            async_write_frame(&mut stream, FILE_ACK, &[]).await.unwrap();
        })
        .await;

        let mut writer = open_write_file(&write_vsock, "/tmp/stream.bin", 0)
            .await
            .unwrap();
        writer.write_chunk(&payload).await.unwrap();
        writer.finish().await.unwrap();

        let expected_read = payload.clone();
        let (_dir2, read_vsock) = mock_vsock_server(move |mut stream| async move {
            let (ty, _) = async_read_frame(&mut stream).await.unwrap();
            assert_eq!(ty, FILE_READ_REQ);
            // Even when the peer sends an oversized single frame, FileReader splits to <= 64 KiB.
            async_write_frame(&mut stream, FILE_DATA, &expected_read)
                .await
                .unwrap();
            async_write_frame(&mut stream, FILE_DONE, &[])
                .await
                .unwrap();
        })
        .await;

        let mut reader = open_read_file(&read_vsock, "/tmp/stream.bin")
            .await
            .unwrap();
        let mut reassembled = Vec::new();
        while let Some(chunk) = reader.next_chunk().await.unwrap() {
            assert!(chunk.len() <= FILE_STREAM_CHUNK_SIZE);
            reassembled.extend_from_slice(&chunk);
        }
        assert_eq!(reassembled, payload);
    }
}
