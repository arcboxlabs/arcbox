//! Snapshot identifier and catalog-root path containment validation (V-09).

use std::path::{Component, Path, PathBuf};

use crate::error::{Result, SnapshotError};

/// Suffix marking a staging directory, i.e. a snapshot still being written.
///
/// The leading dot keeps it out of the catalog's `{snapshot_id}` namespace.
pub(crate) const STAGING_SUFFIX: &str = ".partial";

/// Maximum permitted length of a snapshot or VM owner identifier in the catalog.
///
/// Accommodates UUIDs (36 bytes) and promoted template owner namespaces
/// (`template-<64-char-name>`, 73 bytes) while staying well under POSIX
/// `NAME_MAX` (255 bytes) even with staging `.partial` suffixes attached.
pub const MAX_SNAPSHOT_ID_LEN: usize = 128;

/// Validate a snapshot or catalog owner identifier.
///
/// Enforces `^[A-Za-z0-9_.-]+$`, non-empty, at most [`MAX_SNAPSHOT_ID_LEN`]
/// bytes, not `.` or `..`, and not reserved for `.partial` staging directories.
/// Rejects path separators (`/`, `\`), NUL, whitespace, and non-ASCII bytes.
///
/// # Errors
///
/// Returns [`SnapshotError::Common`] (`CommonError::Config`) if `id` violates
/// any identifier invariant.
pub fn validate_snapshot_id(id: &str) -> Result<()> {
    if id.is_empty() {
        return Err(SnapshotError::config("snapshot id must not be empty"));
    }
    if id.len() > MAX_SNAPSHOT_ID_LEN {
        return Err(SnapshotError::config(format!(
            "snapshot id must be at most {MAX_SNAPSHOT_ID_LEN} characters"
        )));
    }
    if id == "." || id == ".." {
        return Err(SnapshotError::config(format!(
            "invalid snapshot id {id:?}: relative directory segments are not allowed"
        )));
    }
    if id.starts_with('.') && id.ends_with(STAGING_SUFFIX) {
        return Err(SnapshotError::config(format!(
            "invalid snapshot id {id:?}: reserved staging directory suffix"
        )));
    }
    let valid = id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !valid {
        return Err(SnapshotError::config(format!(
            "invalid snapshot id {id:?}: only ASCII letters, digits, '_', '.', and '-' are allowed"
        )));
    }
    Ok(())
}

/// Rejects `path` if it exists on disk as a symbolic link.
pub(crate) fn reject_symlink(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(SnapshotError::config(format!(
            "refusing symlink in snapshot catalog path: {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SnapshotError::from(e)),
    }
}

/// Rejects any `.` or `..` path components or missing filename in `path`.
fn reject_relative_components(path: &Path, label: &str) -> Result<()> {
    if !path.is_absolute() {
        return Err(SnapshotError::config(format!(
            "{label} {} must be an absolute path",
            path.display()
        )));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(SnapshotError::config(format!(
            "{label} {} must not contain '.' or '..' traversal components",
            path.display()
        )));
    }
    if path.file_name().is_none() {
        return Err(SnapshotError::config(format!(
            "{label} {} must name a file",
            path.display()
        )));
    }
    Ok(())
}

/// Verify that `artifact_path` and its parent directory resolve strictly within
/// `catalog_root` (and within `expected_snap_dir` when provided), with no
/// symlink traversal.
///
/// Returns the canonicalized parent directory of `artifact_path`.
pub(crate) fn validate_path_within_catalog_root(
    catalog_root: &Path,
    expected_snap_dir: Option<&Path>,
    artifact_path: &Path,
    label: &str,
) -> Result<PathBuf> {
    reject_relative_components(artifact_path, label)?;
    let parent = artifact_path.parent().ok_or_else(|| {
        SnapshotError::config(format!(
            "{label} {} has no parent directory",
            artifact_path.display()
        ))
    })?;

    reject_symlink(catalog_root)?;
    let canonical_root = std::fs::canonicalize(catalog_root).map_err(|e| {
        SnapshotError::config(format!(
            "cannot resolve snapshot catalog root {}: {e}",
            catalog_root.display()
        ))
    })?;

    if let Some(expected_dir) = expected_snap_dir {
        if let Some(vm_dir) = expected_dir.parent() {
            reject_symlink(vm_dir)?;
        }
        reject_symlink(expected_dir)?;
    }
    reject_symlink(parent)?;

    let canonical_parent = std::fs::canonicalize(parent).map_err(|e| {
        SnapshotError::config(format!(
            "{label} parent directory {} cannot be resolved: {e}",
            parent.display()
        ))
    })?;

    if !canonical_parent.starts_with(&canonical_root) || canonical_parent == canonical_root {
        return Err(SnapshotError::config(format!(
            "{label} {} resolves outside snapshot catalog root {}",
            artifact_path.display(),
            catalog_root.display()
        )));
    }

    if let Some(expected_dir) = expected_snap_dir {
        let canonical_expected = std::fs::canonicalize(expected_dir).map_err(|e| {
            SnapshotError::config(format!(
                "snapshot directory {} cannot be resolved: {e}",
                expected_dir.display()
            ))
        })?;
        if !canonical_parent.starts_with(&canonical_expected) {
            return Err(SnapshotError::config(format!(
                "{label} {} does not reside within snapshot directory {}",
                artifact_path.display(),
                expected_dir.display()
            )));
        }
    } else {
        let rel = canonical_parent
            .strip_prefix(&canonical_root)
            .map_err(|_| {
                SnapshotError::config(format!(
                    "{label} {} resolves outside snapshot catalog root {}",
                    artifact_path.display(),
                    catalog_root.display()
                ))
            })?;
        let mut depth = 0usize;
        for component in rel.components() {
            let Component::Normal(seg) = component else {
                return Err(SnapshotError::config(format!(
                    "{label} {} contains unexpected path component",
                    artifact_path.display()
                )));
            };
            let seg_str = seg.to_str().ok_or_else(|| {
                SnapshotError::config(format!(
                    "{label} {} contains non-UTF-8 component",
                    artifact_path.display()
                ))
            })?;
            validate_snapshot_id(seg_str)?;
            depth += 1;
        }
        if depth < 2 {
            return Err(SnapshotError::config(format!(
                "{label} {} must reside inside a snapshot directory under {}",
                artifact_path.display(),
                catalog_root.display()
            )));
        }
    }

    match std::fs::symlink_metadata(artifact_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(SnapshotError::config(format!(
                    "{label} {} must not be a symlink",
                    artifact_path.display()
                )));
            }
            let canonical_file = std::fs::canonicalize(artifact_path)?;
            if !canonical_file.starts_with(&canonical_parent) {
                return Err(SnapshotError::config(format!(
                    "{label} {} resolves outside its snapshot directory",
                    artifact_path.display()
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(SnapshotError::from(e)),
    }

    Ok(canonical_parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_snapshot_id_accepts_valid_identifiers() {
        for valid in [
            "a",
            "vm-1",
            "snap_01.v2",
            "550e8400-e29b-41d4-a716-446655440000",
            "template-my_app-1",
            "v1.2.3-rc.1",
            &"x".repeat(MAX_SNAPSHOT_ID_LEN),
        ] {
            assert!(
                validate_snapshot_id(valid).is_ok(),
                "expected {valid:?} to be valid"
            );
        }
    }

    #[test]
    fn validate_snapshot_id_rejects_traversal_and_illegal_chars() {
        let too_long = "a".repeat(MAX_SNAPSHOT_ID_LEN + 1);
        for invalid in [
            "",
            ".",
            "..",
            "../evil",
            "..",
            "a/b",
            "a\\b",
            "/abs",
            "\\abs",
            "snap\0id",
            "snap id",
            "snap\tid",
            "snap\nid",
            "name:version",
            ".1234.partial",
            "snap$1",
            "憨",
            too_long.as_str(),
        ] {
            assert!(
                validate_snapshot_id(invalid).is_err(),
                "expected {invalid:?} to be rejected"
            );
        }
    }
}
