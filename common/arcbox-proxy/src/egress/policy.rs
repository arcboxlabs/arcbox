//! Outbound egress policy enforcement for VM and AI Sandbox datapaths.

use std::collections::BTreeSet;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Decision returned by [`EgressPolicy::evaluate_ip`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgressAction {
    /// Permitted; dial `target_ip` (`127.0.0.1` for an allowed `gateway_ip`, else `dst_ip`).
    Allow { target_ip: IpAddr },
    /// Denied (TCP responds with `RST`, UDP and ICMP drop).
    Deny,
}

/// Host datapath outbound isolation policy.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum EgressPolicy {
    /// System VM & Distro Machine default: rewrites `gateway_ip` -> `127.0.0.1`
    /// and allows LAN access, while blocking direct `127/8`, `0/8`, `::1`, `::`.
    #[default]
    Permissive,
    /// AI Sandbox default: allows global unicast Internet + virtual gateway
    /// DHCP/DNS, blocks `gateway_ip` unless `allow_host`/`allow_host_ports`,
    /// blocks non-global-unicast ranges unless `allow_local_network`, and
    /// blocks proxy/DNS SSRF to private suffixes or blocked resolved IPs.
    SandboxRestricted {
        allow_host: bool,
        allow_host_ports: BTreeSet<u16>,
        allow_local_network: bool,
    },
    /// Complete outbound egress disable (`--network none`).
    Disabled,
}

impl EgressPolicy {
    /// Default locked-down [`Self::SandboxRestricted`] policy.
    #[must_use]
    pub fn sandbox_restricted() -> Self {
        Self::SandboxRestricted {
            allow_host: false,
            allow_host_ports: BTreeSet::new(),
            allow_local_network: false,
        }
    }

    /// Sets `allow_host` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_host(mut self, allow: bool) -> Self {
        if let Self::SandboxRestricted { allow_host, .. } = &mut self {
            *allow_host = allow;
        }
        self
    }

    /// Sets `allow_host_ports` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_host_ports(mut self, ports: impl IntoIterator<Item = u16>) -> Self {
        if let Self::SandboxRestricted {
            allow_host_ports: dst,
            ..
        } = &mut self
        {
            *dst = ports.into_iter().collect();
        }
        self
    }

    /// Sets `allow_local_network` when `self` is [`Self::SandboxRestricted`].
    #[must_use]
    pub fn with_allow_local_network(mut self, allow: bool) -> Self {
        if let Self::SandboxRestricted {
            allow_local_network: dst,
            ..
        } = &mut self
        {
            *dst = allow;
        }
        self
    }

    /// Whether outbound network access is completely disabled.
    #[inline]
    #[must_use]
    pub const fn is_disabled(&self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Whether virtual gateway DHCP (`UDP *:67`) and DNS (`UDP <gateway>:53`) are allowed.
    #[must_use]
    pub fn allows_gateway_udp_service(
        &self,
        dst_ip: IpAddr,
        dst_port: u16,
        gateway_ip: Ipv4Addr,
    ) -> bool {
        match self {
            Self::Permissive | Self::SandboxRestricted { .. } => {
                (dst_port == 67 && dst_ip.is_ipv4())
                    || (dst_port == 53 && dst_ip == IpAddr::V4(gateway_ip))
            }
            Self::Disabled => dst_port == 67 && dst_ip.is_ipv4(),
        }
    }

    /// Evaluates an outbound destination IP and optional port after unwrapping
    /// IPv4-mapped (`::ffff:0:0/96`) and NAT64 (`64:ff9b::/96`) addresses.
    #[must_use]
    pub fn evaluate_ip(
        &self,
        dst_ip: IpAddr,
        dst_port: Option<u16>,
        gateway_ip: Ipv4Addr,
    ) -> EgressAction {
        let localhost = EgressAction::Allow {
            target_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        };
        match self {
            Self::Disabled => EgressAction::Deny,
            Self::Permissive => {
                if dst_ip == IpAddr::V4(gateway_ip) {
                    return localhost;
                }
                let effective = unwrap_embedded_ipv4(dst_ip);
                if effective == IpAddr::V4(gateway_ip) {
                    return EgressAction::Deny;
                }
                match effective {
                    IpAddr::V4(v4) if matches!(v4.octets()[0], 0 | 127) => EgressAction::Deny,
                    IpAddr::V6(v6) if v6.is_loopback() || v6.is_unspecified() => EgressAction::Deny,
                    _ => EgressAction::Allow { target_ip: dst_ip },
                }
            }
            Self::SandboxRestricted {
                allow_host,
                allow_host_ports,
                allow_local_network,
            } => {
                let host_ok =
                    *allow_host || dst_port.is_some_and(|p| allow_host_ports.contains(&p));
                if dst_ip == IpAddr::V4(gateway_ip) {
                    return if host_ok {
                        localhost
                    } else {
                        EgressAction::Deny
                    };
                }
                let effective = unwrap_embedded_ipv4(dst_ip);
                if effective == IpAddr::V4(gateway_ip) {
                    return EgressAction::Deny;
                }
                match effective {
                    IpAddr::V4(v4)
                        if is_always_blocked_ipv4(v4)
                            || (is_local_network_ipv4(v4) && !*allow_local_network) =>
                    {
                        EgressAction::Deny
                    }
                    IpAddr::V6(v6)
                        if is_always_blocked_ipv6(v6)
                            || (is_ula_ipv6(v6) && !*allow_local_network) =>
                    {
                        EgressAction::Deny
                    }
                    _ => EgressAction::Allow { target_ip: dst_ip },
                }
            }
        }
    }

    /// Validates a hostname or IP literal before sending to a host proxy or DNS resolver.
    pub fn check_proxy_target(
        &self,
        host: &str,
        port: u16,
        gateway_ip: Ipv4Addr,
    ) -> io::Result<()> {
        if self.is_disabled() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "egress disabled",
            ));
        }
        let clean = host.trim().trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = clean.parse::<IpAddr>() {
            if unwrap_embedded_ipv4(ip) == IpAddr::V4(gateway_ip)
                || self.evaluate_ip(ip, Some(port), gateway_ip) == EgressAction::Deny
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("egress policy blocked proxy target IP {ip}"),
                ));
            }
            return Ok(());
        }
        if matches!(self, Self::SandboxRestricted { .. }) && is_restricted_local_hostname(clean) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("egress policy blocked local/private hostname {host:?}"),
            ));
        }
        Ok(())
    }

    /// Resolves `host:port` and checks every resolved [`SocketAddr`] against [`EgressPolicy`].
    pub async fn resolve_and_check_host(
        &self,
        host: &str,
        port: u16,
        gateway_ip: Ipv4Addr,
    ) -> io::Result<Vec<SocketAddr>> {
        self.check_proxy_target(host, port, gateway_ip)?;
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
        if resolved.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "no resolved addresses",
            ));
        }
        let mut allowed = Vec::with_capacity(resolved.len());
        for addr in resolved {
            if unwrap_embedded_ipv4(addr.ip()) == IpAddr::V4(gateway_ip)
                || self.evaluate_ip(addr.ip(), Some(addr.port()), gateway_ip) == EgressAction::Deny
            {
                if matches!(self, Self::SandboxRestricted { .. }) {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("resolved address {addr} blocked by sandbox egress policy"),
                    ));
                }
                continue;
            }
            allowed.push(addr);
        }
        if allowed.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "all resolved addresses blocked by egress policy",
            ));
        }
        Ok(allowed)
    }
}

/// Unwraps IPv4-mapped (`::ffff:0:0/96`) and NAT64 (`64:ff9b::/96`) IPv6 addresses to IPv4.
#[inline]
#[must_use]
pub fn unwrap_embedded_ipv4(ip: IpAddr) -> IpAddr {
    let IpAddr::V6(v6) = ip else {
        return ip;
    };
    let (seg, oct) = (v6.segments(), v6.octets());
    if seg[0..6] == [0, 0, 0, 0, 0, 0xffff] || seg[0..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        IpAddr::V4(Ipv4Addr::new(oct[12], oct[13], oct[14], oct[15]))
    } else {
        IpAddr::V6(v6)
    }
}

#[inline]
const fn is_always_blocked_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 0
        || o[0] == 127
        || (o[0] == 169 && o[1] == 254)
        || (o[0] & 0xF0) == 224
        || (o[0] & 0xF0) == 240
}

#[inline]
const fn is_local_network_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 10
        || (o[0] == 172 && (o[1] & 0xF0) == 16)
        || (o[0] == 192 && o[1] == 168)
        || (o[0] == 100 && (o[1] & 0xC0) == 64)
}

#[inline]
const fn is_always_blocked_ipv6(ip: Ipv6Addr) -> bool {
    let (s, o) = (ip.segments(), ip.octets());
    ip.is_unspecified()
        || ip.is_loopback()
        || (s[0] == 0 && s[1] == 0 && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0)
        || (s[0] & 0xffc0) == 0xfe80
        || o[0] == 0xff
        || (s[0] == 0x2001 && s[1] == 0x0db8)
        || (s[0] == 0x0064 && s[1] == 0xff9b)
}

#[inline]
const fn is_ula_ipv6(ip: Ipv6Addr) -> bool {
    (ip.octets()[0] & 0xfe) == 0xfc
}

/// Returns true if `host` uses a local/private DNS suffix (`localhost`,
/// `*.local`, `*.internal`) or a non-canonical `inet_aton` numeric/hex IPv4
/// form (`127.1`, `0177.0.0.1`, `2130706433`, `0x7f000001`, `0x7f.0.0.1`).
#[must_use]
pub fn is_restricted_local_hostname(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    !trimmed.is_empty()
        && trimmed.rsplit('.').next().is_some_and(|tld| {
            tld.eq_ignore_ascii_case("localhost")
                || tld.eq_ignore_ascii_case("local")
                || tld.eq_ignore_ascii_case("internal")
                || (!tld.is_empty() && tld.bytes().all(|b| b.is_ascii_digit()))
                || is_hex_int_label(tld)
        })
}

#[inline]
fn is_hex_int_label(label: &str) -> bool {
    label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
        .is_some_and(|hex| !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GW: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 1);

    #[test]
    fn permissive_rewrites_gateway_allows_lan_and_blocks_forged_loopback() {
        let p = EgressPolicy::Permissive;
        let allow = |ip: IpAddr| EgressAction::Allow { target_ip: ip };
        assert_eq!(
            p.evaluate_ip(GW.into(), Some(8080), GW),
            allow(Ipv4Addr::LOCALHOST.into())
        );
        let lan: IpAddr = "192.168.1.50".parse().unwrap();
        assert_eq!(p.evaluate_ip(lan, Some(80), GW), allow(lan));
        for s in "127.0.0.1 127.255.255.254 0.0.0.0 0.1.2.3 ::1 :: ::ffff:127.0.0.1 ::ffff:0.0.0.0 64:ff9b::7f00:1".split_whitespace() {
            assert_eq!(p.evaluate_ip(s.parse().unwrap(), Some(80), GW), EgressAction::Deny, "{s}");
        }
    }

    #[test]
    fn sandbox_restricted_enforces_ranges_unwrapping_and_switches() {
        let strict = EgressPolicy::sandbox_restricted();
        let allow = |ip: IpAddr| EgressAction::Allow { target_ip: ip };
        for s in "1.1.1.1 8.8.8.8 198.18.0.10 2606:4700:4700::1111".split_whitespace() {
            let ip: IpAddr = s.parse().unwrap();
            assert_eq!(strict.evaluate_ip(ip, Some(443), GW), allow(ip));
        }
        assert!(strict.allows_gateway_udp_service(Ipv4Addr::BROADCAST.into(), 67, GW));
        assert!(strict.allows_gateway_udp_service(GW.into(), 53, GW));
        assert!(!strict.allows_gateway_udp_service(GW.into(), 80, GW));

        let blocked = "10.0.2.1 0.0.0.1 127.0.0.1 10.1.2.3 172.16.0.1 172.31.255.254 192.168.1.1 \
            100.64.0.1 100.127.255.254 169.254.169.254 224.0.0.1 240.0.0.1 255.255.255.255 :: ::1 \
            fc00::1 fd12:3456::1 fe80::1 ff02::1 2001:db8::1 ::ffff:127.0.0.1 \
            ::ffff:169.254.169.254 ::ffff:10.0.2.1 64:ff9b::0a00:0201 64:ff9b::a9fe:a9fe \
            64:ff9b::c0a8:0101";
        for s in blocked.split_whitespace() {
            assert_eq!(
                strict.evaluate_ip(s.parse().unwrap(), Some(443), GW),
                EgressAction::Deny,
                "{s}"
            );
        }

        let lo = allow(Ipv4Addr::LOCALHOST.into());
        let by_port = EgressPolicy::sandbox_restricted().with_allow_host_ports([3000, 8080]);
        assert_eq!(by_port.evaluate_ip(GW.into(), Some(8080), GW), lo);
        assert_eq!(
            by_port.evaluate_ip(GW.into(), Some(8081), GW),
            EgressAction::Deny
        );
        assert_eq!(by_port.evaluate_ip(GW.into(), None, GW), EgressAction::Deny);
        let host_ok = EgressPolicy::sandbox_restricted().with_allow_host(true);
        assert_eq!(host_ok.evaluate_ip(GW.into(), None, GW), lo);
        let all_open = EgressPolicy::sandbox_restricted()
            .with_allow_host(true)
            .with_allow_host_ports([8080])
            .with_allow_local_network(true);
        for embedded_gw in ["::ffff:10.0.2.1", "64:ff9b::0a00:0201"] {
            let ip: IpAddr = embedded_gw.parse().unwrap();
            assert_eq!(all_open.evaluate_ip(ip, Some(8080), GW), EgressAction::Deny);
            assert!(all_open.check_proxy_target(embedded_gw, 8080, GW).is_err());
            assert!(
                all_open
                    .check_proxy_target(&format!("[{embedded_gw}]"), 8080, GW)
                    .is_err()
            );
        }

        let lan = EgressPolicy::sandbox_restricted().with_allow_local_network(true);
        for s in "10.0.2.99 172.20.0.5 192.168.1.10 100.100.100.100 fd00::1234".split_whitespace() {
            let ip: IpAddr = s.parse().unwrap();
            assert_eq!(lan.evaluate_ip(ip, Some(443), GW), allow(ip), "{s}");
        }
        for s in "10.0.2.1 ::ffff:10.0.2.1 64:ff9b::0a00:0201 127.0.0.1 169.254.169.254 ::1 fe80::1 ff02::1".split_whitespace() {
            assert_eq!(lan.evaluate_ip(s.parse().unwrap(), Some(443), GW), EgressAction::Deny, "{s}");
        }
        assert_eq!(
            EgressPolicy::Disabled.evaluate_ip("1.1.1.1".parse().unwrap(), Some(80), GW),
            EgressAction::Deny
        );
    }

    #[tokio::test]
    async fn sandbox_ssrf_guard_blocks_private_suffixes_and_loopback_dns() {
        let strict = EgressPolicy::sandbox_restricted();
        let bad = "localhost api.localhost printer.local app.arcbox.local \
            metadata.google.internal host.docker.internal 127.0.0.1 169.254.169.254 \
            10.0.2.1 [::1] [::ffff:127.0.0.1] [64:ff9b::7f00:1] \
            127.1 0177.0.0.1 2130706433 0x7f000001 0X7F000001 0x7f.0.0.1 0x7f.0x1 0";
        for host in bad.split_whitespace() {
            assert!(strict.check_proxy_target(host, 443, GW).is_err(), "{host}");
        }
        assert!(
            strict
                .check_proxy_target("api.anthropic.com", 443, GW)
                .is_ok()
        );
        assert!(strict.check_proxy_target("1password.com", 443, GW).is_ok());
        for bad_dns in ["127.0.0.1", "::ffff:10.0.2.1", "64:ff9b::0a00:0201"] {
            let open = EgressPolicy::sandbox_restricted()
                .with_allow_host(true)
                .with_allow_local_network(true);
            assert!(
                open.resolve_and_check_host(bad_dns, 80, GW).await.is_err(),
                "{bad_dns}"
            );
        }
    }
}
