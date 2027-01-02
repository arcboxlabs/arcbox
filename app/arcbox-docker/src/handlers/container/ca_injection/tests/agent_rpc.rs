//! End-to-end handler tests for `P-01` single-shot `AgentClient::inject_container_ca`
//! delegation over both async (VZ) and blocking (HV) guest-agent transports.

use std::io::{Read as _, Write as _};
use std::os::fd::IntoRawFd as _;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use arcbox_engine::agent_client::AgentClient;
use axum::body::to_bytes;
use axum::http::{StatusCode, header};
use serde_json::json;

use super::dedup::create;
use super::{guest, metadata, operation, root};

const MSG_PING_REQUEST: u32 = 0x0001;
const MSG_PING_RESPONSE: u32 = 0x1001;
const MSG_INJECT_CA_REQUEST: u32 = 0x001D;
const MSG_INJECT_CA_RESPONSE: u32 = 0x101D;

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecordedInjectCall {
    container_id: String,
    ca_pem: String,
    ca_fingerprint: String,
}

fn encode_varint(mut value: usize, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(u8::try_from(value & 0x7f).unwrap() | 0x80);
        value >>= 7;
    }
    out.push(u8::try_from(value).unwrap());
}

fn decode_varint(bytes: &[u8], pos: &mut usize) -> usize {
    let mut result = 0_usize;
    let mut shift = 0;
    loop {
        let byte = bytes[*pos];
        *pos += 1;
        result |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return result;
        }
        shift += 7;
    }
}

fn decode_inject_request(payload: &[u8]) -> RecordedInjectCall {
    let mut pos = 0;
    let mut container_id = String::new();
    let mut ca_pem = String::new();
    let mut ca_fingerprint = String::new();
    while pos < payload.len() {
        let tag = decode_varint(payload, &mut pos);
        assert_eq!(tag & 0x7, 2, "unexpected protobuf wire type");
        let len = decode_varint(payload, &mut pos);
        let text = std::str::from_utf8(&payload[pos..pos + len])
            .unwrap()
            .to_owned();
        pos += len;
        match tag >> 3 {
            1 => container_id = text,
            2 => ca_pem = text,
            3 => ca_fingerprint = text,
            other => panic!("unexpected InjectContainerCaRequest field {other}"),
        }
    }
    RecordedInjectCall {
        container_id,
        ca_pem,
        ca_fingerprint,
    }
}

fn encode_inject_response(injected: bool, warnings: &[&str], applied_fingerprint: &str) -> Vec<u8> {
    let mut out = Vec::new();
    if injected {
        out.extend_from_slice(&[0x08, 0x01]);
    }
    for warning in warnings {
        out.push(0x12);
        encode_varint(warning.len(), &mut out);
        out.extend_from_slice(warning.as_bytes());
    }
    if !applied_fingerprint.is_empty() {
        out.push(0x1a);
        encode_varint(applied_fingerprint.len(), &mut out);
        out.extend_from_slice(applied_fingerprint.as_bytes());
    }
    out
}

fn build_v2_frame(msg_type: u32, payload: &[u8]) -> Vec<u8> {
    let frame_len = u32::try_from(4 + 2 + payload.len()).unwrap();
    let mut out = Vec::with_capacity(4 + 4 + 2 + payload.len());
    out.extend_from_slice(&frame_len.to_be_bytes());
    out.extend_from_slice(&msg_type.to_be_bytes());
    out.extend_from_slice(&0_u16.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn read_v2_frame(stream: &mut UnixStream) -> (u32, Vec<u8>) {
    let mut len_bytes = [0_u8; 4];
    stream.read_exact(&mut len_bytes).unwrap();
    let mut frame = vec![0_u8; u32::from_be_bytes(len_bytes) as usize];
    stream.read_exact(&mut frame).unwrap();
    let msg_type = u32::from_be_bytes(frame[..4].try_into().unwrap());
    let trace_len = u16::from_be_bytes(frame[4..6].try_into().unwrap()) as usize;
    (msg_type, frame[6 + trace_len..].to_vec())
}

fn spawn_mock_agent_connection(
    blocking: bool,
    recorded: Arc<Mutex<Vec<RecordedInjectCall>>>,
    injected: bool,
    warnings: Vec<&'static str>,
) -> AgentClient {
    let (host, mut guest_peer) = UnixStream::pair().unwrap();
    guest_peer
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let client = if blocking {
        AgentClient::from_fd_blocking(3, host.into_raw_fd()).unwrap()
    } else {
        AgentClient::from_fd_async(3, host.into_raw_fd()).unwrap()
    };
    std::thread::spawn(move || {
        let (ping_type, _) = read_v2_frame(&mut guest_peer);
        assert_eq!(ping_type, MSG_PING_REQUEST);
        // `AgentPingResponse { protocol_version: 7 }`
        guest_peer
            .write_all(&build_v2_frame(MSG_PING_RESPONSE, &[0x18, 0x07]))
            .unwrap();

        let (req_type, req_payload) = read_v2_frame(&mut guest_peer);
        assert_eq!(req_type, MSG_INJECT_CA_REQUEST);
        let call = decode_inject_request(&req_payload);
        let applied = if injected {
            call.ca_fingerprint.as_str()
        } else {
            ""
        };
        let resp_payload = encode_inject_response(injected, &warnings, applied);
        recorded.lock().unwrap().push(call);
        guest_peer
            .write_all(&build_v2_frame(MSG_INJECT_CA_RESPONSE, &resp_payload))
            .unwrap();
    });
    client
}

#[tokio::test]
async fn guest_agent_inject_container_ca_runs_end_to_end_without_archive_roundtrips() {
    const MOUNT_WARN: &str = "ArcBox CA injection skipped caller-mounted bundle /etc/ssl/cert.pem.";

    for blocking in [false, true] {
        let guest = guest::Guest::new(metadata()).await;
        let ca_v1 = root();
        let ca_v2 = root();
        guest
            .state
            .ca_test_hooks
            .set_active_root(Some(ca_v1.clone()));

        let recorded = Arc::new(Mutex::new(Vec::<RecordedInjectCall>::new()));
        let recorded_hook = Arc::clone(&recorded);
        guest.state.ca_test_hooks.set_agent_connector(move || {
            Ok(Some(spawn_mock_agent_connection(
                blocking,
                Arc::clone(&recorded_hook),
                true,
                vec![MOUNT_WARN],
            )))
        });

        // `create` delegates to `AgentClient::inject_container_ca` with zero `/archive` calls.
        let created = create(guest.state.clone()).await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let created_json: serde_json::Value =
            serde_json::from_slice(&to_bytes(created.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(created_json["Warnings"], json!([MOUNT_WARN]));
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].container_id, "canonical-test");
            assert_eq!(calls[0].ca_pem.as_bytes(), ca_v1.as_slice());
            assert_eq!(calls[0].ca_fingerprint.len(), 64);
        }
        assert_eq!(guest.data.lock().unwrap().archive_requests, 0);

        // `start` hits the fingerprint cache: zero additional agent RPCs and zero `/archive` calls.
        let started = operation(guest.state.clone(), "test", "start")
            .await
            .unwrap();
        assert_eq!(started.status(), StatusCode::NO_CONTENT);
        assert!(
            started.headers()[header::WARNING]
                .to_str()
                .unwrap()
                .contains(MOUNT_WARN)
        );
        assert_eq!(recorded.lock().unwrap().len(), 1);
        assert_eq!(guest.data.lock().unwrap().archive_requests, 0);

        // Stop + rotate CA -> `start` invokes `inject_container_ca` once for the new CA.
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
        assert_eq!(
            operation(guest.state.clone(), "test", "start")
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
        {
            let calls = recorded.lock().unwrap();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].ca_pem.as_bytes(), ca_v2.as_slice());
            assert_ne!(calls[1].ca_fingerprint, calls[0].ca_fingerprint);
        }

        // A later stop + start with an unchanged CA reconciles again (one-shot dedup).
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
        assert_eq!(recorded.lock().unwrap().len(), 3);
        assert_eq!(guest.state.ca_cache.len(), 0);
        let data = guest.data.lock().unwrap();
        assert_eq!(data.archive_requests, 0);
        assert_eq!(data.writes, 0);
    }
}

#[tokio::test]
async fn guest_agent_uninjected_container_is_not_cached_and_skips_archive_fallback() {
    const NO_BUNDLE_WARN: &str =
        "ArcBox CA injection skipped: no supported regular PEM system bundle was found.";

    let guest = guest::Guest::new(metadata()).await;
    guest.state.ca_test_hooks.set_active_root(Some(root()));
    let recorded = Arc::new(Mutex::new(Vec::<RecordedInjectCall>::new()));
    let recorded_hook = Arc::clone(&recorded);
    guest.state.ca_test_hooks.set_agent_connector(move || {
        Ok(Some(spawn_mock_agent_connection(
            false,
            Arc::clone(&recorded_hook),
            false,
            vec![NO_BUNDLE_WARN],
        )))
    });

    let created = create(guest.state.clone()).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_json: serde_json::Value =
        serde_json::from_slice(&to_bytes(created.into_body(), 4096).await.unwrap()).unwrap();
    assert_eq!(created_json["Warnings"], json!([NO_BUNDLE_WARN]));
    assert_eq!(guest.state.ca_cache.len(), 0);
    assert_eq!(recorded.lock().unwrap().len(), 1);
    assert_eq!(guest.data.lock().unwrap().archive_requests, 0);
}
