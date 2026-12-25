//! Core logic for a single sshweb session, which directly owns its terminal
//! processes.
//!
//! Each incoming WebSocket connection attaches to a [`Session`] identified by
//! a stable key (the URL path). Sessions survive connection drops so a browser
//! refresh reconnects to the same terminal processes; a session with no
//! attached clients is reclaimed after an idle timeout (see
//! `ServerState::reclaim_idle`).
//!
//! Shell lifecycle, input routing and stats live here; SFTP orchestration is
//! in [`sftp_ops`] (remote = openssh-sftp-client pool + hard timeout, local =
//! blocking `std::fs` on a background thread), and the shell-history reader
//! behind 「命令片段」 is in [`history`].

mod history;
mod sftp_ops;
mod upload;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{bail, Result};
use parking_lot::{Mutex, RwLock};
use sftp_ops::WriteOp;
use sshweb_core::{IdCounter, Sid};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use upload::{RemoteUploadManager, MAX_UPLOAD_WINDOW_PIECES};

use crate::config::ConfigStore;
use crate::runner::{serial_task, shell_task, ssh_task, telnet_task, ShellData};
use crate::sftp::{ContainerPool, SftpPool};
use crate::utils::{self, Shutdown};
use crate::web::protocol::{ContainerTarget, ServerConfig, WsServer, WsWinsize};

/// Per-connection outbound queue capacity (坑 13: bounded, non-blocking sends).
const SUBSCRIBER_CAPACITY: usize = 512;
/// How often a full **input** queue may be reported to the clients. The queue
/// is tiny (16 entries) and refills immediately while the shell is not
/// draining its PTY, so without this a blocked terminal would emit one error
/// message per keystroke.
const INPUT_BACKLOG_REPORT: std::time::Duration = std::time::Duration::from_secs(2);
/// Terminal output retained per shell for replay after a reconnect. Oldest
/// bytes are dropped past this bound.
const TERMINAL_BUFFER_BYTES: usize = 1 << 20; // 1 MiB
/// Bounded capacity of the per-session file-write FIFO (安全审查 M4). A
/// malicious client spamming `sftpWriteAt`/`sftpWrite` can no longer grow
/// memory without bound; when the queue is full the write is rejected with an
/// error instead of being silently dropped (known pitfall 19).
///
/// Counted in *ops*, so the memory bound is this times the client's chunk size
/// (4 MiB, see `UPLOAD_CHUNK`): 64 keeps a fully flooded queue under a few
/// hundred MB while leaving far more headroom than the client uses (it keeps
/// one chunk in flight, so the queue depth is 1 or 2).
const WRITE_QUEUE_CAP: usize = 64;
/// Cap on the per-session set of paths with an in-flight chunked upload, used
/// to refuse an editor save that would race the upload (see the write worker
/// in [`Session::new`]). Past this many concurrent uploads the guard is
/// dropped rather than letting the bookkeeping grow without bound (安全审查
/// M4).
const MAX_TRACKED_UPLOADS: usize = 4096;
/// Server-side cap on open shells per session (安全审查 M4). The frontend has
/// its own lower `MAX_TERMINALS`; this is the hard limit so a malicious client
/// cannot spawn unbounded local PTY processes.
const MAX_SHELLS_PER_SESSION: usize = 64;

/// Per-shell labels of the **visible** shells, in display order — the payload
/// of [`WsServer::ShellsMeta`], used only by the attach replay.
fn meta_of(shells: &[(Sid, Shell)]) -> Vec<(Sid, String)> {
    shells
        .iter()
        .filter(|(_, shell)| !shell.hidden)
        .map(|(id, shell)| (*id, shell.label.clone()))
        .collect()
}

/// Server configs of the visible (`headless = false`,
/// [`WsServer::ShellsConfig`]) or headless ([`WsServer::HeadlessShells`])
/// shells, credentials redacted — used only by the attach replay.
fn config_of(shells: &[(Sid, Shell)], headless: bool) -> Vec<(Sid, ServerConfig)> {
    shells
        .iter()
        .filter(|(_, shell)| shell.hidden == headless)
        .filter_map(|(id, shell)| {
            shell
                .server
                .as_ref()
                .map(|cfg| (*id, redact_credentials(cfg)))
        })
        .collect()
}

/// Split a terminal ring buffer into ≤64 KiB chunks for replay, so a single
/// 1 MiB message doesn't block the client's renderer for long.
fn split_buffer(ring: &VecDeque<u8>) -> Vec<bytes::Bytes> {
    const CHUNK: usize = 64 * 1024;
    let mut chunks = Vec::new();
    let mut iter = ring.iter();
    loop {
        let take = iter.len().min(CHUNK);
        if take == 0 {
            break;
        }
        let buf: Vec<u8> = iter.by_ref().take(take).copied().collect();
        chunks.push(bytes::Bytes::from(buf));
    }
    chunks
}

/// Per-shell in-memory state, holding the channel used to send input to the
/// shell task. Kept in an ordered vector so the frontend z-order matches the
/// order in which shells were created or brought to front.
struct Shell {
    input_tx: mpsc::Sender<ShellData>,
    winsize: WsWinsize,
    /// Remote SSH server config, or `None` for a local shell.
    server: Option<ServerConfig>,
    /// Optional container attached to this shell (`docker` / `podman` /
    /// `nerdctl`), running on `server` (or locally when `server` is `None`).
    container: Option<ContainerTarget>,
    /// Reusable SFTP connection pool for remote shells.
    sftp: SftpPool,
    /// Cached SSH connection pool for remote container `exec` file operations.
    container_pool: ContainerPool,
    /// True for headless SFTP-only shells (no terminal tab, no runner task).
    hidden: bool,
    /// Latest remote host stats sampled by the stats collector task.
    stats: crate::stats::HostStats,
    /// Initial working directory this shell was created with (if any), used as
    /// the SFTP browse start when the same user identity is in use.
    cwd: Option<String>,
    /// User the terminal switched to via an interactive `su`/`sudo` seen in
    /// the terminal output (`su - root` + `Password:`). Detection only — the
    /// switched user can't be reused for a new connection.
    su_detected: Option<String>,
    /// Tab's base display title, persisted so a reconnecting client restores
    /// it (empty for shells the server spawned itself).
    label: String,
    /// Retained terminal output for replay on reconnect (oldest dropped over
    /// the bound).
    ring: VecDeque<u8>,
    /// PID of a local shell's child process, used to read its live cwd via
    /// `/proc/<pid>/cwd` (None for remote/headless shells).
    pid: Option<i32>,
}

impl Shell {
    /// Construct a shell entry with the freshly-created defaults (default
    /// winsize, empty stats, no detected `su`).
    fn new(
        input_tx: mpsc::Sender<ShellData>,
        server: Option<ServerConfig>,
        container: Option<ContainerTarget>,
        sftp: SftpPool,
        container_pool: ContainerPool,
        hidden: bool,
        cwd: Option<String>,
        label: String,
    ) -> Self {
        Self {
            input_tx,
            winsize: WsWinsize::default(),
            server,
            container,
            sftp,
            container_pool,
            hidden,
            stats: crate::stats::HostStats::default(),
            cwd,
            su_detected: None,
            label,
            ring: VecDeque::new(),
            pid: None,
        }
    }
}

/// Whether two server configs target the same SSH host (host / port / user);
/// used to share SFTP pools and reuse headless shells.
fn same_target(cfg: &ServerConfig, other: &ServerConfig) -> bool {
    cfg.host == other.host && cfg.port == other.port && cfg.username == other.username
}

/// Redact every SSH credential from a config before it is replayed to clients
/// over the session attach (安全审查 M6). The browser already holds the
/// passwords it submitted (its own `connections` store) and re-merges them by
/// target; sending them back would hand every session-attached client the
/// stored passwords for free.
///
/// **Every** secret in the config must be cleared — the password, the resolved
/// private key, every jump host's password and key, the proxy password and the
/// SOCKS5 tunnel's inbound password. The tunnel password is a credential like
/// any other: a session-attached client has no use for it (the tunnel is
/// configured from the settings page) and must not be handed it just by
/// attaching (已知坑 66).
fn redact_credentials(server: &ServerConfig) -> ServerConfig {
    let mut s = server.clone();
    s.password.clear();
    s.private_key = None;
    for host in &mut s.hosts {
        host.password.clear();
        host.private_key = None;
    }
    if let Some(proxy) = &mut s.proxy {
        proxy.password.clear();
    }
    if let Some(tunnel) = &mut s.socks5_tunnel {
        tunnel.password.clear();
    }
    s
}

/// Maximum number of headless SFTP shells allowed inside a single session
/// (keeps headless shells from exhausting the visible terminal slots).
const MAX_HEADLESS_SHELLS: usize = 32;

/// Maximum concurrent HTTP file downloads / streaming ZIP archives per session.
const MAX_CONCURRENT_DOWNLOADS: usize = 4;

/// Target filesystem for a shell: local host or remote SSH server.
///
/// Kept distinct from `Option::None` (shell does not exist / was closed) so a
/// racing or invalid `Sid` can never silently fall back to operating on the
/// local host filesystem.
pub(crate) enum ShellTarget {
    Local,
    Remote(ServerConfig, SftpPool),
    Container(Option<ServerConfig>, ContainerTarget, ContainerPool),
}

/// Which server the nav bar stats for a shell should come from.
pub enum ShellStats {
    /// Plain `/api/stats` (the machine running sshweb-server): local shells.
    Machine,
    /// Sampled on the remote SSH host, once available.
    Remote(crate::stats::HostStats),
    /// No such shell.
    Unknown,
}

/// In-memory state for a single sshweb session.
pub struct Session {
    /// Human-readable name for this session.
    name: String,

    /// Command used to launch a new terminal shell.
    shell_command: String,

    /// Encrypted config store, used to resolve saved SSH keys.
    config: Arc<ConfigStore>,

    /// Open shells, in display order (frontmost last).
    shells: RwLock<Vec<(Sid, Shell)>>,

    /// Atomic counter to get new, unique shell IDs.
    counter: IdCounter,

    /// Broadcast subscribers — one per attached WebSocket. Sending is
    /// non-blocking so terminal output cannot stall the session task
    /// (坑 13: a slow client has its messages dropped, never blocks others).
    subscribers: RwLock<Vec<(usize, mpsc::Sender<WsServer>)>>,

    /// Monotonic id handed out to each subscriber (for `detach`).
    next_sub: AtomicUsize,

    /// Number of currently attached WebSocket clients.
    clients: AtomicUsize,

    /// Instant the client count last dropped to zero (drives idle reclamation).
    idle_since: Mutex<Option<Instant>>,

    /// Last time a full input queue was reported for this session (see
    /// [`Self::report_input_backlog`]); throttles the notice so a blocked
    /// shell does not emit one error per keystroke.
    last_input_backlog: Mutex<Option<Instant>>,

    /// Bounds how many SFTP-ish operations run at once for this session
    /// (`web/socket.rs::spawn_op`). The operations are spawned off the message
    /// loop, but nothing else limits them, and an authenticated client can
    /// send them faster than they complete.
    pub(crate) ops: Arc<tokio::sync::Semaphore>,

    /// Bounds concurrent HTTP downloads and streaming ZIP archives per session
    /// without starving interactive SFTP operations in `ops`.
    pub(crate) downloads: Arc<tokio::sync::Semaphore>,

    /// The active (visible) shell tab, replayed on attach so a refresh restores
    /// it.
    active: RwLock<Option<Sid>>,

    /// Bounded queue of pending file writes, drained by a single background
    /// worker so the WebSocket message loop is never blocked on disk I/O.
    /// **Bounded** (`WRITE_QUEUE_CAP`): when full, new writes are rejected
    /// with an error rather than silently dropped or buffered without bound
    /// (已知坑 19 + 安全审查 M4).
    write_queue: mpsc::Sender<WriteOp>,

    /// Set when this session has been closed and removed.
    shutdown: Shutdown,
}

impl Session {
    /// Look up a shell with `f` applied under a read lock.
    fn with_shell<R>(&self, id: Sid, f: impl FnOnce(&Shell) -> R) -> Option<R> {
        self.shells
            .read()
            .iter()
            .find(|(sid, _)| *sid == id)
            .map(|(_, shell)| f(shell))
    }

    /// Snapshot of visible terminal shells `(sid, target_display)` for the
    /// Settings active-session manager.
    pub fn visible_shell_summary(&self) -> Vec<(u32, String)> {
        self.shells
            .read()
            .iter()
            .filter(|(_, shell)| !shell.hidden)
            .map(|(sid, shell)| {
                let target = match &shell.server {
                    Some(s) => format!("{} ({})", s.name, s.target_key()),
                    None => {
                        if shell.label.is_empty() {
                            "本机".to_string()
                        } else {
                            shell.label.clone()
                        }
                    }
                };
                (sid.0, target)
            })
            .collect()
    }

    /// Look up a shell with `f` applied under a write lock.
    fn with_shell_mut<R>(&self, id: Sid, f: impl FnOnce(&mut Shell) -> R) -> Option<R> {
        self.shells
            .write()
            .iter_mut()
            .find(|(sid, _)| *sid == id)
            .map(|(_, shell)| f(shell))
    }

    /// Run a blocking local filesystem task off the async runtime
    /// (`spawn_blocking`, see 已知坑 11), mapping a panicked task to a
    /// descriptive error with `label`.
    async fn run_local<T>(
        task: impl FnOnce() -> Result<T> + Send + 'static,
        label: &str,
    ) -> Result<T>
    where
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(task)
            .await
            .map_err(|e| anyhow::anyhow!("{label} panicked: {e}"))?
    }

    /// Register a shell entry (fresh sid + input channel, shared or fresh SFTP
    /// pool) with `shells` already write-locked and after every check has run,
    /// so the check and the insert cannot be split by a concurrent attach /
    /// `create` / `sftpConnect` (known pitfall 65: two WS connections of one
    /// session could otherwise exceed `MAX_SHELLS_PER_SESSION`, or create two
    /// headless shells for one target).
    ///
    /// There is deliberately **no** `find_shell` helper for the dedupe paths
    /// any more: a "read the vector, then insert" helper is exactly the
    /// racy shape that caused 坑 65, so the lookups below run on the guard
    /// the caller already holds.
    fn push_shell_locked(
        &self,
        shells: &mut Vec<(Sid, Shell)>,
        server: Option<ServerConfig>,
        container: Option<ContainerTarget>,
        hidden: bool,
        cwd: Option<String>,
        label: String,
    ) -> (Sid, mpsc::Receiver<ShellData>) {
        let id = self.counter.next_sid();
        let (input_tx, input_rx) = mpsc::channel(16);
        let sftp = match &server {
            Some(cfg) => shells
                .iter()
                .find(|(_, shell)| {
                    shell
                        .server
                        .as_ref()
                        .is_some_and(|other| same_target(other, cfg))
                })
                .map(|(_, shell)| shell.sftp.clone())
                .unwrap_or_else(|| SftpPool::new(Arc::clone(&self.config))),
            None => SftpPool::default(),
        };
        let container_pool = match &server {
            Some(cfg) => shells
                .iter()
                .find(|(_, shell)| {
                    shell
                        .server
                        .as_ref()
                        .is_some_and(|other| same_target(other, cfg))
                })
                .map(|(_, shell)| shell.container_pool.clone())
                .unwrap_or_else(|| ContainerPool::with_config(Arc::clone(&self.config))),
            None => ContainerPool::default(),
        };
        shells.push((
            id,
            Shell::new(
                input_tx,
                server,
                container,
                sftp,
                container_pool,
                hidden,
                cwd,
                label,
            ),
        ));
        (id, input_rx)
    }

    fn insert_shell_checked(
        &self,
        server: Option<ServerConfig>,
        cwd: Option<String>,
        label: String,
    ) -> Result<(Sid, mpsc::Receiver<ShellData>)> {
        self.insert_shell_checked_with_container(server, None, cwd, label)
    }

    fn insert_shell_checked_with_container(
        &self,
        server: Option<ServerConfig>,
        container: Option<ContainerTarget>,
        cwd: Option<String>,
        label: String,
    ) -> Result<(Sid, mpsc::Receiver<ShellData>)> {
        let mut shells = self.shells.write();
        if shells.len() >= MAX_SHELLS_PER_SESSION {
            bail!("终端数量已达上限（{MAX_SHELLS_PER_SESSION}）");
        }
        Ok(self.push_shell_locked(&mut shells, server, container, false, cwd, label))
    }

    fn insert_headless_shell_checked(&self, server: ServerConfig) -> Result<Sid> {
        let mut shells = self.shells.write();
        if let Some((id, shell)) = shells.iter_mut().find(|(_, shell)| {
            shell.hidden
                && shell.container.is_none()
                && shell
                    .server
                    .as_ref()
                    .is_some_and(|cfg| same_target(cfg, &server))
        }) {
            // Refresh the cached config so edits such as `startup_dir` or
            // updated credentials take effect on reused headless SFTP shells.
            shell.server = Some(server);
            return Ok(*id);
        }
        let headless_count = shells.iter().filter(|(_, s)| s.hidden).count();
        if headless_count >= MAX_HEADLESS_SHELLS || shells.len() >= MAX_SHELLS_PER_SESSION {
            bail!("SFTP 连接数量已达上限（{MAX_HEADLESS_SHELLS}）");
        }
        let (id, _input_rx) =
            self.push_shell_locked(&mut shells, Some(server), None, true, None, String::new());
        Ok(id)
    }

    fn insert_container_headless_shell_checked(
        &self,
        server: Option<ServerConfig>,
        container: ContainerTarget,
    ) -> Result<Sid> {
        let mut shells = self.shells.write();
        if let Some((id, _)) = shells.iter().find(|(_, shell)| {
            shell.hidden
                && shell
                    .container
                    .as_ref()
                    .is_some_and(|c| c.runtime == container.runtime && c.id == container.id)
                && match (&shell.server, &server) {
                    (Some(a), Some(b)) => same_target(a, b),
                    (None, None) => true,
                    _ => false,
                }
        }) {
            return Ok(*id);
        }
        let headless_count = shells.iter().filter(|(_, s)| s.hidden).count();
        if headless_count >= MAX_HEADLESS_SHELLS || shells.len() >= MAX_SHELLS_PER_SESSION {
            bail!("SFTP 连接数量已达上限（{MAX_HEADLESS_SHELLS}）");
        }
        let (id, _input_rx) = self.push_shell_locked(
            &mut shells,
            server,
            Some(container),
            true,
            None,
            String::new(),
        );
        Ok(id)
    }

    #[cfg(test)]
    fn insert_shell(
        &self,
        server: Option<ServerConfig>,
        hidden: bool,
        cwd: Option<String>,
        label: String,
    ) -> (Sid, mpsc::Receiver<ShellData>) {
        let mut shells = self.shells.write();
        self.push_shell_locked(&mut shells, server, None, hidden, cwd, label)
    }

    /// Construct a new (empty) session bound to the stable key `name`. The
    /// caller is responsible for spawning the initial shell (only for freshly
    /// created sessions) and attaching clients.
    pub fn new(name: String, shell_command: String, config: Arc<ConfigStore>) -> Arc<Session> {
        let (write_tx, mut write_rx) = mpsc::channel::<WriteOp>(WRITE_QUEUE_CAP);
        let session = Arc::new(Session {
            name,
            shell_command,
            config,
            shells: RwLock::new(Vec::new()),
            counter: IdCounter::default(),
            subscribers: RwLock::new(Vec::new()),
            next_sub: AtomicUsize::new(0),
            clients: AtomicUsize::new(0),
            // Start idle at creation: a session that never receives a client
            // (e.g. the upgrade failed right after creation) is still reaped.
            idle_since: Mutex::new(Some(Instant::now())),
            last_input_backlog: Mutex::new(None),
            ops: Arc::new(tokio::sync::Semaphore::new(
                crate::web::socket::MAX_CONCURRENT_OPS,
            )),
            downloads: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_DOWNLOADS)),
            active: RwLock::new(None),
            write_queue: write_tx,
            shutdown: Shutdown::new(),
        });

        // Serialize file writes so chunks of the same file apply in order.
        // Also exit when the session is shut down (idle reclamation) — the
        // worker holds an `Arc<Session>`, so without the shutdown break it
        // would keep the reclaimed session (and its task) alive forever.
        {
            let worker = Arc::clone(&session);
            tokio::spawn(async move {
                // Paths with a chunked upload still in flight, per shell. An
                // editor save for such a path is refused: the save truncates
                // and rewrites the whole file while the upload is still
                // seeking into it, which produces a file of the right length
                // but with a hole (silent corruption). Only the worker touches
                // this set, so it needs no lock.
                let mut uploading: std::collections::HashSet<(Sid, String)> =
                    std::collections::HashSet::new();
                // Single-handle cross-chunk sliding-window pipeline for remote
                // uploads (owned solely by this worker, so no locks).
                let mut remote_uploads = RemoteUploadManager::new();
                let mut idle_tick = tokio::time::interval(std::time::Duration::from_secs(15));
                idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                loop {
                    let has_pending = remote_uploads.has_pending();
                    let can_accept = remote_uploads.inflight_pieces() < MAX_UPLOAD_WINDOW_PIECES;

                    tokio::select! {
                        biased;

                        _ = worker.terminated() => {
                            remote_uploads.abort_all();
                            break;
                        }
                        outcome = remote_uploads.poll_front(), if has_pending => {
                            if let Some(failed_key) = remote_uploads.complete_front(&worker, outcome).await {
                                uploading.remove(&failed_key);
                            }
                        }
                        op = write_rx.recv(), if can_accept => {
                            let Some(op) = op else {
                                remote_uploads.abort_all();
                                break;
                            };
                            let path = op.path().to_string();
                            let key = (op.sid(), path.clone());
                            // `Finish`/`Abort` end an upload, so they release
                            // the path before their own work runs.
                            if matches!(op, WriteOp::Finish(..) | WriteOp::Abort(..)) {
                                uploading.remove(&key);
                            }
                            if let WriteOp::WriteAt(_, _, 0, _) = &op {
                                // 安全审查 M4: never grow without bound. Past
                                // the cap the guard degrades (saves are
                                // allowed) rather than the memory growing.
                                if uploading.len() < MAX_TRACKED_UPLOADS {
                                    uploading.insert(key.clone());
                                }
                            }
                            // An editor save racing an upload of the same file
                            // must not be applied: it rewrites the whole file
                            // while the upload keeps seeking into it, leaving
                            // the right length with a hole. Refused with its
                            // own prefix ("保存失败", not "写入失败") so the
                            // client's upload-error handler, which matches on
                            // the path, does not abort the healthy upload.
                            if let WriteOp::Write(id, path, _) = &op {
                                if uploading.contains(&(*id, path.clone())) {
                                    worker.error(format!(
                                        "保存失败（{path}）：该文件正在上传中，请等上传完成后再保存"
                                    ));
                                    continue;
                                }
                            }
                            match op {
                                WriteOp::WriteAt(id, path, offset, data) => {
                                    match worker.shell_target(id) {
                                        Some(ShellTarget::Remote(server, pool)) => {
                                            if !remote_uploads
                                                .submit_write_at(
                                                    &worker, id, path, offset, data, server, pool,
                                                )
                                                .await
                                            {
                                                uploading.remove(&key);
                                            }
                                        }
                                        Some(ShellTarget::Local) => {
                                            if let Err(err) = worker
                                                .sftp_write_at_local_impl(id, path.clone(), offset, data)
                                                .await
                                            {
                                                uploading.remove(&key);
                                                worker.error(format!("写入失败（{path}）：{err:#}"));
                                            }
                                        }
                                        Some(ShellTarget::Container(server, ctr, pool)) => {
                                            if let Err(err) = crate::sftp::write_at_container(
                                                &pool,
                                                server.as_ref(),
                                                &ctr,
                                                &path,
                                                offset,
                                                &data,
                                            )
                                            .await
                                            {
                                                uploading.remove(&key);
                                                worker.error(format!("写入失败（{path}）：{err:#}"));
                                            } else {
                                                worker.send(WsServer::SftpWriteOk(id, path, offset));
                                            }
                                        }
                                        None => {
                                            uploading.remove(&key);
                                            worker.error(format!("写入失败（{path}）：终端不存在"));
                                        }
                                    }
                                }
                                WriteOp::Finish(id, path, total) => {
                                    if !remote_uploads.drain_path(&worker, &key).await {
                                        continue;
                                    }
                                    if let Err(err) = remote_uploads.close_handle(&key).await {
                                        worker.error(format!("写入失败（{path}）：{err:#}"));
                                        continue;
                                    }
                                    if let Err(err) =
                                        worker.sftp_upload_finish(id, path.clone(), total).await
                                    {
                                        worker.error(format!("写入失败（{path}）：{err:#}"));
                                    }
                                }
                                WriteOp::Abort(id, path) => {
                                    remote_uploads.abort_path(&key).await;
                                    if let Err(err) =
                                        worker.sftp_upload_abort(id, path.clone()).await
                                    {
                                        worker.error(format!("写入失败（{path}）：{err:#}"));
                                    }
                                }
                                WriteOp::Write(id, path, data) => {
                                    let _ = remote_uploads.close_handle(&key).await;
                                    if let Err(err) =
                                        worker.sftp_write(id, path.clone(), data).await
                                    {
                                        worker.error(format!("写入失败（{path}）：{err:#}"));
                                    }
                                }
                            }
                        }
                        _ = idle_tick.tick() => {
                            for evicted in remote_uploads.evict_idle().await {
                                uploading.remove(&evicted);
                            }
                            uploading.retain(|(sid, _)| worker.has_shell(*sid));
                        }
                    }
                }
            });
        }

        session
    }

    /// Returns the name of this session.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the encrypted configuration store (host-key TOFU etc.).
    pub fn config(&self) -> Arc<ConfigStore> {
        Arc::clone(&self.config)
    }

    /// Attach a new WebSocket client, returning a subscriber id (for
    /// [`Self::detach`]) and the client's message receiver.
    ///
    /// The new subscriber's channel is filled with the session's current state
    /// in order — `Hello`, `Shells`, `ShellsConfig`, `ShellsMeta`,
    /// `HeadlessShells`, `ActiveShell`, buffered output — and only then is the
    /// client allowed to see live traffic, so `Hello` really is its first
    /// message and the replay is contiguous. Nothing in the block awaits.
    ///
    /// **The replay goes to the new subscriber only** (已知坑 112), never
    /// [`Self::send`] (which clones into every attached client). Broadcasting
    /// it made a second tab replay `Hello` to the first one (the frontend pops
    /// a "connected" toast and resets `replayDone`), re-sent up to 1 MiB of
    /// terminal output per shell, and ran `onReplayComplete` again in every
    /// other tab.
    ///
    /// The snapshot is taken **under a `shells` read lock held until the
    /// subscriber is registered and filled**: a runner appending output needs
    /// that lock's write side, so its `Chunks` can only land before the
    /// snapshot (and are replayed) or after the channel is published (and are
    /// queued behind the replay). Neither a lost chunk nor a duplicated one,
    /// and a `send` cannot interleave into the middle of the replay because
    /// the subscribers write lock is held while filling.
    pub fn attach(&self) -> (usize, mpsc::Receiver<WsServer>) {
        let sub_id = self.next_sub.fetch_add(1, Ordering::Relaxed);
        // Count the client before doing any work: the idle sweeper runs on
        // another task and must never observe "0 clients" while a client is
        // attaching (it would reclaim the session under the new connection).
        self.clients.fetch_add(1, Ordering::Relaxed);
        *self.idle_since.lock() = None;

        // Replay (order matters; see the frontend's dispatch): the session key,
        // the shell list (which also creates per-shell writers/locks on the
        // client), the per-shell server configs and tab labels, the headless
        // SFTP targets, then the active tab (the last state message — the
        // client fires `onReplayComplete` on it, so everything needed to
        // restore editor tabs / the file view must already be in place), then
        // the buffered output.
        let rx = {
            let shells = self.shells.read();
            // Read `active` under the same snapshot: a tab created concurrently
            // must not be announced as active while it is missing from
            // `Shells`.
            let active = self.active();
            let replay = Self::replay_messages(&self.name, &shells, active);
            // Size the queue for the replay: it is enqueued before anyone polls
            // the receiver, so a queue smaller than the replay (up to
            // `MAX_SHELLS_PER_SESSION` buffered `Chunks` plus the state
            // messages) would silently drop its tail. The live bound stays at
            // `SUBSCRIBER_CAPACITY` (坑 13/21).
            let capacity = SUBSCRIBER_CAPACITY.max(replay.len());
            let (tx, rx) = mpsc::channel(capacity);
            // Publish **and** fill under the subscribers write lock, with the
            // `shells` read lock still held:
            // - `add_data` (the only ordering-critical producer) needs the `shells` write
            //   lock, so it either lands in the snapshot or is broadcast after the
            //   registration — never in between, and never lost;
            // - `send` needs the subscribers read lock, so no live message can slip between
            //   the replay's own messages: `Hello` is really the first thing this client
            //   sees, and the replay is contiguous.
            let mut subscribers = self.subscribers.write();
            subscribers.push((sub_id, tx.clone()));
            for msg in replay {
                if let Err(err) = tx.try_send(msg) {
                    // Cannot happen with the size above, but never drop a
                    // replay message silently.
                    warn!(?err, "failed to enqueue replay message");
                }
            }
            drop(subscribers);
            rx
        };

        (sub_id, rx)
    }

    /// Build the ordered attach-replay messages from a `shells` snapshot.
    ///
    /// Takes the guard instead of re-locking so the caller can hold it across
    /// the registration (see [`Self::attach`]); [`Session::list_shells`] and
    /// friends derive the same data from their own snapshot, this just avoids a
    /// second lock acquisition.
    fn replay_messages(name: &str, shells: &[(Sid, Shell)], active: Option<Sid>) -> Vec<WsServer> {
        let mut messages = vec![
            WsServer::Hello(name.to_string()),
            WsServer::Shells(
                shells
                    .iter()
                    .filter(|(_, shell)| !shell.hidden)
                    .map(|(id, shell)| (*id, shell.winsize))
                    .collect(),
            ),
            WsServer::ShellsConfig(config_of(shells, false)),
            WsServer::ShellsMeta(meta_of(shells)),
            WsServer::HeadlessShells(config_of(shells, true)),
        ];
        messages.extend(active.map(WsServer::ActiveShell));
        for (id, shell) in shells.iter().filter(|(_, s)| !s.hidden) {
            if !shell.ring.is_empty() {
                messages.push(WsServer::Chunks(*id, split_buffer(&shell.ring)));
            }
        }
        messages
    }

    /// Detach a WebSocket client. When the last client leaves, record the idle
    /// timestamp so the sweeper can reclaim the session later.
    pub fn detach(&self, sub_id: usize) {
        self.subscribers.write().retain(|(id, _)| *id != sub_id);
        let remaining = self.clients.fetch_sub(1, Ordering::Relaxed) - 1;
        if remaining == 0 {
            *self.idle_since.lock() = Some(Instant::now());
        }
    }

    /// Number of currently attached WebSocket clients.
    pub fn client_count(&self) -> usize {
        self.clients.load(Ordering::Relaxed)
    }

    /// When the client count last dropped to zero (None while attached).
    pub fn idle_since(&self) -> Option<Instant> {
        *self.idle_since.lock()
    }

    /// Send a message to every attached WebSocket client.
    ///
    /// Do not wait for a slow WebSocket client from session operations.
    pub(crate) fn send(&self, msg: WsServer) {
        let subscribers = self.subscribers.read();
        if subscribers.is_empty() {
            return;
        }
        for (_, tx) in subscribers.iter() {
            if let Err(err) = tx.try_send(msg.clone()) {
                tracing::debug!(?err, "output channel is full or closed");
            }
        }
    }

    /// Send an error message to every connected WebSocket client.
    pub fn error(&self, message: String) {
        self.send(WsServer::Error(message));
    }

    /// Returns the ordered list of visible (non-hidden) shells and their
    /// window sizes. Headless SFTP shells are excluded from the tab bar.
    pub fn list_shells(&self) -> Vec<(Sid, WsWinsize)> {
        self.shells
            .read()
            .iter()
            .filter(|(_, shell)| !shell.hidden)
            .map(|(id, shell)| (*id, shell.winsize))
            .collect()
    }

    /// Set the active (visible) terminal tab.
    pub fn set_active(&self, id: Sid) {
        *self.active.write() = Some(id);
    }

    /// Apply a new tab display order. `ids` must be a permutation of the
    /// **visible** shell ids; the visible shells are reordered and the new
    /// order broadcast, so every client (and a later reconnect replay) sees the
    /// same tab order.
    ///
    /// The request only ever names tabs the client can see, but `self.shells`
    /// also holds the **headless SFTP shells** (`hidden`, no tab — 已知坑 24).
    /// Validating against the whole vector made every drag fail with
    /// `invalid shell list` as soon as one SFTP view had been opened (and the
    /// file manager opens one on its own), so the comparison is against
    /// [`Self::list_shells`] only, and the hidden entries keep their relative
    /// order at the end of the vector (they have no visible position to
    /// preserve, and every lookup goes through `list_shells` / `find`).
    pub fn reorder_shells(&self, ids: Vec<Sid>) -> Result<()> {
        {
            let mut shells = self.shells.write();
            let current: Vec<Sid> = shells
                .iter()
                .filter(|(_, shell)| !shell.hidden)
                .map(|(sid, _)| *sid)
                .collect();
            // A permutation of the visible tabs: same count, all known, no
            // duplicates (a duplicate would otherwise sort the other old
            // position out of the list).
            let mut seen = std::collections::HashSet::with_capacity(ids.len());
            if ids.len() != current.len()
                || current.iter().any(|sid| !ids.contains(sid))
                || !ids.iter().all(|sid| seen.insert(*sid))
            {
                bail!("cannot reorder shells: invalid shell list");
            }
            // Visible shells first, in the order the client sent; the hidden
            // (headless SFTP) shells keep their relative order at the end. They
            // have no visible position to preserve, and every lookup goes
            // through `list_shells` / `find`, never by index.
            let hidden_ids: Vec<Sid> = shells
                .iter()
                .filter(|(_, shell)| shell.hidden)
                .map(|(sid, _)| *sid)
                .collect();
            let mut by_id: std::collections::HashMap<Sid, Shell> =
                shells.drain(..).map(|(sid, shell)| (sid, shell)).collect();
            let mut reordered: Vec<(Sid, Shell)> =
                Vec::with_capacity(current.len() + hidden_ids.len());
            for sid in &ids {
                if let Some(shell) = by_id.remove(sid) {
                    reordered.push((*sid, shell));
                }
            }
            for sid in hidden_ids {
                if let Some(shell) = by_id.remove(&sid) {
                    reordered.push((sid, shell));
                }
            }
            *shells = reordered;
        }
        self.sync_shells();
        Ok(())
    }

    /// The active (visible) terminal tab, if any.
    pub fn active(&self) -> Option<Sid> {
        *self.active.read()
    }

    /// Broadcast the current shell list to every client.
    fn sync_shells(&self) {
        self.send(WsServer::Shells(self.list_shells()));
    }

    /// Resolve `auth_method` / `key_id` into the concrete private key used to
    /// authenticate. Key-mode servers referencing a missing or deleted key
    /// error out clearly instead of silently falling back to a password.
    pub fn resolve_auth(&self, server: &mut ServerConfig) -> Result<()> {
        self.config.resolve_auth(server)
    }

    /// Spawn a new shell. The position arguments are ignored in tabbed mode; a
    /// server config connects to a remote SSH host, or `None` for a local
    /// shell. `cwd` optionally sets the shell's initial working directory and
    /// `label` its tab's base display title.
    pub fn create_shell(
        self: &Arc<Self>,
        _x: i32,
        _y: i32,
        mut server: Option<ServerConfig>,
        cwd: Option<String>,
        label: String,
    ) -> Result<()> {
        if let Some(cfg) = &mut server {
            self.resolve_auth(cfg)?;
        }
        // Hard server-side cap so a malicious client cannot spawn unbounded
        // local PTY processes (安全审查 M4; the frontend's lower MAX_TERMINALS
        // is only a UI guard). Enforced by `insert_shell_checked`, which checks
        // and inserts in one critical section.
        // 本机终端的起始目录:前端对本机一律发 `null`,由本机设置兜底(已知坑
        // 81)。 远程不动——它的启动目录由前端算出,`~` 交给远程登录 shell
        // 自己展开。
        let local = self.config.local_settings();
        let label = if server.is_none() && label.is_empty() && !local.name.trim().is_empty() {
            local.name.trim().to_string()
        } else {
            label
        };
        let cwd = if server.is_none() {
            utils::resolve_local_start_dir(cwd.as_deref(), &local.home)
        } else {
            cwd
        };
        // The cap is re-checked and the shell inserted atomically: two WS
        // connections of this session may call `create` concurrently.
        let (id, input_rx) = self.insert_shell_checked(server.clone(), cwd.clone(), label)?;
        // The first shell becomes the active tab (later switches are driven by
        // the client's `setActive`).
        if self.active().is_none() {
            self.set_active(id);
        }
        self.sync_shells();

        let session = Arc::clone(self);
        let shell_command = self.shell_command.clone();
        let server_label = server.as_ref().map(|cfg| cfg.name.clone());
        tokio::spawn(async move {
            let result = match server {
                Some(server) if server.is_serial() => {
                    serial_task(id, server, input_rx, Arc::clone(&session)).await
                }
                Some(server) if server.is_telnet() => {
                    telnet_task(id, server, input_rx, Arc::clone(&session)).await
                }
                Some(server) => {
                    ssh_task(id, server, cwd, None, input_rx, Arc::clone(&session)).await
                }
                None => {
                    shell_task(
                        id,
                        shell_command,
                        local,
                        cwd,
                        None,
                        input_rx,
                        Arc::clone(&session),
                    )
                    .await
                }
            };
            if let Err(err) = result {
                debug!(%id, ?err, "shell task exited with error");
                // Report the final connect result: name the server for remote
                // shells so the failure toast is clearly about that server.
                let message = match &server_label {
                    Some(name) => format!("连接 {name} 失败：{err:#}"),
                    None => format!("终端 {id} 已退出：{err:#}"),
                };
                session.error(message);
                session.remove_shell(id);
            }
        });
        Ok(())
    }

    /// Spawn a new visible terminal tab attached to a container on the host of
    /// `host_sid` (`None` = local host).
    pub fn create_container_shell(
        self: &Arc<Self>,
        host_sid: Option<Sid>,
        container: ContainerTarget,
        label: String,
    ) -> Result<()> {
        let server = match host_sid {
            Some(sid) => match self.shell_server_config(sid) {
                Some(cfg) => cfg,
                None => bail!("宿主机终端不存在"),
            },
            None => None,
        };
        self.create_container_shell_with_cwd(server, container, label, None)
    }

    /// Spawn a new visible container terminal tab using the host and container
    /// metadata of an existing container shell `sid`, starting in `cwd`.
    pub fn create_container_shell_in_dir(self: &Arc<Self>, sid: Sid, cwd: String) -> Result<()> {
        let (server, container) = match self.shell_target(sid) {
            Some(ShellTarget::Container(server, ctr, _)) => (server, ctr),
            _ => bail!("容器终端会话不存在"),
        };
        let cwd_opt = Some(cwd).filter(|s| !s.trim().is_empty());
        self.create_container_shell_with_cwd(server, container, String::new(), cwd_opt)
    }

    fn create_container_shell_with_cwd(
        self: &Arc<Self>,
        server: Option<ServerConfig>,
        container: ContainerTarget,
        label: String,
        cwd: Option<String>,
    ) -> Result<()> {
        container.validate()?;
        let tab_label = if label.trim().is_empty() {
            let display = if container.name.trim().is_empty() {
                container.id.as_str()
            } else {
                container.name.as_str()
            };
            format!("🐳 {display}")
        } else {
            label
        };
        let (id, input_rx) = self.insert_shell_checked_with_container(
            server.clone(),
            Some(container.clone()),
            cwd.clone(),
            tab_label.clone(),
        )?;
        self.set_active(id);
        self.sync_shells();

        let session = Arc::clone(self);
        let shell_command = self.shell_command.clone();
        let local = self.config.local_settings();
        tokio::spawn(async move {
            let result = match server {
                Some(srv) => {
                    ssh_task(
                        id,
                        srv,
                        cwd,
                        Some(container),
                        input_rx,
                        Arc::clone(&session),
                    )
                    .await
                }
                None => {
                    shell_task(
                        id,
                        shell_command,
                        local,
                        cwd,
                        Some(container),
                        input_rx,
                        Arc::clone(&session),
                    )
                    .await
                }
            };
            if let Err(err) = result {
                debug!(%id, ?err, "container shell task exited with error");
                session.error(format!("连接容器 {tab_label} 失败：{err:#}"));
                session.remove_shell(id);
            }
        });
        Ok(())
    }

    /// Open (or reuse) a headless SFTP shell bound to a container on the host
    /// of `host_sid` (`None` = local host).
    pub fn connect_container_sftp_shell(
        &self,
        host_sid: Option<Sid>,
        container: ContainerTarget,
    ) -> Result<Sid> {
        container.validate()?;
        let server = match host_sid {
            Some(sid) => match self.shell_server_config(sid) {
                Some(cfg) => cfg,
                None => bail!("宿主机终端不存在"),
            },
            None => None,
        };
        let id = self.insert_container_headless_shell_checked(server, container)?;
        self.send(WsServer::SftpShell(id));
        Ok(id)
    }

    /// The directory this shell was created in (if any).
    fn shell_cwd(&self, id: Sid) -> Option<String> {
        self.with_shell(id, |shell| shell.cwd.clone()).flatten()
    }

    /// Record that the terminal's user was seen switching (interactive
    /// `su`/`sudo` + `Password:` prompt) to `user`.
    pub(crate) fn mark_su_detected(&self, id: Sid, user: String) {
        self.with_shell_mut(id, |shell| {
            if shell.su_detected.as_deref() != Some(user.as_str()) {
                tracing::info!(%id, user = %user, "terminal switched user (su/sudo)");
                shell.su_detected = Some(user);
            }
        });
    }

    /// The user the terminal was observed switching to via `su`/`sudo` (if
    /// any).
    fn shell_detected_su(&self, id: Sid) -> Option<String> {
        self.with_shell(id, |shell| shell.su_detected.clone())
            .flatten()
    }

    /// Open a headless SFTP connection to a server (no terminal tab, no
    /// runner task). The connection is lazy: the first SFTP operation opens
    /// it. Returns an existing headless shell if one is already open for the
    /// same target, and announces the sid to the client.
    ///
    /// The dedupe lookup and the insert happen under one `shells` write lock
    /// (`insert_headless_shell_checked`): two concurrent `sftpConnect` messages
    /// for the same target must not produce two headless shells — that would
    /// mean two SSH/SFTP connections and two file-manager identities for one
    /// server (已知坑 24/65).
    pub fn connect_sftp_shell(&self, server: ServerConfig) -> Result<Sid> {
        let id = self.insert_headless_shell_checked(server)?;
        self.send(WsServer::SftpShell(id));
        Ok(id)
    }

    /// Look up the server configuration backing shell `id`:
    /// `None` if `id` does not exist, `Some(None)` for a local shell,
    /// `Some(Some(cfg))` for a remote SSH shell.
    pub fn shell_server_config(&self, id: Sid) -> Option<Option<ServerConfig>> {
        self.with_shell(id, |shell| shell.server.clone())
    }

    /// Remove a shell from the session.
    ///
    /// Dropping the input channel signals the shell task to shut down. Returns
    /// `true` if the shell was actually removed, `false` if it did not exist.
    pub fn remove_shell(&self, id: Sid) -> bool {
        let mut shells = self.shells.write();
        let before = shells.len();
        shells.retain(|(sid, _)| *sid != id);
        let removed = shells.len() != before;
        if removed {
            drop(shells);
            self.sync_shells();
        }
        removed
    }

    /// Close a specific shell, requested by the client.
    pub fn close_shell(&self, id: Sid) -> Result<()> {
        if !self.remove_shell(id) {
            bail!("cannot close shell with id={id}, does not exist");
        }
        Ok(())
    }

    /// Resize a shell to the given dimensions, updating its PTY.
    pub fn resize_shell(&self, id: Sid, size: WsWinsize) -> Result<()> {
        if self
            .with_shell_mut(id, |shell| shell.winsize = size)
            .is_none()
        {
            bail!("cannot resize shell with id={id}, does not exist");
        }
        self.send_input_size(id, size);
        Ok(())
    }

    /// Send a resize notification to a shell's PTY.
    fn send_input_size(&self, id: Sid, size: WsWinsize) {
        self.with_shell(id, |shell| {
            shell
                .input_tx
                .try_send(ShellData::Size(u32::from(size.rows), u32::from(size.cols)))
                .ok();
        });
    }

    /// Forward terminal input from the client to a shell's PTY.
    ///
    /// The input queue is small (16 entries) and the write end is paced by the
    /// shell actually draining its PTY, so it can fill up — e.g. a `cat` the
    /// shell is not reading from, or a burst of paste over a slow link. The
    /// input **cannot** be dropped silently: the user would just see "typing
    /// does nothing". Instead the losing message gets a (throttled) error
    /// report so the UI can say what happened, and the queue keeps its bound
    /// (坑 13/21 apply to the output side; this is the input twin).
    pub fn send_input(&self, id: Sid, data: Vec<u8>) {
        let mut full = false;
        if self
            .with_shell(id, |shell| {
                if shell.input_tx.try_send(ShellData::Data(data)).is_err() {
                    full = true;
                }
            })
            .is_none()
        {
            warn!(%id, "received data for non-existing shell");
            return;
        }
        if full {
            self.report_input_backlog(id);
        }
    }

    /// Report a full input queue at most once per [`INPUT_BACKLOG_REPORT`]:
    /// a blocked shell would otherwise produce one toast per keystroke.
    ///
    /// The lock is taken exactly once and released before the broadcast: the
    /// guard must not be a temporary of an `if let`, whose lifetime extends
    /// over the `else` branch (parking_lot's mutex is not reentrant).
    fn report_input_backlog(&self, id: Sid) {
        let now = Instant::now();
        {
            let mut last = self.last_input_backlog.lock();
            if let Some(at) = *last {
                if now.duration_since(at) < INPUT_BACKLOG_REPORT {
                    return;
                }
            }
            *last = Some(now);
        }
        self.error(format!(
            "终端 {id} 输入未送达：输入队列已满（终端可能正在执行不读输入的程序）"
        ));
    }

    /// Record a local shell's child PID so [`Self::pwd_request`] can read its
    /// live working directory from `/proc/<pid>/cwd` (called by the local
    /// shell task right after spawning).
    pub fn set_shell_pid(&self, id: Sid, pid: i32) {
        self.with_shell_mut(id, |shell| shell.pid = Some(pid));
    }

    /// Ask a shell for its current working directory.
    ///
    /// **Local** shells report their live cwd by reading `/proc/<pid>/cwd`
    /// (exact, no terminal echo). **Remote** shells cannot be queried across
    /// the SSH connection, so the runner parses the shell's **prompt** (see
    /// `runner.rs::feed_prompt_cwd`) — zero injection, no terminal noise — and
    /// replies via [`Self::report_pwd`] with the *real* directory the user is
    /// `cd`'d into.
    pub async fn pwd_request(self: &Arc<Self>, id: Sid) {
        let Some(target) = self.shell_target(id) else {
            self.send(WsServer::Pwd(id, String::new()));
            return;
        };
        if matches!(target, ShellTarget::Remote(..)) {
            // Remote shell: ask the runner to reply with the prompt-parsed cwd.
            self.with_shell(id, |shell| {
                shell.input_tx.try_send(ShellData::PwdRequest).ok();
            });
            return;
        }
        // Local shell: read /proc/<pid>/cwd for the live directory (runs inside
        // `spawn_op`, off the WebSocket message loop).
        let pid = self.with_shell(id, |shell| shell.pid).flatten();
        let path = match pid {
            Some(pid) => {
                let target = format!("/proc/{pid}/cwd");
                match tokio::fs::read_link(&target).await {
                    Ok(path) => path.to_string_lossy().into_owned(),
                    Err(err) => {
                        tracing::debug!(%id, pid, %err, "cannot read the shell's cwd");
                        String::new()
                    }
                }
            }
            None => String::new(),
        };
        self.send(WsServer::Pwd(id, path));
    }

    /// Announce a shell's current working directory (parsed from the prompt by
    /// the runner). A `~`/`~/…` path (the prompt shows `~` for the home dir)
    /// or an empty value is resolved to the SFTP login home.
    pub fn report_pwd(self: &Arc<Self>, id: Sid, path: String) {
        let needs_home = path.is_empty() || path == "~" || path.starts_with("~/");
        if !needs_home {
            self.send(WsServer::Pwd(id, path));
            return;
        }
        let session = Arc::clone(self);
        tokio::spawn(async move {
            let home = match session.shell_target(id) {
                Some(ShellTarget::Remote(server, pool)) => {
                    Self::remote_timeout(&pool, pool.client_probe(&server))
                        .await
                        .map(|(_, home, _)| home)
                        .unwrap_or_default()
                }
                _ => String::new(),
            };
            let resolved = if home.is_empty() {
                String::new()
            } else if path == "~" || path.is_empty() {
                home
            } else {
                format!("{home}/{}", &path["~/".len()..])
            };
            session.send(WsServer::Pwd(id, resolved));
        });
    }

    /// Store new terminal output produced by a shell task, streaming it to the
    /// attached clients and retaining it (bounded ring) for replay when a
    /// client reconnects.
    pub fn add_data(&self, id: Sid, chunks: Vec<bytes::Bytes>) -> Result<()> {
        let mut found = false;
        {
            let mut shells = self.shells.write();
            if let Some((_, shell)) = shells.iter_mut().find(|(sid, _)| *sid == id) {
                found = true;
                for chunk in &chunks {
                    shell.ring.extend(chunk.iter().copied());
                }
                let over = shell.ring.len().saturating_sub(TERMINAL_BUFFER_BYTES);
                if over > 0 {
                    shell.ring.drain(..over);
                }
            }
        }
        if !found {
            bail!("cannot add data to shell with id={id}, does not exist");
        }
        self.send(WsServer::Chunks(id, chunks));
        Ok(())
    }

    /// Send a termination signal to exit this session.
    pub fn shutdown(&self) {
        self.shutdown.shutdown();
        // Drop the shell input channels so their tasks exit their select loops.
        self.shells.write().clear();
    }

    /// Resolves when the session has received a shutdown signal.
    pub async fn terminated(&self) {
        self.shutdown.wait().await
    }

    /// Look up the filesystem target for a shell: `None` means the shell does
    /// not exist (closed or invalid `Sid`), distinct from `Some(Local)`.
    pub(crate) fn shell_target(&self, id: Sid) -> Option<ShellTarget> {
        self.with_shell(id, |shell| {
            if let Some(ctr) = shell.container.clone() {
                ShellTarget::Container(shell.server.clone(), ctr, shell.container_pool.clone())
            } else {
                match shell.server.clone() {
                    Some(server) => ShellTarget::Remote(server, shell.sftp.clone()),
                    None => ShellTarget::Local,
                }
            }
        })
    }

    /// Whether a shell with this id is still registered.
    pub fn has_shell(&self, id: Sid) -> bool {
        self.with_shell(id, |_| ()).is_some()
    }

    /// The saved-server identity (`user@host:port`) a shell connects to, or
    /// `None` for a local shell. Mirrors [`ServerConfig::target_key`] and the
    /// frontend's `serverTargetKey`, so a probe result can be stored against
    /// the same row the list renders (坑 109).
    pub(crate) fn shell_target_key(&self, id: Sid) -> Option<String> {
        self.with_shell(id, |shell| shell.server.as_ref().map(|s| s.target_key()))
            .flatten()
    }

    /// Publish the latest remote host stats sampled for a shell.
    pub fn set_remote_stats(&self, id: Sid, stats: crate::stats::HostStats) {
        self.with_shell_mut(id, |shell| shell.stats = stats);
    }

    /// Decide which server the nav bar stats should come from for a shell:
    /// local shells report the machine running sshweb-server; remote shells
    /// return the values sampled on the SSH host (empty until the first
    /// sample arrives).
    pub fn shell_stats(&self, id: Sid) -> ShellStats {
        // Single read-lock acquisition: `then` keeps the Option layering so a
        // remote shell yields `Some(stats)` and a local one `None`.
        match self.with_shell(id, |shell| {
            shell.server.is_some().then(|| shell.stats.clone())
        }) {
            Some(Some(stats)) => ShellStats::Remote(stats),
            Some(None) => ShellStats::Machine,
            None => ShellStats::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use bytes::Bytes;

    use super::*;
    use crate::web::protocol::{JumpHost, ProxyConfig, Socks5Tunnel};

    /// A session with a throwaway config file. `#[tokio::test]` is required:
    /// `Session::new` spawns the write worker, which needs a runtime.
    fn test_session() -> Arc<Session> {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sshweb-reorder-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let config = ConfigStore::new(dir.join("config.enc")).unwrap();
        Session::new("reorder-test".into(), "/bin/sh".into(), config)
    }

    /// A remote server config carrying a distinct value for **every** secret
    /// the replay must redact.
    fn remote_config() -> ServerConfig {
        ServerConfig {
            name: "srv".into(),
            host: "10.0.0.9".into(),
            port: 22,
            username: "root".into(),
            password: "ssh-password".into(),
            encoding: "utf-8".into(),
            hosts: vec![JumpHost {
                host: "jump".into(),
                port: 22,
                username: "ju".into(),
                password: "jump-password".into(),
                key_id: None,
                private_key: Some("jump-private-key".into()),
            }],
            proxy: Some(ProxyConfig {
                kind: "socks5".into(),
                host: "proxy".into(),
                port: 1080,
                username: "pu".into(),
                password: "proxy-password".into(),
            }),
            macs: Vec::new(),
            startup: String::new(),
            startup_dir: String::new(),
            group: String::new(),
            env: String::new(),
            note: String::new(),
            protocol: None,
            baud_rate: None,
            auth_method: None,
            key_id: None,
            private_key: Some("ssh-private-key".into()),
            socks5_tunnel: Some(Socks5Tunnel {
                port: 10800,
                username: "tunnel-user".into(),
                password: "tunnel-password".into(),
            }),
            system: None,
        }
    }

    /// 已知坑 110: the file manager's headless SFTP shell is part of
    /// `self.shells` but has no tab, so validating a drag against the whole
    /// vector rejected every reorder after any SFTP view had been opened.
    #[tokio::test]
    async fn reorder_accepts_the_visible_tabs_while_a_headless_shell_exists() {
        let session = test_session();
        let (a, _ra) = session.insert_shell(None, false, None, "a".into());
        let (b, _rb) = session.insert_shell(None, false, None, "b".into());
        let (hidden, _rh) = session.insert_shell(None, true, None, String::new());

        session
            .reorder_shells(vec![b, a])
            .expect("a permutation of the visible tabs must be accepted");

        let visible: Vec<Sid> = session.list_shells().iter().map(|(sid, _)| *sid).collect();
        assert_eq!(visible, vec![b, a], "the tabs must follow the new order");
        assert!(
            session.has_shell(hidden),
            "the headless SFTP shell must survive the reorder"
        );
    }

    #[tokio::test]
    async fn reorder_still_rejects_a_list_that_is_not_a_permutation() {
        let session = test_session();
        let (a, _ra) = session.insert_shell(None, false, None, "a".into());
        let (b, _rb) = session.insert_shell(None, false, None, "b".into());

        // Missing a tab, a duplicate, and an unknown sid are all rejected —
        // otherwise a stale client could drop or clone a tab.
        assert!(session.reorder_shells(vec![a]).is_err());
        assert!(session.reorder_shells(vec![a, b, b]).is_err());
        assert!(session.reorder_shells(vec![a, Sid(999)]).is_err());
        assert_eq!(
            session.list_shells().len(),
            2,
            "a rejected list changes nothing"
        );
    }

    /// 已知坑 66: the attach replay must not hand a session's SSH credentials
    /// to every client that attaches. Every secret — SSH password, resolved
    /// private key, jump-host password/key, proxy password **and the SOCKS5
    /// tunnel's inbound password** — must be gone; the non-secret fields
    /// (tunnel username, port) must survive so the UI can still show them.
    #[tokio::test]
    async fn redact_credentials_clears_every_secret_including_the_socks5_tunnel() {
        let redacted = redact_credentials(&remote_config());

        assert!(redacted.password.is_empty(), "SSH password");
        assert_eq!(redacted.private_key, None, "resolved private key");
        assert!(redacted.hosts[0].password.is_empty(), "jump password");
        assert_eq!(redacted.hosts[0].private_key, None, "jump private key");
        assert!(
            redacted.proxy.as_ref().unwrap().password.is_empty(),
            "proxy password"
        );
        let tunnel = redacted
            .socks5_tunnel
            .as_ref()
            .expect("the tunnel config itself must still be replayed");
        assert!(tunnel.password.is_empty(), "SOCKS5 tunnel password");
        // Non-secrets are preserved: the UI needs the tunnel's identity/port.
        assert_eq!(tunnel.username, "tunnel-user");
        assert_eq!(tunnel.port, 10800);
        assert_eq!(redacted.username, "root");
        assert_eq!(redacted.port, 22);
    }

    /// 坑 4 (this change): a second attach replays the session state to the
    /// **new** subscriber only. Broadcasting it made the already-connected tab
    /// receive a duplicate `Hello` / up to 1 MiB of output per shell.
    #[tokio::test]
    async fn attach_replays_only_to_the_new_subscriber() {
        let session = test_session();
        let (first, mut first_rx) = session.attach();
        // Drain the first replay so the assertions below are about the second
        // attach's messages only.
        let first_count = drain(&mut first_rx).len();
        assert!(first_count >= 2, "the first attach replays its state");

        let (a, _ra) = session.insert_shell(None, false, None, "a".into());
        session.set_active(a);
        session
            .add_data(a, vec![Bytes::from_static(b"hello")])
            .unwrap();
        // `add_data` is a live broadcast: the first subscriber gets it (and is
        // cleared here) before the second attach happens.
        assert!(
            drain(&mut first_rx).iter().any(|m| matches!(
                m,
                WsServer::Chunks(sid, chunks) if *sid == a && chunks.concat() == b"hello"
            )),
            "a live chunk reaches the already-attached subscriber"
        );

        let (_second, mut second_rx) = session.attach();
        let replayed = drain(&mut second_rx);
        assert!(
            matches!(replayed.first(), Some(WsServer::Hello(name)) if name == "reorder-test"),
            "the new subscriber must be replayed Hello first: {replayed:?}"
        );
        assert!(
            replayed
                .iter()
                .any(|m| matches!(m, WsServer::Chunks(sid, chunks)
                    if *sid == a && chunks.concat() == b"hello")),
            "the new subscriber must get the buffered output: {replayed:?}"
        );

        // The already-attached subscriber sees none of the replay.
        assert!(
            drain(&mut first_rx).is_empty(),
            "an existing subscriber must not be re-sent the replay"
        );
        session.detach(first);
    }

    /// 坑 4: the replay is enqueued into the subscriber's bounded queue before
    /// anyone polls it. This pins that a replay **larger than the live 512
    /// message budget** arrives complete: the queue is sized to the replay, so
    /// no `Chunks` message is silently dropped (a dropped tail means a
    /// reconnecting tab shows truncated scrollback for the last shells).
    #[tokio::test]
    async fn attach_replays_the_whole_buffer_without_dropping_chunks() {
        let session = test_session();
        // 64 shells × 9 chunks = 576 replay messages > `SUBSCRIBER_CAPACITY`,
        // and each ring stays under its 1 MiB bound (9 × 64 KiB = 576 KiB).
        const CHUNKS_PER_SHELL: usize = 9;
        let chunk = vec![b'x'; 64 * 1024];
        let total_chunks = MAX_SHELLS_PER_SESSION * CHUNKS_PER_SHELL;
        assert!(
            total_chunks > SUBSCRIBER_CAPACITY,
            "the replay must exceed the live queue budget for this test to bite"
        );
        let mut sids = Vec::new();
        for _ in 0..MAX_SHELLS_PER_SESSION {
            let (sid, _rx) = session.insert_shell(None, false, None, "s".into());
            for _ in 0..CHUNKS_PER_SHELL {
                session
                    .add_data(sid, vec![Bytes::from(chunk.clone())])
                    .unwrap();
            }
            sids.push(sid);
        }
        let (_sub, mut rx) = session.attach();
        let replayed = drain(&mut rx);
        let replayed_sids: Vec<Sid> = replayed
            .iter()
            .filter_map(|m| match m {
                WsServer::Chunks(sid, _) => Some(*sid),
                _ => None,
            })
            .collect();
        assert_eq!(
            replayed_sids, sids,
            "every shell with buffered output must appear, in shell order"
        );
        // Nothing was dropped: all buffered bytes are replayed.
        let bytes: usize = replayed
            .iter()
            .map(|m| match m {
                WsServer::Chunks(_, chunks) => chunks.iter().map(Bytes::len).sum::<usize>(),
                _ => 0,
            })
            .sum();
        assert_eq!(bytes, total_chunks * chunk.len());
    }

    /// 坑 6: the shell cap is enforced in the same critical section as the
    /// insert, so concurrent creates cannot exceed it.
    #[tokio::test]
    async fn insert_shell_checked_enforces_the_cap_atomically() {
        let session = test_session();
        for _ in 0..MAX_SHELLS_PER_SESSION {
            session
                .insert_shell_checked(None, None, String::new())
                .expect("under the cap");
        }
        let err = session
            .insert_shell_checked(None, None, String::new())
            .expect_err("the 65th shell must be refused");
        assert_eq!(
            err.to_string(),
            format!("终端数量已达上限（{MAX_SHELLS_PER_SESSION}）"),
            "the error text is part of the UI contract"
        );
        assert_eq!(session.shells.read().len(), MAX_SHELLS_PER_SESSION);
    }

    /// 坑 6: two concurrent headless connects for the same target must share
    /// one shell (one SSH/SFTP connection), not create two.
    #[tokio::test]
    async fn headless_shells_are_deduplicated_atomically() {
        let session = test_session();
        let first = session
            .insert_headless_shell_checked(remote_config())
            .unwrap();
        // A concurrent second call (same host/port/user) reuses it — and
        // refreshes the stored config (e.g. name / startup_dir) so edits take
        // effect on subsequent SFTP probes.
        let mut same_target = remote_config();
        same_target.name = "renamed".into();
        same_target.startup_dir = "/home".into();
        let second = session.insert_headless_shell_checked(same_target).unwrap();
        assert_eq!(first, second, "same target must reuse the headless shell");
        assert_eq!(session.shells.read().len(), 1);
        let refreshed = session
            .shell_server_config(second)
            .flatten()
            .expect("headless shell must keep its server config");
        assert_eq!(refreshed.name, "renamed");
        assert_eq!(refreshed.startup_dir, "/home");

        // A different target gets its own headless shell.
        let mut other = remote_config();
        other.port = 2222;
        let third = session.insert_headless_shell_checked(other).unwrap();
        assert_ne!(first, third);
        assert_eq!(session.shells.read().len(), 2);

        // Unknown sid must return None, never silently fall back to Local.
        assert!(session.shell_target(Sid(9999)).is_none());
    }

    /// Drain every message currently queued on a subscriber channel.
    fn drain(rx: &mut mpsc::Receiver<WsServer>) -> Vec<WsServer> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            out.push(msg);
        }
        out
    }

    /// 已知坑 123: a multi-select delete is **one** operation, not one per
    /// row. Sending N `SftpRemove`s hit `MAX_CONCURRENT_OPS` and the client
    /// rendered 「删除失败：操作过多，请稍后再试」, so a selection bigger than
    /// the cap could never be deleted. The batch must also report both
    /// halves — what went away and what did not — in a single
    /// `SftpRemoveDone`.
    #[tokio::test]
    async fn remove_many_deletes_every_path_and_reports_failures() {
        let session = test_session();
        let (sid, _rx) = session.insert_shell(None, false, None, "s".into());

        // A directory of files to remove, plus one path that does not exist.
        let dir = std::env::temp_dir().join(format!("sshweb-remove-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut paths = Vec::new();
        for i in 0..12 {
            let file = dir.join(format!("f{i}.txt"));
            std::fs::write(&file, b"x").unwrap();
            paths.push((file.to_string_lossy().into_owned(), false));
        }
        // A directory (recursive removal) and a missing path.
        let sub = dir.join("sub");
        std::fs::create_dir_all(sub.join("inner")).unwrap();
        std::fs::write(sub.join("inner/kept.txt"), b"x").unwrap();
        paths.push((sub.to_string_lossy().into_owned(), true));
        let missing = dir.join("nope.txt");
        let missing_path = missing.to_string_lossy().into_owned();
        paths.push((missing_path.clone(), false));

        let (_sub, mut rx) = session.attach();
        drain(&mut rx);

        session.sftp_remove_many(sid, paths.clone()).await;
        let messages = drain(&mut rx);
        let done = messages
            .iter()
            .find_map(|m| match m {
                WsServer::SftpRemoveDone(_, removed, failures, failed) => {
                    Some((removed.clone(), failures.clone(), *failed))
                }
                _ => None,
            })
            .expect("a batch delete must answer with exactly one SftpRemoveDone");

        let (removed, failures, failed) = done;
        assert_eq!(failed, 1, "only the missing path may fail");
        assert_eq!(removed.len(), paths.len() - 1, "everything else is gone");
        assert_eq!(failures.len(), 1);
        assert!(
            failures[0].starts_with(&missing_path),
            "the failure line must name the path: {failures:?}"
        );
        // The files really are gone, including the whole directory tree.
        assert!(!dir.join("f0.txt").exists());
        assert!(!sub.exists(), "a directory must be removed recursively");
        assert!(
            messages.iter().all(|m| !matches!(m, WsServer::Error(_))),
            "a failed entry must not be broadcast as a session error"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已知坑 123: bulk move (`SftpRenameMany`) and bulk copy (`SftpCopyMany`)
    /// each run sequentially inside one operation and report both successes and
    /// failures in a single `SftpBatchDone` message.
    #[tokio::test]
    async fn rename_and_copy_many_process_batches_and_report_failures() {
        let session = test_session();
        let (sid, _rx) = session.insert_shell(None, false, None, "s".into());

        let base = std::env::temp_dir().join(format!("sshweb-batch-mc-{}", std::process::id()));
        let src = base.join("src");
        let dst_copy = base.join("copied");
        let dst_move = base.join("moved");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst_copy).unwrap();
        std::fs::create_dir_all(&dst_move).unwrap();

        let mut copy_pairs = Vec::new();
        let mut move_pairs = Vec::new();
        for i in 0..10 {
            let f = src.join(format!("item{i}.txt"));
            std::fs::write(&f, format!("hello-{i}")).unwrap();
            copy_pairs.push((
                f.to_string_lossy().into_owned(),
                dst_copy
                    .join(format!("item{i}.txt"))
                    .to_string_lossy()
                    .into_owned(),
            ));
            move_pairs.push((
                f.to_string_lossy().into_owned(),
                dst_move
                    .join(format!("item{i}.txt"))
                    .to_string_lossy()
                    .into_owned(),
            ));
        }
        let missing = src.join("missing.txt").to_string_lossy().into_owned();
        copy_pairs.push((
            missing.clone(),
            dst_copy.join("missing.txt").to_string_lossy().into_owned(),
        ));
        move_pairs.push((
            missing.clone(),
            dst_move.join("missing.txt").to_string_lossy().into_owned(),
        ));

        let (_sub, mut rx) = session.attach();
        drain(&mut rx);

        session.sftp_copy_many(sid, copy_pairs).await;
        let copy_done = drain(&mut rx)
            .into_iter()
            .find_map(|m| match m {
                WsServer::SftpBatchDone(_, kind, ok, fails, failed) => {
                    Some((kind, ok, fails, failed))
                }
                _ => None,
            })
            .expect("SftpCopyMany must reply with SftpBatchDone");
        assert_eq!(copy_done.0, "copy");
        assert_eq!(copy_done.1.len(), 10);
        assert_eq!(copy_done.3, 1);
        assert!(copy_done.2[0].starts_with(&missing));
        assert!(dst_copy.join("item9.txt").exists());

        session.sftp_rename_many(sid, move_pairs).await;
        let move_done = drain(&mut rx)
            .into_iter()
            .find_map(|m| match m {
                WsServer::SftpBatchDone(_, kind, ok, fails, failed) => {
                    Some((kind, ok, fails, failed))
                }
                _ => None,
            })
            .expect("SftpRenameMany must reply with SftpBatchDone");
        assert_eq!(move_done.0, "move");
        assert_eq!(move_done.1.len(), 10);
        assert_eq!(move_done.3, 1);
        assert!(move_done.2[0].starts_with(&missing));
        assert!(!src.join("item0.txt").exists());
        assert!(dst_move.join("item0.txt").exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
