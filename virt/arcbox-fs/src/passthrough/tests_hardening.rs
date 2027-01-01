use std::ffi::OsStr;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Instant;

use tempfile::TempDir;

use crate::dispatcher::DaxFsExt;
use crate::fuse::open_flags::O_RDWR;
use crate::fuse::rename_flags::{RENAME_EXCHANGE, RENAME_NOREPLACE};

use super::*;

#[test]
fn leaf_symlinks_never_escape_share_root() {
    let share = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    let secret = outside.path().join("secret.txt");
    let pwned = outside.path().join("pwned.txt");
    std::fs::write(&secret, b"HOST_SECRET").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o644)).unwrap();

    let fs = PassthroughFs::new(share.path()).unwrap();
    let (esc_file, _) = fs
        .symlink(PassthroughFs::ROOT_INODE, OsStr::new("esc_file"), &secret)
        .unwrap();
    let (esc_dangling, _) = fs
        .symlink(PassthroughFs::ROOT_INODE, OsStr::new("esc_new"), &pwned)
        .unwrap();
    let (esc_dir, _) = fs
        .symlink(
            PassthroughFs::ROOT_INODE,
            OsStr::new("esc_dir"),
            outside.path(),
        )
        .unwrap();

    // Opening a symlink (read or write) or DAX-mapping it must fail.
    assert_eq!(fs.open(esc_file, 0).unwrap_err().to_errno(), libc::ELOOP);
    assert_eq!(
        fs.open(esc_file, O_RDWR).unwrap_err().to_errno(),
        libc::ELOOP
    );
    assert!(DaxFsExt::open_inode_for_dax(&fs, esc_file, false).is_err());

    // Creating over a dangling symlink must NOT create the outside target.
    assert!(
        fs.create(
            PassthroughFs::ROOT_INODE,
            OsStr::new("esc_new"),
            0o644,
            O_RDWR
        )
        .is_err()
    );
    assert!(
        !pwned.exists(),
        "dangling symlink target created outside share"
    );

    // Truncating via setattr on a symlink must fail and leave host secret intact.
    assert!(
        fs.setattr(esc_file, None, None, None, Some(0), None, None)
            .is_err()
    );
    assert_eq!(std::fs::read(&secret).unwrap(), b"HOST_SECRET");
    assert_eq!(
        std::fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o644
    );

    // Traversing a directory symlink via lookup/opendir/create must fail.
    assert_eq!(
        fs.lookup(esc_dir, OsStr::new("secret.txt"))
            .unwrap_err()
            .to_errno(),
        libc::ENOTDIR
    );
    assert_eq!(fs.opendir(esc_dir).unwrap_err().to_errno(), libc::ENOTDIR);
    assert_eq!(
        fs.create(esc_dir, OsStr::new("drop.txt"), 0o644, O_RDWR)
            .unwrap_err()
            .to_errno(),
        libc::ENOTDIR
    );
    assert!(!outside.path().join("drop.txt").exists());

    // Access on a dangling symlink checks the link node itself without probing host targets.
    assert!(fs.access(esc_dangling, libc::F_OK as u32).is_ok());

    // Xattr on symlink never modifies the external target file.
    let _ = fs.setxattr(esc_file, OsStr::new("user.arcbox"), b"tag", 0);
    let secret_cstr = std::ffi::CString::new(secret.to_str().unwrap()).unwrap();
    #[cfg(target_os = "macos")]
    // SAFETY: `secret_cstr` and attribute name are NUL-terminated.
    let xret = unsafe {
        libc::getxattr(
            secret_cstr.as_ptr(),
            c"user.arcbox".as_ptr(),
            std::ptr::null_mut(),
            0,
            0,
            0,
        )
    };
    #[cfg(target_os = "linux")]
    // SAFETY: `secret_cstr` and attribute name are NUL-terminated.
    let xret = unsafe {
        libc::getxattr(
            secret_cstr.as_ptr(),
            c"user.arcbox".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    assert!(
        xret < 0,
        "host target outside share must never receive symlink xattr"
    );
}

#[test]
fn intermediate_directory_swapped_to_symlink_blocks_traversal() {
    let share = TempDir::new().unwrap();
    let outside = TempDir::new().unwrap();
    std::fs::write(outside.path().join("victim.txt"), b"OUTSIDE_DATA").unwrap();

    let fs = PassthroughFs::new(share.path()).unwrap();
    let (sub_ino, _) = fs
        .mkdir(PassthroughFs::ROOT_INODE, OsStr::new("sub"), 0o755)
        .unwrap();
    std::fs::write(share.path().join("sub/victim.txt"), b"INSIDE_DATA").unwrap();
    let (victim_ino, _) = fs.lookup(sub_ino, OsStr::new("victim.txt")).unwrap();

    // Simulate external/race swap replacing `share/sub` directory with a symlink to `outside`.
    std::fs::remove_dir_all(share.path().join("sub")).unwrap();
    std::os::unix::fs::symlink(outside.path(), share.path().join("sub")).unwrap();

    assert!(fs.lookup(sub_ino, OsStr::new("victim.txt")).is_err());
    assert!(
        fs.create(sub_ino, OsStr::new("evil.txt"), 0o644, O_RDWR)
            .is_err()
    );
    assert!(fs.open(victim_ino, 0).is_err());
    assert!(fs.getattr(victim_ino).is_err());
    assert!(
        fs.setattr(victim_ino, None, None, None, Some(0), None, None)
            .is_err()
    );
    assert!(fs.opendir(sub_ino).is_err());
    assert!(DaxFsExt::open_inode_for_dax(&fs, victim_ino, false).is_err());

    assert!(!outside.path().join("evil.txt").exists());
    assert_eq!(
        std::fs::read(outside.path().join("victim.txt")).unwrap(),
        b"OUTSIDE_DATA"
    );
}

#[test]
fn directory_rename_cascades_to_all_descendants_and_supports_rename2() {
    let (temp, fs) = (TempDir::new().unwrap(), None::<()>);
    let _ = fs;
    let fs = PassthroughFs::new(temp.path()).unwrap();

    let (a_ino, _) = fs
        .mkdir(PassthroughFs::ROOT_INODE, OsStr::new("a"), 0o755)
        .unwrap();
    let (b_ino, _) = fs.mkdir(a_ino, OsStr::new("b"), 0o755).unwrap();
    let (c_ino, _) = fs.mkdir(b_ino, OsStr::new("c"), 0o755).unwrap();
    let (deep_ino, _, fh) = fs
        .create(c_ino, OsStr::new("deep.txt"), 0o644, O_RDWR)
        .unwrap();
    fs.write(fh, 0, b"deep-payload", 0).unwrap();
    fs.release(fh).unwrap();

    let (sib_dir, _) = fs
        .mkdir(PassthroughFs::ROOT_INODE, OsStr::new("a_sibling"), 0o755)
        .unwrap();
    let (sib_file, _, sfh) = fs
        .create(sib_dir, OsStr::new("keep.txt"), 0o644, O_RDWR)
        .unwrap();
    fs.write(sfh, 0, b"sibling", 0).unwrap();
    fs.release(sfh).unwrap();

    let (dest_ino, _) = fs
        .mkdir(PassthroughFs::ROOT_INODE, OsStr::new("dest"), 0o755)
        .unwrap();

    // Move entire `a` subtree under `dest/moved_a`.
    fs.rename(
        PassthroughFs::ROOT_INODE,
        OsStr::new("a"),
        dest_ino,
        OsStr::new("moved_a"),
        0,
    )
    .unwrap();

    assert_eq!(fs.getattr(deep_ino).unwrap().size, 12);
    let rfh = fs.open(deep_ino, 0).unwrap();
    assert_eq!(fs.read(rfh, 0, 64).unwrap(), b"deep-payload");
    fs.release(rfh).unwrap();
    assert!(DaxFsExt::open_inode_for_dax(&fs, deep_ino, false).is_ok());

    let (_nested, _) = fs.mkdir(c_ino, OsStr::new("post_move"), 0o755).unwrap();
    assert!(temp.path().join("dest/moved_a/b/c/post_move").is_dir());

    // Sibling prefix `a_sibling` must not be corrupted by `a` rename.
    let srfh = fs.open(sib_file, 0).unwrap();
    assert_eq!(fs.read(srfh, 0, 64).unwrap(), b"sibling");
    fs.release(srfh).unwrap();

    // RENAME_NOREPLACE refuses to overwrite existing directory/file; RENAME_EXCHANGE swaps subtrees.
    assert_eq!(
        fs.rename(
            dest_ino,
            OsStr::new("moved_a"),
            PassthroughFs::ROOT_INODE,
            OsStr::new("a_sibling"),
            RENAME_NOREPLACE,
        )
        .unwrap_err()
        .to_errno(),
        libc::EEXIST
    );
    fs.rename(
        dest_ino,
        OsStr::new("moved_a"),
        PassthroughFs::ROOT_INODE,
        OsStr::new("a_sibling"),
        RENAME_EXCHANGE,
    )
    .unwrap();
    let rfh2 = fs.open(deep_ino, 0).unwrap();
    assert_eq!(fs.read(rfh2, 0, 64).unwrap(), b"deep-payload");
    fs.release(rfh2).unwrap();
    let srfh2 = fs.open(sib_file, 0).unwrap();
    assert_eq!(fs.read(srfh2, 0, 64).unwrap(), b"sibling");
    fs.release(srfh2).unwrap();
}

#[test]
fn forget_evicts_zero_ref_inodes_resists_u64_max_dos_and_keeps_hardlinks() {
    let temp = TempDir::new().unwrap();
    std::fs::write(temp.path().join("one.txt"), b"1").unwrap();
    std::fs::write(temp.path().join("two.txt"), b"2").unwrap();
    let fs = Arc::new(PassthroughFs::new(temp.path()).unwrap());

    // Single lookup + forget(1) must evict the inode instead of leaking it.
    let (ino1, _) = fs
        .lookup(PassthroughFs::ROOT_INODE, OsStr::new("one.txt"))
        .unwrap();
    fs.forget(ino1, 1);
    assert!(fs.getattr(ino1).is_err(), "forgotten inode must be evicted");

    // Re-lookup allocates a fresh inode ID.
    let (ino1_again, _) = fs
        .lookup(PassthroughFs::ROOT_INODE, OsStr::new("one.txt"))
        .unwrap();
    assert_ne!(ino1_again, ino1);

    // `nlookup = u64::MAX` must saturate in O(1) without hanging or evicting ROOT_INODE.
    let started = Instant::now();
    fs.forget(ino1_again, u64::MAX);
    fs.forget(PassthroughFs::ROOT_INODE, u64::MAX);
    assert!(started.elapsed().as_millis() < 100);
    assert!(fs.getattr(ino1_again).is_err());
    assert!(fs.getattr(PassthroughFs::ROOT_INODE).is_ok());

    // Hardlink alias survives primary path unlink and shares O(1) reverse-indexed nodeid.
    let (two_ino, _) = fs
        .lookup(PassthroughFs::ROOT_INODE, OsStr::new("two.txt"))
        .unwrap();
    let (alias_ino, _) = fs
        .link(
            two_ino,
            PassthroughFs::ROOT_INODE,
            OsStr::new("two_link.txt"),
        )
        .unwrap();
    assert_eq!(alias_ino, two_ino);
    fs.unlink(PassthroughFs::ROOT_INODE, OsStr::new("two.txt"))
        .unwrap();
    let fh = fs.open(two_ino, 0).unwrap();
    assert_eq!(fs.read(fh, 0, 16).unwrap(), b"2");
    fs.release(fh).unwrap();
    let (looked_up_alias, _) = fs
        .lookup(PassthroughFs::ROOT_INODE, OsStr::new("two_link.txt"))
        .unwrap();
    assert_eq!(looked_up_alias, two_ino);

    // Concurrent lookup/forget race test.
    std::fs::write(temp.path().join("race.txt"), b"race").unwrap();
    let workers: Vec<_> = (0..6)
        .map(|_| {
            let fs = Arc::clone(&fs);
            std::thread::spawn(move || {
                for _ in 0..200 {
                    if let Ok((ino, _)) =
                        fs.lookup(PassthroughFs::ROOT_INODE, OsStr::new("race.txt"))
                    {
                        fs.forget(ino, 1);
                    }
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
}
