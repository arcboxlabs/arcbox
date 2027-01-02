//! Docker socket symlink management.

use std::ffi::{CStr, OsStr};
use std::fs;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{self as unix_fs, MetadataExt};
use std::path::{Component, Path, PathBuf};

use arcbox_helper::HelperError;
use arcbox_helper::validate::SocketTarget;

use crate::server::fs_root;
use crate::server::mutations::cli::{Slot, prepare_symlink_slot, remove_owned_symlink};

const DOCKER_SOCK: &str = arcbox_constants::paths::privileged::DOCKER_SOCKET;

/// Creates a symlink at `/var/run/docker.sock` → `target` after verifying
/// that `target` resides inside `peer_uid`'s home directory and is owned by `peer_uid`.
pub fn link(target: &SocketTarget, peer_uid: u32) -> Result<(), HelperError> {
    let home = user_home_dir(peer_uid)?;
    link_at_for_user(&fs_root::resolve(DOCKER_SOCK), target, peer_uid, &home)
}

/// Removes the `/var/run/docker.sock` symlink only when ArcBox-owned.
pub fn unlink() -> Result<(), HelperError> {
    unlink_at(&fs_root::resolve(DOCKER_SOCK))
}

fn link_at_for_user(
    link_path: &Path,
    target: &SocketTarget,
    peer_uid: u32,
    home_dir: &Path,
) -> Result<(), HelperError> {
    let target_path = Path::new(target.as_str());
    verify_socket_target_owner(target_path, peer_uid, home_dir)?;
    link_verified_target(link_path, target_path)
}

fn link_verified_target(link_path: &Path, target_path: &Path) -> Result<(), HelperError> {
    let slot = prepare_symlink_slot(link_path, target_path, is_arcbox_socket_target).map_err(
        |e| match e {
            // Map generic "not a symlink" to the docker-specific variant so
            // `path` stays clean and Display carries the Desktop hint.
            HelperError::NotASymlink { path } => HelperError::DockerSocketOccupied { path },
            other => other,
        },
    )?;
    if slot == Slot::AlreadyCorrect {
        return Ok(());
    }

    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent).map_err(|e| HelperError::io("create_dir", parent, e))?;
    }

    unix_fs::symlink(target_path, link_path).map_err(|e| HelperError::io("symlink", link_path, e))
}

/// Looks up `uid`'s home directory using thread-safe `getpwuid_r(3)`.
fn user_home_dir(uid: u32) -> Result<PathBuf, HelperError> {
    let init_len = {
        // SAFETY: sysconf queries a kernel limit without memory unsafety.
        let configured = unsafe { libc::sysconf(libc::_SC_GETPW_R_SIZE_MAX) };
        if configured > 0 {
            usize::try_from(configured).unwrap_or(1024)
        } else {
            1024
        }
    };

    let mut buf = vec![0u8; init_len];
    loop {
        let mut pwd = MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd`, `buf`, and `result` are valid exclusively owned storage
        // for this call; `getpwuid_r` writes string fields into `buf`.
        let err = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &raw mut result,
            )
        };
        if err == libc::ERANGE {
            if buf.len() >= 1024 * 1024 {
                return Err(HelperError::other(format!(
                    "passwd entry for uid {uid} exceeded 1 MiB buffer"
                )));
            }
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if err != 0 {
            return Err(HelperError::other(format!(
                "getpwuid_r({uid}) failed: {}",
                std::io::Error::from_raw_os_error(err)
            )));
        }
        if result.is_null() {
            return Err(HelperError::validation(format!(
                "no user account found for peer uid {uid}"
            )));
        }
        // SAFETY: `result` is non-null and points to initialized `pwd`, whose
        // `pw_dir` points into live `buf`.
        let dir_ptr = unsafe { (*pwd.as_ptr()).pw_dir };
        if dir_ptr.is_null() {
            return Err(HelperError::validation(format!(
                "user account for uid {uid} has no home directory"
            )));
        }
        // SAFETY: `dir_ptr` is a NUL-terminated string inside `buf`.
        let dir_cstr = unsafe { CStr::from_ptr(dir_ptr) };
        if dir_cstr.to_bytes().is_empty() {
            return Err(HelperError::validation(format!(
                "user account for uid {uid} has an empty home directory"
            )));
        }
        return Ok(PathBuf::from(OsStr::from_bytes(dir_cstr.to_bytes())));
    }
}

/// Verifies that `target_path`'s canonicalized parent directory resides under
/// `peer_uid`'s home directory and is owned by `peer_uid` without group/world write bits.
fn verify_socket_target_owner(
    target_path: &Path,
    peer_uid: u32,
    home_dir: &Path,
) -> Result<(), HelperError> {
    let home_meta =
        fs::symlink_metadata(home_dir).map_err(|e| HelperError::io("stat", home_dir, e))?;
    if home_meta.uid() != peer_uid {
        return Err(HelperError::validation(format!(
            "home directory '{}' is not owned by uid {peer_uid}",
            home_dir.display()
        )));
    }
    let canonical_home =
        fs::canonicalize(home_dir).map_err(|e| HelperError::io("canonicalize", home_dir, e))?;

    let parent = target_path.parent().ok_or_else(|| {
        HelperError::validation(format!(
            "socket target '{}' has no parent directory",
            target_path.display()
        ))
    })?;

    // Walk up only over genuinely missing leaf directories (`NotFound` on
    // `symlink_metadata`, so dangling symlinks are caught rather than skipped).
    let mut existing = parent;
    let mut missing_tail = Vec::new();
    let existing_meta = loop {
        match fs::symlink_metadata(existing) {
            Ok(meta) => break meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let Some(Component::Normal(name)) = existing.components().next_back() else {
                    return Err(HelperError::validation(format!(
                        "socket target '{}' has invalid missing parent component",
                        target_path.display()
                    )));
                };
                missing_tail.push(name);
                existing = existing.parent().ok_or_else(|| {
                    HelperError::validation(format!(
                        "socket target '{}' has no existing ancestor",
                        target_path.display()
                    ))
                })?;
            }
            Err(e) => return Err(HelperError::io("stat", existing, e)),
        }
    };

    if existing_meta.file_type().is_symlink() {
        return Err(HelperError::validation(format!(
            "socket target parent '{}' must not be a symlink",
            existing.display()
        )));
    }

    let canonical_existing =
        fs::canonicalize(existing).map_err(|e| HelperError::io("canonicalize", existing, e))?;
    if !canonical_existing.starts_with(&canonical_home) {
        return Err(HelperError::validation(format!(
            "socket target '{}' resolves outside uid {peer_uid} home directory '{}'",
            target_path.display(),
            canonical_home.display()
        )));
    }

    let resolved_parent = missing_tail
        .into_iter()
        .rev()
        .fold(canonical_existing.clone(), |acc, seg| acc.join(seg));
    if resolved_parent == canonical_home || !resolved_parent.starts_with(&canonical_home) {
        return Err(HelperError::validation(format!(
            "socket target '{}' must reside inside uid {peer_uid} home directory",
            target_path.display()
        )));
    }

    // Verify ownership and write permissions on every existing directory from
    // `canonical_home` down to `canonical_existing`.
    let rel = canonical_existing
        .strip_prefix(&canonical_home)
        .map_err(|_| {
            HelperError::validation(format!(
                "socket target '{}' escaped home directory",
                target_path.display()
            ))
        })?;
    let mut cursor = canonical_home.clone();
    check_dir_owner(&cursor, peer_uid, false)?;
    for comp in rel.components() {
        cursor.push(comp);
        check_dir_owner(&cursor, peer_uid, true)?;
    }

    // If the target socket node itself already exists, it must not be a symlink
    // and must belong to `peer_uid`.
    match fs::symlink_metadata(target_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(HelperError::validation(format!(
                    "socket target '{}' must not be a symlink",
                    target_path.display()
                )));
            }
            if meta.uid() != peer_uid {
                return Err(HelperError::validation(format!(
                    "socket target '{}' is not owned by uid {peer_uid}",
                    target_path.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(HelperError::io("stat", target_path, e)),
    }

    Ok(())
}

fn check_dir_owner(
    dir: &Path,
    peer_uid: u32,
    disallow_group_write: bool,
) -> Result<(), HelperError> {
    let meta = fs::symlink_metadata(dir).map_err(|e| HelperError::io("stat", dir, e))?;
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Err(HelperError::validation(format!(
            "socket directory '{}' must be a real directory",
            dir.display()
        )));
    }
    if meta.uid() != peer_uid {
        return Err(HelperError::validation(format!(
            "socket directory '{}' is not owned by uid {peer_uid}",
            dir.display()
        )));
    }
    let mask = if disallow_group_write { 0o022 } else { 0o002 };
    if meta.mode() & mask != 0 {
        return Err(HelperError::validation(format!(
            "socket directory '{}' has unsafe write permissions ({:#o})",
            dir.display(),
            meta.mode() & 0o777
        )));
    }
    Ok(())
}

fn unlink_at(link_path: &Path) -> Result<(), HelperError> {
    remove_owned_symlink(link_path, is_arcbox_socket_target)
}

fn is_arcbox_socket_target(target: &Path) -> bool {
    target
        .to_str()
        .is_some_and(|s| s.parse::<SocketTarget>().is_ok())
}

#[cfg(test)]
mod tests {
    use super::{
        is_arcbox_socket_target, link_at_for_user, link_verified_target, unlink_at, user_home_dir,
    };
    use arcbox_helper::HelperError;
    use arcbox_helper::validate::SocketTarget;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::{Path, PathBuf};

    fn current_uid() -> u32 {
        // SAFETY: geteuid has no preconditions.
        unsafe { libc::geteuid() }
    }

    #[test]
    fn recognizes_arcbox_socket_paths() {
        assert!(is_arcbox_socket_target(Path::new(
            "/Users/alice/.arcbox/run/docker.sock"
        )));
        assert!(is_arcbox_socket_target(Path::new(
            "/Users/alice/.arcbox-dev/run/docker.sock"
        )));
    }

    #[test]
    fn rejects_foreign_socket_paths() {
        assert!(!is_arcbox_socket_target(Path::new("/var/run/docker.sock")));
        assert!(!is_arcbox_socket_target(Path::new("/tmp/evil.sock")));
    }

    #[test]
    fn link_replaces_arcbox_owned_only() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("docker.sock");
        let target = "/Users/alice/.arcbox/run/docker.sock"
            .parse::<SocketTarget>()
            .unwrap();

        symlink("/var/run/other.sock", &link).unwrap();
        let err = link_verified_target(&link, Path::new(target.as_str())).unwrap_err();
        assert!(matches!(err, HelperError::ForeignSymlink { .. }), "{err}");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("/var/run/other.sock")
        );

        fs::remove_file(&link).unwrap();
        symlink("/Users/alice/.arcbox/run/old.sock", &link).unwrap();
        link_verified_target(&link, Path::new(target.as_str())).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new(target.as_str()));
        link_verified_target(&link, Path::new(target.as_str())).unwrap();
    }

    #[test]
    fn unlink_removes_arcbox_owned_only() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("docker.sock");

        symlink("/Users/alice/.arcbox/run/docker.sock", &link).unwrap();
        unlink_at(&link).unwrap();
        assert!(!link.exists());

        symlink("/var/run/other.sock", &link).unwrap();
        unlink_at(&link).unwrap();
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    #[test]
    fn link_refuses_non_symlink_destination() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("docker.sock");
        fs::write(&link, b"real socket stand-in").unwrap();
        let target = "/Users/alice/.arcbox/run/docker.sock"
            .parse::<SocketTarget>()
            .unwrap();
        let err = link_verified_target(&link, Path::new(target.as_str())).unwrap_err();
        assert!(
            matches!(err, HelperError::DockerSocketOccupied { .. }),
            "{err}"
        );
        assert!(err.to_string().contains("Docker Desktop"), "{err}");
        if let HelperError::DockerSocketOccupied { path } = &err {
            assert!(!path.contains("Docker Desktop"), "{path}");
            assert!(path.ends_with("docker.sock"), "{path}");
        }
    }

    #[test]
    fn getpwuid_r_resolves_current_user_home() {
        let home = user_home_dir(current_uid()).expect("current uid must have a passwd entry");
        assert!(
            home.is_absolute(),
            "expected absolute home, got {}",
            home.display()
        );
        assert!(
            home.exists(),
            "home directory must exist: {}",
            home.display()
        );
    }

    #[test]
    fn link_enforces_peer_uid_and_canonical_home_containment() {
        let uid = current_uid();
        let real_home = user_home_dir(uid).unwrap();
        let sandbox = tempfile::tempdir().unwrap();
        let link = sandbox.path().join("docker.sock");

        // 1. Target inside another user's home directory is rejected.
        let other_target = "/Users/another_user_9f3c2a/.arcbox/run/docker.sock"
            .parse::<SocketTarget>()
            .unwrap();
        let err = link_at_for_user(&link, &other_target, uid, &real_home).unwrap_err();
        assert!(matches!(err, HelperError::Validation(_)), "{err}");
        assert!(!link.exists());

        // 2. Mismatched peer_uid against an existing home directory is rejected.
        let own_target = format!("{}/.arcbox/run/docker.sock", real_home.display())
            .parse::<SocketTarget>()
            .unwrap();
        let wrong_uid = uid.wrapping_add(1);
        let err = link_at_for_user(&link, &own_target, wrong_uid, &real_home).unwrap_err();
        assert!(matches!(err, HelperError::Validation(_)), "{err}");

        // 3. Symlinked parent directory escaping home is rejected.
        let fake_users = sandbox.path().join("Users");
        let fake_home = fake_users.join("tester");
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(fake_home.join(".arcbox")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::set_permissions(&fake_home, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(fake_home.join(".arcbox"), fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&outside, fake_home.join(".arcbox/run")).unwrap();

        let escaped = super::verify_socket_target_owner(
            &fake_home.join(".arcbox/run/docker.sock"),
            uid,
            &fake_home,
        )
        .unwrap_err();
        assert!(matches!(escaped, HelperError::Validation(_)), "{escaped}");

        // 4. World-writable socket directory inside home is rejected.
        fs::remove_file(fake_home.join(".arcbox/run")).unwrap();
        fs::create_dir_all(fake_home.join(".arcbox/run")).unwrap();
        fs::set_permissions(
            fake_home.join(".arcbox/run"),
            fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        let insecure = super::verify_socket_target_owner(
            &fake_home.join(".arcbox/run/docker.sock"),
            uid,
            &fake_home,
        )
        .unwrap_err();
        assert!(matches!(insecure, HelperError::Validation(_)), "{insecure}");

        // 5. Properly owned 0700 directory inside peer's home succeeds.
        fs::set_permissions(
            fake_home.join(".arcbox/run"),
            fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        super::verify_socket_target_owner(
            &fake_home.join(".arcbox/run/docker.sock"),
            uid,
            &fake_home,
        )
        .expect("owned 0700 directory under peer home must pass");
    }
}
