//! Reusable SFTP connection pool with a cached browse probe.
//!
//! The SFTP transport is an [`openssh_sftp_client::Sftp`] built over a
//! **russh** SSH channel (`request_subsystem("sftp")`). Because the pool
//! authenticates through `crate::ssh::connect`, the terminal, SFTP and SOCKS5
//! paths all share the same proxy / jump / MAC / key rules, and the browse
//! probe (`pwd; id -un`) runs on the **same connection** as the SFTP
//! subsystem (已知坑 31).

use std::future::Future;
use std::num::NonZeroUsize;
use std::sync::Arc;

use anyhow::{Context, Result};
use openssh_sftp_client::{Sftp, SftpOptions};
use tokio::sync::{Mutex, OnceCell};

use crate::config::ConfigStore;
use crate::ssh::{self, SshHandler};
use crate::web::protocol::ServerConfig;

/// The cached result of a connect + probe (`Arc<Sftp>`, login dir, user),
/// shared through the single-flight cell. The error side is an [`Arc`] because
/// the cell's result is handed to every waiter and `anyhow::Error` is not
/// cloneable.
type Probe = (Arc<Sftp>, String, String);
type ProbeResult = std::result::Result<Probe, Arc<SftpConnectError>>;

/// A reusable SFTP connection to a remote server, together with the cached
/// browsing probe (login directory + user) gathered on the same connection.
/// `config` (when present) enables SSH host-key verification on the underlying
/// connection (TOFU, 安全审查 H2).
#[derive(Clone)]
pub struct SftpPool {
    /// The live connection (fast path, read under the lock).
    inner: Arc<Mutex<Option<Probe>>>,
    /// The single in-flight connect. When the cache is cold, concurrent callers
    /// all wait on this cell instead of each opening (and discarding) their own
    /// SSH connection — see [`SftpPool::client_probe`].
    connecting: Arc<Mutex<Option<Arc<OnceCell<ProbeResult>>>>>,
    config: Option<Arc<ConfigStore>>,
}

impl Default for SftpPool {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            connecting: Arc::new(Mutex::new(None)),
            config: None,
        }
    }
}

/// Upper bound on how long establishing an SFTP connection may take. Without
/// this, a stalled proxy / jump tunnel hangs forever (russh's connect has no
/// built-in timeout) and blocks every subsequent SFTP operation for the shell.
/// Shared with the SSH shell and SOCKS5 tunnel paths
/// (`ssh::SSH_CONNECT_TIMEOUT`).
const CONNECT_TIMEOUT: std::time::Duration = crate::ssh::SSH_CONNECT_TIMEOUT;

/// How long the SFTP client may hold outgoing requests before flushing them
/// into one SSH packet. **Not zero, and that is a throughput decision** (已知坑
/// 104).
///
/// Every queued request costs ~0.6 ms of single-core CPU in the SSH transport
/// here, and one request per packet is what that buys: measured on the 201 box
/// over loopback (no network at all), a 64 MiB upload through this very code
/// path ran at **28 MiB/s with `flush_interval(0)` and 42 MiB/s at 2 ms**
/// (+47%), while OpenSSH's own `sftp put` on the same link did 197 MiB/s. The
/// cost is up to 2 ms of extra latency per *round of requests*: a directory
/// listing (open + readdir… + close) went from 3.2 ms to ~6 ms. That is
/// invisible next to a real network round trip and far cheaper than losing half
/// the upload throughput. 4 ms was slower (36 MiB/s): the queue then waits
/// longer than it takes to drain.
const SFTP_FLUSH_INTERVAL: std::time::Duration = std::time::Duration::from_millis(2);

/// Coalescing write buffer on the SFTP SSH channel.
///
/// `russh::ChannelTx` does not implement `poll_write_vectored`, so writing an
/// SFTP request directly (a ~25-byte header `Bytes` followed by a 256 KiB
/// payload `Bytes` in `write_zero_copy`) would turn every small SFTP header
/// into its own encrypted SSH packet. Wrapping `channel.make_writer()` in a
/// `BufWriter` larger than one 256 KiB piece lets `openssh-sftp-client`'s
/// `flush_task` (which calls `writer.flush().await` after every batch) pack
/// headers and payloads into full 32 KiB SSH packets, while avoiding the
/// `BiLock` contention of `tokio::io::split(channel.into_stream())`.
const SFTP_WRITE_BUF_BYTES: usize = 512 * 1024;

/// Initial read buffer for `openssh-sftp-client`'s `ReadEnd` (default is only
/// 1 KiB). Sizing it to one 256 KiB SFTP piece reduces extra fill calls when
/// draining streaming reads.
const SFTP_READ_BUF_BYTES: NonZeroUsize = match NonZeroUsize::new(256 * 1024) {
    Some(n) => n,
    None => unreachable!(),
};

/// Error of a combined SFTP connect + probe, so the caller can tell an SSH
/// transport/authentication failure from an SFTP-permission failure.
pub enum SftpConnectError {
    /// The SSH connection could not be established (network, auth, tunnel…).
    Connect(anyhow::Error),
    /// SSH authentication worked but the SFTP subsystem is unavailable; the
    /// identified user is known (used for the "no SFTP permission" notice).
    NoSftp {
        /// The login user that authenticated successfully.
        user: String,
        /// The SFTP subsystem error.
        error: anyhow::Error,
    },
}

impl From<anyhow::Error> for SftpConnectError {
    fn from(err: anyhow::Error) -> Self {
        SftpConnectError::Connect(err)
    }
}

impl std::fmt::Display for SftpConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SftpConnectError::Connect(err) => write!(f, "{err:#}"),
            SftpConnectError::NoSftp { user, error } => write!(f, "{user}: {error:#}"),
        }
    }
}

impl SftpConnectError {
    /// Flatten to the underlying `anyhow` error, dropping the
    /// `Connect`/`NoSftp` distinction. Used by callers that only report the
    /// failure text (the shell-history reader) instead of handling the two
    /// classes differently.
    pub(crate) fn into_error(self) -> anyhow::Error {
        match self {
            SftpConnectError::Connect(err) | SftpConnectError::NoSftp { error: err, .. } => err,
        }
    }
}

impl SftpPool {
    /// A pool that passes the config store (host-key TOFU) to every SSH
    /// connect.
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
            connecting: Arc::new(Mutex::new(None)),
            config: Some(config),
        }
    }

    /// Get (or lazily establish) a connected SFTP client for the server.
    ///
    /// The connection is established **outside** the pool lock, so a slow or
    /// hanging connect never blocks other operations for the same shell.
    pub(crate) async fn client(&self, server: &ServerConfig) -> Result<Arc<Sftp>> {
        self.client_probe(server)
            .await
            .map(|(client, _, _)| client)
            .map_err(|err| match err {
                SftpConnectError::Connect(err) | SftpConnectError::NoSftp { error: err, .. } => err,
            })
    }

    /// Get (or lazily establish) a connected SFTP client, also probing the
    /// login directory and user **over the same SSH connection** — previously
    /// this was a separate SSH handshake, so opening a server's file list
    /// paid two round-trips before the first listing appeared.
    ///
    /// The probe result is cached next to the client; a warm pool answers
    /// instantly with no reconnection.
    ///
    /// **Single-flight**: a cold pool performs one connect for all concurrent
    /// callers. Without it, a target that is unreachable turned N simultaneous
    /// first calls (the file manager's path-bar autocomplete fires one
    /// `sftp_suggest` per keystroke) into N SSH handshakes, each waiting out
    /// `CONNECT_TIMEOUT`, with only one of the results ever stored. The first
    /// caller publishes its result into a shared [`OnceCell`]; the others await
    /// that cell and take the same outcome — success *and* failure.
    pub(crate) async fn client_probe(
        &self,
        server: &ServerConfig,
    ) -> Result<Probe, SftpConnectError> {
        // Fast path: reuse an existing connection and its probe. A warm pool
        // takes no other lock, exactly as before.
        {
            let guard = self.inner.lock().await;
            if let Some((client, cwd, user)) = guard.as_ref() {
                return Ok((client.clone(), cwd.clone(), user.clone()));
            }
        }

        // Cold: join the in-flight connect, or start one and publish it.
        let cell = {
            let mut slot = self.connecting.lock().await;
            // Re-check under the connect lock: the previous connect may have
            // finished between the fast-path check above and this lock, and
            // starting a second handshake for an already-warm pool is exactly
            // what this lock exists to prevent.
            {
                let guard = self.inner.lock().await;
                if let Some((client, cwd, user)) = guard.as_ref() {
                    return Ok((client.clone(), cwd.clone(), user.clone()));
                }
            }
            match slot.as_ref() {
                Some(cell) => cell.clone(),
                None => {
                    let cell = Arc::new(OnceCell::new());
                    *slot = Some(Arc::clone(&cell));
                    cell
                }
            }
        };
        // Whoever wins the race to initialize runs the connect; everyone else
        // awaits the same result. `get_or_init` cannot be cancelled halfway, so
        // the cell is always initialized once this returns.
        let outcome = cell
            .get_or_init(|| async {
                let result = tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    open_sftp_probe(server, self.config.as_deref()),
                )
                .await
                .map_err(|_| {
                    SftpConnectError::Connect(anyhow::anyhow!(
                        "SFTP 连接超时（{CONNECT_TIMEOUT:?}）"
                    ))
                })
                .and_then(|result| result);
                match result {
                    Ok((client, cwd, user)) => {
                        *self.inner.lock().await =
                            Some((Arc::clone(&client), cwd.clone(), user.clone()));
                        Ok((client, cwd, user))
                    }
                    Err(err) => Err(Arc::new(err)),
                }
            })
            .await
            .clone();
        // Drop the shared slot without dropping a *newer* connect that a
        // concurrent `invalidate` may have started (same pointer check).
        {
            let mut slot = self.connecting.lock().await;
            if slot
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &cell))
            {
                *slot = None;
            }
        }
        outcome.map_err(|err| match Arc::try_unwrap(err) {
            Ok(err) => err,
            // Other waiters still hold the shared error: re-classify by text
            // rather than cloning (the class only drives the notice wording).
            Err(shared) => SftpConnectError::Connect(anyhow::anyhow!("{shared}")),
        })
    }

    /// Return the currently cached SFTP client without connecting.
    ///
    /// Used by the upload handle cache to detect when [`Self::invalidate`]
    /// replaced the underlying connection between consecutive chunks.
    pub(crate) async fn current_client(&self) -> Option<Arc<Sftp>> {
        self.inner
            .lock()
            .await
            .as_ref()
            .map(|(client, _, _)| Arc::clone(client))
    }

    /// Drop any cached connection (e.g. on error). Dropping the [`Sftp`] also
    /// ends its read/flush tasks and closes the underlying SSH channel.
    pub(crate) async fn invalidate(&self) {
        // Take the client out of the pool before dropping it. Dropping while
        // holding the pool lock would make a slow runtime shutdown serialize
        // every later SFTP operation unnecessarily.
        self.inner.lock().await.take();
        // Also drop any in-flight connect: it was started against the broken
        // connection state, and a caller arriving now should start fresh (the
        // waiters on the old cell still get its result, as they must).
        self.connecting.lock().await.take();
    }
}

/// Establish a fresh authenticated SFTP session for a server and, on the same
/// SSH connection, probe the login directory and user (`pwd; id -un`).
///
/// The SFTP identity is **always** the configured user — a terminal's
/// `su`/`sudo` state never crosses SSH connections and is only followed when
/// the startup snippet declares it explicitly. Probing here removes two
/// extra SSH handshakes from the old design (one probe connection + one
/// permission-check connection before the pool's first listing connection).
///
/// The russh `Handle` may be dropped once the two channels are open: each
/// channel holds its own `Arc<Session>`, so the connection stays alive as
/// long as the [`Sftp`] (which owns the split channel stream) does.
pub async fn open_sftp_probe(
    server: &ServerConfig,
    host_keys: Option<&ConfigStore>,
) -> Result<(Arc<Sftp>, String, String), SftpConnectError> {
    let handle = ssh::connect(server, host_keys)
        .await
        .map_err(SftpConnectError::Connect)?;

    // One connection, two channels: probe (`pwd; id -un`) and the SFTP
    // subsystem run **in parallel**, so the first file-manager open pays a
    // single round-trip for both instead of two serial ones (matters on
    // high-latency remote hosts). The flush interval is a throughput knob, not
    // a latency one — see [`SFTP_FLUSH_INTERVAL`].
    let target_key = server.target_key();
    let is_windows =
        ssh::detect_remote_os_cached(&target_key, &handle).await == ssh::RemoteOs::Windows;
    let (probe_res, sftp_res) = tokio::join!(probe_dir_user(&handle, is_windows), async {
        let channel = handle.channel_open_session().await.map_err(|e| {
            SftpConnectError::Connect(anyhow::anyhow!("open SFTP channel failed: {e}"))
        })?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| SftpConnectError::NoSftp {
                user: String::new(),
                error: anyhow::anyhow!("SFTP subsystem failed: {e}"),
            })?;
        // Lock-free channel split: `make_writer()` returns an independent
        // `ChannelTx` (`AsyncWrite + 'static`), and `into_stream()` owns the
        // `ChannelCloseOnDrop` guard for `read_half`. Wrapping the writer in
        // `BufWriter` coalesces SFTP headers + payloads into full SSH packets
        // (see [`SFTP_WRITE_BUF_BYTES`]).
        let write_half =
            tokio::io::BufWriter::with_capacity(SFTP_WRITE_BUF_BYTES, channel.make_writer());
        let read_half = channel.into_stream();
        Sftp::new(
            write_half,
            read_half,
            SftpOptions::default()
                .flush_interval(SFTP_FLUSH_INTERVAL)
                .responses_buffer_size(SFTP_READ_BUF_BYTES),
        )
        .await
        .map_err(|e| SftpConnectError::NoSftp {
            user: String::new(),
            error: anyhow::anyhow!("SFTP handshake failed: {e}"),
        })
    });

    let (cwd, user) = probe_res.map_err(SftpConnectError::Connect)?;
    let sftp = match sftp_res {
        Ok(sftp) => sftp,
        // Fill in the probed user for the "no SFTP permission" notice (the
        // parallel branch doesn't know it yet).
        Err(SftpConnectError::NoSftp { user: u0, error }) if u0.is_empty() => {
            return Err(SftpConnectError::NoSftp { user, error })
        }
        Err(err) => return Err(err),
    };

    Ok((Arc::new(sftp), cwd, user))
}

/// Run `pwd; printf '\nUSER=%s\n' "$(id -un)"` over an exec channel and parse
/// the login directory and user.
async fn probe_dir_user(
    handle: &russh::client::Handle<SshHandler>,
    is_windows: bool,
) -> Result<(String, String), anyhow::Error> {
    use crate::ssh::ChannelEvent;

    let mut channel = handle.channel_open_session().await?;
    if is_windows {
        let cmd = crate::ssh::ps_encoded_cmd(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;Write-Output $PWD.Path;Write-Output \
             ('USER='+$env:USERNAME)",
        );
        channel.exec(true, cmd).await?;
    } else {
        channel
            .exec(true, "pwd; printf '\\nUSER=%s\\n' \"$(id -un)\"")
            .await?;
    }
    const MAX_PROBE_BYTES: usize = 64 * 1024;
    let mut output = Vec::new();
    loop {
        match crate::ssh::channel_event(channel.wait().await) {
            ChannelEvent::Data(data) => {
                let room = MAX_PROBE_BYTES.saturating_sub(output.len());
                if room > 0 {
                    output.extend_from_slice(&data[..data.len().min(room)]);
                }
                if output.len() >= MAX_PROBE_BYTES {
                    break;
                }
            }
            ChannelEvent::Closed => break,
            _ => {}
        }
    }
    let (cwd, user) = parse_probe_output(&String::from_utf8_lossy(&output))?;
    let cwd = if is_windows && crate::utils::is_windows_drive_path(&cwd) {
        crate::utils::normalize_windows_sftp_path(&cwd)
    } else {
        cwd
    };
    Ok((cwd, user))
}

/// Parse the output of the `pwd; printf '\nUSER=%s\n' "$(id -un)"` probe.
fn parse_probe_output(text: &str) -> Result<(String, String), anyhow::Error> {
    let mut cwd = String::new();
    let mut user = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("USER=") {
            user = rest.trim().to_string();
        } else if !line.trim().is_empty() && !line.starts_with('$') {
            cwd = line.trim().to_string();
        }
    }
    if cwd.is_empty() {
        return Err(anyhow::anyhow!("SSH 探测未能读取工作目录"));
    }
    Ok((cwd, user))
}

/// Run a remote SFTP operation against the pool's client and give the failure a
/// `label` context.
///
/// The cached connection is dropped **unless** the failure is a per-operation
/// SFTP rejection (`no such directory`, `permission denied`, `rename` onto an
/// existing name …) — those are normal answers from a healthy server, and
/// dropping the pool for them made every mis-typed directory pay a fresh SSH
/// handshake. Anything else (I/O error, broken channel, dead background task,
/// or an error whose type was already flattened to text) still invalidates, so
/// a half-dead connection is cleaned up as before (已知坑 20/25).
pub(crate) async fn with_remote<T, E, Fut>(
    pool: &SftpPool,
    server: &ServerConfig,
    label: &'static str,
    f: impl FnOnce(Arc<Sftp>) -> Fut,
) -> Result<T>
where
    E: Into<anyhow::Error>,
    Fut: Future<Output = std::result::Result<T, E>>,
{
    let client = pool.client(server).await?;
    match f(client).await {
        Ok(value) => Ok(value),
        Err(err) => {
            let err = err.into();
            if !is_operation_error(&err) {
                pool.invalidate().await;
            }
            Err(err).context(label)
        }
    }
}

/// Whether an SFTP failure is a **per-operation** rejection rather than a
/// transport problem.
///
/// Only the typed `SftpError` reply (and a stale response id, which the crate
/// documents as ignorable) qualify: the connection is fine and the server
/// simply refused this request. Everything unclassifiable counts as a
/// transport failure — invalidating one connection too many only costs a
/// reconnect, while keeping a dead one makes the file manager hang until the
/// 30 s operation timeout.
pub(crate) fn is_operation_error(err: &anyhow::Error) -> bool {
    use openssh_sftp_client::Error as E;
    match err.downcast_ref::<E>() {
        Some(E::SftpError(..)) | Some(E::InvalidResponseId { .. }) => true,
        Some(_) => false,
        // The error was flattened to a string somewhere below (some helpers
        // format the SFTP error); be conservative and reconnect.
        None => false,
    }
}
