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
    for forbidden in [
        "/arcbox",
        "/arcbox/",
        "/arcbox/bin/arcbox-agent",
        "/arcbox/share/system",
        "/Users/me/.arcbox",
        "/Users/me/.arcbox/runtime/bin/docker",
        "/Users/me/.config/arcbox",
        "/Users/me/.config/arcbox/config.toml",
        "~/.arcbox",
        "~/.arcbox/ssh/id_ed25519",
        "~/.config/arcbox",
        "/Users/me/project/../.arcbox/data",
        "/Users/me/project/../.config/arcbox",
        "/Users/me/../../arcbox/runtime",
        "/tmp/../arcbox",
        "/tmp/../../arcbox/bin",
        "../.arcbox",
        "/proc/1/root",
        "/proc/1/root/arcbox",
        "/proc/self/root/arcbox/share",
        "/proc/thread-self/root/arcbox",
        "/proc/1/cwd/x",
        "/proc/self/fd/3",
        "/proc/123/map_files/7f00-7f01",
        "/proc/1/task/1/root/arcbox",
        "/proc/self/task/42/cwd",
        "/proc/./1/../self/root/arcbox",
        "/dev/fd",
        "/dev/fd/5/arcbox",
    ] {
        let err = policy.validate_source(forbidden).unwrap_err();
        assert_eq!(
            err.status_code(),
            axum::http::StatusCode::BAD_REQUEST,
            "{forbidden}"
        );
    }

    for allowed in [
        "/Users/me/project",
        "/Users/me/project/src",
        "/Users/me/.arcbox-backup",
        "/Users/me/.config/arcbox-notes",
        "/arcbox-other/work",
        "/tmp/my-build-ctx",
        "/proc",
        "/proc/1",
        "/proc/meminfo",
        "/proc/sys/kernel",
        "/proc/self/status",
        "/proc/rootfs",
        "/dev/fdisk",
    ] {
        assert!(policy.validate_source(allowed).is_ok(), "{allowed}");
    }
    assert_eq!(
        guard::lexical_normalize(std::path::Path::new("/Users/me/../me/project")),
        PathBuf::from("/Users/me/project")
    );
}

#[test]
fn mount_policy_catches_symlinks_dangling_targets_and_nonexistent_leaves() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let custom_data = tmp.path().join("custom-data-dir");
    let dot_arcbox = home.join(".arcbox");
    let project = home.join("project");
    std::fs::create_dir_all(dot_arcbox.join("runtime")).unwrap();
    std::fs::create_dir_all(&custom_data).unwrap();
    std::fs::create_dir_all(&project).unwrap();
    // Intentionally leave `home/.config/arcbox` uncreated initially to test dangling symlinks!

    let policy = MountPolicy::new(custom_data.clone(), Some(home.clone()));

    let links = tmp.path().join("links");
    std::fs::create_dir_all(links.join("nested")).unwrap();

    let to_dot_arcbox = links.join("to-dot-arcbox");
    symlink(&dot_arcbox, &to_dot_arcbox).unwrap();

    let to_custom_data = links.join("to-custom-data");
    symlink(&custom_data, &to_custom_data).unwrap();

    let to_uncreated_config = links.join("to-uncreated-config");
    symlink(home.join(".config/arcbox"), &to_uncreated_config).unwrap();

    let to_guest_arcbox = links.join("to-guest-arcbox");
    symlink("/arcbox", &to_guest_arcbox).unwrap();

    let to_proc_root = links.join("to-proc-root");
    symlink("/proc/self/root", &to_proc_root).unwrap();

    // Chained relative symlink: chain_a -> nested/chain_b -> ../../home/.arcbox
    let chain_b = links.join("nested/chain_b");
    symlink("../../home/.arcbox", &chain_b).unwrap();
    let chain_a = links.join("chain_a");
    symlink("nested/chain_b", &chain_a).unwrap();

    // Symlink loop: loop_1 -> loop_2 -> loop_1
    let loop_1 = links.join("loop_1");
    let loop_2 = links.join("loop_2");
    symlink(&loop_2, &loop_1).unwrap();
    symlink(&loop_1, &loop_2).unwrap();

    // Safe symlink to normal project directory
    let to_project = links.join("to-project");
    symlink(&project, &to_project).unwrap();

    for forbidden in [
        to_dot_arcbox.clone(),
        to_dot_arcbox.join("nonexistent/deep/file.txt"),
        to_custom_data.clone(),
        to_custom_data.join("share/system/nonexistent"),
        to_uncreated_config.clone(),
        to_uncreated_config.join("config.toml"),
        to_guest_arcbox.clone(),
        to_guest_arcbox.join("bin/vm-agent"),
        to_proc_root.join("arcbox"),
        chain_a.clone(),
        chain_a.join("future/subpath"),
        loop_1,
    ] {
        let s = forbidden.to_string_lossy();
        assert!(policy.validate_source(&s).is_err(), "must block {s}");
    }

    // Now create `~/.config/arcbox` on disk and verify canonicalize catches it too.
    std::fs::create_dir_all(home.join(".config/arcbox")).unwrap();
    assert!(
        policy
            .validate_source(&to_uncreated_config.join("sub/leaf").to_string_lossy())
            .is_err()
    );

    // Normal project and symlink to normal project remain allowed.
    assert!(policy.validate_source(&project.to_string_lossy()).is_ok());
    assert!(
        policy
            .validate_source(&to_project.join("new-subdir").to_string_lossy())
            .is_ok()
    );
}

#[test]
fn validate_bodies_cover_binds_mounts_volumes_and_case_variants() {
    let policy = test_policy();

    for bad_payload in [
        serde_json::json!({"HostConfig": {"Binds": ["/arcbox:/mnt"]}}),
        serde_json::json!({"hostconfig": {"binds": ["/Users/me/.arcbox/run:/mnt:ro"]}}),
        serde_json::json!({"HostConfig": {"Mounts": [{"Type": "bind", "Source": "/Users/me/.config/arcbox", "Target": "/mnt"}]}}),
        serde_json::json!({"HostConfig": {"Mounts": [{"type": "BIND", "src": "/arcbox/bin", "target": "/mnt"}]}}),
        serde_json::json!({"HostConfig": {"Mounts": [{"Type": "volume", "Target": "/mnt", "VolumeOptions": {"DriverConfig": {"Options": {"type": "none", "o": "bind", "device": "/arcbox"}}}}]}}),
        serde_json::json!({"Volumes": {"/arcbox:/mnt": {}}}),
        serde_json::json!({"Volumes": {"/mnt": "/Users/me/.arcbox"}}),
        serde_json::json!({"Volumes": {"/mnt": {"Source": "/Users/me/.config/arcbox"}}}),
    ] {
        let bytes = Bytes::from(serde_json::to_vec(&bad_payload).unwrap());
        let err = validate_and_rewrite_create_body(bytes, &policy).unwrap_err();
        assert_eq!(
            err.status_code(),
            axum::http::StatusCode::BAD_REQUEST,
            "{bad_payload}"
        );
    }

    // Standard anonymous container volumes and named volumes remain allowed.
    let good_payload = serde_json::json!({
        "Image": "postgres:16",
        "Volumes": {
            "/var/lib/postgresql/data": {},
            "/data": {}
        },
        "HostConfig": {
            "Binds": ["pgdata:/var/lib/postgresql/data", "/Users/me/project:/workspace:rw"]
        }
    });
    let bytes = Bytes::from(serde_json::to_vec(&good_payload).unwrap());
    assert!(validate_and_rewrite_create_body(bytes, &policy).is_ok());

    // Non-bind mount sources are names or image references, not host paths.
    let non_bind_mounts = serde_json::json!({"HostConfig": {"Mounts": [
        {"Type": "image", "Source": "alpine/git", "Target": "/git"},
        {"Type": "image", "Source": "docker.io/library/alpine:3", "Target": "/alpine"},
        {"Type": "volume", "Source": "myvol", "Target": "/data"},
        {"Type": "tmpfs", "Target": "/scratch"}
    ]}});
    let bytes = Bytes::from(serde_json::to_vec(&non_bind_mounts).unwrap());
    let rewritten = validate_and_rewrite_create_body(bytes, &policy).unwrap();
    let rewritten: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
    assert_eq!(rewritten["HostConfig"]["Mounts"][0]["Source"], "alpine/git");

    // Volume create DriverOpts.device is also guarded, while empty/normal volume creates pass.
    assert!(validate_and_rewrite_volume_create_body(Bytes::new(), &policy).is_ok());
    let ok_vol = Bytes::from(br#"{"Name":"myvol","Driver":"local"}"#.to_vec());
    assert!(validate_and_rewrite_volume_create_body(ok_vol, &policy).is_ok());
    for bad_vol in [
        serde_json::json!({"Name": "pwn", "DriverOpts": {"type": "none", "o": "bind", "device": "/arcbox"}}),
        serde_json::json!({"Name": "pwn", "driveropts": {"device": "/Users/me/.arcbox"}}),
    ] {
        let bytes = Bytes::from(serde_json::to_vec(&bad_vol).unwrap());
        let err = validate_and_rewrite_volume_create_body(bytes, &policy).unwrap_err();
        assert_eq!(err.status_code(), axum::http::StatusCode::BAD_REQUEST);
    }
}
