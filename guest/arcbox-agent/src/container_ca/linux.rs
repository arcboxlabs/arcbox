//! Linux entry points for `InjectContainerCaRequest` over local `dockerd` and `containerd`.

use std::fs;
use std::path::{Path, PathBuf};

use arcbox_connect::v1::{InjectContainerCaRequest, InjectContainerCaResponse};
use arcbox_constants::paths::DOCKER_API_UNIX_SOCKET;
use arcbox_local_ca::PublicAuthority;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;

use super::{
    ContainerInspect, UNAVAILABLE_WARNING, effective_fingerprint, reconcile_container_layers,
};
use crate::rpc::{ErrorResponse, RpcResponse};

const MARKER_DIR: &str = "/run/arcbox/ca-injected";

/// Removes the cached CA fingerprint marker when a container is destroyed.
pub fn remove_marker(container_id: &str) {
    if !container_id.is_empty()
        && container_id.len() <= 128
        && container_id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        let _ = fs::remove_file(Path::new(MARKER_DIR).join(container_id));
    }
}

async fn inspect_container_json(id: &str) -> anyhow::Result<ContainerInspect> {
    let mut stream = UnixStream::connect(DOCKER_API_UNIX_SOCKET).await?;
    let req = format!("GET /containers/{id}/json HTTP/1.0\r\nHost: localhost\r\n\r\n");
    stream.write_all(req.as_bytes()).await?;
    stream.shutdown().await?;

    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await?;
    let body_start = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow::anyhow!("incomplete Docker inspect HTTP response"))?
        + 4;
    let (headers, body) = buf.split_at(body_start);
    let first_line =
        std::str::from_utf8(headers.split(|&b| b == b'\n').next().unwrap_or_default())?;
    let status: hyper::StatusCode = first_line
        .split_ascii_whitespace()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("missing HTTP status"))?
        .parse()?;
    anyhow::ensure!(status.is_success(), "Docker inspect returned {status}");
    Ok(serde_json::from_slice(body)?)
}

/// Handles `InjectContainerCaRequest` in a single guest-local pass.
pub async fn inject(req: InjectContainerCaRequest) -> RpcResponse {
    let id = req.container_id.trim().to_owned();
    if id.is_empty() || id.len() > 128 || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return RpcResponse::Error(ErrorResponse::new(
            400,
            format!("invalid container id {id:?}"),
        ));
    }
    if req.ca_pem.trim().is_empty() {
        return RpcResponse::InjectContainerCa(InjectContainerCaResponse {
            injected: false,
            warnings: vec![UNAVAILABLE_WARNING.to_owned()],
            ..Default::default()
        });
    }
    let authority = match PublicAuthority::from_pem(req.ca_pem.as_bytes()) {
        Ok(auth) => auth,
        Err(err) => {
            return RpcResponse::Error(ErrorResponse::new(400, format!("invalid CA PEM: {err}")));
        }
    };
    let fingerprint = effective_fingerprint(&req.ca_fingerprint, &authority);

    let inspect = match inspect_container_json(&id).await {
        Ok(v) => v,
        Err(err) => {
            return RpcResponse::Error(ErrorResponse::new(
                502,
                format!("inspect container {id}: {err:#}"),
            ));
        }
    };
    let full_id = if !inspect.id.is_empty()
        && inspect.id.len() <= 128
        && inspect.id.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        inspect.id.clone()
    } else {
        id
    };

    if inspect.is_opted_out() {
        return RpcResponse::InjectContainerCa(InjectContainerCaResponse::default());
    }
    if let Some(reason) = inspect.unsupported_reason() {
        return RpcResponse::InjectContainerCa(InjectContainerCaResponse {
            injected: false,
            warnings: vec![reason.to_owned()],
            ..Default::default()
        });
    }
    if fs::read_to_string(Path::new(MARKER_DIR).join(&full_id))
        .is_ok_and(|cached| cached.trim() == fingerprint)
    {
        return RpcResponse::InjectContainerCa(InjectContainerCaResponse {
            injected: true,
            applied_fingerprint: fingerprint,
            ..Default::default()
        });
    }

    let (upper_dir, lower_dirs) = match inspect.graph_driver_overlay_dirs() {
        Some(paths) => paths,
        None => match crate::containerd::container_snapshot_paths(&full_id).await {
            Ok(paths) => match paths.upper_dir {
                Some(upper) if !upper.is_empty() => (
                    PathBuf::from(upper),
                    paths.lower_dirs.into_iter().map(PathBuf::from).collect(),
                ),
                _ => {
                    return RpcResponse::Error(ErrorResponse::new(
                        500,
                        format!("container {full_id} snapshot has no writable upper_dir"),
                    ));
                }
            },
            Err(err) => {
                return RpcResponse::Error(ErrorResponse::new(
                    502,
                    format!("resolve container {full_id} layers: {err}"),
                ));
            }
        },
    };

    match tokio::task::spawn_blocking(move || {
        reconcile_container_layers(
            &full_id,
            &inspect,
            &upper_dir,
            &lower_dirs,
            &authority,
            &fingerprint,
            Path::new(MARKER_DIR),
        )
    })
    .await
    {
        Ok(Ok(resp)) => RpcResponse::InjectContainerCa(resp),
        Ok(Err(err)) => RpcResponse::Error(ErrorResponse::new(
            500,
            format!("inject container CA: {err:#}"),
        )),
        Err(err) => RpcResponse::Error(ErrorResponse::new(
            500,
            format!("inject container CA task failed: {err}"),
        )),
    }
}
