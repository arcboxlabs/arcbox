//! Volume creation handler enforcing V-02 bind-mount path restrictions on `local` driver options.

use axum::body::Body;
use axum::extract::{OriginalUri, State};
use axum::http::{Request, header};
use axum::response::Response;

use super::proxy_to_system_vm;
use crate::api::AppState;
use crate::error::Result;
use crate::host_path::{MountPolicy, validate_and_rewrite_volume_create_body};

/// Maximum JSON request body size accepted by `POST /volumes/create` (4 MiB).
const MAX_VOLUME_CREATE_BODY_BYTES: usize = 4 * 1024 * 1024;

/// Validates `DriverOpts.device` on `POST /volumes/create` before proxying to guest `dockerd`.
#[tracing::instrument(
    name = "docker.volume.create",
    skip(state, req),
    fields(uri = %uri, utility_vm = "native"),
    err
)]
pub async fn create_volume(
    State(state): State<AppState>,
    OriginalUri(uri): OriginalUri,
    req: Request<Body>,
) -> Result<Response> {
    let (mut parts, body) = req.into_parts();
    let body_bytes = crate::error::read_bounded_body(body, MAX_VOLUME_CREATE_BODY_BYTES).await?;
    let policy = MountPolicy::from_runtime(&state.runtime);
    let body_bytes = validate_and_rewrite_volume_create_body(body_bytes, &policy)?;
    parts.headers.remove(header::CONTENT_LENGTH);
    proxy_to_system_vm(
        &state,
        &uri,
        Request::from_parts(parts, Body::from(body_bytes)),
    )
    .await
}
