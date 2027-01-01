//! Bounded per-container CA injection state cache (`P-01`).
//!
//! Eliminates redundant `ca_injection::reconcile` passes between
//! `POST /containers/create` (`after_create`) and `POST /containers/{id}/start`
//! while ensuring CA certificate rotations, System VM restarts, and container
//! removals never serve stale fingerprints or leak memory.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};

/// Maximum number of container CA entries retained concurrently.
const DEFAULT_CA_CACHE_CAPACITY: usize = 4096;

/// Cached CA reconciliation outcome for a specific container ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaCacheEntry {
    /// Container explicitly opted out via `dev.arcbox.add-ca-certificates=false`.
    OptedOut,
    /// Container system trust bundles were reconciled to `fingerprint`.
    Injected {
        fingerprint: String,
        warnings: Vec<String>,
    },
}

struct Inner {
    capacity: usize,
    vm_generation: u64,
    entries: HashMap<String, CaCacheEntry>,
    lru_order: VecDeque<String>,
}

/// Thread-safe bounded LRU cache mapping canonical container IDs to [`CaCacheEntry`].
pub struct CaInjectionCache {
    inner: Mutex<Inner>,
}

impl Default for CaInjectionCache {
    fn default() -> Self {
        Self::new()
    }
}

impl CaInjectionCache {
    /// Creates a cache with [`DEFAULT_CA_CACHE_CAPACITY`].
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::with_capacity(DEFAULT_CA_CACHE_CAPACITY)
    }

    /// Creates a cache bounded to at most `capacity` container entries.
    #[must_use]
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                capacity: capacity.max(1),
                vm_generation: 0,
                entries: HashMap::new(),
                lru_order: VecDeque::new(),
            }),
        }
    }

    /// Looks up `container_id` under `vm_generation`, refreshing its LRU position.
    pub(crate) fn lookup(&self, vm_generation: u64, container_id: &str) -> Option<CaCacheEntry> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sync_generation(vm_generation);
        let entry = inner.entries.get(container_id)?.clone();
        inner.touch(container_id);
        Some(entry)
    }

    /// Records that `container_id` permanently opted out of CA injection.
    pub(crate) fn record_opted_out(&self, vm_generation: u64, container_id: &str) {
        self.insert(vm_generation, container_id, CaCacheEntry::OptedOut);
    }

    /// Records that `container_id` has `fingerprint` installed in its trust bundles.
    pub(crate) fn record_injected(
        &self,
        vm_generation: u64,
        container_id: &str,
        fingerprint: String,
        warnings: Vec<String>,
    ) {
        self.insert(
            vm_generation,
            container_id,
            CaCacheEntry::Injected {
                fingerprint,
                warnings,
            },
        );
    }

    /// Evicts `container_id` when a container is removed.
    pub(crate) fn remove(&self, container_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if inner.entries.remove(container_id).is_some() {
            inner.lru_order.retain(|id| id != container_id);
        }
    }

    /// Drops an `Injected` entry for `container_id` (keeping an `OptedOut`
    /// one) once a start or restart has consumed or superseded it.
    pub(crate) fn forget_injected(&self, container_id: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(
            inner.entries.get(container_id),
            Some(CaCacheEntry::Injected { .. })
        ) {
            inner.entries.remove(container_id);
            inner.lru_order.retain(|id| id != container_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    fn insert(&self, vm_generation: u64, container_id: &str, entry: CaCacheEntry) {
        if container_id.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.sync_generation(vm_generation);
        if inner.entries.contains_key(container_id) {
            inner.entries.insert(container_id.to_owned(), entry);
            inner.touch(container_id);
            return;
        }
        while inner.entries.len() >= inner.capacity {
            let Some(oldest) = inner.lru_order.pop_front() else {
                inner.entries.clear();
                break;
            };
            inner.entries.remove(&oldest);
        }
        inner.entries.insert(container_id.to_owned(), entry);
        inner.lru_order.push_back(container_id.to_owned());
    }
}

impl Inner {
    fn sync_generation(&mut self, vm_generation: u64) {
        if vm_generation > self.vm_generation {
            self.vm_generation = vm_generation;
            self.entries.clear();
            self.lru_order.clear();
        }
    }

    fn touch(&mut self, container_id: &str) {
        if self
            .lru_order
            .back()
            .is_some_and(|back| back == container_id)
        {
            return;
        }
        self.lru_order.retain(|id| id != container_id);
        self.lru_order.push_back(container_id.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_cache_evicts_lru_and_resets_on_vm_generation_advance() {
        let cache = CaInjectionCache::with_capacity(2);
        cache.record_injected(1, "c1", "fp-1".into(), Vec::new());
        cache.record_opted_out(1, "c2");
        assert_eq!(cache.len(), 2);

        // Touch `c1` so `c2` becomes the least-recently-used entry.
        assert_eq!(
            cache.lookup(1, "c1"),
            Some(CaCacheEntry::Injected {
                fingerprint: "fp-1".into(),
                warnings: Vec::new(),
            })
        );
        cache.record_injected(1, "c3", "fp-3".into(), vec!["warn".into()]);
        assert_eq!(cache.len(), 2);
        assert!(cache.lookup(1, "c2").is_none());
        assert!(cache.lookup(1, "c1").is_some());
        assert!(cache.lookup(1, "c3").is_some());

        cache.remove("c1");
        assert_eq!(cache.len(), 1);
        assert!(cache.lookup(1, "c1").is_none());

        // `forget_injected` drops injected entries but keeps opt-outs.
        cache.record_opted_out(1, "c4");
        cache.forget_injected("c4");
        assert_eq!(cache.lookup(1, "c4"), Some(CaCacheEntry::OptedOut));
        cache.forget_injected("c3");
        assert!(cache.lookup(1, "c3").is_none());
        cache.record_injected(1, "c3", "fp-3".into(), Vec::new());

        // Advancing VM restart generation drops stale entries from old guests.
        assert!(cache.lookup(2, "c3").is_none());
        assert_eq!(cache.len(), 0);
    }
}
