//! SFTP orchestration for a [`Session`]: remote shells go through the SFTP
//! pool (openssh-sftp-client + hard timeout), local shells run blocking
//! `std::fs` operations on a background thread (see 已知坑 11).

use std::future::Future;

use anyhow::{bail, Result};
use bytes::Bytes;
use sshweb_core::Sid;

use super::{Session, ShellTarget};
use crate::sftp;
use crate::sftp::{ContainerPool, SftpPool};
use crate::utils::resolve_start_dir;
use crate::web::protocol::{ContainerTarget, ServerConfig, WsServer};

/// How many 64 KiB chunks may be queued between an archive producer and the
/// HTTP response body.
///
/// **Bounded on purpose**: the local walker produces at disk speed, so an
/// unbounded queue meant a slow browser made the whole ZIP pile up in memory
/// (a multi-GB directory download). Eight chunks (~512 KiB) cover several
/// response writes without ever letting the archive run far ahead of the
/// client. The chunk size is `sftp/zip.rs::ARCHIVE_CHUNK` (64 KiB).
const ARCHIVE_QUEUE_CAP: usize = 8;

/// Size of the very first chunk in a streaming editor read (64 KiB) so the
/// browser paints the first screen as fast as possible while subsequent chunks
/// stream at the full 256 KiB stride.
const EDITOR_FIRST_CHUNK: u32 = 64 * 1024;

/// Threshold above which [`Session::sftp_read`] switches from a single
/// [`WsServer::SftpData`] frame to progressive [`WsServer::SftpDataChunk`]
/// streaming via [`sftp::DownloadReader`]'s sliding window (64 KiB).
const EDITOR_STREAM_THRESHOLD: u64 = 64 * 1024;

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
        let (server, pool) = match self.shell_target(id) {
            Some(ShellTarget::Remote(server, pool)) => (server, pool),
            Some(ShellTarget::Container(server, ctr, cpool)) => {
                match sftp::probe_container(&cpool, server.as_ref(), &ctr).await {
                    Ok((cwd, user)) => {
                        self.send(WsServer::SftpOpenResult(id, cwd, user, None));
                    }
                    Err(err) => {
                        self.send(WsServer::SftpOpenResult(
                            id,
                            "/".into(),
                            String::new(),
                            Some(format!("打开容器文件管理失败：{err:#}")),
                        ));
                    }
                }
                return;
            }
            Some(ShellTarget::Local) => {
                // Local shell: browse the server's own filesystem, starting at
                // the configured 「本机」home when it is set and exists.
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
            }
            None => {
                self.error("打开文件管理失败：终端不存在".to_string());
                return;
            }
        };

        // Configured identity: connect, probe and prove SFTP permission in one
        // connection, then open at the terminal's known directory or its
        // login home. The browse sid is the per-server headless shell (all
        // terminals of this server share it); `id` still names the terminal
        // whose known cwd seeds the initial directory.
        let browse_sid = match self.connect_sftp_shell(server.clone()) {
            Ok(sid) => sid,
            Err(err) => {
                self.error(format!("打开文件管理失败：{err:#}"));
                return;
            }
        };
        self.probe_and_report(browse_sid, id, &server, &pool, true, true)
            .await;
    }

    /// Probe a headless SFTP shell's login directory and user over its own
    /// pool connection (created lazily; cached for subsequent opens), then
    /// announce the browse start to the client. Failures are reported through
    /// the `notice` field so the client always gets a final result toast
    /// (success is signalled by a clean probe, i.e. no notice).
    pub async fn sftp_probe(&self, id: Sid) {
        match self.shell_target(id) {
            Some(ShellTarget::Remote(server, pool)) => {
                self.probe_and_report(id, id, &server, &pool, false, false)
                    .await;
            }
            Some(ShellTarget::Container(server, ctr, cpool)) => {
                match sftp::probe_container(&cpool, server.as_ref(), &ctr).await {
                    Ok((cwd, user)) => {
                        self.send(WsServer::SftpOpenResult(id, cwd, user, None));
                    }
                    Err(err) => {
                        self.send(WsServer::SftpOpenResult(
                            id,
                            "/".into(),
                            String::new(),
                            Some(format!("打开容器文件管理失败：{err:#}")),
                        ));
                    }
                }
            }
            _ => {}
        }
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
                    let latest_startup = self
                        .config()
                        .unique_server_startup_dir_for(&server.target_key())
                        .unwrap_or_else(|| server.startup_dir.clone());
                    let base = shell_cwd
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| {
                            if latest_startup.trim().is_empty() {
                                home.clone()
                            } else {
                                latest_startup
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
                        .unwrap_or(browse_sid)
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
                |server, ctr, pool, cp| async move {
                    sftp::list_container(&pool, server.as_ref(), &ctr, &cp).await
                },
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
        let dir_for_ctr = path.clone();
        let dir_for_send = path.clone();
        let names = self
            .run_target(
                id,
                move |pool, server| {
                    let dir = path.clone();
                    async move { sftp::suggest_remote(&pool, &server, &dir).await }
                },
                move || sftp::suggest_local(&dir_for_local),
                move |server, ctr, pool| async move {
                    sftp::suggest_container(&pool, server.as_ref(), &ctr, &dir_for_ctr).await
                },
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

    /// Compute properties (recursive file/dir counts, total size, and
    /// single-target metadata) for one or more paths, replying with
    /// [`WsServer::SftpProps`].
    pub async fn sftp_props(&self, id: Sid, req_id: u32, paths: Vec<String>) -> Result<()> {
        if paths.is_empty() {
            bail!("未指定路径");
        }
        if paths.len() > MAX_BATCH_PATHS {
            bail!("一次最多统计 {MAX_BATCH_PATHS} 项");
        }
        let remote_paths = paths.clone();
        let ctr_paths = paths.clone();
        let info = self
            .run_target(
                id,
                move |pool, server| async move {
                    sftp::props_remote(&pool, &server, &remote_paths).await
                },
                move || sftp::props_local(&paths),
                move |server, ctr, pool| async move {
                    sftp::props_container(&pool, server.as_ref(), &ctr, &ctr_paths).await
                },
                "props task",
            )
            .await?;
        self.send(WsServer::SftpProps(id, req_id, info));
        Ok(())
    }

    /// Change Unix permission bits on a file or directory (optionally
    /// recursively) and acknowledge with [`WsServer::SftpOk`].
    pub async fn sftp_chmod(
        &self,
        id: Sid,
        path: String,
        mode: u32,
        recursive: bool,
    ) -> Result<()> {
        self.run_path_op(
            id,
            path,
            "chmod task",
            move |pool, server, rp| async move {
                sftp::chmod_remote(&pool, &server, &rp, mode, recursive).await
            },
            move |lp| sftp::chmod_local(&lp, mode, recursive),
            move |server, ctr, pool, cp| async move {
                sftp::chmod_container(&pool, server.as_ref(), &ctr, &cp, mode, recursive).await
            },
            None,
        )
        .await
    }

    /// Read the last `max_bytes` of a file for live log tailing and reply with
    /// [`WsServer::SftpTailResult`].
    pub async fn sftp_tail(
        &self,
        id: Sid,
        req_id: u32,
        path: String,
        max_bytes: u32,
    ) -> Result<()> {
        let path_for_send = path.clone();
        let (bytes, file_size, truncated) = self
            .run_path_ret(
                id,
                &path_for_send,
                "tail task",
                move |pool, server, rp| async move {
                    sftp::tail_remote(&pool, &server, &rp, max_bytes).await
                },
                move |lp| sftp::tail_local(&lp, max_bytes),
                move |server, ctr, pool, cp| async move {
                    sftp::tail_container(&pool, server.as_ref(), &ctr, &cp, max_bytes).await
                },
            )
            .await?;
        self.send(WsServer::SftpTailResult(
            id,
            req_id,
            path_for_send,
            bytes,
            file_size,
            truncated,
        ));
        Ok(())
    }

    /// Recursively search filenames or file contents under `root` and reply
    /// with [`WsServer::SftpSearchResult`].
    pub async fn sftp_search(
        &self,
        id: Sid,
        req_id: u32,
        root: String,
        query: String,
        content_mode: bool,
        regex_mode: bool,
    ) -> Result<()> {
        let config = self.config();
        let (hits, truncated) = match self.shell_target(id) {
            Some(ShellTarget::Remote(server, _pool)) => {
                sftp::search_remote(
                    &server,
                    Some(&config),
                    &root,
                    &query,
                    content_mode,
                    regex_mode,
                )
                .await?
            }
            Some(ShellTarget::Container(server, ctr, pool)) => {
                sftp::search_container(
                    &pool,
                    server.as_ref(),
                    &ctr,
                    &root,
                    &query,
                    content_mode,
                    regex_mode,
                )
                .await?
            }
            Some(ShellTarget::Local) => {
                Self::run_local(
                    move || sftp::search_local(&root, &query, content_mode, regex_mode),
                    "search task",
                )
                .await?
            }
            None => bail!("终端不存在"),
        };
        self.send(WsServer::SftpSearchResult(id, req_id, hits, truncated));
        Ok(())
    }

    /// Read a file for a shell.
    ///
    /// Files up to [`EDITOR_STREAM_THRESHOLD`] (256 KiB) are sent in a single
    /// [`WsServer::SftpData`] frame. Larger files (up to [`MAX_EDITOR_BYTES`])
    /// stream through [`Self::download_reader`] — reusing the 16 × 256 KiB
    /// remote sliding window instead of stop-and-wait `fs.read` — and emit
    /// [`WsServer::SftpDataChunk`] frames so the editor renders the first
    /// screen immediately while the rest loads in the background.
    pub async fn sftp_read(&self, id: Sid, path: String) -> Result<()> {
        let path_for_send = path.clone();
        // Stat first so an oversized file is refused **without** reading it,
        // and so we know whether to stream in chunks.
        let stat_size = match self.download_size(id, &path).await {
            Ok(size) if size > MAX_EDITOR_BYTES => {
                anyhow::bail!(
                    "文件过大（{}），编辑器无法打开，请下载后查看",
                    format_size(size)
                );
            }
            Ok(size) => Some(size),
            Err(_) => None,
        };

        if let Some(total) = stat_size.filter(|&s| s > EDITOR_STREAM_THRESHOLD) {
            return self.sftp_read_stream(id, path_for_send, total).await;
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

    /// Stream an editor file over [`Self::download_reader`] — 64 KiB first
    /// chunk flushed immediately for instant first-screen paint, followed by
    /// 256 KiB sliding-window chunks — enforcing [`MAX_EDITOR_BYTES`] on the
    /// actual bytes read (in case the file grew after the initial `stat`).
    async fn sftp_read_stream(&self, id: Sid, path: String, total: u64) -> Result<()> {
        const CHUNK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        let mut reader = self
            .download_reader(id, &path, 0, MAX_EDITOR_BYTES + 1)
            .await?;
        reader.set_first_piece(EDITOR_FIRST_CHUNK);
        let mut offset: u64 = 0;

        loop {
            let next = match tokio::time::timeout(CHUNK_TIMEOUT, reader.next_chunk()).await {
                Ok(Ok(chunk)) => chunk,
                Ok(Err(err)) => {
                    reader.close().await;
                    return Err(err);
                }
                Err(_) => {
                    reader.close().await;
                    anyhow::bail!("读取文件超时（{CHUNK_TIMEOUT:?}）");
                }
            };
            match next {
                Some(chunk) => {
                    let len = chunk.len() as u64;
                    let next_total = offset.saturating_add(len);
                    if next_total > MAX_EDITOR_BYTES {
                        reader.close().await;
                        anyhow::bail!(
                            "文件过大（{}），编辑器无法打开，请下载后查看",
                            format_size(next_total)
                        );
                    }
                    let advertised = total.max(next_total);
                    self.send(WsServer::SftpDataChunk(
                        id,
                        path.clone(),
                        offset,
                        advertised,
                        chunk,
                        false,
                    ));
                    offset = next_total;
                }
                None => {
                    if offset == 0 {
                        self.send(WsServer::SftpData(id, path, Bytes::new()));
                    } else {
                        self.send(WsServer::SftpDataChunk(
                            id,
                            path,
                            offset,
                            offset,
                            Bytes::new(),
                            true,
                        ));
                    }
                    reader.close().await;
                    return Ok(());
                }
            }
        }
    }

    /// Read a whole file for a shell (remote SFTP or local fs).
    async fn read_file(&self, id: Sid, path: &str) -> Result<Bytes> {
        self.run_path_ret(
            id,
            path,
            "read task",
            |pool, server, rp| async move { sftp::read_remote(&pool, &server, &rp).await },
            |lp| sftp::read_local(&lp),
            |server, ctr, pool, cp| async move {
                sftp::read_container(&pool, server.as_ref(), &ctr, &cp).await
            },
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
            |server, ctr, pool, cp| async move {
                sftp::size_container(&pool, server.as_ref(), &ctr, &cp).await
            },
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
            Some(ShellTarget::Remote(server, pool)) => {
                Self::remote_timeout(
                    &pool,
                    sftp::reader_remote(&pool, &server, &path, offset, length),
                )
                .await
            }
            Some(ShellTarget::Container(server, ctr, pool)) => {
                sftp::reader_container(&pool, server.as_ref(), &ctr, &path, offset, length).await
            }
            Some(ShellTarget::Local) => sftp::reader_local(&path, offset, length).await,
            None => bail!("终端不存在"),
        }
    }

    /// Run a remote SFTP operation under a hard timeout.
    ///
    /// Without a timeout, a single stalled SFTP request (e.g. a dead-but-not-
    /// detected SSH tunnel over a jump host) makes every later operation for
    /// the shell queue behind it forever — the file manager appears frozen.
    /// On timeout the cached connection is dropped so the next operation
    /// reconnects fresh.
    pub(super) async fn remote_timeout<T, E>(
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
    async fn run_target<T, R, Fut, L, C, CFut>(
        &self,
        id: Sid,
        remote: R,
        local: L,
        container: C,
        label: &'static str,
    ) -> Result<T>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce() -> Result<T> + Send + 'static,
        C: FnOnce(Option<ServerConfig>, ContainerTarget, ContainerPool) -> CFut + Send,
        CFut: Future<Output = Result<T>> + Send,
    {
        match self.shell_target(id) {
            Some(ShellTarget::Remote(server, pool)) => {
                let fut = remote(pool.clone(), server);
                Self::remote_timeout(&pool, fut).await
            }
            Some(ShellTarget::Container(server, ctr, pool)) => container(server, ctr, pool).await,
            Some(ShellTarget::Local) => Self::run_local(local, label).await,
            None => bail!("终端不存在"),
        }
    }

    /// [`Self::run_target`] followed by an `SftpOk` acknowledgement — the
    /// common shape of the write/mkdir/remove/rename/copy operations.
    #[allow(clippy::too_many_arguments)]
    async fn run_and_ack<T, R, Fut, L, C, CFut>(
        &self,
        id: Sid,
        remote: R,
        local: L,
        container: C,
        label: &'static str,
        ack_path: String,
        ack_offset: Option<u64>,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce() -> Result<T> + Send + 'static,
        C: FnOnce(Option<ServerConfig>, ContainerTarget, ContainerPool) -> CFut + Send,
        CFut: Future<Output = Result<T>> + Send,
    {
        self.run_target(id, remote, local, container, label).await?;
        match ack_offset {
            Some(offset) => self.send(WsServer::SftpWriteOk(id, ack_path, offset)),
            None => self.send(WsServer::SftpOk(id, ack_path)),
        }
        Ok(())
    }

    /// Single-path wrapper over [`Self::run_and_ack`].
    #[allow(clippy::too_many_arguments)]
    async fn run_path_op<T, R, Fut, L, C, CFut>(
        &self,
        id: Sid,
        path: String,
        label: &'static str,
        remote: R,
        local: L,
        container: C,
        ack_offset: Option<u64>,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String) -> Result<T> + Send + 'static,
        C: FnOnce(Option<ServerConfig>, ContainerTarget, ContainerPool, String) -> CFut + Send,
        CFut: Future<Output = Result<T>> + Send,
    {
        let ack_path = path.clone();
        let rp = path.clone();
        let cp = path.clone();
        let lp = path;
        self.run_and_ack(
            id,
            move |pool, server| remote(pool, server, rp),
            move || local(lp),
            move |server, ctr, pool| container(server, ctr, pool, cp),
            label,
            ack_path,
            ack_offset,
        )
        .await
    }

    /// Two-path wrapper over [`Self::run_and_ack`] for rename/copy.
    #[allow(clippy::too_many_arguments)]
    async fn run_pair_op<T, R, Fut, L, C, CFut>(
        &self,
        id: Sid,
        from: String,
        to: String,
        label: &'static str,
        remote: R,
        local: L,
        container: C,
    ) -> Result<()>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String, String) -> Result<T> + Send + 'static,
        C: FnOnce(Option<ServerConfig>, ContainerTarget, ContainerPool, String, String) -> CFut
            + Send,
        CFut: Future<Output = Result<T>> + Send,
    {
        let ack_path = from.clone();
        let rf = from.clone();
        let cf = from.clone();
        let lf = from;
        let rt = to.clone();
        let ct = to.clone();
        let lt = to;
        self.run_and_ack(
            id,
            move |pool, server| remote(pool, server, rf, rt),
            move || local(lf, lt),
            move |server, ctr, pool| container(server, ctr, pool, cf, ct),
            label,
            ack_path,
            None,
        )
        .await
    }

    /// Single-path wrapper over [`Self::run_target`] that returns the value.
    async fn run_path_ret<T, R, Fut, L, C, CFut>(
        &self,
        id: Sid,
        path: &str,
        label: &'static str,
        remote: R,
        local: L,
        container: C,
    ) -> Result<T>
    where
        T: Send + 'static,
        R: FnOnce(SftpPool, ServerConfig, String) -> Fut + Send,
        Fut: Future<Output = Result<T>> + Send,
        L: FnOnce(String) -> Result<T> + Send + 'static,
        C: FnOnce(Option<ServerConfig>, ContainerTarget, ContainerPool, String) -> CFut + Send,
        CFut: Future<Output = Result<T>> + Send,
    {
        let rp = path.to_owned();
        let cp = path.to_owned();
        let lp = path.to_owned();
        self.run_target(
            id,
            move |pool, server| remote(pool, server, rp),
            move || local(lp),
            move |server, ctr, pool| container(server, ctr, pool, cp),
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
                move |server, ctr, pool, cp| async move {
                    sftp::size_container(&pool, server.as_ref(), &ctr, &cp).await
                },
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
        let cp = path.clone();
        let lp = path;
        self.run_target(
            id,
            move |pool, server| async move { sftp::remove_remote(&pool, &server, &rp, false).await },
            move || sftp::remove_local(&lp, false),
            move |server, ctr, pool| async move {
                sftp::remove_container(&pool, server.as_ref(), &ctr, &cp, false).await
            },
            "remove task",
        )
        .await
        .map(|_| ())
    }

    /// Apply a whole-file write and notify the client on success.
    pub(crate) async fn sftp_write(&self, id: Sid, path: String, data: Bytes) -> Result<()> {
        let ld = data.clone();
        let cd = data.clone();
        self.run_path_op(
            id,
            path,
            "write task",
            move |pool, server, rp| async move {
                sftp::write_remote(&pool, &server, &rp, &data).await
            },
            move |lp| sftp::write_local(&lp, &ld),
            move |server, ctr, pool, cp| async move {
                sftp::write_container(&pool, server.as_ref(), &ctr, &cp, &cd).await
            },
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
            move |server, ctr, pool, cp| async move {
                sftp::mkdir_container(&pool, server.as_ref(), &ctr, &cp).await
            },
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
            move |server, ctr, pool, cp| async move {
                sftp::remove_container(&pool, server.as_ref(), &ctr, &cp, is_dir).await
            },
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
            let cp = path.clone();
            let lp = path.clone();
            match self
                .run_target(
                    id,
                    move |pool, server| async move {
                        sftp::remove_remote(&pool, &server, &rp, is_dir).await
                    },
                    move || sftp::remove_local(&lp, is_dir),
                    move |server, ctr, pool| async move {
                        sftp::remove_container(&pool, server.as_ref(), &ctr, &cp, is_dir).await
                    },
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
            move |server, ctr, pool, cf, ct| async move {
                sftp::rename_container(&pool, server.as_ref(), &ctr, &cf, &ct).await
            },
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
            let cf = from.clone();
            let ct = to.clone();
            let lf = from.clone();
            let lt = to.clone();
            match self
                .run_target(
                    id,
                    move |pool, server| async move {
                        sftp::rename_remote(&pool, &server, &rf, &rt).await
                    },
                    move || sftp::rename_local(&lf, &lt),
                    move |server, ctr, pool| async move {
                        sftp::rename_container(&pool, server.as_ref(), &ctr, &cf, &ct).await
                    },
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
            Some(ShellTarget::Remote(server, pool)) => {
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
            Some(ShellTarget::Container(server, ctr, pool)) => {
                sftp::copy_container(&pool, server.as_ref(), &ctr, from, to).await
            }
            Some(ShellTarget::Local) => {
                let lf = from.to_string();
                let lt = to.to_string();
                Self::run_local(move || sftp::copy_local(&lf, &lt), "复制失败").await
            }
            None => bail!("终端不存在"),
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
            Some(ShellTarget::Remote(server, pool)) => {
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
            Some(ShellTarget::Container(server, ctr, pool)) => {
                let err_tx = tx.clone();
                tokio::spawn(async move {
                    if let Err(err) = sftp::archive_container_stream(
                        &pool,
                        server.as_ref(),
                        &ctr,
                        &paths,
                        flat,
                        tx,
                    )
                    .await
                    {
                        let _ = err_tx.send(Err(err)).await;
                    }
                });
            }
            Some(ShellTarget::Local) => {
                let task_tx = tx.clone();
                let err_tx = tx.clone();
                tokio::task::spawn_blocking(move || {
                    if let Err(err) = sftp::archive_local_stream(&paths, flat, task_tx) {
                        let _ = err_tx.blocking_send(Err(err));
                    }
                });
            }
            None => bail!("终端不存在"),
        }
        // `mpsc::Receiver` is not a `Stream` (it only offers `async recv`), so
        // adapt it with `poll_fn` over the public `recv`. This is what
        // `tokio_stream::wrappers` would do, without the extra dependency for a
        // single call site.
        Ok(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)))
    }
}
