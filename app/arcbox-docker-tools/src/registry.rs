//! Download URL construction and extraction logic for each ArcBox-managed host tool.

/// Format of the downloaded artifact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactFormat {
    /// A `.tgz` archive; the `docker` binary lives inside at `docker/docker`.
    Tgz,
    /// A bare binary — download and use directly.
    Binary,
}

/// Returns the download URL for the given tool name, version, and architecture.
///
/// `arch` should be `"arm64"` or `"x86_64"`.
///
/// # Panics
///
/// Panics if `name` is not a known tool.
#[must_use]
pub fn download_url(name: &str, version: &str, arch: &str) -> String {
    match name {
        "docker" => {
            let docker_arch = match arch {
                "arm64" => "aarch64",
                _ => "x86_64",
            };
            format!(
                "https://download.docker.com/mac/static/stable/{docker_arch}/docker-{version}.tgz"
            )
        }
        "docker-buildx" => {
            let gh_arch = match arch {
                "arm64" => "arm64",
                _ => "amd64",
            };
            format!(
                "https://github.com/docker/buildx/releases/download/v{version}/buildx-v{version}.darwin-{gh_arch}"
            )
        }
        "docker-compose" => {
            let compose_arch = match arch {
                "arm64" => "aarch64",
                _ => "x86_64",
            };
            format!(
                "https://github.com/docker/compose/releases/download/v{version}/docker-compose-darwin-{compose_arch}"
            )
        }
        "docker-credential-osxkeychain" => {
            let gh_arch = match arch {
                "arm64" => "arm64",
                _ => "amd64",
            };
            format!(
                "https://github.com/docker/docker-credential-helpers/releases/download/v{version}/docker-credential-osxkeychain-v{version}.darwin-{gh_arch}"
            )
        }
        "kubectl" => {
            let kubectl_arch = match arch {
                "arm64" => "arm64",
                _ => "amd64",
            };
            format!("https://dl.k8s.io/release/v{version}/bin/darwin/{kubectl_arch}/kubectl")
        }
        _ => panic!("unknown host tool: {name}"),
    }
}

/// Returns the artifact format for a given tool name.
#[must_use]
pub fn artifact_format(name: &str) -> ArtifactFormat {
    match name {
        "docker" => ArtifactFormat::Tgz,
        _ => ArtifactFormat::Binary,
    }
}

/// Returns the name of the binary inside the archive for tgz artifacts.
/// For example, the `docker` tgz contains `docker/docker`.
#[must_use]
pub fn tgz_inner_path(name: &str) -> &'static str {
    match name {
        "docker" => "docker/docker",
        _ => panic!("no tgz inner path for {name}"),
    }
}

/// Returns the pinned SHA-256 digest of the extracted executable binary for
/// known archive-packaged tool releases when `assets.lock` records only the
/// outer `.tgz` digest.
#[must_use]
pub fn pinned_binary_sha256(name: &str, version: &str, arch: &str) -> Option<&'static str> {
    let arch = match arch {
        "aarch64" => "arm64",
        "amd64" => "x86_64",
        other => other,
    };
    match (name, version, arch) {
        ("docker", "29.9.2", "arm64") => {
            Some("cbcda5a0eb03c42037e90fff45ceb78763c8f80509c0f5009c117e0ef7779b96")
        }
        ("docker", "29.9.2", "x86_64") => {
            Some("d5b507496a12ac83dee92d732230f9391dfe261164eae44dbd4331206ead083e")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_url_arm64() {
        let url = download_url("docker", "29.3.1", "arm64");
        assert_eq!(
            url,
            "https://download.docker.com/mac/static/stable/aarch64/docker-29.3.1.tgz"
        );
    }

    #[test]
    fn docker_url_x86() {
        let url = download_url("docker", "29.3.1", "x86_64");
        assert_eq!(
            url,
            "https://download.docker.com/mac/static/stable/x86_64/docker-29.3.1.tgz"
        );
    }

    #[test]
    fn buildx_url() {
        let url = download_url("docker-buildx", "0.33.0", "arm64");
        assert!(url.contains("buildx-v0.33.0.darwin-arm64"));
    }

    #[test]
    fn compose_url() {
        let url = download_url("docker-compose", "5.1.1", "arm64");
        assert!(url.contains("docker-compose-darwin-aarch64"));
    }

    #[test]
    fn credential_url() {
        let url = download_url("docker-credential-osxkeychain", "0.9.5", "x86_64");
        assert!(url.contains("docker-credential-osxkeychain-v0.9.5.darwin-amd64"));
    }

    #[test]
    fn artifact_formats() {
        assert_eq!(artifact_format("docker"), ArtifactFormat::Tgz);
        assert_eq!(artifact_format("docker-buildx"), ArtifactFormat::Binary);
        assert_eq!(artifact_format("kubectl"), ArtifactFormat::Binary);
    }

    #[test]
    fn kubectl_url_arm64() {
        let url = download_url("kubectl", "1.35.3", "arm64");
        assert_eq!(
            url,
            "https://dl.k8s.io/release/v1.35.3/bin/darwin/arm64/kubectl"
        );
    }

    #[test]
    fn pinned_docker_binary_digests_cover_both_arches() {
        assert_eq!(
            pinned_binary_sha256("docker", "29.9.2", "arm64").map(str::len),
            Some(64)
        );
        assert_eq!(
            pinned_binary_sha256("docker", "29.9.2", "aarch64"),
            pinned_binary_sha256("docker", "29.9.2", "arm64")
        );
        assert_eq!(
            pinned_binary_sha256("docker", "29.9.2", "x86_64").map(str::len),
            Some(64)
        );
        assert_eq!(
            pinned_binary_sha256("docker", "29.9.2", "amd64"),
            pinned_binary_sha256("docker", "29.9.2", "x86_64")
        );
        assert_eq!(pinned_binary_sha256("docker", "0.0.0", "arm64"), None);
    }
}
