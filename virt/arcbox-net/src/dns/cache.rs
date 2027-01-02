use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use arcbox_dns::registry::Lookup;
use hickory_proto::op::{Message as DnsMessage, MessageType, ResponseCode};
use hickory_proto::rr::RData;

use super::{DnsClass, DnsForwarder, DnsQuery, DnsRecordType};

const DNS_HEADER_LEN: usize = 12;
const TYPE_OPT: u16 = 41;
/// Maximum number of cached DNS responses before LRU eviction.
const MAX_CACHE_ENTRIES: usize = 4096;
/// Ceiling on RFC 2308 negative (`NXDOMAIN` / `NODATA` with `SOA`) cache entries.
const NEGATIVE_CACHE_MAX_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct DnsCacheKey {
    name: String,
    qtype: DnsRecordType,
    qclass: DnsClass,
}

impl DnsCacheKey {
    pub(super) fn new(name: &str, qtype: DnsRecordType, qclass: DnsClass) -> Self {
        Self {
            name: normalize_dns_name(name),
            qtype,
            qclass,
        }
    }
}

/// DNS cache entry.
#[derive(Debug, Clone)]
pub(super) struct CacheEntry {
    /// Complete upstream response bytes with the original transaction ID.
    response: Vec<u8>,
    /// When the entry was cached.
    pub(super) cached_at: Instant,
    /// TTL from the response.
    pub(super) ttl: Duration,
    /// Monotonic access sequence for bounded LRU eviction.
    last_seq: u64,
}

impl CacheEntry {
    /// Checks if the entry is expired.
    fn is_expired(&self) -> bool {
        self.cached_at.elapsed() >= self.ttl
    }
}

/// Bounded LRU wire-response DNS cache.
#[derive(Debug, Default)]
pub(super) struct DnsCache {
    entries: HashMap<DnsCacheKey, CacheEntry>,
    next_seq: u64,
}

impl DnsCache {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn get(&self, key: &DnsCacheKey) -> Option<&CacheEntry> {
        self.entries.get(key)
    }

    #[cfg(test)]
    pub(super) fn get_mut(&mut self, key: &DnsCacheKey) -> Option<&mut CacheEntry> {
        self.entries.get_mut(key)
    }

    fn lookup(&mut self, key: &DnsCacheKey, query: &DnsQuery) -> Option<Vec<u8>> {
        self.entries.retain(|_, v| !v.is_expired());
        let seq = self.bump_seq();
        let entry = self.entries.get_mut(key)?;
        entry.last_seq = seq;

        let mut response = entry.response.clone();
        response[0..2].copy_from_slice(&query.raw_header[0..2]);
        rewrite_question(&mut response, &query.raw_question)?;
        rewrite_ttls(
            &mut response,
            entry
                .ttl
                .as_secs()
                .saturating_sub(entry.cached_at.elapsed().as_secs()),
        )?;
        Some(response)
    }

    fn insert(&mut self, key: DnsCacheKey, response: Vec<u8>, ttl: Duration) {
        self.entries.retain(|_, v| !v.is_expired());
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_CACHE_ENTRIES {
            if let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_seq)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest_key);
            }
        }
        let seq = self.bump_seq();
        self.entries.insert(
            key,
            CacheEntry {
                response,
                cached_at: Instant::now(),
                ttl,
                last_seq: seq,
            },
        );
    }

    fn bump_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }
}

impl DnsForwarder {
    /// Checks the cache for a query.
    pub(super) fn check_cache(&self, query: &DnsQuery) -> Option<Vec<u8>> {
        if self.is_local_domain(&query.name) {
            return None;
        }
        let key = DnsCacheKey::new(&query.name, query.qtype, query.qclass);
        self.cache
            .lock()
            .expect("dns cache lock poisoned")
            .lookup(&key, query)
    }

    /// Caches a validated upstream DNS response.
    ///
    /// The cache stores the complete wire response and rewrites transaction ID,
    /// question casing, and remaining record TTLs on hits. Hickory parses the
    /// response to enforce question matching, bailiwick/internal-domain safety,
    /// error rejection, and positive or RFC 2308 negative SOA TTL bounds.
    pub(super) fn cache_response(&self, query: &DnsQuery, response: &[u8]) {
        let Some(ttl) = self.cache_ttl_for_response(query, response) else {
            return;
        };

        let key = DnsCacheKey::new(&query.name, query.qtype, query.qclass);
        self.cache
            .lock()
            .expect("dns cache lock poisoned")
            .insert(key, response.to_vec(), ttl);
    }

    fn cache_ttl_for_response(&self, query: &DnsQuery, response: &[u8]) -> Option<Duration> {
        if self.config.cache_ttl.is_zero() || self.is_internal_or_authority_name(&query.name) {
            return None;
        }

        let message = DnsMessage::from_vec(response).ok()?;
        if message.metadata.message_type != MessageType::Response || message.metadata.truncation {
            return None;
        }

        // Question section must contain the exact single question we asked.
        if message.queries.len() != 1 {
            return None;
        }
        let echoed = &message.queries[0];
        let query_norm = normalize_dns_name(&query.name);
        if normalize_dns_name(&echoed.name.to_ascii()) != query_norm
            || DnsRecordType::from(u16::from(echoed.query_type)) != query.qtype
            || u16::from(echoed.query_class) != query.qclass as u16
        {
            return None;
        }

        match message.metadata.response_code {
            ResponseCode::NoError if !message.answers.is_empty() => {
                if !self.answers_are_in_bailiwick(&query_norm, &message.answers) {
                    return None;
                }
                let min_answer_ttl = message.answers.iter().map(|record| record.ttl).min()?;
                if min_answer_ttl == 0 {
                    return None;
                }
                Some(Duration::from_secs(u64::from(min_answer_ttl)).min(self.config.cache_ttl))
            }
            ResponseCode::NoError | ResponseCode::NXDomain => {
                // RFC 2308 negative caching: cache NXDOMAIN / NODATA only when
                // an in-bailiwick SOA record is present in the authority section.
                let min_neg_ttl = message
                    .authorities
                    .iter()
                    .filter_map(|record| {
                        let RData::SOA(soa) = &record.data else {
                            return None;
                        };
                        let zone = normalize_dns_name(&record.name.to_ascii());
                        if self.is_internal_or_authority_name(&zone)
                            || !is_zone_ancestor_or_equal(&zone, &query_norm)
                        {
                            return None;
                        }
                        Some(record.ttl.min(soa.minimum))
                    })
                    .min()?;
                if min_neg_ttl == 0 {
                    return None;
                }
                Some(
                    Duration::from_secs(u64::from(min_neg_ttl))
                        .min(NEGATIVE_CACHE_MAX_TTL)
                        .min(self.config.cache_ttl),
                )
            }
            _ => None,
        }
    }

    /// Rejects out-of-bailiwick or internal-domain answer records so a malicious
    /// upstream response cannot poison unrelated or `.local` names.
    fn answers_are_in_bailiwick(
        &self,
        query_norm: &str,
        answers: &[hickory_proto::rr::Record],
    ) -> bool {
        let mut allowed = HashSet::with_capacity(answers.len() + 1);
        allowed.insert(query_norm.to_owned());

        // Propagate CNAME targets reachable from `query_norm` (bounded passes so
        // valid CNAME chains in any wire order are accepted).
        let max_passes = answers.len().min(16);
        for _ in 0..max_passes {
            let mut grew = false;
            for record in answers {
                let owner = normalize_dns_name(&record.name.to_ascii());
                if allowed.contains(&owner)
                    && let RData::CNAME(cname) = &record.data
                {
                    let target = normalize_dns_name(&cname.0.to_ascii());
                    if self.is_internal_or_authority_name(&target) {
                        return false;
                    }
                    if allowed.insert(target) {
                        grew = true;
                    }
                }
            }
            if !grew {
                break;
            }
        }

        answers.iter().all(|record| {
            let owner = normalize_dns_name(&record.name.to_ascii());
            !self.is_internal_or_authority_name(&owner) && allowed.contains(&owner)
        })
    }

    /// True if `name` falls under the configured `local_domain` (e.g. `arcbox.local`).
    fn is_local_domain(&self, name: &str) -> bool {
        let norm = normalize_dns_name(name);
        if norm.is_empty() {
            return false;
        }
        if let Some(ref domain) = self.config.local_domain {
            let domain_norm = normalize_dns_name(domain);
            if !domain_norm.is_empty() && is_zone_ancestor_or_equal(&domain_norm, &norm) {
                return true;
            }
        }
        false
    }

    /// True if `name` belongs to the configured `local_domain` or a registered
    /// local/instance/reserved authority in [`Registry`].
    fn is_internal_or_authority_name(&self, name: &str) -> bool {
        if self.is_local_domain(name) {
            return true;
        }
        let norm = normalize_dns_name(name);
        if norm.is_empty() {
            return false;
        }
        let registry = self.registry.read().expect("DNS registry lock poisoned");
        !matches!(
            self.lookup(&registry, &norm),
            Lookup::Unmatched | Lookup::Delegated(_)
        )
    }
}

fn normalize_dns_name(name: &str) -> String {
    name.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn is_zone_ancestor_or_equal(zone: &str, name: &str) -> bool {
    if zone.is_empty() {
        return true;
    }
    name == zone
        || (name.len() > zone.len()
            && name.ends_with(zone)
            && name.as_bytes()[name.len() - zone.len() - 1] == b'.')
}

fn rewrite_question(response: &mut [u8], raw_question: &[u8]) -> Option<()> {
    let question_end = skip_questions(response, DNS_HEADER_LEN, 1)?;
    if question_end != DNS_HEADER_LEN + raw_question.len() {
        return None;
    }
    response[DNS_HEADER_LEN..question_end].copy_from_slice(raw_question);
    Some(())
}

fn rewrite_ttls(response: &mut [u8], remaining_ttl_secs: u64) -> Option<()> {
    let qdcount = read_count(response, 4)?;
    let ancount = read_count(response, 6)?;
    let nscount = read_count(response, 8)?;
    let arcount = read_count(response, 10)?;

    let mut offset = skip_questions(response, DNS_HEADER_LEN, qdcount)?;
    let remaining_secs = remaining_ttl_secs.min(u64::from(u32::MAX)) as u32;
    let total_records = u32::from(ancount) + u32::from(nscount) + u32::from(arcount);
    for _ in 0..total_records {
        offset = rewrite_record_ttl(response, offset, remaining_secs)?;
    }
    Some(())
}

fn read_count(response: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_be_bytes([
        *response.get(offset)?,
        *response.get(offset + 1)?,
    ]))
}

fn skip_questions(response: &[u8], mut offset: usize, count: u16) -> Option<usize> {
    for _ in 0..count {
        offset = skip_name(response, offset)?;
        offset = offset.checked_add(4)?;
        if offset > response.len() {
            return None;
        }
    }
    Some(offset)
}

fn skip_name(response: &[u8], mut offset: usize) -> Option<usize> {
    loop {
        let len = *response.get(offset)?;
        if len & 0xC0 == 0xC0 {
            return offset.checked_add(2).filter(|end| *end <= response.len());
        }
        if len & 0xC0 != 0 {
            return None;
        }
        offset = offset.checked_add(1)?;
        if len == 0 {
            return Some(offset);
        }
        offset = offset.checked_add(usize::from(len))?;
        if offset > response.len() {
            return None;
        }
    }
}

fn rewrite_record_ttl(response: &mut [u8], offset: usize, remaining_secs: u32) -> Option<usize> {
    let record_header = skip_name(response, offset)?;
    let record_type = u16::from_be_bytes([
        *response.get(record_header)?,
        *response.get(record_header + 1)?,
    ]);
    let ttl_offset = record_header.checked_add(4)?;
    let rdlength_offset = record_header.checked_add(8)?;
    let rdlength = u16::from_be_bytes([
        *response.get(rdlength_offset)?,
        *response.get(rdlength_offset + 1)?,
    ]);
    let rdata_offset = record_header.checked_add(10)?;
    let next_record = rdata_offset.checked_add(usize::from(rdlength))?;
    if next_record > response.len() {
        return None;
    }

    if record_type != TYPE_OPT {
        let original_ttl = u32::from_be_bytes([
            *response.get(ttl_offset)?,
            *response.get(ttl_offset + 1)?,
            *response.get(ttl_offset + 2)?,
            *response.get(ttl_offset + 3)?,
        ]);
        let ttl = original_ttl.min(remaining_secs);
        response[ttl_offset..ttl_offset + 4].copy_from_slice(&ttl.to_be_bytes());
    }

    Some(next_record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_ttls_rejects_record_count_sum_above_u16_max() {
        let mut response = vec![0; DNS_HEADER_LEN];
        response[4..6].copy_from_slice(&1u16.to_be_bytes());
        response[6..8].copy_from_slice(&1u16.to_be_bytes());
        response[8..10].copy_from_slice(&u16::MAX.to_be_bytes());

        response.push(0);
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&1u16.to_be_bytes());

        response.extend_from_slice(&0xC00Cu16.to_be_bytes());
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&1u16.to_be_bytes());
        response.extend_from_slice(&60u32.to_be_bytes());
        response.extend_from_slice(&4u16.to_be_bytes());
        response.extend_from_slice(&[192, 0, 2, 1]);

        assert!(rewrite_ttls(&mut response, 30).is_none());
    }

    #[test]
    fn negative_soa_is_cached_while_errors_truncation_and_poisoned_records_are_rejected() {
        use hickory_proto::op::{OpCode, Query};
        use hickory_proto::rr::rdata::{A, CNAME, SOA};
        use hickory_proto::rr::{Name, Record, RecordType};
        use std::net::Ipv4Addr;

        let forwarder = DnsForwarder::new(crate::dns::DnsConfig::default());
        let name = |s: &str| Name::from_ascii(s).unwrap();
        let a_rec = |owner: &str, ttl: u32, ip: Ipv4Addr| {
            Record::from_rdata(name(owner), ttl, RData::A(A(ip)))
        };
        let cname_rec = |owner: &str, ttl: u32, target: &str| {
            Record::from_rdata(name(owner), ttl, RData::CNAME(CNAME(name(target))))
        };
        let mk_query = |domain: &str| {
            let mut msg = DnsMessage::new(0x2222, MessageType::Query, OpCode::Query);
            msg.queries.push(Query::query(name(domain), RecordType::A));
            let bytes = msg.to_vec().unwrap();
            let mut resp = DnsMessage::from_vec(&bytes).unwrap();
            resp.metadata.message_type = MessageType::Response;
            (
                bytes,
                DnsQuery::parse(&msg.to_vec().unwrap()).unwrap(),
                resp,
            )
        };

        // 1. Valid RFC 2308 NXDOMAIN with in-bailiwick SOA is cached with min(soa_ttl, minimum).
        let (_, parsed_nx, mut nx_msg) = mk_query("missing.example.com.");
        nx_msg.metadata.response_code = ResponseCode::NXDomain;
        let soa = SOA::new(
            name("ns1.example.com."),
            name("hm.example.com."),
            1,
            3600,
            600,
            86400,
            25,
        );
        nx_msg.authorities.push(Record::from_rdata(
            name("example.com."),
            45,
            RData::SOA(soa),
        ));
        forwarder.cache_response(&parsed_nx, &nx_msg.to_vec().unwrap());
        let key_nx = DnsCacheKey::new(&parsed_nx.name, parsed_nx.qtype, parsed_nx.qclass);
        assert_eq!(
            forwarder.cache.lock().unwrap().get(&key_nx).unwrap().ttl,
            Duration::from_secs(25)
        );
        assert!(forwarder.check_cache(&parsed_nx).is_some());

        // 2. SERVFAIL, truncated, out-of-bailiwick, and CNAME-to-local responses are rejected.
        let (_, parsed_ok, base_resp) = mk_query("alias.example.com.");
        let mut servfail = base_resp.clone();
        servfail.metadata.response_code = ResponseCode::ServFail;
        servfail
            .answers
            .push(a_rec("alias.example.com.", 60, Ipv4Addr::new(1, 2, 3, 4)));
        forwarder.cache_response(&parsed_ok, &servfail.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_ok).is_none());

        let mut truncated = servfail;
        truncated.metadata.response_code = ResponseCode::NoError;
        truncated.metadata.truncation = true;
        forwarder.cache_response(&parsed_ok, &truncated.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_ok).is_none());

        let mut poisoned = base_resp.clone();
        poisoned
            .answers
            .push(a_rec("alias.example.com.", 60, Ipv4Addr::new(1, 2, 3, 4)));
        poisoned
            .answers
            .push(a_rec("bank.com.", 60, Ipv4Addr::new(6, 6, 6, 6)));
        forwarder.cache_response(&parsed_ok, &poisoned.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_ok).is_none());

        let mut cname_local = base_resp.clone();
        cname_local
            .answers
            .push(cname_rec("alias.example.com.", 60, "api.arcbox.local."));
        forwarder.cache_response(&parsed_ok, &cname_local.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_ok).is_none());

        // 3. Valid external CNAME chain IS cached; direct local_domain query is NOT cached.
        let mut valid_cname = base_resp;
        valid_cname
            .answers
            .push(cname_rec("alias.example.com.", 60, "cdn.example.net."));
        valid_cname.answers.push(a_rec(
            "cdn.example.net.",
            40,
            Ipv4Addr::new(93, 184, 216, 34),
        ));
        forwarder.cache_response(&parsed_ok, &valid_cname.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_ok).is_some());

        let (_, parsed_local, mut local_ans) = mk_query("svc.arcbox.local.");
        local_ans
            .answers
            .push(a_rec("svc.arcbox.local.", 60, Ipv4Addr::new(10, 0, 2, 5)));
        forwarder.cache_response(&parsed_local, &local_ans.to_vec().unwrap());
        assert!(forwarder.check_cache(&parsed_local).is_none());
    }
}
