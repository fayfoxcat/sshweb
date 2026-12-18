//! Remote SFTP operations (openssh-sftp-client over the shared russh channel
//! pool). All operations take an [`openssh_sftp_client::Sftp`] (an `Arc` in
//! the pool) and create a fresh [`Fs`] per call, matching the crate's
//! `&mut self` API. Symbolic links are skipped and recursion is depth-capped
//! in the walkers (see 已知坑 15/17).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use futures_util::StreamExt;
use openssh_sftp_client::{file::File, fs::Fs, Sftp};

use super::pool::{with_remote, SftpPool};
use super::MAX_LIST_ENTRIES;
use crate::web::protocol::{ServerConfig, SftpEntry, SftpPropsInfo, SftpSearchHit};

/// Combine the permission bits and the file-type bits of a [`MetaData`] into
/// the `mode` field of an [`SftpEntry`] (which includes the type part, like
/// the local listing).
fn entry_mode(md: &openssh_sftp_client::metadata::MetaData) -> u32 {
    let perms = md.permissions().map(|p| p.as_raw().bits()).unwrap_or(0);
    let ft = md.file_type().map(|t| t.as_raw() as u32).unwrap_or(0);
    perms | ft
}

/// List a directory for a remote SSH shell.
pub async fn list_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
) -> Result<(Vec<SftpEntry>, bool)> {
    let sftp = pool.client(server).await?;
    let mut fs = sftp.fs();
    let mut entries = Vec::new();
    let mut truncated = false;
    let dir = match fs.open_dir(path).await {
        Ok(dir) => dir,
        Err(err) => {
            pool.invalidate().await;
            return Err(err).context("SFTP opendir failed");
        }
    };
    let rd = dir.read_dir();
    futures_util::pin_mut!(rd);
    while let Some(item) = rd.next().await {
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        let entry = match item {
            Ok(entry) => entry,
            Err(err) => {
                pool.invalidate().await;
                return Err(anyhow::Error::from(err)).context("SFTP readdir failed");
            }
        };
        if entry.filename() == Path::new(".") || entry.filename() == Path::new("..") {
            continue;
        }
        let name = entry.filename().to_string_lossy().into_owned();
        let md = entry.metadata();
        let is_link = md.file_type().map(|t| t.is_symlink()).unwrap_or(false);
        let mut mode = entry_mode(&md);
        let mut size = md.len().unwrap_or(0);
        let mut modified = md.modified().map(|t| t.into_raw() as u64);
        // Symlinks are shown as their target (like the local listing): flag
        // them (`is_link`) but resolve type/size/time via a follow-up stat so
        // they render as a normal entry.
        if is_link {
            let target = format!("{path}/{name}");
            if let Ok(tmd) = fs.metadata(&target).await {
                mode = entry_mode(&tmd);
                size = tmd.len().unwrap_or(size);
                modified = tmd.modified().map(|t| t.into_raw() as u64);
            }
        }
        let is_dir = md.file_type().map(|t| t.is_dir()).unwrap_or(false);
        entries.push(SftpEntry {
            name,
            is_dir,
            is_link,
            size,
            modified,
            // SFTP v3 exposes no creation time.
            created: None,
            mode,
        });
    }
    Ok((entries, truncated))
}

/// List the **directory names** inside a remote directory, for the file
/// manager's path-bar autocomplete.
///
/// The sibling of `local::suggest_local`: one opendir + readdir pass, no
/// per-entry stat for regular directories (the caller only completes names).
/// Directory-ness comes from the entry's own attributes; a **symlink** gets
/// one follow-up `stat` and is kept only when it resolves to a directory —
/// the same rule as the local side, so a link to a *file* is not offered as a
/// directory completion. Errors are not distinguished from "no such
/// directory": the caller reports an empty suggestion list either way (the
/// directory is usually still being typed).
pub async fn suggest_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
) -> Result<Vec<String>> {
    let sftp = pool.client(server).await?;
    let mut fs = sftp.fs();
    let mut names = Vec::new();
    let dir = fs
        .open_dir(path)
        .await
        .with_context(|| format!("SFTP opendir failed: {path}"))?;
    let rd = dir.read_dir();
    futures_util::pin_mut!(rd);
    while let Some(item) = rd.next().await {
        if names.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let Ok(entry) = item else { continue };
        if entry.filename() == Path::new(".") || entry.filename() == Path::new("..") {
            continue;
        }
        let md = entry.metadata();
        let mut is_dir = md.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !is_dir && md.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
            // One stat per symlink (not per entry): a link to a file must not
            // show up as a completable directory.
            let target = format!("{}/{}", path.trim_end_matches('/'), name_of(&entry));
            is_dir = match fs.metadata(&target).await {
                Ok(tmd) => tmd.file_type().map(|t| t.is_dir()).unwrap_or(false),
                Err(_) => false,
            };
        }
        if !is_dir {
            continue;
        }
        names.push(name_of(&entry));
    }
    Ok(names)
}

/// Filename of a remote directory entry as a lossy `String` (the same
/// rendering the listing uses, 已知坑 101).
fn name_of(entry: &openssh_sftp_client::fs::DirEntry) -> String {
    entry.filename().to_string_lossy().into_owned()
}

/// Read a file from a remote SSH shell into memory.
pub async fn read_remote(pool: &SftpPool, server: &ServerConfig, path: &str) -> Result<Bytes> {
    with_remote(pool, server, "SFTP read failed", |sftp| async move {
        let mut fs = sftp.fs();
        let data = fs.read(path).await?;
        Ok::<Bytes, openssh_sftp_client::error::Error>(Bytes::from(data))
    })
    .await
}

/// Write a file on a remote SSH shell.
pub async fn write_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    data: &[u8],
) -> Result<()> {
    with_remote(pool, server, "SFTP write failed", |sftp| async move {
        let mut fs = sftp.fs();
        fs.write(path, data).await
    })
    .await
}

/// A single open remote SFTP file handle reused across all chunks of a chunked
/// upload (已知坑 77).
///
/// `openssh_sftp_client::file::File::clone()` shares the underlying remote
/// handle (`Arc<HandleOwned>`) without issuing extra `OPEN`/`CLOSE` requests,
/// so every 256 KiB piece of every 4 MiB chunk pipelines over one open handle
/// with zero-copy `Bytes::slice` writes until `Finish`/`Abort` closes it once.
///
/// The `Arc<Sftp>` it was opened on is kept alongside so the session's upload
/// cache can detect when [`SftpPool::invalidate`] reconnected underneath and
/// reopen cleanly without truncating.
pub struct RemoteUploadHandle {
    client: Arc<Sftp>,
    file: File,
}

impl RemoteUploadHandle {
    #[cfg(test)]
    pub(crate) fn from_parts(client: Arc<Sftp>, file: File) -> Self {
        Self { client, file }
    }

    /// Whether this handle belongs to the currently live pooled SFTP client.
    pub fn belongs_to(&self, client: &Arc<Sftp>) -> bool {
        Arc::ptr_eq(&self.client, client)
    }

    /// Spawn zero-copy 256 KiB SFTP write tasks for `[offset, offset +
    /// data.len())` over this single handle.
    ///
    /// Spawning immediately submits every piece's `SSH_FXP_WRITE` onto the SFTP
    /// write queue without waiting for the previous chunk's ACKs, enabling a
    /// continuous cross-chunk sliding window.
    pub fn spawn_chunk(
        &self,
        offset: u64,
        data: Bytes,
    ) -> Vec<tokio::task::JoinHandle<std::result::Result<(), openssh_sftp_client::Error>>> {
        let total = data.len();
        if total == 0 {
            return Vec::new();
        }
        let mut tasks = Vec::with_capacity(total.div_ceil(PIECE_BYTES));
        let mut pos = 0usize;
        while pos < total {
            let end = (pos + PIECE_BYTES).min(total);
            let piece = data.slice(pos..end);
            let at = offset + pos as u64;
            let file = self.file.clone();
            tasks.push(tokio::spawn(write_piece_zero_copy(file, at, piece)));
            pos = end;
        }
        tasks
    }

    /// Close the underlying remote handle cleanly (`SSH_FXP_CLOSE`).
    pub async fn close(self) -> std::result::Result<(), openssh_sftp_client::Error> {
        self.file.close().await
    }
}

/// Open a single remote SFTP file handle for chunked upload.
///
/// When `truncate` is true (`offset == 0`), ensures the parent directory chain
/// exists first and opens with `truncate(true)`. When false (reopening at
/// `offset > 0` after cache eviction or pool reconnect), opens without
/// truncating so previously written bytes remain intact.
pub async fn open_upload_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    truncate: bool,
) -> Result<RemoteUploadHandle> {
    with_remote(pool, server, "SFTP open-upload failed", |sftp| async move {
        let result: Result<RemoteUploadHandle> = async {
            if truncate {
                let mut fs = sftp.fs();
                ensure_parent_remote(&mut fs, path).await?;
            }
            let mut opts = sftp.options();
            opts.write(true).create(true).truncate(truncate);
            let file = opts.open(path).await?;
            Ok(RemoteUploadHandle { client: sftp, file })
        }
        .await;
        result
    })
    .await
}

/// Bytes per pipelined write. Matches OpenSSH's advertised `max-write-length`
/// (255 KiB) so one piece is normally one SFTP write request; a server
/// advertising less simply loops in [`write_piece_zero_copy`], since
/// `openssh-sftp-client` clamps every write to the limit it negotiated.
const PIECE_BYTES: usize = 256 * 1024;

/// Seek to `offset` and write `data` on a cloned handle using zero-copy
/// `Bytes` slicing.
async fn write_piece_zero_copy(
    mut file: File,
    offset: u64,
    mut data: Bytes,
) -> std::result::Result<(), openssh_sftp_client::Error> {
    use tokio::io::AsyncSeekExt;
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(openssh_sftp_client::Error::IOError)?;
    while !data.is_empty() {
        let n = file.write_zero_copy(std::slice::from_ref(&data)).await?;
        if n == 0 {
            return Err(openssh_sftp_client::Error::IOError(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "SFTP zero-copy write returned 0 bytes",
            )));
        }
        data = data.slice(n..);
    }
    Ok(())
}

/// Ensure the parent directory chain of `path` exists on the remote server.
///
/// Creates each missing ancestor with a single `mkdir` per level, so chunked
/// uploads into not-yet-existing sub-directories (folder uploads) succeed.
/// The existence check tolerates a concurrent creator (an already-existing
/// directory is treated as success, not an error).
async fn ensure_parent_remote(fs: &mut Fs, path: &str) -> Result<()> {
    use std::path::Component;
    let parent = Path::new(path).parent();
    let Some(parent) = parent else { return Ok(()) };

    let mut current = String::new();
    for comp in parent.components() {
        match comp {
            Component::RootDir => current = "/".to_string(),
            Component::Normal(part) => {
                let name = part.to_string_lossy();
                if current.is_empty() || current == "/" {
                    current = format!("/{name}");
                } else {
                    current = format!("{current}/{name}");
                }
                if let Ok(meta) = fs.metadata(&current).await {
                    if !meta.file_type().map(|t| t.is_dir()).unwrap_or(true) {
                        tracing::warn!(dir = %current, "upload parent is not a directory");
                        return Err(anyhow::anyhow!(
                            "上传目标 {current} 已存在但不是目录（可能是同名文件），请先处理"
                        ));
                    }
                    tracing::debug!(dir = %current, "dir already exists");
                } else {
                    match fs.create_dir(&current).await {
                        Ok(()) => {
                            tracing::debug!(dir = %current, "created dir for upload");
                        }
                        // Another request may have created it between the
                        // check and the mkdir (parallel folder drops).
                        Err(_) if fs.metadata(&current).await.is_ok() => {
                            tracing::debug!(dir = %current, "dir appeared concurrently");
                        }
                        Err(err) => {
                            tracing::warn!(dir = %current, ?err, "mkdir for upload failed");
                            return Err(anyhow::anyhow!("SFTP mkdir failed: {current}: {err}"));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Create a directory on a remote SSH shell.
pub async fn mkdir_remote(pool: &SftpPool, server: &ServerConfig, path: &str) -> Result<()> {
    with_remote(pool, server, "SFTP mkdir failed", |sftp| async move {
        let mut fs = sftp.fs();
        fs.create_dir(path).await
    })
    .await
}

/// Recover the real directory entry behind a path the client sent back.
///
/// The protocol carries paths as CBOR **text** (valid UTF-8), while SFTP names
/// are arbitrary bytes. A name that is not valid UTF-8 is therefore rendered
/// with U+FFFD replacement characters when listed (`to_string_lossy`, see
/// [`list_remote`]), and sending that string back can never match the real
/// entry: deleting or renaming such a row failed with `No such file or
/// directory` even though it was right there in the list. That is not
/// hypothetical — extracting a UTF-8-named zip with an old Info-ZIP `unzip`
/// produces exactly such names (已知坑 101).
///
/// So: if the path resolves, use it as-is. Otherwise look in the parent
/// directory for the entry whose **lossy** rendering equals the requested name
/// — the exact inverse of how the listing produced it — and return that
/// entry's raw path.
async fn resolve_entry(client: &Sftp, path: &str) -> Result<PathBuf> {
    let as_is = PathBuf::from(path);
    if client.fs().symlink_metadata(&as_is).await.is_ok() {
        return Ok(as_is);
    }
    let (Some(parent), Some(name)) = (as_is.parent(), as_is.file_name()) else {
        return Ok(as_is);
    };
    if parent.as_os_str().is_empty() {
        return Ok(as_is);
    }
    let want = name.to_string_lossy();
    let mut fs = client.fs();
    let Ok(dir) = fs.open_dir(parent).await else {
        return Ok(as_is);
    };
    let rd = dir.read_dir();
    futures_util::pin_mut!(rd);
    while let Some(Ok(entry)) = rd.next().await {
        if entry.filename().to_string_lossy() == want {
            return Ok(parent.join(&*entry.filename()));
        }
    }
    Ok(as_is)
}

/// Remove a file or directory on a remote SSH shell.
pub async fn remove_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    is_dir: bool,
) -> Result<()> {
    with_remote(pool, server, "SFTP remove failed", |sftp| async move {
        let result: Result<()> = async {
            // Resolve first: the row may be a name that cannot round-trip
            // through the text protocol (see [`resolve_entry`]).
            let target = resolve_entry(&sftp, path).await?;
            if is_dir {
                // Recursive delete: an SFTP `rmdir` only removes empty
                // directories, so walk the tree depth-first (post-order) —
                // delete children before the directory itself. Symlinks are
                // skipped (never followed) and recursion is depth-capped,
                // mirroring the archive/copy walkers (see 已知坑 15/17).
                remove_tree(&sftp, &target, 0).await
            } else {
                let mut fs = sftp.fs();
                fs.remove_file(&target)
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            }
        }
        .await;
        result
    })
    .await
}

/// Recursively delete a remote directory tree: every entry under `path`,
/// then `path` itself. Symlinks are removed (not followed); depth is capped
/// so a cyclic or pathologically deep tree can't run forever.
///
/// Paths are [`Path`]s rather than `str` so child names keep their **raw**
/// bytes (see [`resolve_entry`]); a lossy round trip through
/// `format!("{path}/{name}")` would make a non-UTF-8 child undeletable.
///
/// Children are deleted **in parallel** (`join_all`): openssh-sftp-client
/// processes concurrent requests on its internal queue, so a wide directory
/// deletes far faster than one round-trip per entry (a 400-file dir exceeded
/// the 30s hard timeout when serial). `Sftp` is `Send + Sync`, each child
/// future owns its own `Fs`, so the concurrent futures are safe.
async fn remove_tree(sftp: &Sftp, path: &Path, depth: u32) -> Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let mut fs = sftp.fs();
    let meta = fs
        .symlink_metadata(path)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if !meta.file_type().map(|t| t.is_dir()).unwrap_or(false) {
        // A file (or a symlink to one): remove it directly.
        fs.remove_file(path)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(());
    }
    // Directory: descend first (deleting each child), then remove the dir.
    let dir = fs
        .open_dir(path)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let rd = dir.read_dir();
    futures_util::pin_mut!(rd);
    let mut children = Vec::new();
    while let Some(item) = rd.next().await {
        let entry = item.map_err(|e| anyhow::anyhow!("{e}"))?;
        let name = entry.filename();
        let name_lossy = name.to_string_lossy();
        if !is_safe_child_name(&name_lossy) {
            continue;
        }
        children.push(path.join(&*name));
    }
    // Delete children in parallel; each owns its own Fs. `remove_tree` borrows
    // `child`, so wrap each in a future that owns the path.
    futures_util::future::join_all(
        children
            .into_iter()
            .map(|child| Box::pin(async move { remove_tree(sftp, &child, depth + 1).await })),
    )
    .await
    .into_iter()
    .collect::<Result<Vec<_>>>()?;
    fs.remove_dir(path)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(())
}

/// Rename a file or directory on a remote SSH shell.
///
/// `from` goes through [`resolve_entry`] so a row whose name cannot round-trip
/// through the text protocol can still be renamed; `to` is a new name chosen in
/// the UI and must be used verbatim.
pub async fn rename_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    from: &str,
    to: &str,
) -> Result<()> {
    with_remote(pool, server, "SFTP rename failed", |sftp| async move {
        // `resolve_entry` is anyhow-typed while `fs.rename` is not, so the body
        // is pinned to `anyhow::Result` explicitly.
        let result: Result<()> = async {
            let source = resolve_entry(&sftp, from).await?;
            let mut fs = sftp.fs();
            fs.rename(&source, to).await?;
            Ok(())
        }
        .await;
        result
    })
    .await
}

/// Reject directory entry names returned by a remote SFTP server that could
/// escape the parent directory (`"."`, `".."`, or anything containing path
/// separators or NUL bytes).
fn is_safe_child_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

/// Whether `path` is a symbolic link (mode type bits `MODE_LINK`).
pub(crate) async fn remote_is_link(client: &Sftp, path: &str) -> Result<bool> {
    let mut fs = client.fs();
    let meta = fs.symlink_metadata(path).await?;
    Ok(meta.file_type().map(|t| t.is_symlink()).unwrap_or(false))
}

/// Metadata snapshot for one remote SFTP node, gathered once by the walker
/// and handed to visitors so file/dir handling doesn't re-stat.
pub(crate) struct RemoteNode {
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<u64>,
}

/// Visitor for [`walk_remote`]: one `visit` call per node, awaited before the
/// walker descends. Implementations own whatever per-node state they need (a
/// ZIP writer, a copy destination…). Must be `Send` so the walk runs inside a
/// `tokio::spawn` task (see 已知坑 12).
pub(crate) trait RemoteWalker: Send {
    fn visit<'a>(
        &'a mut self,
        client: &'a Sftp,
        fs_path: &'a str,
        node: &'a RemoteNode,
    ) -> futures_util::future::BoxFuture<'a, Result<()>>;
}

/// Recursively visit every entry under `fs_path` (depth-capped, symlinks
/// skipped — see 已知坑 15/17). `visitor.visit` runs for each visited node,
/// then directories are descended into depth-first.
pub(crate) async fn walk_remote(
    client: &Sftp,
    fs_path: &str,
    depth: u32,
    visitor: &mut dyn RemoteWalker,
) -> Result<()> {
    if depth > 32 || remote_is_link(client, fs_path).await? {
        return Ok(());
    }
    let mut fs = client.fs();
    let meta = fs.symlink_metadata(fs_path).await?;
    let node = RemoteNode {
        is_dir: meta.file_type().map(|t| t.is_dir()).unwrap_or(false),
        size: meta.len().unwrap_or(0),
        modified: meta.modified().map(|t| t.into_raw() as u64),
    };
    visitor.visit(client, fs_path, &node).await?;
    if node.is_dir {
        let dir = fs.open_dir(fs_path).await?;
        let rd = dir.read_dir();
        futures_util::pin_mut!(rd);
        while let Some(item) = rd.next().await {
            let entry = item?;
            let name = entry.filename().to_string_lossy().into_owned();
            if !is_safe_child_name(&name) {
                continue;
            }
            Box::pin(walk_remote(
                client,
                &format!("{fs_path}/{name}"),
                depth + 1,
                visitor,
            ))
            .await?;
        }
    }
    Ok(())
}

/// Copy a file or directory (recursively) on a remote SSH shell.
///
/// Symbolic links are skipped and recursion is depth-limited (see the local
/// walkers), so directory cycles can't hang the copy.
///
/// Overwrite semantics are **merge**: an existing same-named **directory** at
/// the destination is kept and its contents merged (each source file replaces
/// the target file; extra target files remain); only a non-directory blocking
/// a name is removed first.
///
/// Timeout model (known pit 20 reworked for copies): the copy as a whole is
/// **not** bounded by a wall-clock limit — large directories may run for a
/// long time. Instead every individual SFTP request (stat/mkdir/read/write)
/// carries its own watchdog, and if a file transfer stalls the pool is
/// invalidated and the copy **resumes that file from its last offset** on a
/// fresh connection (a few attempts before giving up).
const COPY_BLOCK: u32 = 256 * 1024;
const COPY_REQ_TIMEOUT: tokio::time::Duration = tokio::time::Duration::from_secs(30);
const COPY_RETRIES: usize = 3;

/// Bounded SFTP request helper: wraps one request with the copy watchdog.
async fn timed<T, E>(
    label: &'static str,
    fut: impl std::future::Future<Output = std::result::Result<T, E>>,
) -> Result<T>
where
    E: std::fmt::Display,
{
    match tokio::time::timeout(COPY_REQ_TIMEOUT, fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(anyhow::anyhow!("{label}: {e}")),
        Err(_) => Err(anyhow::anyhow!("{label} 超时（{COPY_REQ_TIMEOUT:?}）")),
    }
}

/// Walk one source level: skip symlinks, create destination directories
/// (merge), and collect the files to copy. Runs on a single connection; any
/// stall here fails the copy (directory-state resume is not attempted).
async fn plan_tree(
    client: &Sftp,
    src: &str,
    dst: &str,
    depth: u32,
    files: &mut Vec<(String, String)>,
) -> Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let meta = {
        let mut fs = client.fs();
        timed("stat 源", fs.symlink_metadata(src)).await?
    };
    if meta.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
        return Ok(()); // symlinks skipped (pit 15/17)
    }
    if !meta.file_type().map(|t| t.is_dir()).unwrap_or(false) {
        files.push((src.to_string(), dst.to_string()));
        return Ok(());
    }
    // Directory: make the destination dir exist (merge) and list children.
    let child_names = {
        let mut fs = client.fs();
        if timed("创建目录", fs.create_dir(dst)).await.is_err() {
            match timed("检查目录", fs.symlink_metadata(dst)).await {
                Ok(m) if m.file_type().map(|t| t.is_dir()).unwrap_or(false) => {}
                Ok(_) => {
                    timed("删除文件", fs.remove_file(dst)).await?;
                    timed("创建目录", fs.create_dir(dst)).await?;
                }
                Err(_) => {
                    // Nothing is there: surface the real mkdir error.
                    timed("创建目录", fs.create_dir(dst)).await?;
                }
            }
        }
        let dir = timed("打开目录", fs.open_dir(src)).await?;
        let rd = dir.read_dir();
        futures_util::pin_mut!(rd);
        let mut names = Vec::new();
        loop {
            let entry = match tokio::time::timeout(COPY_REQ_TIMEOUT, rd.next()).await {
                Ok(Some(Ok(e))) => e,
                Ok(Some(Err(e))) => return Err(anyhow::anyhow!("读取目录失败: {e}")),
                Ok(None) => break,
                Err(_) => return Err(anyhow::anyhow!("读取目录超时")),
            };
            let name = entry.filename().to_string_lossy().into_owned();
            if !is_safe_child_name(&name) {
                continue;
            }
            names.push(name);
        }
        names
    };
    for name in child_names {
        Box::pin(plan_tree(
            client,
            &format!("{src}/{name}"),
            &format!("{dst}/{name}"),
            depth + 1,
            files,
        ))
        .await?;
    }
    Ok(())
}

/// Stream one file from `src` to `dst`, resuming from `*offset` on reopens.
/// Every read/write is individually time-boxed; on any error the caller
/// reconnects and calls this again — the destination is opened without
/// truncating on subsequent attempts so already-copied bytes are kept.
async fn copy_file_stream(
    client: &Sftp,
    src: &str,
    dst: &str,
    offset: &mut u64,
    total: &mut u64,
    progress: &mut (dyn FnMut(u64) + Send),
) -> Result<()> {
    use tokio::io::AsyncSeekExt;

    let mut reader = timed("打开源文件", client.open(src)).await?;
    if *offset > 0 {
        reader.seek(std::io::SeekFrom::Start(*offset)).await?;
    }
    if *offset == 0 {
        // First open: a directory blocking the target is removed (merge), and
        // the file is created/truncated.
        let is_dir = {
            let mut fs = client.fs();
            match timed("检查目标", fs.symlink_metadata(dst)).await {
                Ok(m) => m.file_type().map(|t| t.is_dir()).unwrap_or(false),
                Err(_) => false,
            }
        };
        if is_dir {
            remove_tree(client, Path::new(dst), 0).await?;
        }
    }
    let mut opts = client.options();
    opts.write(true).create(true).truncate(*offset == 0);
    let mut writer = match timed("打开目标", opts.open(dst)).await {
        Ok(w) => w,
        Err(_) if *offset == 0 => {
            // Unwritable existing target (e.g. a read-only file): remove and
            // recreate it so overwrite still succeeds.
            let mut fs = client.fs();
            let _ = timed("删除目标", fs.remove_file(dst)).await;
            let mut opts = client.options();
            opts.write(true).create(true).truncate(true);
            timed("打开目标", opts.open(dst)).await?
        }
        Err(e) => return Err(e),
    };
    if *offset > 0 {
        writer.seek(std::io::SeekFrom::Start(*offset)).await?;
    }
    loop {
        let data = timed(
            "读取源",
            reader.read(
                COPY_BLOCK,
                bytes::BytesMut::with_capacity(COPY_BLOCK as usize),
            ),
        )
        .await?;
        let Some(data) = data else { break };
        if data.is_empty() {
            break;
        }
        timed("写入目标", writer.write_all(&data)).await?;
        *offset += data.len() as u64;
        *total += data.len() as u64;
        progress(*total);
    }
    Ok(())
}

/// Copy one file with connection-stall resume: on any error the pool is
/// invalidated and the file is retried from its last copied offset.
async fn copy_file_resume(
    pool: &SftpPool,
    server: &ServerConfig,
    src: &str,
    dst: &str,
    total: &mut u64,
    progress: &mut (dyn FnMut(u64) + Send),
) -> Result<()> {
    let mut offset: u64 = 0;
    let mut last_err: Option<anyhow::Error> = None;
    for _ in 0..=COPY_RETRIES {
        let client = match pool.client(server).await {
            Ok(c) => c,
            Err(e) => {
                last_err = Some(e);
                pool.invalidate().await;
                continue;
            }
        };
        match copy_file_stream(&client, src, dst, &mut offset, total, progress).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                pool.invalidate().await;
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("复制文件失败: {src}")))
}

/// Remote recursive copy entry point: merge-overwrite semantics, no
/// whole-copy wall clock (each request is watchdogged; files resume across
/// connection stalls). `progress` reports cumulative copied bytes.
pub async fn copy_remote<P>(
    pool: &SftpPool,
    server: &ServerConfig,
    from: &str,
    to: &str,
    mut progress: P,
) -> Result<()>
where
    P: FnMut(u64) + Send,
{
    // Plan pass: create destination directories (merge) and collect files.
    let client = pool.client(server).await?;
    let mut files = Vec::new();
    if let Err(err) = plan_tree(&client, from, to, 0, &mut files).await {
        pool.invalidate().await;
        return Err(err);
    }
    // Copy files one by one; each can resume across connection stalls.
    let mut total: u64 = 0;
    for (src, dst) in files {
        copy_file_resume(pool, server, &src, &dst, &mut total, &mut progress).await?;
    }
    progress(total);
    Ok(())
}

/// Cap on entries inspected during a single remote properties summary.
const MAX_REMOTE_PROPS_ENTRIES: u64 = 100_000;
/// Wall-clock budget for a remote properties walk: stays comfortably below the
/// 30 s `remote_timeout` (已知坑 20) so a huge remote tree returns a clean
/// partial summary (`truncated = true`) instead of invalidating the SFTP pool.
const REMOTE_PROPS_BUDGET: Duration = Duration::from_secs(20);

/// Recursively walk a remote directory for [`props_remote`].
///
/// Uses `DirEntry::metadata()` directly from `read_dir` instead of issuing a
/// separate `lstat` per child (avoiding O(N) extra round trips), closes each
/// directory handle before descending into its subdirectories so we never hold
/// dozens of concurrent SFTP dir handles open, skips symlinks and caps depth
/// at 32 (已知坑 15/17).
async fn walk_remote_props(
    client: &Sftp,
    dir_path: &str,
    depth: u32,
    deadline: Instant,
    visited: &mut u64,
    info: &mut SftpPropsInfo,
) {
    if depth > 32 || info.truncated {
        return;
    }
    let subdirs = {
        let mut fs = client.fs();
        let Ok(dir) = fs.open_dir(dir_path).await else {
            return;
        };
        let rd = dir.read_dir();
        futures_util::pin_mut!(rd);
        let mut subs = Vec::new();
        let base = dir_path.trim_end_matches('/');
        while let Some(item) = rd.next().await {
            if *visited >= MAX_REMOTE_PROPS_ENTRIES || Instant::now() >= deadline {
                info.truncated = true;
                break;
            }
            let Ok(entry) = item else { continue };
            let name = name_of(&entry);
            if !is_safe_child_name(&name) {
                continue;
            }
            let md = entry.metadata();
            if md.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            *visited += 1;
            if md.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                info.dir_count += 1;
                if depth < 32 {
                    subs.push(format!("{base}/{name}"));
                }
            } else {
                info.file_count += 1;
                info.total_size = info.total_size.saturating_add(md.len().unwrap_or(0));
            }
        }
        subs
    };
    for sub in subdirs {
        if info.truncated {
            break;
        }
        Box::pin(walk_remote_props(
            client,
            &sub,
            depth + 1,
            deadline,
            visited,
            info,
        ))
        .await;
    }
}

/// Compute properties (recursive file/folder counts, total byte size, and
/// single-target metadata) for one or more remote paths.
pub async fn props_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    paths: &[String],
) -> Result<SftpPropsInfo> {
    let sftp = pool.client(server).await?;
    let deadline = Instant::now() + REMOTE_PROPS_BUDGET;
    let mut visited = 0u64;
    let mut info = SftpPropsInfo::default();

    if paths.len() == 1 {
        let mut fs = sftp.fs();
        let link_meta = fs
            .symlink_metadata(&paths[0])
            .await
            .with_context(|| format!("SFTP stat failed: {}", paths[0]))?;
        let is_link = link_meta
            .file_type()
            .map(|t| t.is_symlink())
            .unwrap_or(false);
        let meta = if is_link {
            fs.metadata(&paths[0]).await.unwrap_or(link_meta)
        } else {
            link_meta
        };
        drop(fs);
        info.mode = entry_mode(&meta);
        info.modified = meta.modified().map(|t| t.into_raw() as u64);
        // SFTP v3 exposes no creation time.
        info.created = None;
        if meta.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            walk_remote_props(&sftp, &paths[0], 1, deadline, &mut visited, &mut info).await;
        } else {
            info.file_count = 1;
            info.total_size = meta.len().unwrap_or(0);
        }
        return Ok(info);
    }

    for path in paths {
        if visited >= MAX_REMOTE_PROPS_ENTRIES || Instant::now() >= deadline {
            info.truncated = true;
            break;
        }
        let mut fs = sftp.fs();
        let Ok(link_meta) = fs.symlink_metadata(path).await else {
            continue;
        };
        let is_link = link_meta
            .file_type()
            .map(|t| t.is_symlink())
            .unwrap_or(false);
        if is_link {
            visited += 1;
            if let Ok(tmd) = fs.metadata(path).await {
                if tmd.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    info.dir_count += 1;
                } else {
                    info.file_count += 1;
                    info.total_size = info.total_size.saturating_add(tmd.len().unwrap_or(0));
                }
            }
            continue;
        }
        drop(fs);
        visited += 1;
        if link_meta.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            info.dir_count += 1;
            walk_remote_props(&sftp, path, 1, deadline, &mut visited, &mut info).await;
        } else {
            info.file_count += 1;
            info.total_size = info.total_size.saturating_add(link_meta.len().unwrap_or(0));
        }
    }
    Ok(info)
}

/// Change Unix permissions on a remote path via SFTP `set_permissions`
/// (optionally recursively, skipping symlinks and capping depth at 32).
pub async fn chmod_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    mode: u32,
    recursive: bool,
) -> Result<()> {
    let perm_bits = mode & 0o7777;
    with_remote(pool, server, "SFTP chmod failed", |sftp| async move {
        let perms = openssh_sftp_client::metadata::Permissions::from((perm_bits & 0o7777) as u16);
        let result: Result<()> = async {
            if !recursive {
                let target = resolve_entry(&sftp, path).await?;
                let mut fs = sftp.fs();
                fs.set_permissions(&target, perms).await?;
                return Ok(());
            }
            async fn chmod_tree(
                client: &Sftp,
                dir: &str,
                perms: openssh_sftp_client::metadata::Permissions,
                depth: u32,
            ) -> Result<()> {
                if depth > 32 {
                    return Ok(());
                }
                let meta = {
                    let mut fs = client.fs();
                    fs.symlink_metadata(dir).await?
                };
                if meta.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                    return Ok(());
                }
                {
                    let mut fs = client.fs();
                    fs.set_permissions(dir, perms).await?;
                }
                if !meta.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    return Ok(());
                }
                let children = {
                    let mut fs = client.fs();
                    let d = fs.open_dir(dir).await?;
                    let rd = d.read_dir();
                    futures_util::pin_mut!(rd);
                    let mut list = Vec::new();
                    let base = dir.trim_end_matches('/');
                    while let Some(item) = rd.next().await {
                        let Ok(entry) = item else { continue };
                        let name = name_of(&entry);
                        if is_safe_child_name(&name) {
                            list.push(format!("{base}/{name}"));
                        }
                    }
                    list
                };
                for child in children {
                    Box::pin(chmod_tree(client, &child, perms, depth + 1)).await?;
                }
                Ok(())
            }
            let target = resolve_entry(&sftp, path).await?;
            chmod_tree(&sftp, &target.to_string_lossy(), perms, 0).await
        }
        .await;
        result
    })
    .await
}

/// Read the last `max_bytes` (clamped to 512 KiB) of a remote file via SFTP
/// without reading the entire file. Returns `(bytes, file_size, truncated)`.
pub async fn tail_remote(
    pool: &SftpPool,
    server: &ServerConfig,
    path: &str,
    max_bytes: u32,
) -> Result<(Bytes, u64, bool)> {
    use tokio::io::AsyncSeekExt;
    let want = u64::from(max_bytes.clamp(1024, super::local::MAX_TAIL_BYTES));
    with_remote(pool, server, "SFTP tail failed", |sftp| async move {
        let result: Result<(Bytes, u64, bool)> = async {
            let mut fs = sftp.fs();
            let meta = fs.metadata(path).await?;
            let file_size = meta.len().unwrap_or(0);
            drop(fs);
            let truncated = file_size > want;
            let start = file_size.saturating_sub(want);
            let remaining = file_size.saturating_sub(start);
            if remaining == 0 {
                return Ok((Bytes::new(), file_size, false));
            }
            let mut file = sftp.open(path).await?;
            if start > 0 {
                file.seek(std::io::SeekFrom::Start(start)).await?;
            }
            let mut out = Vec::with_capacity(remaining as usize);
            let mut left = remaining;
            while left > 0 {
                let step = left.min(256 * 1024) as u32;
                let Some(chunk) = file
                    .read(step, bytes::BytesMut::with_capacity(step as usize))
                    .await?
                else {
                    break;
                };
                if chunk.is_empty() {
                    break;
                }
                out.extend_from_slice(&chunk);
                left = left.saturating_sub(chunk.len() as u64);
            }
            let _ = file.close().await;
            Ok((Bytes::from(out), file_size, truncated))
        }
        .await;
        result
    })
    .await
}

/// Search filenames or file contents under a remote directory using a single
/// read-only SSH `find` / `grep` command (much faster than walking thousands of
/// remote files over SFTP). Capped at 200 hits and 15 s timeout.
pub async fn search_remote(
    server: &ServerConfig,
    host_keys: Option<&crate::config::ConfigStore>,
    root: &str,
    query: &str,
    content_mode: bool,
    regex_mode: bool,
) -> Result<(Vec<SftpSearchHit>, bool)> {
    const MAX_HITS: usize = 200;
    let needle = query.trim();
    if needle.is_empty() {
        return Ok((Vec::new(), false));
    }
    let q_root = crate::utils::shell_quote(root);
    let q_needle = crate::utils::shell_quote(needle);
    let cmd = if content_mode {
        let mode_flag = if regex_mode { "-E" } else { "-F" };
        // `-I` skips binary files, `-n` prints line numbers, `-i`
        // case-insensitive.
        format!(
            "LC_ALL=C grep -rnIiH {mode_flag} -m 50 -- '{q_needle}' '{q_root}' 2>/dev/null | head \
             -n {}",
            MAX_HITS + 1
        )
    } else if regex_mode {
        format!(
            "(if [ \"$(uname -s 2>/dev/null)\" = Darwin ]; then find -E '{q_root}' -maxdepth 12 \
             -iregex '.*{q_needle}.*' 2>/dev/null; else find '{q_root}' -maxdepth 12 -regextype \
             posix-extended -iregex '.*{q_needle}.*' 2>/dev/null; fi) | head -n {}",
            MAX_HITS + 1
        )
    } else {
        format!(
            "find '{q_root}' -maxdepth 12 -iname '*{q_needle}*' 2>/dev/null | head -n {}",
            MAX_HITS + 1
        )
    };
    let handle = crate::ssh::connect(server, host_keys).await?;
    let out = crate::ssh::exec_capture(&handle, &cmd, 128 * 1024, Duration::from_secs(15)).await?;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;

    let mut hits = Vec::new();
    let mut truncated = out.truncated;
    for line in out.stdout.lines() {
        if line.is_empty() {
            continue;
        }
        if hits.len() >= MAX_HITS {
            truncated = true;
            break;
        }
        if content_mode {
            // Format: `<path>:<line>:<text>`
            if let Some((path, rest)) = line.split_once(':') {
                if let Some((ln, text)) = rest.split_once(':') {
                    let line_no = ln.parse::<u32>().unwrap_or(1);
                    let preview: String = text.trim().chars().take(180).collect();
                    hits.push(SftpSearchHit {
                        path: path.to_string(),
                        line: line_no,
                        text: preview,
                    });
                }
            }
        } else {
            hits.push(SftpSearchHit {
                path: line.to_string(),
                line: 0,
                text: String::new(),
            });
        }
    }
    Ok((hits, truncated))
}
