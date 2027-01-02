//! Idle-accounting classification of proxied Docker API requests.
//!
//! The System VM's idle tracking treats proxied Docker traffic as activity:
//! each request resets the idle clock and holds an [`super::ActivityLease`]
//! for the response's lifetime. That is right for operations that *use* the
//! VM, but wrong for read-only observation calls that merely *watch* or
//! *poll* it — the ArcBox desktop UI keeps a `GET /events` subscription open
//! for its entire lifetime (2026-07-15 follow-up to the idle-balloon
//! incident), and IDE/status-bar tools routinely poll `docker ps`, `/_ping`,
//! `/version`, `/info`, and inspect endpoints faster than the 5-minute idle
//! timeout, preventing the System VM from ever entering `Idle` (and therefore
//! starving idle disk trim and idle memory reclaim).

use axum::http::{Method, Uri};

/// How a proxied Docker API request counts toward System VM idle tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityClass {
    /// Uses the VM: resets the idle clock and holds the VM out of idle for
    /// the response's full lifetime (mutations, pulls, builds, exec, heavy
    /// bulk reads such as export/archive/image-get/df, one-shot logs).
    Active,
    /// Watches or polls the VM: unbounded read-only streams (`/events`, log
    /// follow, streaming stats) and lightweight read-only metadata queries
    /// (`/_ping`, `/version`, `/info`, list/inspect/top/one-shot stats).
    /// Records no activity and takes no lease — background idle reclaim is
    /// transparent to readers, so observers lose nothing when the VM idles
    /// underneath them.
    PassiveObservation,
}

/// Classifies a request by method and path (version prefix already stripped
/// by the router middleware — see `api::strip_api_version_prefix`).
///
/// Unbounded observation streams and lightweight read-only metadata queries
/// are passive so desktop UIs, IDEs, and health pollers do not starve the
/// idle timer. Heavy read-only bulk transfers (`/export`, `/archive`,
/// `/images/*/get`, `/system/df`, one-shot `/logs`) and all mutating methods
/// stay active.
pub fn classify(method: &Method, uri: &Uri) -> ActivityClass {
    let path = uri.path();
    if method == Method::HEAD {
        return if path == "/_ping" {
            ActivityClass::PassiveObservation
        } else {
            ActivityClass::Active
        };
    }
    if method != Method::GET {
        return ActivityClass::Active;
    }

    if matches!(
        path,
        "/_ping"
            | "/version"
            | "/info"
            | "/events"
            | "/containers/json"
            | "/images/json"
            | "/volumes"
            | "/networks"
    ) {
        return ActivityClass::PassiveObservation;
    }

    // Image inspect paths can contain `/` inside the image reference
    // (e.g. `/images/library/alpine/json` or `/images/ghcr.io/org/app:v1/json`).
    if path
        .strip_prefix("/images/")
        .and_then(|rest| rest.strip_suffix("/json"))
        .is_some_and(|name| !name.is_empty() && !name.starts_with('/') && !name.ends_with('/'))
    {
        return ActivityClass::PassiveObservation;
    }

    let query = uri.query().unwrap_or("");
    let mut segments = path.trim_start_matches('/').split('/');
    match (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) {
        (Some("containers"), Some(id), Some(op), None) if !id.is_empty() => {
            let passive = match op {
                "json" | "top" | "stats" => true,
                "logs" => query_flag(query, "follow", false),
                _ => false,
            };
            if passive {
                return ActivityClass::PassiveObservation;
            }
        }
        (Some("volumes" | "networks"), Some(id), None, None) if !id.is_empty() => {
            return ActivityClass::PassiveObservation;
        }
        _ => {}
    }

    ActivityClass::Active
}

/// Reads a boolean query parameter with dockerd's semantics
/// (`httputils.BoolValue`): missing → `default`; present with a value in
/// {"", "0", "no", "false", "none"} (case-insensitive) → false; anything
/// else → true. Values are compared literally — Docker clients never
/// percent-encode these flags.
fn query_flag(query: &str, key: &str, default: bool) -> bool {
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == key {
            let v = v.to_ascii_lowercase();
            return !matches!(v.as_str(), "" | "0" | "no" | "false" | "none");
        }
    }
    default
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(method: Method, uri: &str) -> ActivityClass {
        classify(&method, &uri.parse::<Uri>().unwrap())
    }

    #[test]
    fn events_subscription_is_passive() {
        assert_eq!(
            class(Method::GET, "/events"),
            ActivityClass::PassiveObservation
        );
        assert_eq!(
            class(Method::GET, "/events?since=123&filters=%7B%7D"),
            ActivityClass::PassiveObservation
        );
    }

    #[test]
    fn non_get_methods_are_active_except_head_ping() {
        assert_eq!(
            class(Method::HEAD, "/_ping"),
            ActivityClass::PassiveObservation
        );
        assert_eq!(
            class(Method::HEAD, "/containers/abc/archive?path=/etc"),
            ActivityClass::Active
        );
        assert_eq!(class(Method::HEAD, "/version"), ActivityClass::Active);
        assert_eq!(class(Method::POST, "/events"), ActivityClass::Active);
        assert_eq!(
            class(Method::POST, "/containers/abc/logs?follow=1"),
            ActivityClass::Active
        );
        assert_eq!(
            class(Method::POST, "/containers/create"),
            ActivityClass::Active
        );
        assert_eq!(
            class(Method::DELETE, "/containers/abc"),
            ActivityClass::Active
        );
        assert_eq!(
            class(Method::PUT, "/containers/abc/archive?path=/tmp"),
            ActivityClass::Active
        );
    }

    #[test]
    fn log_follow_is_passive_one_shot_logs_are_active() {
        for uri in [
            "/containers/abc/logs?follow=1&stdout=1",
            "/containers/abc/logs?follow=true",
            "/containers/abc/logs?follow=TRUE",
        ] {
            assert_eq!(class(Method::GET, uri), ActivityClass::PassiveObservation);
        }
        for uri in [
            "/containers/abc/logs?stdout=1",
            "/containers/abc/logs?follow=0",
            "/containers/abc/logs?follow=false",
            "/containers/abc/logs?follow=",
        ] {
            assert_eq!(class(Method::GET, uri), ActivityClass::Active);
        }
    }

    #[test]
    fn stats_queries_are_passive_streaming_and_one_shot() {
        for uri in [
            "/containers/abc/stats",
            "/containers/abc/stats?stream=1",
            "/containers/abc/stats?stream=true",
            "/containers/abc/stats?stream=0",
            "/containers/abc/stats?stream=false&one-shot=true",
            "/containers/abc/stats?stream=",
        ] {
            assert_eq!(
                class(Method::GET, uri),
                ActivityClass::PassiveObservation,
                "{uri}"
            );
        }
    }

    #[test]
    fn lightweight_read_only_metadata_queries_are_passive() {
        for uri in [
            "/_ping",
            "/version",
            "/info",
            "/containers/json",
            "/containers/json?all=true",
            "/containers/abc/json",
            "/containers/abc/top",
            "/images/json",
            "/images/alpine/json",
            "/images/library/alpine/json",
            "/images/ghcr.io/org/app:v1/json",
            "/volumes",
            "/volumes/my-vol",
            "/networks",
            "/networks/bridge",
        ] {
            assert_eq!(
                class(Method::GET, uri),
                ActivityClass::PassiveObservation,
                "{uri}"
            );
        }
    }

    #[test]
    fn heavy_reads_and_unknown_or_malformed_paths_stay_active() {
        for uri in [
            "/containers/abc/export",
            "/containers/abc/archive?path=/var",
            "/containers/abc/nested/logs?follow=1",
            "/containers//json",
            "/images/alpine/get",
            "/images/get?names=alpine",
            "/images//json",
            "/images/a/b//json",
            "/volumes/",
            "/volumes/my-vol/extra",
            "/networks/",
            "/networks/bridge/extra",
            "/system/df",
        ] {
            assert_eq!(class(Method::GET, uri), ActivityClass::Active, "{uri}");
        }
    }
}
