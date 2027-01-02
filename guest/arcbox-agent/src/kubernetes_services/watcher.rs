//! In-process HTTPS list + `?watch=true` cache for k3s `LoadBalancer` Services.
//!
//! Connects directly to `https://127.0.0.1:6443/api/v1/services` over
//! `tokio-rustls` and `hyper` HTTP/1.1 using credentials parsed from
//! `k3s.yaml`, maintaining a live in-memory snapshot in a synchronous `RwLock`
//! so `KubernetesLoadBalancersRequest` answers in `< 50 µs` with zero
//! `k3s kubectl` subprocesses.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use arcbox_connect::v1::KubernetesLoadBalancer;
use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty};
use hyper::Request;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use super::kubeconfig::KubeCredentials;
use super::{ServiceWatchState, WatchOutcome};

const LIST_TIMEOUT: Duration = Duration::from_secs(4);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const RETRY_BACKOFF: Duration = Duration::from_millis(250);
const WATCH_TIMEOUT_SECS: u32 = 290;

#[derive(Default)]
struct CacheState {
    generation: u64,
    ready: bool,
    load_balancers: Vec<KubernetesLoadBalancer>,
    last_error: Option<String>,
}

#[derive(Default)]
struct WatcherInner {
    cache: RwLock<CacheState>,
    updated: Notify,
    active: Mutex<Option<(u64, CancellationToken)>>,
}

/// Maintains an in-memory watched snapshot of `LoadBalancer` Services.
pub struct ServiceWatcher {
    candidates: Vec<PathBuf>,
    inner: Arc<WatcherInner>,
}

impl ServiceWatcher {
    /// Creates a watcher reading credentials from the first available path in `candidates`.
    #[must_use]
    pub fn new(candidates: Vec<PathBuf>) -> Self {
        Self {
            candidates,
            inner: Arc::new(WatcherInner::default()),
        }
    }

    /// Ensures the background `?watch=true` task is running.
    pub fn ensure_watching(&self) {
        let mut active = self.inner.active.lock().expect("k3s watcher lock poisoned");
        if active.is_some() {
            return;
        }
        let generation = {
            let mut cache = self
                .inner
                .cache
                .write()
                .expect("k3s service cache poisoned");
            cache.generation = cache.generation.wrapping_add(1);
            cache.last_error = None;
            cache.generation
        };
        let cancel = CancellationToken::new();
        *active = Some((generation, cancel.clone()));
        drop(active);

        let candidates = self.candidates.clone();
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move {
            run_watch_loop(candidates, inner, generation, cancel).await;
        });
    }

    /// Stops any active watch stream and clears the cached Service snapshot.
    pub fn invalidate(&self) {
        let active = self
            .inner
            .active
            .lock()
            .expect("k3s watcher lock poisoned")
            .take();
        if let Some((_, cancel)) = active {
            cancel.cancel();
        }
        {
            let mut cache = self
                .inner
                .cache
                .write()
                .expect("k3s service cache poisoned");
            cache.generation = cache.generation.wrapping_add(1);
            cache.ready = false;
            cache.load_balancers.clear();
            cache.last_error = None;
        }
        self.inner.updated.notify_waiters();
    }

    /// Returns the current `LoadBalancer` Services, reading directly from the
    /// in-memory watched snapshot when hot (`< 50 µs`).
    pub async fn get_load_balancers(&self) -> Result<Vec<KubernetesLoadBalancer>> {
        if let Some(snapshot) = {
            let cache = self.inner.cache.read().expect("k3s service cache poisoned");
            cache.ready.then(|| cache.load_balancers.clone())
        } {
            return Ok(snapshot);
        }

        let notified = self.inner.updated.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        self.ensure_watching();

        if let Some(snapshot) = {
            let cache = self.inner.cache.read().expect("k3s service cache poisoned");
            cache.ready.then(|| cache.load_balancers.clone())
        } {
            return Ok(snapshot);
        }

        tokio::time::timeout(LIST_TIMEOUT, async {
            loop {
                notified.as_mut().await;
                notified.set(self.inner.updated.notified());
                notified.as_mut().enable();

                let cache = self.inner.cache.read().expect("k3s service cache poisoned");
                if cache.ready {
                    return Ok(cache.load_balancers.clone());
                }
                if let Some(err) = &cache.last_error {
                    bail!("{err}");
                }
            }
        })
        .await
        .context("k3s API server did not answer Service list in time")?
    }
}

impl Drop for ServiceWatcher {
    fn drop(&mut self) {
        self.invalidate();
    }
}

async fn run_watch_loop(
    candidates: Vec<PathBuf>,
    inner: Arc<WatcherInner>,
    generation: u64,
    cancel: CancellationToken,
) {
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let creds = match KubeCredentials::from_candidates(&candidates) {
            Ok(c) => c,
            Err(err) => {
                record_error(&inner, generation, format!("{err:#}"));
                if sleep_or_cancel(&cancel, RETRY_BACKOFF).await {
                    return;
                }
                continue;
            }
        };

        let mut state = match tokio::select! {
            () = cancel.cancelled() => return,
            res = fetch_service_list(&creds) => res,
        } {
            Ok(s) => s,
            Err(err) => {
                record_error(&inner, generation, format!("{err:#}"));
                if sleep_or_cancel(&cancel, RETRY_BACKOFF).await {
                    return;
                }
                continue;
            }
        };
        publish_snapshot(&inner, generation, state.snapshot());

        loop {
            if cancel.is_cancelled() {
                return;
            }
            if let Ok(fresh) = KubeCredentials::from_candidates(&candidates)
                && fresh.fingerprint != creds.fingerprint
            {
                break;
            }
            match stream_watch_once(&creds, &mut state, &inner, generation, &cancel).await {
                Ok(WatchStep::ContinueWatch) => {}
                Ok(WatchStep::RelistNow) => break,
                Err(err) => {
                    record_error(&inner, generation, format!("{err:#}"));
                    if sleep_or_cancel(&cancel, RETRY_BACKOFF).await {
                        return;
                    }
                    break;
                }
            }
        }
    }
}

enum WatchStep {
    ContinueWatch,
    RelistNow,
}

fn publish_snapshot(inner: &WatcherInner, generation: u64, snapshot: Vec<KubernetesLoadBalancer>) {
    let mut cache = inner.cache.write().expect("k3s service cache poisoned");
    if cache.generation != generation {
        return;
    }
    cache.ready = true;
    cache.last_error = None;
    cache.load_balancers = snapshot;
    drop(cache);
    inner.updated.notify_waiters();
}

fn record_error(inner: &WatcherInner, generation: u64, err: String) {
    let mut cache = inner.cache.write().expect("k3s service cache poisoned");
    if cache.generation != generation {
        return;
    }
    cache.ready = false;
    cache.last_error = Some(err);
    drop(cache);
    inner.updated.notify_waiters();
}

async fn sleep_or_cancel(cancel: &CancellationToken, duration: Duration) -> bool {
    tokio::select! {
        () = cancel.cancelled() => true,
        () = tokio::time::sleep(duration) => false,
    }
}

async fn open_http1(
    creds: &KubeCredentials,
) -> Result<hyper::client::conn::http1::SendRequest<Empty<Bytes>>> {
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(creds.addr))
        .await
        .context("connect to k3s API timed out")?
        .with_context(|| format!("connect to k3s API {}", creds.addr))?;
    let _ = tcp.set_nodelay(true);
    let connector = TlsConnector::from(Arc::clone(&creds.tls_config));
    let tls = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connector.connect(creds.server_name.clone(), tcp),
    )
    .await
    .context("k3s TLS handshake timed out")?
    .context("k3s TLS handshake failed")?;
    let (sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .context("k3s HTTP/1.1 handshake failed")?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(sender)
}

fn build_get(creds: &KubeCredentials, path_and_query: &str) -> Result<Request<Empty<Bytes>>> {
    let mut builder = Request::builder()
        .method("GET")
        .uri(path_and_query)
        .header(hyper::header::HOST, &creds.host_header)
        .header(hyper::header::ACCEPT, "application/json");
    if let Some(token) = &creds.bearer_token {
        builder = builder.header(hyper::header::AUTHORIZATION, format!("Bearer {token}"));
    }
    Ok(builder.body(Empty::new())?)
}

async fn fetch_service_list(creds: &KubeCredentials) -> Result<ServiceWatchState> {
    let mut sender = open_http1(creds).await?;
    let req = build_get(creds, "/api/v1/services")?;
    let resp = tokio::time::timeout(CONNECT_TIMEOUT, sender.send_request(req))
        .await
        .context("GET /api/v1/services timed out")?
        .context("GET /api/v1/services failed")?;
    let status = resp.status();
    let body = tokio::time::timeout(CONNECT_TIMEOUT, resp.into_body().collect())
        .await
        .context("reading ServiceList body timed out")?
        .context("reading ServiceList body failed")?
        .to_bytes();
    if !status.is_success() {
        bail!(
            "GET /api/v1/services returned {status}: {}",
            String::from_utf8_lossy(&body).trim()
        );
    }
    ServiceWatchState::from_service_list(&body).context("decode k3s ServiceList JSON")
}

async fn stream_watch_once(
    creds: &KubeCredentials,
    state: &mut ServiceWatchState,
    inner: &WatcherInner,
    generation: u64,
    cancel: &CancellationToken,
) -> Result<WatchStep> {
    let mut sender = open_http1(creds).await?;
    let uri = format!(
        "/api/v1/services?watch=true&allowWatchBookmarks=true&timeoutSeconds={WATCH_TIMEOUT_SECS}&resourceVersion={}",
        state.resource_version()
    );
    let req = build_get(creds, &uri)?;
    let resp = tokio::time::timeout(CONNECT_TIMEOUT, sender.send_request(req))
        .await
        .context("watch /api/v1/services timed out")?
        .context("watch /api/v1/services failed")?;
    if resp.status() == hyper::StatusCode::GONE {
        return Ok(WatchStep::RelistNow);
    }
    if !resp.status().is_success() {
        bail!("watch /api/v1/services returned {}", resp.status());
    }

    let mut body = resp.into_body();
    let mut buf = Vec::with_capacity(4096);
    loop {
        let next = tokio::select! {
            () = cancel.cancelled() => return Ok(WatchStep::ContinueWatch),
            frame = body.frame() => frame,
        };
        let Some(frame) = next else {
            return Ok(WatchStep::ContinueWatch);
        };
        let frame = frame.context("read k3s Service watch stream")?;
        let Ok(chunk) = frame.into_data() else {
            continue;
        };
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let trimmed = line.trim_ascii();
            if trimmed.is_empty() {
                continue;
            }
            match state.apply_watch_event(trimmed) {
                Ok(WatchOutcome::Changed) => publish_snapshot(inner, generation, state.snapshot()),
                Ok(WatchOutcome::Unchanged) => {}
                Ok(WatchOutcome::RelistRequired) | Err(_) => return Ok(WatchStep::RelistNow),
            }
        }
    }
}
