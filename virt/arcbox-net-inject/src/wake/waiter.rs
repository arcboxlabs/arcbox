//! Platform event multiplexer (`kqueue` on macOS, `poll` on Linux) for
//! [`InjectWaiter`].

#[cfg(target_os = "macos")]
use std::collections::HashMap;
use std::io;
#[cfg(target_os = "macos")]
use std::os::fd::FromRawFd;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::WakerInner;

/// Maximum events harvested per `kevent` syscall before draining additional
/// batches.
#[cfg(target_os = "macos")]
const KEVENT_BATCH: usize = 64;

/// Upper bound on non-blocking follow-up `kevent` drains per wait call when
/// more than [`KEVENT_BATCH`] descriptors fire simultaneously.
#[cfg(target_os = "macos")]
const KEVENT_MAX_DRAINS: usize = 16;

/// Socket descriptor entry supplied to [`InjectWaiter::wait`],
/// [`InjectWaiter::wait_ready`], and [`InjectWaiter::poll_ready`].
#[derive(Debug, Clone, Copy)]
pub struct FdWatch {
    /// Raw socket descriptor owned by the inject thread.
    pub fd: RawFd,
    /// Monotonic per-connection registration token so descriptor-number reuse
    /// across close/reopen cycles always triggers a fresh OS registration.
    pub token: u64,
    /// Whether readability or EOF on `fd` should wake this wait call.
    pub enabled: bool,
}

/// Thread-owned OS multiplexer blocking on the wakeup pipe and active inline
/// TCP sockets when `rx-inject` is idle, and harvesting per-socket readiness
/// without re-registering unchanged descriptors.
pub struct InjectWaiter {
    inner: Arc<WakerInner>,
    pipe_rd: OwnedFd,
    #[cfg(target_os = "macos")]
    kq: OwnedFd,
    /// Cached `fd -> (token, enabled)` state currently installed in `kq`,
    /// avoiding redundant `EV_ADD` changelists on steady-state wakeups while
    /// detecting recycled descriptor numbers via `token`.
    #[cfg(target_os = "macos")]
    registered: HashMap<RawFd, (u64, bool)>,
    /// Reusable `pollfd` buffer on non-macOS platforms.
    #[cfg(not(target_os = "macos"))]
    pfds: Vec<libc::pollfd>,
}

const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<InjectWaiter>();
};

impl InjectWaiter {
    #[cfg_attr(not(target_os = "macos"), allow(clippy::unnecessary_wraps))]
    pub(super) fn new(inner: Arc<WakerInner>, pipe_rd: OwnedFd) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let kq = create_kqueue(pipe_rd.as_raw_fd())?;
        Ok(Self {
            inner,
            pipe_rd,
            #[cfg(target_os = "macos")]
            kq,
            #[cfg(target_os = "macos")]
            registered: HashMap::new(),
            #[cfg(not(target_os = "macos"))]
            pfds: Vec::new(),
        })
    }

    /// Publishes `parked = true` with a `SeqCst` barrier before final queue checks.
    pub fn arm_park(&self) {
        self.inner.parked.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
    }

    /// Clears `parked` and drains any pending bytes from the wakeup pipe.
    pub fn disarm_and_drain(&self) {
        self.inner.parked.store(false, Ordering::SeqCst);
        self.drain_pipe();
    }

    fn drain_pipe(&self) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `pipe_rd` is a valid non-blocking OwnedFd and `buf` is live.
            let n = unsafe {
                libc::read(
                    self.pipe_rd.as_raw_fd(),
                    buf.as_mut_ptr().cast::<libc::c_void>(),
                    buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
    }

    /// Removes `fd` from the OS multiplexer before the caller closes it,
    /// ensuring descriptor-number reuse by a subsequent socket always triggers
    /// a fresh registration.
    pub fn unregister_fd(&mut self, fd: RawFd) {
        #[cfg(target_os = "macos")]
        if self.registered.remove(&fd).is_some() {
            delete_kevent_fd(self.kq.as_raw_fd(), fd);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = fd;
    }

    #[cfg(test)]
    pub(crate) fn record_readv(&self) {
        self.inner.readv_count.fetch_add(1, Ordering::Release);
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(crate) fn is_registered(&self, fd: RawFd) -> bool {
        self.registered.contains_key(&fd)
    }

    /// Blocks until the wakeup pipe fires, an enabled socket in `watches`
    /// becomes readable/EOF/errored, or `timeout` elapses.
    pub fn wait(&mut self, watches: &[FdWatch], timeout: Option<Duration>) -> io::Result<bool> {
        let mut ignored = Vec::new();
        self.wait_ready(watches, timeout, &mut ignored)
    }

    /// Blocks until the wakeup pipe fires, an enabled socket in `watches`
    /// becomes readable/EOF/errored, or `timeout` elapses, recording ready
    /// watched socket descriptors (excluding the internal wakeup pipe) in
    /// `ready_fds`.
    pub fn wait_ready(
        &mut self,
        watches: &[FdWatch],
        timeout: Option<Duration>,
        ready_fds: &mut Vec<RawFd>,
    ) -> io::Result<bool> {
        ready_fds.clear();
        self.inner.park_count.fetch_add(1, Ordering::Release);
        let res = self.wait_os(watches, timeout, true, ready_fds);
        self.disarm_and_drain();
        res
    }

    /// Harvests any newly ready watched sockets without blocking and without
    /// touching the idle-park handshake or `park_count`.
    pub fn poll_ready(
        &mut self,
        watches: &[FdWatch],
        ready_fds: &mut Vec<RawFd>,
    ) -> io::Result<bool> {
        ready_fds.clear();
        self.wait_os(watches, Some(Duration::ZERO), false, ready_fds)
    }

    #[cfg(target_os = "macos")]
    fn sync_kqueue_watches(&mut self, watches: &[FdWatch]) -> Vec<libc::kevent> {
        if self.registered.len() > watches.len()
            || self
                .registered
                .keys()
                .any(|&fd| !watches.iter().any(|w| w.fd == fd))
        {
            let stale: Vec<RawFd> = self
                .registered
                .keys()
                .copied()
                .filter(|&fd| !watches.iter().any(|w| w.fd == fd))
                .collect();
            for fd in stale {
                self.registered.remove(&fd);
                delete_kevent_fd(self.kq.as_raw_fd(), fd);
            }
        }

        let mut changes = Vec::new();
        for &w in watches {
            if self.registered.get(&w.fd).copied() == Some((w.token, w.enabled)) {
                continue;
            }
            changes.push(to_kevent(w));
            self.registered.insert(w.fd, (w.token, w.enabled));
        }
        changes
    }

    #[cfg(target_os = "macos")]
    fn wait_os(
        &mut self,
        watches: &[FdWatch],
        timeout: Option<Duration>,
        include_pipe: bool,
        ready_fds: &mut Vec<RawFd>,
    ) -> io::Result<bool> {
        let changes = self.sync_kqueue_watches(watches);

        let pipe_fd = self.pipe_rd.as_raw_fd();
        let mut events = [empty_kevent(); KEVENT_BATCH];
        let ts = timeout.map(|d| libc::timespec {
            tv_sec: libc::time_t::try_from(d.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(d.subsec_nanos()),
        });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
        let changes_ptr = if changes.is_empty() {
            std::ptr::null()
        } else {
            changes.as_ptr()
        };
        let nchanges = libc::c_int::try_from(changes.len()).unwrap_or(libc::c_int::MAX);
        let nevents = libc::c_int::try_from(events.len()).unwrap_or(libc::c_int::MAX);

        // SAFETY: `kq` is a live kqueue fd, `changes_ptr` and `events` are valid
        // buffers matching `nchanges`/`nevents`, and `ts` outlives the syscall.
        let mut nev = unsafe {
            libc::kevent(
                self.kq.as_raw_fd(),
                changes_ptr,
                nchanges,
                events.as_mut_ptr(),
                nevents,
                ts_ptr,
            )
        };

        if nev < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        if nev == 0 {
            return Ok(false);
        }

        let mut any_fired = false;
        let mut drains = 0usize;
        loop {
            let count = nev as usize;
            for ev in &events[..count] {
                let fd = ev.ident as RawFd;
                if ev.flags & libc::EV_ERROR != 0 {
                    self.registered.remove(&fd);
                    if fd != pipe_fd {
                        any_fired = true;
                        ready_fds.push(fd);
                    }
                    continue;
                }
                if fd == pipe_fd {
                    if include_pipe {
                        any_fired = true;
                    } else if !self.inner.parked.load(Ordering::Acquire) {
                        self.drain_pipe();
                    }
                } else {
                    any_fired = true;
                    ready_fds.push(fd);
                }
            }
            if count < KEVENT_BATCH || drains >= KEVENT_MAX_DRAINS {
                break;
            }
            drains += 1;
            let zero_ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            // SAFETY: `kq` and `events` are valid; `zero_ts` outlives the call.
            nev = unsafe {
                libc::kevent(
                    self.kq.as_raw_fd(),
                    std::ptr::null(),
                    0,
                    events.as_mut_ptr(),
                    nevents,
                    &raw const zero_ts,
                )
            };
            if nev <= 0 {
                break;
            }
        }

        Ok(any_fired)
    }

    #[cfg(not(target_os = "macos"))]
    fn wait_os(
        &mut self,
        watches: &[FdWatch],
        timeout: Option<Duration>,
        include_pipe: bool,
        ready_fds: &mut Vec<RawFd>,
    ) -> io::Result<bool> {
        self.pfds.clear();
        self.pfds.reserve(1 + watches.len());
        self.pfds.push(to_pollfd(self.pipe_rd.as_raw_fd()));
        self.pfds.extend(
            watches
                .iter()
                .filter(|w| w.enabled)
                .map(|w| to_pollfd(w.fd)),
        );

        let timeout_ms = match timeout {
            Some(d) if d.is_zero() => 0,
            Some(d) if d.as_millis() == 0 => 1,
            Some(d) => libc::c_int::try_from(d.as_millis()).unwrap_or(libc::c_int::MAX),
            None => -1,
        };
        let nfds = self.pfds.len() as libc::nfds_t;
        // SAFETY: `self.pfds` holds `nfds` initialized entries during the call.
        let ready = unsafe { libc::poll(self.pfds.as_mut_ptr(), nfds, timeout_ms) };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(false)
            } else {
                Err(err)
            };
        }
        if ready == 0 {
            return Ok(false);
        }

        let mut any_fired = false;
        if self.pfds[0].revents != 0 {
            if include_pipe {
                any_fired = true;
            } else if !self.inner.parked.load(Ordering::Acquire) {
                self.drain_pipe();
            }
        }
        for pfd in &self.pfds[1..] {
            if pfd.revents != 0 {
                any_fired = true;
                ready_fds.push(pfd.fd);
            }
        }
        Ok(any_fired)
    }
}

#[cfg(not(target_os = "macos"))]
fn to_pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

#[cfg(target_os = "macos")]
const fn empty_kevent() -> libc::kevent {
    libc::kevent {
        ident: 0,
        filter: 0,
        flags: 0,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

#[cfg(target_os = "macos")]
fn to_kevent(w: FdWatch) -> libc::kevent {
    let flags = if w.enabled {
        libc::EV_ADD | libc::EV_ENABLE
    } else {
        libc::EV_ADD | libc::EV_DISABLE
    };
    libc::kevent {
        ident: w.fd as usize,
        filter: libc::EVFILT_READ,
        flags,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    }
}

#[cfg(target_os = "macos")]
fn delete_kevent_fd(kq: RawFd, fd: RawFd) {
    let ev = libc::kevent {
        ident: fd as usize,
        filter: libc::EVFILT_READ,
        flags: libc::EV_DELETE,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // With `nevents == 0`, `kevent` applies `changelist` immediately without
    // blocking and reports any `ENOENT`/`EBADF` via `-1` (harmlessly ignored).
    // SAFETY: `kq` is a live kqueue fd and `ev` is stack-valid.
    let _ = unsafe {
        libc::kevent(
            kq,
            &raw const ev,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
}

#[cfg(target_os = "macos")]
fn create_kqueue(pipe_rd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `kqueue` takes no arguments and returns a new fd or -1.
    let raw = unsafe { libc::kqueue() };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a fresh kqueue descriptor with sole ownership.
    let kq = unsafe { OwnedFd::from_raw_fd(raw) };
    super::set_cloexec(kq.as_raw_fd())?;
    let ev = to_kevent(FdWatch {
        fd: pipe_rd,
        token: 0,
        enabled: true,
    });
    // SAFETY: `kq` and `pipe_rd` are valid descriptors; `ev` is initialized.
    let ret = unsafe {
        libc::kevent(
            kq.as_raw_fd(),
            &raw const ev,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(kq)
}
