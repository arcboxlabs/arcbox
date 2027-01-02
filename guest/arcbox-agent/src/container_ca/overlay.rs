//! OverlayFS layer lookup and atomic upper-layer copy-up helpers for P-01.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub enum OverlayEntry {
    RegularFile {
        path: PathBuf,
        uid: u32,
        gid: u32,
        mode: u32,
        size: u64,
    },
    Directory,
    Symlink,
    Missing,
    Other,
}

pub fn split_container_path(path: &Path) -> Option<Vec<&std::ffi::OsStr>> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => {}
            Component::Normal(name) if !name.is_empty() => parts.push(name),
            _ => return None,
        }
    }
    Some(parts)
}

fn is_overlay_whiteout(
    layer: &Path,
    parent_rel: &Path,
    name: &std::ffi::OsStr,
    meta: Option<&fs::Metadata>,
) -> bool {
    if let Some(m) = meta
        && m.file_type().is_char_device()
        && m.rdev() == 0
    {
        return true;
    }
    let mut wh = std::ffi::OsString::from(".wh.");
    wh.push(name);
    layer.join(parent_rel).join(wh).symlink_metadata().is_ok()
}

fn is_opaque_dir(dir: &Path) -> bool {
    if dir.join(".wh..wh..opq").symlink_metadata().is_ok() {
        return true;
    }
    xattr::get(dir, "trusted.overlay.opaque")
        .ok()
        .flatten()
        .or_else(|| xattr::get(dir, "user.overlay.opaque").ok().flatten())
        .is_some_and(|v| v == b"y")
}

/// Resolves an absolute `container_path` across `[upper_dir, lower_dirs...]`
/// without ever following a symlink.
pub fn lookup_in_overlay(layers: &[&Path], container_path: &Path) -> OverlayEntry {
    let Some(parts) = split_container_path(container_path) else {
        return OverlayEntry::Other;
    };
    if parts.is_empty() {
        return OverlayEntry::Directory;
    }
    let mut active_end = layers.len();
    let mut parent_rel = PathBuf::new();

    for (idx, name) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        let cur_rel = parent_rel.join(name);
        let mut found_dir = false;
        let mut next_active_end = active_end;

        for (layer_idx, layer) in layers[..active_end].iter().enumerate() {
            let candidate = layer.join(&cur_rel);
            let meta = candidate.symlink_metadata().ok();
            if is_overlay_whiteout(layer, &parent_rel, name, meta.as_ref()) {
                if found_dir {
                    next_active_end = next_active_end.min(layer_idx);
                    break;
                }
                return OverlayEntry::Missing;
            }
            let Some(meta) = meta else {
                continue;
            };
            let ft = meta.file_type();
            if ft.is_symlink() {
                if found_dir {
                    next_active_end = next_active_end.min(layer_idx);
                    break;
                }
                return OverlayEntry::Symlink;
            }
            if is_last {
                return if ft.is_file() {
                    OverlayEntry::RegularFile {
                        path: candidate,
                        uid: meta.uid(),
                        gid: meta.gid(),
                        mode: meta.permissions().mode() & 0o7777,
                        size: meta.len(),
                    }
                } else if ft.is_dir() {
                    OverlayEntry::Directory
                } else {
                    OverlayEntry::Other
                };
            }
            if !ft.is_dir() {
                if found_dir {
                    next_active_end = next_active_end.min(layer_idx);
                    break;
                }
                return OverlayEntry::Missing;
            }
            found_dir = true;
            if is_opaque_dir(&candidate) {
                next_active_end = next_active_end.min(layer_idx + 1);
                break;
            }
        }
        if !found_dir {
            return OverlayEntry::Missing;
        }
        active_end = next_active_end;
        parent_rel = cur_rel;
    }
    OverlayEntry::Missing
}

/// Ensures every ancestor directory of `parts` exists as a real directory in
/// `upper_dir`, copying uid/gid/mode from the highest layer carrying it.
pub fn materialize_upper_parents(
    layers: &[&Path],
    upper_dir: &Path,
    parts: &[&std::ffi::OsStr],
) -> anyhow::Result<PathBuf> {
    let mut rel = PathBuf::new();
    for dir_name in &parts[..parts.len().saturating_sub(1)] {
        rel.push(dir_name);
        let upper_cur = upper_dir.join(&rel);
        match upper_cur.symlink_metadata() {
            Ok(meta) => {
                anyhow::ensure!(
                    meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                    "upper layer ancestor {} is not a real directory",
                    upper_cur.display()
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let source_meta = layers
                    .iter()
                    .find_map(|l| l.join(&rel).symlink_metadata().ok().filter(|m| m.is_dir()));
                fs::create_dir(&upper_cur)?;
                if let Some(m) = source_meta {
                    let _ = fs::set_permissions(
                        &upper_cur,
                        fs::Permissions::from_mode(m.permissions().mode() & 0o7777),
                    );
                    chown_best_effort(&upper_cur, m.uid(), m.gid());
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(upper_dir.join(rel))
}

fn chown_best_effort(path: &Path, uid: u32, gid: u32) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
        // SAFETY: `c_path` is a valid NUL-terminated path; `lchown` never follows symlinks.
        unsafe {
            let _ = libc::lchown(c_path.as_ptr(), uid, gid);
        }
    }
}

pub fn write_upper_bundle_atomic(
    parent_dir: &Path,
    file_name: &std::ffi::OsStr,
    contents: &[u8],
    uid: u32,
    gid: u32,
    mode: u32,
) -> anyhow::Result<()> {
    let tmp_path = parent_dir.join(format!(".arcbox-ca-{}.tmp", uuid::Uuid::new_v4().simple()));
    let res = (|| -> anyhow::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(contents)?;
        file.set_permissions(fs::Permissions::from_mode(mode & 0o7777))?;
        file.sync_all()?;
        drop(file);
        chown_best_effort(&tmp_path, uid, gid);
        fs::rename(&tmp_path, parent_dir.join(file_name))?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}
