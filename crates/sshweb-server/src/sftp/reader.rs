//! Streaming file readers over local disk or SFTP, used to back HTTP Range
//! downloads without buffering the whole file.

use std::collections::VecDeque;

use anyhow::{Context, Result};
use bytes::{Buf, Bytes, BytesMut};

use super::pool::SftpPool;
use crate::web::protocol::ServerConfig;

/// Bytes per SFTP read request.
///
/// OpenSSH's sftp-server advertises 256 KiB, and the client library never asks
/// for more than the server allows in one request. A server with a smaller
/// limit shrinks the piece after its first short reply — see [`next_piece`].
const READ_PIECE_BYTES: u32 = 256 * 1024;

/// Continuous sliding-window depth for one remote download.
///
/// Keeping 16 × 256 KiB (4 MiB) continuously in flight — refilling one slot
/// the moment the front read resolves, rather than waiting for a whole wave to
/// drain — hides high RTT and keeps the channel busy while the caller streams
/// the popped chunk to HTTP / ZIP (已知坑 79). Sits comfortably inside the
/// 8 MiB SSH channel receive window configured in `ssh.rs::make_config`.
const MAX_INFLIGHT_READS: usize = 16;

/// One in-flight SFTP read in [`DownloadReader::Remote`]'s sliding window.
struct InflightRead {
    offset: u64,
    want: u32,
    task:
        tokio::task::JoinHandle<std::result::Result<Option<BytesMut>, openssh_sftp_client::Error>>,
}

/// A chunked reader over a file (local disk or remote SFTP), used to stream
/// downloads with HTTP Range support without buffering the whole file.
pub struct DownloadReader(ReaderInner);

enum ReaderInner {
    /// Reading from the local filesystem.
    Local {
        /// Open file handle positioned at the requested offset.
        file: tokio::fs::File,
        /// Number of bytes left to send in this range.
        remaining: u64,
        /// Optional smaller size for the very first chunk (e.g. 64 KiB for
        /// fast editor first-screen rendering) before switching to 256 KiB.
        first_piece: Option<u32>,
    },
    /// Reading from a remote SFTP file over a continuous single-handle sliding
    /// window.
    Remote {
        /// Open remote file handle (`Option` so [`DownloadReader::close`] can
        /// take it even though [`DownloadReader`] implements [`Drop`]). Clones
        /// share the same underlying SFTP handle (zero extra `OPEN`/`CLOSE`).
        file: Option<openssh_sftp_client::file::File>,
        /// Bytes requested per read; shrunk if the server returns a short
        /// reply.
        piece: u32,
        /// Optional smaller size for the very first SFTP read request so the
        /// first chunk returns faster while subsequent window slots pipeline
        /// full `piece` (256 KiB) reads.
        first_piece: Option<u32>,
        /// Offset of the next read request to submit.
        requested: u64,
        /// End of the requested range (exclusive).
        end: u64,
        /// In-flight reads in ascending offset order.
        inflight: VecDeque<InflightRead>,
        /// Unconsumed tail of the last popped piece when
        /// [`DownloadReader::read`] asked for fewer bytes than one
        /// piece.
        remainder: Option<Bytes>,
    },
    /// Streaming byte chunks produced by an async producer task (used for
    /// container `exec` file reads & HTTP Range downloads).
    Stream {
        rx: tokio::sync::mpsc::Receiver<Result<Bytes>>,
        remainder: Option<Bytes>,
    },
}

impl Drop for DownloadReader {
    fn drop(&mut self) {
        if let ReaderInner::Remote { inflight, .. } = &mut self.0 {
            abort_inflight(inflight);
        }
    }
}

impl DownloadReader {
    /// Wrap an already-opened remote SFTP file handle in the continuous
    /// sliding-window read-ahead pipeline (used by both HTTP Range downloads
    /// and streaming remote ZIP archives, 已知坑 79).
    pub(crate) fn from_remote_file(
        file: openssh_sftp_client::file::File,
        offset: u64,
        end: u64,
    ) -> Self {
        DownloadReader(ReaderInner::Remote {
            file: Some(file),
            piece: READ_PIECE_BYTES,
            first_piece: None,
            requested: offset.min(end),
            end,
            inflight: VecDeque::with_capacity(MAX_INFLIGHT_READS),
            remainder: None,
        })
    }

    /// Wrap a bounded chunk channel (e.g. streaming `<runtime> exec cat`).
    pub(crate) fn from_stream(rx: tokio::sync::mpsc::Receiver<Result<Bytes>>) -> Self {
        DownloadReader(ReaderInner::Stream {
            rx,
            remainder: None,
        })
    }

    /// Use a smaller size for the very first chunk (e.g. 64 KiB) before
    /// continuing at the default 256 KiB stride. Must be called before the
    /// first read.
    pub(crate) fn set_first_piece(&mut self, bytes: u32) {
        if bytes == 0 {
            return;
        }
        match &mut self.0 {
            ReaderInner::Local { first_piece, .. } | ReaderInner::Remote { first_piece, .. } => {
                *first_piece = Some(bytes);
            }
            ReaderInner::Stream { .. } => {}
        }
    }

    /// Pop the next prefetched piece without copying (remote variant; returns
    /// `None` at EOF).
    pub(crate) async fn next_chunk(&mut self) -> Result<Option<Bytes>> {
        match &mut self.0 {
            ReaderInner::Remote {
                file,
                piece,
                first_piece,
                requested,
                end,
                inflight,
                remainder,
            } => {
                if let Some(chunk) = remainder.take() {
                    return Ok(Some(chunk));
                }
                let Some(file) = file.as_ref() else {
                    return Ok(None);
                };
                next_piece(file, piece, first_piece, requested, end, inflight).await
            }
            ReaderInner::Local { first_piece, .. } => {
                let want = first_piece.take().unwrap_or(READ_PIECE_BYTES) as usize;
                let mut buf = vec![0u8; want];
                let n = self.read(&mut buf).await?;
                if n == 0 {
                    Ok(None)
                } else {
                    buf.truncate(n);
                    Ok(Some(Bytes::from(buf)))
                }
            }
            ReaderInner::Stream { rx, remainder } => {
                if let Some(chunk) = remainder.take() {
                    return Ok(Some(chunk));
                }
                match rx.recv().await {
                    Some(Ok(chunk)) => Ok(Some(chunk)),
                    Some(Err(err)) => Err(err),
                    None => Ok(None),
                }
            }
        }
    }

    /// Close the underlying remote handle cleanly when done.
    ///
    /// Aborts and awaits any remaining in-flight read tasks first so their
    /// `File` clones are dropped before `file.close().await` sends
    /// `SSH_FXP_CLOSE`.
    pub(crate) async fn close(mut self) {
        if let ReaderInner::Remote { file, inflight, .. } = &mut self.0 {
            abort_and_drain(inflight).await;
            if let Some(file) = file.take() {
                let _ = file.close().await;
            }
        }
    }

    /// Read up to `buf.len()` bytes, returning the number read (0 = EOF).
    pub async fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        match &mut self.0 {
            ReaderInner::Local {
                file, remaining, ..
            } => {
                use tokio::io::AsyncReadExt;
                let want = (*remaining).min(buf.len() as u64) as usize;
                if want == 0 {
                    return Ok(0);
                }
                let n = file.read(&mut buf[..want]).await?;
                *remaining -= n as u64;
                Ok(n)
            }
            ReaderInner::Remote {
                file,
                piece,
                first_piece,
                requested,
                end,
                inflight,
                remainder,
            } => {
                let mut chunk = if let Some(rest) = remainder.take() {
                    rest
                } else {
                    let Some(file) = file.as_ref() else {
                        return Ok(0);
                    };
                    match next_piece(file, piece, first_piece, requested, end, inflight).await? {
                        Some(chunk) => chunk,
                        None => return Ok(0),
                    }
                };
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    // The caller asked for less than a whole piece: keep the
                    // rest for the next call.
                    chunk.advance(n);
                    *remainder = Some(chunk);
                }
                Ok(n)
            }
            ReaderInner::Stream { rx, remainder } => {
                let mut chunk = if let Some(rest) = remainder.take() {
                    rest
                } else {
                    match rx.recv().await {
                        Some(Ok(chunk)) => chunk,
                        Some(Err(err)) => return Err(err),
                        None => return Ok(0),
                    }
                };
                let n = chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&chunk[..n]);
                if n < chunk.len() {
                    chunk.advance(n);
                    *remainder = Some(chunk);
                }
                Ok(n)
            }
        }
    }
}

/// Abort and drop every in-flight read task in the window (used in `Drop`).
fn abort_inflight(inflight: &mut VecDeque<InflightRead>) {
    while let Some(entry) = inflight.pop_front() {
        entry.task.abort();
    }
}

/// Abort every in-flight read task and await its cancellation so all cloned
/// `File` handles are dropped before the caller closes the remote handle.
async fn abort_and_drain(inflight: &mut VecDeque<InflightRead>) {
    let drained: Vec<InflightRead> = inflight.drain(..).collect();
    for entry in &drained {
        entry.task.abort();
    }
    for entry in drained {
        let _ = entry.task.await;
    }
}

/// Top up the sliding window to [`MAX_INFLIGHT_READS`] reads.
///
/// Each slot is `tokio::spawn`ed on a cheap `File::clone()` (sharing the same
/// remote handle) so its `SSH_FXP_READ` is submitted to the SFTP write queue
/// immediately, even while the caller is busy streaming the previous chunk.
fn refill_window(
    file: &openssh_sftp_client::file::File,
    piece: u32,
    first_piece: &mut Option<u32>,
    requested: &mut u64,
    end: u64,
    inflight: &mut VecDeque<InflightRead>,
) {
    while inflight.len() < MAX_INFLIGHT_READS && *requested < end {
        let step = first_piece.take().unwrap_or(piece);
        let offset = *requested;
        let want = (end - offset).min(u64::from(step)) as u32;
        let mut handle = file.clone();
        let task = tokio::spawn(async move {
            use tokio::io::AsyncSeekExt;
            handle
                .seek(std::io::SeekFrom::Start(offset))
                .await
                .map_err(openssh_sftp_client::Error::IOError)?;
            handle
                .read(want, BytesMut::with_capacity(want as usize))
                .await
        });
        inflight.push_back(InflightRead { offset, want, task });
        *requested = offset + u64::from(want);
    }
}

/// Await the front piece of the sliding window and immediately refill the
/// freed slot so the channel stays saturated across the caller's downstream
/// write.
///
/// On a short reply (`got < want`, e.g. a server with `max-read-length` below
/// [`READ_PIECE_BYTES`]), the tail of the window was requested at offsets that
/// assumed full pieces: it is aborted, `piece` is shrunk to `got`, `requested`
/// is rewound to `offset + got`, and the window is refilled at the new stride.
async fn next_piece(
    file: &openssh_sftp_client::file::File,
    piece: &mut u32,
    first_piece: &mut Option<u32>,
    requested: &mut u64,
    end: &mut u64,
    inflight: &mut VecDeque<InflightRead>,
) -> Result<Option<Bytes>> {
    refill_window(file, *piece, first_piece, requested, *end, inflight);
    let Some(entry) = inflight.pop_front() else {
        return Ok(None);
    };
    let reply = match entry.task.await {
        Ok(Ok(data)) => data,
        Ok(Err(err)) => {
            abort_and_drain(inflight).await;
            return Err(anyhow::anyhow!("SFTP read failed: {err}"));
        }
        Err(err) => {
            abort_and_drain(inflight).await;
            return Err(anyhow::anyhow!("SFTP read task failed: {err}"));
        }
    };
    let Some(data) = reply else {
        // EOF: the file is shorter than the size it was opened with.
        abort_and_drain(inflight).await;
        *end = entry.offset;
        *requested = entry.offset;
        return Ok(None);
    };
    let got = data.len() as u64;
    if got == 0 {
        abort_and_drain(inflight).await;
        *end = entry.offset;
        *requested = entry.offset;
        return Ok(None);
    }
    if got < u64::from(entry.want) {
        // Short reply: shrink piece size and rewind the window to the exact
        // next byte before returning so no bytes are skipped or duplicated.
        abort_and_drain(inflight).await;
        *piece = got as u32;
        *requested = entry.offset + got;
    }
    refill_window(file, *piece, first_piece, requested, *end, inflight);
    Ok(Some(data.freeze()))
}

/// Open a local file for streaming `length` bytes from `offset` onwards.
pub async fn reader_local(path: &str, offset: u64, length: u64) -> Result<DownloadReader> {
    use tokio::io::AsyncSeekExt;
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("cannot open file: {path}"))?;
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    Ok(DownloadReader(ReaderInner::Local {
        file,
        remaining: length,
        first_piece: None,
    }))
}

/// Size of a local file.
pub fn size_local(path: &str) -> Result<u64> {
    let meta = std::fs::metadata(path).with_context(|| format!("cannot stat file: {path}"))?;
    Ok(meta.len())
}

/// Stat a remote file and return its byte size (`0` if unknown).
async fn stat_remote(pool: &SftpPool, server: &ServerConfig, path: &str) -> Result<u64> {
    let client = pool.client(server).await?;
    let mut fs = client.fs();
    let meta = fs
        .metadata(path)
        .await
        .map_err(|e| anyhow::anyhow!("SFTP stat failed: {e}"))?;
    Ok(meta.len().unwrap_or(0))
}

/// Size of a remote file.
pub async fn size_remote(pool: &SftpPool, server: &ServerConfig, path: &str) -> Result<u64> {
    stat_remote(pool, server, path).await
}

/// Open a remote file for streaming `length` bytes from `offset` onwards.
///
/// `File` implements `AsyncSeek`, but the SFTP protocol has no seek: it only
/// records the local offset, which the following read sends as part of its
/// request. No read happens here — the first one is issued by the first
/// [`read`] call, so a download that never gets read costs nothing.
///
/// [`read`]: DownloadReader::read
pub async fn reader_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<DownloadReader> {
    let client = pool.client(server).await?;
    let size = stat_remote(pool, server, path).await?;
    let file = client
        .open(path)
        .await
        .map_err(|e| anyhow::anyhow!("SFTP open failed: {e}"))?;
    let end = offset.saturating_add(length).min(size);
    Ok(DownloadReader::from_remote_file(file, offset, end))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    // Minimal SFTP v3 packet types (draft-ietf-secsh-filexfer-02).
    const SSH_FXP_INIT: u8 = 1;
    const SSH_FXP_VERSION: u8 = 2;
    const SSH_FXP_OPEN: u8 = 3;
    const SSH_FXP_CLOSE: u8 = 4;
    const SSH_FXP_READ: u8 = 5;
    const SSH_FXP_WRITE: u8 = 6;
    const SSH_FXP_STATUS: u8 = 101;
    const SSH_FXP_HANDLE: u8 = 102;
    const SSH_FXP_DATA: u8 = 103;
    const SSH_FX_OK: u32 = 0;
    const SSH_FX_EOF: u32 = 1;

    struct MockStats {
        opens: AtomicUsize,
        closes: AtomicUsize,
        reads: AtomicUsize,
        writes: AtomicUsize,
        written: parking_lot::Mutex<Vec<u8>>,
    }

    /// Spawn a minimal in-memory SFTP v3 server over a `tokio::io::duplex`
    /// pipe and connect a real `openssh_sftp_client::Sftp` to it.
    async fn spawn_mock_sftp(
        file_bytes: Vec<u8>,
        max_read_reply: usize,
    ) -> (Arc<openssh_sftp_client::Sftp>, Arc<MockStats>) {
        let (client_io, mut server_io) = tokio::io::duplex(4 * 1024 * 1024);
        let stats = Arc::new(MockStats {
            opens: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            written: parking_lot::Mutex::new(Vec::new()),
        });
        let srv_stats = Arc::clone(&stats);

        tokio::spawn(async move {
            let mut len_buf = [0u8; 4];
            while server_io.read_exact(&mut len_buf).await.is_ok() {
                let len = u32::from_be_bytes(len_buf) as usize;
                let mut pkt = vec![0u8; len];
                if server_io.read_exact(&mut pkt).await.is_err() {
                    break;
                }
                let ptype = pkt[0];
                let mut reply = Vec::new();
                match ptype {
                    SSH_FXP_INIT => {
                        reply.push(SSH_FXP_VERSION);
                        reply.extend_from_slice(&3u32.to_be_bytes());
                    }
                    SSH_FXP_OPEN => {
                        let req_id = u32::from_be_bytes(pkt[1..5].try_into().unwrap());
                        srv_stats.opens.fetch_add(1, Ordering::Relaxed);
                        let handle = b"h0";
                        reply.push(SSH_FXP_HANDLE);
                        reply.extend_from_slice(&req_id.to_be_bytes());
                        reply.extend_from_slice(&(handle.len() as u32).to_be_bytes());
                        reply.extend_from_slice(handle);
                    }
                    SSH_FXP_CLOSE => {
                        let req_id = u32::from_be_bytes(pkt[1..5].try_into().unwrap());
                        srv_stats.closes.fetch_add(1, Ordering::Relaxed);
                        encode_status(&mut reply, req_id, SSH_FX_OK);
                    }
                    SSH_FXP_READ => {
                        let req_id = u32::from_be_bytes(pkt[1..5].try_into().unwrap());
                        let hlen = u32::from_be_bytes(pkt[5..9].try_into().unwrap()) as usize;
                        let pos = 9 + hlen;
                        let offset =
                            u64::from_be_bytes(pkt[pos..pos + 8].try_into().unwrap()) as usize;
                        let want =
                            u32::from_be_bytes(pkt[pos + 8..pos + 12].try_into().unwrap()) as usize;
                        srv_stats.reads.fetch_add(1, Ordering::Relaxed);
                        if offset >= file_bytes.len() {
                            encode_status(&mut reply, req_id, SSH_FX_EOF);
                        } else {
                            let take = want.min(max_read_reply).min(file_bytes.len() - offset);
                            let slice = &file_bytes[offset..offset + take];
                            reply.push(SSH_FXP_DATA);
                            reply.extend_from_slice(&req_id.to_be_bytes());
                            reply.extend_from_slice(&(slice.len() as u32).to_be_bytes());
                            reply.extend_from_slice(slice);
                        }
                    }
                    SSH_FXP_WRITE => {
                        let req_id = u32::from_be_bytes(pkt[1..5].try_into().unwrap());
                        let hlen = u32::from_be_bytes(pkt[5..9].try_into().unwrap()) as usize;
                        let pos = 9 + hlen;
                        let offset =
                            u64::from_be_bytes(pkt[pos..pos + 8].try_into().unwrap()) as usize;
                        let dlen =
                            u32::from_be_bytes(pkt[pos + 8..pos + 12].try_into().unwrap()) as usize;
                        let data = &pkt[pos + 12..pos + 12 + dlen];
                        srv_stats.writes.fetch_add(1, Ordering::Relaxed);
                        {
                            let mut dst = srv_stats.written.lock();
                            if dst.len() < offset + dlen {
                                dst.resize(offset + dlen, 0);
                            }
                            dst[offset..offset + dlen].copy_from_slice(data);
                        }
                        encode_status(&mut reply, req_id, SSH_FX_OK);
                    }
                    _ => break,
                }
                let rlen = (reply.len() as u32).to_be_bytes();
                if server_io.write_all(&rlen).await.is_err()
                    || server_io.write_all(&reply).await.is_err()
                {
                    break;
                }
            }
        });

        let (read_half, write_half) = tokio::io::split(client_io);
        let sftp = openssh_sftp_client::Sftp::new(
            write_half,
            read_half,
            openssh_sftp_client::SftpOptions::default(),
        )
        .await
        .expect("SFTP handshake");
        (Arc::new(sftp), stats)
    }

    fn encode_status(out: &mut Vec<u8>, req_id: u32, code: u32) {
        out.push(SSH_FXP_STATUS);
        out.extend_from_slice(&req_id.to_be_bytes());
        out.extend_from_slice(&code.to_be_bytes());
        // Empty error message + empty language tag (SFTP v3).
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
    }

    fn pattern_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| ((i * 31 + 7) & 0xff) as u8).collect()
    }

    #[tokio::test]
    async fn sliding_window_reader_streams_beyond_window_in_order() {
        // 5 MiB > 4 MiB sliding window (16 * 256 KiB), plus an unaligned tail.
        let expected = pattern_bytes(5 * 1024 * 1024 + 12345);
        let (sftp, stats) = spawn_mock_sftp(expected.clone(), 256 * 1024).await;
        let file = sftp.open("/big.bin").await.unwrap();
        let mut reader = DownloadReader::from_remote_file(file, 0, expected.len() as u64);

        let mut got = Vec::with_capacity(expected.len());
        while let Some(chunk) = reader.next_chunk().await.unwrap() {
            got.extend_from_slice(&chunk);
        }
        reader.close().await;

        assert_eq!(got, expected);
        assert_eq!(stats.opens.load(Ordering::Relaxed), 1);
        assert_eq!(stats.closes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn sliding_window_reader_handles_short_replies_without_skipping_bytes() {
        // Server caps every SFTP read reply to 64 KiB (< 256 KiB): the reader
        // must discard stale tail requests, shrink `piece` to 64 KiB, rewind,
        // and deliver the exact byte stream.
        let expected = pattern_bytes(1024 * 1024 + 333);
        let (sftp, stats) = spawn_mock_sftp(expected.clone(), 64 * 1024).await;
        let file = sftp.open("/short-cap.bin").await.unwrap();
        let mut reader = DownloadReader::from_remote_file(file, 0, expected.len() as u64);

        let mut got = Vec::new();
        let mut buf = vec![0u8; 50_000];
        loop {
            let n = reader.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        reader.close().await;

        assert_eq!(got, expected);
        assert_eq!(stats.opens.load(Ordering::Relaxed), 1);
        assert_eq!(stats.closes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn sliding_window_reader_handles_early_eof_cleanly() {
        let expected = pattern_bytes(300 * 1024);
        let (sftp, stats) = spawn_mock_sftp(expected.clone(), 256 * 1024).await;
        let file = sftp.open("/shorter.bin").await.unwrap();
        // Claim the file is 2 MiB even though only 300 KiB exist.
        let mut reader = DownloadReader::from_remote_file(file, 0, 2 * 1024 * 1024);

        let mut got = Vec::new();
        while let Some(chunk) = reader.next_chunk().await.unwrap() {
            got.extend_from_slice(&chunk);
        }
        reader.close().await;

        assert_eq!(got, expected);
        assert_eq!(stats.opens.load(Ordering::Relaxed), 1);
        assert_eq!(stats.closes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn single_upload_handle_reuses_one_open_across_chunks() {
        let (sftp, stats) = spawn_mock_sftp(Vec::new(), 256 * 1024).await;
        let mut opts = sftp.options();
        opts.write(true).create(true).truncate(true);
        let file = opts.open("/upload.bin").await.unwrap();
        let handle = crate::sftp::RemoteUploadHandle::from_parts(Arc::clone(&sftp), file);

        let chunk0 = Bytes::from(pattern_bytes(1024 * 1024));
        let chunk1 = Bytes::from(pattern_bytes(1024 * 1024 + 777));
        // Overlap both chunks onto the same handle simultaneously.
        let mut tasks = handle.spawn_chunk(0, chunk0.clone());
        tasks.extend(handle.spawn_chunk(chunk0.len() as u64, chunk1.clone()));
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        handle.close().await.unwrap();

        let mut expected = chunk0.to_vec();
        expected.extend_from_slice(&chunk1);
        assert_eq!(*stats.written.lock(), expected);
        assert_eq!(stats.opens.load(Ordering::Relaxed), 1);
        assert_eq!(stats.closes.load(Ordering::Relaxed), 1);
    }
}
