# 2026-12-25 — Headless locked macOS Keychain skips CDSA unlock traps with backoff, and `[tls] enabled = false` disables local HTTPS cleanly

- Type: incident + change
- Area: `arcbox-local-ca` (`lib`, `keychain`), `arcbox-core` (`config`), `arcbox-daemon` (`self_setup/tls`, `startup`), `arcbox-docker` (`ca_injection`)
- Commits / PRs: this change
- Related: [Local domains and HTTPS](../local-https.md), [ADR 0004](../adr/0004-local-ca-signs-in-macos-keychain.md), [ADR 0007](../adr/0007-local-https-independent-of-startup.md), [2026-12-24 HV `rx-inject` idle park and log cleanup](2026-12-24-hv-rx-inject-idle-park.md)

## Problem or trigger

On a headless Apple M4 Mac mini (`macOS 27.2.1`, 32 GiB RAM) running
`arcbox-daemon` under a non-GUI service user whose `login.keychain-db` remained
locked, root's `/usr/sbin/securityd` grew to **6.06 GiB RSS** (`6,352,480 KB`,
18.9% of host RAM) over 33 hours and continued growing linearly at
**~190–320 MB/hr** (~5.4 MB/min), while `~/.arcbox/log/daemon.log` showed zero
warnings or errors:

1. **Unconditional 5-second CDSA key-generation loop against a locked file Keychain**:
   - `main.rs` calls `SecKeychain::disable_user_interaction()` for the daemon's
     lifetime so background runs never pop a GUI unlock dialog.
   - `self_setup::tls::prepare` ran a fixed 5.000 s `tokio::time::interval`
     calling `KeychainAuthority::open(&dir)` with no backoff and no diagnostic
     log on failure (publishing `SetupState::set_local_https` only when the
     status value changed, so every failure after tick 0 was silent).
   - With `identity.json` absent, `KeychainAuthority::open` called
     `SecKey::new` (`SecKeyCreateRandomKey` on `Location::DefaultFileKeychain`).
     Inside `securityd`, `AppleCSP` / `SSkey::blob()` invoked
     `KCdb::makeUnlocked()`, which threw `MacOS error: -25337` →
     `CSSM Exception: 32` (`CSSMERR_CSP_OPERATION_AUTH_DENIED`). Under macOS's
     `SECURITY_CSP_PAGE_ISOLATE_ALLOCATIONS=1` (16 KiB page-isolated CSP heap),
     that C++ exception rollback leaked page-isolated allocations on every
     5-second retry (2,879 bursts observed in a 2-hour Unified Log window).

2. **Secondary trap after one-time Keychain unlock**:
   - Even if `login.keychain-db` was unlocked once to create `identity.json`
     and `ca.pem` and later re-locked (after reboot or lock timeout),
     `refresh()` still called `KeychainAuthority::open(&dir)` →
     `open_slot(..., create = false)` every 5 seconds even when `active`
     already held a valid `Arc<KeychainAuthority>`.
   - Calling `SecKeyCopyPublicKey` and `SecKeyCopyAttributes` on the stored
     private `SecKeyRef` while the file Keychain was locked still triggered
     `KCdb::makeUnlocked()` → `-25337` → `CSSM Exception: 32` inside
     `securityd` every 5 seconds.

3. **No configuration knob for headless CI / server hosts**:
   - Headless CI hosts that never use `.local` managed HTTPS had no `config.toml`
     or `ARCBOX_*` switch to disable local CA setup and emitted
     `299 ArcBox "ArcBox CA injection is pending: the current, valid public CA is not published."`
     on every container create and start.

## What was done

- **Lock-state preflight without triggering `KCdb::makeUnlocked()` (`arcbox-local-ca`)**:
  - Added `Error::KeychainLocked` (`#[cfg(target_os = "macos")]`) and preserved
    `CFError` domain/code diagnostics in `From<CFError> for Error` (mapping
    `NSOSStatusErrorDomain` `-25308`, `-25337`, and `-25293` / `-60008` when the
    default Keychain is locked to `Error::KeychainLocked`).
  - Added `KeychainAuthority::default_keychain_is_unlocked()` (backed by
    `SecKeychainGetStatus` checking `kSecUnlockStateStatus = 0x1`, which causes
    zero `KCdb::makeUnlocked()` or `CSSM` exceptions in `securityd`) and guarded
    `KeychainAuthority::open`, `KeychainAuthority::open_slot`,
    `KeychainAuthority::sign` (so a preserved authority never hits
    `SecKeyCreateSignature` → `KCdb::makeUnlocked()` / `-60008` if the user
    locks their Keychain mid-session), and non-interactive
    `KeychainAuthority::delete_slot`.
- **Active-authority reuse + transition-only warning + capped backoff (`arcbox-daemon`)**:
  - Short-circuited `refresh()` when `active` already holds a `KeychainAuthority`,
    the default Keychain is unlocked, `tls/ca.pem` matches `active.public().der()`,
    and `KeychainAuthority::existing_certificate(&dir)` (metadata-only query)
    still matches `active.public().der()`. When a previously unlocked Keychain is
    later locked, `can_reuse_active` immediately returns `Err(Error::KeychainLocked)`
    without calling `KeychainAuthority::open`.
  - Replaced the fixed 5-second `tokio::time::interval` in `self_setup::tls` with
    `monitor_with_delay` + `RetryState`: logs `WARN` once on new or changed
    unavailability, `DEBUG` across capped `5 s → 10 s → 20 s → 40 s → 60 s`
    exponential backoff retries, suppresses false recovery/re-warning when a
    concurrent `OperationInProgress` returns `CertificateState::Missing`, logs
    `INFO` once on genuine recovery, and resets immediately on explicit rotation
    RPC commands.
- **Explicit `[tls] enabled = false` (`ARCBOX_TLS_ENABLED=false`) headless switch (`arcbox-core`, `arcbox-daemon`, `arcbox-docker`)**:
  - Added `TlsConfig { pub enabled: bool }` (default `true`) to `Config`.
  - When `config.tls.enabled` is `false`, `init_runtime` and
    `start_runtime_services` publish `TrustState::Unavailable`
    (`"Local HTTPS is disabled by configuration ([tls] enabled = false)."`),
    skip `self_setup::tls::prepare`, `guest_trust::start`, `https_access::start`,
    and `tls_signer::spawn`, while preserving `Runtime::prepare_host`
    (`remove_shared_private_key`) and `machine_web::start` HTTP port delivery.
  - Short-circuited `ca_injection::after_create` and `ca_injection::reconcile`
    when `!config.tls.enabled` so container creation and start emit zero
    pending-CA warnings and perform zero guest archive probes.

## Evidence

Validation gates:

- `cargo fmt --check` and `cargo xtask check-layers`: clean.
- Strict Clippy on `arcbox-local-ca`, `arcbox-core`, `arcbox-docker`, and
  `arcbox-daemon` (default features and `--no-default-features --features gic`):
  zero warnings in touched crates.
- Unit and integration tests:
  - `cargo test -p arcbox-local-ca` (39 passed, including isolated temporary
    macOS file Keychain `CreateOptions` → unlocked `true` → `SecKeychainLock` →
    locked `false` → `unlock` → unlocked `true` → `SecKeychainDelete`,
    preserved-authority leaf CSR signing across `Unlocked → Locked → Unlocked`
    with zero `securityd` `makeUnlocked()` traps, plus `CFError` OSStatus
    classification including `-25293` and `-60008`).
  - `cargo test -p arcbox-core config::tests` (`[tls] enabled` default `true`,
    TOML override, and `ARCBOX_TLS_ENABLED` env override).
  - `cargo test -p arcbox-docker ca_injection` (all 16 passed, zero Clippy
    warnings under `-D warnings`, including zero warnings and zero guest
    requests on container create/start when `tls.enabled = false`).
  - `cargo test -p arcbox-daemon self_setup::tls` (10 passed, including
    `5 s → 10 s → 20 s → 40 s → 60 s` backoff progression, transient
    `OperationInProgress` `CertificateState::Missing` suppression, command
    reset, and disabled status reporting) and `cargo test -p arcbox-daemon startup::`
    (33 passed).
