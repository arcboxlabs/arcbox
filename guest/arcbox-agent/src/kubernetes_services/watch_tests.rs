use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use arcbox_connect::v1::{KubernetesLoadBalancer, KubernetesServicePort};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{self, RootCertStore, ServerConfig};

use super::kubeconfig::{KubeCredentials, decode_base64};
use super::watcher::ServiceWatcher;
use super::{ServiceWatchState, WatchOutcome};

const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBYDCCAQWgAwIBAgIBATAKBggqhkjOPQQDAjAWMRQwEgYDVQQDDAtrM3MtdGVz
dC1jYTAgFw0yMDAxMDEwMDAwMDBaGA8yMTI1MDEwMTAwMDAwMFowFjEUMBIGA1UE
AwwLazNzLXRlc3QtY2EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAATW0MY4mxKg
B4VELzv+wx2KdGK1qWAKT0VwEcxMiBMwaEKbhc4drUmP7XEIC7gYkMHbjDB5Uuch
vzGPTSTGTlgZo0IwQDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAd
BgNVHQ4EFgQUGo9zYJTdGXGew8eOI9aMwsE6xUUwCgYIKoZIzj0EAwIDSQAwRgIh
AL1gfpZkgBeaNKCpcpQRHv8nTzWid6B+APHUq5REPfKdAiEAsQAkAUO6zp7JMSTS
/wlLcs0whrKYZm+h2lC/UsA5nw0=
-----END CERTIFICATE-----
";

const TEST_LEAF_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBtzCCAV6gAwIBAgIBAjAKBggqhkjOPQQDAjAWMRQwEgYDVQQDDAtrM3MtdGVz
dC1jYTAgFw0yMDAxMDEwMDAwMDBaGA8yMTI1MDEwMTAwMDAwMFowFDESMBAGA1UE
AwwJMTI3LjAuMC4xMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAE7W7kC7aRv6c7
doU+kJSxO3ymSwpYuDsY06jK0JQGUD6vYZCEiJl0mWU7Lcc9dAQ07YLYUedKeXps
jTWsg6qXRqOBnDCBmTAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIFoDAdBgNV
HSUEFjAUBggrBgEFBQcDAQYIKwYBBQUHAwIwGgYDVR0RBBMwEYcEfwAAAYIJbG9j
YWxob3N0MB0GA1UdDgQWBBSFqogiMDbWKC6vZVcjnrd9B/v76zAfBgNVHSMEGDAW
gBQaj3NglN0ZcZ7Dx44j1ozCwTrFRTAKBggqhkjOPQQDAgNHADBEAiAuq+enOnMI
6ivBfqwp+Bb76O+0jw0ztbLr2dG0l61E5wIgRgoWh0CLfJZqsad4Z/i7Wq+UR213
wP9QI7idFMNMaeg=
-----END CERTIFICATE-----
";

const TEST_LEAF_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgHfBIsXsBcLteA/rR
TW7gTjuQTom0AwYtrCwo/Yf296+hRANCAATtbuQLtpG/pzt2hT6QlLE7fKZLCli4
OxjTqMrQlAZQPq9hkISImXSZZTstxz10BDTtgthR50p5emyNNayDqpdG
-----END PRIVATE KEY-----
";

fn encode_base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(ALPHABET[usize::from(b0 >> 2)] as char);
        out.push(ALPHABET[usize::from(((b0 & 0x03) << 4) | (b1 >> 4))] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[usize::from(((b1 & 0x0f) << 2) | (b2 >> 6))] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[usize::from(b2 & 0x3f)] as char
        } else {
            '='
        });
    }
    out
}

fn render_k3s_yaml(port: u16) -> String {
    let ca_b64 = encode_base64(TEST_CA_PEM.as_bytes());
    let cert_b64 = encode_base64(TEST_LEAF_CERT_PEM.as_bytes());
    let key_b64 = encode_base64(TEST_LEAF_KEY_PEM.as_bytes());
    format!(
        "apiVersion: v1\n\
         clusters:\n\
         - cluster:\n\
             certificate-authority-data: {ca_b64}\n\
             server: https://127.0.0.1:{port}\n\
           name: default\n\
         users:\n\
         - name: default\n\
           user:\n\
             client-certificate-data: {cert_b64}\n\
             client-key-data: {key_b64}\n"
    )
}

#[test]
fn base64_and_k3s_yaml_mtls_kubeconfig_parsing() {
    for sample in [b"a".as_slice(), b"ab", b"abc", b"k3s-kubeconfig-payload"] {
        let encoded = encode_base64(sample);
        assert_eq!(decode_base64(&encoded).unwrap(), sample);
    }
    assert!(decode_base64("abc").is_err());
    assert!(decode_base64("ab=c").is_err());

    let creds = KubeCredentials::from_kubeconfig_yaml(&render_k3s_yaml(6443)).unwrap();
    assert_eq!(creds.addr, "127.0.0.1:6443".parse().unwrap());
    assert_eq!(creds.host_header, "127.0.0.1:6443");
}

#[test]
fn watch_state_applies_added_modified_deleted_bookmark_and_410_error() {
    let initial = br#"{
      "metadata": {"resourceVersion": "10"},
      "items": [{
        "metadata": {"name": "web", "namespace": "default", "resourceVersion": "10"},
        "spec": {"type": "LoadBalancer", "ports": [{"protocol": "TCP", "port": 80}]},
        "status": {"loadBalancer": {}}
      }]
    }"#;
    let mut state = ServiceWatchState::from_service_list(initial).unwrap();
    assert_eq!(state.resource_version(), "10");
    assert_eq!(state.snapshot().len(), 1);

    let added = br#"{"type":"ADDED","object":{"metadata":{"name":"dns","namespace":"kube-system","resourceVersion":"11"},"spec":{"type":"LoadBalancer","ports":[{"protocol":"UDP","port":53}]},"status":{"loadBalancer":{"ingress":[{"ip":"10.0.2.2"}]}}}}"#;
    assert_eq!(
        state.apply_watch_event(added).unwrap(),
        WatchOutcome::Changed
    );
    assert_eq!(state.resource_version(), "11");
    assert_eq!(state.snapshot().len(), 2);

    // Demoting `web` from LoadBalancer to ClusterIP removes it from the LB snapshot.
    let demoted = br#"{"type":"MODIFIED","object":{"metadata":{"name":"web","namespace":"default","resourceVersion":"12"},"spec":{"type":"ClusterIP","ports":[{"protocol":"TCP","port":80}]}}}"#;
    assert_eq!(
        state.apply_watch_event(demoted).unwrap(),
        WatchOutcome::Changed
    );
    assert_eq!(state.snapshot().len(), 1);

    let bookmark = br#"{"type":"BOOKMARK","object":{"metadata":{"resourceVersion":"19"}}}"#;
    assert_eq!(
        state.apply_watch_event(bookmark).unwrap(),
        WatchOutcome::Unchanged
    );
    assert_eq!(state.resource_version(), "19");

    let deleted = br#"{"type":"DELETED","object":{"metadata":{"name":"dns","namespace":"kube-system","resourceVersion":"20"}}}"#;
    assert_eq!(
        state.apply_watch_event(deleted).unwrap(),
        WatchOutcome::Changed
    );
    assert_eq!(state.snapshot(), Vec::<KubernetesLoadBalancer>::new());

    let expired = br#"{"type":"ERROR","object":{"kind":"Status","code":410,"reason":"Expired"}}"#;
    assert_eq!(
        state.apply_watch_event(expired).unwrap(),
        WatchOutcome::RelistRequired
    );
}

fn mtls_server_config() -> Arc<ServerConfig> {
    let ca = CertificateDer::from_pem_slice(TEST_CA_PEM.as_bytes()).unwrap();
    let leaf = CertificateDer::from_pem_slice(TEST_LEAF_CERT_PEM.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(TEST_LEAF_KEY_PEM.as_bytes()).unwrap();
    let provider: Arc<_> = rustls::crypto::ring::default_provider().into();
    let mut roots = RootCertStore::empty();
    roots.add(ca).unwrap();
    let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .unwrap();
    Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_client_cert_verifier(verifier)
            .with_single_cert(vec![leaf], key)
            .unwrap(),
    )
}

async fn read_request_line<S: tokio::io::AsyncRead + Unpin>(stream: &mut S) -> String {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut tmp).await.unwrap();
        assert!(n > 0, "unexpected EOF reading HTTP headers");
        buf.extend_from_slice(&tmp[..n]);
    }
    String::from_utf8_lossy(&buf)
        .lines()
        .next()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn https_service_watcher_streams_updates_and_relists_on_410_gone() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = TlsAcceptor::from(mtls_server_config());

    let dir = tempfile::tempdir().unwrap();
    let kubeconfig = dir.path().join("k3s.yaml");
    std::fs::write(&kubeconfig, render_k3s_yaml(port)).unwrap();

    let (step_tx, mut step_rx) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
    let server = tokio::spawn(async move {
        // 1. Initial GET /api/v1/services (rv=100, `web` LB).
        let mut s1 = acceptor
            .accept(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let line1 = read_request_line(&mut s1).await;
        assert!(
            line1.starts_with("GET /api/v1/services HTTP/1.1"),
            "{line1}"
        );
        let body1 = r#"{"metadata":{"resourceVersion":"100"},"items":[{"metadata":{"name":"web","namespace":"default"},"spec":{"type":"LoadBalancer","ports":[{"protocol":"TCP","port":80}]},"status":{"loadBalancer":{"ingress":[{"ip":"10.0.2.2"}]}}}]}"#;
        s1.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body1}",
                body1.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        // 2. Watch from rv=100: emit ADDED `api`, wait for test assertion, then emit 410 ERROR.
        let mut s2 = acceptor
            .accept(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let line2 = read_request_line(&mut s2).await;
        assert!(
            line2.contains("watch=true") && line2.contains("resourceVersion=100"),
            "{line2}"
        );
        s2.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n")
            .await
            .unwrap();
        let ev_add = b"{\"type\":\"ADDED\",\"object\":{\"metadata\":{\"name\":\"api\",\"namespace\":\"apps\",\"resourceVersion\":\"101\"},\"spec\":{\"type\":\"LoadBalancer\",\"ports\":[{\"protocol\":\"TCP\",\"port\":8443}]}}}\n";
        s2.write_all(ev_add).await.unwrap();
        s2.flush().await.unwrap();
        assert_eq!(step_rx.recv().await, Some("trigger-410"));
        let ev_410 = b"{\"type\":\"ERROR\",\"object\":{\"kind\":\"Status\",\"code\":410,\"reason\":\"Expired\"}}\n";
        s2.write_all(ev_410).await.unwrap();
        let _ = s2.shutdown().await;

        // 3. Automatic relist GET /api/v1/services -> rv=200 with `relisted` LB.
        let mut s3 = acceptor
            .accept(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let line3 = read_request_line(&mut s3).await;
        assert!(
            line3.starts_with("GET /api/v1/services HTTP/1.1"),
            "{line3}"
        );
        let body3 = r#"{"metadata":{"resourceVersion":"200"},"items":[{"metadata":{"name":"relisted","namespace":"default"},"spec":{"type":"LoadBalancer","ports":[{"protocol":"TCP","port":9000}]}}]}"#;
        s3.write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body3}",
                body3.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();

        // 4. Re-established watch from rv=200 stays open until watcher invalidation.
        let mut s4 = acceptor
            .accept(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let line4 = read_request_line(&mut s4).await;
        assert!(line4.contains("resourceVersion=200"), "{line4}");
        s4.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n")
            .await
            .unwrap();
        let _ = step_rx.recv().await;
    });

    let watcher = ServiceWatcher::new(vec![kubeconfig]);
    let initial = watcher.get_load_balancers().await.unwrap();
    assert_eq!(initial.len(), 1);
    assert_eq!(initial[0].name, "web");

    // Wait for streamed ADDED `api` event to land in cache.
    tokio::time::timeout(Duration::from_secs(3), async {
        while watcher.get_load_balancers().await.unwrap().len() != 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    // Hot cached read returns immediately without network round-trip.
    let both = watcher.get_load_balancers().await.unwrap();
    assert_eq!(
        both[0],
        KubernetesLoadBalancer {
            namespace: "apps".into(),
            name: "api".into(),
            ports: vec![KubernetesServicePort {
                protocol: "TCP".into(),
                port: 8443,
                ..Default::default()
            }],
            ingress: Vec::new(),
            ..Default::default()
        }
    );

    // Trigger 410 Gone and verify automatic relist updates cache to `relisted`.
    step_tx.send("trigger-410").unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let cur = watcher.get_load_balancers().await.unwrap();
            if cur.len() == 1 && cur[0].name == "relisted" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    watcher.invalidate();
    let _ = step_tx.send("done");
    server.await.unwrap();
}
