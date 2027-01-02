//! Sandbox file I/O streaming handlers and path verbs (CORE-62).

use std::time::Duration;

use arcbox_computer_runtime::ComputerError;
use arcbox_computer_runtime::agent::{FileReader, FileWriter};
use arcbox_computer_runtime::file_proto::{FILE_STREAM_CHUNK_SIZE, MAX_FILE_SIZE};
use arcbox_connect::sandbox_v1;
use buffa::Message;
use tokio::io::{AsyncRead, AsyncWrite};

use super::window::Windowed;
use super::{SandboxService, convert};
use crate::error::SandboxError;
use crate::frame::{ErrorResponse, MessageType, read_message, write_message};

/// How often an idle watch stream emits a keepalive frame. Below the
/// daemon's own 15 s client-facing keepalive so the host↔guest hop never
/// looks dead first.
const WATCH_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(10);

impl SandboxService {
    /// Stream a file out of a sandbox as `SandboxFileData` frames, each
    /// bounded by `FILE_STREAM_CHUNK_SIZE` (64 KiB) and within the host's
    /// flow-control window (`V-09`).
    ///
    /// The final frame carries `done == true`. Errors (missing sandbox,
    /// missing file, wrong state, mid-stream failure) are reported as an
    /// `Error` frame without buffering the whole file in host RAM.
    pub async fn handle_read_file<S>(
        &self,
        stream: &mut S,
        trace_id: &str,
        payload: &[u8],
    ) -> anyhow::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let req = match sandbox_v1::ReadFileRequest::decode_from_slice(payload) {
            Ok(r) => r,
            Err(e) => {
                let err = ErrorResponse::new(400, format!("decode error: {e}"));
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
        };

        let mut reader = match self
            .manager
            .open_computer_file_reader(&req.id, &req.path)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let e = SandboxError::from(e);
                let err = ErrorResponse::new(e.status_code(), e.to_string());
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
        };

        stream_read_chunks(stream, trace_id, &mut reader).await
    }

    /// Receive a `SandboxFileChunk` stream and stream it directly into the
    /// sandbox in `FILE_STREAM_CHUNK_SIZE` (64 KiB) frames (`V-09`).
    ///
    /// `open.mode` is passed through verbatim (`0` when unspecified so
    /// `vm-agent` preserves existing file `st_mode` on overwrite and defaults
    /// newly created files to `0o644`).
    pub async fn handle_write_file<S>(
        &self,
        stream: &mut S,
        trace_id: &str,
        payload: &[u8],
    ) -> anyhow::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let open = match sandbox_v1::WriteFileOpen::decode_from_slice(payload) {
            Ok(o) => o,
            Err(e) => {
                let err = ErrorResponse::new(400, format!("decode error: {e}"));
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
        };

        let writer = self
            .manager
            .open_computer_file_writer(&open.id, &open.path, open.mode)
            .await;
        stream_write_chunks(stream, trace_id, writer).await
    }

    /// Stat one path inside a sandbox (symlinks reported, not followed).
    pub async fn stat_file(&self, payload: &[u8]) -> Result<sandbox_v1::FileStat, SandboxError> {
        let req = sandbox_v1::StatFileRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        let dto = self
            .manager
            .stat_computer_path(&req.id, &req.path)
            .await
            .map_err(SandboxError::from)?;
        Ok(convert::file_stat_to_proto(&dto))
    }

    /// List a directory inside a sandbox, non-recursively.
    pub async fn list_dir(
        &self,
        payload: &[u8],
    ) -> Result<sandbox_v1::ListDirResponse, SandboxError> {
        let req = sandbox_v1::ListDirRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        let entries = self
            .manager
            .list_computer_dir(&req.id, &req.path)
            .await
            .map_err(SandboxError::from)?;
        Ok(sandbox_v1::ListDirResponse {
            entries: entries.iter().map(convert::file_stat_to_proto).collect(),
            ..Default::default()
        })
    }

    /// Create a directory (with `mkdir -p` semantics) inside a sandbox.
    pub async fn make_dir(&self, payload: &[u8]) -> Result<(), SandboxError> {
        let req = sandbox_v1::MakeDirRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        let mode = if req.mode == 0 { 0o755 } else { req.mode };
        self.manager
            .make_computer_dir(&req.id, &req.path, mode)
            .await
            .map_err(SandboxError::from)
    }

    /// Remove a file, symlink, or directory inside a sandbox.
    pub async fn remove_entry(&self, payload: &[u8]) -> Result<(), SandboxError> {
        let req = sandbox_v1::RemoveEntryRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        self.manager
            .remove_computer_path(&req.id, &req.path, req.recursive)
            .await
            .map_err(SandboxError::from)
    }

    /// Rename / move an entry within a sandbox.
    pub async fn move_entry(&self, payload: &[u8]) -> Result<(), SandboxError> {
        let req = sandbox_v1::MoveEntryRequest::decode_from_slice(payload)
            .map_err(|e| SandboxError::Decode(e.to_string()))?;
        self.manager
            .move_computer_path(&req.id, &req.from_path, &req.to_path)
            .await
            .map_err(SandboxError::from)
    }

    /// Stream `SandboxFileWatchEvent` frames for a directory watch, each
    /// within the host's window.
    ///
    /// An immediate keepalive frame confirms the watch is established (it
    /// also lets the daemon's paused-sandbox first-frame peek return fast);
    /// further keepalives are interleaved while idle. The stream ends with
    /// `SandboxFileWatchEnd` when the sandbox stops (the vm-agent side of
    /// the vsock channel closes), or an `Error` frame on setup and stream
    /// failures. Host cancellation surfaces as a failed write here, which
    /// drops the watch and closes the vm-agent connection.
    pub async fn handle_watch_dir<S>(
        &self,
        stream: &mut S,
        trace_id: &str,
        payload: &[u8],
    ) -> anyhow::Result<()>
    where
        S: AsyncRead + AsyncWrite + Unpin,
    {
        let req = match sandbox_v1::WatchDirRequest::decode_from_slice(payload) {
            Ok(r) => r,
            Err(e) => {
                let err = ErrorResponse::new(400, format!("decode error: {e}"));
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
        };

        let mut watch = match self
            .manager
            .watch_computer_dir(&req.id, &req.path, req.recursive)
            .await
        {
            Ok(watch) => watch,
            Err(e) => {
                let e = SandboxError::from(e);
                let err = ErrorResponse::new(e.status_code(), e.to_string());
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
        };

        // Relay events through a channel: `next_event` is not cancellation
        // safe (a frame read spans several awaits), so it must not race a
        // keepalive tick inside select!. Dropping the receiver stops the
        // relay, which drops the watch and closes the vm-agent connection.
        let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    event = watch.next_event() => match event {
                        Ok(Some(event)) => {
                            if event_tx.send(Ok(Some(event))).await.is_err() {
                                return;
                            }
                        }
                        terminal => {
                            let _ = event_tx.send(terminal).await;
                            return;
                        }
                    },
                    // The handler dropped the receiver (host cancelled): stop
                    // relaying even while no event ever arrives, so the watch
                    // and its vm-agent connection are released immediately
                    // rather than on the next filesystem event. Cutting
                    // `next_event` mid-frame is fine — the connection is being
                    // torn down either way.
                    () = event_tx.closed() => return,
                }
            }
        });

        let mut stream = Windowed::new(stream);
        write_watch_keepalive(&mut stream, trace_id).await?;
        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + WATCH_KEEPALIVE_INTERVAL,
            WATCH_KEEPALIVE_INTERVAL,
        );
        loop {
            tokio::select! {
                event = event_rx.recv() => match event {
                    Some(Ok(Some(event))) => {
                        let frame = sandbox_v1::WatchDirResponse {
                            payload: convert::fs_event_to_proto(event).into(),
                            ..Default::default()
                        };
                        stream
                            .write(
                                MessageType::SandboxFileWatchEvent,
                                trace_id,
                                &frame.encode_to_vec(),
                            )
                            .await?;
                    }
                    // Clean EOF from the vm-agent: the sandbox stopped.
                    Some(Ok(None)) | None => {
                        stream
                            .write(MessageType::SandboxFileWatchEnd, trace_id, &[])
                            .await?;
                        return Ok(());
                    }
                    Some(Err(e)) => {
                        let e = SandboxError::from(e);
                        let err = ErrorResponse::new(e.status_code(), e.to_string());
                        stream
                            .write(MessageType::Error, trace_id, &err.encode())
                            .await?;
                        return Ok(());
                    }
                },
                _ = keepalive.tick() => write_watch_keepalive(&mut stream, trace_id).await?,
            }
        }
    }
}

/// One `SandboxFileWatchEvent` frame carrying a keepalive payload.
async fn write_watch_keepalive<S>(
    stream: &mut Windowed<'_, S>,
    trace_id: &str,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let frame = sandbox_v1::WatchDirResponse {
        payload: sandbox_v1::KeepAlive::default().into(),
        ..Default::default()
    };
    stream
        .write(
            MessageType::SandboxFileWatchEvent,
            trace_id,
            &frame.encode_to_vec(),
        )
        .await
}

async fn stream_read_chunks<S>(
    stream: &mut S,
    trace_id: &str,
    reader: &mut FileReader,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut windowed = Windowed::new(stream);
    loop {
        match reader.next_chunk().await {
            Ok(Some(chunk)) => {
                for slice in chunk.chunks(FILE_STREAM_CHUNK_SIZE) {
                    let msg = sandbox_v1::FileChunk {
                        data: slice.to_vec(),
                        ..Default::default()
                    };
                    windowed
                        .write(MessageType::SandboxFileData, trace_id, &msg.encode_to_vec())
                        .await?;
                }
            }
            Ok(None) => {
                let done = sandbox_v1::FileChunk {
                    done: true,
                    ..Default::default()
                };
                windowed
                    .write(
                        MessageType::SandboxFileData,
                        trace_id,
                        &done.encode_to_vec(),
                    )
                    .await?;
                return Ok(());
            }
            Err(e) => {
                let e = SandboxError::from(e);
                let err = ErrorResponse::new(e.status_code(), e.to_string());
                windowed
                    .write(MessageType::Error, trace_id, &err.encode())
                    .await?;
                return Ok(());
            }
        }
    }
}

async fn stream_write_chunks<S>(
    stream: &mut S,
    trace_id: &str,
    writer: Result<FileWriter, ComputerError>,
) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut writer = match writer {
        Ok(w) => w,
        Err(e) => {
            // Drain pipelined client chunks without retaining them in RAM so the
            // client receives the typed status (e.g. 423 SandboxPaused) instead of EPIPE.
            drain_client_write_chunks(stream).await;
            let e = SandboxError::from(e);
            let err = ErrorResponse::new(e.status_code(), e.to_string());
            write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
            return Ok(());
        }
    };

    let mut total_bytes = 0usize;
    loop {
        match read_message(stream).await {
            Ok((MessageType::SandboxFileChunk, _, frame)) => {
                let chunk = match sandbox_v1::FileChunk::decode_from_slice(&frame) {
                    Ok(c) => c,
                    Err(e) => {
                        drop(writer);
                        let err = ErrorResponse::new(400, format!("decode error: {e}"));
                        write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                        return Ok(());
                    }
                };
                let Some(next_total) = total_bytes
                    .checked_add(chunk.data.len())
                    .filter(|&n| n <= MAX_FILE_SIZE)
                else {
                    drop(writer);
                    let err = ErrorResponse::new(
                        400,
                        format!("file exceeds the {MAX_FILE_SIZE}-byte write limit"),
                    );
                    write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                    return Ok(());
                };
                total_bytes = next_total;

                if !chunk.data.is_empty() {
                    for slice in chunk.data.chunks(FILE_STREAM_CHUNK_SIZE) {
                        if let Err(e) = writer.write_chunk(slice).await {
                            drop(writer);
                            if !chunk.done {
                                drain_client_write_chunks(stream).await;
                            }
                            let e = SandboxError::from(e);
                            let err = ErrorResponse::new(e.status_code(), e.to_string());
                            write_message(stream, MessageType::Error, trace_id, &err.encode())
                                .await?;
                            return Ok(());
                        }
                    }
                }
                if chunk.done {
                    break;
                }
            }
            Ok((other, _, _)) => {
                drop(writer);
                let err =
                    ErrorResponse::new(400, format!("unexpected frame during write: {other:?}"));
                write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
                return Ok(());
            }
            Err(e) => {
                drop(writer);
                tracing::warn!(error = %e, "write stream ended before done chunk");
                return Ok(());
            }
        }
    }

    match writer.finish().await {
        Ok(()) => {
            write_message(stream, MessageType::SandboxFileWriteResponse, trace_id, &[]).await?;
        }
        Err(e) => {
            let e = SandboxError::from(e);
            let err = ErrorResponse::new(e.status_code(), e.to_string());
            write_message(stream, MessageType::Error, trace_id, &err.encode()).await?;
        }
    }
    Ok(())
}

async fn drain_client_write_chunks<S>(stream: &mut S)
where
    S: AsyncRead + Unpin,
{
    let mut drained = 0usize;
    while let Ok((MessageType::SandboxFileChunk, _, frame)) = read_message(stream).await {
        let Ok(chunk) = sandbox_v1::FileChunk::decode_from_slice(&frame) else {
            break;
        };
        drained = drained.saturating_add(chunk.data.len());
        if chunk.done || drained > MAX_FILE_SIZE {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
