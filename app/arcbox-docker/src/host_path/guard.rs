//! Bind-mount source path security policy (`V-02`).
//!
//! Blocks ordinary Docker containers and `local` bind volumes from mounting:
//! 1. Guest `/arcbox` (and any `/arcbox/...` subpath),
//! 2. Host `<data_dir>` (`Runtime` data directory, `~/.arcbox`, and subpaths),
//! 3. Host `~/.config/arcbox` (and `XDG_CONFIG_HOME/arcbox` subpaths).
//!
//! Validation inspects lexical normalizations (before and after macOS top-level
//! symlink rewriting), `std::fs::canonicalize` of the longest existing ancestor,
//! and a component-by-component `read_link` traversal so `..` segments, chained
//! or dangling symlinks (such as a host symlink targeting guest `/arcbox` or a
//! not-yet-created `~/.config/arcbox`), and non-existent leaf paths under
//! symlinks are all caught before any request reaches guest `dockerd`.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use arcbox_core::Runtime;

use crate::error::{DockerError, Result};

/// Guest mount point of the System VM's control-plane VirtioFS share.
const GUEST_ARCBOX_MOUNT: &str = "/arcbox";
/// Per-process guest `/proc` entries that are magic links into another view
/// of the guest filesystem (`/proc/1/root/arcbox` is guest `/arcbox`).
const PROC_MAGIC_LINKS: &[&str] = &["root", "cwd", "fd", "map_files"];
/// Maximum symlink expansions permitted while resolving a single mount source.
const MAX_SYMLINK_HOPS: usize = 40;

/// Policy governing allowed host/guest bind-mount source paths.
#[derive(Debug, Clone)]
pub struct MountPolicy {
    home_dir: Option<PathBuf>,
    host_roots: Vec<PathBuf>,
}

impl MountPolicy {
    /// Builds the active mount policy from `runtime` and host environment.
    #[must_use]
    pub fn from_runtime(runtime: &Runtime) -> Self {
        let home_dir = dirs::home_dir();
        let xdg_config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute());
        Self::with_dirs(runtime.config().data_dir.clone(), home_dir, xdg_config)
    }

    /// Builds a mount policy from explicit `data_dir` and `home_dir` roots.
    #[cfg(test)]
    #[must_use]
    pub fn new(data_dir: PathBuf, home_dir: Option<PathBuf>) -> Self {
        Self::with_dirs(data_dir, home_dir, None)
    }

    #[must_use]
    fn with_dirs(
        data_dir: PathBuf,
        home_dir: Option<PathBuf>,
        xdg_config_home: Option<PathBuf>,
    ) -> Self {
        let mut raw_roots = vec![data_dir];
        if let Some(home) = &home_dir {
            raw_roots.push(home.join(".arcbox"));
            raw_roots.push(home.join(".config").join("arcbox"));
        }
        if let Some(xdg) = xdg_config_home {
            raw_roots.push(xdg.join("arcbox"));
        }

        let mut host_roots = Vec::new();
        for root in raw_roots {
            if !root.is_absolute() {
                continue;
            }
            push_unique(&mut host_roots, lexical_normalize(&root));
            push_unique(&mut host_roots, resolve_top_and_normalize(&root));
            push_unique(&mut host_roots, canonicalize_longest_ancestor(&root));
            if let Ok(walked) = walk_symlinks(&root, |_| Ok(())) {
                push_unique(&mut host_roots, walked);
            }
        }

        Self {
            home_dir,
            host_roots,
        }
    }

    /// Validates `raw_source` against all protected roots and returns the
    /// tilde-expanded absolute path on success.
    pub fn validate_source(&self, raw_source: &str) -> Result<PathBuf> {
        let expanded = self.expand_tilde(raw_source)?;
        if !expanded.is_absolute() {
            return Err(DockerError::BadRequest(format!(
                "bind mount source '{raw_source}' must be an absolute path"
            )));
        }

        let lex_raw = lexical_normalize(&expanded);
        self.check_candidate(raw_source, &lex_raw)?;

        let lex_top = resolve_top_and_normalize(&expanded);
        self.check_candidate(raw_source, &lex_top)?;

        let ancestor_canon = canonicalize_longest_ancestor(&expanded);
        self.check_candidate(raw_source, &ancestor_canon)?;

        let walked = walk_symlinks(&expanded, |intermediate| {
            self.check_candidate(raw_source, intermediate)
        })?;
        self.check_candidate(raw_source, &walked)?;

        let lex_walked_top = resolve_top_and_normalize(&walked);
        self.check_candidate(raw_source, &lex_walked_top)?;

        Ok(expanded)
    }

    fn expand_tilde(&self, raw_source: &str) -> Result<PathBuf> {
        if raw_source == "~" {
            return self.home_dir.clone().ok_or_else(|| {
                DockerError::BadRequest(format!(
                    "cannot expand '~' in bind mount source '{raw_source}'"
                ))
            });
        }
        if let Some(rest) = raw_source.strip_prefix("~/") {
            let home = self.home_dir.as_ref().ok_or_else(|| {
                DockerError::BadRequest(format!(
                    "cannot expand '~' in bind mount source '{raw_source}'"
                ))
            })?;
            return Ok(home.join(rest));
        }
        Ok(PathBuf::from(raw_source))
    }

    fn check_candidate(&self, raw_source: &str, candidate: &Path) -> Result<()> {
        if candidate.starts_with(Path::new(GUEST_ARCBOX_MOUNT)) {
            return Err(DockerError::BadRequest(format!(
                "bind mount source '{raw_source}' targets protected guest directory '{GUEST_ARCBOX_MOUNT}'"
            )));
        }
        if through_guest_magic_link(candidate) {
            return Err(DockerError::BadRequest(format!(
                "bind mount source '{raw_source}' goes through a guest /proc or /dev/fd magic link"
            )));
        }
        if self
            .host_roots
            .iter()
            .any(|root| path_within_host_root(candidate, root))
        {
            return Err(DockerError::BadRequest(format!(
                "bind mount source '{raw_source}' targets a protected ArcBox host directory"
            )));
        }
        Ok(())
    }
}

fn push_unique(roots: &mut Vec<PathBuf>, path: PathBuf) {
    if !roots.contains(&path) {
        roots.push(path);
    }
}

/// Whether `path` names or goes through a guest `/proc/<pid>/{root,cwd,fd,map_files}`
/// (including `self`, `thread-self`, and `task/<tid>` forms) or `/dev/fd` magic link.
///
/// Guest dockerd and runc resolve these inside the System VM, where they reach
/// guest `/arcbox`; the host has no `/proc`, so host-side symlink resolution
/// sees only missing components. A plain `/proc` bind stays allowed.
fn through_guest_magic_link(path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix("/") else {
        return false;
    };
    let parts: Vec<&str> = relative.iter().map(|p| p.to_str().unwrap_or("")).collect();
    match parts.as_slice() {
        ["dev", "fd", ..] => true,
        ["proc", process, rest @ ..] if is_process_dir(process) => {
            let entries = match rest {
                ["task", thread, tail @ ..] if is_pid(thread) => tail,
                other => other,
            };
            entries
                .first()
                .is_some_and(|entry| PROC_MAGIC_LINKS.contains(entry))
        }
        _ => false,
    }
}

fn is_process_dir(name: &str) -> bool {
    name == "self" || name == "thread-self" || is_pid(name)
}

fn is_pid(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())
}

fn resolve_top_and_normalize(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let resolved = super::resolve(&raw);
    lexical_normalize(Path::new(resolved.as_ref()))
}

/// Pure lexical path normalization resolving `.` and `..` without touching the filesystem.
#[must_use]
pub(super) fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let mut rooted = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => {
                normalized.push(Component::RootDir.as_os_str());
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                let popped = normalized.pop();
                if rooted && normalized.as_os_str().is_empty() {
                    normalized.push(Component::RootDir.as_os_str());
                } else if !rooted && !popped {
                    normalized.push(Component::ParentDir.as_os_str());
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    if normalized.as_os_str().is_empty() {
        if rooted {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        normalized
    }
}

/// Resolves the longest existing prefix via [`std::fs::canonicalize`] and
/// lexically normalizes any non-existent trailing components on top of it.
#[must_use]
fn canonicalize_longest_ancestor(path: &Path) -> PathBuf {
    let normalized = lexical_normalize(path);
    let mut tail: Vec<OsString> = Vec::new();
    let mut cursor: &Path = &normalized;
    loop {
        if let Ok(canon) = std::fs::canonicalize(cursor) {
            let mut combined = canon;
            for part in tail.into_iter().rev() {
                combined.push(part);
            }
            return lexical_normalize(&combined);
        }
        let Some(name) = cursor.file_name() else {
            return normalized;
        };
        tail.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return normalized;
        };
        cursor = parent;
    }
}

#[derive(Clone)]
enum QueuedComponent {
    Root,
    Parent,
    Normal(OsString),
}

fn enqueue_path(path: &Path, front: bool, queue: &mut VecDeque<QueuedComponent>) {
    let items: Vec<QueuedComponent> = path
        .components()
        .filter_map(|comp| match comp {
            Component::Prefix(_) | Component::RootDir => Some(QueuedComponent::Root),
            Component::CurDir => None,
            Component::ParentDir => Some(QueuedComponent::Parent),
            Component::Normal(part) => Some(QueuedComponent::Normal(part.to_os_string())),
        })
        .collect();
    if front {
        for item in items.into_iter().rev() {
            queue.push_front(item);
        }
    } else {
        queue.extend(items);
    }
}

fn materialize_remaining(base: &Path, queue: &VecDeque<QueuedComponent>) -> PathBuf {
    let mut combined = base.to_path_buf();
    for item in queue {
        match item {
            QueuedComponent::Root => {
                combined = PathBuf::from("/");
            }
            QueuedComponent::Parent => {
                combined.pop();
                if combined.as_os_str().is_empty() {
                    combined = PathBuf::from("/");
                }
            }
            QueuedComponent::Normal(part) => combined.push(part),
        }
    }
    lexical_normalize(&combined)
}

/// Follows symlinks component-by-component using `symlink_metadata` + `read_link`
/// so dangling symlinks (e.g. a host symlink pointing to guest `/arcbox` or to
/// an uncreated `~/.config/arcbox`) and non-existent leaf paths under symlinks
/// are resolved accurately.
fn walk_symlinks<F>(path: &Path, mut on_hop: F) -> Result<PathBuf>
where
    F: FnMut(&Path) -> Result<()>,
{
    let mut queue = VecDeque::new();
    enqueue_path(path, false, &mut queue);

    let mut current = PathBuf::from("/");
    let mut hops = 0usize;

    while let Some(item) = queue.pop_front() {
        match item {
            QueuedComponent::Root => {
                current = PathBuf::from("/");
            }
            QueuedComponent::Parent => {
                current.pop();
                if current.as_os_str().is_empty() {
                    current = PathBuf::from("/");
                }
            }
            QueuedComponent::Normal(name) => {
                let candidate = current.join(&name);
                match std::fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(DockerError::BadRequest(format!(
                                "too many levels of symbolic links in bind mount source '{}'",
                                path.display()
                            )));
                        }
                        let target = std::fs::read_link(&candidate).map_err(|err| {
                            DockerError::BadRequest(format!(
                                "failed to read symlink '{}' in bind mount source: {err}",
                                candidate.display()
                            ))
                        })?;
                        enqueue_path(&target, true, &mut queue);
                        let projected = materialize_remaining(&current, &queue);
                        on_hop(&projected)?;
                    }
                    Ok(_) => {
                        current = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                    }
                    Err(_) => {
                        current = candidate;
                    }
                }
            }
        }
    }

    Ok(lexical_normalize(&current))
}

fn path_within_host_root(candidate: &Path, root: &Path) -> bool {
    if candidate.starts_with(root) {
        return true;
    }
    #[cfg(target_os = "macos")]
    {
        let mut cand_iter = candidate.components();
        for root_comp in root.components() {
            let Some(cand_comp) = cand_iter.next() else {
                return false;
            };
            if cand_comp != root_comp
                && !cand_comp
                    .as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&root_comp.as_os_str().to_string_lossy())
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}
