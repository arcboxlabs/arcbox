//! Host-to-guest path validation and resolution for Docker bind mounts.
//!
//! On macOS, top-level directories like `/tmp`, `/var`, and `/etc` are symlinks
//! into `/private`. The guest System VM mounts `/private/tmp`,
//! `/private/var/folders`, and `/private/etc` via VirtioFS while keeping `/tmp`
//! and `/var` as guest-local filesystems. This module enforces the V-02 path
//! guard ([`MountPolicy`]) and resolves allowed macOS top-level symlinks so
//! bind-mount source paths land on the VirtioFS shares.

mod guard;
#[cfg(test)]
mod tests;

pub use guard::MountPolicy;

use bytes::Bytes;
use serde_json::{Map, Value};
use std::borrow::Cow;
#[cfg(target_os = "macos")]
use std::path::{Component, Path};

use crate::error::{DockerError, Result};

/// Resolves the top-level symlink in a host path.
///
/// Checks whether the first path component (e.g. `/tmp`, `/var`) is a symlink
/// and, if so, replaces it with the symlink target. Deeper symlinks are left
/// untouched — only the macOS system-level mounts need resolving.
#[cfg(target_os = "macos")]
pub fn resolve(path: &str) -> Cow<'_, str> {
    let p = Path::new(path);
    let mut components = p.components();

    if components.next() != Some(Component::RootDir) {
        return Cow::Borrowed(path);
    }

    let Some(first) = components.next() else {
        return Cow::Borrowed(path);
    };

    let top = Path::new("/").join(first);
    let Ok(target) = top.read_link() else {
        return Cow::Borrowed(path);
    };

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

/// Validates and rewrites bind-mount and volume source paths in a
/// `POST /containers/create` JSON body.
///
/// Rejects malformed JSON or any mount targeting guest `/arcbox`, `<data_dir>`,
/// `~/.arcbox`, or `~/.config/arcbox` with [`DockerError::BadRequest`] (`400`).
pub fn validate_and_rewrite_create_body(body: Bytes, policy: &MountPolicy) -> Result<Bytes> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Err(DockerError::BadRequest(
            "container create request body must not be empty".into(),
        ));
    }
    let mut root: Value = serde_json::from_slice(&body).map_err(|err| {
        DockerError::BadRequest(format!("invalid container create JSON body: {err}"))
    })?;
    let Some(obj) = root.as_object_mut() else {
        return Err(DockerError::BadRequest(
            "container create request body must be a JSON object".into(),
        ));
    };

    let mut has_mount_fields = false;
    for (key, value) in obj.iter_mut() {
        if key.eq_ignore_ascii_case("HostConfig") {
            has_mount_fields = true;
            validate_host_config(value, policy)?;
        } else if key.eq_ignore_ascii_case("Volumes") {
            has_mount_fields = true;
            validate_volumes_field(value, policy)?;
        }
    }

    if has_mount_fields {
        serde_json::to_vec(&root)
            .map(Bytes::from)
            .map_err(|err| DockerError::Server(format!("encode container create body: {err}")))
    } else {
        Ok(body)
    }
}

/// Validates and rewrites local bind-volume `DriverOpts` in a
/// `POST /volumes/create` JSON body.
pub fn validate_and_rewrite_volume_create_body(body: Bytes, policy: &MountPolicy) -> Result<Bytes> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(body);
    }
    let mut root: Value = serde_json::from_slice(&body).map_err(|err| {
        DockerError::BadRequest(format!("invalid volume create JSON body: {err}"))
    })?;
    let Some(obj) = root.as_object_mut() else {
        return Err(DockerError::BadRequest(
            "volume create request body must be a JSON object".into(),
        ));
    };

    let mut has_driver_opts = false;
    for (key, value) in obj.iter_mut() {
        if key.eq_ignore_ascii_case("DriverOpts") || key.eq_ignore_ascii_case("Options") {
            has_driver_opts = true;
            if let Some(opts) = value.as_object_mut() {
                validate_driver_options(opts, policy)?;
            } else if !value.is_null() {
                return Err(DockerError::BadRequest(
                    "volume DriverOpts must be a JSON object".into(),
                ));
            }
        }
    }

    if has_driver_opts {
        serde_json::to_vec(&root)
            .map(Bytes::from)
            .map_err(|err| DockerError::Server(format!("encode volume create body: {err}")))
    } else {
        Ok(body)
    }
}

fn validate_host_config(host_config: &mut Value, policy: &MountPolicy) -> Result<()> {
    if host_config.is_null() {
        return Ok(());
    }
    let Some(hc) = host_config.as_object_mut() else {
        return Err(DockerError::BadRequest(
            "HostConfig must be a JSON object".into(),
        ));
    };

    for (key, value) in hc.iter_mut() {
        if key.eq_ignore_ascii_case("Binds") {
            validate_binds_array(value, policy)?;
        } else if key.eq_ignore_ascii_case("Mounts") {
            validate_mounts_array(value, policy)?;
        }
    }
    Ok(())
}

fn validate_binds_array(binds_val: &mut Value, policy: &MountPolicy) -> Result<()> {
    if binds_val.is_null() {
        return Ok(());
    }
    let Some(binds) = binds_val.as_array_mut() else {
        return Err(DockerError::BadRequest(
            "HostConfig.Binds must be an array of strings".into(),
        ));
    };

    for item in binds {
        let Some(entry) = item.as_str() else {
            return Err(DockerError::BadRequest(
                "HostConfig.Binds entries must be strings".into(),
            ));
        };
        if let Some(colon) = entry.find(':') {
            let source = &entry[..colon];
            if looks_like_bind_path(source) {
                let rewritten = validate_and_resolve_source(source, policy)?;
                if rewritten != source {
                    *item = Value::String(format!("{rewritten}{}", &entry[colon..]));
                }
            }
        }
    }
    Ok(())
}

fn validate_mounts_array(mounts_val: &mut Value, policy: &MountPolicy) -> Result<()> {
    if mounts_val.is_null() {
        return Ok(());
    }
    let Some(mounts) = mounts_val.as_array_mut() else {
        return Err(DockerError::BadRequest(
            "HostConfig.Mounts must be an array of mount objects".into(),
        ));
    };

    for mount_val in mounts {
        let Some(mount) = mount_val.as_object_mut() else {
            return Err(DockerError::BadRequest(
                "HostConfig.Mounts entries must be JSON objects".into(),
            ));
        };

        let is_bind = mount
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Type"))
            .and_then(|(_, v)| v.as_str())
            .is_none_or(|t| t.is_empty() || t.eq_ignore_ascii_case("bind"));

        for (key, val) in mount.iter_mut() {
            if key.eq_ignore_ascii_case("Source") || key.eq_ignore_ascii_case("Src") {
                // Only bind sources are host paths; `volume`, `image`, `tmpfs`, and
                // `cluster` sources are names or references (`alpine/git`).
                if !is_bind {
                    continue;
                }
                if let Some(src) = val.as_str() {
                    if !src.is_empty() {
                        let rewritten = validate_and_resolve_source(src, policy)?;
                        if rewritten != src {
                            *val = Value::String(rewritten);
                        }
                    }
                } else if !val.is_null() {
                    return Err(DockerError::BadRequest(
                        "Mount Source must be a string".into(),
                    ));
                }
            } else if key.eq_ignore_ascii_case("VolumeOptions")
                && let Some(vol_opts) = val.as_object_mut()
            {
                validate_volume_options(vol_opts, policy)?;
            }
        }
    }
    Ok(())
}

fn validate_volume_options(vol_opts: &mut Map<String, Value>, policy: &MountPolicy) -> Result<()> {
    for (key, val) in vol_opts.iter_mut() {
        if key.eq_ignore_ascii_case("DriverConfig")
            && let Some(driver_cfg) = val.as_object_mut()
        {
            for (dkey, dval) in driver_cfg.iter_mut() {
                if dkey.eq_ignore_ascii_case("Options")
                    && let Some(opts) = dval.as_object_mut()
                {
                    validate_driver_options(opts, policy)?;
                }
            }
        }
    }
    Ok(())
}

fn validate_driver_options(opts: &mut Map<String, Value>, policy: &MountPolicy) -> Result<()> {
    for (key, val) in opts.iter_mut() {
        if key.eq_ignore_ascii_case("device")
            && let Some(device) = val.as_str()
            && looks_like_bind_path(device)
        {
            let rewritten = validate_and_resolve_source(device, policy)?;
            if rewritten != device {
                *val = Value::String(rewritten);
            }
        }
    }
    Ok(())
}

fn validate_volumes_field(volumes_val: &mut Value, policy: &MountPolicy) -> Result<()> {
    if volumes_val.is_null() {
        return Ok(());
    }
    if volumes_val.is_array() {
        return validate_binds_array(volumes_val, policy);
    }
    let Some(volumes) = volumes_val.as_object_mut() else {
        return Err(DockerError::BadRequest(
            "Volumes must be a JSON object".into(),
        ));
    };

    let mut rewritten_entries: Vec<(String, String, Value)> = Vec::new();
    for (key, val) in volumes.iter_mut() {
        if let Some(colon) = key.find(':') {
            let source = &key[..colon];
            if looks_like_bind_path(source) {
                let rewritten = validate_and_resolve_source(source, policy)?;
                if rewritten != source {
                    let new_key = format!("{rewritten}{}", &key[colon..]);
                    rewritten_entries.push((key.clone(), new_key, val.clone()));
                }
            }
        }
        match val {
            Value::String(src) if looks_like_bind_path(src) => {
                let rewritten = validate_and_resolve_source(src, policy)?;
                if rewritten != *src {
                    *val = Value::String(rewritten);
                }
            }
            Value::Object(obj) => {
                for (okey, oval) in obj.iter_mut() {
                    if (okey.eq_ignore_ascii_case("Source")
                        || okey.eq_ignore_ascii_case("Src")
                        || okey.eq_ignore_ascii_case("Device"))
                        && let Some(src) = oval.as_str()
                        && looks_like_bind_path(src)
                    {
                        let rewritten = validate_and_resolve_source(src, policy)?;
                        if rewritten != src {
                            *oval = Value::String(rewritten);
                        }
                    } else if (okey.eq_ignore_ascii_case("DriverOpts")
                        || okey.eq_ignore_ascii_case("Options"))
                        && let Some(opts) = oval.as_object_mut()
                    {
                        validate_driver_options(opts, policy)?;
                    }
                }
            }
            _ => {}
        }
    }
    for (old_key, new_key, value) in rewritten_entries {
        volumes.remove(&old_key);
        volumes.insert(new_key, value);
    }
    Ok(())
}

fn validate_and_resolve_source(source: &str, policy: &MountPolicy) -> Result<String> {
    let expanded = policy.validate_source(source)?;
    let expanded_str = expanded.to_string_lossy();
    let resolved = resolve(&expanded_str);
    policy.validate_source(&resolved)?;
    Ok(resolved.into_owned())
}

fn looks_like_bind_path(source: &str) -> bool {
    source.starts_with('/')
        || source.starts_with('~')
        || source.starts_with('.')
        || source.contains('/')
}
