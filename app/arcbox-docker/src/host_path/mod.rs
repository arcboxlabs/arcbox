//! Host-to-guest path resolution for Docker bind mounts.
//!
//! On macOS, top-level directories like `/tmp`, `/var`, and `/etc` are symlinks
//! into `/private`. The guest VM mounts host `/private` via VirtioFS but keeps
//! its own `/tmp` and `/var` as isolated tmpfs. This module resolves the
//! top-level symlink so bind-mount source paths land on the VirtioFS share.
//!
//! The symlink resolution is `#[cfg(target_os = "macos")]`; on other hosts
//! `resolve()` is a no-op.

use bytes::Bytes;
use std::borrow::Cow;
use std::path::{Component, Path};

#[cfg(test)]
mod guard;

/// Resolves the top-level symlink in a host path.
///
/// Checks whether the first path component (e.g. `/tmp`, `/var`) is a symlink
/// and, if so, replaces it with the symlink target. Deeper symlinks are left
/// untouched — only the macOS system-level mounts need resolving.
///
/// ```text
/// /tmp/foo          → /private/tmp/foo      (macOS: /tmp → private/tmp)
/// /var/folders/x/y  → /private/var/folders/x/y
/// /Users/me/proj    → /Users/me/proj        (/Users is not a symlink)
/// ```
#[cfg(target_os = "macos")]
pub fn resolve(path: &str) -> Cow<'_, str> {
    let p = Path::new(path);
    let mut components = p.components();

    // Must start with root `/`.
    if components.next() != Some(Component::RootDir) {
        return Cow::Borrowed(path);
    }

    // Grab the first real component (e.g. `tmp`, `var`).
    let Some(first) = components.next() else {
        return Cow::Borrowed(path);
    };

    let top = Path::new("/").join(first);
    let Ok(target) = top.read_link() else {
        // Not a symlink — return unchanged.
        return Cow::Borrowed(path);
    };

    // Resolve relative targets: /tmp → private/tmp means /private/tmp.
    let resolved = if target.is_relative() {
        Path::new("/").join(&target)
    } else {
        target
    };

    let rest: std::path::PathBuf = components.collect();
    let full = if rest.as_os_str().is_empty() {
        resolved
    } else {
        resolved.join(rest)
    };

    let s = full.to_string_lossy();
    if s == path {
        Cow::Borrowed(path)
    } else {
        Cow::Owned(s.into_owned())
    }
}

#[cfg(not(target_os = "macos"))]
pub fn resolve(path: &str) -> Cow<'_, str> {
    Cow::Borrowed(path)
}

/// Rewrites bind-mount source paths in a container-create request body.
///
/// Handles `HostConfig.Binds` (string array) and `HostConfig.Mounts`
/// (structured mount objects). Returns the original body unchanged if no
/// paths need rewriting.
pub fn rewrite_create_body(body: Bytes) -> Bytes {
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };

    let mut changed = false;

    // HostConfig.Binds: ["host:container[:opts]", …]
    if let Some(binds) = v
        .pointer_mut("/HostConfig/Binds")
        .and_then(|v| v.as_array_mut())
    {
        for entry in binds {
            if let Some(s) = entry.as_str() {
                if let Some(rewritten) = rewrite_bind_entry(s) {
                    *entry = serde_json::Value::String(rewritten);
                    changed = true;
                }
            }
        }
    }

    // HostConfig.Mounts: [{Type: "bind", Source: "…", …}, …]
    if let Some(mounts) = v
        .pointer_mut("/HostConfig/Mounts")
        .and_then(|v| v.as_array_mut())
    {
        for mount in mounts {
            if mount.get("Type").and_then(|t| t.as_str()) != Some("bind") {
                continue;
            }
            if let Some(src) = mount.get("Source").and_then(|s| s.as_str()) {
                if let Cow::Owned(resolved) = resolve(src) {
                    mount["Source"] = serde_json::Value::String(resolved);
                    changed = true;
                }
            }
        }
    }

    if changed {
        serde_json::to_vec(&v).map_or(body, Bytes::from)
    } else {
        body
    }
}

/// Rewrites the host-path portion of a Binds entry (`"host:container[:opts]"`).
fn rewrite_bind_entry(entry: &str) -> Option<String> {
    let colon = entry.find(':')?;
    let host = &entry[..colon];
    if let Cow::Owned(resolved) = resolve(host) {
        Some(format!("{resolved}{}", &entry[colon..]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests;
