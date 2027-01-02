# ArcBox Storage

This crate owns persistent identity and formatting authority for the System VM's Btrfs data image and ext4 metadata image. The host provisions and verifies images. The guest verifies filesystem identity and consumes a new image's formatting authority.

```rust,no_run
use std::path::Path;

let manifest = arcbox_storage::prepare_pair(
    Path::new("data/docker.img"),
    Path::new("data/docker-meta.img"),
    8 * 1024_u64.pow(4),
    2 * 1024_u64.pow(3),
)?;
manifest.verify_images(Path::new("data"))?;
# Ok::<(), arcbox_storage::Error>(())
```

The manifest records both image basenames, host file identities, filesystem UUIDs, and initialization state. `New` authorizes formatting only when the attached block device has the matching provisioning header. The guest persists `Formatting` before invoking the formatter with the recorded UUID. The guest then verifies the UUID and persists `Ready`. A failed format cannot regain authority. After an interruption, a matching filesystem can advance from `Formatting` to `Ready` without another format attempt; an unrecognized filesystem requires recovery.

`prepare_pair` creates new images at private staging paths and persists the manifest before publishing the final names. An interrupted publication resumes only from staged images with the recorded file identity and provisioning header. Staging files left by a crash before the manifest save have no authority and remain untouched. Existing images with unknown signatures are preserved. A recorded pair with a missing or replaced member is rejected unless its original staged image remains. Valid older pairs can be adopted. A Btrfs-only installation enters `LegacyMigration`; the guest must verify populated original metadata before advancing to `Migrating`. A missing metadata image after prior migration cannot silently produce empty Docker state. `Paired` records that both filesystems and their metadata mappings are ready.

Preserve both stopped images and the manifest before recovery. `rebind_images` verifies a recovery copy against the recorded filesystem UUIDs before replacing its host file identities. The caller must save that manifest in the copy's directory. `rebind_pair` does the same for the live pair in place: a copy, cross-volume move, or backup restore gives both images new inodes while their filesystems stay the same. The daemon calls it only after it has preserved the pair and its manifest and the offline check of the copies has passed. Before that check, recovery uses `verify_pair_filesystems`, which checks the manifest paths and both filesystem UUIDs but not the host identities. When a host volume remounts with a different `st_dev` across a reboot or OS upgrade while both regular image files keep their recorded inodes on the shared host device and match their recorded filesystem UUIDs (or new-volume provisioning headers), `prepare_pair`, `verify_pair`, and `verify_images` atomically update the manifest's `device` fields under `*.storage.lock` without requiring recovery. A filesystem signature alone never authorizes formatting. Do not clear a manifest or change its state to bypass recovery.

A recognized older Btrfs and ext4 pair enters `LegacyPair`, because filesystem signatures do not prove that metadata migration finished. Before binding entries, the guest requires every destination to exist. Missing destinations require explicit recovery: old empty entries left no retired marker, so even a populated source without a `.pre-ext4` backup can contain stale data from a later Btrfs-only boot. The guest preserves that source and does not treat it as migration authority. The manifest advances to `Paired` only after every metadata mapping is prepared.
