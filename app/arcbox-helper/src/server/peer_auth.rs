//! Peer authentication via macOS code signature verification.
//!
//! **Release builds** reject any connection whose peer is not an ArcBox-signed
//! binary (Team ID + allow-listed identifier). This is the primary auth gate:
//! the launchd socket is world-connectable (`SockPathMode` 0666) so input
//! validation alone is not enough.
//!
//! **Debug builds** skip verification so ad-hoc-signed local binaries can talk
//! to a manually started helper.
//!
//! ## Threat model (socket `0666`)
//!
//! Any local process can *connect* to `/var/run/arcbox-helper.sock`. Privilege
//! is enforced here, not by filesystem mode:
//! - Release: `SecCodeCheckValidity` against identifier + Team ID.
//! - Require `LOCAL_PEERTOKEN` (kernel audit token) so the check binds to the
//!   live connecting process and is immune to PID reuse races.
//! - Debug: skip (dev ergonomics only — never ship a release helper without
//!   this gate).
//!
//! Implementation uses the `security-framework` crate's code-signing bindings
//! (`GuestAttributes`, `SecCode`, `SecRequirement`).

use arcbox_constants::paths::ArcboxProfile;

/// Authentication evidence retained for the lifetime of one accepted connection.
#[derive(Debug, Clone, Copy)]
pub(super) struct VerifiedPeer {
    uid: u32,
    identifier: Option<&'static str>,
    audit_token: bool,
}

impl VerifiedPeer {
    #[cfg(test)]
    pub(super) fn test_daemon(uid: u32, signed: bool) -> Self {
        Self {
            uid,
            identifier: signed.then_some("com.arcboxlabs.desktop.daemon"),
            audit_token: signed,
        }
    }

    pub(super) fn uid(self) -> u32 {
        self.uid
    }

    /// PID lookup and debug bypass cannot establish a resolver lease owner.
    pub(super) fn resolver_profile(self) -> Option<ArcboxProfile> {
        if !self.audit_token {
            return None;
        }
        match self.identifier {
            Some("com.arcboxlabs.desktop.daemon") => Some(ArcboxProfile::Production),
            Some("com.arcboxlabs.desktop.dev.daemon") => Some(ArcboxProfile::Development),
            _ => None,
        }
    }
}

fn peer_uid(stream: &tokio::net::UnixStream) -> Option<u32> {
    match stream.peer_cred() {
        Ok(credentials) => Some(credentials.uid()),
        Err(error) => {
            tracing::warn!(%error, "peer auth: failed to read connection credentials");
            None
        }
    }
}

/// ArcBox Team ID (Apple Developer Portal).
#[cfg(any(test, not(debug_assertions)))]
pub(super) const TEAM_ID: &str = "422ACSY6Y5";

/// Bundle / code-signing identifiers allowed to connect to the helper.
#[cfg(any(test, not(debug_assertions)))]
const ALLOWED_IDENTIFIERS: &[&str] = &[
    "com.arcboxlabs.desktop.daemon",
    "com.arcboxlabs.desktop.dev.daemon",
    "com.arcboxlabs.desktop.cli",
    "com.arcboxlabs.desktop",
    "com.arcboxlabs.desktop.dev",
];

// SOL_LOCAL sockopt (sys/un.h / XNU). Not always exposed by libc bindings.
#[cfg(any(test, not(debug_assertions)))]
const LOCAL_PEERTOKEN: libc::c_int = 0x006;

/// Returns the accepted connection's kernel credentials and authentication evidence.
///
/// Debug builds retain an unsigned identity. Release builds require a matching code signature.
/// Authentication failures are logged and the connection is dropped.
#[cfg(debug_assertions)]
pub(super) fn verify(stream: &tokio::net::UnixStream) -> Option<VerifiedPeer> {
    Some(VerifiedPeer {
        uid: peer_uid(stream)?,
        identifier: None,
        audit_token: false,
    })
}

/// Release: strictly require kernel audit-token binding via `LOCAL_PEERTOKEN`.
#[cfg(not(debug_assertions))]
pub(super) fn verify(stream: &tokio::net::UnixStream) -> Option<VerifiedPeer> {
    let uid = peer_uid(stream)?;
    let Some(token) = peer_audit_token(stream) else {
        tracing::warn!(
            source = "none",
            stage = "peer_identity",
            "peer auth: failed to read peer audit token (LOCAL_PEERTOKEN required)"
        );
        return None;
    };

    for &identifier in ALLOWED_IDENTIFIERS {
        if check_code_signature_audit(&token, identifier, TEAM_ID) {
            tracing::debug!(identifier, source = "audit_token", "peer auth: accepted");
            return Some(VerifiedPeer {
                uid,
                identifier: Some(identifier),
                audit_token: true,
            });
        }
    }

    tracing::warn!(
        source = "audit_token",
        stage = "code_signature",
        "peer auth: rejected (no matching code signature)"
    );
    None
}

/// macOS `audit_token_t` — 8 × u32.
#[cfg(any(test, not(debug_assertions)))]
#[repr(C)]
#[derive(Clone, Copy)]
struct AuditToken {
    vals: [u32; 8],
}

#[cfg(any(test, not(debug_assertions)))]
impl AuditToken {
    fn zeroed() -> Self {
        Self { vals: [0; 8] }
    }

    fn as_bytes(&self) -> &[u8] {
        // SAFETY: plain POD, no padding concerns for [u32; 8].
        unsafe {
            std::slice::from_raw_parts(
                std::ptr::from_ref(self).cast::<u8>(),
                std::mem::size_of::<Self>(),
            )
        }
    }
}

/// Peer audit token via `LOCAL_PEERTOKEN` (macOS).
#[cfg(any(test, not(debug_assertions)))]
fn peer_audit_token(stream: &tokio::net::UnixStream) -> Option<AuditToken> {
    use std::os::unix::io::AsRawFd;

    let fd = stream.as_raw_fd();
    let mut token = AuditToken::zeroed();
    let expected_len = std::mem::size_of_val(&token) as libc::socklen_t;
    let mut len = expected_len;

    // SAFETY: getsockopt with a valid fd and correctly sized audit_token_t.
    let ret = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_LOCAL,
            LOCAL_PEERTOKEN,
            std::ptr::addr_of_mut!(token).cast::<libc::c_void>(),
            &raw mut len,
        )
    };

    (ret == 0 && len == expected_len).then_some(token)
}

#[cfg(not(debug_assertions))]
fn requirement_string(identifier: &str, team_id: &str) -> String {
    format!(
        "identifier \"{identifier}\" and \
         anchor apple generic and \
         certificate leaf[subject.OU] = \"{team_id}\""
    )
}

/// Flags accepted by `SecCodeCheckValidity` for a live process.
///
/// Strict validation retains additional bundle-structure checks. Nested-code
/// recursion is static-only and makes the dynamic API fail with
/// `errSecCSInvalidFlags`.
#[cfg(all(target_os = "macos", any(test, not(debug_assertions))))]
fn dynamic_validation_flags() -> security_framework::os::macos::code_signing::Flags {
    use security_framework::os::macos::code_signing::Flags;
    Flags::STRICT_VALIDATE
}

#[cfg(not(debug_assertions))]
fn check_code_signature_audit(token: &AuditToken, identifier: &str, team_id: &str) -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::data::CFData;
    use security_framework::os::macos::code_signing::{GuestAttributes, SecCode, SecRequirement};

    let token_data = CFData::from_buffer(token.as_bytes());
    let mut attrs = GuestAttributes::new();
    attrs.set_audit_token(token_data.as_concrete_TypeRef());

    let Ok(code) = SecCode::copy_guest_with_attribues(None, &attrs, Default::default()) else {
        return false;
    };
    let Ok(req) = requirement_string(identifier, team_id).parse::<SecRequirement>() else {
        return false;
    };
    code.check_validity(dynamic_validation_flags(), &req)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use arcbox_constants::paths::ArcboxProfile;

    use super::VerifiedPeer;

    #[test]
    fn resolver_identity_requires_an_audit_verified_daemon() {
        for (identifier, profile) in [
            ("com.arcboxlabs.desktop.daemon", ArcboxProfile::Production),
            (
                "com.arcboxlabs.desktop.dev.daemon",
                ArcboxProfile::Development,
            ),
        ] {
            let peer = VerifiedPeer {
                uid: 501,
                identifier: Some(identifier),
                audit_token: true,
            };
            assert_eq!(peer.resolver_profile(), Some(profile));
            assert_eq!(
                VerifiedPeer {
                    audit_token: false,
                    ..peer
                }
                .resolver_profile(),
                None
            );
        }
        for identifier in [
            None,
            Some("com.arcboxlabs.desktop.cli"),
            Some("com.arcboxlabs.desktop"),
            Some("com.arcboxlabs.desktop.dev"),
        ] {
            let peer = VerifiedPeer {
                uid: 501,
                identifier,
                audit_token: true,
            };
            assert_eq!(peer.resolver_profile(), None);
        }
    }

    #[test]
    fn allowed_identifiers_are_nonempty_and_arcbox() {
        for id in super::ALLOWED_IDENTIFIERS {
            assert!(
                id.starts_with("com.arcboxlabs."),
                "unexpected allow-listed identifier: {id}"
            );
        }
        assert_ne!(super::ALLOWED_IDENTIFIERS, [] as [&str; 0]);
        assert_eq!(super::TEAM_ID, "422ACSY6Y5");
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn dynamic_validation_flags_are_accepted_by_security_framework() {
        use security_framework::os::macos::code_signing::{Flags, SecCode, SecRequirement};

        let code = SecCode::for_self(Flags::NONE).expect("test process should be inspectable");
        let requirement = "true"
            .parse::<SecRequirement>()
            .expect("unconditional requirement should parse");

        code.check_validity(super::dynamic_validation_flags(), &requirement)
            .expect("dynamic code validation flags should be accepted");
    }

    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn local_peertoken_identifies_the_live_unix_socket_peer() {
        use core_foundation::base::TCFType;
        use core_foundation::data::CFData;
        use security_framework::os::macos::code_signing::{Flags, GuestAttributes, SecCode};

        let (_client, server) = tokio::net::UnixStream::pair().unwrap();
        let token = super::peer_audit_token(&server).expect("LOCAL_PEERTOKEN must succeed");
        let token_data = CFData::from_buffer(token.as_bytes());
        let mut attrs = GuestAttributes::new();
        attrs.set_audit_token(token_data.as_concrete_TypeRef());

        let guest = SecCode::copy_guest_with_attribues(None, &attrs, Flags::NONE)
            .expect("audit token must resolve live process");
        assert_eq!(
            guest.path(Flags::NONE).unwrap().to_path().unwrap(),
            std::env::current_exe().unwrap().canonicalize().unwrap()
        );
    }
}
