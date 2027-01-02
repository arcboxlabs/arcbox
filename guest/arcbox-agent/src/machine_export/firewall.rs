//! Host-only `iptables INPUT` guard for a distro machine's bridge NFSv3 export.
//!
//! Binding directly to `<bridge_ip>:0` eliminates the `127.0.0.1` local-user
//! privilege-escalation surface, and these `INPUT` rules admit only the host's
//! bridge IPv4 address(es) on `<bridge_if>` while dropping every other packet
//! (including guest-local `-i lo` and sibling VMs) targeting the bound port.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Boot-owned `iptables` binary inside distro machines (`guest/AGENTS.md`).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub const MACHINE_IPTABLES: &str = "/usr/lib/arcbox/iptables";

/// Extract deduplicated non-loopback IPv4 host peer addresses.
pub fn host_ipv4_peers(addresses: &[IpAddr]) -> io::Result<Vec<Ipv4Addr>> {
    let peers: Vec<Ipv4Addr> = addresses
        .iter()
        .filter_map(|ip| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_unspecified() => Some(*v4),
            _ => None,
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if peers.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "machine export requires at least one non-loopback IPv4 host bridge address",
        ));
    }
    Ok(peers)
}

/// Build `INPUT` rule specifications in evaluation order: per-host-IP TCP/UDP
/// `ACCEPT` on `bridge_if`, followed by TCP/UDP `DROP` for `bridge_ip:port`.
pub fn input_rule_specs(
    bridge_if: &str,
    bridge_ip: Ipv4Addr,
    port: u16,
    host_peers: &[Ipv4Addr],
) -> io::Result<Vec<Vec<String>>> {
    if bridge_if.is_empty()
        || bridge_if.chars().any(char::is_whitespace)
        || port == 0
        || host_peers.is_empty()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "valid bridge interface, non-zero port, and host IPv4 peers are required",
        ));
    }

    let mut rules = Vec::with_capacity(host_peers.len() * 2 + 2);
    for peer in host_peers {
        for proto in ["tcp", "udp"] {
            let line = format!(
                "-i {bridge_if} -s {peer}/32 -d {bridge_ip}/32 -p {proto} --dport {port} -m comment --comment arcbox-export:{port} -j ACCEPT"
            );
            rules.push(line.split_whitespace().map(String::from).collect());
        }
    }
    for proto in ["tcp", "udp"] {
        let line = format!(
            "-d {bridge_ip}/32 -p {proto} --dport {port} -m comment --comment arcbox-export:{port} -j DROP"
        );
        rules.push(line.split_whitespace().map(String::from).collect());
    }
    Ok(rules)
}

/// RAII guard that removes the machine export's `INPUT` rules on drop or shutdown.
pub struct ExportFirewallGuard {
    executable: PathBuf,
    rules: Vec<Vec<String>>,
    cleaned: AtomicBool,
}

impl ExportFirewallGuard {
    /// Install `INPUT` rules in reverse order via `-I INPUT` so `DROP` lands
    /// before `ACCEPT` is placed above it.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn install(
        executable: impl Into<PathBuf>,
        bridge_if: &str,
        bridge_ip: Ipv4Addr,
        port: u16,
        host_peers: &[Ipv4Addr],
    ) -> io::Result<Self> {
        let executable = executable.into();
        Self::install_with(
            executable.clone(),
            bridge_if,
            bridge_ip,
            port,
            host_peers,
            |verb, spec| run_iptables(&executable, verb, spec),
        )
    }

    fn install_with<F>(
        executable: PathBuf,
        bridge_if: &str,
        bridge_ip: Ipv4Addr,
        port: u16,
        host_peers: &[Ipv4Addr],
        mut runner: F,
    ) -> io::Result<Self>
    where
        F: FnMut(&str, &[String]) -> io::Result<bool>,
    {
        let rules = input_rule_specs(bridge_if, bridge_ip, port, host_peers)?;
        let mut installed: Vec<Vec<String>> = Vec::with_capacity(rules.len());
        for spec in rules.iter().rev() {
            let res = match runner("-C", spec) {
                Ok(true) => Ok(true),
                Ok(false) => runner("-I", spec),
                Err(err) => Err(err),
            };
            if let Err(err) = res {
                for prev in &installed {
                    let _ = runner("-D", prev);
                }
                return Err(err);
            }
            installed.push(spec.clone());
        }
        Ok(Self {
            executable,
            rules,
            cleaned: AtomicBool::new(false),
        })
    }

    /// Remove the `INPUT` rules once; subsequent calls (including `Drop`) are no-ops.
    pub fn remove_now(&self) {
        self.remove_with(|verb, spec| run_iptables(&self.executable, verb, spec));
    }

    fn remove_with<F>(&self, mut runner: F)
    where
        F: FnMut(&str, &[String]) -> io::Result<bool>,
    {
        if self
            .cleaned
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        for spec in &self.rules {
            if let Err(err) = runner("-D", spec) {
                tracing::warn!(error = %err, ?spec, "failed to remove machine export INPUT rule");
            }
        }
    }
}

impl Drop for ExportFirewallGuard {
    fn drop(&mut self) {
        self.remove_now();
    }
}

fn run_iptables(executable: &Path, verb: &str, spec: &[String]) -> io::Result<bool> {
    let output = std::process::Command::new(executable)
        .args(["-w", "2", verb, "INPUT"])
        .args(spec)
        .output()
        .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", executable.display())))?;
    if output.status.success() {
        return Ok(true);
    }
    if matches!(verb, "-C" | "-D") && output.status.code() == Some(1) {
        return Ok(false);
    }
    Err(io::Error::other(format!(
        "{} {verb} INPUT {}: {}",
        executable.display(),
        spec.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_rules_admit_only_host_bridge_ip_and_drop_all_else() {
        let peers = host_ipv4_peers(&[
            "127.0.0.1".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "192.168.64.1".parse().unwrap(),
        ])
        .unwrap();
        assert_eq!(peers, vec![Ipv4Addr::new(192, 168, 64, 1)]);
        let specs =
            input_rule_specs("eth1", Ipv4Addr::new(192, 168, 64, 5), 40123, &peers).unwrap();
        let rendered: Vec<String> = specs.iter().map(|s| s.join(" ")).collect();
        assert_eq!(
            rendered,
            vec![
                "-i eth1 -s 192.168.64.1/32 -d 192.168.64.5/32 -p tcp --dport 40123 -m comment --comment arcbox-export:40123 -j ACCEPT",
                "-i eth1 -s 192.168.64.1/32 -d 192.168.64.5/32 -p udp --dport 40123 -m comment --comment arcbox-export:40123 -j ACCEPT",
                "-d 192.168.64.5/32 -p tcp --dport 40123 -m comment --comment arcbox-export:40123 -j DROP",
                "-d 192.168.64.5/32 -p udp --dport 40123 -m comment --comment arcbox-export:40123 -j DROP",
            ]
        );
        assert!(host_ipv4_peers(&["127.0.0.1".parse().unwrap()]).is_err());
    }

    #[test]
    fn install_inserts_drop_before_accept_and_cleans_up_once() {
        let mut log: Vec<String> = Vec::new();
        let guard = ExportFirewallGuard::install_with(
            PathBuf::from(MACHINE_IPTABLES),
            "eth1",
            Ipv4Addr::new(192, 168, 64, 5),
            40123,
            &[Ipv4Addr::new(192, 168, 64, 1)],
            |verb, spec| {
                if verb != "-C" {
                    log.push(format!("{verb} {}", spec.last().unwrap()));
                }
                Ok(false)
            },
        )
        .unwrap();
        assert_eq!(log, vec!["-I DROP", "-I DROP", "-I ACCEPT", "-I ACCEPT"]);

        let mut removals = 0usize;
        guard.remove_with(|verb, _| {
            assert_eq!(verb, "-D");
            removals += 1;
            Ok(true)
        });
        assert_eq!(removals, 4);
        guard.remove_with(|_, _| panic!("must not remove twice"));
        guard.cleaned.store(true, Ordering::Release);
    }

    #[test]
    fn missing_executable_error_names_the_tool_path() {
        let missing = Path::new("/nonexistent/arcbox-test/iptables");
        let err = run_iptables(missing, "-C", &["-j".into(), "ACCEPT".into()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(
            err.to_string()
                .contains("/nonexistent/arcbox-test/iptables"),
            "error must name missing executable path: {err}"
        );
    }
}
