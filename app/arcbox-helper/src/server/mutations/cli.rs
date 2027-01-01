//! CLI tool symlink management in `/usr/local/bin/`.
//!
//! Creates symlinks like `/usr/local/bin/docker` → `.app/Contents/MacOS/xbin/docker`
//! so Docker CLI tools from the app bundle are available system-wide.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{self as unix_fs, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use arcbox_constants::paths::is_arcbox_owned;
use arcbox_helper::HelperError;
use arcbox_helper::validate::{CliName, CliTarget};

use crate::server::fs_root;

/// Default install prefix for system-wide CLI symlinks.
const CLI_BIN_DIR: &str = "/usr/local/bin";

/// Creates `/usr/local/bin/{name}` → `target`.
pub fn link(name: &CliName, target: &CliTarget) -> Result<(), HelperError> {
    link_at(&fs_root::resolve(CLI_BIN_DIR), name, target)
}

/// Removes `/usr/local/bin/{name}` if it is a symlink pointing inside an ArcBox bundle.
pub fn unlink(name: &CliName) -> Result<(), HelperError> {
    unlink_at(&fs_root::resolve(CLI_BIN_DIR), name)
}

fn link_at(bin_dir: &Path, name: &CliName, target: &CliTarget) -> Result<(), HelperError> {
    let link_path = bin_dir.join(name.as_str());
    let target_path = Path::new(target.as_str());

    let verified_target = ensure_safe_cli_target(target_path, target)?;
    if prepare_symlink_slot(&link_path, &verified_target, is_arcbox_owned)? == Slot::AlreadyCorrect
    {
        return Ok(());
    }

    fs::create_dir_all(bin_dir).map_err(|e| HelperError::io("create_dir", bin_dir, e))?;

    unix_fs::symlink(&verified_target, &link_path)
        .map_err(|e| HelperError::io("symlink", &link_path, e))
}

fn unlink_at(bin_dir: &Path, name: &CliName) -> Result<(), HelperError> {
    remove_owned_symlink(&bin_dir.join(name.as_str()), is_arcbox_owned)
}

fn ensure_safe_cli_target(target_path: &Path, display: &CliTarget) -> Result<PathBuf, HelperError> {
    ensure_safe_cli_target_with(target_path, display, verify_release_cli_signature)
}

fn ensure_safe_cli_target_with(
    target_path: &Path,
    display: &CliTarget,
    verify_signature: impl FnOnce(&Path) -> Result<(), HelperError>,
) -> Result<PathBuf, HelperError> {
    reject_intermediate_symlinks(target_path, display)?;

    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(target_path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(HelperError::CliTargetMissing {
                target: display.to_string(),
            });
        }
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(HelperError::CliTargetIsSymlink {
                target: display.to_string(),
            });
        }
        Err(e) => {
            if let Ok(meta) = fs::symlink_metadata(target_path) {
                if meta.file_type().is_symlink() {
                    return Err(HelperError::CliTargetIsSymlink {
                        target: display.to_string(),
                    });
                }
                if !meta.file_type().is_file() {
                    return Err(HelperError::CliTargetNotFile {
                        target: display.to_string(),
                    });
                }
            }
            return Err(HelperError::io("open", target_path, e));
        }
    };

    let meta = file
        .metadata()
        .map_err(|e| HelperError::io("fstat", target_path, e))?;
    if !meta.file_type().is_file() {
        return Err(HelperError::CliTargetNotFile {
            target: display.to_string(),
        });
    }

    let canonical = fd_canonical_path(&file, target_path)?;
    if !is_arcbox_owned(&canonical) {
        return Err(HelperError::CliTargetEscaped {
            target: display.to_string(),
            resolved: canonical.display().to_string(),
        });
    }

    verify_signature(&canonical)?;

    // Re-check that `canonical` still resolves to the exact same regular-file
    // inode we pinned via `file`, closing any swap window around signature check.
    let post_meta =
        fs::symlink_metadata(&canonical).map_err(|e| HelperError::io("stat", &canonical, e))?;
    if post_meta.file_type().is_symlink() {
        return Err(HelperError::CliTargetIsSymlink {
            target: display.to_string(),
        });
    }
    if !post_meta.file_type().is_file()
        || post_meta.dev() != meta.dev()
        || post_meta.ino() != meta.ino()
        || post_meta.len() != meta.len()
        || post_meta.mtime() != meta.mtime()
        || post_meta.mtime_nsec() != meta.mtime_nsec()
    {
        return Err(HelperError::validation(format!(
            "CLI target '{}' changed during verification",
            display
        )));
    }

    Ok(canonical)
}

fn reject_intermediate_symlinks(
    target_path: &Path,
    display: &CliTarget,
) -> Result<(), HelperError> {
    let mut current = target_path.parent();
    while let Some(dir) = current {
        if dir == Path::new("/") || dir == Path::new("/Users") || dir == Path::new("/Applications")
        {
            break;
        }
        if (dir.starts_with("/Users") || dir.starts_with("/Applications"))
            && fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(HelperError::CliTargetIsSymlink {
                target: display.to_string(),
            });
        }
        current = dir.parent();
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn fd_canonical_path(file: &File, fallback_path: &Path) -> Result<PathBuf, HelperError> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;

    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: `file` holds an open descriptor and `buf` provides `PATH_MAX`
    // writable bytes, which macOS `F_GETPATH` NUL-terminates on success.
    let ret = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) };
    if ret == -1 {
        return Err(HelperError::io(
            "fcntl(F_GETPATH)",
            fallback_path,
            std::io::Error::last_os_error(),
        ));
    }
    let cstr = CStr::from_bytes_until_nul(&buf)
        .map_err(|e| HelperError::io("fcntl(F_GETPATH)", fallback_path, e))?;
    Ok(PathBuf::from(OsStr::from_bytes(cstr.to_bytes())))
}

#[cfg(not(target_os = "macos"))]
fn fd_canonical_path(_file: &File, fallback_path: &Path) -> Result<PathBuf, HelperError> {
    fs::canonicalize(fallback_path).map_err(|e| HelperError::io("canonicalize", fallback_path, e))
}

#[cfg(debug_assertions)]
#[allow(clippy::unnecessary_wraps)]
fn verify_release_cli_signature(_path: &Path) -> Result<(), HelperError> {
    Ok(())
}

#[cfg(not(debug_assertions))]
fn verify_release_cli_signature(path: &Path) -> Result<(), HelperError> {
    verify_arcbox_cli_signature(path)
}

#[cfg(all(target_os = "macos", any(test, not(debug_assertions))))]
fn static_validation_flags() -> security_framework::os::macos::code_signing::Flags {
    use security_framework::os::macos::code_signing::Flags;
    Flags::CHECK_ALL_ARCHITECTURES | Flags::STRICT_VALIDATE
}

#[cfg(all(target_os = "macos", any(test, not(debug_assertions))))]
fn static_team_requirement(team_id: &str) -> String {
    format!(
        "anchor apple generic and \
         certificate leaf[subject.OU] = \"{team_id}\""
    )
}

#[cfg(all(target_os = "macos", any(test, not(debug_assertions))))]
fn verify_static_code_requirement(path: &Path, requirement_str: &str) -> Result<(), HelperError> {
    use core_foundation::url::CFURL;
    use security_framework::os::macos::code_signing::{Flags, SecRequirement, SecStaticCode};

    let url = CFURL::from_path(path, false).ok_or_else(|| {
        HelperError::validation(format!(
            "CLI target '{}' cannot be converted to CFURL",
            path.display()
        ))
    })?;
    let static_code = SecStaticCode::from_path(&url, Flags::NONE).map_err(|err| {
        HelperError::validation(format!(
            "CLI target '{}' static code inspection failed: {err}",
            path.display()
        ))
    })?;
    let requirement = requirement_str
        .parse::<SecRequirement>()
        .map_err(|err| HelperError::other(format!("invalid static code requirement: {err}")))?;
    static_code
        .check_validity(static_validation_flags(), &requirement)
        .map_err(|err| {
            HelperError::validation(format!(
                "CLI target '{}' failed code signature verification: {err}",
                path.display()
            ))
        })
}

#[cfg(all(target_os = "macos", any(test, not(debug_assertions))))]
fn verify_arcbox_cli_signature(path: &Path) -> Result<(), HelperError> {
    verify_static_code_requirement(
        path,
        &static_team_requirement(crate::server::peer_auth::TEAM_ID),
    )
}

/// Outcome of inspecting a destination path before creating a managed symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Slot {
    Ready,
    AlreadyCorrect,
}

pub(super) fn prepare_symlink_slot(
    link_path: &Path,
    want: &Path,
    is_ours: impl Fn(&Path) -> bool,
) -> Result<Slot, HelperError> {
    match fs::symlink_metadata(link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let existing =
                fs::read_link(link_path).map_err(|e| HelperError::io("read_link", link_path, e))?;
            if existing == want {
                return Ok(Slot::AlreadyCorrect);
            }
            if !is_ours(&existing) {
                return Err(HelperError::foreign_symlink(link_path, &existing));
            }
            fs::remove_file(link_path).map_err(|e| HelperError::io("remove", link_path, e))?;
            Ok(Slot::Ready)
        }
        Ok(_) => Err(HelperError::not_a_symlink(link_path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Slot::Ready),
        Err(e) => Err(HelperError::io("stat", link_path, e)),
    }
}

pub(super) fn remove_owned_symlink(
    link_path: &Path,
    is_ours: impl Fn(&Path) -> bool,
) -> Result<(), HelperError> {
    match fs::symlink_metadata(link_path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let target =
                fs::read_link(link_path).map_err(|e| HelperError::io("read_link", link_path, e))?;
            if is_ours(&target) {
                fs::remove_file(link_path).map_err(|e| HelperError::io("remove", link_path, e))?;
            }
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(HelperError::io("stat", link_path, e)),
    }
}

#[cfg(test)]
mod tests {
    use super::{Slot, ensure_safe_cli_target, prepare_symlink_slot, remove_owned_symlink};
    use arcbox_constants::paths::is_arcbox_owned;
    use arcbox_helper::HelperError;
    use arcbox_helper::validate::CliTarget;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    #[test]
    fn rejects_missing_target() {
        let display =
            "/Users/nobody/.arcbox-helper-missing-9f3c2a1b/Apps/ArcBox.app/Contents/MacOS/xbin/docker"
                .parse::<CliTarget>()
                .unwrap();
        let err = ensure_safe_cli_target(Path::new(display.as_str()), &display).unwrap_err();
        assert!(matches!(err, HelperError::CliTargetMissing { .. }), "{err}");
    }

    #[test]
    fn rejects_symlink_target() {
        let dir = tempfile::tempdir().unwrap();
        let xbin = dir.path().join("ArcBox.app/Contents/MacOS/xbin");
        fs::create_dir_all(&xbin).unwrap();
        let real = dir.path().join("evil-bin");
        fs::write(&real, b"#!/bin/sh\n").unwrap();
        let link = xbin.join("docker");
        symlink(&real, &link).unwrap();

        let fake_display = "/Applications/ArcBox.app/Contents/MacOS/xbin/docker"
            .parse::<CliTarget>()
            .unwrap();
        let err = ensure_safe_cli_target(&link, &fake_display).unwrap_err();
        assert!(
            matches!(err, HelperError::CliTargetIsSymlink { .. }),
            "{err}"
        );
    }

    #[test]
    fn prepare_slot_preserves_foreign_and_replaces_ours() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("docker");
        let want = Path::new("/Applications/ArcBox.app/Contents/MacOS/xbin/docker");

        symlink("/usr/local/bin/real-docker", &link).unwrap();
        let err = prepare_symlink_slot(&link, want, is_arcbox_owned).unwrap_err();
        assert!(matches!(err, HelperError::ForeignSymlink { .. }), "{err}");
        assert_eq!(
            fs::read_link(&link).unwrap(),
            PathBuf::from("/usr/local/bin/real-docker")
        );

        // OrbStack uses the same xbin layout; its link is foreign (#715).
        fs::remove_file(&link).unwrap();
        let orbstack = "/Applications/OrbStack.app/Contents/MacOS/xbin/docker";
        symlink(orbstack, &link).unwrap();
        let err = prepare_symlink_slot(&link, want, is_arcbox_owned).unwrap_err();
        assert!(matches!(err, HelperError::ForeignSymlink { .. }), "{err}");
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from(orbstack));

        // A link from a moved or deleted ArcBox bundle is ours to replace.
        fs::remove_file(&link).unwrap();
        symlink(
            "/Users/alice/Downloads/ArcBox.app/Contents/MacOS/xbin/docker",
            &link,
        )
        .unwrap();
        assert_eq!(
            prepare_symlink_slot(&link, want, is_arcbox_owned).unwrap(),
            Slot::Ready
        );
        assert!(!link.exists());

        symlink(want, &link).unwrap();
        assert_eq!(
            prepare_symlink_slot(&link, want, is_arcbox_owned).unwrap(),
            Slot::AlreadyCorrect
        );
    }

    #[test]
    fn remove_owned_only() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("docker");

        symlink("/Applications/ArcBox.app/Contents/MacOS/xbin/docker", &link).unwrap();
        remove_owned_symlink(&link, is_arcbox_owned).unwrap();
        assert!(!link.exists());

        for foreign in [
            "/usr/local/bin/real-docker",
            "/Applications/OrbStack.app/Contents/MacOS/xbin/docker",
        ] {
            symlink(foreign, &link).unwrap();
            remove_owned_symlink(&link, is_arcbox_owned).unwrap();
            assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from(foreign));
            fs::remove_file(&link).unwrap();
        }
    }

    #[test]
    fn rejects_directory_target() {
        let dir = tempfile::tempdir().unwrap();
        let xbin_dir = dir.path().join("ArcBox.app/Contents/MacOS/xbin/docker");
        fs::create_dir_all(&xbin_dir).unwrap();

        let fake_display = "/Applications/ArcBox.app/Contents/MacOS/xbin/docker"
            .parse::<CliTarget>()
            .unwrap();
        let err = ensure_safe_cli_target(&xbin_dir, &fake_display).unwrap_err();
        assert!(matches!(err, HelperError::CliTargetNotFile { .. }), "{err}");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn static_signature_verifier_rejects_unsigned_and_non_arcbox_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let unsigned_script = dir.path().join("docker");
        fs::write(&unsigned_script, b"#!/bin/sh\necho pwned\n").unwrap();

        let err = super::verify_arcbox_cli_signature(&unsigned_script).unwrap_err();
        assert!(
            matches!(err, HelperError::Validation(_)),
            "unsigned script must fail static code signature check, got: {err}"
        );

        // `/bin/ls` is validly Apple-signed, but does not carry ArcBox Team ID 422ACSY6Y5.
        let apple_bin = Path::new("/bin/ls");
        super::verify_static_code_requirement(apple_bin, "anchor apple")
            .expect("/bin/ls must satisfy anchor apple");
        let wrong_team = super::verify_arcbox_cli_signature(apple_bin).unwrap_err();
        assert!(
            matches!(wrong_team, HelperError::Validation(_)),
            "non-ArcBox signed binary must be rejected, got: {wrong_team}"
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn ensure_safe_cli_target_propagates_signature_rejection() {
        let home = std::env::var("HOME").expect("HOME required");
        let scratch =
            PathBuf::from(home).join(format!(".arcbox-cli-sig-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&scratch);
        let xbin = scratch.join("ArcBox.app/Contents/MacOS/xbin");
        fs::create_dir_all(&xbin).unwrap();
        let unsigned = xbin.join("docker");
        fs::write(&unsigned, b"#!/bin/sh\necho unsigned\n").unwrap();

        let target = unsigned.to_str().unwrap().parse::<CliTarget>().unwrap();
        let res = super::ensure_safe_cli_target_with(
            &unsigned,
            &target,
            super::verify_arcbox_cli_signature,
        );
        let _ = fs::remove_dir_all(&scratch);

        let err = res.expect_err("unsigned bundle binary must be rejected");
        assert!(matches!(err, HelperError::Validation(_)), "{err}");
    }
}
