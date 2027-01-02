//! Built-in DNS server/forwarder.
//!
//! This module provides a simple DNS forwarder that can:
//! - Forward queries to upstream DNS servers, following the host's resolver
//!   configuration as it changes (network switches, VPN up/down)
//! - Resolve local hostnames (VM names)
//! - Cache DNS responses
//! - Route instance namespaces to explicit loopback DNS endpoints without caching
//!
//! The implementation handles basic A and AAAA record queries.

mod cache;
mod upstream;

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

pub use arcbox_dns::DnsRecordType;
use arcbox_dns::LocalHostsTable;
use arcbox_dns::{
    NamePattern,
    registry::{InstanceAuthority, InstanceTarget, Lookup, Registry},
};

use crate::error::{NetError, Result};

pub use upstream::{DEFAULT_RESOLVER_RECHECK, SYSTEM_RESOLV_CONF};

/// Default DNS port.
pub const DNS_PORT: u16 = 53;

/// Default upstream DNS servers.
pub const DEFAULT_UPSTREAM: &[Ipv4Addr] = &[
    Ipv4Addr::new(8, 8, 8, 8), // Google DNS
    Ipv4Addr::new(1, 1, 1, 1), // Cloudflare DNS
];

/// Default cache TTL.
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_mins(5);

/// DNS configuration.
#[derive(Debug, Clone)]
pub struct DnsConfig {
    /// Listen address.
    pub listen_addr: SocketAddr,
    /// Upstream DNS servers.
    ///
    /// When [`Self::system_resolver`] is set this is only the fallback used
    /// while that file yields no usable server; the live list is loaded from
    /// the file and re-loaded whenever it changes.
    pub upstream: Vec<SocketAddr>,
    /// Cache TTL.
    pub cache_ttl: Duration,
    /// Domain suffix for local names.
    pub local_domain: Option<String>,
    /// Resolver file whose `nameserver` entries supply the upstream list,
    /// followed for changes. `None` pins [`Self::upstream`].
    pub system_resolver: Option<PathBuf>,
    /// Minimum interval between two `stat`s of [`Self::system_resolver`].
    pub system_resolver_recheck: Duration,
}

impl Default for DnsConfig {
    fn default() -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DNS_PORT),
            upstream: default_upstream(),
            cache_ttl: DEFAULT_CACHE_TTL,
            local_domain: Some("arcbox.local".to_string()),
            system_resolver: None,
            system_resolver_recheck: DEFAULT_RESOLVER_RECHECK,
        }
    }
}

impl DnsConfig {
    /// Creates a configuration that follows the host's resolver file, so the
    /// guest resolves through whatever the Mac currently uses.
    #[must_use]
    pub fn new(listen_addr: Ipv4Addr) -> Self {
        Self {
            listen_addr: SocketAddr::new(IpAddr::V4(listen_addr), DNS_PORT),
            system_resolver: Some(PathBuf::from(SYSTEM_RESOLV_CONF)),
            ..Default::default()
        }
    }

    /// Sets the listen address.
    #[must_use]
    pub fn with_listen_addr(mut self, addr: SocketAddr) -> Self {
        self.listen_addr = addr;
        self
    }

    /// Pins the upstream DNS servers; the system resolver is no longer
    /// followed.
    #[must_use]
    pub fn with_upstream(mut self, servers: Vec<SocketAddr>) -> Self {
        self.upstream = servers;
        self.system_resolver = None;
        self
    }

    /// Sets the cache TTL.
    #[must_use]
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Sets the local domain suffix.
    #[must_use]
    pub fn with_local_domain(mut self, domain: impl Into<String>) -> Self {
        self.local_domain = Some(domain.into());
        self
    }
}

/// [`DEFAULT_UPSTREAM`] as socket addresses.
fn default_upstream() -> Vec<SocketAddr> {
    DEFAULT_UPSTREAM
        .iter()
        .map(|ip| SocketAddr::new(IpAddr::V4(*ip), DNS_PORT))
        .collect()
}

/// DNS query class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum DnsClass {
    /// Internet class.
    In = 1,
}

/// DNS response code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DnsResponseCode {
    /// No error.
    NoError = 0,
    /// Format error.
    FormErr = 1,
    /// Server failure.
    ServFail = 2,
    /// Name error (NXDOMAIN).
    NxDomain = 3,
    /// Not implemented.
    NotImp = 4,
    /// Refused.
    Refused = 5,
}

/// DNS ownership and relative-name policy shared by the host and VM datapaths.
#[derive(Debug, Clone)]
pub struct SharedDns {
    /// Current resource claims and addresses.
    pub registry: Arc<RwLock<Registry>>,
    /// Domain appended when looking up exact relative aliases.
    pub local_domain: Option<String>,
}

/// DNS forwarder.
///
/// Forwards DNS queries to upstream servers and provides local hostname
/// resolution from the same Registry on the host and in VM datapaths.
pub struct DnsForwarder {
    /// Configuration.
    config: DnsConfig,
    /// Concrete projection for mDNS publication, never a lookup authority.
    local_hosts: Arc<LocalHostsTable>,
    registry: Arc<RwLock<Registry>>,
    /// Response cache. Interior mutability keeps resolver I/O independent of
    /// the registry lock, so upstream forwarding cannot block local queries.
    cache: std::sync::Mutex<cache::DnsCache>,
    /// Live upstream list; re-loaded from the system resolver file when it
    /// changes.
    upstream: upstream::Upstreams,
}

impl DnsForwarder {
    /// Creates a new DNS forwarder with an empty registry.
    #[must_use]
    pub fn new(config: DnsConfig) -> Self {
        Self::with_shared_registry(config, Arc::default())
    }

    /// Shares ownership and address changes with the host or another VM datapath.
    #[must_use]
    pub fn with_shared_registry(config: DnsConfig, registry: Arc<RwLock<Registry>>) -> Self {
        let upstream = upstream::Upstreams::new(&config);
        Self {
            config,
            local_hosts: Arc::default(),
            registry,
            cache: std::sync::Mutex::new(cache::DnsCache::new()),
            upstream,
        }
    }

    /// Returns the concrete projection for mDNS publication and snapshots.
    pub fn local_hosts_table(&self) -> Arc<LocalHostsTable> {
        Arc::clone(&self.local_hosts)
    }

    /// Returns the shared source of DNS ownership and addresses.
    pub(crate) fn registry(&self) -> Arc<RwLock<Registry>> {
        Arc::clone(&self.registry)
    }

    /// Returns the configuration.
    #[must_use]
    pub fn config(&self) -> &DnsConfig {
        &self.config
    }

    /// Every granted concrete `.local` record in the mDNS projection.
    #[must_use]
    pub fn local_domain_entries(&self) -> Vec<(String, IpAddr)> {
        self.local_hosts
            .read()
            .expect("local DNS hosts lock poisoned")
            .iter()
            .map(|(name, ip)| (name.clone(), *ip))
            .collect()
    }

    /// Resolves a local hostname.
    #[must_use]
    pub fn resolve_local(&self, hostname: &str) -> Option<IpAddr> {
        let registry = self.registry.read().expect("DNS registry lock poisoned");
        match self.lookup(&registry, hostname) {
            Lookup::Matched { address, .. } => Some(address),
            _ => None,
        }
    }

    fn lookup<'a>(&self, registry: &'a Registry, hostname: &str) -> Lookup<'a> {
        let Ok(name) = hostname.to_ascii_lowercase().parse() else {
            return Lookup::Unmatched;
        };
        let lookup = registry.resolve(&name);
        // Only exact aliases support short names; wildcards must not capture external DNS.
        if matches!(lookup, Lookup::Unmatched)
            && let Some(domain) = &self.config.local_domain
            && let Ok(relative) = format!("{name}.{domain}").parse()
            && registry.owners().filter_map(|id| registry.get(id))
                .filter(|entry| entry.address.is_some()).flat_map(|entry| &entry.claims)
                .any(|claim| matches!(claim.pattern(), NamePattern::Exact(exact) if exact == &relative))
        {
            let relative = registry.resolve(&relative);
            if !matches!(&relative, Lookup::Matched { claim, .. } if !matches!(claim.pattern(), NamePattern::Exact(_))) {
                return relative;
            }
        }
        lookup
    }

    /// Attempts to resolve a DNS query locally without any network I/O.
    ///
    /// Claims, conflicts, and reserved names produce terminal responses.
    /// Delegated and unmatched names return `None` for upstream forwarding.
    /// Known names receive NODATA for record types without local data.
    pub fn try_resolve_locally(&self, data: &[u8]) -> Option<Vec<u8>> {
        let query = DnsQuery::parse(data).ok()?;
        self.local_response(data, &query, false)
    }

    /// Attempts local resolution, answering authoritatively for the local domain.
    ///
    /// - Registered local host → matching address response or NODATA
    /// - Conflicted name → SERVFAIL; reserved name → NODATA
    /// - Delegated name → `None` (caller should forward to upstream)
    /// - Unregistered `*.<local_domain>` (and the bare domain) → `Some(NODATA)`
    /// - Other domains → `None` (caller should forward to upstream)
    ///
    /// An unknown name under the local domain is answered NODATA (NOERROR
    /// with no records), never NXDOMAIN. The domain ends in `.local`, which
    /// RFC 6762 reserves for mDNS, so macOS's mDNSResponder multicasts every
    /// query for it as well and takes a unicast answer only when it is
    /// positive or NODATA; NXDOMAIN, SERVFAIL and REFUSED are ignored and the
    /// lookup waits out the 5 s mDNS timeout per record type (measured
    /// 2026-10-01, `docs/experiments/2026-10-01-local-domain-negative-answers.md`).
    /// Either form keeps the name from leaking upstream.
    pub fn try_resolve_locally_or_nodata(&self, data: &[u8]) -> Option<Vec<u8>> {
        let query = DnsQuery::parse(data).ok()?;
        self.local_response(data, &query, true)
    }

    fn local_response(&self, data: &[u8], query: &DnsQuery, local_nodata: bool) -> Option<Vec<u8>> {
        let registry = self.registry.read().expect("DNS registry lock poisoned");
        let lookup = self.lookup(&registry, &query.name);
        self.lookup_response(data, query, local_nodata, lookup)
    }

    fn lookup_response(
        &self,
        data: &[u8],
        query: &DnsQuery,
        local_nodata: bool,
        lookup: Lookup<'_>,
    ) -> Option<Vec<u8>> {
        match lookup {
            Lookup::Matched { address, .. } => {
                return self.build_local_response(query, address).ok();
            }
            Lookup::Conflict => return arcbox_dns::build_servfail(data).ok(),
            Lookup::Instance { authority, .. }
                if authority.target == InstanceTarget::Unavailable =>
            {
                return arcbox_dns::build_servfail(data).ok();
            }
            Lookup::Instance { authority, .. }
                if matches!(authority.target, InstanceTarget::Other { .. }) =>
            {
                return None;
            }
            Lookup::Reserved(_) | Lookup::Instance { .. } => {
                return if local_nodata {
                    Some(Self::build_nodata_response(query))
                } else {
                    arcbox_dns::build_nxdomain(data).ok()
                };
            }
            Lookup::Delegated(_) => return None,
            Lookup::Unmatched => {}
        }

        if local_nodata && let Some(ref domain) = self.config.local_domain {
            let name_lower = query.name.to_lowercase();
            if name_lower == *domain || name_lower.ends_with(&format!(".{domain}")) {
                return Some(Self::build_nodata_response(query));
            }
        }

        // Not a local domain — caller should forward upstream.
        None
    }

    /// Builds a NODATA response: NOERROR with an empty answer section.
    ///
    /// Zeroes ANCOUNT, NSCOUNT and ARCOUNT so that an EDNS(0) query (ARCOUNT=1
    /// for its OPT pseudo-record) does not produce a response advertising a
    /// record that is not there.
    fn build_nodata_response(query: &DnsQuery) -> Vec<u8> {
        let mut response = Vec::with_capacity(query.raw_header.len() + query.raw_question.len());
        response.extend_from_slice(&query.raw_header);

        // QR=1, Opcode=0, AA=1, TC=0, RD=1
        response[2] = 0x85;
        // RA=1, Z=0, RCODE=0
        response[3] = 0x80;
        // ANCOUNT, NSCOUNT, ARCOUNT = 0; QDCOUNT keeps the question.
        response[6..12].fill(0);

        response.extend_from_slice(&query.raw_question);
        response
    }

    /// Returns the upstream DNS servers currently in effect.
    ///
    /// A forwarder following the system resolver file re-reads it here when
    /// its modification time changed since the last load (rate-limited by
    /// `system_resolver_recheck`), so a guest query issued after the Mac
    /// changes networks goes to the new network's resolvers. Changing the
    /// list also drops the response cache: answers from a VPN's resolver
    /// must not outlive the VPN.
    #[must_use]
    pub fn upstream(&self) -> Vec<SocketAddr> {
        if self.upstream.refresh() {
            self.clear_cache();
        }
        self.upstream.current()
    }
}

/// Non-blocking resolution outcome for [`DnsForwarder::resolve_fast_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DnsFastPath {
    /// Local record, conflict/reserved response, or cache hit ready inline.
    Immediate { response: Vec<u8>, from_cache: bool },
    /// Instance namespace delegated to `127.0.0.1:port`, bypassing cache and
    /// rechecking `revision` on completion.
    ForwardInstance { port: u16, revision: u64 },
    /// Cache/local miss; forward asynchronously to `upstreams`.
    ForwardUpstream { upstreams: Vec<SocketAddr> },
}

impl DnsForwarder {
    /// Evaluates local authorities and [`DnsCache`](cache::DnsCache)
    /// synchronously without performing network I/O.
    pub(crate) fn resolve_fast_path(&self, data: &[u8]) -> DnsFastPath {
        let Ok(query) = DnsQuery::parse(data) else {
            return DnsFastPath::ForwardUpstream {
                upstreams: self.upstream(),
            };
        };

        let (local_response, remote_instance) = {
            let registry = self.registry.read().expect("DNS registry lock poisoned");
            let lookup = self.lookup(&registry, &query.name);
            let remote = match &lookup {
                Lookup::Instance {
                    authority:
                        InstanceAuthority {
                            target: InstanceTarget::Other { port },
                            ..
                        },
                    revision,
                } => Some((*port, *revision)),
                _ => None,
            };
            (self.lookup_response(data, &query, false, lookup), remote)
        };

        if let Some(response) = local_response {
            return DnsFastPath::Immediate {
                response,
                from_cache: false,
            };
        }
        if let Some((port, revision)) = remote_instance {
            return DnsFastPath::ForwardInstance { port, revision };
        }

        // Refresh upstreams before consulting the cache so a resolver file
        // change clears stale entries before any hit is served.
        let upstreams = self.upstream();
        if let Some(response) = self.check_cache(&query) {
            return DnsFastPath::Immediate {
                response,
                from_cache: true,
            };
        }

        DnsFastPath::ForwardUpstream { upstreams }
    }

    /// Validates and caches an upstream DNS response for `query_data`.
    pub(crate) fn record_upstream_response(&self, query_data: &[u8], response: &[u8]) {
        if let Ok(query) = DnsQuery::parse(query_data) {
            self.cache_response(&query, response);
        }
    }

    /// Verifies that an instance-forwarded DNS query is still owned by the
    /// same loopback authority (`port`, `revision`) after forwarding finishes.
    pub(crate) fn verify_instance_authority(
        &self,
        query_data: &[u8],
        port: u16,
        revision: u64,
    ) -> bool {
        let Ok(query) = DnsQuery::parse(query_data) else {
            return false;
        };
        let registry = self.registry.read().expect("DNS registry lock poisoned");
        matches!(
            self.lookup(&registry, &query.name),
            Lookup::Instance {
                authority,
                revision: current_revision,
            } if authority.target == (InstanceTarget::Other { port })
                && current_revision == revision
        )
    }

    /// Handles a DNS query packet (synchronous, blocks on upstream forwarding).
    ///
    /// Returns the response packet.
    ///
    /// # Errors
    ///
    /// Returns an error if the query cannot be processed.
    pub fn handle_query(&self, data: &[u8]) -> Result<Vec<u8>> {
        let _ = DnsQuery::parse(data)?;
        match self.resolve_fast_path(data) {
            DnsFastPath::Immediate { response, .. } => Ok(response),
            DnsFastPath::ForwardInstance { port, revision } => {
                let response =
                    Self::forward_to(data, &[SocketAddr::from((Ipv4Addr::LOCALHOST, port))])?;
                if self.verify_instance_authority(data, port, revision) {
                    Ok(response)
                } else {
                    Err(NetError::Dns(
                        "instance authority changed during DNS forwarding".into(),
                    ))
                }
            }
            DnsFastPath::ForwardUpstream { upstreams } => {
                let response = Self::forward_to(data, &upstreams)?;
                self.record_upstream_response(data, &response);
                Ok(response)
            }
        }
    }

    /// Builds a response for a local hostname.
    #[allow(clippy::unnecessary_wraps)] // Result kept for consistent call-site interface
    fn build_local_response(&self, query: &DnsQuery, ip: IpAddr) -> Result<Vec<u8>> {
        let mut response = Vec::with_capacity(512);

        // Copy header from query
        response.extend_from_slice(&query.raw_header);

        // Set response flags
        response[2] = 0x81; // QR=1, Opcode=0, AA=0, TC=0, RD=1
        response[3] = 0x80; // RA=1, Z=0, RCODE=0

        // This builder emits only answer records — never authority or
        // additional. Zero NSCOUNT and ARCOUNT (copied verbatim from the
        // query header) so an EDNS query, which sets ARCOUNT=1 for its OPT
        // pseudo-record, doesn't leave the response advertising a record we
        // dropped — strict resolvers reject that as malformed. ANCOUNT is
        // set below. Mirrors `build_nodata_response`.
        response[8..12].fill(0);

        // Only answer with the address record the client actually asked for.
        // A mismatched qtype — a different family (A vs AAAA), or MX/TXT/SRV/…
        // — is NODATA (the name exists but has no record of that type), never
        // an A/AAAA record mislabeled as the answer to the asked-for type.
        let qtype_matches = matches!(
            (query.qtype, ip),
            (DnsRecordType::A, IpAddr::V4(_)) | (DnsRecordType::Aaaa, IpAddr::V6(_))
        );
        if !qtype_matches {
            return Ok(Self::build_nodata_response(query));
        }

        response[6] = 0x00; // ANCOUNT high
        response[7] = 0x01; // ANCOUNT low

        // Copy question section
        response.extend_from_slice(&query.raw_question);

        // Build answer
        // Name pointer to question
        response.extend_from_slice(&[0xc0, 0x0c]);

        match ip {
            IpAddr::V4(v4) => {
                // Type A
                response.extend_from_slice(&[0x00, 0x01]);
                // Class IN
                response.extend_from_slice(&[0x00, 0x01]);
                // TTL (300 seconds)
                response.extend_from_slice(&[0x00, 0x00, 0x01, 0x2c]);
                // RDLENGTH
                response.extend_from_slice(&[0x00, 0x04]);
                // RDATA
                response.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                // Type AAAA
                response.extend_from_slice(&[0x00, 0x1c]);
                // Class IN
                response.extend_from_slice(&[0x00, 0x01]);
                // TTL (300 seconds)
                response.extend_from_slice(&[0x00, 0x00, 0x01, 0x2c]);
                // RDLENGTH
                response.extend_from_slice(&[0x00, 0x10]);
                // RDATA
                response.extend_from_slice(&v6.octets());
            }
        }

        Ok(response)
    }

    /// Forwards a query to upstream servers.
    ///
    /// Each upstream gets a freshly `connect`ed socket so the kernel drops any
    /// datagram not from that upstream, and the reply's transaction ID must
    /// echo the query's — together closing the off-path cache-poisoning window
    /// an unconnected `recv_from` (which accepted any sender's bytes) left open.
    #[cfg(test)]
    fn forward_query(&self, data: &[u8]) -> Result<Vec<u8>> {
        let response = Self::forward_to(data, &self.upstream())?;
        if let Ok(query) = DnsQuery::parse(data) {
            self.cache_response(&query, &response);
        }
        Ok(response)
    }

    fn forward_to(data: &[u8], upstreams: &[SocketAddr]) -> Result<Vec<u8>> {
        use std::net::UdpSocket;

        // The query's transaction ID; a valid reply must echo it.
        let query_id = data.get(0..2);

        for upstream in upstreams {
            let socket = UdpSocket::bind("0.0.0.0:0")
                .map_err(|e| NetError::Dns(format!("failed to bind socket: {}", e)))?;
            socket
                .set_read_timeout(Some(Duration::from_secs(2)))
                .map_err(|e| NetError::Dns(format!("failed to set timeout: {}", e)))?;

            // connect() filters incoming datagrams to this upstream only.
            if socket.connect(upstream).is_err() || socket.send(data).is_err() {
                continue;
            }

            // Sized for EDNS0 replies (a 512-byte buffer silently truncated
            // them). Reject anything without a full header echoing our txid.
            let mut buf = vec![0u8; 65535];
            if let Ok(len) = socket.recv(&mut buf) {
                if len < 12 || Some(&buf[0..2]) != query_id {
                    continue;
                }
                let response = buf[..len].to_vec();

                return Ok(response);
            }
        }

        Err(NetError::Dns("all upstream servers failed".to_string()))
    }

    /// Clears the DNS cache.
    pub fn clear_cache(&self) {
        self.cache.lock().expect("dns cache lock poisoned").clear();
    }
}

/// Parsed DNS query.
#[derive(Debug)]
struct DnsQuery {
    /// Query name.
    name: String,
    /// Query type.
    qtype: DnsRecordType,
    /// Query class.
    #[allow(dead_code)]
    qclass: DnsClass,
    /// Raw header bytes.
    raw_header: Vec<u8>,
    /// Raw question section.
    raw_question: Vec<u8>,
}

impl DnsQuery {
    /// Parses a DNS query from bytes.
    fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 12 {
            return Err(NetError::Dns("query too short".to_string()));
        }

        let raw_header = data[..12].to_vec();

        // Parse question section
        let mut offset = 12;
        let mut name_parts = Vec::new();

        // Read name labels
        while offset < data.len() {
            let len = data[offset] as usize;
            if len == 0 {
                offset += 1;
                break;
            }

            if offset + 1 + len > data.len() {
                return Err(NetError::Dns("invalid name".to_string()));
            }

            let label = String::from_utf8_lossy(&data[offset + 1..offset + 1 + len]);
            name_parts.push(label.to_string());
            offset += 1 + len;
        }

        if offset + 4 > data.len() {
            return Err(NetError::Dns("query truncated".to_string()));
        }

        let name = name_parts.join(".");
        let qtype_raw = u16::from_be_bytes([data[offset], data[offset + 1]]);
        let qclass_raw = u16::from_be_bytes([data[offset + 2], data[offset + 3]]);

        let qtype = DnsRecordType::from(qtype_raw);

        let qclass = if qclass_raw == 1 {
            DnsClass::In
        } else {
            return Err(NetError::Dns(format!("unsupported class: {}", qclass_raw)));
        };

        let raw_question = data[12..offset + 4].to_vec();

        Ok(Self {
            name,
            qtype,
            qclass,
            raw_header,
            raw_question,
        })
    }
}

/// Legacy DNS server (for backwards compatibility).
pub struct DnsServer {
    /// Listen address.
    listen_addr: Ipv4Addr,
    /// Upstream DNS servers.
    #[allow(dead_code)]
    upstream: Vec<Ipv4Addr>,
    /// Internal forwarder.
    forwarder: DnsForwarder,
}

impl DnsServer {
    /// Creates a new DNS server.
    #[must_use]
    pub fn new(listen_addr: Ipv4Addr, upstream: Vec<Ipv4Addr>) -> Self {
        let config = DnsConfig::new(listen_addr).with_upstream(
            upstream
                .iter()
                .map(|ip| SocketAddr::new(IpAddr::V4(*ip), DNS_PORT))
                .collect(),
        );

        Self {
            listen_addr,
            upstream,
            forwarder: DnsForwarder::new(config),
        }
    }

    /// Returns the listen address.
    #[must_use]
    pub fn listen_addr(&self) -> Ipv4Addr {
        self.listen_addr
    }

    /// Resolves a hostname.
    ///
    /// Returns the IP address if found locally.
    #[must_use]
    pub fn resolve(&self, hostname: &str) -> Option<Ipv4Addr> {
        match self.forwarder.resolve_local(hostname) {
            Some(IpAddr::V4(v4)) => Some(v4),
            _ => None,
        }
    }

    /// Returns a mutable reference to the forwarder.
    pub fn forwarder_mut(&mut self) -> &mut DnsForwarder {
        &mut self.forwarder
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn register(forwarder: &DnsForwarder, hostname: &str, ip: IpAddr) {
        let name = format!(
            "{hostname}.{}",
            forwarder.config.local_domain.as_ref().unwrap()
        );
        let claims = arcbox_dns::claims::Claim::generated(
            name.parse().unwrap(),
            hostname.into(),
            "test".into(),
        );
        forwarder
            .registry
            .write()
            .unwrap()
            .replace(hostname.into(), claims.into(), Some(ip))
            .unwrap();
    }

    #[test]
    fn test_dns_config_default() {
        let config = DnsConfig::default();
        assert_eq!(config.listen_addr.port(), DNS_PORT);
        assert_ne!(config.upstream, []);
    }

    #[test]
    fn test_dns_record_type_conversion() {
        assert_eq!(DnsRecordType::from(1), DnsRecordType::A);
        assert_eq!(DnsRecordType::from(28), DnsRecordType::Aaaa);
        assert_eq!(DnsRecordType::from(999), DnsRecordType::Unknown(999));
    }

    #[test]
    fn test_dns_forwarder_local_hosts() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 64, 10));
        register(&forwarder, "myvm", ip);

        assert_eq!(forwarder.resolve_local("myvm"), Some(ip));
        assert_eq!(forwarder.resolve_local("MYVM"), Some(ip)); // Case insensitive
        assert_eq!(forwarder.resolve_local("myvm.arcbox.local"), Some(ip));

        forwarder.registry.write().unwrap().remove("myvm");
        assert_eq!(forwarder.resolve_local("myvm"), None);
    }

    #[test]
    fn test_dns_server_legacy() {
        let server = DnsServer::new(
            Ipv4Addr::new(192, 168, 64, 1),
            vec![Ipv4Addr::new(8, 8, 8, 8)],
        );

        assert_eq!(server.listen_addr(), Ipv4Addr::new(192, 168, 64, 1));
    }

    /// Builds a minimal DNS query packet for testing.
    fn build_test_query(name: &str) -> Vec<u8> {
        build_test_query_type(name, 1)
    }

    fn build_test_query_type(name: &str, qtype: u16) -> Vec<u8> {
        let mut packet = Vec::with_capacity(64);
        // Header: ID=0xABCD, flags=0x0100 (RD=1), QDCOUNT=1
        packet.extend_from_slice(&[0xAB, 0xCD, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00]);
        packet.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        // Question section: encode name labels
        for label in name.split('.') {
            packet.push(label.len() as u8);
            packet.extend_from_slice(label.as_bytes());
        }
        packet.push(0x00); // root label
        packet.extend_from_slice(&qtype.to_be_bytes());
        packet.extend_from_slice(&[0x00, 0x01]); // QCLASS = IN
        packet
    }

    /// A one-shot fake upstream that answers a single query with a valid
    /// response header (QDCOUNT=1) followed by the echoed question, so the
    /// reply is protocol-valid rather than a bare truncated header. Echoes
    /// the query's transaction id or corrupts it per `echo_txid`.
    fn spawn_fake_upstream(echo_txid: bool) -> (SocketAddr, std::thread::JoinHandle<()>) {
        use std::net::UdpSocket;
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (len, peer) = sock.recv_from(&mut buf).unwrap();
            let mut reply = if echo_txid {
                vec![buf[0], buf[1]]
            } else {
                vec![buf[0] ^ 0xFF, buf[1] ^ 0xFF]
            };
            reply.extend_from_slice(&[0x81, 0x80, 0, 1, 0, 0, 0, 0, 0, 0]);
            // Echo the question section so QDCOUNT=1 is honest and the reply
            // is a protocol-valid message, not a truncated header.
            reply.extend_from_slice(&buf[12..len]);
            sock.send_to(&reply, peer).unwrap();
        });
        (addr, handle)
    }

    #[test]
    fn forward_query_accepts_matching_transaction_id() {
        let (upstream, handle) = spawn_fake_upstream(true);
        let config = DnsConfig {
            upstream: vec![upstream],
            ..DnsConfig::default()
        };
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("example.com");
        let reply = forwarder
            .forward_query(&query)
            .expect("a reply echoing the txid must be accepted");
        handle.join().unwrap();
        assert_eq!(&reply[0..2], &query[0..2], "reply carries the query's txid");
    }

    #[test]
    fn instance_forwarding_bypasses_cache_and_rechecks_authority() {
        for changed in [false, true] {
            let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let port = socket.local_addr().unwrap().port();
            let forwarder = DnsForwarder::new(DnsConfig::default().with_upstream(vec![]));
            let query = build_test_query("web.custom.local");
            let expected =
                arcbox_dns::build_response_a(&query, Ipv4Addr::new(10, 0, 2, 3), 300).unwrap();
            let cached =
                arcbox_dns::build_response_a(&query, Ipv4Addr::new(10, 0, 2, 9), 300).unwrap();
            forwarder.cache_response(&DnsQuery::parse(&query).unwrap(), &cached);
            let authority = |target| {
                vec![InstanceAuthority {
                    root: "custom.local".parse().unwrap(),
                    target,
                }]
            };
            forwarder
                .registry
                .write()
                .unwrap()
                .replace_instance_authorities(authority(InstanceTarget::Other { port }));
            let registry = Arc::clone(&forwarder.registry);
            let reply = expected.clone();
            let server = std::thread::spawn(move || {
                let mut request = [0; 512];
                let (_, peer) = socket.recv_from(&mut request).unwrap();
                if changed {
                    registry
                        .write()
                        .unwrap()
                        .replace_instance_authorities(authority(InstanceTarget::Unavailable));
                }
                socket.send_to(&reply, peer).unwrap();
            });
            let response = forwarder.handle_query(&query);
            server.join().unwrap();
            if changed {
                assert!(
                    response
                        .unwrap_err()
                        .to_string()
                        .contains("authority changed")
                );
            } else {
                assert_eq!(response.unwrap(), expected);
            }
            assert_eq!(
                forwarder.check_cache(&DnsQuery::parse(&query).unwrap()),
                Some(cached)
            );
        }
    }

    #[test]
    fn instance_forwarding_failure_does_not_query_default_upstreams() {
        let upstream = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        upstream.set_nonblocking(true).unwrap();
        let remote = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        remote
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let port = remote.local_addr().unwrap().port();
        let forwarder = DnsForwarder::new(
            DnsConfig::default().with_upstream(vec![upstream.local_addr().unwrap()]),
        );
        forwarder
            .registry
            .write()
            .unwrap()
            .replace_instance_authorities(vec![InstanceAuthority {
                root: "custom.local".parse().unwrap(),
                target: InstanceTarget::Other { port },
            }]);
        let server = std::thread::spawn(move || {
            let mut request = [0; 512];
            let (len, peer) = remote.recv_from(&mut request).unwrap();
            let mut reply = arcbox_dns::build_servfail(&request[..len]).unwrap();
            reply[0] ^= 0xff;
            remote.send_to(&reply, peer).unwrap();
        });
        assert!(
            forwarder
                .handle_query(&build_test_query("web.custom.local"))
                .is_err()
        );
        server.join().unwrap();
        assert_eq!(
            upstream.recv_from(&mut [0; 512]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn unknown_qtypes_are_forwarded_with_the_original_question() {
        for qtype in [64, 65, 65_280] {
            let (upstream, handle) = spawn_fake_upstream(true);
            let forwarder = DnsForwarder::new(DnsConfig::default().with_upstream(vec![upstream]));
            let query = build_test_query_type("Web.example.com", qtype);
            let reply = forwarder.handle_query(&query).unwrap();
            handle.join().unwrap();
            assert_eq!(&reply[..2], &query[..2]);
            assert_eq!(reply[3] & 0x0f, 0);
            assert_eq!(&reply[12..], &query[12..]);
        }
    }

    #[test]
    fn unknown_qtypes_respect_local_scope_and_preserve_questions() {
        let forwarder =
            DnsForwarder::new(DnsConfig::default().with_local_domain("containers.test"));
        register(&forwarder, "web", IpAddr::V4(Ipv4Addr::new(172, 17, 0, 2)));
        for qtype in [64, 65, 65_280] {
            for (name, registered) in [
                ("web", true),
                ("WEB.containers.test", true),
                ("missing.containers.test", false),
                ("containers.test", false),
            ] {
                let query = build_test_query_type(name, qtype);
                let response = forwarder.try_resolve_locally_or_nodata(&query).unwrap();
                assert_eq!(&response[..4], &[0xab, 0xcd, 0x85, 0x80]);
                assert_eq!(&response[4..6], &[0, 1]);
                assert_eq!(&response[6..12], &[0; 6]);
                assert_eq!(&response[12..], &query[12..]);
                if registered {
                    assert_eq!(
                        forwarder.try_resolve_locally(&query),
                        Some(response.clone())
                    );
                    assert_eq!(forwarder.handle_query(&query).unwrap(), response);
                }
            }
            for name in [
                "web.example.test",
                "web.containers.test.evil",
                "printer.local",
            ] {
                let query = build_test_query_type(name, qtype);
                assert!(forwarder.try_resolve_locally(&query).is_none());
                assert!(forwarder.try_resolve_locally_or_nodata(&query).is_none());
            }
        }
    }

    /// Regression (cache-poisoning): a reply whose transaction id does not
    /// match the query must be rejected, never returned or cached.
    #[test]
    fn forward_query_rejects_mismatched_transaction_id() {
        let (upstream, handle) = spawn_fake_upstream(false);
        let config = DnsConfig {
            upstream: vec![upstream],
            ..DnsConfig::default()
        };
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("example.com");
        let result = forwarder.forward_query(&query);
        handle.join().unwrap();
        assert!(
            result.is_err(),
            "a reply with the wrong transaction id must be rejected"
        );
    }

    /// A local-hostname reply must honor the query's QTYPE: an A query gets the
    /// address record, but a mismatched type (e.g. MX) is NODATA, not an A
    /// record mislabeled as an MX answer.
    #[test]
    fn local_response_honors_qtype() {
        let forwarder = DnsForwarder::new(DnsConfig::default());
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        let a = build_test_query("myvm.arcbox.local");
        let a_resp = forwarder
            .build_local_response(&DnsQuery::parse(&a).unwrap(), ip)
            .unwrap();
        assert_eq!(
            [a_resp[6], a_resp[7]],
            [0x00, 0x01],
            "an A query returns the address record"
        );

        // Same name, QTYPE = MX (15). QTYPE is the 4th/3rd-to-last byte.
        let mut mx = build_test_query("myvm.arcbox.local");
        let n = mx.len();
        mx[n - 4] = 0x00;
        mx[n - 3] = 0x0f;
        let mx_resp = forwarder
            .build_local_response(&DnsQuery::parse(&mx).unwrap(), ip)
            .unwrap();
        assert_eq!(
            [mx_resp[6], mx_resp[7]],
            [0x00, 0x00],
            "an MX query on an A-only host is NODATA, not a mislabeled A record"
        );
    }

    /// A local-hostname reply to an EDNS(0) query must not advertise section
    /// records it doesn't carry: the query's ARCOUNT=1 (OPT pseudo-record) is
    /// copied into the response header, but the builder emits no OPT record,
    /// so NSCOUNT and ARCOUNT must be zeroed on both the answer and NODATA
    /// paths or strict resolvers reject the reply as malformed.
    #[test]
    fn local_response_zeroes_section_counts_for_edns() {
        let forwarder = DnsForwarder::new(DnsConfig::default());
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        // Turn an A query into an EDNS query: ARCOUNT=1 + an OPT record.
        let make_edns = |name: &str, qtype: u8| {
            let mut q = build_test_query(name);
            let n = q.len();
            q[n - 4] = 0x00;
            q[n - 3] = qtype; // QTYPE
            q[11] = 0x01; // ARCOUNT = 1
            // Minimal OPT pseudo-record: root name, TYPE=41, CLASS=4096, TTL=0, RDLEN=0.
            q.extend_from_slice(&[
                0x00, 0x00, 0x29, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            ]);
            q
        };

        for (label, qtype) in [("answer (A match)", 0x01u8), ("NODATA (MX)", 0x0f)] {
            let q = make_edns("myvm.arcbox.local", qtype);
            let resp = forwarder
                .build_local_response(&DnsQuery::parse(&q).unwrap(), ip)
                .unwrap();
            assert_eq!(
                &resp[8..12],
                &[0x00, 0x00, 0x00, 0x00],
                "{label}: NSCOUNT and ARCOUNT must be zero (no authority/additional records emitted)"
            );
        }
    }

    fn build_test_response(query: &[u8], ip: Ipv4Addr, ttl: u32) -> Vec<u8> {
        build_test_response_with_additional(query, ip, ttl, false)
    }

    fn build_test_response_with_additional(
        query: &[u8],
        ip: Ipv4Addr,
        ttl: u32,
        include_additional: bool,
    ) -> Vec<u8> {
        let mut response = Vec::with_capacity(96);
        response.extend_from_slice(&query[..12]);
        response[2] = 0x81; // QR=1, RD=1
        response[3] = 0x80; // RA=1, RCODE=0
        response[6] = 0x00;
        response[7] = 0x01; // ANCOUNT=1
        response[10] = 0x00;
        response[11] = u8::from(include_additional); // ARCOUNT
        response.extend_from_slice(&query[12..]);

        append_a_record(&mut response, ip, ttl);
        if include_additional {
            append_a_record(&mut response, Ipv4Addr::new(192, 0, 2, 53), ttl);
        }

        response
    }

    fn append_a_record(response: &mut Vec<u8>, ip: Ipv4Addr, ttl: u32) {
        response.extend_from_slice(&[0xC0, 0x0C]); // name pointer to question
        response.extend_from_slice(&[0x00, 0x01]); // TYPE=A
        response.extend_from_slice(&[0x00, 0x01]); // CLASS=IN
        response.extend_from_slice(&ttl.to_be_bytes());
        response.extend_from_slice(&[0x00, 0x04]); // RDLENGTH=4
        response.extend_from_slice(&ip.octets());
    }

    #[test]
    fn test_cache_hit_rewrites_transaction_id_and_preserves_response_bytes() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("cached.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        let response =
            build_test_response_with_additional(&query, Ipv4Addr::new(10, 0, 0, 42), 60, true);
        forwarder.cache_response(&parsed_query, &response);

        let mut next_query = build_test_query("cached.test");
        next_query[0] = 0x12;
        next_query[1] = 0x34;
        let next_query = DnsQuery::parse(&next_query).unwrap();
        let cached = forwarder
            .check_cache(&next_query)
            .expect("response should be cached");

        assert_eq!(&cached[0..2], &[0x12, 0x34]);
        assert_eq!(&cached[2..], &response[2..]);
        assert_eq!(cached[10], 0x00, "ARCOUNT high byte is preserved");
        assert_eq!(cached[11], 0x01, "ARCOUNT low byte is preserved");
    }

    #[test]
    fn test_cache_hit_rewrites_question_case_for_current_query() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("cached.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        let response = build_test_response(&query, Ipv4Addr::new(10, 0, 0, 42), 60);
        forwarder.cache_response(&parsed_query, &response);

        let next_query = build_test_query("CaChEd.TeSt");
        let next_query = DnsQuery::parse(&next_query).unwrap();
        let cached = forwarder
            .check_cache(&next_query)
            .expect("response should be cached");

        assert_eq!(
            &cached[12..12 + next_query.raw_question.len()],
            next_query.raw_question
        );
    }

    #[test]
    fn test_cache_hit_rewrites_ttl_to_remaining_lifetime() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("ttl.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        let response = build_test_response(&query, Ipv4Addr::new(10, 0, 0, 43), 60);
        forwarder.cache_response(&parsed_query, &response);

        let key =
            cache::DnsCacheKey::new(&parsed_query.name, parsed_query.qtype, parsed_query.qclass);
        {
            let mut cache = forwarder.cache.lock().unwrap();
            let entry = cache.get_mut(&key).expect("response should be cached");
            entry.cached_at -= Duration::from_secs(10);
        }

        let cached = forwarder
            .check_cache(&parsed_query)
            .expect("response should be cached");
        let ttl_offset = 12 + parsed_query.raw_question.len() + 2 + 2 + 2;
        let ttl = u32::from_be_bytes([
            cached[ttl_offset],
            cached[ttl_offset + 1],
            cached[ttl_offset + 2],
            cached[ttl_offset + 3],
        ]);
        assert_eq!(ttl, 50);
    }

    #[test]
    fn test_cache_response_uses_response_ttl_capped_by_config() {
        let config = DnsConfig::default().with_cache_ttl(Duration::from_secs(30));
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("ttl.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        let response = build_test_response(&query, Ipv4Addr::new(10, 0, 0, 43), 120);
        forwarder.cache_response(&parsed_query, &response);

        let key =
            cache::DnsCacheKey::new(&parsed_query.name, parsed_query.qtype, parsed_query.qclass);
        let cache = forwarder.cache.lock().unwrap();
        let entry = cache.get(&key).expect("response should be cached");
        assert_eq!(entry.ttl, Duration::from_secs(30));
    }

    #[test]
    fn test_cache_response_skips_empty_answers() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("empty.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        let mut response = query;
        response[2] = 0x81;
        response[3] = 0x80;
        response[6] = 0x00;
        response[7] = 0x00; // ANCOUNT=0

        forwarder.cache_response(&parsed_query, &response);

        assert!(forwarder.check_cache(&parsed_query).is_none());
    }

    #[test]
    fn test_cache_response_skips_malformed_response() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);

        let query = build_test_query("malformed.test");
        let parsed_query = DnsQuery::parse(&query).unwrap();
        forwarder.cache_response(&parsed_query, &[0x12, 0x34]);

        assert!(forwarder.check_cache(&parsed_query).is_none());
    }

    #[test]
    fn test_try_resolve_locally_or_nodata_returns_response_for_registered() {
        let config = DnsConfig::default();
        let mut forwarder = DnsForwarder::new(config);
        let ip = IpAddr::V4(Ipv4Addr::new(172, 17, 0, 2));
        register(&forwarder, "my-nginx", ip);

        let query = build_test_query("my-nginx.arcbox.local");
        let response = forwarder
            .try_resolve_locally_or_nodata(&query)
            .expect("should resolve registered host");

        // Verify QR=1, RCODE=0, ANCOUNT=1.
        assert_eq!(response[2] & 0x80, 0x80, "QR bit");
        assert_eq!(response[3] & 0x0F, 0, "RCODE=NoError");
        assert_eq!(response[7], 1, "ANCOUNT=1");
    }

    #[test]
    fn test_try_resolve_locally_or_nodata_returns_nodata_for_unregistered() {
        let config = DnsConfig::default();
        let forwarder = DnsForwarder::new(config);

        let query = build_test_query("nonexistent.arcbox.local");
        let response = forwarder
            .try_resolve_locally_or_nodata(&query)
            .expect("should answer for an unregistered local host");

        // NODATA, not NXDOMAIN: QR=1, RCODE=0, the question echoed, no records.
        assert_eq!(response[2] & 0x80, 0x80, "QR bit");
        assert_eq!(response[3] & 0x0F, 0, "RCODE=NoError");
        assert_eq!(response[5], 1, "QDCOUNT=1");
        assert_eq!(&response[6..12], &[0; 6], "ANCOUNT, NSCOUNT, ARCOUNT = 0");
        assert_eq!(response.len(), query.len(), "header + question only");
    }

    #[test]
    fn test_try_resolve_locally_or_nodata_returns_none_for_external() {
        let config = DnsConfig::default();
        let forwarder = DnsForwarder::new(config);

        let query = build_test_query("google.com");
        let result = forwarder.try_resolve_locally_or_nodata(&query);

        assert!(result.is_none(), "should return None for non-local domains");
    }

    #[test]
    fn test_try_resolve_locally_or_nodata_bare_domain() {
        // Query for "arcbox.local" itself (no subdomain) is also answered
        // NODATA when not registered.
        let config = DnsConfig::default();
        let forwarder = DnsForwarder::new(config);

        let query = build_test_query("arcbox.local");
        let response = forwarder
            .try_resolve_locally_or_nodata(&query)
            .expect("bare domain should be answered");

        assert_eq!(response[3] & 0x0F, 0, "RCODE=NoError");
        assert_eq!(response[7], 0, "ANCOUNT=0");
    }

    #[test]
    fn test_custom_domain_nodata() {
        let config = DnsConfig::default().with_local_domain("myorg.test");
        let mut forwarder = DnsForwarder::new(config);

        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));
        register(&forwarder, "web", ip);

        // Registered host under custom domain resolves.
        let query = build_test_query("web.myorg.test");
        let response = forwarder
            .try_resolve_locally_or_nodata(&query)
            .expect("should resolve registered host under custom domain");
        assert_eq!(response[3] & 0x0F, 0, "RCODE=NoError");
        assert_eq!(response[7], 1, "ANCOUNT=1");

        // Unregistered host under custom domain → NODATA.
        let query = build_test_query("unknown.myorg.test");
        let response = forwarder
            .try_resolve_locally_or_nodata(&query)
            .expect("should answer for an unregistered custom-domain host");
        assert_eq!(response[3] & 0x0F, 0, "RCODE=NoError");
        assert_eq!(response[7], 0, "ANCOUNT=0");

        // Query under default arcbox.local → None (forwarded), not answered.
        let query = build_test_query("something.arcbox.local");
        assert!(
            forwarder.try_resolve_locally_or_nodata(&query).is_none(),
            "old default domain should not be handled after domain change"
        );
    }

    #[test]
    fn instance_authority_precedes_local_records_and_external_forwarding() {
        use arcbox_dns::registry::InstanceAuthority;
        let forwarder = DnsForwarder::new(DnsConfig::default());
        let claims = arcbox_dns::claims::Claim::generated(
            "known.custom.local".parse().unwrap(),
            "known".into(),
            "test".into(),
        );
        forwarder
            .registry
            .write()
            .unwrap()
            .replace("known".into(), claims.into(), Some([10, 0, 2, 3].into()))
            .unwrap();
        for target in [
            InstanceTarget::Current,
            InstanceTarget::Other { port: 5354 },
            InstanceTarget::Unavailable,
        ] {
            forwarder
                .registry
                .write()
                .unwrap()
                .replace_instance_authorities(vec![InstanceAuthority {
                    root: "custom.local".parse().unwrap(),
                    target,
                }]);
            for qtype in [1, 28, 64, 65, 65_280] {
                let query = build_test_query_type("missing.custom.local", qtype);
                for nodata in [false, true] {
                    let query_parsed = DnsQuery::parse(&query).unwrap();
                    let response = forwarder.local_response(&query, &query_parsed, nodata);
                    if matches!(target, InstanceTarget::Other { .. }) {
                        assert!(response.is_none());
                        continue;
                    }
                    let expected = if target == InstanceTarget::Unavailable {
                        2
                    } else if nodata {
                        0
                    } else {
                        3
                    };
                    assert_eq!(response.unwrap()[3] & 15, expected);
                }
            }
            assert_eq!(
                forwarder.resolve_local("known.custom.local").is_some(),
                target == InstanceTarget::Current
            );
        }
    }

    #[test]
    fn test_resolve_fast_path_distinguishes_local_and_cached_hits() {
        let upstream = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53));
        let forwarder = DnsForwarder::new(DnsConfig::default().with_upstream(vec![upstream]));
        register(&forwarder, "app", IpAddr::V4(Ipv4Addr::new(10, 0, 2, 12)));

        let local_q = build_test_query("app.arcbox.local");
        assert!(matches!(
            forwarder.resolve_fast_path(&local_q),
            DnsFastPath::Immediate {
                from_cache: false,
                ..
            }
        ));

        let ext_q = build_test_query("fast.example.com");
        assert_eq!(
            forwarder.resolve_fast_path(&ext_q),
            DnsFastPath::ForwardUpstream {
                upstreams: vec![upstream],
            }
        );
        let ext_resp = build_test_response(&ext_q, Ipv4Addr::new(93, 184, 216, 34), 60);
        forwarder.record_upstream_response(&ext_q, &ext_resp);
        assert!(matches!(
            forwarder.resolve_fast_path(&ext_q),
            DnsFastPath::Immediate {
                from_cache: true,
                ..
            }
        ));
    }
}
