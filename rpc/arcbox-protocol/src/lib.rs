//! # arcbox-protocol
//!
//! Protocol definitions for `ArcBox` communication.
//!
//! This crate defines the message types and service interfaces used for
//! communication between:
//!
//! - CLI <-> Daemon (ttrpc over Unix socket)
//! - Host <-> Guest (ttrpc over vsock)
//! - Docker CLI <-> Daemon (REST API, handled by arcbox-docker)
//!
//! ## Protocol Buffers
//!
//! The protocol is defined using Protocol Buffers for efficient serialization.
//! Message types are generated at build time from `.proto` files.
//!
//! All types are defined under the `arcbox.v1` package and re-exported here.
//!
//! ## Module Structure
//!
//! Types can be accessed via:
//! - `arcbox_protocol::v1::TypeName` - canonical path
//! - `arcbox_protocol::TypeName` - convenient re-exports
//! - `arcbox_protocol::agent::TypeName` - backward compatible submodules
//!
//! ## Services
//!
//! Service definitions are available for:
//! - Container lifecycle operations
//! - Image management
//! - Virtual machine management
//! - Guest agent operations
//! - Network, volume, system, and migration operations (API layer)

mod generated;

// Re-export the generated module as v1 (canonical path)
pub use generated::arcbox_v1 as v1;

// Re-export the sandbox.v1 generated module.
pub use generated::arcbox_sandbox_v1 as sandbox_v1;

// Well-known types (google.protobuf.Timestamp / Empty) are generated against
// pbjson-types (see build.rs); re-export the crate so consumers construct
// them without a direct dependency.
pub use pbjson_types;

/// Common types (from common.proto).
///
/// Re-exports all types for backward compatibility.
pub mod common {
    pub use super::v1::{
        Empty, KeyValue, MachineWebPorts, Mount, PortBinding, ResourceLimits, StorageHealth,
        StorageVolumeHealth, Timestamp, WebPortPolicy, storage_volume_health, web_port_policy,
    };
}

/// Machine types (from machine.proto).
///
/// Re-exports all machine-related types for backward compatibility.
pub mod machine {
    pub use super::v1::{
        CloneMachineRequest, CloneMachineResponse, CreateMachineRequest, CreateMachineResponse,
        DirectoryMount, ExportMachineRequest, ExportMachineResponse, ImportMachineRequest,
        ImportMachineResponse, InspectMachineRequest, ListMachinesRequest, ListMachinesResponse,
        MachineEvent, MachineEventsRequest, MachineExecOutput, MachineExecRequest, MachineHardware,
        MachineInfo, MachineNetwork, MachineOs, MachineStorage, MachineSummary,
        RemoveMachineRequest, SetDefaultMachineRequest, SetMachineResourcesRequest,
        SetMachineResourcesResponse, SetMachineWebPortsRequest, SshInfoRequest, SshInfoResponse,
        StartMachineRequest, StopMachineRequest,
    };
}

/// Container types (from container.proto).
///
/// Re-exports all container-related types for backward compatibility.
pub mod container {
    pub use super::v1::{
        AttachInput, AttachOutput, ContainerConfig, ContainerInfo, ContainerState,
        ContainerStatsRequest, ContainerStatsResponse, ContainerSummary, ContainerTopRequest,
        ContainerTopResponse, CreateContainerRequest, CreateContainerResponse, ExecCreateRequest,
        ExecCreateResponse, ExecOutput, ExecStartRequest, InspectContainerRequest,
        KillContainerRequest, ListContainersRequest, ListContainersResponse, LogEntry, LogsRequest,
        MountPoint, NetworkSettings, PauseContainerRequest, ProcessRow, RemoveContainerRequest,
        StartContainerRequest, StopContainerRequest, UnpauseContainerRequest, WaitContainerRequest,
        WaitContainerResponse,
    };
}

/// Image types (from image.proto).
///
/// Re-exports all image-related types for backward compatibility.
pub mod image {
    pub use super::v1::{
        BuildContext, BuildProgress, ExistsImageRequest, ExistsImageResponse, ImageConfig,
        ImageInfo, ImageSummary, InspectImageRequest, ListImagesRequest, ListImagesResponse,
        PullImageRequest, PullProgress, PushImageRequest, PushProgress, RemoveImageRequest,
        RemoveImageResponse, RootFs, TagImageRequest,
    };
}

/// Agent types (from agent.proto).
///
/// Re-exports all agent-related types for backward compatibility.
pub mod agent {
    pub use super::v1::{
        AgentPingRequest, AgentPingResponse, ContainerFsPathsRequest, ContainerFsPathsResponse,
        ContainerStats, ContainerWebService, DiskTrimRequest, DiskTrimResponse,
        EnsureMachineExportRequest, EnsureMachineExportResponse, EnsureNfsExportRequest,
        EnsureNfsExportResponse, GuestWebService, ImageFsPathsRequest, ImageFsPathsResponse,
        IndexWebService, InjectContainerCaRequest, InjectContainerCaResponse,
        KubernetesDeleteRequest, KubernetesDeleteResponse, KubernetesHostPort,
        KubernetesKubeconfigRequest, KubernetesKubeconfigResponse, KubernetesLoadBalancer,
        KubernetesLoadBalancersRequest, KubernetesLoadBalancersResponse, KubernetesServicePort,
        KubernetesStartRequest, KubernetesStartResponse, KubernetesStatusRequest,
        KubernetesStatusResponse, KubernetesStopRequest, KubernetesStopResponse,
        ListGuestWebServicesRequest, ListGuestWebServicesResponse, MachineStats, MachineWebService,
        MemoryPressureEvent, MmapReadFileRequest, MmapReadFileResponse, PortBindingsChanged,
        PortBindingsRemoved, ReadinessEvent, ReclaimMemoryRequest, ReclaimMemoryResponse,
        ReconcileHttpsAccessRequest, ReconcileHttpsAccessResponse, RuntimeEnsureRequest,
        RuntimeEnsureResponse, RuntimeStatusRequest, RuntimeStatusResponse, ServiceStatus,
        ShutdownRequest, ShutdownResponse, StorageCheckRequest, StorageCheckResponse,
        StorageCheckResult, SystemInfo, WatchMemoryPressureRequest, WatchReadinessRequest,
        WatchStatsRequest, container_web_service, guest_web_service, kubernetes_host_port,
        machine_web_service, memory_pressure_event, readiness_event, reclaim_memory_request,
        reclaim_memory_response, storage_check_request,
    };
    pub use super::v1::{
        MachineWebAck, OpenMachineWebRequest, OpenMachineWebResponse, ReplaceMachineWebRequest,
    };

    // Backward compatibility type aliases (short names without Agent prefix).
    pub type PingRequest = super::v1::AgentPingRequest;
    pub type PingResponse = super::v1::AgentPingResponse;
}

/// Kubernetes types (from kubernetes.proto).
pub mod kubernetes {
    pub use super::v1::{
        KubernetesDeleteRequest, KubernetesDeleteResponse, KubernetesHostPort,
        KubernetesKubeconfigRequest, KubernetesKubeconfigResponse, KubernetesLoadBalancer,
        KubernetesLoadBalancersRequest, KubernetesLoadBalancersResponse, KubernetesServicePort,
        KubernetesStartRequest, KubernetesStartResponse, KubernetesStatusRequest,
        KubernetesStatusResponse, KubernetesStopRequest, KubernetesStopResponse,
        kubernetes_host_port,
    };
}

/// API types (from api.proto).
///
/// Re-exports network, volume, system, and migration service types.
pub mod api {
    // Network service types
    pub use super::v1::{
        CreateNetworkRequest, CreateNetworkResponse, InspectNetworkRequest, IpamConfig, IpamSubnet,
        ListNetworksRequest, ListNetworksResponse, NetworkContainer, NetworkInfo, NetworkSummary,
        RemoveNetworkRequest,
    };

    // System service types
    pub use super::v1::{
        AcknowledgeHttpsAccessRequest, CommitLocalCaRotationRequest, ComponentDownload, Event,
        EventActor, EventsRequest, GetInfoRequest, GetInfoResponse, GetVersionRequest,
        GetVersionResponse, ListWebServicesRequest, ListWebServicesResponse, LocalCaRotation,
        LocalHttpsAccess, LocalHttpsStatus, PrepareLocalCaRotationRequest, PruneRequest,
        PruneResponse, ResolveContainerFsRequest, ResolveContainerFsResponse,
        ResolveImageFsRequest, ResolveImageFsResponse, SystemPingRequest, SystemPingResponse,
        SystemRuntimeStatus, WebService, component_download, system_runtime_status,
    };

    // Volume service types
    pub use super::v1::{
        CreateVolumeRequest, CreateVolumeResponse, InspectVolumeRequest, ListVolumesRequest,
        ListVolumesResponse, RemoveVolumeRequest, VolumeInfo, VolumeUsage,
    };

    // Migration service types
    pub use super::v1::{
        MigrationContainerMount, MigrationContainerNetworkAttachment, MigrationContainerPlan,
        MigrationContainerSpec, MigrationImagePlan, MigrationMountType, MigrationNetworkIpam,
        MigrationNetworkMode, MigrationNetworkPlan, MigrationPlan, MigrationPortPublish,
        MigrationReplacementSummary, MigrationRestartPolicy, MigrationRunningVolumeBlocker,
        MigrationSourceInfo, MigrationVolumePlan, PrepareMigrationRequest,
        PrepareMigrationResponse, RunMigrationEvent, RunMigrationRequest,
    };

    // Shell/interactive session types
    pub use super::v1::{ShellInput, ShellOutput, TerminalSize};
}

// Common types
pub use v1::{
    Empty, KeyValue, Mount, PortBinding, ResourceLimits, StorageHealth, StorageVolumeHealth,
    Timestamp, WatchStorageHealthRequest, storage_volume_health,
};

// Machine types
pub use v1::{
    CreateMachineRequest, CreateMachineResponse, DirectoryMount, InspectMachineRequest,
    ListMachinesRequest, ListMachinesResponse, MachineEvent, MachineEventsRequest,
    MachineExecOutput, MachineExecRequest, MachineHardware, MachineInfo, MachineNetwork, MachineOs,
    MachineStorage, MachineSummary, MachineWebPorts, RemoveMachineRequest,
    SetMachineWebPortsRequest, SshInfoRequest, SshInfoResponse, StartMachineRequest,
    StopMachineRequest, WebPortPolicy, web_port_policy,
};

// Container types
pub use v1::{
    AttachInput, AttachOutput, ContainerConfig, ContainerInfo, ContainerState,
    ContainerStatsRequest, ContainerStatsResponse, ContainerSummary, ContainerTopRequest,
    ContainerTopResponse, CreateContainerRequest, CreateContainerResponse, ExecCreateRequest,
    ExecCreateResponse, ExecOutput, ExecStartRequest, InspectContainerRequest,
    KillContainerRequest, ListContainersRequest, ListContainersResponse, LogEntry, LogsRequest,
    MountPoint, NetworkSettings, PauseContainerRequest, ProcessRow, RemoveContainerRequest,
    StartContainerRequest, StopContainerRequest, UnpauseContainerRequest, WaitContainerRequest,
    WaitContainerResponse,
};

// Image types
pub use v1::{
    BuildContext, BuildProgress, ExistsImageRequest, ExistsImageResponse, ImageConfig, ImageInfo,
    ImageSummary, InspectImageRequest, ListImagesRequest, ListImagesResponse, PullImageRequest,
    PullProgress, PushImageRequest, PushProgress, RemoveImageRequest, RemoveImageResponse, RootFs,
    TagImageRequest,
};

// Agent types
pub use v1::{
    AgentPingRequest, AgentPingResponse, ContainerWebService, GuestWebService, IndexWebService,
    InjectContainerCaRequest, InjectContainerCaResponse, KubernetesDeleteRequest,
    KubernetesDeleteResponse, KubernetesHostPort, KubernetesKubeconfigRequest,
    KubernetesKubeconfigResponse, KubernetesLoadBalancer, KubernetesLoadBalancersRequest,
    KubernetesLoadBalancersResponse, KubernetesServicePort, KubernetesStartRequest,
    KubernetesStartResponse, KubernetesStatusRequest, KubernetesStatusResponse,
    KubernetesStopRequest, KubernetesStopResponse, ListGuestWebServicesRequest,
    ListGuestWebServicesResponse, MachineWebService, PortBindingsChanged, PortBindingsRemoved,
    ReclaimMemoryRequest, ReclaimMemoryResponse, ReconcileHttpsAccessRequest,
    ReconcileHttpsAccessResponse, RuntimeEnsureRequest, RuntimeEnsureResponse,
    RuntimeStatusRequest, RuntimeStatusResponse, ServiceStatus, ShutdownRequest, ShutdownResponse,
    StorageCheckRequest, StorageCheckResponse, StorageCheckResult, SystemInfo,
    container_web_service, guest_web_service, machine_web_service, reclaim_memory_request,
    reclaim_memory_response, storage_check_request,
};
pub use v1::{
    MachineWebAck, OpenMachineWebRequest, OpenMachineWebResponse, ReplaceMachineWebRequest,
};

// API types - Network
pub use v1::{
    CreateNetworkRequest, CreateNetworkResponse, InspectNetworkRequest, IpamConfig, IpamSubnet,
    ListNetworksRequest, ListNetworksResponse, NetworkContainer, NetworkInfo, NetworkSummary,
    RemoveNetworkRequest,
};

// API types - System
pub use v1::{
    AcknowledgeHttpsAccessRequest, CommitLocalCaRotationRequest, ComponentDownload, Event,
    EventActor, EventsRequest, GetInfoRequest, GetInfoResponse, GetVersionRequest,
    GetVersionResponse, ListWebServicesRequest, ListWebServicesResponse, LocalCaRotation,
    LocalHttpsAccess, LocalHttpsStatus, PrepareLocalCaRotationRequest, PruneRequest, PruneResponse,
    ResolveContainerFsRequest, ResolveContainerFsResponse, ResolveImageFsRequest,
    ResolveImageFsResponse, SystemPingRequest, SystemPingResponse, SystemRuntimeStatus, WebService,
    component_download, system_runtime_status,
};

// API types - Volume
pub use v1::{
    CreateVolumeRequest, CreateVolumeResponse, InspectVolumeRequest, ListVolumesRequest,
    ListVolumesResponse, RemoveVolumeRequest, VolumeInfo, VolumeUsage,
};

// API types - Migration
pub use v1::{
    MigrationContainerMount, MigrationContainerNetworkAttachment, MigrationContainerPlan,
    MigrationContainerSpec, MigrationImagePlan, MigrationMountType, MigrationNetworkIpam,
    MigrationNetworkMode, MigrationNetworkPlan, MigrationPlan, MigrationPortPublish,
    MigrationReplacementSummary, MigrationRestartPolicy, MigrationRunningVolumeBlocker,
    MigrationSourceInfo, MigrationVolumePlan, PrepareMigrationRequest, PrepareMigrationResponse,
    RunMigrationEvent, RunMigrationRequest,
};

// API types - Shell
pub use v1::{ShellInput, ShellOutput, TerminalSize};

/// Backward compatibility: Ping request (alias for `AgentPingRequest`).
pub type PingRequest = AgentPingRequest;

/// Backward compatibility: Ping response (alias for `AgentPingResponse`).
pub type PingResponse = AgentPingResponse;

#[cfg(test)]
mod tests {
    use prost::Message;

    use crate::sandbox_v1::{NetworkMode, NetworkSpec, TemplateDefaults};

    #[test]
    fn sandbox_network_spec_and_template_defaults_round_trip() {
        let net = NetworkSpec {
            mode: NetworkMode::Enabled as i32,
            allow_host_ports: vec![3000, 8080],
            allow_host: false,
            allow_local_network: true,
        };
        let defaults = TemplateDefaults {
            network: Some(net.clone()),
            ..Default::default()
        };

        let bytes = defaults.encode_to_vec();
        let decoded = TemplateDefaults::decode(bytes.as_slice()).expect("decode TemplateDefaults");
        assert_eq!(decoded.network, Some(net));
    }

    #[test]
    fn inject_container_ca_round_trip_and_reexports() {
        let req = crate::InjectContainerCaRequest {
            container_id: "ctr-123".into(),
            ca_pem: "-----BEGIN CERTIFICATE-----\n...\n-----END CERTIFICATE-----\n".into(),
            ca_fingerprint: "sha256:abcdef".into(),
        };
        let req_bytes = req.encode_to_vec();
        let decoded_req = crate::agent::InjectContainerCaRequest::decode(req_bytes.as_slice())
            .expect("decode InjectContainerCaRequest");
        assert_eq!(decoded_req, req);

        let resp = crate::v1::InjectContainerCaResponse {
            injected: true,
            warnings: vec!["skipped missing bundle".into()],
            applied_fingerprint: "sha256:abcdef".into(),
        };
        let resp_bytes = resp.encode_to_vec();
        let decoded_resp = crate::InjectContainerCaResponse::decode(resp_bytes.as_slice())
            .expect("decode InjectContainerCaResponse");
        assert_eq!(decoded_resp, resp);
    }

    #[test]
    fn reclaim_memory_round_trip_and_reexports() {
        let req = crate::ReclaimMemoryRequest {
            mode: crate::reclaim_memory_request::Mode::Idle as i32,
            max_reclaim_bytes: 2 * 1024 * 1024 * 1024,
            min_cache_reserve_bytes: 128 * 1024 * 1024,
            allow_compact: true,
        };
        let decoded_req =
            crate::agent::ReclaimMemoryRequest::decode(req.encode_to_vec().as_slice())
                .expect("decode ReclaimMemoryRequest");
        assert_eq!(decoded_req, req);

        let resp = crate::v1::ReclaimMemoryResponse {
            status: crate::reclaim_memory_response::Status::Reclaimed as i32,
            reclaimed_bytes: 512 * 1024 * 1024,
            compacted: true,
            detail: "ok".into(),
            ..Default::default()
        };
        let decoded_resp = crate::ReclaimMemoryResponse::decode(resp.encode_to_vec().as_slice())
            .expect("decode ReclaimMemoryResponse");
        assert_eq!(decoded_resp, resp);
    }
}
