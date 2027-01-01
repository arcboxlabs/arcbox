//! Minimal `/etc/rancher/k3s/k3s.yaml` parser and `tokio-rustls` client builder.
//!
//! k3s writes a single-cluster admin kubeconfig with base64-encoded PEM
//! `certificate-authority-data`, `client-certificate-data`, and
//! `client-key-data` (or file-path / bearer-token equivalents) pointing at
//! `https://127.0.0.1:6443`. Parsing it directly lets the guest agent list and
//! watch `/api/v1/services` in-process with zero `k3s kubectl` subprocesses.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use tokio_rustls::rustls::pki_types::pem::PemObject as _;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::{self, ClientConfig, RootCertStore};

/// Parsed connection parameters and TLS client config from a k3s kubeconfig.
#[derive(Clone)]
pub struct KubeCredentials {
    pub addr: SocketAddr,
    pub server_name: ServerName<'static>,
    pub host_header: String,
    pub bearer_token: Option<String>,
    pub tls_config: Arc<ClientConfig>,
    pub fingerprint: [u8; 32],
}

impl KubeCredentials {
    /// Loads the first readable kubeconfig from `candidates`.
    pub fn from_candidates(candidates: &[PathBuf]) -> Result<Self> {
        let mut last_err = None;
        for path in candidates {
            match fs::read_to_string(path) {
                Ok(yaml) => {
                    return Self::from_kubeconfig_yaml_with_base(&yaml, path.parent())
                        .with_context(|| format!("parse kubeconfig {}", path.display()));
                }
                Err(err) => last_err = Some((path.display().to_string(), err)),
            }
        }
        match last_err {
            Some((path, err)) => bail!("read kubeconfig {path}: {err}"),
            None => bail!("no kubeconfig candidate paths configured"),
        }
    }

    /// Parses a YAML kubeconfig string into [`KubeCredentials`].
    pub fn from_kubeconfig_yaml(yaml: &str) -> Result<Self> {
        Self::from_kubeconfig_yaml_with_base(yaml, None)
    }

    fn from_kubeconfig_yaml_with_base(yaml: &str, base_dir: Option<&Path>) -> Result<Self> {
        let mut server = None;
        let mut ca_data = None;
        let mut ca_file = None;
        let mut cert_data = None;
        let mut cert_file = None;
        let mut key_data = None;
        let mut key_file = None;
        let mut token = None;

        for raw_line in yaml.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = line.strip_prefix("- ").unwrap_or(line).trim();
            let Some((key, raw_val)) = line.split_once(':') else {
                continue;
            };
            let val = unquote_yaml_scalar(raw_val.trim());
            if val.is_empty() {
                continue;
            }
            match key.trim() {
                "server" if server.is_none() => server = Some(val.to_owned()),
                "certificate-authority-data" if ca_data.is_none() => ca_data = Some(val.to_owned()),
                "certificate-authority" if ca_file.is_none() => ca_file = Some(val.to_owned()),
                "client-certificate-data" if cert_data.is_none() => {
                    cert_data = Some(val.to_owned());
                }
                "client-certificate" if cert_file.is_none() => cert_file = Some(val.to_owned()),
                "client-key-data" if key_data.is_none() => key_data = Some(val.to_owned()),
                "client-key" if key_file.is_none() => key_file = Some(val.to_owned()),
                "token" if token.is_none() => token = Some(val.to_owned()),
                _ => {}
            }
        }

        let server_url = server.as_deref().unwrap_or("https://127.0.0.1:6443");
        let (addr, server_name, host_header) = parse_https_endpoint(server_url)?;

        let ca_pem = load_pem_field(
            ca_data.as_deref(),
            ca_file.as_deref(),
            base_dir,
            "certificate-authority",
        )?;
        let mut roots = RootCertStore::empty();
        let mut added = 0usize;
        for cert in CertificateDer::pem_slice_iter(&ca_pem) {
            roots
                .add(cert.context("decode CA certificate PEM")?)
                .context("add CA certificate to root store")?;
            added += 1;
        }
        if added == 0 {
            bail!("kubeconfig certificate-authority contained no PEM certificates");
        }

        let builder =
            ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
                .with_safe_default_protocol_versions()
                .context("configure TLS protocol versions")?
                .with_root_certificates(roots);

        let tls_config = if cert_data.is_some() || cert_file.is_some() {
            let cert_pem = load_pem_field(
                cert_data.as_deref(),
                cert_file.as_deref(),
                base_dir,
                "client-certificate",
            )?;
            let key_pem = load_pem_field(
                key_data.as_deref(),
                key_file.as_deref(),
                base_dir,
                "client-key",
            )?;
            let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(&cert_pem)
                .collect::<std::result::Result<Vec<_>, _>>()
                .context("decode client certificate chain PEM")?;
            if certs.is_empty() {
                bail!("kubeconfig client-certificate contained no PEM certificates");
            }
            let key = PrivateKeyDer::from_pem_slice(&key_pem).context("decode client key PEM")?;
            builder
                .with_client_auth_cert(certs, key)
                .context("configure mTLS client certificate")?
        } else if token.is_some() {
            builder.with_no_client_auth()
        } else {
            bail!("kubeconfig missing client-certificate/client-key or bearer token");
        };

        let fingerprint: [u8; 32] = Sha256::digest(yaml.as_bytes()).into();
        Ok(Self {
            addr,
            server_name,
            host_header,
            bearer_token: token,
            tls_config: Arc::new(tls_config),
            fingerprint,
        })
    }
}

fn unquote_yaml_scalar(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn load_pem_field(
    b64: Option<&str>,
    file: Option<&str>,
    base_dir: Option<&Path>,
    field: &str,
) -> Result<Vec<u8>> {
    if let Some(data) = b64 {
        return decode_base64(data).with_context(|| format!("base64 decode {field}-data"));
    }
    if let Some(path_str) = file {
        let p = Path::new(path_str);
        let resolved = match (p.is_relative(), base_dir) {
            (true, Some(base)) => base.join(p),
            _ => p.to_path_buf(),
        };
        return fs::read(&resolved).with_context(|| format!("read {field} {}", resolved.display()));
    }
    bail!("kubeconfig missing {field}")
}

fn parse_https_endpoint(url: &str) -> Result<(SocketAddr, ServerName<'static>, String)> {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .ok_or_else(|| anyhow::anyhow!("kubeconfig server URL must start with https://: {url}"))?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port_str) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (v6, after) = bracketed
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("unclosed IPv6 bracket in {url}"))?;
        let port = after.strip_prefix(':').unwrap_or("6443");
        (v6, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p)
    } else {
        (authority, "6443")
    };
    let port: u16 = port_str
        .parse()
        .with_context(|| format!("invalid server port in {url}"))?;
    let ip: IpAddr = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        host.parse()
            .with_context(|| format!("invalid k3s server IP {host:?} in {url}"))?
    };
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|e| anyhow::anyhow!("invalid TLS server name {host:?}: {e}"))?;
    let host_header = if ip.is_ipv6() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok((SocketAddr::new(ip, port), server_name, host_header))
}

/// Decodes standard RFC 4648 base64 (ignoring ASCII whitespace).
pub fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if clean.is_empty() || clean.len() % 4 != 0 {
        bail!("invalid base64 length {}", clean.len());
    }
    let val = |b: u8| -> Result<u8> {
        Ok(match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => bail!("invalid base64 character {:#x}", b),
        })
    };

    let mut out = Vec::with_capacity(clean.len() / 4 * 3);
    let (chunks, _) = clean.as_chunks::<4>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let is_last = idx + 1 == clean.len() / 4;
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) || chunk[..4 - pad].contains(&b'=') {
            bail!("invalid base64 padding");
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if pad < 2 {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if pad == 0 {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}
