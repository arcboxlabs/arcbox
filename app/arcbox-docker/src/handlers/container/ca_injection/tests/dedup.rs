//! Handler-level `P-01` CA fingerprint deduplication tests across
//! `create_container`, `start_container`, `stop_container`, and `remove_container`.

use axum::body::{Body, to_bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use serde_json::json;

use super::{OPT_OUT, guest, metadata, operation, root};
use crate::api::AppState;

pub(super) async fn create(state: AppState) -> Response {
    let request = Request::builder()
        .method(Method::POST)
        .uri("/containers/create")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"Image":"alpine:latest"}"#))
        .unwrap();
    let uri = OriginalUri(request.uri().clone());
    crate::handlers::create_container(State(state), uri, request)
        .await
        .unwrap()
}

async fn remove(state: AppState, id: &str) -> Response {
    let request = Request::builder()
        .method(Method::DELETE)
        .uri(format!("/containers/{id}"))
        .body(Body::empty())
        .unwrap();
    let uri = OriginalUri(request.uri().clone());
    crate::handlers::remove_container(State(state), uri, request)
        .await
        .unwrap()
}

#[tokio::test]
async fn create_and_start_reconciles_once_and_reruns_on_ca_rotation() {
    let guest = guest::Guest::new(metadata()).await;
    let ca_v1 = root();
    let ca_v2 = root();
    guest
        .state
        .ca_test_hooks
        .set_active_root(Some(ca_v1.clone()));

    // 1. `docker create` reconciles once and caches the injected CA fingerprint.
    let created = create(guest.state.clone()).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), 4096).await.unwrap()).unwrap();
    assert!(created_json["Warnings"].is_null());
    let archives_after_create = {
        let data = guest.data.lock().unwrap();
        assert_eq!(data.writes, 1);
        assert!(data.archive_requests > 0);
        data.archive_requests
    };
    assert_eq!(guest.state.ca_cache.len(), 1);

    // 2. `docker start` with the same active CA skips reconciliation completely
    //    and consumes the create-time entry.
    let started = operation(guest.state.clone(), "test", "start")
        .await
        .unwrap();
    assert_eq!(started.status(), StatusCode::NO_CONTENT);
    assert!(!started.headers().contains_key(header::WARNING));
    {
        let data = guest.data.lock().unwrap();
        assert_eq!(data.writes, 1);
        assert_eq!(data.archive_requests, archives_after_create);
    }
    assert_eq!(guest.state.ca_cache.len(), 0);

    // 3. Stop + start again reconciles: container code may have rewritten its bundles.
    assert_eq!(
        operation(guest.state.clone(), "test", "stop")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        operation(guest.state.clone(), "test", "start")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let archives_after_second_start = {
        let data = guest.data.lock().unwrap();
        assert!(data.archive_requests > archives_after_create);
        // The bundle already holds the active CA, so the rewrite is skipped.
        assert_eq!(data.writes, 1);
        data.archive_requests
    };
    assert_eq!(guest.state.ca_cache.len(), 0);

    // 4. Stop + rotate active CA -> next `start` rewrites the bundle to the new root.
    assert_eq!(
        operation(guest.state.clone(), "test", "stop")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    guest
        .state
        .ca_test_hooks
        .set_active_root(Some(ca_v2.clone()));
    let restarted = operation(guest.state.clone(), "test", "start")
        .await
        .unwrap();
    assert_eq!(restarted.status(), StatusCode::NO_CONTENT);
    {
        let data = guest.data.lock().unwrap();
        assert_eq!(data.writes, 2);
        assert!(data.archive_requests > archives_after_second_start);
        let bundle = String::from_utf8_lossy(&data.bundle);
        assert!(bundle.contains(std::str::from_utf8(&ca_v2).unwrap().trim()));
        assert!(!bundle.contains(std::str::from_utf8(&ca_v1).unwrap().trim()));
    }

    // 5. `docker rm` evicts a cached create-time entry that no start consumed.
    assert_eq!(
        operation(guest.state.clone(), "test", "stop")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        create(guest.state.clone()).await.status(),
        StatusCode::CREATED
    );
    assert_eq!(guest.state.ca_cache.len(), 1);
    assert_eq!(
        remove(guest.state.clone(), "test").await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(guest.state.ca_cache.len(), 0);

    // 6. Opt-out containers cache `OptedOut` on create and skip root loading on every start.
    let mut opted_out_meta = metadata();
    opted_out_meta["Config"]["Labels"] = json!({ OPT_OUT: "false" });
    let opted_out = guest::Guest::new(opted_out_meta).await;
    opted_out
        .state
        .ca_test_hooks
        .set_active_root(Some(b"corrupt-pem".to_vec()));
    assert_eq!(
        create(opted_out.state.clone()).await.status(),
        StatusCode::CREATED
    );
    assert_eq!(opted_out.state.ca_cache.len(), 1);
    assert_eq!(
        operation(opted_out.state.clone(), "test", "start")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(opted_out.state.ca_cache.len(), 1);
    assert_eq!(
        operation(opted_out.state.clone(), "test", "stop")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        operation(opted_out.state.clone(), "test", "start")
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(opted_out.data.lock().unwrap().archive_requests, 0);
}
