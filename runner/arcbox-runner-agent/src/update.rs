//! Self-update executor: download → verify → probe → swap.
//!
//! The exec is deliberately *not* here. [`apply`] leaves the verified binary
//! at the managed path and hands it back; the caller records it on the
//! [`crate::handover::Handover`], and `main` execs it once the process has
//! torn down. See [`crate::reexec`] for why that ordering matters.
//!
//! Two trigger paths feed the same download-verify-swap pipeline, and they
//! rest on **different trust models** — reason about them separately:
//!
//! - **Gateway-push** ([`UpdatePayload::from_wire`]): the gateway supplies
//!   both the URL and the sha256, and the CDN only supplies the bytes. A
//!   compromised CDN can't serve a payload the gateway hasn't sanctioned —
//!   the checksum is an independent integrity root.
//! - **Manual/recovery** ([`resolve_latest`]): the CDN is the sole authority
//!   — the `.sha256` sidecar is fetched from the same origin as the binary,
//!   so verification only adds TLS-transport + corruption integrity beyond
//!   what HTTPS already provides. The trust model is equivalent to
//!   `curl https://cdn/... | sh` from that origin. Acceptable for a
//!   recovery/bootstrap path that the operator invokes deliberately; the
//!   gateway path remains the authoritative rollout mechanism.
//!
//! Common to both: the `--version` probe of the downloaded binary is the
//! loop-breaker — a mis-registered release whose binary reports the wrong
//! version can never be installed, so the agent can never exec itself into
//! an update cycle.
//!
//! Self-update only manages binaries it owns: the running executable must be
//! the managed path (`<data_dir>/bin/arcbox-runner-agent`, where
//! `quick install-service` and the install script place it). A dev build or
//! a hand-installed binary elsewhere parks on the expected version exactly
//! as before self-update existed.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use arcbox_runner_proto::v1::AgentUpdate;
use sha2::{Digest, Sha256};
use tracing::info;

use crate::config::AgentConfig;

/// Name of the previous binary, kept beside the managed one after a swap —
/// forensics only; recovery from a bad release is re-promoting the previous
/// version server-side, not a local rollback.
const PREVIOUS_SUFFIX: &str = "arcbox-runner-agent.prev";

/// Explicit HTTP connect timeout for self-update metadata and binary fetches.
const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Overall HTTP request timeout for small CDN metadata files (`latest.json`, `.sha256`).
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Overall HTTP request timeout for downloading the agent binary payload.
const BINARY_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

/// ArcBox Apple Developer Team ID required on macOS self-update binaries.
#[cfg(any(test, target_os = "macos"))]
const ARCBOX_TEAM_ID: &str = "422ACSY6Y5";

/// A pushed update that actually carries a download. Wire payloads without a
/// URL (pre-registry gateways, releases missing this platform's asset) stay
/// on the park path and never construct one of these.
#[derive(Debug, Clone)]
pub struct UpdatePayload {
    pub expected_version: String,
    pub binary_url: String,
    pub binary_sha256: String,
}

impl UpdatePayload {
    /// Extract the downloadable payload from a wire `AgentUpdate`; `None`
    /// when the gateway sent only an expected version (the park path).
    pub fn from_wire(update: &AgentUpdate) -> Option<Self> {
        if update.binary_url.is_empty() {
            return None;
        }
        Some(Self {
            expected_version: update.expected_version.clone(),
            binary_url: update.binary_url.clone(),
            binary_sha256: update.binary_sha256.clone(),
        })
    }
}

/// The running executable is not the managed binary, so self-update declines
/// to touch it. Typed so callers park (operator manages this binary) instead
/// of retrying.
#[derive(Debug, thiserror::Error)]
#[error("running binary {current} is not the managed {managed}; self-update declined")]
pub struct UnmanagedBinary {
    current: String,
    managed: String,
}

/// The path `quick install-service` and the self-updater own.
pub fn managed_binary(config: &AgentConfig) -> PathBuf {
    config.data_dir.join("bin").join("arcbox-runner-agent")
}

/// Root of the release CDN's runner-agent layout. The manual self-update
/// path (`quick self-update`) resolves versions and asset URLs here, in
/// lockstep with the publish pipeline (see `.github/workflows/
/// release-runner-agent.yml`). Gateway-pushed updates use the URL the
/// gateway sends and don't depend on this constant.
const CDN_RUNNER_AGENT_BASE: &str = "https://release.arcboxcdn.com/runner/agent";

/// Resolve the latest published version from the CDN and build the
/// corresponding [`UpdatePayload`] for this host's platform. Two client →
/// CDN contracts are pinned here: `latest.json`'s `{"version": "vX.Y.Z"}`
/// schema, and the `arcbox-runner-agent-<os>-<arch>` asset layout with a
/// `<hex>  <name>` `.sha256` sidecar. Kept narrow: this is the
/// recovery/bootstrap path — gateway pushes remain the authoritative
/// rollout mechanism.
pub async fn resolve_latest(host_os: &str, host_arch: &str) -> Result<UpdatePayload> {
    #[derive(serde::Deserialize)]
    struct Latest {
        version: String,
    }

    validate_version(host_os).context("validating host_os")?;
    validate_version(host_arch).context("validating host_arch")?;

    let client = http_client(HTTP_CONNECT_TIMEOUT, METADATA_REQUEST_TIMEOUT)?;
    let latest_url = format!("{CDN_RUNNER_AGENT_BASE}/latest.json");
    let latest_body = client
        .get(&latest_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("fetching {latest_url}"))?
        .text()
        .await
        .with_context(|| format!("reading body of {latest_url}"))?;
    let latest: Latest =
        serde_json::from_str(&latest_body).with_context(|| format!("parsing {latest_url}"))?;
    validate_version(&latest.version).context("validating latest.json version")?;

    let asset_name = format!("arcbox-runner-agent-{host_os}-{host_arch}");
    let binary_url = format!("{CDN_RUNNER_AGENT_BASE}/{}/{asset_name}", latest.version);
    let sha_url = format!("{binary_url}.sha256");
    let sha_body = client
        .get(&sha_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("fetching {sha_url}"))?
        .text()
        .await
        .with_context(|| format!("reading body of {sha_url}"))?;
    // `shasum -a 256`-style sidecar: `<hex>  <name>`, hash first.
    let binary_sha256 = sha_body
        .split_whitespace()
        .next()
        .with_context(|| format!("empty sha256 sidecar at {sha_url}"))?
        .to_owned();

    // `latest.json`'s `version` carries the `v` prefix (the tag minus
    // `runner-agent-`); `--version` output is bare `CARGO_PKG_VERSION`, and
    // `probe_version` compares the two directly.
    let expected_version = latest
        .version
        .strip_prefix('v')
        .unwrap_or(&latest.version)
        .to_owned();
    validate_version(&expected_version).context("validating normalized expected_version")?;

    Ok(UpdatePayload {
        expected_version,
        binary_url,
        binary_sha256,
    })
}

/// Download, verify, probe, and swap `payload` into the managed path,
/// returning that path — the image the process should come back as.
///
/// Everything up to, and not including, the exec: the new binary is left at
/// the managed path and the old one beside it as `.prev`. Nothing here
/// replaces the process, so the whole pipeline is testable in-process, and the
/// exec happens where destructors have already run.
pub async fn apply(config: &AgentConfig, payload: &UpdatePayload) -> Result<PathBuf> {
    validate_version(&payload.expected_version)?;
    let managed = managed_binary(config);
    let current = std::env::current_exe().context("resolving the current binary path")?;
    ensure_managed(&current, &managed)?;

    info!(
        version = %payload.expected_version,
        url = %payload.binary_url,
        "self-update: downloading"
    );
    let staged = download_verified(config, payload).await?;
    // Verify the Apple code signature BEFORE running `--version` so an
    // unsigned or wrong-team binary is never executed or installed.
    if let Err(err) = verify_and_probe(&staged, &payload.expected_version).await {
        let _ = tokio::fs::remove_file(&staged).await;
        return Err(err);
    }

    // Two same-directory renames, not a copy: the running image keeps its
    // (now unlinked via .prev) inode, and the managed path becomes the new
    // binary. A single-syscall atomic swap would eliminate the transient
    // absence between the two renames, but macOS's `renamex_np` and Linux's
    // `renameat2` diverge enough that going through them is not worth the
    // portability tax for a window that only opens on same-fs `rename(2)`
    // failure — effectively ENOSPC/EIO. Recovery from a failed second
    // rename is `quick install-service` (or manually moving `.prev` back
    // into place); the caller sees the propagated error.
    let previous = managed.with_file_name(PREVIOUS_SUFFIX);
    tokio::fs::rename(&managed, &previous)
        .await
        .with_context(|| format!("parking previous binary at {}", previous.display()))?;
    tokio::fs::rename(&staged, &managed)
        .await
        .with_context(|| format!("installing new binary at {}", managed.display()))?;
    info!(version = %payload.expected_version, "self-update: binary swapped; re-executing");
    Ok(managed)
}

async fn verify_and_probe(staged: &Path, expected_version: &str) -> Result<()> {
    verify_code_signature(staged).await?;
    probe_version(staged, expected_version).await
}

/// Validates a target version or platform identifier (`^[A-Za-z0-9._-]+$`),
/// rejecting empty strings, leading `-` or `.`, and `..` path traversal.
fn validate_version(version: &str) -> Result<()> {
    let valid = !version.is_empty()
        && version.len() <= 128
        && !version.starts_with('-')
        && !version.starts_with('.')
        && !version.contains("..")
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !valid {
        bail!("invalid target version {version:?}");
    }
    Ok(())
}

fn http_client(connect_timeout: Duration, request_timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .timeout(request_timeout)
        .build()
        .context("building self-update HTTP client")
}

/// Self-update owns exactly the managed path; refuse anything else.
/// Canonicalized on both sides so a symlinked data dir still matches.
fn ensure_managed(current: &Path, managed: &Path) -> Result<()> {
    let canonical_current = current
        .canonicalize()
        .with_context(|| format!("canonicalizing {}", current.display()))?;
    let canonical_managed = managed
        .canonicalize()
        .unwrap_or_else(|_| managed.to_path_buf());
    if canonical_current != canonical_managed {
        bail!(UnmanagedBinary {
            current: canonical_current.display().to_string(),
            managed: managed.display().to_string(),
        });
    }
    Ok(())
}

/// Fetch the binary into `<data_dir>/updates/` and require its SHA-256 to
/// match the gateway-pinned digest before anything executes or moves it.
async fn download_verified(config: &AgentConfig, payload: &UpdatePayload) -> Result<PathBuf> {
    download_verified_with_timeouts(
        config,
        payload,
        HTTP_CONNECT_TIMEOUT,
        BINARY_DOWNLOAD_TIMEOUT,
    )
    .await
}

async fn download_verified_with_timeouts(
    config: &AgentConfig,
    payload: &UpdatePayload,
    connect_timeout: Duration,
    request_timeout: Duration,
) -> Result<PathBuf> {
    validate_version(&payload.expected_version)?;
    let staging_dir = config.data_dir.join("updates");
    tokio::fs::create_dir_all(&staging_dir)
        .await
        .with_context(|| format!("creating {}", staging_dir.display()))?;

    let client = http_client(connect_timeout, request_timeout)?;
    let response = client
        .get(&payload.binary_url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .with_context(|| format!("downloading {}", payload.binary_url))?;
    let bytes = response
        .bytes()
        .await
        .with_context(|| format!("reading body of {}", payload.binary_url))?;

    let digest = hex_digest(&bytes);
    if !digest.eq_ignore_ascii_case(payload.binary_sha256.trim()) {
        bail!(
            "downloaded binary digest {digest} does not match the gateway-pinned {} for version {}",
            payload.binary_sha256,
            payload.expected_version,
        );
    }

    let staged = staging_dir.join(format!("arcbox-runner-agent-{}", payload.expected_version));
    tokio::fs::write(&staged, &bytes)
        .await
        .with_context(|| format!("writing {}", staged.display()))?;
    // HTTP carries no file modes; the exec bit is always set here.
    let executable = std::fs::Permissions::from_mode(0o755);
    tokio::fs::set_permissions(&staged, executable)
        .await
        .with_context(|| format!("marking {} executable", staged.display()))?;
    Ok(staged)
}

#[cfg(target_os = "macos")]
async fn verify_code_signature(binary: &Path) -> Result<()> {
    let requirement =
        format!("=anchor apple generic and certificate leaf[subject.OU] = \"{ARCBOX_TEAM_ID}\"");
    let verify = tokio::process::Command::new("/usr/bin/codesign")
        .args(["--verify", "--deep", "--strict", "-R", &requirement, "--"])
        .arg(binary)
        .output()
        .await
        .with_context(|| format!("running codesign --verify on {}", binary.display()))?;
    if !verify.status.success() {
        bail!(
            "downloaded binary failed macOS code signature verification ({}): {}",
            verify.status,
            String::from_utf8_lossy(&verify.stderr).trim(),
        );
    }

    let inspect = tokio::process::Command::new("/usr/bin/codesign")
        .args(["-dv", "--verbose=4", "--"])
        .arg(binary)
        .output()
        .await
        .with_context(|| format!("inspecting code signature of {}", binary.display()))?;
    if !inspect.status.success() {
        bail!(
            "downloaded binary failed codesign metadata inspection ({}): {}",
            inspect.status,
            String::from_utf8_lossy(&inspect.stderr).trim(),
        );
    }
    let details = String::from_utf8_lossy(&inspect.stderr);
    let team = extract_team_identifier(&details);
    if team != Some(ARCBOX_TEAM_ID) {
        bail!(
            "downloaded binary TeamIdentifier {:?} does not match expected {ARCBOX_TEAM_ID}",
            team
        );
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unused_async)]
async fn verify_code_signature(_binary: &Path) -> Result<()> {
    Ok(())
}

#[cfg(any(test, target_os = "macos"))]
fn extract_team_identifier(codesign_stderr: &str) -> Option<&str> {
    codesign_stderr
        .lines()
        .find_map(|line| line.trim().strip_prefix("TeamIdentifier="))
        .filter(|team| !team.is_empty() && *team != "not set")
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write;
    Sha256::digest(bytes)
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
            hex
        })
}

/// Run the downloaded binary with `--version` and require it to report
/// exactly the expected version. Catches a wrong-arch binary (exec fails), a
/// truncated or corrupt file, and — critically — a release registered under
/// a version its binary does not report, which would otherwise exec-loop.
async fn probe_version(binary: &Path, expected: &str) -> Result<()> {
    let output = tokio::process::Command::new(binary)
        .arg("--version")
        .output()
        .await
        .with_context(|| format!("probing {} --version", binary.display()))?;
    if !output.status.success() {
        bail!(
            "downloaded binary failed the --version probe ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    // clap prints "arcbox-runner-agent <version>"; compare the version token.
    let reported = stdout.trim().rsplit(' ').next().unwrap_or_default();
    if reported != expected {
        bail!("downloaded binary reports version {reported}, expected {expected}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn test_config(data_dir: &Path) -> AgentConfig {
        AgentConfig {
            gateway: "http://127.0.0.1:1".to_owned(),
            runner_script: None,
            windows_runner_script: None,
            load_ceiling: 0.9,
            mem_floor_mib: 2048,
            data_dir: data_dir.to_path_buf(),
            docker: crate::config::DockerConfig {
                mode: crate::config::DockerMode::Disabled,
                linux_runner_image: "img".to_owned(),
            },
            vm: crate::config::VmConfig {
                mode: crate::config::VmMode::Disabled,
                macos_runner_image: "tahoe-base".to_owned(),
                daemon_socket: PathBuf::from("/nonexistent/arcbox.sock"),
            },
            credential_store: crate::config::CredentialMode::File,
        }
    }

    /// Serve `body` once over plain HTTP/1.1 and return the URL.
    async fn serve_once(body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/arcbox-runner-agent-darwin-arm64",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let header = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            socket.shutdown().await.unwrap();
        });
        url
    }

    fn payload(url: String, body: &[u8], version: &str) -> UpdatePayload {
        UpdatePayload {
            expected_version: version.to_owned(),
            binary_url: url,
            binary_sha256: hex_digest(body),
        }
    }

    #[test]
    fn from_wire_requires_a_url() {
        assert!(
            UpdatePayload::from_wire(&AgentUpdate {
                expected_version: "0.5.1".into(),
                binary_url: String::new(),
                binary_sha256: String::new(),
            })
            .is_none()
        );
        let payload = UpdatePayload::from_wire(&AgentUpdate {
            expected_version: "0.5.1".into(),
            binary_url: "https://example.com/x".into(),
            binary_sha256: "aa".into(),
        })
        .expect("url present");
        assert_eq!(payload.expected_version, "0.5.1");
    }

    #[tokio::test]
    async fn download_rejects_a_wrong_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let url = serve_once(b"binary bytes".to_vec()).await;
        let mut bad = payload(url, b"binary bytes", "0.5.1");
        bad.binary_sha256 = hex_digest(b"different bytes");

        let error = download_verified(&config, &bad)
            .await
            .expect_err("checksum mismatch must fail");
        assert!(error.to_string().contains("does not match"));
        // Nothing staged on failure.
        assert!(
            !config
                .data_dir
                .join("updates")
                .join("arcbox-runner-agent-0.5.1")
                .exists()
        );
    }

    #[tokio::test]
    async fn download_stages_an_executable_verified_binary() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let body = b"#!/bin/sh\necho arcbox-runner-agent 0.5.1\n".to_vec();
        let url = serve_once(body.clone()).await;

        let staged = download_verified(&config, &payload(url, &body, "0.5.1"))
            .await
            .expect("download succeeds");
        let mode = std::fs::metadata(&staged).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(std::fs::read(&staged).unwrap(), body);
    }

    #[tokio::test]
    async fn probe_accepts_matching_version_and_rejects_drift() {
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-agent");
        std::fs::write(&fake, "#!/bin/sh\necho arcbox-runner-agent 0.5.1\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

        probe_version(&fake, "0.5.1")
            .await
            .expect("version matches");
        let error = probe_version(&fake, "0.5.2")
            .await
            .expect_err("version drift must fail the probe");
        assert!(error.to_string().contains("reports version 0.5.1"));
    }

    #[tokio::test]
    async fn unmanaged_binary_is_a_typed_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let url = serve_once(Vec::new()).await;
        let error = apply(&config, &payload(url, &[], "0.5.1"))
            .await
            .expect_err("test binary does not run from the managed path");
        assert!(
            error
                .chain()
                .any(|c| c.downcast_ref::<UnmanagedBinary>().is_some()),
            "expected UnmanagedBinary, got: {error:#}"
        );
    }

    #[tokio::test]
    async fn validate_version_rejects_traversal_separators_and_leading_dash() {
        for valid in ["0.5.1", "v0.5.1", "0.5.1-rc.1", "1.2.3_arm64"] {
            validate_version(valid).unwrap_or_else(|e| panic!("rejected valid {valid}: {e}"));
        }
        for invalid in [
            "",
            ".",
            "..",
            ".hidden",
            "../evil",
            "0.5.1/../../evil",
            r"0.5.1\evil",
            "-0.5.1",
            "--version",
            "0.5..1",
            "0.5.1 beta",
            &"a".repeat(129),
        ] {
            assert!(
                validate_version(invalid).is_err(),
                "accepted invalid version {invalid:?}"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let bad = payload("http://127.0.0.1:1/unused".into(), b"x", "../escape");
        assert!(download_verified(&config, &bad).await.is_err());
    }

    #[tokio::test]
    async fn download_enforces_request_timeout_on_stalled_server() {
        let dir = tempfile::tempdir().unwrap();
        let config = test_config(dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/stalled", listener.local_addr().unwrap());
        let _server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let err = download_verified_with_timeouts(
            &config,
            &payload(url, b"body", "0.5.1"),
            Duration::from_millis(100),
            Duration::from_millis(150),
        )
        .await
        .expect_err("stalled HTTP transfer must time out");
        assert!(err.to_string().contains("downloading"), "{err:#}");
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn verify_code_signature_rejects_unsigned_and_wrong_team_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let unsigned = dir.path().join("unsigned-agent");
        std::fs::write(&unsigned, b"#!/bin/sh\necho arcbox-runner-agent 0.5.1\n").unwrap();
        std::fs::set_permissions(&unsigned, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            verify_code_signature(&unsigned).await.is_err(),
            "unsigned script must fail macOS code signature verification"
        );
        assert!(
            verify_code_signature(Path::new("/bin/ls")).await.is_err(),
            "Apple-signed system binary without Team ID 422ACSY6Y5 must be rejected"
        );
        assert_eq!(
            extract_team_identifier("Identifier=foo\nTeamIdentifier=422ACSY6Y5\n"),
            Some(ARCBOX_TEAM_ID)
        );
        assert_eq!(
            extract_team_identifier("Identifier=com.apple.ls\nTeamIdentifier=not set\n"),
            None
        );
    }
}
