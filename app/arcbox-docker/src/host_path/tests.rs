use super::*;
use std::path::PathBuf;

fn test_policy() -> MountPolicy {
    MountPolicy::new(
        PathBuf::from("/Users/me/.arcbox"),
        Some(PathBuf::from("/Users/me")),
    )
}

#[test]
fn resolve_leaves_non_symlink_paths_unchanged() {
    assert_eq!(resolve("/Users/me/project"), "/Users/me/project");
    assert_eq!(resolve("/nonexistent/path"), "/nonexistent/path");
    assert_eq!(resolve("/"), "/");
}

#[test]
#[cfg(target_os = "macos")]
fn resolve_follows_macos_tmp_symlink() {
    assert_eq!(resolve("/tmp"), "/private/tmp");
    assert_eq!(resolve("/tmp/foo"), "/private/tmp/foo");
    assert_eq!(
        resolve("/tmp/deep/nested/path"),
        "/private/tmp/deep/nested/path"
    );
}

#[test]
#[cfg(target_os = "macos")]
fn resolve_follows_macos_var_symlink() {
    assert_eq!(resolve("/var"), "/private/var");
    assert_eq!(resolve("/var/folders/xx/yy"), "/private/var/folders/xx/yy");
    assert_eq!(resolve("/var/tmp/foo"), "/private/var/tmp/foo");
}

#[test]
#[cfg(target_os = "macos")]
fn resolve_follows_macos_etc_symlink() {
    assert_eq!(resolve("/etc"), "/private/etc");
    assert_eq!(resolve("/etc/hosts"), "/private/etc/hosts");
}

#[test]
#[cfg(target_os = "macos")]
fn resolve_already_private_is_unchanged() {
    assert_eq!(resolve("/private/tmp/foo"), "/private/tmp/foo");
    assert_eq!(
        resolve("/private/var/folders/xx"),
        "/private/var/folders/xx"
    );
}

#[test]
fn rewrite_create_body_binds() {
    if resolve("/tmp") == "/tmp" {
        return;
    }
    let body = serde_json::json!({
        "Image": "alpine",
        "HostConfig": {
            "Binds": ["/tmp/foo:/app:ro", "/Users/me:/home:ro"]
        }
    });
    let input = Bytes::from(serde_json::to_vec(&body).unwrap());
    let output = validate_and_rewrite_create_body(input, &test_policy()).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let binds = v["HostConfig"]["Binds"].as_array().unwrap();
    assert_eq!(binds[0], "/private/tmp/foo:/app:ro");
    assert_eq!(binds[1], "/Users/me:/home:ro");
}

#[test]
fn rewrite_create_body_mounts() {
    if resolve("/tmp") == "/tmp" {
        return;
    }
    let body = serde_json::json!({
        "Image": "alpine",
        "HostConfig": {
            "Mounts": [
                {"Type": "bind", "Source": "/tmp/ctx", "Target": "/app"},
                {"Type": "volume", "Source": "myvolume", "Target": "/data"},
                {"Type": "bind", "Source": "/Users/me", "Target": "/home"}
            ]
        }
    });
    let input = Bytes::from(serde_json::to_vec(&body).unwrap());
    let output = validate_and_rewrite_create_body(input, &test_policy()).unwrap();
    let v: serde_json::Value = serde_json::from_slice(&output).unwrap();
    let mounts = v["HostConfig"]["Mounts"].as_array().unwrap();
    assert_eq!(mounts[0]["Source"], "/private/tmp/ctx");
    assert_eq!(mounts[1]["Source"], "myvolume");
    assert_eq!(mounts[2]["Source"], "/Users/me");
}

#[test]
fn rewrite_create_body_no_host_config_is_noop() {
    let body = Bytes::from(br#"{"Image":"alpine"}"#.to_vec());
    let output = validate_and_rewrite_create_body(body.clone(), &test_policy()).unwrap();
    assert_eq!(output, body);
}

#[test]
fn validate_create_body_rejects_invalid_json() {
    let body = Bytes::from(b"not json".to_vec());
    assert!(validate_and_rewrite_create_body(body, &test_policy()).is_err());
}

#[test]
fn mount_policy_blocks_guest_and_host_arcbox_roots() {
    let policy = test_policy();
    assert!(policy.validate_source("/arcbox").is_err());
    assert!(policy.validate_source("/arcbox/bin").is_err());
    assert!(policy.validate_source("/Users/me/.arcbox").is_err());
    assert!(policy.validate_source("/Users/me/.config/arcbox").is_err());
    assert!(policy.validate_source("/Users/me/project").is_ok());
    assert_eq!(
        guard::lexical_normalize(std::path::Path::new("/Users/me/../me/project")),
        PathBuf::from("/Users/me/project")
    );
}
