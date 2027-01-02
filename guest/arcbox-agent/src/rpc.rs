//! RPC protocol implementation for Guest Agent.
//!
//! This module implements a length-prefixed RPC protocol over vsock.
//! Payloads are protobuf-encoded messages.

#![allow(dead_code)]

use anyhow::Result;
use buffa::Message;
use tokio::io::AsyncWrite;

use arcbox_connect::v1::{
    AgentPingRequest as PingRequest, AgentPingResponse as PingResponse, ContainerFsPathsRequest,
    ContainerFsPathsResponse, DiskTrimRequest, DiskTrimResponse, Empty, EnsureMachineExportRequest,
    EnsureMachineExportResponse, EnsureNfsExportRequest, EnsureNfsExportResponse,
    ImageFsPathsRequest, ImageFsPathsResponse, InjectContainerCaRequest, InjectContainerCaResponse,
    InstanceAuthorityAck, KubernetesDeleteRequest, KubernetesDeleteResponse,
    KubernetesKubeconfigRequest, KubernetesKubeconfigResponse, KubernetesLoadBalancersRequest,
    KubernetesLoadBalancersResponse, KubernetesStartRequest, KubernetesStartResponse,
    KubernetesStatusRequest, KubernetesStatusResponse, KubernetesStopRequest,
    KubernetesStopResponse, ListGuestWebServicesRequest, ListGuestWebServicesResponse,
    MemoryPressureEvent, OpenInstanceAuthorityRequest, OpenInstanceAuthorityResponse,
    PortBindingsChanged, PortBindingsRemoved, ReadinessEvent, ReclaimMemoryRequest,
    ReclaimMemoryResponse, ReconcileGuestTrustRequest, ReconcileGuestTrustResponse,
    ReconcileHttpsAccessRequest, ReconcileHttpsAccessResponse, ReplaceInstanceAuthorityRequest,
    RuntimeEnsureRequest, RuntimeEnsureResponse, RuntimeStatusRequest, RuntimeStatusResponse,
    ShutdownRequest, ShutdownResponse, StorageCheckRequest, StorageCheckResponse, SystemInfo,
    WatchMemoryPressureRequest, WatchReadinessRequest, WatchStatsRequest,
    WatchStorageHealthRequest,
};
use arcbox_connect::v1::{
    MachineWebAck, OpenMachineWebRequest, OpenMachineWebResponse, ReplaceMachineWebRequest,
};
#[cfg(test)]
use arcbox_connect::v1::{MmapReadFileRequest, MmapReadFileResponse};
pub use arcbox_constants::wire::MessageType;
#[allow(
    unused_imports,
    reason = "the lib target compiles this module without the connection loops that read frames"
)]
pub use arcbox_sandbox_service::frame::read_message;
pub use arcbox_sandbox_service::frame::{ErrorResponse, write_message};

/// Agent version string.
pub const AGENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// RPC request envelope.
#[derive(Debug)]
pub enum RpcRequest {
    Ping(PingRequest),
    GetSystemInfo,
    ListGuestWebServices(ListGuestWebServicesRequest),
    ReconcileHttpsAccess(ReconcileHttpsAccessRequest),
    ReconcileGuestTrust(ReconcileGuestTrustRequest),
    OpenInstanceAuthority(OpenInstanceAuthorityRequest),
    ReplaceInstanceAuthority(ReplaceInstanceAuthorityRequest),
    OpenMachineWeb(OpenMachineWebRequest),
    ReplaceMachineWeb(ReplaceMachineWebRequest),
    EnsureRuntime(RuntimeEnsureRequest),
    RuntimeStatus(RuntimeStatusRequest),
    StartKubernetes(KubernetesStartRequest),
    StopKubernetes(KubernetesStopRequest),
    DeleteKubernetes(KubernetesDeleteRequest),
    KubernetesStatus(KubernetesStatusRequest),
    KubernetesKubeconfig(KubernetesKubeconfigRequest),
    KubernetesLoadBalancers(KubernetesLoadBalancersRequest),
    Shutdown(ShutdownRequest),
    #[cfg(test)]
    MmapReadFile(MmapReadFileRequest),
    DiskTrim(DiskTrimRequest),
    ReclaimMemory(ReclaimMemoryRequest),
    ContainerFsPaths(ContainerFsPathsRequest),
    ImageFsPaths(ImageFsPathsRequest),
    InjectContainerCa(InjectContainerCaRequest),
    EnsureNfsExport(EnsureNfsExportRequest),
    EnsureMachineExport(EnsureMachineExportRequest),
    WatchReadiness(WatchReadinessRequest),
    WatchMemoryPressure(WatchMemoryPressureRequest),
    WatchStats(WatchStatsRequest),
    WatchStorageHealth(WatchStorageHealthRequest),
    StorageCheck(StorageCheckRequest),
    /// Test-only: exit the agent so PID 1 (busybox init) respawns it.
    #[cfg(test)]
    KillAgent,
}

/// RPC response envelope.
#[derive(Debug)]
pub enum RpcResponse {
    Ping(PingResponse),
    SystemInfo(SystemInfo),
    ListGuestWebServices(ListGuestWebServicesResponse),
    ReconcileHttpsAccess(ReconcileHttpsAccessResponse),
    ReconcileGuestTrust(ReconcileGuestTrustResponse),
    OpenInstanceAuthority(OpenInstanceAuthorityResponse),
    InstanceAuthorityAck(InstanceAuthorityAck),
    OpenMachineWeb(OpenMachineWebResponse),
    MachineWebAck(MachineWebAck),
    RuntimeEnsure(RuntimeEnsureResponse),
    RuntimeStatus(RuntimeStatusResponse),
    KubernetesStart(KubernetesStartResponse),
    KubernetesStop(KubernetesStopResponse),
    KubernetesDelete(KubernetesDeleteResponse),
    KubernetesStatus(KubernetesStatusResponse),
    KubernetesKubeconfig(KubernetesKubeconfigResponse),
    KubernetesLoadBalancers(KubernetesLoadBalancersResponse),
    Shutdown(ShutdownResponse),
    DiskTrim(DiskTrimResponse),
    ReclaimMemory(ReclaimMemoryResponse),
    StorageCheck(StorageCheckResponse),
    Empty,
    PortBindingsChanged(PortBindingsChanged),
    PortBindingsRemoved(PortBindingsRemoved),
    ReadinessEvent(ReadinessEvent),
    MemoryPressureEvent(MemoryPressureEvent),
    Error(ErrorResponse),
    #[cfg(test)]
    MmapReadFile(MmapReadFileResponse),
    ContainerFsPaths(ContainerFsPathsResponse),
    ImageFsPaths(ImageFsPathsResponse),
    InjectContainerCa(InjectContainerCaResponse),
    EnsureNfsExport(EnsureNfsExportResponse),
    EnsureMachineExport(EnsureMachineExportResponse),
    /// Test-only: acknowledgement for [`RpcRequest::KillAgent`].
    #[cfg(test)]
    KillAgent,
}

impl RpcResponse {
    /// Returns the message type for this response.
    pub fn message_type(&self) -> MessageType {
        match self {
            Self::Ping(_) => MessageType::PingResponse,
            Self::SystemInfo(_) => MessageType::GetSystemInfoResponse,
            Self::ListGuestWebServices(_) => MessageType::ListGuestWebServicesResponse,
            Self::ReconcileHttpsAccess(_) => MessageType::ReconcileHttpsAccessResponse,
            Self::ReconcileGuestTrust(_) => MessageType::ReconcileGuestTrustResponse,
            Self::OpenInstanceAuthority(_) => MessageType::OpenInstanceAuthorityResponse,
            Self::InstanceAuthorityAck(_) => MessageType::InstanceAuthorityAck,
            Self::OpenMachineWeb(_) => MessageType::OpenMachineWebResponse,
            Self::MachineWebAck(_) => MessageType::MachineWebAck,
            Self::RuntimeEnsure(_) => MessageType::EnsureRuntimeResponse,
            Self::RuntimeStatus(_) => MessageType::RuntimeStatusResponse,
            Self::KubernetesStart(_) => MessageType::KubernetesStartResponse,
            Self::KubernetesStop(_) => MessageType::KubernetesStopResponse,
            Self::KubernetesDelete(_) => MessageType::KubernetesDeleteResponse,
            Self::KubernetesStatus(_) => MessageType::KubernetesStatusResponse,
            Self::KubernetesKubeconfig(_) => MessageType::KubernetesKubeconfigResponse,
            Self::KubernetesLoadBalancers(_) => MessageType::KubernetesLoadBalancersResponse,
            Self::Shutdown(_) => MessageType::ShutdownResponse,
            Self::DiskTrim(_) => MessageType::DiskTrimResponse,
            Self::ReclaimMemory(_) => MessageType::ReclaimMemoryResponse,
            Self::StorageCheck(_) => MessageType::StorageCheckResponse,
            Self::Empty => MessageType::Empty,
            Self::PortBindingsChanged(_) => MessageType::PortBindingsChanged,
            Self::PortBindingsRemoved(_) => MessageType::PortBindingsRemoved,
            Self::ReadinessEvent(_) => MessageType::ReadinessEvent,
            Self::MemoryPressureEvent(_) => MessageType::MemoryPressureEvent,
            Self::Error(_) => MessageType::Error,
            #[cfg(test)]
            Self::MmapReadFile(_) => MessageType::MmapReadFileResponse,
            Self::ContainerFsPaths(_) => MessageType::ContainerFsPathsResponse,
            Self::ImageFsPaths(_) => MessageType::ImageFsPathsResponse,
            Self::InjectContainerCa(_) => MessageType::InjectContainerCaResponse,
            Self::EnsureNfsExport(_) => MessageType::EnsureNfsExportResponse,
            Self::EnsureMachineExport(_) => MessageType::EnsureMachineExportResponse,
            #[cfg(test)]
            Self::KillAgent => MessageType::KillAgentResponse,
        }
    }

    /// Encodes the response payload.
    pub fn encode_payload(&self) -> Vec<u8> {
        match self {
            Self::Ping(msg) => msg.encode_to_vec(),
            Self::SystemInfo(msg) => msg.encode_to_vec(),
            Self::ListGuestWebServices(msg) => msg.encode_to_vec(),
            Self::ReconcileHttpsAccess(msg) => msg.encode_to_vec(),
            Self::ReconcileGuestTrust(msg) => msg.encode_to_vec(),
            Self::OpenInstanceAuthority(msg) => msg.encode_to_vec(),
            Self::InstanceAuthorityAck(msg) => msg.encode_to_vec(),
            Self::OpenMachineWeb(msg) => msg.encode_to_vec(),
            Self::MachineWebAck(msg) => msg.encode_to_vec(),
            Self::RuntimeEnsure(msg) => msg.encode_to_vec(),
            Self::RuntimeStatus(msg) => msg.encode_to_vec(),
            Self::KubernetesStart(msg) => msg.encode_to_vec(),
            Self::KubernetesStop(msg) => msg.encode_to_vec(),
            Self::KubernetesDelete(msg) => msg.encode_to_vec(),
            Self::KubernetesStatus(msg) => msg.encode_to_vec(),
            Self::KubernetesKubeconfig(msg) => msg.encode_to_vec(),
            Self::KubernetesLoadBalancers(msg) => msg.encode_to_vec(),
            Self::Shutdown(msg) => msg.encode_to_vec(),
            Self::DiskTrim(msg) => msg.encode_to_vec(),
            Self::ReclaimMemory(msg) => msg.encode_to_vec(),
            Self::StorageCheck(msg) => msg.encode_to_vec(),
            Self::Empty => Empty::default().encode_to_vec(),
            Self::PortBindingsChanged(msg) => msg.encode_to_vec(),
            Self::PortBindingsRemoved(msg) => msg.encode_to_vec(),
            Self::ReadinessEvent(msg) => msg.encode_to_vec(),
            Self::MemoryPressureEvent(msg) => msg.encode_to_vec(),
            Self::Error(err) => err.encode(),
            #[cfg(test)]
            Self::MmapReadFile(msg) => msg.encode_to_vec(),
            Self::ContainerFsPaths(msg) => msg.encode_to_vec(),
            Self::ImageFsPaths(msg) => msg.encode_to_vec(),
            Self::InjectContainerCa(msg) => msg.encode_to_vec(),
            Self::EnsureNfsExport(msg) => msg.encode_to_vec(),
            Self::EnsureMachineExport(msg) => msg.encode_to_vec(),
            #[cfg(test)]
            Self::KillAgent => Empty::default().encode_to_vec(),
        }
    }
}

/// Writes an RPC response to the stream with a trace ID.
pub async fn write_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    response: &RpcResponse,
    trace_id: &str,
) -> Result<()> {
    let payload = response.encode_payload();
    write_message(writer, response.message_type(), trace_id, &payload).await
}

/// True for diagnostic/test-only RPC message types disabled in production builds.
#[must_use]
pub const fn is_test_only_rpc(msg_type: MessageType) -> bool {
    matches!(
        msg_type,
        MessageType::MmapReadFileRequest | MessageType::KillAgentRequest
    )
}

/// Parses an RPC request from message type and payload.
pub fn parse_request(msg_type: MessageType, payload: &[u8]) -> Result<RpcRequest> {
    match msg_type {
        MessageType::OpenMachineWebRequest => Ok(RpcRequest::OpenMachineWeb(
            OpenMachineWebRequest::decode_from_slice(payload)?,
        )),
        MessageType::ReplaceMachineWebRequest => Ok(RpcRequest::ReplaceMachineWeb(
            ReplaceMachineWebRequest::decode_from_slice(payload)?,
        )),
        MessageType::OpenInstanceAuthorityRequest => Ok(RpcRequest::OpenInstanceAuthority(
            OpenInstanceAuthorityRequest::decode_from_slice(payload)?,
        )),
        MessageType::ReplaceInstanceAuthorityRequest => Ok(RpcRequest::ReplaceInstanceAuthority(
            ReplaceInstanceAuthorityRequest::decode_from_slice(payload)?,
        )),
        MessageType::PingRequest => {
            let req = PingRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::Ping(req))
        }
        MessageType::GetSystemInfoRequest => Ok(RpcRequest::GetSystemInfo),
        MessageType::ListGuestWebServicesRequest => {
            let request = ListGuestWebServicesRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::ListGuestWebServices(request))
        }
        MessageType::ReconcileGuestTrustRequest => Ok(RpcRequest::ReconcileGuestTrust(
            ReconcileGuestTrustRequest::decode_from_slice(payload)?,
        )),
        MessageType::ReconcileHttpsAccessRequest => Ok(RpcRequest::ReconcileHttpsAccess(
            ReconcileHttpsAccessRequest::decode_from_slice(payload)?,
        )),
        MessageType::EnsureRuntimeRequest => {
            let req = RuntimeEnsureRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::EnsureRuntime(req))
        }
        MessageType::RuntimeStatusRequest => {
            let req = RuntimeStatusRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::RuntimeStatus(req))
        }
        MessageType::KubernetesStartRequest => {
            let req = KubernetesStartRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::StartKubernetes(req))
        }
        MessageType::KubernetesStopRequest => {
            let req = KubernetesStopRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::StopKubernetes(req))
        }
        MessageType::KubernetesDeleteRequest => {
            let req = KubernetesDeleteRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::DeleteKubernetes(req))
        }
        MessageType::KubernetesStatusRequest => {
            let req = KubernetesStatusRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::KubernetesStatus(req))
        }
        MessageType::KubernetesKubeconfigRequest => {
            let req = KubernetesKubeconfigRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::KubernetesKubeconfig(req))
        }
        MessageType::KubernetesLoadBalancersRequest => {
            let req = KubernetesLoadBalancersRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::KubernetesLoadBalancers(req))
        }
        MessageType::ShutdownRequest => {
            let req = ShutdownRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::Shutdown(req))
        }
        #[cfg(test)]
        MessageType::MmapReadFileRequest => {
            let req = MmapReadFileRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::MmapReadFile(req))
        }
        #[cfg(not(test))]
        MessageType::MmapReadFileRequest => {
            anyhow::bail!("diagnostic RPC MmapReadFileRequest is disabled in production builds")
        }
        MessageType::DiskTrimRequest => {
            let req = DiskTrimRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::DiskTrim(req))
        }
        MessageType::ReclaimMemoryRequest => {
            let req = ReclaimMemoryRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::ReclaimMemory(req))
        }
        MessageType::ContainerFsPathsRequest => {
            let req = ContainerFsPathsRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::ContainerFsPaths(req))
        }
        MessageType::ImageFsPathsRequest => {
            let req = ImageFsPathsRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::ImageFsPaths(req))
        }
        MessageType::InjectContainerCaRequest => {
            let req = InjectContainerCaRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::InjectContainerCa(req))
        }
        MessageType::EnsureNfsExportRequest => {
            let req = EnsureNfsExportRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::EnsureNfsExport(req))
        }
        MessageType::EnsureMachineExportRequest => {
            let req = EnsureMachineExportRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::EnsureMachineExport(req))
        }
        MessageType::WatchReadinessRequest => {
            let req = WatchReadinessRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::WatchReadiness(req))
        }
        MessageType::WatchMemoryPressureRequest => {
            let req = WatchMemoryPressureRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::WatchMemoryPressure(req))
        }
        MessageType::WatchStatsRequest => {
            let req = WatchStatsRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::WatchStats(req))
        }
        MessageType::WatchStorageHealthRequest => {
            let req = WatchStorageHealthRequest::decode_from_slice(payload)?;
            Ok(RpcRequest::WatchStorageHealth(req))
        }
        MessageType::StorageCheckRequest => Ok(RpcRequest::StorageCheck(
            StorageCheckRequest::decode_from_slice(payload)?,
        )),
        #[cfg(test)]
        MessageType::KillAgentRequest => Ok(RpcRequest::KillAgent),
        #[cfg(not(test))]
        MessageType::KillAgentRequest => {
            anyhow::bail!("diagnostic RPC KillAgentRequest is disabled in production builds")
        }
        _ => anyhow::bail!("unexpected message type: {:?}", msg_type),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[tokio::test]
    async fn malformed_frame_does_not_consume_next_frame() {
        for body in [&[][..], &[0, 0, 0, 1, 0], &[0, 0, 0, 1, 0, 2, b'a']] {
            let (mut reader, mut writer) = tokio::io::duplex(128);
            writer
                .write_all(&(body.len() as u32).to_be_bytes())
                .await
                .unwrap();
            writer.write_all(body).await.unwrap();
            write_message(&mut writer, MessageType::PingRequest, "next", b"payload")
                .await
                .unwrap();
            assert!(read_message(&mut reader).await.is_err());
            assert_eq!(
                read_message(&mut reader).await.unwrap(),
                (MessageType::PingRequest, "next".into(), b"payload".to_vec())
            );
        }
    }

    #[tokio::test]
    async fn invalid_trace_encoding_is_rejected() {
        let (mut reader, mut writer) = tokio::io::duplex(128);
        writer
            .write_all(&[0, 0, 0, 7, 0, 0, 0, 1, 0, 1, 0xff])
            .await
            .unwrap();
        assert!(
            read_message(&mut reader)
                .await
                .unwrap_err()
                .to_string()
                .contains("UTF-8")
        );
    }

    #[tokio::test]
    async fn oversized_frame_is_rejected_before_reading_body() {
        let (mut reader, mut writer) = tokio::io::duplex(128);
        writer.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        let error =
            tokio::time::timeout(std::time::Duration::from_secs(1), read_message(&mut reader))
                .await
                .expect("oversized frame must not wait for a body")
                .unwrap_err();
        assert!(format!("{error:#}").contains("frame too large"));
    }

    #[tokio::test]
    async fn truncated_frame_is_rejected() {
        let (mut reader, mut writer) = tokio::io::duplex(128);
        writer.write_all(&[0, 0, 0, 6, 0, 0, 0, 1]).await.unwrap();
        drop(writer);
        assert!(read_message(&mut reader).await.is_err());
    }

    #[test]
    fn test_message_type_from_u32_requests() {
        assert_eq!(
            MessageType::from_u32(0x0001),
            Some(MessageType::PingRequest)
        );
        assert_eq!(
            MessageType::from_u32(0x0002),
            Some(MessageType::GetSystemInfoRequest)
        );
        assert_eq!(
            MessageType::from_u32(0x0003),
            Some(MessageType::EnsureRuntimeRequest)
        );
        assert_eq!(
            MessageType::from_u32(0x0004),
            Some(MessageType::RuntimeStatusRequest)
        );
    }

    #[test]
    fn test_message_type_from_u32_responses() {
        assert_eq!(
            MessageType::from_u32(0x1001),
            Some(MessageType::PingResponse)
        );
        assert_eq!(
            MessageType::from_u32(0x1002),
            Some(MessageType::GetSystemInfoResponse)
        );
        assert_eq!(
            MessageType::from_u32(0x1003),
            Some(MessageType::EnsureRuntimeResponse)
        );
        assert_eq!(
            MessageType::from_u32(0x1004),
            Some(MessageType::RuntimeStatusResponse)
        );
    }

    #[test]
    fn test_message_type_from_u32_special() {
        assert_eq!(MessageType::from_u32(0x0000), Some(MessageType::Empty));
        assert_eq!(MessageType::from_u32(0xFFFF), Some(MessageType::Error));
    }

    #[test]
    fn test_message_type_from_u32_invalid() {
        assert_eq!(MessageType::from_u32(0x9999), None);
        assert_eq!(MessageType::from_u32(0x0FFF), None);
        assert_eq!(MessageType::from_u32(0x1F00), None);
    }

    #[test]
    fn test_error_response_roundtrip() {
        let err = ErrorResponse::new(500, "internal error");
        let encoded = err.encode();
        let decoded = ErrorResponse::decode(&encoded).unwrap();

        assert_eq!(decoded.code, 500);
        assert_eq!(decoded.message, "internal error");
    }

    #[test]
    fn test_parse_request_ping() {
        let req = PingRequest {
            message: "ping".to_string(),
            ..Default::default()
        };
        let payload = req.encode_to_vec();

        let parsed = parse_request(MessageType::PingRequest, &payload).unwrap();
        match parsed {
            RpcRequest::Ping(p) => assert_eq!(p.message, "ping"),
            _ => panic!("Expected Ping request"),
        }
    }

    #[test]
    fn test_parse_request_shutdown() {
        let req = ShutdownRequest {
            timeout_seconds: 10,
            ..Default::default()
        };
        let payload = req.encode_to_vec();

        let parsed = parse_request(MessageType::ShutdownRequest, &payload).unwrap();
        match parsed {
            RpcRequest::Shutdown(s) => assert_eq!(s.timeout_seconds, 10),
            _ => panic!("Expected Shutdown request"),
        }
    }

    #[test]
    fn test_only_rpcs_are_explicitly_classified() {
        assert!(is_test_only_rpc(MessageType::MmapReadFileRequest));
        assert!(is_test_only_rpc(MessageType::KillAgentRequest));
        assert!(!is_test_only_rpc(MessageType::PingRequest));
        assert!(!is_test_only_rpc(MessageType::ShutdownRequest));
    }

    #[test]
    fn parse_and_encode_inject_container_ca_roundtrip() {
        let req = InjectContainerCaRequest {
            container_id: "deadbeef".into(),
            ca_pem: "-----BEGIN CERTIFICATE-----\n...".into(),
            ca_fingerprint: "sha256:1234".into(),
            ..Default::default()
        };
        let parsed = parse_request(MessageType::InjectContainerCaRequest, &req.encode_to_vec())
            .expect("parse InjectContainerCaRequest");
        match parsed {
            RpcRequest::InjectContainerCa(r) => {
                assert_eq!(r.container_id, "deadbeef");
                assert_eq!(r.ca_fingerprint, "sha256:1234");
            }
            other => panic!("unexpected parsed variant: {other:?}"),
        }

        let resp = RpcResponse::InjectContainerCa(InjectContainerCaResponse {
            injected: true,
            warnings: vec!["w1".into()],
            applied_fingerprint: "sha256:1234".into(),
            ..Default::default()
        });
        assert_eq!(resp.message_type(), MessageType::InjectContainerCaResponse);
        let decoded = InjectContainerCaResponse::decode_from_slice(&resp.encode_payload()).unwrap();
        assert!(decoded.injected);
        assert_eq!(decoded.applied_fingerprint, "sha256:1234");
        assert_eq!(decoded.warnings, vec!["w1"]);
    }

    #[test]
    fn parse_and_encode_reclaim_memory_roundtrip() {
        let req = ReclaimMemoryRequest {
            mode: arcbox_connect::v1::reclaim_memory_request::Mode::Idle.into(),
            max_reclaim_bytes: 512 * 1024 * 1024,
            min_cache_reserve_bytes: 128 * 1024 * 1024,
            allow_compact: true,
            ..Default::default()
        };
        let parsed = parse_request(MessageType::ReclaimMemoryRequest, &req.encode_to_vec())
            .expect("parse ReclaimMemoryRequest");
        match parsed {
            RpcRequest::ReclaimMemory(r) => {
                assert_eq!(r.max_reclaim_bytes, 512 * 1024 * 1024);
                assert!(r.allow_compact);
            }
            other => panic!("unexpected parsed variant: {other:?}"),
        }

        let resp = RpcResponse::ReclaimMemory(ReclaimMemoryResponse {
            status: arcbox_connect::v1::reclaim_memory_response::Status::Reclaimed.into(),
            reclaimed_bytes: 256 * 1024 * 1024,
            compacted: true,
            ..Default::default()
        });
        assert_eq!(resp.message_type(), MessageType::ReclaimMemoryResponse);
        let decoded = ReclaimMemoryResponse::decode_from_slice(&resp.encode_payload()).unwrap();
        assert_eq!(decoded.reclaimed_bytes, 256 * 1024 * 1024);
        assert!(decoded.compacted);
    }
}
