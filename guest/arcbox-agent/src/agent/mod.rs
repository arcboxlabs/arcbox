//! Agent main loop and request handling.
//!
//! The Agent listens on vsock port 1024 and handles RPC requests from the host.
//! It manages container lifecycle and executes commands in the guest VM.
//!
//! The actual implementation lives in [`linux`] (compiled on Linux guests) or
//! [`stub`] (a no-op kept buildable on non-Linux hosts for development).

use anyhow::{Context as _, Result};
use arcbox_constants::cmdline::MACHINE_ROOTFS_KEY;

pub mod ensure_runtime;
#[cfg(any(target_os = "linux", test))]
mod exec_error;
#[cfg(target_os = "linux")]
mod guest_trust;
mod instance_authority;
mod machine_web;
#[cfg(all(test, target_os = "linux"))]
pub use linux::rpc::instance_authority_tests::AuthorityPeer;
#[cfg(any(target_os = "linux", test))]
mod login_session;
#[cfg(any(target_os = "linux", test))]
mod readiness;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(not(target_os = "linux"))]
mod stub;

#[cfg(target_os = "linux")]
pub use linux::Agent;
#[cfg(target_os = "linux")]
pub use linux::accept_host_only;
#[cfg(target_os = "linux")]
pub use linux::container_network;

#[cfg(not(target_os = "linux"))]
pub use stub::Agent;

/// The guest the agent serves, which decides what runs beside the vsock RPC
/// listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Guest {
    /// The System VM: dockerd and every service around it.
    SystemVm,
    /// A distro machine. Its own init owns its services, so the agent serves
    /// RPC and nothing else: the System VM's DNS server on `0.0.0.0:53`
    /// shadowed systemd-resolved's `127.0.0.53` stub (resolved turns the stub
    /// off, and every glibc lookup then reached a server that does not answer
    /// the internet), and its reconcilers would rewrite the machine's own
    /// NAT table the moment the user installed dockerd there.
    DistroMachine,
    /// Isolated offline storage diagnostics; no runtime services may start.
    StorageRecovery,
}

impl Guest {
    /// Reads the guest off the kernel command line, where the machine boot
    /// shim's contract key (`arcbox.machine_rootfs=`) marks a distro machine.
    pub fn detect() -> Result<Self> {
        let cmdline = std::fs::read_to_string("/proc/cmdline")
            .context("read guest mode from kernel command line")?;
        Ok(Self::from_cmdline(&cmdline))
    }

    fn from_cmdline(cmdline: &str) -> Self {
        if cmdline
            .split_whitespace()
            .any(|token| token == "arcbox.storage_recovery=1")
        {
            return Self::StorageRecovery;
        }
        if cmdline
            .split_whitespace()
            .any(|token| token.starts_with(MACHINE_ROOTFS_KEY))
        {
            Self::DistroMachine
        } else {
            Self::SystemVm
        }
    }
}

/// Runtime services shared across agent connections; only the System VM owns DNS authority.
#[derive(Clone, Default)]
pub struct Services {
    web: crate::domains::WebServices,
    authority: Option<instance_authority::Receiver>,
    machine_web: Option<machine_web::Receiver>,
    #[cfg(target_os = "linux")]
    trust: Option<guest_trust::Store>,
    dns: Option<std::sync::Arc<crate::dns_server::GuestDnsServer>>,
}

impl Services {
    /// Creates machine RPC services without System VM DNS or Docker watchers.
    pub fn machine() -> Self {
        let registry = crate::dns_server::DnsRegistry::default();
        let web = crate::domains::WebServices::new(registry.clone());
        Self {
            machine_web: Some(machine_web::Receiver::new(registry, web.clone())),
            web,
            #[cfg(target_os = "linux")]
            trust: Some(guest_trust::Store::machine("/".into())),
            ..Self::default()
        }
    }

    /// Connects System VM services to the DNS registry used by container routing.
    pub fn system(
        web: crate::domains::WebServices,
        dns: std::sync::Arc<crate::dns_server::GuestDnsServer>,
    ) -> Self {
        Self {
            web,
            authority: Some(instance_authority::Receiver::new(dns.registry())),
            dns: Some(dns),
            machine_web: None,
            #[cfg(target_os = "linux")]
            trust: Some(guest_trust::Store::new(
                "/etc/ssl/certs/ca-certificates.crt".into(),
            )),
        }
    }
}

/// Returns `true` when the guest wall-clock second `current_secs` is already
/// within the 1-second resolution of `host_secs` and `clock_settime` should be
/// skipped.
#[cfg(any(target_os = "linux", test))]
pub const fn clock_within_host_tolerance(current_secs: i64, host_secs: i64) -> bool {
    current_secs.abs_diff(host_secs) <= 1
}

/// Runs the agent for `guest`.
pub async fn run(guest: Guest, services: Services) -> Result<()> {
    let agent = Agent::new();
    agent.run(guest, services).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_requires_the_exact_explicit_cmdline_token() {
        assert_eq!(
            Guest::from_cmdline("arcbox.storage_recovery=1"),
            Guest::StorageRecovery
        );
        assert_eq!(
            Guest::from_cmdline("arcbox.storage_recovery=0"),
            Guest::SystemVm
        );
        assert_eq!(
            Guest::from_cmdline("arcbox.storage_recovery=10"),
            Guest::SystemVm
        );
        assert_eq!(
            Guest::from_cmdline("arcbox.storage_recovery=1 arcbox.machine_rootfs=/dev/vdb"),
            Guest::StorageRecovery
        );
    }

    /// Helper to parse Docker JSON log line for testing.
    fn parse_docker_log_line(line: &str, stdout: bool, stderr: bool) -> Option<String> {
        let parsed: serde_json::Value = serde_json::from_str(line).ok()?;
        let stream = parsed.get("stream")?.as_str()?;
        let log = parsed.get("log")?.as_str()?;

        match stream {
            "stdout" if stdout => Some(log.to_string()),
            "stderr" if stderr => Some(log.to_string()),
            _ => None,
        }
    }

    #[test]
    fn test_parse_docker_log_stdout() {
        let line = r#"{"log":"hello world","stream":"stdout","time":"2024-01-08T12:00:00Z"}"#;

        let result = parse_docker_log_line(line, true, false);
        assert_eq!(result, Some("hello world".to_string()));

        // Should filter out when stdout=false
        let result = parse_docker_log_line(line, false, true);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_docker_log_stderr() {
        let line = r#"{"log":"error message","stream":"stderr","time":"2024-01-08T12:00:00Z"}"#;

        let result = parse_docker_log_line(line, false, true);
        assert_eq!(result, Some("error message".to_string()));

        // Should filter out when stderr=false
        let result = parse_docker_log_line(line, true, false);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_docker_log_both_streams() {
        let stdout_line = r#"{"log":"stdout msg","stream":"stdout","time":"2024-01-08T12:00:00Z"}"#;
        let stderr_line = r#"{"log":"stderr msg","stream":"stderr","time":"2024-01-08T12:00:00Z"}"#;

        // Both enabled
        assert_eq!(
            parse_docker_log_line(stdout_line, true, true),
            Some("stdout msg".to_string())
        );
        assert_eq!(
            parse_docker_log_line(stderr_line, true, true),
            Some("stderr msg".to_string())
        );
    }

    #[test]
    fn test_parse_docker_log_invalid_json() {
        let invalid = "not json";
        assert_eq!(parse_docker_log_line(invalid, true, true), None);

        let incomplete = r#"{"log":"test"}"#; // Missing stream field
        assert_eq!(parse_docker_log_line(incomplete, true, true), None);
    }

    #[test]
    fn test_parse_docker_log_special_characters() {
        // Test with escaped characters
        let line = r#"{"log":"line with \"quotes\" and \\backslash","stream":"stdout","time":"2024-01-08T12:00:00Z"}"#;

        let result = parse_docker_log_line(line, true, false);
        assert_eq!(
            result,
            Some(r#"line with "quotes" and \backslash"#.to_string())
        );
    }

    #[test]
    fn test_parse_docker_log_empty_content() {
        let line = r#"{"log":"","stream":"stdout","time":"2024-01-08T12:00:00Z"}"#;

        let result = parse_docker_log_line(line, true, false);
        assert_eq!(result, Some(String::new()));
    }

    #[test]
    fn test_parse_docker_log_multiline_content() {
        // Docker typically escapes newlines in log content
        let line = r#"{"log":"line1\\nline2","stream":"stdout","time":"2024-01-08T12:00:00Z"}"#;

        let result = parse_docker_log_line(line, true, false);
        assert!(result.is_some());
        // The escaped newline should be preserved
        assert!(result.unwrap().contains("\\n"));
    }

    #[test]
    fn test_agent_creation() {
        let _agent = Agent::new();
    }

    /// The host marks a distro machine only through the shim's cmdline
    /// contract; the System VM's cmdline carries `arcbox.*` keys too.
    #[test]
    fn the_machine_shim_key_selects_a_distro_machine() {
        let machine = "console=hvc0 root=/dev/vda ro rootfstype=erofs net.ifnames=0 \
                       init=/sbin/arcbox-machine-init arcbox.machine_rootfs=/dev/vdb \
                       arcbox.machine_data=/dev/vdc";
        assert_eq!(Guest::from_cmdline(machine), Guest::DistroMachine);
        let system_vm = "console=hvc0 root=/dev/vda ro arcbox.guest_docker_vsock_port=2375 \
                         arcbox.container_network=172.16.0.0/12";
        assert_eq!(Guest::from_cmdline(system_vm), Guest::SystemVm);
    }

    #[test]
    fn clock_tolerance_skips_one_second_truncation_band_without_overflow() {
        assert!(clock_within_host_tolerance(1_700_000_100, 1_700_000_100));
        assert!(clock_within_host_tolerance(1_700_000_101, 1_700_000_100));
        assert!(clock_within_host_tolerance(1_700_000_099, 1_700_000_100));
        assert!(!clock_within_host_tolerance(1_700_000_102, 1_700_000_100));
        assert!(!clock_within_host_tolerance(1_700_000_098, 1_700_000_100));
        assert!(!clock_within_host_tolerance(0, 1_700_000_100));
        assert!(!clock_within_host_tolerance(i64::MIN, i64::MAX));
    }
}
