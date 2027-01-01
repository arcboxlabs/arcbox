//! The guest-agent port: how the runtime reaches the agent inside a Computer.
//!
//! Everything above this seam — the boot readiness gate, exec, files, clock
//! sync, the post-restore network reconfiguration — speaks [`GuestAgent`]
//! and [`GuestFiles`]. Nothing above it knows that today's only
//! implementation, [`vm_proto`], reaches the guest over a vsock connection
//! the driver port hands out. A Computer that is not reachable that way —
//! no vsock device at all, or an agent that answers on its own network
//! address — supplies another factory through
//! [`NodeEnvironment::agent`](crate::environment::NodeEnvironment::agent).
//!
//! Readiness is the part that differs most between transports, so it has a
//! vocabulary of its own: [`Readiness`] says *how* a guest announces that
//! it is serving, [`GuestAgentFactory::arm_readiness`] arms the observer
//! before the guest starts, and [`ReadyGate::wait`] is what the boot flow
//! waits on afterwards under its own deadline.

use std::sync::Arc;
use std::time::Duration;

use arcbox_vm_driver::net::NetworkIdentity;
use arcbox_vm_driver::{PreparedVm, VmHandle};
use async_trait::async_trait;
use tokio::sync::mpsc;

use crate::boot_proto::NetReconfigCommand;
use crate::error::{ComputerError, Result};
use crate::file_proto::{FILE_STREAM_CHUNK_SIZE, FileStatDto, FsEventDto, MAX_FILE_SIZE};

pub mod vm_proto;

pub use vm_proto::{VmProtoAgent, VmProtoAgentFactory};

/// The command vocabulary the guest agent starts processes from, shared
/// with `vm-agent` through `arcbox-vm-proto`.
pub use arcbox_vm_proto::exec::StartCommand;

/// The write half of an interactive session: stdin bytes, TTY resizes,
/// signals, and the EOF that closes the process's stdin.
pub type ExecInput = mpsc::Sender<ExecInputMsg>;

/// Builds the agent client for one Computer, and knows how that Computer's
/// guest announces it is serving.
#[async_trait]
pub trait GuestAgentFactory: Send + Sync {
    /// How a guest built by this factory announces readiness.
    fn readiness(&self) -> Readiness;

    /// Arm the readiness observer **before the guest starts**.
    ///
    /// [`Readiness::DialOut`] has no other option: the guest dials the host
    /// the moment it is serving, and a VMM forwards that connect only if
    /// someone is already listening — otherwise the guest is reset and the
    /// one readiness event is lost. The other shapes bind nothing here and
    /// do their work in [`ReadyGate::wait`].
    async fn arm_readiness(&self, prepared: &dyn PreparedVm) -> Result<Box<dyn ReadyGate>>;

    /// The agent client for a VM that has booted or restored.
    ///
    /// `net` is what the guest was told over its interface, for an agent
    /// reached at that address rather than through the VM handle. `None`
    /// when the Computer is networkless — or when it is networked but no
    /// address names it yet, as a legacy-addressed restore is until its
    /// re-address RPC lands and it is reconnected with the settled one.
    fn connect(
        &self,
        handle: Arc<dyn VmHandle>,
        net: Option<&NetworkIdentity>,
    ) -> Result<Arc<dyn GuestAgent>>;
}

/// How a guest announces that its agent is serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// The guest dials the host on `port` once it is serving. The host must
    /// be listening before the guest starts, so the gate is armed pre-boot
    /// and the wait is a single `accept`. This is [`vm_proto`]'s answer.
    DialOut { port: u32 },
    /// The host dials the guest's `port` until the agent accepts. Nothing
    /// to arm — the wait needs the running VM.
    Poll { port: u32 },
    /// No transport-level announcement: the gate is one agent round trip
    /// ([`ProbeGate`]), because a Computer that cannot announce itself
    /// still must not be called ready before it answers.
    Probe,
}

/// An armed readiness observer, awaited once.
#[async_trait]
pub trait ReadyGate: Send {
    /// Wait for the guest agent to be serving.
    ///
    /// Both arguments describe the VM that booted *after* this gate was
    /// armed, which is why they arrive here rather than at arming time: a
    /// [`Readiness::DialOut`] gate uses neither (its observer has been
    /// listening since before the guest started), [`Readiness::Poll`]
    /// dials the guest over `handle`'s transport, and [`Readiness::Probe`]
    /// round-trips `agent`. The caller owns the deadline.
    async fn wait(&mut self, handle: &Arc<dyn VmHandle>, agent: &Arc<dyn GuestAgent>)
    -> Result<()>;
}

/// [`Readiness::Probe`]: one agent round trip, which is the whole of what
/// this shape can observe.
///
/// [`GuestAgent::sync_clock`] is that round trip — its `Ok` means the agent
/// accepted a connection, parsed a frame and replied — and it is what the
/// cold-boot path used as its readiness gate before the guest learned to
/// dial out. Its side effect is one the boot wants anyway.
///
/// A failed round trip is retried until one answers: a transport that
/// cannot tell "no listener yet" from a dropped connection (HV hands back
/// a connection that reads EOF) fails the probe while the guest boots. The
/// caller's deadline ends a guest that never answers.
///
/// Transport-independent, so every factory that answers
/// [`Readiness::Probe`] returns this rather than its own.
pub struct ProbeGate;

#[async_trait]
impl ReadyGate for ProbeGate {
    async fn wait(
        &mut self,
        _handle: &Arc<dyn VmHandle>,
        agent: &Arc<dyn GuestAgent>,
    ) -> Result<()> {
        let mut backoff = PROBE_INITIAL_BACKOFF;
        loop {
            match agent.sync_clock().await {
                Ok(_) => return Ok(()),
                Err(error) => tracing::trace!(%error, "ready probe: no answer yet"),
            }
            tokio::time::sleep(backoff).await;
            backoff = backoff.saturating_mul(2).min(PROBE_MAX_BACKOFF);
        }
    }
}

/// First retry delay of [`ProbeGate`]; doubles per attempt.
const PROBE_INITIAL_BACKOFF: Duration = Duration::from_millis(2);
/// Ceiling of [`ProbeGate`]'s retry delay.
const PROBE_MAX_BACKOFF: Duration = Duration::from_millis(100);

/// The agent inside one running Computer.
#[async_trait]
pub trait GuestAgent: Send + Sync {
    /// Run a command and stream its output. The final [`OutputChunk`] is
    /// always [`OutputChunk::Exit`].
    async fn run(&self, start: StartCommand) -> Result<mpsc::Receiver<Result<OutputChunk>>>;

    /// Start an interactive session: input sink, output stream.
    async fn exec(
        &self,
        start: StartCommand,
    ) -> Result<(ExecInput, mpsc::Receiver<Result<OutputChunk>>)>;

    /// Set the guest wall clock to the host's now.
    ///
    /// `Err` is a failed round trip; [`ClockSync::AgentError`] is an agent
    /// that answered but could not set the clock, which still proves
    /// liveness.
    async fn sync_clock(&self) -> Result<ClockSync>;

    /// Set the guest wall clock to the host's now and inject 32 bytes of fresh
    /// host OS CSPRNG entropy (`MSG_CLOCK_SYNC` 44-byte frame) so snapshot
    /// clones never share post-restore kernel CRNG output (`V-08`).
    async fn sync_clock_with_entropy(&self) -> Result<ClockSync>;

    /// Re-address the guest after a restore onto a fresh network.
    async fn reconfigure_network(&self, cmd: &NetReconfigCommand) -> Result<()>;

    /// Wait until the guest's own listen table has a listener on `port` —
    /// never a connect probe, which would perturb the workload.
    async fn wait_for_port(&self, port: u16, timeout: Duration) -> Result<PortWait>;

    /// The file channel into this Computer.
    fn files(&self) -> &dyn GuestFiles;
}

/// File operations inside one running Computer.
#[async_trait]
pub trait GuestFiles: Send + Sync {
    /// Open a streaming file reader yielding at most `FILE_STREAM_CHUNK_SIZE`
    /// (64 KiB) per chunk (`V-09`).
    async fn open_read(&self, path: &str) -> Result<FileReader>;

    /// Open a streaming file writer forwarding `FILE_STREAM_CHUNK_SIZE`
    /// (64 KiB) frames (`V-09`). `mode == 0` preserves existing file mode on
    /// overwrite and defaults new files to `0o644` in `vm-agent`.
    async fn open_write(&self, path: &str, mode: u32) -> Result<FileWriter>;

    /// Read a whole file into memory on top of [`Self::open_read`].
    async fn read(&self, path: &str) -> Result<Vec<u8>> {
        let mut reader = self.open_read(path).await?;
        let mut out = Vec::new();
        while let Some(chunk) = reader.next_chunk().await? {
            if out.len().saturating_add(chunk.len()) > MAX_FILE_SIZE {
                return Err(ComputerError::Config(format!(
                    "file exceeds the {MAX_FILE_SIZE}-byte read limit"
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Write a whole file on top of [`Self::open_write`].
    async fn write(&self, path: &str, mode: u32, data: &[u8]) -> Result<()> {
        if data.len() > MAX_FILE_SIZE {
            return Err(ComputerError::Config(format!(
                "file exceeds the {MAX_FILE_SIZE}-byte write limit"
            )));
        }
        let mut writer = self.open_write(path, mode).await?;
        for chunk in data.chunks(FILE_STREAM_CHUNK_SIZE) {
            writer.write_chunk(chunk).await?;
        }
        writer.finish().await
    }

    /// Stat one path; symlinks are reported, not followed.
    async fn stat(&self, path: &str) -> Result<FileStatDto>;
    /// List a directory, non-recursively, with full per-entry metadata.
    async fn list(&self, path: &str) -> Result<Vec<FileStatDto>>;
    /// Create a directory and any missing parents; succeeds if it exists.
    async fn make_dir(&self, path: &str, mode: u32) -> Result<()>;
    /// Remove a file, symlink or directory; a non-empty directory needs
    /// `recursive`.
    async fn remove(&self, path: &str, recursive: bool) -> Result<()>;
    /// Rename an entry within the Computer.
    async fn rename(&self, from: &str, to: &str) -> Result<()>;
    /// Open a directory watch. The stream ends cleanly when the Computer
    /// stops; dropping it cancels the watch.
    async fn watch(&self, path: &str, recursive: bool) -> Result<DirWatch>;
}

/// Streaming file reader over the guest file channel (`V-09`).
pub struct FileReader(Box<dyn FileReadStream>);

impl FileReader {
    /// Wrap a transport-specific read stream.
    #[must_use]
    pub fn new(inner: Box<dyn FileReadStream>) -> Self {
        Self(inner)
    }

    /// Read the next chunk (at most `FILE_STREAM_CHUNK_SIZE` bytes), or
    /// `Ok(None)` when the guest reaches EOF.
    pub async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        self.0.next_chunk().await
    }
}

/// Transport-specific streaming file-read implementation.
#[async_trait]
pub trait FileReadStream: Send {
    /// Next file chunk, or `Ok(None)` on clean `FILE_DONE`.
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>>;
}

/// Streaming file writer over the guest file channel (`V-09`).
///
/// Dropping a `FileWriter` without calling [`Self::finish`] aborts the upload
/// without sending `FILE_DONE`, causing `vm-agent` to unlink its staging file.
pub struct FileWriter(Box<dyn FileWriteStream>);

impl FileWriter {
    /// Wrap a transport-specific write stream.
    #[must_use]
    pub fn new(inner: Box<dyn FileWriteStream>) -> Self {
        Self(inner)
    }

    /// Stream bytes to the guest in `FILE_STREAM_CHUNK_SIZE` frames.
    pub async fn write_chunk(&mut self, data: &[u8]) -> Result<()> {
        self.0.write_chunk(data).await
    }

    /// Commit the streamed file and await the guest's acknowledgement.
    pub async fn finish(self) -> Result<()> {
        self.0.finish().await
    }
}

/// Transport-specific streaming file-write implementation.
#[async_trait]
pub trait FileWriteStream: Send {
    /// Write bytes into the open guest file stream.
    async fn write_chunk(&mut self, data: &[u8]) -> Result<()>;
    /// Finalize the file (`FILE_DONE`) and await `FILE_ACK`.
    async fn finish(self: Box<Self>) -> Result<()>;
}

/// A live directory watch inside one Computer.
///
/// Dropping it cancels the watch — for the vm-proto client that is the
/// connection close the agent tears its inotify watch down on.
pub struct DirWatch(Box<dyn FsEvents>);

impl DirWatch {
    /// Wrap an implementation's event stream. This is what makes
    /// [`GuestFiles::watch`] implementable off this crate's transport.
    #[must_use]
    pub fn new(events: Box<dyn FsEvents>) -> Self {
        Self(events)
    }

    /// Next filesystem event. `Ok(None)` is the clean end of the stream —
    /// the guest side closed it because the Computer stopped.
    pub async fn next_event(&mut self) -> Result<Option<FsEventDto>> {
        self.0.next_event().await
    }
}

impl std::fmt::Debug for DirWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirWatch").finish_non_exhaustive()
    }
}

/// One implementation's directory-watch event stream.
#[async_trait]
pub trait FsEvents: Send {
    /// Next event, or `Ok(None)` once the stream ends cleanly.
    async fn next_event(&mut self) -> Result<Option<FsEventDto>>;
}

/// How a guest workload terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// The process exited normally with this code.
    Code(i32),
    /// The process was killed by this POSIX signal.
    Signaled(i32),
}

impl ExitStatus {
    /// Shell-convention scalar: the exit code itself, or `128 + signal` for a
    /// signal death. For consumers that can only carry one integer.
    #[must_use]
    pub const fn conventional_code(self) -> i32 {
        match self {
            Self::Code(code) => code,
            Self::Signaled(signal) => 128 + signal,
        }
    }
}

/// A chunk of output emitted by a guest process.
#[derive(Debug, Clone)]
pub enum OutputChunk {
    /// Bytes from the process's stdout (the merged PTY stream for `tty` sessions).
    Stdout(Vec<u8>),
    /// Bytes from the process's stderr (never emitted for `tty` sessions).
    Stderr(Vec<u8>),
    /// The process terminated. Always the final chunk of a session.
    Exit(ExitStatus),
}

/// A message the host sends to the guest during an exec/run session.
#[derive(Debug)]
pub enum ExecInputMsg {
    /// Raw bytes to forward to the process's stdin.
    Stdin(Vec<u8>),
    /// Resize the pseudo-TTY.
    Resize { width: u16, height: u16 },
    /// Deliver a POSIX signal to the workload's process group.
    Signal(i32),
    /// Signal EOF on the process's stdin.
    Eof,
}

/// Outcome of a guest listen-table wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortWait {
    /// A listener on the port exists.
    Listening,
    /// The deadline elapsed with no listener.
    Deadline,
}

/// Outcome of a completed clock-sync round trip.
///
/// Both variants prove liveness — the agent accepted the connection, parsed
/// the frame, and replied — which is what a readiness gate needs. Only
/// [`ClockSync::Synced`] means the guest wall clock was actually set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockSync {
    /// The agent set the clock.
    Synced,
    /// The agent answered but could not set the clock (e.g. `clock_settime`
    /// failed); it carries the agent-reported exit code.
    AgentError(i32),
}
