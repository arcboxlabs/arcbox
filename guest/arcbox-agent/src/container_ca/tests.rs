use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;

use arcbox_local_ca::PublicAuthority;

use super::{
    ContainerInspect, InspectMount, OPT_OUT_LABEL, PreflightDecision, UNAVAILABLE_WARNING,
    effective_fingerprint, evaluate_preflight, reconcile_container_layers,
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

#[test]
fn preflight_checks_opt_out_and_unsupported_before_ca_pem_validation() {
    let mut opted_out = ContainerInspect::default();
    opted_out.config.labels = Some([(OPT_OUT_LABEL.into(), "false".into())].into());
    for bad_pem in ["", "not-valid-pem"] {
        match evaluate_preflight(&opted_out, bad_pem, "", None).unwrap() {
            PreflightDecision::Skip(resp) => {
                assert!(!resp.injected);
                assert_eq!(resp.warnings, Vec::<String>::new());
            }
            PreflightDecision::Proceed { .. } => panic!("expected quiet skip for opt-out"),
        }
    }

    let mut running = ContainerInspect::default();
    running.state.running = true;
    for bad_pem in ["", "not-valid-pem"] {
        match evaluate_preflight(&running, bad_pem, "", None).unwrap() {
            PreflightDecision::Skip(resp) => {
                assert!(!resp.injected);
                assert_eq!(resp.warnings.len(), 1);
                assert!(resp.warnings[0].contains("already running"));
            }
            PreflightDecision::Proceed { .. } => {
                panic!("expected running skip before PEM check")
            }
        }
    }

    let eligible = ContainerInspect::default();
    match evaluate_preflight(&eligible, "   ", "", None).unwrap() {
        PreflightDecision::Skip(resp) => {
            assert!(!resp.injected);
            assert_eq!(resp.warnings, vec![UNAVAILABLE_WARNING.to_owned()]);
        }
        PreflightDecision::Proceed { .. } => panic!("expected pending warning for empty PEM"),
    }
    assert!(evaluate_preflight(&eligible, "not-valid-pem", "", None).is_err());
}

#[test]
fn recreated_directory_above_lower_whiteout_and_non_dir_reconciles_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let upper = tmp.path().join("upper");
    let lower_top = tmp.path().join("lower_top");
    let lower_mid = tmp.path().join("lower_mid");
    let lower_base = tmp.path().join("lower_base");
    let markers = tmp.path().join("markers");
    for dir in [&upper, &lower_top, &lower_mid, &lower_base] {
        fs::create_dir_all(dir).unwrap();
    }

    // Base layer had both Debian and SUSE bundles.
    fs::create_dir_all(lower_base.join("etc/ssl/certs")).unwrap();
    fs::write(
        lower_base.join("etc/ssl/certs/ca-certificates.crt"),
        b"# base-era\n",
    )
    .unwrap();
    fs::create_dir_all(lower_base.join("var/lib/ca-certificates")).unwrap();
    fs::write(
        lower_base.join("var/lib/ca-certificates/ca-bundle.pem"),
        b"# suse-base-era\n",
    )
    .unwrap();

    // Middle layer removed `/etc/ssl/certs` (`.wh.certs`) and replaced
    // `/var/lib/ca-certificates` with a non-directory file.
    fs::create_dir_all(lower_mid.join("etc/ssl")).unwrap();
    fs::write(lower_mid.join("etc/ssl/.wh.certs"), b"").unwrap();
    fs::create_dir_all(lower_mid.join("var/lib")).unwrap();
    fs::write(lower_mid.join("var/lib/ca-certificates"), b"not-a-dir").unwrap();

    // Top lower layer re-created `/etc/ssl/certs` (without an opaque marker)
    // and populated a fresh bundle, while `/var/lib/ca-certificates` was NOT
    // re-created (so `suse-base-era` must remain hidden behind `lower_mid`).
    fs::create_dir_all(lower_top.join("etc/ssl/certs")).unwrap();
    fs::write(
        lower_top.join("etc/ssl/certs/ca-certificates.crt"),
        b"# recreated-top\n",
    )
    .unwrap();

    let authority = PublicAuthority::from_pem(CA_PEM).unwrap();
    let resp = reconcile_container_layers(
        "recreated123",
        &ContainerInspect::default(),
        &upper,
        &[lower_top, lower_mid, lower_base],
        &authority,
        "fp-recreated",
        &markers,
    )
    .unwrap();
    assert!(resp.injected);
    assert_eq!(resp.warnings, Vec::<String>::new());

    let updated = fs::read_to_string(upper.join("etc/ssl/certs/ca-certificates.crt")).unwrap();
    assert!(updated.starts_with("# recreated-top\n"));
    assert!(updated.contains("# BEGIN ARCBOX LOCAL CA"));
    assert!(!upper.join("var/lib/ca-certificates/ca-bundle.pem").exists());
}
