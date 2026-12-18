//! Single-handle cross-chunk sliding-window remote upload pipeline (已知坑 77).
//!
//! Owned exclusively by the `Session`'s single `WriteOp` FIFO worker so it
//! requires no locks. Reuses one remote SFTP file handle across consecutive
//! 4 MiB chunks and overlaps up to [`MAX_UPLOAD_WINDOW_PIECES`] 256 KiB write
//! pieces on the wire while keeping `SftpWriteOk` acknowledgements strictly
//! FIFO and cancel-safe.

use std::collections::{HashMap, VecDeque};

use anyhow::{Context, Result};
use bytes::Bytes;
use sshweb_core::Sid;
use tokio::time::{Duration, Instant};

use super::Session;
use crate::sftp::{self, SftpPool};
use crate::web::protocol::{ServerConfig, WsServer};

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
type PieceTask = tokio::task::JoinHandle<std::result::Result<(), openssh_sftp_client::Error>>;

struct CachedUpload {
    handle: sftp::RemoteUploadHandle,
    pool: SftpPool,
    last_used: Instant,
}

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
    /// non-cancellable `tokio::select!` arm body). Returns the failed upload
    /// key so the caller can release it from the active-upload guard.
    pub(crate) async fn complete_front(
        &mut self,
        session: &Session,
        outcome: FrontOutcome,
    ) -> Option<UploadKey> {
        match outcome {
            FrontOutcome::Ack(id, path, offset) => {
                session.send(WsServer::SftpWriteOk(id, path, offset));
                None
            }
            FrontOutcome::SftpError(chunk, err) => {
                let key = (chunk.id, chunk.path.clone());
                let err = anyhow::Error::from(err);
                let invalidate = !sftp::is_operation_error(&err);
                self.fail_chunk(
                    session,
                    chunk,
                    err.context("SFTP write-at failed"),
                    invalidate,
                )
                .await;
                Some(key)
            }
            FrontOutcome::TransportError(chunk, err) => {
                let key = (chunk.id, chunk.path.clone());
                self.fail_chunk(session, chunk, err, true).await;
                Some(key)
            }
        }
    }

    /// Submit one remote `WriteAt` chunk onto the single-handle sliding window.
    /// Returns `false` if the submission failed (error already reported).
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn submit_write_at(
        &mut self,
        session: &Session,
        id: Sid,
        path: String,
        offset: u64,
        data: Bytes,
        server: ServerConfig,
        pool: SftpPool,
    ) -> bool {
        let key = (id, path.clone());
        let len = data.len() as u64;

        if offset == 0 {
            // Fresh upload (or overwrite): clear any prior state for this path
            // and await the truncating OPEN before accepting subsequent chunks
            // so `truncate` can never race ahead of or behind offset > 0
            // writes.
            self.abort_path(&key).await;
            if !self
                .open_and_cache(session, &key, &server, &pool, true)
                .await
            {
                return false;
            }
        } else {
            // If a watchdog retry overlaps an already in-flight chunk for the
            // same file, drain that file first so the two writes never race.
            if self.overlaps_pending(&key, offset, len) && !self.drain_path(session, &key).await {
                return false;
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
                    return false;
                }
                self.handles.remove(&key);
                if !self
                    .open_and_cache(session, &key, &server, &pool, false)
                    .await
                {
                    return false;
                }
            }
        }

        let Some(cached) = self.handles.get(&key) else {
            return false;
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
        true
    }

    /// Wait for every in-flight remote chunk belonging to `key` to complete in
    /// order, sending each `SftpWriteOk`. Returns `false` if any chunk failed
    /// (error has already been reported and the handle cleaned up).
    pub(crate) async fn drain_path(&mut self, session: &Session, key: &UploadKey) -> bool {
        let mut matching = self.take_pending_for(key);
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
        let doomed = self.take_pending_for(key);
        self.abort_chunk_list(doomed).await;

        if let Some(cached) = self.handles.remove(key) {
            let _ = tokio::time::timeout(UPLOAD_CLOSE_CLEANUP_TIMEOUT, cached.handle.close()).await;
        }
    }

    /// Close cached upload handles that have been idle longer than
    /// [`UPLOAD_HANDLE_IDLE_TTL`] and have no in-flight chunks. Returns the
    /// evicted keys so the caller can release them from the active-upload
    /// guard.
    pub(crate) async fn evict_idle(&mut self) -> Vec<UploadKey> {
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
        for key in &expired {
            if let Some(cached) = self.handles.remove(key) {
                let _ =
                    tokio::time::timeout(UPLOAD_CLOSE_CLEANUP_TIMEOUT, cached.handle.close()).await;
            }
        }
        expired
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

    async fn open_and_cache(
        &mut self,
        session: &Session,
        key: &UploadKey,
        server: &ServerConfig,
        pool: &SftpPool,
        truncate: bool,
    ) -> bool {
        match Session::remote_timeout(
            pool,
            sftp::open_upload_remote(pool, server, &key.1, truncate),
        )
        .await
        {
            Ok(handle) => {
                self.evict_if_full(key).await;
                self.handles.insert(
                    key.clone(),
                    CachedUpload {
                        handle,
                        pool: pool.clone(),
                        last_used: Instant::now(),
                    },
                );
                true
            }
            Err(err) => {
                session.error(format!("写入失败（{}）：{err:#}", key.1));
                false
            }
        }
    }

    fn take_pending_for(&mut self, key: &UploadKey) -> VecDeque<PendingChunk> {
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
        matching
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

        // Chunk 1 finishes BEFORE chunk 0; `poll_front` must still yield chunk
        // 0 first.
        tx1.send(()).unwrap();
        tokio::task::yield_now().await;

        // Exercise cancel-safety: poll_front once while chunk 0 is still
        // pending, cancel it via a short timeout, then release chunk 0 and
        // confirm no chunk or ACK was lost.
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
