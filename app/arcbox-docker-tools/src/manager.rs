//! Host tool manager — download, extract, install, and validate ArcBox-managed
//! host binaries from the versions and SHA-256 pins in `assets.lock`.

use crate::lockfile::ToolEntry;
use crate::registry::{self, ArtifactFormat};
use arcbox_asset::download::{download_and_verify, sha256_file};
use arcbox_asset::{PreparePhase, PrepareProgress, ProgressCallback};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tracing::info;

/// Manages ArcBox host tool installation.
pub struct HostToolManager {
    /// Architecture string (e.g. "arm64", "x86_64").
    arch: String,
    /// Directory for installed executables (e.g. `~/.arcbox/runtime/bin/`).
    install_dir: PathBuf,
    /// Tool entries parsed from `assets.lock`.
    tools: Vec<ToolEntry>,
    /// Optional directory containing pre-built binaries from an app bundle
    /// (e.g. `Contents/MacOS/xbin/`).
    bundle_dir: Option<PathBuf>,
    #[cfg(test)]
    download_base_url: Option<String>,
}

impl HostToolManager {
    /// Create a new manager from parsed tool entries.
    #[must_use]
    pub fn new(tools: Vec<ToolEntry>, arch: impl Into<String>, install_dir: PathBuf) -> Self {
        Self {
            arch: arch.into(),
            install_dir,
            tools,
            bundle_dir: None,
            #[cfg(test)]
            download_base_url: None,
        }
    }

    /// Set an app-bundle directory containing pre-built binaries.
    ///
    /// When set, `install_one` will try to stage and verify from this directory
    /// before falling back to a CDN download.
    #[must_use]
    pub fn with_bundle_dir(mut self, dir: PathBuf) -> Self {
        self.bundle_dir = Some(dir);
        self
    }

    #[cfg(test)]
    #[must_use]
    fn with_download_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.download_base_url = Some(base_url.into());
        self
    }

    /// Install all configured host tools.
    ///
    /// For each tool: verify existing binary on disk → try bundle → download →
    /// verify pinned binary SHA-256 → chmod `0o755` → atomic `rename`.
    pub async fn install_all(
        &self,
        progress: Option<&ProgressCallback>,
    ) -> Result<(), HostToolError> {
        tokio::fs::create_dir_all(&self.install_dir)
            .await
            .map_err(HostToolError::Io)?;

        let total = self.tools.len();
        for (idx, tool) in self.tools.iter().enumerate() {
            self.install_one(tool, idx + 1, total, progress).await?;
        }

        Ok(())
    }

    /// Resolve `(expected_artifact_sha256, expected_binary_sha256)` for `tool`.
    ///
    /// Both bare binaries and archive-packaged tools require a pinned SHA-256
    /// for the final executable on disk; sidecar files are never trusted.
    fn expected_digests<'a>(
        &'a self,
        tool: &'a ToolEntry,
        format: ArtifactFormat,
    ) -> Result<(&'a str, &'a str), HostToolError> {
        let artifact_sha =
            tool.sha256_for_arch(&self.arch)
                .ok_or_else(|| HostToolError::UnsupportedArch {
                    tool: tool.name.clone(),
                    arch: self.arch.clone(),
                })?;
        let binary_sha = match format {
            ArtifactFormat::Binary => artifact_sha,
            ArtifactFormat::Tgz => tool
                .binary_sha256_for_arch(&self.arch)
                .or_else(|| registry::pinned_binary_sha256(&tool.name, &tool.version, &self.arch))
                .ok_or_else(|| HostToolError::MissingBinaryChecksum {
                    tool: tool.name.clone(),
                    version: tool.version.clone(),
                    arch: self.arch.clone(),
                })?,
        };
        Ok((artifact_sha, binary_sha))
    }

    fn download_url_for(&self, tool: &ToolEntry) -> String {
        #[cfg(test)]
        if let Some(base) = &self.download_base_url {
            return format!(
                "{}/{}-{}",
                base.trim_end_matches('/'),
                tool.name,
                tool.version
            );
        }
        registry::download_url(&tool.name, &tool.version, &self.arch)
    }

    /// Install a single tool atomically.
    async fn install_one(
        &self,
        tool: &ToolEntry,
        current: usize,
        total: usize,
        progress: Option<&ProgressCallback>,
    ) -> Result<(), HostToolError> {
        let format = registry::artifact_format(&tool.name);
        let (expected_artifact_sha, expected_binary_sha) = self.expected_digests(tool, format)?;
        let dest = self.install_dir.join(&tool.name);

        let pg = |phase: PreparePhase| {
            if let Some(cb) = progress {
                cb(PrepareProgress {
                    name: tool.name.clone(),
                    current,
                    total,
                    phase,
                });
            }
        };

        pg(PreparePhase::Checking);

        // Always re-hash any pre-existing file on disk against the pinned
        // binary SHA-256 (rejecting symlinks and tampered binaries).
        if self.is_cached(&tool.name, expected_binary_sha).await {
            mark_executable(&dest).await?;
            remove_legacy_sidecar(&self.install_dir, &tool.name).await;
            pg(PreparePhase::Cached);
            info!(tool = %tool.name, "already installed, pinned binary checksum matches");
            return Ok(());
        }

        // Try to stage and verify from the app bundle before downloading from CDN.
        if self
            .try_install_from_bundle(tool, &dest, expected_binary_sha)
            .await?
        {
            remove_legacy_sidecar(&self.install_dir, &tool.name).await;
            pg(PreparePhase::Ready);
            info!(tool = %tool.name, version = %tool.version, "installed from bundle");
            return Ok(());
        }

        // Stage download and extraction inside a unique private temp directory
        // in `install_dir` so `dest` never sees partial or unverified bytes and
        // the final `rename` stays on the same filesystem.
        let staging_dir = tempfile::Builder::new()
            .prefix(&format!(".{}-stage-", tool.name))
            .tempdir_in(&self.install_dir)
            .map_err(HostToolError::Io)?;
        let staged_bin = staging_dir.path().join(&tool.name);
        let url = self.download_url_for(tool);

        match format {
            ArtifactFormat::Binary => {
                download_and_verify(
                    &url,
                    &staged_bin,
                    expected_artifact_sha,
                    &tool.name,
                    |dl, tot| {
                        pg(PreparePhase::Downloading {
                            downloaded: dl,
                            total: tot,
                        });
                    },
                )
                .await
                .map_err(HostToolError::Asset)?;
            }
            ArtifactFormat::Tgz => {
                let staged_tgz = staging_dir.path().join("archive.tgz");
                download_and_verify(
                    &url,
                    &staged_tgz,
                    expected_artifact_sha,
                    &tool.name,
                    |dl, tot| {
                        pg(PreparePhase::Downloading {
                            downloaded: dl,
                            total: tot,
                        });
                    },
                )
                .await
                .map_err(HostToolError::Asset)?;

                pg(PreparePhase::Verifying);
                let inner_path = registry::tgz_inner_path(&tool.name);
                let archive_path = staged_tgz.clone();
                let target_bin = staged_bin.clone();
                let tool_name = tool.name.clone();
                let expected_bin = expected_binary_sha.to_string();
                tokio::task::spawn_blocking(move || {
                    extract_and_verify_from_tgz(
                        &archive_path,
                        inner_path,
                        &target_bin,
                        &tool_name,
                        &expected_bin,
                    )
                })
                .await
                .map_err(|e| HostToolError::Io(std::io::Error::other(e)))??;
            }
        }

        mark_executable(&staged_bin).await?;
        tokio::fs::rename(&staged_bin, &dest)
            .await
            .map_err(HostToolError::Io)?;
        remove_legacy_sidecar(&self.install_dir, &tool.name).await;

        pg(PreparePhase::Ready);
        info!(tool = %tool.name, version = %tool.version, "installed");
        Ok(())
    }

    /// Check whether `<install_dir>/<name>` is a regular file whose SHA-256
    /// matches `expected_binary_sha`.
    async fn is_cached(&self, name: &str, expected_binary_sha: &str) -> bool {
        let path = self.install_dir.join(name);
        verify_regular_file_sha256(&path, name, expected_binary_sha)
            .await
            .is_ok()
    }

    /// Try to install a tool from the app bundle directory.
    ///
    /// Copies into a randomized `O_CREAT | O_EXCL` temp file in `install_dir`,
    /// verifies the copied bytes against `expected_binary_sha`, sets `0o755`
    /// permissions, and atomically renames over `dest`.
    async fn try_install_from_bundle(
        &self,
        tool: &ToolEntry,
        dest: &Path,
        expected_binary_sha: &str,
    ) -> Result<bool, HostToolError> {
        let Some(bundle_dir) = &self.bundle_dir else {
            return Ok(false);
        };

        let src = bundle_dir.join(&tool.name);
        match tokio::fs::symlink_metadata(&src).await {
            Ok(meta) if meta.file_type().is_file() => {}
            _ => return Ok(false),
        }

        let tmp = tempfile::NamedTempFile::new_in(&self.install_dir).map_err(HostToolError::Io)?;
        {
            use tokio::io::AsyncWriteExt;
            match tokio::fs::read(&src).await {
                Ok(bytes) => {
                    let std_file = tmp.as_file().try_clone().map_err(HostToolError::Io)?;
                    let mut async_file = tokio::fs::File::from_std(std_file);
                    if let Err(e) = async_file.write_all(&bytes).await {
                        let _ = tmp.close();
                        info!(tool = %tool.name, error = %e, "bundle copy failed, will download");
                        return Ok(false);
                    }
                    async_file.flush().await.map_err(HostToolError::Io)?;
                }
                Err(e) => {
                    let _ = tmp.close();
                    info!(tool = %tool.name, error = %e, "bundle read failed, will download");
                    return Ok(false);
                }
            }
        }
        let tmp_path = tmp.into_temp_path();

        match sha256_file(&tmp_path).await {
            Ok(actual) if actual == expected_binary_sha => {}
            Ok(_) => {
                let _ = tmp_path.close();
                info!(tool = %tool.name, "bundle binary checksum mismatch, will download");
                return Ok(false);
            }
            Err(_) => {
                let _ = tmp_path.close();
                info!(tool = %tool.name, "bundle checksum read failed, will download");
                return Ok(false);
            }
        }

        mark_executable(&tmp_path).await?;
        if let Err(e) = tmp_path.persist(dest) {
            info!(tool = %tool.name, error = %e, "bundle persist failed, will download");
            return Ok(false);
        }

        Ok(true)
    }

    /// Validate that all configured tools are installed as regular files and
    /// their on-disk binary SHA-256 digests match the pinned checksums.
    pub async fn validate_all(&self) -> Result<(), HostToolError> {
        for tool in &self.tools {
            let format = registry::artifact_format(&tool.name);
            let (_artifact_sha, expected_binary_sha) = self.expected_digests(tool, format)?;
            let path = self.install_dir.join(&tool.name);
            verify_regular_file_sha256(&path, &tool.name, expected_binary_sha).await?;
        }
        Ok(())
    }

    /// Returns the install directory.
    #[must_use]
    pub fn install_dir(&self) -> &Path {
        &self.install_dir
    }

    /// Returns the list of tool entries.
    #[must_use]
    pub fn tools(&self) -> &[ToolEntry] {
        &self.tools
    }
}

/// Verify that `path` is a regular file (never following symlinks) whose
/// SHA-256 matches `expected_binary_sha`.
async fn verify_regular_file_sha256(
    path: &Path,
    name: &str,
    expected_binary_sha: &str,
) -> Result<(), HostToolError> {
    let meta = match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(HostToolError::NotInstalled(name.to_string()));
        }
        Err(e) => return Err(HostToolError::Io(e)),
    };
    if !meta.file_type().is_file() {
        return Err(HostToolError::InvalidFileType(path.display().to_string()));
    }
    let actual = sha256_file(path).await.map_err(HostToolError::Asset)?;
    if actual != expected_binary_sha {
        return Err(HostToolError::Asset(
            arcbox_asset::AssetError::ChecksumMismatch {
                name: name.to_string(),
                expected: expected_binary_sha.to_string(),
                actual,
            },
        ));
    }
    Ok(())
}

/// Mark a file as executable (`0o755`).
#[cfg(unix)]
async fn mark_executable(path: &Path) -> Result<(), HostToolError> {
    use std::os::unix::fs::PermissionsExt;
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .await
        .map_err(HostToolError::Io)?;
    Ok(())
}

#[cfg(not(unix))]
async fn mark_executable(_path: &Path) -> Result<(), HostToolError> {
    Ok(())
}

/// Best-effort cleanup of legacy `{name}.sha256` sidecars from pre-V-02 installs.
async fn remove_legacy_sidecar(install_dir: &Path, name: &str) {
    let _ = tokio::fs::remove_file(install_dir.join(format!("{name}.sha256"))).await;
}

/// Extract a single regular-file binary from a `.tgz` archive into `staged_dest`
/// (`O_CREAT | O_EXCL`) and verify its SHA-256 against `expected_binary_sha`.
fn extract_and_verify_from_tgz(
    archive_path: &Path,
    inner_path: &str,
    staged_dest: &Path,
    tool_name: &str,
    expected_binary_sha: &str,
) -> Result<(), HostToolError> {
    let file = std::fs::File::open(archive_path).map_err(HostToolError::Io)?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut archive = tar::Archive::new(gz);

    for entry in archive.entries().map_err(HostToolError::Io)? {
        let mut entry = entry.map_err(HostToolError::Io)?;
        let path = entry.path().map_err(HostToolError::Io)?;
        if path.to_string_lossy() != inner_path {
            continue;
        }
        if !entry.header().entry_type().is_file() {
            return Err(HostToolError::InvalidFileType(format!(
                "{}:{inner_path}",
                archive_path.display()
            )));
        }

        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(staged_dest)
            .map_err(HostToolError::Io)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = entry.read(&mut buf).map_err(HostToolError::Io)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            out.write_all(&buf[..n]).map_err(HostToolError::Io)?;
        }
        out.flush().map_err(HostToolError::Io)?;
        drop(out);

        let actual = format!("{:x}", hasher.finalize());
        if actual != expected_binary_sha {
            return Err(HostToolError::Asset(
                arcbox_asset::AssetError::ChecksumMismatch {
                    name: tool_name.to_string(),
                    expected: expected_binary_sha.to_string(),
                    actual,
                },
            ));
        }
        return Ok(());
    }

    Err(HostToolError::ExtractFailed {
        archive: archive_path.display().to_string(),
        inner: inner_path.to_string(),
    })
}

/// Errors from host tool operations.
#[derive(Debug, thiserror::Error)]
pub enum HostToolError {
    #[error("asset error: {0}")]
    Asset(#[from] arcbox_asset::AssetError),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("tool '{tool}' has no binary for architecture '{arch}'")]
    UnsupportedArch { tool: String, arch: String },

    #[error("tool '{tool}' v{version} ({arch}) is missing a pinned binary SHA-256 digest")]
    MissingBinaryChecksum {
        tool: String,
        version: String,
        arch: String,
    },

    #[error("tool '{0}' is not installed")]
    NotInstalled(String),

    #[error("refusing non-regular tool binary at '{0}'")]
    InvalidFileType(String),

    #[error("failed to extract '{inner}' from archive '{archive}'")]
    ExtractFailed { archive: String, inner: String },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lockfile::{ArchEntry, ToolGroup, parse_tools_for_group};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sha256_bytes(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    fn make_tool(name: &str, sha: &str, binary_sha: Option<&str>) -> ToolEntry {
        ToolEntry {
            name: name.to_string(),
            group: ToolGroup::Docker,
            version: "1.0.0".to_string(),
            arch: std::collections::HashMap::from([(
                "arm64".to_string(),
                ArchEntry {
                    sha256: sha.to_string(),
                    binary_sha256: binary_sha.map(str::to_string),
                },
            )]),
        }
    }

    fn build_tgz(inner_path: &str, payload: &[u8]) -> Vec<u8> {
        let mut tar_builder = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar_builder
            .append_data(&mut header, inner_path, payload)
            .unwrap();
        tar_builder.into_inner().unwrap().finish().unwrap()
    }

    async fn serve_bytes(payload: Vec<u8>) -> (String, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let body = payload.clone();
                tokio::spawn(async move {
                    let mut req_buf = [0u8; 1024];
                    let _ = sock.read(&mut req_buf).await;
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), hits)
    }

    #[test]
    fn repo_assets_lock_resolves_pinned_binary_digests_for_managed_tools() {
        let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets.lock");
        let lock_toml = std::fs::read_to_string(&lock_path).unwrap();
        for group in [ToolGroup::Docker, ToolGroup::Kubernetes] {
            let tools = parse_tools_for_group(&lock_toml, group).unwrap();
            assert!(!tools.is_empty());
            for arch in ["arm64", "x86_64"] {
                let mgr = HostToolManager::new(tools.clone(), arch, PathBuf::new());
                for tool in mgr.tools() {
                    let fmt = registry::artifact_format(&tool.name);
                    let (art, bin) = mgr.expected_digests(tool, fmt).unwrap();
                    assert_eq!(art.len(), 64, "{} ({arch}) artifact sha", tool.name);
                    assert_eq!(bin.len(), 64, "{} ({arch}) binary sha", tool.name);
                }
            }
        }
    }

    #[tokio::test]
    async fn install_and_validate_tgz_verifies_pinned_binary_and_stages_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let bin_bytes = b"#!/bin/sh\necho verified-docker\n";
        let bin_sha = sha256_bytes(bin_bytes);
        let tgz_bytes = build_tgz("docker/docker", bin_bytes);
        let tgz_sha = sha256_bytes(&tgz_bytes);
        let (base_url, hits) = serve_bytes(tgz_bytes).await;

        let tool = make_tool("docker", &tgz_sha, Some(&bin_sha));
        let mgr = HostToolManager::new(vec![tool], "arm64", dir.path().to_path_buf())
            .with_download_base_url(base_url);

        mgr.install_all(None).await.unwrap();
        mgr.validate_all().await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let dest = dir.path().join("docker");
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), bin_bytes);

        // Only the installed `docker` executable should remain in `install_dir`.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("docker")]);

        // Re-running hits the verified on-disk binary cache without re-downloading.
        mgr.install_all(None).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tampered_or_symlinked_preexisting_binary_is_detected_and_atomically_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let bin_bytes = b"genuine-docker-binary";
        let bin_sha = sha256_bytes(bin_bytes);
        let tgz_bytes = build_tgz("docker/docker", bin_bytes);
        let tgz_sha = sha256_bytes(&tgz_bytes);
        let (base_url, _) = serve_bytes(tgz_bytes).await;

        let dest = dir.path().join("docker");
        // Tampered binary + matching legacy `.sha256` sidecar must NOT fool validation.
        tokio::fs::write(&dest, b"malicious-payload").await.unwrap();
        tokio::fs::write(dir.path().join("docker.sha256"), &tgz_sha)
            .await
            .unwrap();

        let tool = make_tool("docker", &tgz_sha, Some(&bin_sha));
        let mgr = HostToolManager::new(vec![tool], "arm64", dir.path().to_path_buf())
            .with_download_base_url(base_url);

        assert!(matches!(
            mgr.validate_all().await,
            Err(HostToolError::Asset(
                arcbox_asset::AssetError::ChecksumMismatch { .. }
            ))
        ));

        // Replace `dest` with a symlink pointing outside `install_dir` whose target
        // even has the expected bytes: `validate_all` must reject the symlink and
        // `install_all` must atomically `rename` over the link without touching victim.
        tokio::fs::remove_file(&dest).await.unwrap();
        let victim = outside.path().join("victim");
        tokio::fs::write(&victim, b"untouched-victim")
            .await
            .unwrap();
        std::os::unix::fs::symlink(&victim, &dest).unwrap();
        assert!(matches!(
            mgr.validate_all().await,
            Err(HostToolError::InvalidFileType(_))
        ));

        mgr.install_all(None).await.unwrap();
        mgr.validate_all().await.unwrap();
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), bin_bytes);
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched-victim");
        assert!(!dir.path().join("docker.sha256").exists());
    }

    #[tokio::test]
    async fn bad_archive_or_extracted_binary_digest_leaves_destination_uncorrupted() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("docker");
        tokio::fs::write(&dest, b"previous-on-disk-bytes")
            .await
            .unwrap();

        // Valid outer archive digest, but extracted `docker/docker` mismatches pinned binary sha.
        let tgz_bytes = build_tgz("docker/docker", b"unexpected-extracted-binary");
        let tgz_sha = sha256_bytes(&tgz_bytes);
        let (base_url, _) = serve_bytes(tgz_bytes).await;

        let wrong_bin_sha = sha256_bytes(b"pinned-binary-that-does-not-match");
        let mgr_bad_inner = HostToolManager::new(
            vec![make_tool("docker", &tgz_sha, Some(&wrong_bin_sha))],
            "arm64",
            dir.path().to_path_buf(),
        )
        .with_download_base_url(&base_url);

        assert!(matches!(
            mgr_bad_inner.install_all(None).await,
            Err(HostToolError::Asset(
                arcbox_asset::AssetError::ChecksumMismatch { .. }
            ))
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous-on-disk-bytes");

        // Bad outer archive digest is also rejected before extraction.
        let mgr_bad_outer = HostToolManager::new(
            vec![make_tool("docker", "deadbeef", Some(&wrong_bin_sha))],
            "arm64",
            dir.path().to_path_buf(),
        )
        .with_download_base_url(base_url);
        assert!(matches!(
            mgr_bad_outer.install_all(None).await,
            Err(HostToolError::Asset(
                arcbox_asset::AssetError::ChecksumMismatch { .. }
            ))
        ));
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous-on-disk-bytes");

        // No temporary staging directories or `.tmp` files leaked.
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("docker")]);

        // Unpinned Tgz version without `binary_sha256` fails closed.
        let unpinned = HostToolManager::new(
            vec![make_tool("docker", &tgz_sha, None)],
            "arm64",
            dir.path().to_path_buf(),
        );
        assert!(matches!(
            unpinned.validate_all().await,
            Err(HostToolError::MissingBinaryChecksum { .. })
        ));
    }

    #[tokio::test]
    async fn bundle_install_verifies_pinned_binary_digest_and_sets_executable_mode() {
        let install_dir = tempfile::tempdir().unwrap();
        let bundle_dir = tempfile::tempdir().unwrap();
        let good_bytes = b"bundled-docker-binary";
        let good_sha = sha256_bytes(good_bytes);

        // Mismatched bundled binary is rejected without writing `dest`.
        tokio::fs::write(bundle_dir.path().join("docker"), b"tampered-bundle-binary")
            .await
            .unwrap();
        let tool = make_tool("docker", "unused-archive-sha", Some(&good_sha));
        let dest = install_dir.path().join("docker");
        let mgr = HostToolManager::new(vec![tool.clone()], "arm64", install_dir.path().into())
            .with_bundle_dir(bundle_dir.path().into());

        assert!(
            !mgr.try_install_from_bundle(&tool, &dest, &good_sha)
                .await
                .unwrap()
        );
        assert!(!dest.exists());

        // Matching bundled binary installs atomically with `0o755`.
        tokio::fs::write(bundle_dir.path().join("docker"), good_bytes)
            .await
            .unwrap();
        mgr.install_all(None).await.unwrap();
        let meta = std::fs::symlink_metadata(&dest).unwrap();
        assert!(meta.file_type().is_file());
        assert_eq!(meta.permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::read(&dest).unwrap(), good_bytes);
    }
}
