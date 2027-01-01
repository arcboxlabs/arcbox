use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use arcbox_local_ca::PublicAuthority;

use super::{
    ContainerInspect, InspectMount, OPT_OUT_LABEL, effective_fingerprint,
    reconcile_container_layers,
};

const CA_PEM: &[u8] = include_bytes!("../agent/linux/rpc/guest_trust_ca.pem");

#[test]
fn reconciles_lower_bundle_into_upper_layer_preserving_mode_and_caching_fingerprint() {
    let tmp = tempfile::tempdir().unwrap();
    let upper = tmp.path().join("upper");
    let lower = tmp.path().join("lower");
    let markers = tmp.path().join("markers");
    fs::create_dir_all(&upper).unwrap();
    let lower_certs = lower.join("etc/ssl/certs");
    fs::create_dir_all(&lower_certs).unwrap();

    let orig = b"# system root\n";
    let lower_bundle = lower_certs.join("ca-certificates.crt");
    fs::write(&lower_bundle, orig).unwrap();
    fs::set_permissions(&lower_bundle, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink("certs/ca-certificates.crt", lower.join("etc/ssl/cert.pem"))
        .unwrap();

    let authority = PublicAuthority::from_pem(CA_PEM).unwrap();
    let fp = effective_fingerprint("fp-v1", &authority);
    let mut inspect = ContainerInspect::default();
    inspect.mounts.push(InspectMount {
        destination: PathBuf::from("/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"),
    });
    fs::create_dir_all(lower.join("etc/pki/ca-trust/extracted/pem")).unwrap();
    fs::write(
        lower.join("etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem"),
        b"# mounted\n",
    )
    .unwrap();

    let resp = reconcile_container_layers(
        "abc123",
        &inspect,
        &upper,
        std::slice::from_ref(&lower),
        &authority,
        &fp,
        &markers,
    )
    .unwrap();
    assert!(resp.injected);
    assert_eq!(resp.applied_fingerprint, "fp-v1");
    assert_eq!(resp.warnings.len(), 1);
    assert!(resp.warnings[0].contains("caller-mounted bundle"));

    // Lower layer untouched; upper layer copy-up created with preserved 0o640 mode.
    assert_eq!(fs::read(&lower_bundle).unwrap(), orig);
    let upper_bundle = upper.join("etc/ssl/certs/ca-certificates.crt");
    let updated = fs::read_to_string(&upper_bundle).unwrap();
    assert!(updated.contains("# BEGIN ARCBOX LOCAL CA"));
    assert_eq!(
        fs::symlink_metadata(&upper_bundle)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
    assert!(!upper.join("etc/ssl/cert.pem").exists());

    // Second call hits marker cache cleanly without warnings.
    let cached = reconcile_container_layers(
        "abc123",
        &inspect,
        &upper,
        &[lower],
        &authority,
        &fp,
        &markers,
    )
    .unwrap();
    assert!(cached.injected);
    assert_eq!(cached.applied_fingerprint, "fp-v1");
    assert_eq!(cached.warnings, Vec::<String>::new());
}

#[test]
fn honors_opt_out_custom_env_whiteouts_and_symlink_escapes() {
    let tmp = tempfile::tempdir().unwrap();
    let upper = tmp.path().join("upper");
    let lower = tmp.path().join("lower");
    let markers = tmp.path().join("markers");
    fs::create_dir_all(&upper).unwrap();
    fs::create_dir_all(&lower).unwrap();
    let authority = PublicAuthority::from_pem(CA_PEM).unwrap();
    let auto_fp = effective_fingerprint("", &authority);
    assert_eq!(auto_fp.len(), 64);

    let mut opted_out = ContainerInspect::default();
    opted_out.config.labels = Some([(OPT_OUT_LABEL.into(), "false".into())].into());
    let resp = reconcile_container_layers(
        "c1",
        &opted_out,
        &upper,
        std::slice::from_ref(&lower),
        &authority,
        &auto_fp,
        &markers,
    )
    .unwrap();
    assert!(!resp.injected);
    assert_eq!(resp.warnings, Vec::<String>::new());

    let mut custom_env = ContainerInspect::default();
    custom_env.config.env = Some(vec!["SSL_CERT_FILE=/custom.pem".into()]);
    let resp = reconcile_container_layers(
        "c2",
        &custom_env,
        &upper,
        std::slice::from_ref(&lower),
        &authority,
        &auto_fp,
        &markers,
    )
    .unwrap();
    assert!(!resp.injected);
    assert_eq!(resp.warnings.len(), 1);

    // Upper-layer `.wh.` whiteout hides a lower-layer bundle.
    fs::create_dir_all(lower.join("var/lib/ca-certificates")).unwrap();
    fs::write(
        lower.join("var/lib/ca-certificates/ca-bundle.pem"),
        b"# suse\n",
    )
    .unwrap();
    fs::create_dir_all(upper.join("var/lib/ca-certificates")).unwrap();
    fs::write(upper.join("var/lib/ca-certificates/.wh.ca-bundle.pem"), b"").unwrap();

    // Symlinked intermediate `/etc/ssl -> /outside` is never traversed.
    let outside = tmp.path().join("outside");
    fs::create_dir_all(outside.join("certs")).unwrap();
    fs::write(outside.join("certs/ca-certificates.crt"), b"# host\n").unwrap();
    fs::create_dir_all(lower.join("etc")).unwrap();
    std::os::unix::fs::symlink(&outside, lower.join("etc/ssl")).unwrap();
    let resp = reconcile_container_layers(
        "c3",
        &ContainerInspect::default(),
        &upper,
        &[lower],
        &authority,
        &auto_fp,
        &markers,
    )
    .unwrap();
    assert!(!resp.injected);
    assert_eq!(
        fs::read(outside.join("certs/ca-certificates.crt")).unwrap(),
        b"# host\n"
    );
}
