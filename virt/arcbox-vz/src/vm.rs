//! Virtual machine runtime.

use crate::device::MemoryBalloonDevice;
use crate::error::{VZError, VZResult};
use crate::shim_ffi::StateCb;
use crate::socket::VirtioSocketDevice;
use std::ffi::c_void;
use std::path::Path;
use tokio::sync::oneshot;

/// The execution state of a virtual machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum VirtualMachineState {
    /// The VM is stopped.
    Stopped = 0,
    /// The VM is running.
    Running = 1,
    /// The VM is paused.
    Paused = 2,
    /// The VM is in an error state.
    Error = 3,
    /// The VM is starting.
    Starting = 4,
    /// The VM is pausing.
    Pausing = 5,
    /// The VM is resuming.
    Resuming = 6,
    /// The VM is stopping.
    Stopping = 7,
    /// The VM is saving state (macOS 14+).
    Saving = 8,
    /// The VM is restoring state (macOS 14+).
    Restoring = 9,
}

impl From<i64> for VirtualMachineState {
    fn from(value: i64) -> Self {
        match value {
            0 => Self::Stopped,
            1 => Self::Running,
            2 => Self::Paused,
            3 => Self::Error,
            4 => Self::Starting,
            5 => Self::Pausing,
            6 => Self::Resuming,
            7 => Self::Stopping,
            8 => Self::Saving,
            9 => Self::Restoring,
            _ => Self::Error,
        }
    }
}

/// A running virtual machine.
///
/// This represents a VM that has been created from a `VirtualMachineConfiguration`.
/// Use the async methods to control the VM lifecycle.
pub struct VirtualMachine {
    /// ABXVMBox handle pairing the VM with its serial queue.
    vm_box: *mut c_void,
}

// SAFETY: The box handle is only used through the shim, which serializes all
// VZ operations — including construction and final release — on the VM's
// serial queue.
unsafe impl Send for VirtualMachine {}
// SAFETY: See above — every operation dispatches onto the VM's serial queue.
unsafe impl Sync for VirtualMachine {}

/// Shim lifecycle-completion trampoline: consumes the boxed sender exactly once.
pub(crate) unsafe extern "C" fn state_trampoline(ctx: *mut c_void, err: *mut std::ffi::c_char) {
    // SAFETY: ctx is the Box<Sender> leaked by the caller; the shim
    // guarantees exactly-once invocation. err is null or a shim string that
    // take_error_string frees.
    unsafe {
        let sender = Box::from_raw(ctx.cast::<oneshot::Sender<Result<(), String>>>());
        let result = if err.is_null() {
            Ok(())
        } else {
            Err(crate::shim_ffi::take_error_string(err))
        };
        let _ = sender.send(result);
    }
}

/// Schedules a precondition-checked lifecycle operation on the VM's serial
/// queue synchronously, returning the completion receiver so no raw pointer
/// lives across an `.await` point.
///
/// When `schedule` returns `false`, the precondition failed inside the same
/// `queue.sync` closure, no callback will fire, and `ctx` is reclaimed
/// immediately to return [`VZError::InvalidState`].
fn schedule_checked_state_op(
    expected: &'static str,
    schedule: impl FnOnce(*mut i64, *mut c_void, StateCb) -> bool,
) -> VZResult<oneshot::Receiver<Result<(), String>>> {
    let (tx, rx) = oneshot::channel::<Result<(), String>>();
    let ctx: *mut c_void = Box::into_raw(Box::new(tx)).cast();
    let mut actual_state: i64 = 0;

    if !schedule(&raw mut actual_state, ctx, state_trampoline) {
        // SAFETY: `schedule` returned false without scheduling a completion,
        // so `state_trampoline` will never run and we still own `ctx`.
        unsafe {
            drop(Box::from_raw(
                ctx.cast::<oneshot::Sender<Result<(), String>>>(),
            ));
        }
        return Err(VZError::InvalidState {
            expected: expected.into(),
            actual: format!("state={:?}", VirtualMachineState::from(actual_state)),
        });
    }

    Ok(rx)
}

impl VirtualMachine {
    /// Wraps the +1 `ABXVMBox` handle produced by the shim.
    ///
    /// This is called internally by `VirtualMachineConfiguration::build()`.
    pub(crate) fn from_box(vm_box: *mut c_void) -> Self {
        Self { vm_box }
    }

    /// Returns the `ABXVMBox` handle for shim calls that target this VM
    /// (e.g. installer construction).
    pub(crate) fn vm_box(&self) -> *mut c_void {
        self.vm_box
    }

    /// Returns the current state of the VM.
    pub fn state(&self) -> VirtualMachineState {
        // SAFETY: vm_box is a valid handle; the shim queue-syncs the read.
        VirtualMachineState::from(unsafe { crate::shim_ffi::abx_vm_state(self.vm_box) })
    }

    /// Returns whether the VM can be stopped.
    pub fn can_stop(&self) -> bool {
        // SAFETY: vm_box is a valid handle; the shim queue-syncs the read.
        unsafe { crate::shim_ffi::abx_vm_can_stop(self.vm_box) }
    }

    /// Returns whether the VM can be paused.
    pub fn can_pause(&self) -> bool {
        // SAFETY: vm_box is a valid handle; the shim queue-syncs the read.
        unsafe { crate::shim_ffi::abx_vm_can_pause(self.vm_box) }
    }

    /// Returns whether the VM can be resumed.
    pub fn can_resume(&self) -> bool {
        // SAFETY: vm_box is a valid handle; the shim queue-syncs the read.
        unsafe { crate::shim_ffi::abx_vm_can_resume(self.vm_box) }
    }

    /// Starts the virtual machine.
    ///
    /// This is an async operation that completes when the VM reaches
    /// the Running state.
    pub async fn start(&self) -> VZResult<()> {
        let rx = schedule_checked_state_op("can_start=true", |actual, ctx, cb| {
            // SAFETY: vm_box is valid; if true is returned, ctx ownership
            // transfers to the exactly-once trampoline.
            unsafe { crate::shim_ffi::abx_vm_start(self.vm_box, actual, ctx, cb) }
        })?;

        let result = rx.await.map_err(|_| VZError::Internal {
            code: -1,
            message: "Start operation cancelled".into(),
        })?;

        result.map_err(|msg| VZError::Internal {
            code: -1,
            message: format!("VM start failed: {msg}"),
        })
    }

    /// Stops the virtual machine.
    ///
    /// **Warning**: This is a destructive operation. It stops the VM without
    /// giving the guest a chance to stop cleanly. Use `request_stop()` for
    /// a graceful shutdown.
    pub async fn stop(&self) -> VZResult<()> {
        let rx = schedule_checked_state_op("can_stop=true", |actual, ctx, cb| {
            // SAFETY: vm_box is valid; precondition check and stop happen
            // atomically inside one queue.sync in the shim.
            unsafe { crate::shim_ffi::abx_vm_stop(self.vm_box, actual, ctx, cb) }
        })?;

        let result = rx.await.map_err(|_| VZError::Internal {
            code: -1,
            message: "Stop operation cancelled".into(),
        })?;
        result.map_err(|msg| VZError::OperationFailed(format!("VM stop failed: {msg}")))
    }

    /// Pauses the virtual machine.
    ///
    /// The VM must be in the Running state. After pausing, the VM will be
    /// in the Paused state and can be resumed with `resume()`.
    pub async fn pause(&self) -> VZResult<()> {
        let rx = schedule_checked_state_op("can_pause=true", |actual, ctx, cb| {
            // SAFETY: vm_box is valid; precondition check and pause happen
            // atomically inside one queue.sync in the shim.
            unsafe { crate::shim_ffi::abx_vm_pause(self.vm_box, actual, ctx, cb) }
        })?;

        let result = rx.await.map_err(|_| VZError::Internal {
            code: -1,
            message: "Pause operation cancelled".into(),
        })?;
        result.map_err(|msg| VZError::OperationFailed(format!("VM pause failed: {msg}")))
    }

    /// Resumes a paused virtual machine.
    ///
    /// The VM must be in the Paused state. After resuming, the VM will
    /// return to the Running state.
    pub async fn resume(&self) -> VZResult<()> {
        let rx = schedule_checked_state_op("can_resume=true", |actual, ctx, cb| {
            // SAFETY: vm_box is valid; precondition check and resume happen
            // atomically inside one queue.sync in the shim.
            unsafe { crate::shim_ffi::abx_vm_resume(self.vm_box, actual, ctx, cb) }
        })?;

        let result = rx.await.map_err(|_| VZError::Internal {
            code: -1,
            message: "Resume operation cancelled".into(),
        })?;
        result.map_err(|msg| VZError::OperationFailed(format!("VM resume failed: {msg}")))
    }

    /// Saves a paused VM's state, including guest RAM, to `path` (macOS 14+).
    ///
    /// The VM stays paused. Disk images are not part of the state: copy them
    /// while the VM is paused.
    ///
    /// # Errors
    ///
    /// Returns an error when the VM is not paused or the save fails;
    /// [`VZError::SessionLocked`] when it failed while the console session
    /// was locked ([`crate::SessionState`]).
    pub fn save_state<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> impl std::future::Future<Output = VZResult<()>> + Send + use<P> {
        let scheduled = self.schedule_state_file_op(
            path.as_ref(),
            "Paused",
            crate::shim_ffi::abx_vm_save_state,
        );
        async move { Self::await_state_file_op(scheduled?, "save").await }
    }

    /// Restores state saved by [`Self::save_state`] into this VM, which must
    /// never have been started (macOS 14+). The VM is left paused; call
    /// [`Self::resume`].
    ///
    /// The configuration must match the saving VM's, including the
    /// platform's machine identifier.
    ///
    /// # Errors
    ///
    /// Returns an error when the VM is not stopped or the restore fails;
    /// [`VZError::SessionLocked`] when it failed while the console session
    /// was locked.
    pub fn restore_state<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> impl std::future::Future<Output = VZResult<()>> + Send + use<P> {
        let scheduled = self.schedule_state_file_op(
            path.as_ref(),
            "Stopped",
            crate::shim_ffi::abx_vm_restore_state,
        );
        async move { Self::await_state_file_op(scheduled?, "restore").await }
    }

    fn schedule_state_file_op(
        &self,
        path: &Path,
        expected: &'static str,
        op: unsafe extern "C" fn(
            *mut c_void,
            *const std::ffi::c_char,
            *mut i64,
            *mut c_void,
            StateCb,
        ) -> bool,
    ) -> VZResult<oneshot::Receiver<Result<(), String>>> {
        let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| {
            VZError::InvalidConfiguration(format!("path contains NUL: {}", path.display()))
        })?;
        schedule_checked_state_op(expected, |actual, ctx, cb| {
            // SAFETY: vm_box is valid; c_path outlives the synchronous call
            // (the shim copies it into a URL before returning); state check
            // and save/restore run atomically in one queue.sync.
            unsafe { op(self.vm_box, c_path.as_ptr(), actual, ctx, cb) }
        })
    }

    async fn await_state_file_op(
        rx: oneshot::Receiver<Result<(), String>>,
        what: &'static str,
    ) -> VZResult<()> {
        let result = rx.await.map_err(|_| VZError::Internal {
            code: -1,
            message: format!("{what} operation cancelled"),
        })?;
        result.map_err(|msg| {
            let message = format!("VM {what} failed: {msg}");
            // VZ reports a Secure Enclave refusal only as "permission
            // denied"; the session at the time of the failure is what says
            // whether the lock was the cause.
            match crate::SessionState::current() {
                crate::SessionState::Unlocked => VZError::OperationFailed(message),
                state => VZError::SessionLocked { state, message },
            }
        })
    }

    /// Requests a graceful stop, asking the guest to shut down cleanly.
    ///
    /// Unlike [`stop`](Self::stop), this gives the guest a chance to shut down. The
    /// request is issued on the VM's queue and returns once accepted; the VM
    /// transitions to `Stopped` asynchronously (poll [`state`](Self::state)).
    ///
    /// # Errors
    ///
    /// Returns an error if the guest cannot be asked to stop (for example, the VM is
    /// not running).
    pub fn request_stop(&self) -> VZResult<()> {
        // SAFETY: vm_box is valid; on failure the shim writes a strdup'd
        // message that take_error_string frees.
        unsafe {
            let mut error: *mut std::ffi::c_char = std::ptr::null_mut();
            if crate::shim_ffi::abx_vm_request_stop(self.vm_box, &raw mut error) {
                Ok(())
            } else {
                Err(VZError::OperationFailed(
                    crate::shim_ffi::take_error_string(error),
                ))
            }
        }
    }

    /// Returns the socket devices configured on this VM.
    ///
    /// These can be used for vsock communication with the guest.
    pub fn socket_devices(&self) -> Vec<VirtioSocketDevice> {
        // SAFETY: vm_box is valid; the shim queue-syncs the reads and hands
        // out +1 ABXSocketDeviceBox handles.
        unsafe {
            let count = crate::shim_ffi::abx_vm_socket_device_count(self.vm_box);
            (0..count)
                .filter_map(|i| {
                    let device_box = crate::shim_ffi::abx_vm_socket_device_at(self.vm_box, i);
                    (!device_box.is_null()).then(|| VirtioSocketDevice::from_box(device_box))
                })
                .collect()
        }
    }

    /// Returns the memory balloon devices configured on this VM.
    ///
    /// These can be used for dynamic memory management between host and guest.
    #[must_use]
    pub fn memory_balloon_devices(&self) -> Vec<MemoryBalloonDevice> {
        // SAFETY: vm_box is valid; the shim queue-syncs the reads and hands
        // out +1 ABXBalloonBox handles.
        unsafe {
            let count = crate::shim_ffi::abx_vm_balloon_count(self.vm_box);
            (0..count)
                .filter_map(|i| {
                    let balloon_box = crate::shim_ffi::abx_vm_balloon_at(self.vm_box, i);
                    (!balloon_box.is_null()).then(|| MemoryBalloonDevice::from_box(balloon_box))
                })
                .collect()
        }
    }

    /// Returns the first memory balloon device, if any.
    ///
    /// This is a convenience method for VMs with a single balloon device.
    #[must_use]
    pub fn first_balloon_device(&self) -> Option<MemoryBalloonDevice> {
        self.memory_balloon_devices().into_iter().next()
    }
}

impl Drop for VirtualMachine {
    fn drop(&mut self) {
        // `ABXVMBox.deinit` synchronously dispatches the final `VZVirtualMachine`
        // release onto the VM's serial queue (`ABX-415`).
        if !self.vm_box.is_null() {
            // SAFETY: releasing the +1 box handle returned by the shim.
            unsafe { crate::shim_ffi::abx_object_release(self.vm_box) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr;

    #[test]
    fn checked_state_op_reclaims_context_and_reports_state_on_precondition_failure() {
        let err = schedule_checked_state_op("can_pause=true", |actual, _ctx, _cb| {
            // SAFETY: `actual` points to the stack `actual_state` in `schedule_checked_state_op`.
            unsafe { *actual = VirtualMachineState::Stopped as i64 };
            false
        })
        .expect_err("failed precondition must return InvalidState");

        match err {
            VZError::InvalidState { expected, actual } => {
                assert_eq!(expected, "can_pause=true");
                assert_eq!(actual, "state=Stopped");
            }
            other => panic!("expected InvalidState, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn checked_state_op_delivers_trampoline_success() {
        let rx = schedule_checked_state_op("can_start=true", |_actual, ctx, cb| {
            // SAFETY: `ctx` is a valid boxed oneshot sender and `cb` is invoked once.
            unsafe { cb(ctx, ptr::null_mut()) };
            true
        })
        .expect("scheduled op should return receiver");
        let res = rx.await.expect("scheduled op should resolve");
        assert!(res.is_ok());
    }
}
