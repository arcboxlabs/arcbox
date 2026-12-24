//! The guest `dockerd` configuration.
//!
//! `/etc/docker/daemon.json` is the union of two sources. ArcBox owns the
//! keys the runtime depends on — container DNS and `host-gateway` through
//! the gateway, the bridge address pool the host routes to, direct
//! routing, the `nofile` ulimit, and the containerd image store — and
//! also seeds overridable defaults such as BuildKit's GC retention limit.
//! The operator supplies overrides (`registry-mirrors`, `insecure-registries`,
//! `builder`, or anything else dockerd accepts) through `[docker]` in the
//! host's `config.toml`, which the host renders into the shared data
//! directory before boot. Operator keys merge over overridable defaults,
//! while owned keys are dropped with a warning rather than honoured because
//! a wrong `bip` or `dns` would break container connectivity.

use std::collections::BTreeMap;
use std::path::Path;

use arcbox_constants::container_network::ContainerNetwork;
use arcbox_constants::paths::guest;
use serde_json::{Map, Value, json};

/// Target NOFILE limit for the guest VM, matching Docker Desktop / OrbStack.
/// Used by both the init-time rlimit raise and the `daemon.json` ulimit.
pub const NOFILE_LIMIT: u64 = 1_048_576;

/// Default BuildKit GC cache retention limit in `daemon.json`.
///
/// `/var/lib/docker/buildkit` is bind-mounted onto the small (~2 GiB) ext4
/// metadata volume while layer snapshots live on the Btrfs data volume.
/// Without an explicit budget, BuildKit derives its GC cap from `statfs` on
/// `/var/lib/docker/buildkit` (~1.86 GiB max used space, ~488 MiB cache-mount
/// cap) and immediately evicts multi-gigabyte builds. Kept out of
/// [`OWNED_KEYS`] so operators can override `"builder"` via `[docker.engine]`
/// in `config.toml`.
pub const DEFAULT_BUILDKIT_KEEP_STORAGE: &str = "20GB";

/// The guest's uplink gateway. The host datapath answers DNS on it and
/// splices TCP and UDP addressed to it into the Mac's loopback
/// (`splicetcp::egress::DefaultEgress`), which is why the host registers
/// `host.docker.internal` at this address.
const UPLINK_GATEWAY: &str = "10.0.2.1";

/// Keys ArcBox manages; an operator value for one is dropped.
///
/// `features` is owned as a whole: dockerd rejects a `features` map that is
/// also set on the command line, and `containerd-snapshotter` must stay
/// pinned (see [`owned_keys`]). `host-gateway-ip` is the legacy
/// single-address spelling of `host-gateway-ips`; dockerd refuses to start
/// when `daemon.json` names both, so an operator value for either is
/// dropped.
pub const OWNED_KEYS: &[&str] = &[
    "dns",
    "allow-direct-routing",
    "bip",
    "default-address-pools",
    "default-ulimits",
    "features",
    "host-gateway-ip",
    "host-gateway-ips",
];

/// Guest path of the host-rendered override file.
#[must_use]
pub fn overrides_path() -> String {
    format!(
        "{}/{}/{}",
        guest::MOUNT,
        guest::CONFIG,
        guest::DOCKER_ENGINE_CONFIG
    )
}

/// Reads the host's override file, if the host wrote one.
///
/// A missing file means no overrides. Unreadable or unparsable content is
/// an error the caller reports; it is not silently treated as empty, since
/// the operator wrote something and expects it applied.
pub fn read_overrides(path: &Path) -> Result<Map<String, Value>, String> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(format!("{} is not a JSON object", path.display())),
        Err(e) => Err(format!("parse {}: {e}", path.display())),
    }
}

/// The keys ArcBox manages, for `network`.
///
/// `containerd-snapshotter` stays explicitly `true` even though dockerd ≥ 29
/// defaults to the containerd image store: without the explicit flag, dockerd
/// falls back to the graphdriver whenever it finds prior graphdriver state on
/// the data volume (`graphdriver-prior`), which would silently flip a machine
/// with stale overlay2 remnants back to the legacy store. dockerd 29 logs a
/// benign "no longer needed" warning for it.
///
/// `host-gateway-ips` sends `--add-host <name>:host-gateway` to the Mac, as
/// Docker Desktop and OrbStack do. Unset, dockerd uses the default bridge's
/// gateway, which is the guest's own `docker0`: the entry reached the VM,
/// and because it lands in the container's `/etc/hosts` it also shadowed
/// the DNS answer for `host.docker.internal`.
fn owned_keys(network: ContainerNetwork) -> Map<String, Value> {
    let bridge = format!(
        "{}/{}",
        network.docker_bridge_gateway(),
        network.docker_bridge_prefix()
    );
    let Value::Object(map) = json!({
        "dns": [UPLINK_GATEWAY],
        "host-gateway-ips": [UPLINK_GATEWAY],
        "allow-direct-routing": true,
        "bip": bridge,
        "default-address-pools": [{
            "base": network.to_string(),
            "size": network.docker_network_prefix()
        }],
        "default-ulimits": {
            "nofile": { "Name": "nofile", "Soft": NOFILE_LIMIT, "Hard": NOFILE_LIMIT }
        },
        "features": {
            "containerd-snapshotter": true
        }
    }) else {
        unreachable!("json! object literal")
    };
    map
}

/// Overridable defaults seeded before operator overrides are merged.
fn overridable_defaults() -> Map<String, Value> {
    let Value::Object(map) = json!({
        "builder": {
            "gc": {
                "defaultKeepStorage": DEFAULT_BUILDKIT_KEEP_STORAGE,
                "enabled": true
            }
        }
    }) else {
        unreachable!("json! object literal")
    };
    map
}

/// Recursively merges an operator override into an overridable default value.
///
/// Deep-merging preserves sibling defaults — e.g. setting only
/// `builder.gc.defaultKeepStorage` keeps `builder.gc.enabled = true` (Go's
/// `BuilderGCConfig.Enabled` is a plain `bool` that would otherwise unmarshal
/// as `false` and disable GC), and setting `builder.entitlements` keeps
/// `builder.gc`. When the operator replaces the retention strategy via
/// `defaultReservedSpace` or an explicit `policy` without naming
/// `defaultKeepStorage`, the default `defaultKeepStorage` is cleared.
fn merge_override(target: &mut Value, override_value: Value) {
    match (target, override_value) {
        (Value::Object(target_map), Value::Object(override_map)) => {
            if (override_map.contains_key("defaultReservedSpace")
                || override_map.contains_key("policy"))
                && !override_map.contains_key("defaultKeepStorage")
            {
                target_map.remove("defaultKeepStorage");
            }
            for (key, value) in override_map {
                match target_map.get_mut(&key) {
                    Some(existing) => merge_override(existing, value),
                    None => {
                        target_map.insert(key, value);
                    }
                }
            }
        }
        (target_slot, value) => *target_slot = value,
    }
}

fn sort_object_keys(value: &mut Value) {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = std::mem::take(map).into_iter().collect();
            entries.sort_by(|(left, _), (right, _)| left.cmp(right));
            for (key, mut child) in entries {
                sort_object_keys(&mut child);
                map.insert(key, child);
            }
        }
        Value::Array(items) => {
            for item in items {
                sort_object_keys(item);
            }
        }
        _ => {}
    }
}

/// The rendered `daemon.json`, plus the operator keys that were refused.
#[derive(Debug)]
pub struct DaemonJson {
    /// The document to write.
    pub content: String,
    /// Operator keys dropped because ArcBox owns them.
    pub refused: Vec<String>,
}

/// Builds `daemon.json` from the managed keys, overridable defaults, and the
/// operator's overrides.
///
/// Keys are emitted in sorted order so the file is stable across boots and
/// diffs cleanly.
#[must_use]
pub fn render(network: ContainerNetwork, overrides: Map<String, Value>) -> DaemonJson {
    let mut merged: BTreeMap<String, Value> = overridable_defaults().into_iter().collect();
    merged.extend(owned_keys(network));

    let mut refused = Vec::new();
    for (key, value) in overrides {
        if OWNED_KEYS.contains(&key.as_str()) {
            refused.push(key);
        } else if let Some(existing) = merged.get_mut(&key) {
            merge_override(existing, value);
        } else {
            merged.insert(key, value);
        }
    }
    for value in merged.values_mut() {
        sort_object_keys(value);
    }
    let content = serde_json::to_string_pretty(&merged).expect("BTreeMap<String, Value> is JSON");
    DaemonJson { content, refused }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_daemon_json() -> Value {
        let rendered = render(ContainerNetwork::default(), Map::new());
        assert_eq!(rendered.refused, Vec::<String>::new());
        serde_json::from_str(&rendered.content).expect("valid JSON")
    }

    #[test]
    fn daemon_json_contains_nofile_ulimit() {
        let nofile = &default_daemon_json()["default-ulimits"]["nofile"];
        assert_eq!(nofile["Soft"], 1048576);
        assert_eq!(nofile["Hard"], 1048576);
        assert_eq!(nofile["Name"], "nofile");
    }

    #[test]
    fn daemon_json_contains_dns() {
        assert_eq!(default_daemon_json()["dns"][0], "10.0.2.1");
    }

    #[test]
    fn daemon_json_points_host_gateway_at_the_mac() {
        assert_eq!(
            default_daemon_json()["host-gateway-ips"],
            json!(["10.0.2.1"])
        );
    }

    #[test]
    fn operator_host_gateway_is_refused_in_either_spelling() {
        for (key, operator_value) in [
            ("host-gateway-ip", json!("192.0.2.1")),
            ("host-gateway-ips", json!(["192.0.2.1"])),
        ] {
            let overrides = Map::from_iter([(key.to_owned(), operator_value)]);
            let rendered = render(ContainerNetwork::default(), overrides);
            let value: Value = serde_json::from_str(&rendered.content).unwrap();

            assert_eq!(rendered.refused, vec![key]);
            assert_eq!(value["host-gateway-ips"], json!(["10.0.2.1"]), "{key}");
            // dockerd refuses to start when both spellings are present.
            assert!(value.get("host-gateway-ip").is_none(), "{key}");
        }
    }

    #[test]
    fn daemon_json_allows_direct_container_routing() {
        assert_eq!(default_daemon_json()["allow-direct-routing"], true);
    }

    #[test]
    fn daemon_json_preserves_the_production_docker_bridge() {
        let value = default_daemon_json();
        assert_eq!(value["bip"], "172.17.0.1/16");
        assert_eq!(value["default-address-pools"][0]["base"], "172.16.0.0/12");
        assert_eq!(value["default-address-pools"][0]["size"], 24);
    }

    #[test]
    fn daemon_json_enables_containerd_snapshotter() {
        assert_eq!(
            default_daemon_json()["features"]["containerd-snapshotter"],
            true
        );
    }

    #[test]
    fn daemon_json_sets_default_buildkit_gc_keep_storage() {
        let value = default_daemon_json();
        assert_eq!(value["builder"]["gc"]["enabled"], true);
        assert_eq!(
            value["builder"]["gc"]["defaultKeepStorage"],
            DEFAULT_BUILDKIT_KEEP_STORAGE
        );
        assert!(
            !OWNED_KEYS.contains(&"builder"),
            "builder must remain overridable by the operator"
        );
    }

    #[test]
    fn owned_and_overridable_default_key_sets_do_not_overlap() {
        for key in owned_keys(ContainerNetwork::default()).keys() {
            assert!(
                OWNED_KEYS.contains(&key.as_str()),
                "owned key {key} missing from OWNED_KEYS"
            );
        }
        for key in overridable_defaults().keys() {
            assert!(
                !OWNED_KEYS.contains(&key.as_str()),
                "overridable default {key} must not appear in OWNED_KEYS"
            );
        }
    }

    #[test]
    fn operator_can_override_builder_keep_storage_without_losing_enabled() {
        let Value::Object(overrides) = json!({
            "builder": {
                "gc": {
                    "defaultKeepStorage": "50GB"
                }
            }
        }) else {
            unreachable!()
        };

        let rendered = render(ContainerNetwork::default(), overrides);
        let value: Value = serde_json::from_str(&rendered.content).unwrap();

        assert_eq!(rendered.refused, Vec::<String>::new());
        assert_eq!(value["builder"]["gc"]["enabled"], true);
        assert_eq!(value["builder"]["gc"]["defaultKeepStorage"], "50GB");
    }

    #[test]
    fn operator_can_disable_builder_gc_or_replace_retention_strategy() {
        let Value::Object(disable_overrides) = json!({
            "builder": {
                "gc": {
                    "enabled": false
                }
            }
        }) else {
            unreachable!()
        };
        let disabled = render(ContainerNetwork::default(), disable_overrides);
        let disabled_val: Value = serde_json::from_str(&disabled.content).unwrap();
        assert_eq!(disabled.refused, Vec::<String>::new());
        assert_eq!(disabled_val["builder"]["gc"]["enabled"], false);

        let Value::Object(reserved_overrides) = json!({
            "builder": {
                "gc": {
                    "defaultReservedSpace": "40GB"
                }
            }
        }) else {
            unreachable!()
        };
        let reserved = render(ContainerNetwork::default(), reserved_overrides);
        let reserved_val: Value = serde_json::from_str(&reserved.content).unwrap();
        assert_eq!(reserved.refused, Vec::<String>::new());
        assert_eq!(reserved_val["builder"]["gc"]["enabled"], true);
        assert_eq!(
            reserved_val["builder"]["gc"]["defaultReservedSpace"],
            "40GB"
        );
        assert!(
            reserved_val["builder"]["gc"]
                .get("defaultKeepStorage")
                .is_none()
        );

        let Value::Object(policy_overrides) = json!({
            "builder": {
                "gc": {
                    "policy": [{ "keepStorage": "10GB", "all": true }]
                }
            }
        }) else {
            unreachable!()
        };
        let policy = render(ContainerNetwork::default(), policy_overrides);
        let policy_val: Value = serde_json::from_str(&policy.content).unwrap();
        assert_eq!(policy.refused, Vec::<String>::new());
        assert_eq!(policy_val["builder"]["gc"]["enabled"], true);
        assert_eq!(
            policy_val["builder"]["gc"]["policy"],
            json!([{ "all": true, "keepStorage": "10GB" }])
        );
        assert!(
            policy_val["builder"]["gc"]
                .get("defaultKeepStorage")
                .is_none()
        );
    }

    #[test]
    fn operator_builder_entitlements_preserve_default_gc_and_owned_keys_stay_protected() {
        let Value::Object(overrides) = json!({
            "builder": {
                "entitlements": {
                    "network-host": false
                }
            },
            "default-ulimits": {
                "nofile": { "Name": "nofile", "Soft": 1024, "Hard": 4096 }
            }
        }) else {
            unreachable!()
        };

        let rendered = render(ContainerNetwork::default(), overrides);
        let value: Value = serde_json::from_str(&rendered.content).unwrap();

        assert_eq!(rendered.refused, vec!["default-ulimits"]);
        assert_eq!(value["builder"]["entitlements"]["network-host"], false);
        assert_eq!(value["builder"]["gc"]["enabled"], true);
        assert_eq!(value["builder"]["gc"]["defaultKeepStorage"], "20GB");
        assert_eq!(value["default-ulimits"]["nofile"]["Soft"], NOFILE_LIMIT);
    }

    #[test]
    fn daemon_json_uses_the_selected_container_pool() {
        let network = ContainerNetwork::from_kernel_cmdline(
            "root=/dev/vda arcbox.container_network=10.80.0.0/20",
        )
        .unwrap();
        let value: Value = serde_json::from_str(&render(network, Map::new()).content).unwrap();

        assert_eq!(value["bip"], "10.80.1.1/24");
        assert_eq!(value["default-address-pools"][0]["base"], "10.80.0.0/20");
        assert_eq!(value["default-address-pools"][0]["size"], 24);
    }

    #[test]
    fn operator_keys_are_merged_and_owned_keys_refused() {
        let Value::Object(overrides) = json!({
            "registry-mirrors": ["https://mirror.example.com"],
            "insecure-registries": ["registry.corp:5000"],
            "max-concurrent-downloads": 6,
            "bip": "10.99.0.1/16",
            "features": { "containerd-snapshotter": false }
        }) else {
            unreachable!()
        };

        let rendered = render(ContainerNetwork::default(), overrides);
        let value: Value = serde_json::from_str(&rendered.content).unwrap();

        assert_eq!(
            value["registry-mirrors"],
            json!(["https://mirror.example.com"])
        );
        assert_eq!(value["insecure-registries"], json!(["registry.corp:5000"]));
        assert_eq!(value["max-concurrent-downloads"], 6);
        assert_eq!(value["bip"], "172.17.0.1/16", "owned keys win");
        assert_eq!(value["features"]["containerd-snapshotter"], true);
        assert_eq!(rendered.refused, vec!["bip", "features"]);
    }

    #[test]
    fn read_overrides_distinguishes_missing_from_broken() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("docker-engine.json");

        assert!(read_overrides(&path).unwrap().is_empty(), "missing → none");

        std::fs::write(&path, b"{ not json").unwrap();
        assert!(read_overrides(&path).is_err(), "broken → error, not empty");

        std::fs::write(&path, b"[1, 2]").unwrap();
        assert!(read_overrides(&path).is_err(), "non-object → error");

        std::fs::write(&path, br#"{"registry-mirrors": ["https://m"]}"#).unwrap();
        assert_eq!(read_overrides(&path).unwrap().len(), 1);
    }
}
