//! Optional TLS support for the HTTP server (`--tls-cert` / `--tls-key`).
//!
//! Two local [`Listener`] wrappers (`NoDelayListener` for plain HTTP,
//! `TlsListener` wrapping it for HTTPS) keep the whole axum stack intact. The
//! client peer address is carried in the local `PeerInfo` connect-info type so
//! the auth rate limiter (`ConnectInfo<PeerInfo>`) works on both paths.
//!
//! Neither wrapper may ever panic and neither may block the accept loop (已知坑
//! 114): `[profile.release] panic = "abort"`, and axum accepts connections
//! **serially**, so one `panic!` on EMFILE — or one client that opens a TCP
//! connection and never sends a ClientHello — takes the whole server down /
//! freezes the whole listener.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener as TokioTcpListener;
use tokio_rustls::server::TlsStream;
use tokio_rustls::TlsAcceptor;

/// How long a client may take to complete the TLS handshake before its
/// connection is dropped.
///
/// axum accepts connections **serially**, so one client that opens the TCP
/// connection and never sends a `ClientHello` (a port scan, `nc -z`, a broken
/// middlebox) would otherwise stop the whole HTTPS listener from accepting
/// anything else — indefinitely. 10 s is far beyond a healthy handshake on a
/// slow link, and the timed-out connection is simply dropped so the next one
/// can be served.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Back-off before retrying `accept` after a *listener-level* error.
///
/// `accept(2)` can fail with `EMFILE`/`ENFILE`/`ENOMEM` while the listening
/// socket itself is perfectly fine; those clear once descriptors/memory are
/// released, so the listener must keep trying (slowly) instead of exiting.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Whether an `accept` failure is about the connection being accepted (the
/// peer vanished mid-handshake, or the call was interrupted) rather than about
/// the listener. Those are routine under normal traffic and are retried at
/// once and silently: on Linux `ECONNABORTED` (103) maps to
/// [`ErrorKind::ConnectionAborted`], `ECONNRESET` (104) to
/// [`ErrorKind::ConnectionReset`] and `EINTR` (4) to
/// [`ErrorKind::Interrupted`].
fn is_connection_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::ConnectionAborted | ErrorKind::ConnectionReset | ErrorKind::Interrupted
    )
}

/// Connect info carrying the client peer address. A local type (not
/// `SocketAddr`) so the orphan rule allows implementing [`Connected`] for our
/// own listeners without conflicting with axum's `SocketAddr` impls.
#[derive(Clone, Debug)]
pub struct PeerInfo(pub SocketAddr);

/// Load a rustls server config from PEM certificate and private key files.
///
/// PEM parsing comes from `rustls-pki-types` itself (upstream retired the
/// separate `rustls-pemfile` crate into it); `PemObject` handles every private
/// key encoding rustls accepts (PKCS#1 / PKCS#8 / SEC1), so no manual
/// `BufReader` juggling is needed.
pub fn load_server_config(cert_path: &Path, key_path: &Path) -> Result<ServerConfig> {
    let certs = CertificateDer::pem_file_iter(cert_path)
        .with_context(|| format!("open TLS cert {}", cert_path.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("parse TLS certificate")?;
    let key = PrivateKeyDer::from_pem_file(key_path)
        .with_context(|| format!("parse TLS private key {}", key_path.display()))?;
    // Use the ring provider explicitly (no reliance on a process-default
    // provider having been installed; ring is already a dependency via russh).
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("TLS protocol versions")?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("build TLS server config")?;
    Ok(config)
}

/// A [`Listener`] that sets `TCP_NODELAY` on each accepted stream (replaces the
/// axum `tap_io` wrapper, which would conflict with the [`Connected`] impls
/// below).
pub struct NoDelayListener {
    inner: TokioTcpListener,
}

impl NoDelayListener {
    /// Wrap a `TcpListener`, applying `TCP_NODELAY` to every accepted stream.
    pub fn new(inner: TokioTcpListener) -> Self {
        Self { inner }
    }
}

impl Listener for NoDelayListener {
    type Addr = SocketAddr;
    type Io = tokio::net::TcpStream;

    /// Accept the next connection, **never panicking** (axum's
    /// [`Listener::accept`] is infallible by contract).
    ///
    /// The old `unwrap_or_else(|_| panic!(...))` was a process-killer: the
    /// release profile builds with `panic = "abort"`, so a single routine
    /// failure while accepting — `EMFILE` under descriptor pressure or a peer
    /// that disconnects between `accept(2)` returning and the stream being
    /// handed over (`ECONNABORTED`) — aborted the entire server. Now a
    /// connection-level error is retried immediately (it says nothing about
    /// the listener), and any other error is logged and retried after a short
    /// delay, so a transient resource shortage slows the listener instead of
    /// taking the process down.
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    if let Err(err) = stream.set_nodelay(true) {
                        tracing::debug!("failed to set TCP_NODELAY: {err:#}");
                    }
                    return (stream, addr);
                }
                Err(err) if is_connection_error(&err) => continue,
                Err(err) => {
                    tracing::error!(?err, "TCP accept failed, retrying shortly");
                    tokio::time::sleep(ACCEPT_RETRY_DELAY).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Maximum number of concurrent in-flight TLS handshakes. Moving handshakes
/// out of axum's serial accept loop stops a single stalled TCP peer from
/// blocking all legitimate HTTPS clients for `TLS_HANDSHAKE_TIMEOUT`.
const MAX_CONCURRENT_TLS_HANDSHAKES: usize = 64;

/// A [`Listener`] that wraps each accepted stream in a TLS session. axum 0.8's
/// [`Listener::accept`] is infallible, so a TLS handshake failure (a plaintext
/// client hitting the TLS port) simply accepts the next connection.
pub struct TlsListener<L: Listener> {
    inner: Option<L>,
    local_addr: Option<L::Addr>,
    acceptor: TlsAcceptor,
    ready_rx: Option<tokio::sync::mpsc::Receiver<(TlsStream<L::Io>, L::Addr)>>,
    accept_task: Option<tokio::task::JoinHandle<()>>,
}

impl<L: Listener> Drop for TlsListener<L> {
    fn drop(&mut self) {
        if let Some(handle) = self.accept_task.take() {
            handle.abort();
        }
    }
}

impl<L: Listener> TlsListener<L> {
    /// Wrap a listener with a TLS server configuration.
    pub fn new(inner: L, config: ServerConfig) -> Self {
        let local_addr = inner.local_addr().ok();
        Self {
            inner: Some(inner),
            local_addr,
            acceptor: TlsAcceptor::from(Arc::new(config)),
            ready_rx: None,
            accept_task: None,
        }
    }
}

impl<L> Listener for TlsListener<L>
where
    L: Listener,
    L::Addr: Clone,
{
    type Addr = L::Addr;
    type Io = TlsStream<L::Io>;

    /// Accept the next connection whose TLS handshake has completed.
    ///
    /// Handshakes run concurrently in bounded background tasks (up to
    /// [`MAX_CONCURRENT_TLS_HANDSHAKES`]), each capped by
    /// [`TLS_HANDSHAKE_TIMEOUT`], so a peer that opens TCP and never sends a
    /// `ClientHello` cannot stall other HTTPS clients.
    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        if self.ready_rx.is_none() {
            let mut inner = self
                .inner
                .take()
                .expect("TlsListener inner already started");
            let acceptor = self.acceptor.clone();
            let (tx, rx) = tokio::sync::mpsc::channel(MAX_CONCURRENT_TLS_HANDSHAKES);
            let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_TLS_HANDSHAKES));
            let handle = tokio::spawn(async move {
                loop {
                    let Ok(permit) = Arc::clone(&sem).acquire_owned().await else {
                        break;
                    };
                    let (raw, addr) = inner.accept().await;
                    let acceptor = acceptor.clone();
                    let tx = tx.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(raw))
                            .await
                        {
                            Ok(Ok(tls)) => {
                                let _ = tx.send((tls, addr)).await;
                            }
                            Ok(Err(err)) => {
                                tracing::debug!(?err, "TLS handshake failed");
                            }
                            Err(_) => {
                                tracing::debug!("TLS handshake timed out");
                            }
                        }
                    });
                }
            });
            self.ready_rx = Some(rx);
            self.accept_task = Some(handle);
        }

        let rx = self.ready_rx.as_mut().expect("ready_rx initialized");
        match rx.recv().await {
            Some(pair) => pair,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        if let Some(inner) = &self.inner {
            return inner.local_addr();
        }
        self.local_addr
            .clone()
            .ok_or_else(|| std::io::Error::other("TLS listener local_addr unavailable"))
    }
}

/// Provide the peer address on the plain HTTP path.
impl Connected<IncomingStream<'_, NoDelayListener>> for PeerInfo {
    fn connect_info(stream: IncomingStream<'_, NoDelayListener>) -> Self {
        PeerInfo(*stream.remote_addr())
    }
}

/// Provide the peer address on the TLS path.
impl<L> Connected<IncomingStream<'_, TlsListener<L>>> for PeerInfo
where
    L: Listener<Addr = SocketAddr>,
{
    fn connect_info(stream: IncomingStream<'_, TlsListener<L>>) -> Self {
        PeerInfo(*stream.remote_addr())
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use super::*;

    /// axum's `Listener::accept` is infallible, and the release profile builds
    /// with `panic = "abort"`: the old `unwrap_or_else(|_| panic!(…))` turned
    /// one routine `EMFILE`/`ECONNABORTED` into a whole-process abort. A
    /// connection-level error must be retried without sleeping or panicking.
    #[test]
    fn connection_errors_are_retried_immediately() {
        for kind in [
            ErrorKind::ConnectionAborted,
            ErrorKind::ConnectionReset,
            ErrorKind::Interrupted,
        ] {
            assert!(
                is_connection_error(&std::io::Error::from(kind)),
                "{kind:?} is about the connection, not the listener"
            );
        }
    }

    /// `EMFILE`/`ENFILE`/`ENOMEM` say nothing about the listening socket: the
    /// listener must back off and keep accepting, never exit or panic.
    #[test]
    fn listener_level_errors_take_the_retry_path() {
        for kind in [
            ErrorKind::Other,       // EMFILE / ENFILE on Linux
            ErrorKind::OutOfMemory, // ENOMEM
            ErrorKind::PermissionDenied,
        ] {
            assert!(
                !is_connection_error(&std::io::Error::from(kind)),
                "{kind:?} must not be treated as a per-connection error"
            );
        }
    }

    /// The TLS handshake deadline is bounded and far above a healthy handshake,
    /// so a silent port scan cannot hold axum's serial accept loop.
    #[test]
    fn handshake_timeout_is_bounded() {
        assert_eq!(TLS_HANDSHAKE_TIMEOUT, Duration::from_secs(10));
        assert!(TLS_HANDSHAKE_TIMEOUT > Duration::from_secs(1));
    }

    /// The type wiring the listener wrappers rely on: both accept the peer
    /// address through `PeerInfo` (the auth rate limiter's `ConnectInfo`).
    #[test]
    fn peer_info_wraps_the_socket_addr() {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 2223));
        assert_eq!(PeerInfo(addr).0, addr);
    }
}
