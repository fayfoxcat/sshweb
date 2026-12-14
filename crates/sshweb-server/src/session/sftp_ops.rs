//! SFTP orchestration for a [`Session`]: remote shells go through the SFTP
//! pool (openssh-sftp-client + hard timeout), local shells run blocking
//! `std::fs` operations on a background thread (see 已知坑 11).

use std::collections::{HashMap, VecDeque};
use std::future::Future;

use anyhow::{Context, Result};
use bytes::Bytes;
use sshweb_core::Sid;
use tokio::time::{Duration, Instant};

use super::Session;
use crate::sftp;
use crate::sftp::SftpPool;
use crate::utils::resolve_start_dir;
use crate::web::protocol::{ServerConfig, WsServer};

/// How many 64 KiB chunks may be queued between an archive producer and the
/// HTTP response body.
///
/// **Bounded on purpose**: the local walker produces at disk speed, so an
/// unbounded queue meant a slow browser made the whole ZIP pile up in memory
/// (a multi-GB directory download). Eight chunks (~512 KiB) cover several
/// response writes without ever letting the archive run far ahead of the
/// client. The chunk size is `sftp/zip.rs::ARCHIVE_CHUNK` (64 KiB).
const ARCHIVE_QUEUE_CAP: usize = 8;

/// Largest file the **editor** will open through `sftpRead`.
///
/// The editor read is a whole-file read delivered as a single `SftpData`
/// message: the browser decodes it in one CBOR frame and CodeMirror holds the
/// text in memory. Opening a multi-GB log that way allocates the file three
/// times over (server buffer → CBOR frame → JS string) and freezes the tab.
/// 8 MiB is far above anything a text editor is useful on and far below the
/// 16 MiB WebSocket frame limit; bigger files are downloaded instead (HTTP
/// Range streaming, no size limit).
const MAX_EDITOR_BYTES: u64 = 8 * 1024 * 1024;

/// How many per-path failure lines are spelled out in batch replies
/// (`SftpRemoveDone` / `SftpBatchDone`).
const MAX_DETAIL_LINES: usize = 5;

/// Upper bound on one batch operation (`sftp_remove_many` / `sftp_rename_many`
/// / `sftp_copy_many`). Keeps the single held permit bounded in time.
const MAX_BATCH_PATHS: usize = 5000;

/// Human-readable byte count for the "file too large" message (MiB with one
/// decimal, GiB above that).
fn format_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * MIB;
    if bytes as f64 >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB)
    }
}

/// Maximum number of remote upload file handles kept open concurrently in one
/// session. Bounds remote file descriptors if a client abandons uploads
/// without sending `Finish`/`Abort`.
const MAX_OPEN_UPLOADS: usize = 32;

/// Idle time after which a cached remote upload handle with no in-flight chunks
/// is closed automatically (e.g. browser tab closed mid-upload).
const UPLOAD_HANDLE_IDLE_TTL: Duration = Duration::from_secs(60);

/// Maximum total 256 KiB SFTP write pieces allowed in flight simultaneously
/// across overlapping remote chunks in one session's write worker.
///
/// 32 pieces = 8 MiB (two full 4 MiB frontend chunks overlapping on the wire),
/// eliminating the pipeline drain between consecutive chunks while staying
/// within the 8 MiB SSH channel window.
pub(crate) const MAX_UPLOAD_WINDOW_PIECES: usize = 32;

/// Per-chunk completion watchdog (matches `remote_timeout`, 已知坑 20).
const UPLOAD_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);

/// Short timeout for best-effort handle cleanup (`Abort` / idle eviction).
const UPLOAD_CLOSE_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

type UploadKey = (Sid, String);

struct CachedUpload {
    handle: sftp::RemoteUploadHandle,
    pool: SftpPool,
    last_used: Instant,
}

type PieceTask = tokio::task::JoinHandle<std::result::Result<(), openssh_sftp_client::Error>>;

pub(crate) struct PendingChunk {
    id: Sid,
    path: String,
    offset: u64,
    len: u64,
    pool: SftpPool,
    tasks: VecDeque<PieceTask>,
    deadline: Instant,
}

pub(crate) enum FrontOutcome {
    Ack(Sid, String, u64),
    SftpError(PendingChunk, openssh_sftp_client::Error),
    TransportError(PendingChunk, anyhow::Error),
}

/// Per-session remote upload pipeline owned exclusively by the `WriteOp` FIFO
/// worker (no locks needed).
///
/// Reuses one remote SFTP handle across all chunks of an upload and overlaps
/// consecutive 4 MiB chunks up to [`MAX_UPLOAD_WINDOW_PIECES`] pieces in flight
/// so the SSH channel stays saturated without draining every 4 MiB (已知坑 77).
pub(crate) struct RemoteUploadManager {
    handles: HashMap<UploadKey, CachedUpload>,
    pending: VecDeque<PendingChunk>,
    inflight_pieces: usize,
}

impl RemoteUploadManager {
    pub(crate) fn new() -> Self {
        Self {
            handles: HashMap::new(),
            pending: VecDeque::new(),
            inflight_pieces: 0,
        }
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn inflight_pieces(&self) -> usize {
        self.inflight_pieces
    }

    /// Cancel-safe wait for the oldest in-flight remote chunk to finish, fail,
    /// or time out.
    ///
    /// Every `.await` happens while `self.pending.front()` and its remaining
    /// `JoinHandle`s are still stored in place; once a piece resolves `Ok`, it
    /// is popped immediately so it is never re-polled. `self.pending.pop_front`
    /// only runs synchronously right before returning [`FrontOutcome`], so
    /// cancelling this future from `tokio::select!` never loses a chunk or ACK.
    pub(crate) async fn poll_front(&mut self) -> FrontOutcome {
        let Some(front) = self.pending.front_mut() else {
            return std::future::pending().await;
        };
        let deadline = front.deadline;
        while let Some(task) = front.tasks.front_mut() {
            let outcome = tokio::select! {
                res = task => Some(res),
                _ = tokio::time::sleep_until(deadline) => None,
            };
            match outcome {
                Some(Ok(Ok(()))) => {
                    front.tasks.pop_front();
                    self.inflight_pieces = self.inflight_pieces.saturating_sub(1);
                }
                Some(Ok(Err(err))) => {
                    front.tasks.pop_front();
                    self.inflight_pieces = self.inflight_pieces.saturating_sub(1);
                    let chunk = self.pending.pop_front().unwrap();
                    return FrontOutcome::SftpError(chunk, err);
                }
                Some(Err(join_err)) => {
                    front.tasks.pop_front();
                    self.inflight_pieces = self.inflight_pieces.saturating_sub(1);
                    let chunk = self.pending.pop_front().unwrap();
                    return FrontOutcome::TransportError(
                        chunk,
                        anyhow::anyhow!("SFTP write-at task failed: {join_err}"),
                    );
                }
                None => {
                    let chunk = self.pending.pop_front().unwrap();
                    return FrontOutcome::TransportError(
                        chunk,
                        anyhow::anyhow!("SFTP 操作超时（{UPLOAD_CHUNK_TIMEOUT:?}），已重新连接"),
                    );
                }
            }
        }
        let chunk = self.pending.pop_front().unwrap();
        FrontOutcome::Ack(chunk.id, chunk.path, chunk.offset)
    }

    /// Apply the result returned by [`Self::poll_front`] (runs in the
    /// non-cancellable `tokio::select!` arm body).
    pub(crate) async fn complete_front(&mut self, session: &Session, outcome: FrontOutcome) {
        match outcome {
            FrontOutcome::Ack(id, path, offset) => {
                session.send(WsServer::SftpWriteOk(id, path, offset));
            }
            FrontOutcome::SftpError(chunk, err) => {
                let err = anyhow::Error::from(err);
                let invalidate = !sftp::is_operation_error(&err);
                self.fail_chunk(
                    session,
                    chunk,
                    err.context("SFTP write-at failed"),
                    invalidate,
                )
                .await;
            }
            FrontOutcome::TransportError(chunk, err) => {
                self.fail_chunk(session, chunk, err, true).await;
            }
        }
    }

    /// Submit one remote `WriteAt` chunk onto the single-handle sliding window.
    pub(crate) async fn submit_write_at(
        &mut self,
        session: &Session,
        id: Sid,
        path: String,
        offset: u64,
        data: Bytes,
        server: ServerConfig,
        pool: SftpPool,
    ) {
        let key = (id, path.clone());
        let len = data.len() as u64;

        if offset == 0 {
            // Fresh upload (or overwrite): clear any prior state for this path
            // and await the truncating OPEN before accepting subsequent chunks
            // so `truncate` can never race ahead of or behind offset > 0 writes.
            self.abort_path(&key).await;
            match Session::remote_timeout(
                &pool,
                sftp::open_upload_remote(&pool, &server, &path, true),
            )
            .await
            {
                Ok(handle) => {
                    self.evict_if_full(&key).await;
                    self.handles.insert(
                        key.clone(),
                        CachedUpload {
                            handle,
                            pool: pool.clone(),
                            last_used: Instant::now(),
                        },
                    );
                }
                Err(err) => {
                    session.error(format!("写入失败（{path}）：{err:#}"));
                    return;
                }
            }
        } else {
            // If a watchdog retry overlaps an already in-flight chunk for the
            // same file, drain that file first so the two writes never race.
            if self.overlaps_pending(&key, offset, len) && !self.drain_path(session, &key).await {
                return;
            }
            let live_client = pool.current_client().await;
            let reuse = self.handles.get(&key).is_some_and(|c| {
                live_client
                    .as_ref()
                    .is_some_and(|cli| c.handle.belongs_to(cli))
            });
            if reuse {
                if let Some(c) = self.handles.get_mut(&key) {
                    c.last_used = Instant::now();
                }
            } else {
                // Handle missing (evicted) or pool reconnected: drain any
                // leftover chunks on the old handle, drop it, and reopen
                // without truncating.
                if !self.drain_path(session, &key).await {
                    return;
                }
                self.handles.remove(&key);
                match Session::remote_timeout(
                    &pool,
                    sftp::open_upload_remote(&pool, &server, &path, false),
                )
                .await
                {
                    Ok(handle) => {
                        self.evict_if_full(&key).await;
                        self.handles.insert(
                            key.clone(),
                            CachedUpload {
                                handle,
                                pool: pool.clone(),
                                last_used: Instant::now(),
                            },
                        );
                    }
                    Err(err) => {
                        session.error(format!("写入失败（{path}）：{err:#}"));
                        return;
                    }
                }
            }
        }

        let Some(cached) = self.handles.get(&key) else {
            return;
        };
        let tasks: VecDeque<PieceTask> = cached.handle.spawn_chunk(offset, data).into();
        self.inflight_pieces += tasks.len();
        self.pending.push_back(PendingChunk {
            id,
            path,
            offset,
            len,
            pool,
            tasks,
            deadline: Instant::now() + UPLOAD_CHUNK_TIMEOUT,
        });
    }

    /// Wait for every in-flight remote chunk belonging to `key` to complete in
    /// order, sending each `SftpWriteOk`. Returns `false` if any chunk failed
    /// (error has already been reported and the handle cleaned up).
    pub(crate) async fn drain_path(&mut self, session: &Session, key: &UploadKey) -> bool {
        let mut matching = VecDeque::new();
        let mut keep = VecDeque::with_capacity(self.pending.len());
        while let Some(chunk) = self.pending.pop_front() {
            if chunk.id == key.0 && chunk.path == key.1 {
                matching.push_back(chunk);
            } else {
                keep.push_back(chunk);
            }
        }
        self.pending = keep;

        while let Some(mut chunk) = matching.pop_front() {
            let deadline = chunk.deadline;
            while let Some(mut task) = chunk.tasks.pop_front() {
                self.inflight_pieces = self.inflight_pieces.saturating_sub(1);
                let outcome = tokio::select! {
                    res = &mut task => Some(res),
                    _ = tokio::time::sleep_until(deadline) => {
                        task.abort();
                        let _ = task.await;
                        None
                    }
                };
                match outcome {
                    Some(Ok(Ok(()))) => {}
                    Some(Ok(Err(err))) => {
                        self.abort_chunk_list(matching).await;
                        let err = anyhow::Error::from(err);
                        let invalidate = !sftp::is_operation_error(&err);
                        self.fail_chunk(
                            session,
                            chunk,
                            err.context("SFTP write-at failed"),
                            invalidate,
                        )
                        .await;
                        return false;
                    }
                    Some(Err(join_err)) => {
                        self.abort_chunk_list(matching).await;
                        self.fail_chunk(
                            session,
                            chunk,
                            anyhow::anyhow!("SFTP write-at task failed: {join_err}"),
                            true,
                        )
                        .await;
                        return false;
                    }
                    None => {
                        self.abort_chunk_list(matching).await;
                        self.fail_chunk(
                            session,
                            chunk,
                            anyhow::anyhow!(
                                "SFTP 操作超时（{UPLOAD_CHUNK_TIMEOUT:?}），已重新连接"
                            ),
                            true,
                        )
                        .await;
                        return false;
                    }
                }
            }
            session.send(WsServer::SftpWriteOk(chunk.id, chunk.path, chunk.offset));
        }
        true
    }

    /// Close the cached remote handle for `key` (called before `Finish` stats
    /// the file so remote metadata/flushes are committed).
    pub(crate) async fn close_handle(&mut self, key: &UploadKey) -> Result<()> {
        let Some(cached) = self.handles.remove(key) else {
            return Ok(());
        };
        let pool = cached.pool;
        let res = Session::remote_timeout(&pool, async {
            cached.handle.close().await.map_err(anyhow::Error::from)
        })
        .await;
        if let Err(err) = res {
            if !sftp::is_operation_error(&err) {
                pool.invalidate().await;
            }
            return Err(err).context("SFTP close failed");
        }
        Ok(())
    }

    /// Abort all pending writes for `key` and best-effort close its handle.
    pub(crate) async fn abort_path(&mut self, key: &UploadKey) {
        let mut doomed = VecDeque::new();
        let mut keep = VecDeque::with_capacity(self.pending.len());
        while let Some(chunk) = self.pending.pop_front() {
            if chunk.id == key.0 && chunk.path == key.1 {
                doomed.push_back(chunk);
            } else {
                keep.push_back(chunk);
            }
        }
        self.pending = keep;
        self.abort_chunk_list(doomed).await;

        if let Some(cached) = self.handles.remove(key) {
            let _ = tokio::time::timeout(UPLOAD_CLOSE_CLEANUP_TIMEOUT, cached.handle.close()).await;
        }
    }

    /// Close cached upload handles that have been idle longer than
    /// [`UPLOAD_HANDLE_IDLE_TTL`] and have no in-flight chunks.
    pub(crate) async fn evict_idle(&mut self) {
        let now = Instant::now();
        let expired: Vec<UploadKey> = self
            .handles
            .iter()
            .filter(|(k, v)| {
                now.saturating_duration_since(v.last_used) >= UPLOAD_HANDLE_IDLE_TTL
                    && !self.has_pending_for(k)
            })
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            if let Some(cached) = self.handles.remove(&key) {
                let _ =
                    tokio::time::timeout(UPLOAD_CLOSE_CLEANUP_TIMEOUT, cached.handle.close()).await;
            }
        }
    }

    /// Abort every in-flight task and drop all cached handles (session exit).
    pub(crate) fn abort_all(&mut self) {
        while let Some(mut chunk) = self.pending.pop_front() {
            while let Some(task) = chunk.tasks.pop_front() {
                task.abort();
            }
        }
        self.inflight_pieces = 0;
        self.handles.clear();
    }

    fn has_pending_for(&self, key: &UploadKey) -> bool {
        self.pending
            .iter()
            .any(|c| c.id == key.0 && c.path == key.1)
    }

    fn overlaps_pending(&self, key: &UploadKey, offset: u64, len: u64) -> bool {
        let end = offset.saturating_add(len);
        self.pending.iter().any(|c| {
            if c.id != key.0 || c.path != key.1 {
                return false;
            }
            let c_end = c.offset.saturating_add(c.len);
            offset < c_end && c.offset < end
        })
    }

    async fn evict_if_full(&mut self, incoming: &UploadKey) {
        if self.handles.len() < MAX_OPEN_UPLOADS || self.handles.contains_key(incoming) {
            return;
        }
        let victim = self
            .handles
            .iter()
            .filter(|(k, _)| !self.has_pending_for(k))
            .min_by_key(|(_, v)| v.last_used)
            .map(|(k, _)| k.clone());
        if let Some(key) = victim {
            if let Some(cached) = self.handles.remove(&key) {
                let _ =
                    tokio::time::timeout(UPLOAD_CLOSE_CLEANUP_TIMEOUT, cached.handle.close()).await;
            }
        }
    }

    async fn abort_chunk_list(&mut self, mut list: VecDeque<PendingChunk>) {
        let mut tasks = Vec::new();
        while let Some(mut chunk) = list.pop_front() {
            self.inflight_pieces = self.inflight_pieces.saturating_sub(chunk.tasks.len());
            while let Some(task) = chunk.tasks.pop_front() {
                task.abort();
                tasks.push(task);
            }
        }
        for task in tasks {
            let _ = task.await;
        }
    }

    async fn fail_chunk(
        &mut self,
        session: &Session,
        mut chunk: PendingChunk,
        err: anyhow::Error,
        invalidate_pool: bool,
    ) {
        self.inflight_pieces = self.inflight_pieces.saturating_sub(chunk.tasks.len());
        let mut tasks = Vec::with_capacity(chunk.tasks.len());
        while let Some(task) = chunk.tasks.pop_front() {
            task.abort();
            tasks.push(task);
        }
        for task in tasks {
            let _ = task.await;
        }
        let key = (chunk.id, chunk.path.clone());
        self.abort_path(&key).await;
        if invalidate_pool {
            chunk.pool.invalidate().await;
        }
        session.error(format!("写入失败（{}）：{err:#}", chunk.path));
    }
}

/// An ordered-file write operation (chunked uploads + whole-file saves),
/// applied strictly in FIFO order by the single worker spawned with the
/// session — see `Session::new`. The channel is **bounded** (`WRITE_QUEUE_CAP`,
/// 已知坑 65 / 安全审查 M4): when full, a new write is rejected with a
/// "写入队列已满" error rather than silently dropped or buffered without bound.
///
/// `Finish` / `Abort` share the same queue for the same reason as the writes
/// themselves: they act on a file a `WriteAt` may still be filling, so they
/// must not be able to overtake it (a delete racing ahead of a queued chunk
/// would be undone by that chunk, leaving the partial file behind).
pub(crate) enum WriteOp {
    /// Chunked upload write (`offset == 0` truncates/creates).
    WriteAt(Sid, String, u64, Bytes),
    /// Whole-file write (editor save / new-file creation).
    Write(Sid, String, Bytes),
    /// The client finished a chunked upload of `total` bytes (verify + ack).
    Finish(Sid, String, u64),
    /// The client gave up on a chunked upload (delete the partial file).
    Abort(Sid, String),
}

impl WriteOp {
    /// The affected path (used for per-path error reports).
    pub(crate) fn path(&self) -> &str {
        match self {
            WriteOp::WriteAt(_, path, ..)
            | WriteOp::Write(_, path, _)
            | WriteOp::Finish(_, path, _)
            | WriteOp::Abort(_, path) => path,
        }
    }

    /// The shell the operation applies to.
    pub(crate) fn sid(&self) -> Sid {
        match self {
            WriteOp::WriteAt(id, ..)
            | WriteOp::Write(id, ..)
            | WriteOp::Finish(id, ..)
            | WriteOp::Abort(id, _) => *id,
        }
    }
}

impl Session {
    /// Open the file manager for a shell, resolving the initial path for the
    /// terminal's server. The SFTP identity is always the **configured** user
    /// (startup snippets apply to the terminal only and are ignored here): if
    /// the configured identity can open a real SFTP session, browsing starts
    /// at the terminal's known directory (or its login home); otherwise the
    /// user is told and the view falls back to "/".
    ///
    /// The connect, probe (login dir + user) and SFTP-permission check all
    /// happen over a **single** SSH connection (`SftpPool::client_probe`), so
    /// the first open costs one handshake instead of three.
    ///
    /// The **browse target** is a headless SFTP shell deduplicated per server
    /// (host/port/user, [`Session::connect_sftp_shell`]), so all terminals of
    /// one server share a single SFTP view — the file list stays bound to the
    /// server, not to whichever terminal was active when it was opened. The
    /// returned `SftpOpenResult` announces that headless sid; the initial
    /// directory still follows this terminal's known cwd (or its login home)
    /// on the first open, and the frontend keeps it thereafter.
    pub async fn sftp_open(&self, id: Sid) {
        let Some((server, pool)) = self.shell_target(id) else {
            // Local shell: browse the server's own filesystem, starting at the
            // configured 「本机」home when it is set and exists. Otherwise fall
            // back to the process working directory (the previous behavior),
            // then `/` (已知坑 81/82).
            let user = std::env::var("USER").unwrap_or_else(|_| "unknown".into());
            let cwd = match crate::utils::resolve_local_start_dir(
                None,
                &self.config().local_settings().home,
            ) {
                Some(dir) => dir,
                None => Self::run_local(
                    || {
                        Ok(std::env::current_dir()
                            .ok()
                            .and_then(|p| p.to_str().map(|s| s.to_string()))
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| "/".into()))
                    },
                    "cwd",
                )
                .await
                .unwrap_or_else(|_| "/".into()),
            };
            self.send(WsServer::SftpOpenResult(id, cwd, user, None));
            return;
        };

        // Configured identity: connect, probe and prove SFTP permission in one
        // connection, then open at the terminal's known directory or its
        // login home. The browse sid is the per-server headless shell (all
        // terminals of this server share it); `id` still names the terminal
        // whose known cwd seeds the initial directory.
        let browse_sid = self.connect_sftp_shell(server.clone());
        self.probe_and_report(browse_sid, id, &server, &pool, true, true)
            .await;
    }

    /// Probe a headless SFTP shell's login directory and user over its own
    /// pool connection (created lazily; cached for subsequent opens), then
    /// announce the browse start to the client. Failures are reported through
    /// the `notice` field so the client always gets a final result toast
    /// (success is signalled by a clean probe, i.e. no notice).
    pub async fn sftp_probe(&self, id: Sid) {
        let Some((server, pool)) = self.shell_target(id) else {
            return;
        };
        self.probe_and_report(id, id, &server, &pool, false, false)
            .await;
    }

    /// Connect + probe an SFTP target and announce the browse result, sharing
    /// the connect/probe/permission handshake and the failure reporting
    /// between [`Self::sftp_open`] (terminal shells) and [`Self::sftp_probe`]
    /// (headless shells).
    ///
    /// `browse_sid` is the sid announced to the client (the per-server headless
    /// shell for terminal opens); `term_id` is the terminal whose known cwd and
    /// detected `su` user seed the initial directory when `follow_terminal` is
    /// set (headless probes pass both as the same id). `headless_retry` opens a
    /// headless retry shell when the server is unreachable, so the client has a
    /// sid to browse once it comes back up.
    async fn probe_and_report(
        &self,
        browse_sid: Sid,
        term_id: Sid,
        server: &ServerConfig,
        pool: &SftpPool,
        follow_terminal: bool,
        headless_retry: bool,
    ) {
        let (shell_cwd, detected_su) = if follow_terminal {
            (self.shell_cwd(term_id), self.shell_detected_su(term_id))
        } else {
            (None, None)
        };
        match Self::remote_timeout(pool, pool.client_probe(server)).await {
            Ok((_client, home, user)) => {
                let (dir, notice) = if follow_terminal {
                    // Terminal shells start in the configured startup dir (the
                    // frontend sends it as the create `cwd`), so its prompt
                    // usually already shows that dir; fall back to it when no
                    // prompt was parsed yet. Prompts abbreviate the home dir to
                    // `~`/`~/…`, so the chosen path is resolved to an absolute
                    // one against the probed home before announcing it.
                    let base = shell_cwd
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| {
                            if server.startup_dir.trim().is_empty() {
                                home.clone()
                            } else {
                                server.startup_dir.clone()
                            }
                        });
                    let dir = resolve_start_dir(&base, &home);
                    // The terminal switched to another user (su/sudo), but that
                    // identity cannot be reused for SFTP: tell the user instead
                    // of silently browsing as the configured user.
                    let notice = detected_su
                        .filter(|u| !u.is_empty() && u != &user)
                        .map(|u| {
                            format!("当前终端用户（{u}）没有可用的 SFTP 权限，已按配置用户目录打开")
                        });
                    (dir, notice)
                } else {
                    // Headless connect (server-list SFTP button): open at the
                    // configured startup dir when set, else the login home.
                    (resolve_start_dir(&server.startup_dir, &home), None)
                };
                self.send(WsServer::SftpOpenResult(browse_sid, dir, user, notice));
            }
            Err(err) => self.send_probe_failure(browse_sid, err, server, headless_retry),
        }
    }

    /// Report a failed SFTP connect+probe through the `sftpOpenResult` notice.
    /// `browse_sid` is the sid announced to the client (the per-server headless
    /// shell for terminal opens). `NoSftp` means SSH worked but the SFTP
    /// subsystem is unavailable; `Connect` means the server could not be
    /// reached — optionally opening a headless retry shell first, as
    /// `sftp_open` does, so the client has a sid to browse once it comes back
    /// up.
    fn send_probe_failure(
        &self,
        browse_sid: Sid,
        err: sftp::SftpConnectError,
        server: &ServerConfig,
        headless_retry: bool,
    ) {
        match err {
            sftp::SftpConnectError::NoSftp { user, .. } => {
                // SSH worked but the SFTP subsystem is denied / missing.
                self.send(WsServer::SftpOpenResult(
                    browse_sid,
                    "/".into(),
                    String::new(),
                    Some(format!(
                        "配置用户（{user}）没有可用的 SFTP 权限，请检查 sshd 的 SFTP 子系统"
                    )),
                ));
            }
            sftp::SftpConnectError::Connect(err) => {
                tracing::warn!(%browse_sid, ?err, "remote sftp probe failed");
                // A changed host key is actionable on its own — it names both
                // fingerprints and says how to clear the record — so it is the
                // one connect failure passed through verbatim (已知坑 80).
                // Everything else keeps the generic hint (the detail stays in
                // the log, as before).
                let notice = match err.downcast_ref::<crate::ssh::HostKeyChanged>() {
                    Some(mismatch) => mismatch.to_string(),
                    None => "无法连接该服务器的 SFTP 服务，请稍后重试".to_string(),
                };
                // Failed to reach the server at all: headless retry at root.
                let browse_sid = if headless_retry {
                    self.connect_sftp_shell(server.clone())
                } else {
                    browse_sid
                };
                self.send(WsServer::SftpOpenResult(
                    browse_sid,
                    "/".into(),
                    String::new(),
                    Some(notice),
                ));
            }
        }
    }

    /// List a directory for a shell. Remote shells use SFTP; local shells use
    /// the server filesystem.
    pub async fn sftp_list(&self, id: Sid, path: String) -> Result<()> {
        let path_for_send = path.clone();
        let (entries, truncated) = self
            .run_path_ret(
                id,
                &path_for_send,
                "list task",
                |pool, server, rp| async move { sftp::list_remote(&pool, &server, &rp).await },
                |lp| sftp::list_local(&lp),
            )
            .await?;
        self.send(WsServer::SftpList(id, path_for_send, entries, truncated));
        Ok(())
    }

    /// Answer [`WsClient::SftpSuggest`]: the **subdirectories** of `path` that
    /// start with `prefix`, sorted — the file manager's path-bar autocomplete.
    ///
    /// Deliberately **never fails**: the directory usually does not exist yet
    /// (the user is midway through typing it), the path may be a file, or the
    /// account may not be allowed to read it. All of those mean "nothing to
    /// suggest", and popping an error toast over a half-typed path would make
    /// typing unusable. The empty reply is therefore the same for every case,
    /// and the frontend simply shows no dropdown.
    ///
    /// Only directories are returned (a path box completes directory names);
    /// the filtering itself is case-insensitive, server-side, so the reply
    /// stays small for a huge directory. The cap is applied **after** sorting,
    /// so the list is the alphabetically first N matches rather than N
    /// arbitrary ones.
    pub async fn sftp_suggest(&self, id: Sid, path: String, prefix: String) {
        const MAX_SUGGESTIONS: usize = 40;
        let needle = prefix.to_lowercase();
        let dir_for_local = path.clone();
        let dir_for_send = path.clone();
        let names = self
            .run_target(
                id,
                move |pool, server| {
                    let dir = path.clone();
                    async move { sftp::suggest_remote(&pool, &server, &dir).await }
                },
                move || sftp::suggest_local(&dir_for_local),
                "suggest task",
            )
            .await
            .unwrap_or_else(|err| {
                tracing::debug!(%id, ?err, "sftp suggest failed (treated as no match)");
                Vec::new()
            });
        let mut matches: Vec<String> = names
            .into_iter()
            .filter(|name| name.to_lowercase().starts_with(&needle))
            .collect();
        matches.sort_by_key(|name| name.to_lowercase());
        matches.truncate(MAX_SUGGESTIONS);
        // Echo the directory and the prefix back: the client drops a reply that
        // is not for its current request (keystrokes outpace SFTP round trips).
        self.send(WsServer::SftpSuggest(id, dir_for_send, prefix, matches));
    }

    /// Read a file for a shell.
    pub async fn sftp_read(&self, id: Sid, path: String) -> Result<()> {
        let path_for_send = path.clone();
        // Stat first so an oversized file is refused **without** reading it.
        // A failed stat is not fatal: the read below enforces the same limit on
        // the bytes it actually got, which is also what catches a file that
        // grew between the two calls.
        match self.download_size(id, &path).await {
            Ok(size) if size > MAX_EDITOR_BYTES => {
                // The editor gets the whole file in one `SftpData` message, so
                // a multi-GB log would allocate that much on both ends (and
                // produce a CBOR frame no client can decode).
                anyhow::bail!(
                    "文件过大（{}），编辑器无法打开，请下载后查看",
                    format_size(size)
                );
            }
            Ok(_) | Err(_) => {}
        }
        let data = self.read_file(id, &path).await?;
        if data.len() as u64 > MAX_EDITOR_BYTES {
            anyhow::bail!(
                "文件过大（{}），编辑器无法打开，请下载后查看",
                format_size(data.len() as u64)
            );
        }
        self.send(WsServer::SftpData(id, path_for_send, data));
        Ok(())
    }

    /// Read a whole file for a shell (remote SFTP or local fs).
    async fn read_file(&self, id: Sid, path: &str) -> Result<Bytes> {
        self.run_path_ret(
            id,
            path,
            "read task",
            |pool, server, rp| async move { sftp::read_remote(&pool, &server, &rp).await },
            |lp| sftp::read_local(&lp),
        )
        .await
    }

    /// Size of a file for a shell (used by the HTTP Range download endpoint).
    pub async fn download_size(&self, id: Sid, path: &str) -> Result<u64> {
        self.run_path_ret(
            id,
            path,
            "stat task",
            |pool, server, rp| async move { sftp::size_remote(&pool, &server, &rp).await },
            |lp| sftp::size_local(&lp),
        )
        .await
    }

    /// Open a streaming reader for `length` bytes of a file from `offset`
    /// (HTTP Range download).
    pub async fn download_reader(
        &self,
        id: Sid,
        path: &str,
        offset: u64,
        length: u64,
    ) -> Result<sftp::DownloadReader> {
        let path = path.to_owned();
        match self.shell_target(id) {
            Some((server, pool)) => {
                Self::remote_timeout(
                    &pool,
                    sftp::reader_remote(&pool, &server, &path, offset, length),
                )
                .await
            }
            None => sftp::reader_local(&path, offset, length).await,
        }
    }

    /// Run a remote SFTP operation under a hard timeout.
    ///
    /// Without a timeout, a single stalled SFTP request (e.g. a dead-but-not-
    /// detected SSH tunnel over a jump host) makes every later operation for
    /// the shell queue behind it forever — the file manager appears frozen.
    /// On timeout the cached connection is dropped so the next operation
    /// reconnects fresh.
    async fn remote_timeout<T, E>(
        pool: &sftp::SftpPool,
        fut: impl std::future::Future<Output = std::result::Result<T, E>>,
    ) -> std::result::Result<T, E>
    where
        E: From<anyhow::Error>,
    {
        // A single SFTP request (including a jump-host round trip) should not
        // make the whole file manager appear frozen for two minutes. The
        // transport connect timeout is 25s; 30s leaves a small margin while
        // still recovering promptly from a dead tunnel or stalled server.
        const SFTP_OP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        match tokio::time::timeout(SFTP_OP_TIMEOUT, fut).await {
            Ok(result) => result,
            Err(_) => {
                pool.invalidate().await;
                tracing::warn!("remote SFTP operation timed out");
                Err(anyhow::anyhow!("SFTP 操作超时（{SFTP_OP_TIMEOUT:?}），已重新连接").into())
            }
        }
    }

    /// Dispatch an SFTP operation to the remote pool (with a hard timeout) or
    /// to a blocking local task, depending on whether the shell is remote or
    /// local, and return its result.
    ///
    /// `remote` runs against the shell's pool / server config; `local` runs on
    /// a background thread (已知坑 11). This collapses the repeated
    /// `match shell_target` + `remote_timeout`/`run_local` boilerplate across
    /// every file operation.
    async fn run_target<T, R, Fut, L>(
        &self,
        id: Sid,
        remote: R,
        local: L,
        label: &'static str,
    ) -> Result<T>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce() -> Result<T> + Send + 'static,
    {
        match self.shell_target(id) {
            Some((server, pool)) => {
                let fut = remote(pool.clone(), server);
                Self::remote_timeout(&pool, fut).await
            }
            None => Self::run_local(local, label).await,
        }
    }

    /// [`Self::run_target`] followed by an `SftpOk` acknowledgement — the
    /// common shape of the write/mkdir/remove/rename/copy operations.
    async fn run_and_ack<T, R, Fut, L>(
        &self,
        id: Sid,
        remote: R,
        local: L,
        label: &'static str,
        ack_path: String,
        ack_offset: Option<u64>,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce() -> Result<T> + Send + 'static,
    {
        self.run_target(id, remote, local, label).await?;
        match ack_offset {
            Some(offset) => self.send(WsServer::SftpWriteOk(id, ack_path, offset)),
            None => self.send(WsServer::SftpOk(id, ack_path)),
        }
        Ok(())
    }

    /// Single-path wrapper over [`Self::run_and_ack`]: clones `path` once
    /// internally for the remote/local closures and the acknowledgement, so
    /// the write/mkdir/remove/write-at helpers don't repeat the clone dance.
    async fn run_path_op<T, R, Fut, L>(
        &self,
        id: Sid,
        path: String,
        label: &'static str,
        remote: R,
        local: L,
        ack_offset: Option<u64>,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String) -> Result<T> + Send + 'static,
    {
        let ack_path = path.clone();
        let rp = path.clone();
        let lp = path;
        self.run_and_ack(
            id,
            move |pool, server| remote(pool, server, rp),
            move || local(lp),
            label,
            ack_path,
            ack_offset,
        )
        .await
    }

    /// Two-path wrapper over [`Self::run_and_ack`] for rename/copy, cloning
    /// both paths once internally.
    async fn run_pair_op<T, R, Fut, L>(
        &self,
        id: Sid,
        from: String,
        to: String,
        label: &'static str,
        remote: R,
        local: L,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String, String) -> Result<T> + Send + 'static,
    {
        let ack_path = from.clone();
        let rf = from.clone();
        let lf = from;
        let rt = to.clone();
        let lt = to;
        self.run_and_ack(
            id,
            move |pool, server| remote(pool, server, rf, rt),
            move || local(lf, lt),
            label,
            ack_path,
            None,
        )
        .await
    }

    /// Single-path wrapper over [`Self::run_target`] that returns the value
    /// instead of sending an `SftpOk` — the shape of the list/read/stat
    /// operations that send their own reply. Clones `path` once internally for
    /// the remote/local closures, removing the repeated `rp`/`lp` dance.
    async fn run_path_ret<T, R, Fut, L>(
        &self,
        id: Sid,
        path: &str,
        label: &'static str,
        remote: R,
        local: L,
    ) -> Result<T>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String) -> Result<T> + Send + 'static,
    {
        let rp = path.to_owned();
        let lp = path.to_owned();
        self.run_target(
            id,
            move |pool, server| remote(pool, server, rp),
            move || local(lp),
            label,
        )
        .await
    }

    /// Enqueue a chunked-upload write-at operation (FIFO ordered, see
    /// [`WriteOp`] and 已知坑 19). Bounded: when the FIFO is full the write is
    /// rejected with an error instead of being buffered without bound (安全审查
    /// M4) — a legitimate client paces one chunk at a time and never fills it.
    pub fn enqueue_write_at(&self, id: Sid, path: String, offset: u64, data: Bytes) {
        let path_for_err = path.clone();
        if self
            .write_queue
            .try_send(WriteOp::WriteAt(id, path, offset, data))
            .is_err()
            && !self.write_queue.is_closed()
        {
            self.error(format!(
                "写入失败（{path_for_err}）：写入队列已满，请稍后再试"
            ));
        }
    }

    /// Enqueue a whole-file write (editor save, new-file creation), sharing
    /// the same FIFO as chunked uploads so save-vs-upload order is preserved.
    pub fn enqueue_write(&self, id: Sid, path: String, data: Bytes) {
        let path_for_err = path.clone();
        if self
            .write_queue
            .try_send(WriteOp::Write(id, path, data))
            .is_err()
            && !self.write_queue.is_closed()
        {
            self.error(format!(
                "写入失败（{path_for_err}）：写入队列已满，请稍后再试"
            ));
        }
    }

    /// Enqueue the "upload complete" verification for a chunked upload.
    pub fn enqueue_upload_done(&self, id: Sid, path: String, total: u64) {
        let path_for_err = path.clone();
        if self
            .write_queue
            .try_send(WriteOp::Finish(id, path, total))
            .is_err()
            && !self.write_queue.is_closed()
        {
            self.error(format!(
                "写入失败（{path_for_err}）：写入队列已满，请稍后再试"
            ));
        }
    }

    /// Enqueue the deletion of a partial upload the client gave up on.
    pub fn enqueue_upload_abort(&self, id: Sid, path: String) {
        let path_for_err = path.clone();
        if self.write_queue.try_send(WriteOp::Abort(id, path)).is_err()
            && !self.write_queue.is_closed()
        {
            self.error(format!(
                "写入失败（{path_for_err}）：写入队列已满，请稍后再试"
            ));
        }
    }

    /// Apply a single local write-at operation (remote shells use
    /// [`RemoteUploadManager`] for cross-chunk handle reuse and sliding-window
    /// pipelining).
    pub(crate) async fn sftp_write_at_local_impl(
        &self,
        id: Sid,
        path: String,
        offset: u64,
        data: Bytes,
    ) -> Result<()> {
        let ack_path = path.clone();
        Self::run_local(
            move || sftp::write_at_local(&path, offset, &data),
            "write task",
        )
        .await?;
        self.send(WsServer::SftpWriteOk(id, ack_path, offset));
        Ok(())
    }

    /// Verify a finished chunked upload and acknowledge it.
    ///
    /// Every chunk of a `SftpWriteAt` stream is applied independently, so a
    /// stream that ends early (dropped ack, lost connection, client that
    /// counted acks instead of bytes) leaves a **short file under the final
    /// name** with no write ever having failed. The only hard evidence that
    /// the file is complete is its size on disk, so the client reports the
    /// total it sent and this compares it against the real one.
    ///
    /// On mismatch the partial file is deleted (it is unusable — `pg_restore`
    /// on such a dump fails with "could not read from input file: end of
    /// file") and an error matching the client's `写入失败（path）：` channel
    /// is reported, so no client ever sees a short file presented as a
    /// success.
    pub(crate) async fn sftp_upload_finish(&self, id: Sid, path: String, total: u64) -> Result<()> {
        let stat_path = path.clone();
        let actual = self
            .run_path_ret(
                id,
                &stat_path,
                "stat task",
                move |pool, server, rp| async move { sftp::size_remote(&pool, &server, &rp).await },
                move |lp| sftp::size_local(&lp),
            )
            .await?;
        if actual != total {
            let rm_path = path.clone();
            if let Err(err) = self.remove_quiet(id, rm_path).await {
                // A failed cleanup is worth a log but not a different error:
                // the user must still learn the upload was incomplete.
                tracing::warn!(%id, ?err, "failed to remove partial upload");
            }
            anyhow::bail!(
                "上传大小不符（期望 {total} 字节，实际 {actual} 字节），已删除未完成的文件"
            );
        }
        self.send(WsServer::SftpUploadOk(id, path, actual));
        Ok(())
    }

    /// Delete a partial upload the client abandoned (see [`WriteOp::Abort`]).
    ///
    /// A missing file is not an error: the abort can arrive for an upload
    /// whose first chunk never reached the disk. The `SftpOk` is sent anyway —
    /// the client has already dropped the upload task, so it only serves as
    /// the file manager's cue to refresh the listing.
    pub(crate) async fn sftp_upload_abort(&self, id: Sid, path: String) -> Result<()> {
        let rm_path = path.clone();
        if let Err(err) = self.remove_quiet(id, rm_path).await {
            tracing::debug!(%id, ?err, "upload abort: nothing removed");
        }
        self.send(WsServer::SftpOk(id, path));
        Ok(())
    }

    /// Remove a file **without** acknowledging it, used where the caller sends
    /// its own reply (partial-upload cleanup). Unlike [`Self::sftp_remove`]
    /// this never emits an `SftpOk`, which would otherwise look like a fresh
    /// operation ack to the client.
    async fn remove_quiet(&self, id: Sid, path: String) -> Result<()> {
        let rp = path.clone();
        let lp = path;
        self.run_target(
            id,
            move |pool, server| async move { sftp::remove_remote(&pool, &server, &rp, false).await },
            move || sftp::remove_local(&lp, false),
            "remove task",
        )
        .await
        .map(|_| ())
    }

    /// Apply a whole-file write and notify the client on success.
    pub(crate) async fn sftp_write(&self, id: Sid, path: String, data: Bytes) -> Result<()> {
        let ld = data.clone();
        self.run_path_op(
            id,
            path,
            "write task",
            move |pool, server, rp| async move {
                sftp::write_remote(&pool, &server, &rp, &data).await
            },
            move |lp| sftp::write_local(&lp, &ld),
            None,
        )
        .await
    }

    /// Create a directory for a shell.
    pub async fn sftp_mkdir(&self, id: Sid, path: String) -> Result<()> {
        self.run_path_op(
            id,
            path,
            "mkdir task",
            move |pool, server, rp| async move { sftp::mkdir_remote(&pool, &server, &rp).await },
            move |lp| sftp::mkdir_local(&lp),
            None,
        )
        .await
    }

    /// Remove a file or directory for a shell.
    pub async fn sftp_remove(&self, id: Sid, path: String, is_dir: bool) -> Result<()> {
        self.run_path_op(
            id,
            path,
            "remove task",
            move |pool, server, rp| async move {
                sftp::remove_remote(&pool, &server, &rp, is_dir).await
            },
            move |lp| sftp::remove_local(&lp, is_dir),
            None,
        )
        .await
    }

    /// Remove **several** paths in one operation and report the outcome as a
    /// single [`WsServer::SftpRemoveDone`].
    ///
    /// Multi-select delete used to fan out one `sftpRemove` per selected row,
    /// and `web/socket.rs::spawn_op` refuses anything past
    /// `MAX_CONCURRENT_OPS` (8) per session with
    /// 「删除失败：操作过多，请稍后再试」 — so selecting more than eight rows
    /// could never be deleted (已知坑 123). Doing the whole batch inside
    /// **one** spawned operation bounds the resource use the same way (one
    /// permit, one pool connection) while removing the per-row cap.
    ///
    /// The paths are removed **sequentially**: a remote batch otherwise opens
    /// one SFTP request per row at once on a shared connection, and a wide
    /// selection would queue them all behind the same `remote_timeout`.
    /// Failures do not abort the batch — a single permission-denied entry must
    /// not keep the other 99 selected rows alive — they are collected into the
    /// reply so the client can report both halves (the few paths that failed
    /// with their reasons, and how many succeeded). Only the first
    /// [`MAX_DETAIL_LINES`] reasons are spelled out: the message is one CBOR
    /// payload and the client renders it in a toast.
    ///
    /// A failed path is reported here rather than through `Session::error`:
    /// that is the **broadcast** channel, so two open tabs would each show a
    /// toast for the other tab's delete.
    pub async fn sftp_remove_many(&self, id: Sid, paths: Vec<(String, bool)>) {
        if paths.len() > MAX_BATCH_PATHS {
            self.error(format!(
                "删除失败：一次最多删除 {MAX_BATCH_PATHS} 项，请分批操作"
            ));
            return;
        }
        let mut removed: Vec<String> = Vec::with_capacity(paths.len());
        let mut failures: Vec<String> = Vec::new();
        let mut failed = 0u64;
        for (path, is_dir) in paths {
            let rp = path.clone();
            let lp = path.clone();
            match self
                .run_target(
                    id,
                    move |pool, server| async move {
                        sftp::remove_remote(&pool, &server, &rp, is_dir).await
                    },
                    move || sftp::remove_local(&lp, is_dir),
                    "remove task",
                )
                .await
            {
                Ok(()) => removed.push(path),
                Err(err) => {
                    failed += 1;
                    if failures.len() < MAX_DETAIL_LINES {
                        failures.push(format!("{path}：{err:#}"));
                    }
                    tracing::debug!(%id, %path, ?err, "batch delete: one path failed");
                }
            }
        }
        self.send(WsServer::SftpRemoveDone(id, removed, failures, failed));
    }

    /// Rename a file or directory for a shell.
    pub async fn sftp_rename(&self, id: Sid, from: String, to: String) -> Result<()> {
        self.run_pair_op(
            id,
            from,
            to,
            "rename task",
            move |pool, server, rf, rt| async move {
                sftp::rename_remote(&pool, &server, &rf, &rt).await
            },
            move |lf, lt| sftp::rename_local(&lf, &lt),
        )
        .await
    }

    /// Move **several** `(from, to)` pairs sequentially inside one operation,
    /// replying with a single [`WsServer::SftpBatchDone`] (`kind = "move"`).
    pub async fn sftp_rename_many(&self, id: Sid, pairs: Vec<(String, String)>) {
        if pairs.len() > MAX_BATCH_PATHS {
            self.error(format!(
                "移动失败：一次最多移动 {MAX_BATCH_PATHS} 项，请分批操作"
            ));
            return;
        }
        let mut moved: Vec<String> = Vec::with_capacity(pairs.len());
        let mut failures: Vec<String> = Vec::new();
        let mut failed = 0u64;
        for (from, to) in pairs {
            let rf = from.clone();
            let rt = to.clone();
            let lf = from.clone();
            let lt = to.clone();
            match self
                .run_target(
                    id,
                    move |pool, server| async move {
                        sftp::rename_remote(&pool, &server, &rf, &rt).await
                    },
                    move || sftp::rename_local(&lf, &lt),
                    "rename task",
                )
                .await
            {
                Ok(()) => moved.push(from),
                Err(err) => {
                    failed += 1;
                    if failures.len() < MAX_DETAIL_LINES {
                        failures.push(format!("{from}：{err:#}"));
                    }
                    tracing::debug!(%id, %from, %to, ?err, "batch move: one path failed");
                }
            }
        }
        self.send(WsServer::SftpBatchDone(
            id,
            "move".into(),
            moved,
            failures,
            failed,
        ));
    }

    /// Copy one `(from, to)` pair (remote streaming with throttled progress or
    /// local off-thread), without emitting `SftpOk`. Shared by single and batch
    /// copy.
    async fn copy_one(&self, id: Sid, from: &str, to: &str) -> Result<()> {
        match self.shell_target(id) {
            Some((server, pool)) => {
                let f = from.to_string();
                let mut last = 0u64;
                // Report roughly once per MiB of copied bytes.
                const PROGRESS_STEP: u64 = 1 << 20;
                let progress = move |done: u64| {
                    if done.saturating_sub(last) >= PROGRESS_STEP {
                        last = done;
                        self.send(WsServer::SftpCopyProgress(id, f.clone(), done));
                    }
                };
                sftp::copy_remote(&pool, &server, from, to, progress).await
            }
            None => {
                let lf = from.to_string();
                let lt = to.to_string();
                Self::run_local(move || sftp::copy_local(&lf, &lt), "复制失败").await
            }
        }
    }

    /// Copy a file or directory for a shell.
    ///
    /// Remote copies stream in blocks with a **per-request** watchdog instead
    /// of the generic whole-operation 30s wall (已知坑 20): large directories
    /// may run arbitrarily long, and a stalled request is retried by
    /// reconnecting and resuming that file from its last offset. Throttled
    /// `SftpCopyProgress` messages let the frontend show a progress line.
    pub async fn sftp_copy(&self, id: Sid, from: String, to: String) -> Result<()> {
        self.copy_one(id, &from, &to).await?;
        self.send(WsServer::SftpOk(id, from));
        Ok(())
    }

    /// Copy **several** `(from, to)` pairs sequentially inside one operation,
    /// replying with a single [`WsServer::SftpBatchDone`] (`kind = "copy"`).
    pub async fn sftp_copy_many(&self, id: Sid, pairs: Vec<(String, String)>) {
        if pairs.len() > MAX_BATCH_PATHS {
            self.error(format!(
                "复制失败：一次最多复制 {MAX_BATCH_PATHS} 项，请分批操作"
            ));
            return;
        }
        let mut copied: Vec<String> = Vec::with_capacity(pairs.len());
        let mut failures: Vec<String> = Vec::new();
        let mut failed = 0u64;
        for (from, to) in pairs {
            match self.copy_one(id, &from, &to).await {
                Ok(()) => copied.push(from),
                Err(err) => {
                    failed += 1;
                    if failures.len() < MAX_DETAIL_LINES {
                        failures.push(format!("{from}：{err:#}"));
                    }
                    tracing::debug!(%id, %from, %to, ?err, "batch copy: one path failed");
                }
            }
        }
        self.send(WsServer::SftpBatchDone(
            id,
            "copy".into(),
            copied,
            failures,
            failed,
        ));
    }

    /// Stream a ZIP archive for a shell straight to an HTTP response body.
    ///
    /// The archive is generated lazily on a background task and pushed out in
    /// 64 KiB chunks as it is being created — no temp file, no whole-archive
    /// buffering in memory. Local filesystem walking runs inside
    /// `spawn_blocking`; remote SFTP reads are chunked (256 KiB) so the runtime
    /// never blocks on a huge read. `flat` unwraps a single folder's own name
    /// (its contents become the top-level entries).
    ///
    /// The chunk channel is **bounded** ([`ARCHIVE_QUEUE_CAP`]): the
    /// producer waits for the HTTP body to consume (blocking send on the local
    /// branch, `send().await` on the remote one), so a slow client throttles
    /// the archive instead of letting it grow in memory. A closed receiver (the
    /// browser aborted) stops the producer at once.
    pub fn sftp_archive_stream(
        &self,
        id: Sid,
        paths: Vec<String>,
        flat: bool,
    ) -> Result<impl futures_util::Stream<Item = Result<Bytes, anyhow::Error>>, anyhow::Error> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(ARCHIVE_QUEUE_CAP);
        match self.shell_target(id) {
            Some((server, pool)) => {
                // The producer reports its own failure; the receiver must not
                // keep waiting for chunks that will never come.
                let err_tx = tx.clone();
                tokio::spawn(async move {
                    if let Err(err) =
                        sftp::archive_remote_stream(&pool, &server, &paths, flat, tx).await
                    {
                        // The receiver is gone: nobody is listening any more.
                        let _ = err_tx.send(Err(err)).await;
                    }
                });
            }
            None => {
                let task_tx = tx.clone();
                let err_tx = tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(err) = sftp::archive_local_stream(&paths, flat, task_tx) {
                        let _ = err_tx.blocking_send(Err(err));
                    }
                });
            }
        }
        // `mpsc::Receiver` is not a `Stream` (it only offers `async recv`), so
        // adapt it with `poll_fn` over the public `recv`. This is what
        // `tokio_stream::wrappers` would do, without the extra dependency for a
        // single call site.
        Ok(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)))
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;

    fn make_chunk(
        id: Sid,
        path: &str,
        offset: u64,
        len: u64,
        tasks: Vec<PieceTask>,
        deadline: Instant,
    ) -> PendingChunk {
        PendingChunk {
            id,
            path: path.to_string(),
            offset,
            len,
            pool: SftpPool::default(),
            tasks: tasks.into(),
            deadline,
        }
    }

    #[tokio::test]
    async fn upload_manager_acks_chunks_in_fifo_order_when_pieces_finish_out_of_order() {
        let mut mgr = RemoteUploadManager::new();
        let (tx0, rx0) = oneshot::channel::<()>();
        let (tx1, rx1) = oneshot::channel::<()>();

        let t0 = tokio::spawn(async move {
            let _ = rx0.await;
            Ok(())
        });
        let t1 = tokio::spawn(async move {
            let _ = rx1.await;
            Ok(())
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        mgr.inflight_pieces = 2;
        mgr.pending
            .push_back(make_chunk(Sid(1), "/a.bin", 0, 100, vec![t0], deadline));
        mgr.pending
            .push_back(make_chunk(Sid(1), "/a.bin", 100, 100, vec![t1], deadline));

        // Chunk 1 finishes BEFORE chunk 0; `poll_front` must still yield chunk 0 first.
        tx1.send(()).unwrap();
        tokio::task::yield_now().await;

        // Exercise cancel-safety: poll_front once while chunk 0 is still pending,
        // cancel it via a short timeout, then release chunk 0 and confirm no
        // chunk or ACK was lost.
        let cancelled = tokio::time::timeout(Duration::from_millis(20), mgr.poll_front()).await;
        assert!(cancelled.is_err(), "front chunk should still be waiting");
        assert_eq!(mgr.inflight_pieces(), 2);

        tx0.send(()).unwrap();
        match mgr.poll_front().await {
            FrontOutcome::Ack(id, path, off) => {
                assert_eq!((id, path.as_str(), off), (Sid(1), "/a.bin", 0));
            }
            _ => panic!("expected Ack for chunk 0"),
        }
        assert_eq!(mgr.inflight_pieces(), 1);

        match mgr.poll_front().await {
            FrontOutcome::Ack(id, path, off) => {
                assert_eq!((id, path.as_str(), off), (Sid(1), "/a.bin", 100));
            }
            _ => panic!("expected Ack for chunk 1"),
        }
        assert_eq!(mgr.inflight_pieces(), 0);
        assert!(!mgr.has_pending());
    }

    #[tokio::test]
    async fn upload_manager_overlap_and_abort_isolate_concurrent_files() {
        let mut mgr = RemoteUploadManager::new();
        let deadline = Instant::now() + Duration::from_secs(10);

        let a_task = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        let b_task = tokio::spawn(async { Ok(()) });

        mgr.inflight_pieces = 2;
        mgr.pending.push_back(make_chunk(
            Sid(1),
            "/a.bin",
            0,
            4096,
            vec![a_task],
            deadline,
        ));
        mgr.pending.push_back(make_chunk(
            Sid(1),
            "/b.bin",
            0,
            4096,
            vec![b_task],
            deadline,
        ));

        assert!(mgr.overlaps_pending(&(Sid(1), "/a.bin".into()), 0, 4096));
        assert!(mgr.overlaps_pending(&(Sid(1), "/a.bin".into()), 2048, 4096));
        assert!(!mgr.overlaps_pending(&(Sid(1), "/a.bin".into()), 4096, 4096));
        assert!(!mgr.overlaps_pending(&(Sid(2), "/a.bin".into()), 0, 4096));

        // Aborting /a.bin must cancel only /a.bin and keep /b.bin ready to ACK.
        mgr.abort_path(&(Sid(1), "/a.bin".into())).await;
        assert_eq!(mgr.inflight_pieces(), 1);
        assert!(mgr.has_pending());
        match mgr.poll_front().await {
            FrontOutcome::Ack(id, path, off) => {
                assert_eq!((id, path.as_str(), off), (Sid(1), "/b.bin", 0));
            }
            _ => panic!("expected /b.bin to remain intact"),
        }
        assert_eq!(mgr.inflight_pieces(), 0);
    }

    #[tokio::test]
    async fn upload_manager_times_out_stalled_front_chunk() {
        let mut mgr = RemoteUploadManager::new();
        let stalled = tokio::spawn(async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(())
        });
        mgr.inflight_pieces = 1;
        mgr.pending.push_back(make_chunk(
            Sid(1),
            "/slow.bin",
            0,
            1024,
            vec![stalled],
            Instant::now() + Duration::from_millis(20),
        ));

        match mgr.poll_front().await {
            FrontOutcome::TransportError(mut chunk, err) => {
                assert!(err.to_string().contains("超时"));
                // Clean up the remaining task handle.
                while let Some(t) = chunk.tasks.pop_front() {
                    t.abort();
                }
            }
            _ => panic!("expected TransportError on timeout"),
        }
    }
}
