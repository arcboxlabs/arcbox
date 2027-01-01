//! Releasing what a computer holds: the three scopes a teardown comes in.
//!
//! Moved here from `sandbox::cleanup` by R3 PR-F1e, unchanged: these are the
//! bodies `Effect::SpawnRelease` names. `ReleaseScope::Runtime` is
//! [`release_runtime_resources`] (the failure path, and Stop, which keep the
//! record inspectable), `ReleaseScope::Full` is [`release_everything`] (a
//! removal, which also takes the retained pause state and the working
//! directory), and `ReleaseScope::KeepDisk` is the pause release next door in
//! [`super::pause`]. `sandbox::cleanup` still drives them until R3 PR-F2
//! flips the manager onto the actor.
//!
//! The ordering inside is load-bearing and shared by all three: the VMM must
//! be dead before the CoW teardown (`dmsetup remove` returns EBUSY while the
//! block device is open) and before the TAP goes (the ioctl fails while the
//! fd is held). Everything is `take()`n, so a release is idempotent and a
//! retry after a partial failure finishes the job — which is also what makes
//! preempting one safe.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use arcbox_vm_driver::ShutdownMode;
use arcbox_vm_driver::net::GuestNetwork;
use tracing::warn;

use crate::config::RuntimeConfig;
use crate::error::{ComputerError, Result};
use crate::lifecycle::runtime::ComputerRuntime;
use crate::sandbox;
use crate::sandbox::reconcile::POOL_SLOT_PREFIX;
use crate::snapshot_cow::CowManager;

/// Free every runtime resource a sandbox holds: the VMM process (SIGKILL +
/// bounded reap through the driver, which takes the area the VM's files
/// were staged into with it), the dm-snapshot CoW device, and the TAP + IP
/// allocation. Idempotent — every resource is `take()`n, so calling this
/// from both Stop and Remove is safe.
///
/// The ordering is load-bearing: the VMM must be dead before the CoW
/// teardown (`dmsetup remove` returns EBUSY while the block device is open)
/// and before TAP destruction (the ioctl fails while the fd is held).
pub async fn release_runtime_resources(
    id: &str,
    arc: &Arc<Mutex<ComputerRuntime>>,
    network: &Arc<dyn GuestNetwork>,
    cow_manager: &Arc<CowManager>,
) -> Result<()> {
    kill_computer_process(id, arc).await?;

    // Teardown dm-snapshot CoW device (must happen after the VMM exits
    // because it holds the block device open).
    {
        let cow_handle = arc.lock().unwrap().cow_handle.take();
        if let Some(handle) = cow_handle
            && let Err(error) = cow_manager.teardown_checked(&handle).await
        {
            arc.lock().unwrap().cow_handle = Some(handle);
            return Err(error.into());
        }
    }
    cow_manager.cleanup_setup_orphan(id).await?;

    // Release network resources (destroys TAP via ioctl).
    let lease = arc.lock().unwrap().network.take();
    if let Some(lease) = lease
        && let Err(error) = network.quarantine(lease.clone()).await
    {
        arc.lock().unwrap().network = Some(lease);
        return Err(error.into());
    }
    Ok(())
}

/// Id this computer's dm/CoW resources are named after.
///
/// A computer that adopted a pre-warmed pool slot (CORE-78) runs on the
/// slot's resources, so they are named after the slot and not after it.
pub fn resource_owner(id: &str, arc: &Arc<Mutex<ComputerRuntime>>) -> String {
    arc.lock()
        .unwrap()
        .pool_slot_id
        .clone()
        .unwrap_or_else(|| id.to_owned())
}

/// Kill the sandbox's VMM process and reap it: the driver's `discard`, a
/// SIGKILL plus a bounded wait for the reaper. Once the process is gone the
/// VM's handle only names a corpse — nothing dials, checkpoints or stops a
/// stopped, paused or failed sandbox — so it is dropped here too, the one
/// place both are let go.
///
/// **The driver takes the VM's staging area with the kill**, so anything
/// that has to outlive the VM leaves through `Staging::unstage_disk`
/// before this is called — which is what the pause release does with a
/// copy-mode rootfs.
///
/// A sandbox this process adopted rather than booted has no `PreparedVm` —
/// nothing hands the driver's grip on a *process* back across a restart — so
/// its VM is killed through the handle, which reaps as well. Without that
/// arm an adopted sandbox's Remove would report success while its VMM kept
/// running, and the dm device and TAP would then be torn out from under a
/// live guest.
///
/// Extracted so the pause path (which keeps the disk overlay) shares the exact
/// kill/reap discipline with full release. A failed reap (the driver's
/// bounded wait elapsed) restores whichever grip it took, and keeps the
/// handle, so a retry can finish the job. Idempotent — both are `take()`n,
/// and killing an exited VM just reports its status.
pub async fn kill_computer_process(id: &str, arc: &Arc<Mutex<ComputerRuntime>>) -> Result<()> {
    let (prepared, handle, vm_dir, adopted_dirs) = {
        let mut inst = arc.lock().unwrap();
        let vm_dir = inst.vm_dir.clone();
        let adopted_dirs = managed_sandboxes_dir(&vm_dir)
            .map_or_default(|sandboxes_dir| collect_adopted_pool_dirs(&inst, &sandboxes_dir));
        let prepared = inst.prepared.take();
        // Only the adopted case needs the handle: while a `PreparedVm` is
        // present it owns the process, and discarding it is the whole kill.
        let handle = prepared.is_none().then(|| inst.handle.clone()).flatten();
        (prepared, handle, vm_dir, adopted_dirs)
    };
    // Kill and await the exit outside the lock; the driver bounds the wait so
    // cleanup proceeds (and reports) even if the process is stuck in
    // uninterruptible sleep after SIGKILL.
    if let Some(prepared) = prepared {
        if let Err(error) = prepared.discard().await {
            arc.lock().unwrap().prepared = Some(prepared);
            return Err(ComputerError::Process(format!(
                "release the vmm of sandbox {id}: {error}"
            )));
        }
    } else if let Some(handle) = handle
        && let Err(error) = handle.shutdown(ShutdownMode::Kill).await
    {
        return Err(ComputerError::Process(format!(
            "release the adopted vmm of sandbox {id}: {error}"
        )));
    }
    {
        let mut inst = arc.lock().unwrap();
        inst.handle = None;
        inst.net_identity = None;
    }
    // A VM that adopted a pre-warmed pool slot may have kept its control
    // socket, logs, and host-staged rootfs in `sandboxes/pool-<id>` for the
    // VM's lifetime (e.g. HV). Once the VMM is dead and reaped, remove that
    // adopted slot directory so Stop, Pause, and Remove never leak it.
    if let Some(sandboxes_dir) = managed_sandboxes_dir(&vm_dir) {
        for dir in adopted_dirs {
            remove_managed_pool_dir(&dir, &vm_dir, &sandboxes_dir).await?;
        }
    }
    Ok(())
}

/// Everything a removal frees, on top of the runtime: the retained pause
/// state a Stop-style release deliberately keeps (CORE-21) and the working
/// directory itself.
///
/// The pause artefacts are found by name rather than by record — a
/// checkpoint an interrupted pause committed to the catalog but never
/// recorded durably is exactly the one nobody else will ever collect.
pub async fn release_everything(
    id: &str,
    arc: &Arc<Mutex<ComputerRuntime>>,
    network: &Arc<dyn GuestNetwork>,
    config: &Arc<RuntimeConfig>,
    cow_manager: &Arc<CowManager>,
    snapshots: &Arc<crate::snapshot::SnapshotCatalog>,
) -> Result<()> {
    let sandboxes_dir = PathBuf::from(&config.firecracker.data_dir).join("sandboxes");
    let vm_dir = sandboxes_dir.join(id);
    // Capture adopted pool slot runtime directories before
    // `release_runtime_resources` takes `prepared` and clears `handle`.
    let adopted_dirs = {
        let inst = arc.lock().unwrap();
        collect_adopted_pool_dirs(&inst, &sandboxes_dir)
    };

    release_runtime_resources(id, arc, network, cow_manager).await?;

    // Pause artifacts survive Stop-style release by design (CORE-21); Remove
    // is where they die: the retained disk overlay and the internal pause
    // checkpoint(s), including any leaked by an interrupted pause.
    cow_manager.remove_preserved_cow(id).await?;
    sandbox::pause::delete_pause_snapshots(snapshots, id)?;

    // Remove the sandbox working directory (sockets, logs, state journal)
    // and any distinct adopted pool slot directory that outlived claim.
    if let Err(e) = tokio::fs::remove_dir_all(&vm_dir).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(ComputerError::Io(e));
    }
    for dir in adopted_dirs {
        remove_managed_pool_dir(&dir, &vm_dir, &sandboxes_dir).await?;
    }
    Ok(())
}

fn managed_sandboxes_dir(vm_dir: &Path) -> Option<PathBuf> {
    let parent = vm_dir.parent()?;
    (parent.file_name() == Some(OsStr::new("sandboxes"))).then(|| parent.to_path_buf())
}

/// Collects candidate runtime directories for an adopted pool slot held by
/// `inst`: the driver record's `runtime_dir` (from `prepared` or `handle`,
/// read before killing clears both grips) plus `<sandboxes_dir>/<slot_id>`
/// when the VM was already stopped or adopted across a restart.
fn collect_adopted_pool_dirs(inst: &ComputerRuntime, sandboxes_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |dir: PathBuf| {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    };
    if let Some(prepared) = &inst.prepared {
        push_unique(prepared.record().runtime_dir);
    }
    if let Some(handle) = &inst.handle {
        push_unique(handle.record().runtime_dir);
    }
    if let Some(slot_id) = &inst.pool_slot_id {
        push_unique(sandboxes_dir.join(slot_id));
    }
    dirs
}

fn same_dir(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    std::fs::canonicalize(left)
        .ok()
        .zip(std::fs::canonicalize(right).ok())
        .is_some_and(|(l, r)| l == r)
}

fn is_same_as_vm_dir(dir: &Path, vm_dir: &Path) -> bool {
    if dir == vm_dir {
        return true;
    }
    let (Some(dir_name), Some(vm_name)) = (dir.file_name(), vm_dir.file_name()) else {
        return false;
    };
    if dir_name != vm_name {
        return false;
    }
    let (Some(dir_parent), Some(vm_parent)) = (dir.parent(), vm_dir.parent()) else {
        return false;
    };
    same_dir(dir_parent, vm_parent)
}

/// Resolves `dir` to a safe removal path directly inside `sandboxes_dir` iff
/// it names a distinct, validated `pool-*` slot directory with no traversal.
fn managed_pool_dir_target(dir: &Path, vm_dir: &Path, sandboxes_dir: &Path) -> Option<PathBuf> {
    if is_same_as_vm_dir(dir, vm_dir) {
        return None;
    }
    if dir
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return None;
    }
    let name = dir.file_name()?.to_str()?;
    if !name.starts_with(POOL_SLOT_PREFIX) || sandbox::validate_id("pool slot id", name).is_err() {
        return None;
    }
    let parent = dir.parent()?;
    if !same_dir(parent, sandboxes_dir) {
        return None;
    }
    let target = sandboxes_dir.join(name);
    if is_same_as_vm_dir(&target, vm_dir) {
        return None;
    }
    Some(target)
}

/// Safely removes an adopted pool slot runtime directory if it is distinct
/// from `vm_dir` and verified to be a real (non-symlink) `pool-*` directory
/// directly inside `sandboxes_dir`.
pub(super) async fn remove_managed_pool_dir(
    dir: &Path,
    vm_dir: &Path,
    sandboxes_dir: &Path,
) -> Result<()> {
    if is_same_as_vm_dir(dir, vm_dir) {
        return Ok(());
    }
    let Some(target) = managed_pool_dir_target(dir, vm_dir, sandboxes_dir) else {
        warn!(
            path = %dir.display(),
            sandboxes_dir = %sandboxes_dir.display(),
            "refusing to remove runtime dir outside managed pool slots"
        );
        return Ok(());
    };
    let meta = match tokio::fs::symlink_metadata(&target).await {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(ComputerError::Io(error)),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        warn!(
            path = %target.display(),
            "refusing to remove non-directory or symlinked pool slot path"
        );
        return Ok(());
    }
    if let Err(error) = tokio::fs::remove_dir_all(&target).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(ComputerError::Io(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use arcbox_vm_driver::testkit::{FakeDriver, FakeNetwork};
    use arcbox_vm_driver::{IsolationSpec, VmDriver as _, VmId};

    use super::*;
    use crate::sandbox::ComputerSpec;
    use crate::snapshot::SnapshotCatalog;
    use crate::snapshot_cow::CowOptions;

    fn test_config(data_dir: &Path) -> Arc<RuntimeConfig> {
        let mut config = RuntimeConfig::default();
        config.firecracker.data_dir = data_dir.to_string_lossy().into_owned();
        Arc::new(config)
    }

    async fn adopted_pool_runtime(
        data_dir: &Path,
        driver: &FakeDriver,
        sandbox_id: &str,
        slot_id: &str,
    ) -> (Arc<Mutex<ComputerRuntime>>, PathBuf, PathBuf) {
        let sandboxes_dir = data_dir.join("sandboxes");
        let vm_dir = sandboxes_dir.join(sandbox_id);
        let slot_dir = sandboxes_dir.join(slot_id);
        std::fs::create_dir_all(&vm_dir).unwrap();
        std::fs::create_dir_all(slot_dir.join("staged")).unwrap();
        std::fs::write(slot_dir.join("vmm.sock"), b"sock").unwrap();
        std::fs::write(slot_dir.join("vmm.log"), b"log").unwrap();
        std::fs::write(slot_dir.join("staged/rootfs.ext4"), b"disk").unwrap();

        let prepared: Arc<dyn arcbox_vm_driver::PreparedVm> = Arc::from(
            driver
                .prepare()
                .unwrap()
                .prepare(
                    &VmId::new(slot_id).unwrap(),
                    &IsolationSpec::None,
                    &slot_dir,
                )
                .await
                .unwrap(),
        );
        let mut runtime = ComputerRuntime::new(
            sandbox_id.to_owned(),
            ComputerSpec::default(),
            None,
            vm_dir.clone(),
        );
        runtime.prepared = Some(prepared);
        runtime.pool_slot_id = Some(slot_id.to_owned());
        (Arc::new(Mutex::new(runtime)), vm_dir, slot_dir)
    }

    #[tokio::test]
    async fn release_everything_removes_distinct_adopted_pool_dir() {
        let dir = tempfile::tempdir().unwrap();
        let driver = FakeDriver::new();
        let config = test_config(dir.path());
        let network: Arc<dyn GuestNetwork> = Arc::new(FakeNetwork::new());
        let cow = Arc::new(CowManager::new(CowOptions::new(&config.firecracker.data_dir)).unwrap());
        let snapshots = Arc::new(SnapshotCatalog::new(&config.firecracker.data_dir));

        let (runtime, vm_dir, slot_dir) =
            adopted_pool_runtime(dir.path(), &driver, "clone-1", "pool-abcd1234").await;

        release_everything("clone-1", &runtime, &network, &config, &cow, &snapshots)
            .await
            .unwrap();

        assert_eq!(
            driver.discarded_processes(),
            [VmId::new("pool-abcd1234").unwrap()]
        );
        assert!(!vm_dir.exists(), "sandbox working dir must be removed");
        assert!(
            !slot_dir.exists(),
            "distinct adopted pool slot dir must be removed on release"
        );
    }

    #[tokio::test]
    async fn stop_then_remove_cleans_adopted_pool_dir_without_removing_sandbox_dir() {
        let dir = tempfile::tempdir().unwrap();
        let driver = FakeDriver::new();
        let config = test_config(dir.path());
        let network: Arc<dyn GuestNetwork> = Arc::new(FakeNetwork::new());
        let cow = Arc::new(CowManager::new(CowOptions::new(&config.firecracker.data_dir)).unwrap());
        let snapshots = Arc::new(SnapshotCatalog::new(&config.firecracker.data_dir));

        let (runtime, vm_dir, slot_dir) =
            adopted_pool_runtime(dir.path(), &driver, "clone-2", "pool-ef567890").await;

        release_runtime_resources("clone-2", &runtime, &network, &cow)
            .await
            .unwrap();
        assert!(
            vm_dir.exists(),
            "Stop-style release must keep the sandbox's own working dir"
        );
        assert!(
            !slot_dir.exists(),
            "Stop-style release must clean the adopted pool dir once the VMM is dead"
        );

        release_everything("clone-2", &runtime, &network, &config, &cow, &snapshots)
            .await
            .unwrap();
        assert!(!vm_dir.exists());
    }

    #[tokio::test]
    async fn remove_managed_pool_dir_enforces_containment_and_rejects_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let sandboxes_dir = dir.path().join("sandboxes");
        let vm_dir = sandboxes_dir.join("sbx-1");
        let sibling_sandbox = sandboxes_dir.join("other-sbx");
        let outside_pool = dir.path().join("outside").join("pool-escape");
        let symlink_target = dir.path().join("protected");
        let symlink_pool = sandboxes_dir.join("pool-symlink");
        let valid_pool = sandboxes_dir.join("pool-valid123");

        for path in [
            &vm_dir,
            &sibling_sandbox,
            &outside_pool,
            &symlink_target,
            &valid_pool,
        ] {
            std::fs::create_dir_all(path).unwrap();
        }
        std::fs::write(symlink_target.join("keep"), b"safe").unwrap();
        symlink(&symlink_target, &symlink_pool).unwrap();

        let traversal = sandboxes_dir
            .join("pool-valid123")
            .join("..")
            .join("other-sbx");
        for rejected in [
            vm_dir.as_path(),
            sibling_sandbox.as_path(),
            outside_pool.as_path(),
            traversal.as_path(),
            symlink_pool.as_path(),
        ] {
            remove_managed_pool_dir(rejected, &vm_dir, &sandboxes_dir)
                .await
                .unwrap();
        }

        assert!(vm_dir.exists(), "own vm_dir must never be touched");
        assert!(
            sibling_sandbox.exists(),
            "non-pool sibling must be preserved"
        );
        assert!(
            outside_pool.exists(),
            "path outside sandboxes_dir must be preserved"
        );
        assert!(
            symlink_pool.symlink_metadata().is_ok() && symlink_target.join("keep").exists(),
            "symlinked pool path and its target must never be removed"
        );

        // Canonicalized parent paths (e.g. /private/var vs /var on macOS)
        // must still resolve and remove valid pool dirs cleanly.
        let canonical_valid = std::fs::canonicalize(&valid_pool).unwrap();
        remove_managed_pool_dir(&canonical_valid, &vm_dir, &sandboxes_dir)
            .await
            .unwrap();
        assert!(
            !valid_pool.exists(),
            "valid managed pool dir must be removed"
        );
    }
}
