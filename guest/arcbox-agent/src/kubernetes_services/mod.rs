//! The cluster's LoadBalancer Services, reduced and watched in-process (P-05④).
//!
//! Parses `GET /api/v1/services` snapshots and applies incremental
//! `?watch=true` stream events (`ADDED`, `MODIFIED`, `DELETED`, `BOOKMARK`,
//! and `ERROR` / `410 Gone` relist triggers) without spawning `k3s kubectl`.

pub mod kubeconfig;
#[cfg(test)]
mod watch_tests;
pub mod watcher;

use std::collections::BTreeMap;

use arcbox_connect::v1::{KubernetesLoadBalancer, KubernetesServicePort};
use serde::Deserialize;

#[derive(Deserialize)]
struct ServiceList {
    #[serde(default)]
    metadata: ListMetadata,
    #[serde(default)]
    items: Vec<Service>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ListMetadata {
    #[serde(default)]
    resource_version: String,
}

#[derive(Deserialize)]
struct Service {
    metadata: Metadata,
    #[serde(default)]
    spec: Spec,
    #[serde(default)]
    status: Status,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    resource_version: String,
}

#[derive(Deserialize, Default)]
struct Spec {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    ports: Vec<Port>,
}

#[derive(Deserialize)]
struct Port {
    #[serde(default)]
    protocol: String,
    port: u16,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Status {
    #[serde(default)]
    load_balancer: LoadBalancerStatus,
}

#[derive(Deserialize, Default)]
struct LoadBalancerStatus {
    #[serde(default)]
    ingress: Vec<Ingress>,
}

#[derive(Deserialize)]
struct Ingress {
    ip: Option<String>,
    hostname: Option<String>,
}

#[derive(Deserialize)]
struct WatchEvent {
    #[serde(rename = "type")]
    kind: String,
    object: serde_json::Value,
}

fn to_load_balancer(service: Service) -> Option<((String, String), KubernetesLoadBalancer)> {
    if service.spec.kind != "LoadBalancer" {
        return None;
    }
    let key = (
        service.metadata.namespace.clone(),
        service.metadata.name.clone(),
    );
    let lb = KubernetesLoadBalancer {
        namespace: service.metadata.namespace,
        name: service.metadata.name,
        ports: service
            .spec
            .ports
            .into_iter()
            .map(|port| KubernetesServicePort {
                protocol: port.protocol,
                port: u32::from(port.port),
                ..Default::default()
            })
            .collect(),
        ingress: service
            .status
            .load_balancer
            .ingress
            .into_iter()
            .filter_map(|ingress| ingress.ip.or(ingress.hostname))
            .collect(),
        ..Default::default()
    };
    Some((key, lb))
}

/// Outcome of applying a single `?watch=true` JSON event line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchOutcome {
    /// LoadBalancer snapshot changed.
    Changed,
    /// Resource version advanced without changing LoadBalancer Services.
    Unchanged,
    /// Watch `resourceVersion` expired (`ERROR` / `410 Gone`); relist required.
    RelistRequired,
}

/// In-memory `LoadBalancer` Service state maintained across a Kubernetes watch.
#[derive(Debug, Clone, Default)]
pub struct ServiceWatchState {
    resource_version: String,
    services: BTreeMap<(String, String), KubernetesLoadBalancer>,
}

impl ServiceWatchState {
    /// Initializes watch state from a raw `GET /api/v1/services` JSON response.
    pub fn from_service_list(service_list: &[u8]) -> serde_json::Result<Self> {
        let list: ServiceList = serde_json::from_slice(service_list)?;
        let services = list
            .items
            .into_iter()
            .filter_map(to_load_balancer)
            .collect();
        Ok(Self {
            resource_version: list.metadata.resource_version,
            services,
        })
    }

    /// Current Kubernetes `resourceVersion` cursor for `?watch=true`.
    #[must_use]
    pub fn resource_version(&self) -> &str {
        &self.resource_version
    }

    /// Ordered snapshot of all current `LoadBalancer` Services.
    #[must_use]
    pub fn snapshot(&self) -> Vec<KubernetesLoadBalancer> {
        self.services.values().cloned().collect()
    }

    /// Applies one newline-delimited JSON event from `/api/v1/services?watch=true`.
    pub fn apply_watch_event(&mut self, line: &[u8]) -> serde_json::Result<WatchOutcome> {
        let event: WatchEvent = serde_json::from_slice(line)?;
        match event.kind.as_str() {
            "ERROR" => Ok(WatchOutcome::RelistRequired),
            "BOOKMARK" => {
                if let Some(rv) = event
                    .object
                    .pointer("/metadata/resourceVersion")
                    .and_then(serde_json::Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    rv.clone_into(&mut self.resource_version);
                }
                Ok(WatchOutcome::Unchanged)
            }
            "ADDED" | "MODIFIED" => {
                let svc: Service = serde_json::from_value(event.object)?;
                if !svc.metadata.resource_version.is_empty() {
                    self.resource_version
                        .clone_from(&svc.metadata.resource_version);
                }
                let key = (svc.metadata.namespace.clone(), svc.metadata.name.clone());
                let changed = match to_load_balancer(svc) {
                    Some((k, lb)) => {
                        self.services.insert(k, lb).as_ref() != Some(&self.services[&key])
                    }
                    None => self.services.remove(&key).is_some(),
                };
                Ok(if changed {
                    WatchOutcome::Changed
                } else {
                    WatchOutcome::Unchanged
                })
            }
            "DELETED" => {
                let svc: Service = serde_json::from_value(event.object)?;
                if !svc.metadata.resource_version.is_empty() {
                    self.resource_version
                        .clone_from(&svc.metadata.resource_version);
                }
                let key = (svc.metadata.namespace, svc.metadata.name);
                Ok(if self.services.remove(&key).is_some() {
                    WatchOutcome::Changed
                } else {
                    WatchOutcome::Unchanged
                })
            }
            _ => Ok(WatchOutcome::Unchanged),
        }
    }
}

/// The Services of type LoadBalancer in a `ServiceList`, ordered by
/// namespace and name.
pub fn load_balancers(service_list: &[u8]) -> serde_json::Result<Vec<KubernetesLoadBalancer>> {
    Ok(ServiceWatchState::from_service_list(service_list)?.snapshot())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real k3s v1.36 `GET /api/v1/services`.
    const SERVICE_LIST: &str = r#"{
      "kind": "ServiceList",
      "apiVersion": "v1",
      "metadata": {"resourceVersion": "596"},
      "items": [
        {
          "metadata": {"name": "web", "namespace": "default"},
          "spec": {
            "type": "LoadBalancer",
            "ports": [
              {"name": "http", "protocol": "TCP", "port": 18080, "targetPort": 80, "nodePort": 30455},
              {"name": "dns", "protocol": "UDP", "port": 53, "targetPort": 53, "nodePort": 31053}
            ]
          },
          "status": {"loadBalancer": {"ingress": [{"ip": "10.0.2.2", "ipMode": "VIP"}]}}
        },
        {
          "metadata": {"name": "kubernetes", "namespace": "default"},
          "spec": {"type": "ClusterIP", "ports": [{"protocol": "TCP", "port": 443, "targetPort": 6443}]},
          "status": {"loadBalancer": {}}
        },
        {
          "metadata": {"name": "api", "namespace": "apps"},
          "spec": {"type": "LoadBalancer", "ports": [{"protocol": "TCP", "port": 80, "targetPort": 8080}]},
          "status": {"loadBalancer": {}}
        },
        {
          "metadata": {"name": "external", "namespace": "apps"},
          "spec": {"type": "ExternalName", "externalName": "example.com"},
          "status": {"loadBalancer": {}}
        }
      ]
    }"#;

    fn port(protocol: &str, port: u32) -> KubernetesServicePort {
        KubernetesServicePort {
            protocol: protocol.to_owned(),
            port,
            ..Default::default()
        }
    }

    #[test]
    fn keeps_only_load_balancers_with_their_ports_and_ingress() {
        let got = load_balancers(SERVICE_LIST.as_bytes()).unwrap();
        assert_eq!(
            got,
            vec![
                KubernetesLoadBalancer {
                    namespace: "apps".into(),
                    name: "api".into(),
                    ports: vec![port("TCP", 80)],
                    ingress: Vec::new(),
                    ..Default::default()
                },
                KubernetesLoadBalancer {
                    namespace: "default".into(),
                    name: "web".into(),
                    ports: vec![port("TCP", 18080), port("UDP", 53)],
                    ingress: vec!["10.0.2.2".into()],
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn a_hostname_ingress_counts_as_published() {
        let list = r#"{"items": [{
          "metadata": {"name": "web", "namespace": "default"},
          "spec": {"type": "LoadBalancer", "ports": [{"protocol": "TCP", "port": 80}]},
          "status": {"loadBalancer": {"ingress": [{"hostname": "lb.example"}]}}
        }]}"#;
        let got = load_balancers(list.as_bytes()).unwrap();
        assert_eq!(got[0].ingress, vec!["lb.example".to_owned()]);
    }
}
