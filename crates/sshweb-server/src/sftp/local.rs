//! Local filesystem operations (the server's own host).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;

use super::MAX_LIST_ENTRIES;
use crate::web::protocol::{SftpEntry, SftpPropsInfo, SftpSearchHit};

/// List the **directory names** inside a local directory, for the file
/// manager's path-bar autocomplete.
///
/// Unlike [`list_local`] this is a cheap names-only pass (no per-entry stat,
/// which is what makes it affordable to call on every keystroke) and it does
/// **not** fail usefully: the caller turns any error into "no suggestions",
/// because the directory is usually still being typed. Symlinks that point at
/// directories are included (a path box must be able to complete them);
/// symlink loops are not followed here — the entry is either a directory
/// according to `metadata()` or it is not.
pub fn suggest_local(path: &str) -> Result<Vec<String>> {
    let rd = std::fs::read_dir(path).with_context(|| format!("cannot list directory: {path}"))?;
    let mut names = Vec::new();
    for item in rd {
        if names.len() >= MAX_LIST_ENTRIES {
            break;
        }
        let item = item?;
        let is_dir = item.file_type().map(|t| t.is_dir()).unwrap_or(false)
            // A symlink to a directory completes too: the path box is about
            // reaching a directory the shell would accept, not about lstat.
            || (std::fs::symlink_metadata(item.path())
                .map(|md| md.file_type().is_symlink())
                .unwrap_or(false)
                && std::fs::metadata(item.path())
                    .map(|md| md.is_dir())
                    .unwrap_or(false));
        if !is_dir {
            continue;
        }
        names.push(item.file_name().to_string_lossy().into_owned());
    }
    Ok(names)
}

/// List a local directory on the server.
pub fn list_local(path: &str) -> Result<(Vec<SftpEntry>, bool)> {
    let mut entries = Vec::new();
    let mut truncated = false;
    let rd = std::fs::read_dir(path).with_context(|| format!("cannot list directory: {path}"))?;
    for item in rd {
        if entries.len() >= MAX_LIST_ENTRIES {
            truncated = true;
            break;
        }
        let item = item?;
        let name = item.file_name().to_string_lossy().into_owned();
        // `DirEntry::metadata()` does not follow symlinks, so we can flag
        // links (`is_link`) while still displaying the **target's** kind,
        // permissions and size (follow-up stat below).
        let link_meta = item.metadata()?;
        let is_link = link_meta.file_type().is_symlink();
        let md = if is_link {
            std::fs::metadata(item.path())?
        } else {
            link_meta
        };
        entries.push(SftpEntry {
            name,
            is_dir: md.is_dir(),
            is_link,
            size: md.len(),
            modified: unix_secs(md.modified().ok()),
            created: unix_secs(md.created().ok()),
            mode: entry_mode(&md),
        });
    }
    Ok((entries, truncated))
}

/// The full Unix mode (including type bits) of a local file, or 0 elsewhere.
#[cfg(unix)]
fn entry_mode(md: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    md.permissions().mode()
}

#[cfg(not(unix))]
fn entry_mode(_md: &std::fs::Metadata) -> u32 {
    0
}

/// Convert an optional [`std::time::SystemTime`] into unix seconds.
pub(crate) fn unix_secs(time: Option<std::time::SystemTime>) -> Option<u64> {
    time.and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
}

/// Ensure the parent directory of `path` exists, creating it (and any missing
/// ancestors) if needed. `what` is the failure context label (log-level only).
fn ensure_parent_dir(path: &str, what: &str) -> Result<()> {
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).with_context(|| format!("{what}: {parent:?}"))?;
        }
    }
    Ok(())
}

/// Read a local file on the server.
pub fn read_local(path: &str) -> Result<Bytes> {
    let data = std::fs::read(path).with_context(|| format!("cannot read file: {path}"))?;
    Ok(Bytes::from(data))
}

/// Write a local file on the server.
pub fn write_local(path: &str, data: &[u8]) -> Result<()> {
    ensure_parent_dir(path, "cannot create parent dir")?;
    std::fs::write(path, data).with_context(|| format!("cannot write file: {path}"))?;
    Ok(())
}

/// Write bytes at an offset of a local file, creating it on offset 0.
///
/// Used for chunked uploads; `offset == 0` truncates any existing file.
pub fn write_at_local(path: &str, offset: u64, data: &[u8]) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};

    ensure_parent_dir(path, "cannot create parent dir")?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(offset == 0)
        .open(path)
        .with_context(|| format!("cannot open file for write-at: {path}"))?;
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
        .with_context(|| format!("cannot write file at offset: {path}"))?;
    Ok(())
}

/// Create a local directory.
pub fn mkdir_local(path: &str) -> Result<()> {
    std::fs::create_dir_all(path).with_context(|| format!("cannot create dir: {path}"))?;
    Ok(())
}

/// Recover the real directory entry behind a path the client sent back.
///
/// Same problem as the remote side (`sftp/remote.rs::resolve_entry`, 已知坑
/// 101): our protocol carries paths as UTF-8 text while Unix names are
/// arbitrary bytes, so a file whose name is not valid UTF-8 is listed with
/// U+FFFD replacement characters and can never be addressed by the string that
/// comes back. If the path does not resolve, look for the entry whose **lossy**
/// rendering matches and use its raw path.
fn resolve_entry(path: &str) -> PathBuf {
    let as_is = PathBuf::from(path);
    if std::fs::symlink_metadata(&as_is).is_ok() {
        return as_is;
    }
    let (Some(parent), Some(name)) = (as_is.parent(), as_is.file_name()) else {
        return as_is;
    };
    if parent.as_os_str().is_empty() {
        return as_is;
    }
    let want = name.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return as_is;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy() == want {
            return entry.path();
        }
    }
    as_is
}

/// Remove a local file or directory (recursively).
pub fn remove_local(path: &str, is_dir: bool) -> Result<()> {
    let target = resolve_entry(path);
    if is_dir {
        std::fs::remove_dir_all(&target)
            .with_context(|| format!("cannot remove dir: {}", target.display()))
    } else {
        std::fs::remove_file(&target)
            .with_context(|| format!("cannot remove file: {}", target.display()))
    }
}

/// Rename a local file or directory.
pub fn rename_local(from: &str, to: &str) -> Result<()> {
    let source = resolve_entry(from);
    std::fs::rename(&source, to)
        .with_context(|| format!("cannot rename {} to {to}", source.display()))
}

/// Copy a local file or directory (recursively).
///
/// Symbolic links are skipped and recursion is depth-limited, mirroring the
/// archive walkers to avoid cycles.
pub fn copy_local(from: &str, to: &str) -> Result<()> {
    let src = Path::new(from);
    let dst = Path::new(to);
    walk_local(src, 0, &mut |path, meta| {
        // `dst` is the target directory when copying a tree root, or the
        // target file when copying a single file; children map 1:1 by path.
        let target = if path == src {
            dst.to_path_buf()
        } else {
            dst.join(path.strip_prefix(src).unwrap_or(path))
        };
        if meta.is_dir() {
            std::fs::create_dir_all(&target)
                .with_context(|| format!("cannot create dir for copy: {target:?}"))?;
        } else if meta.is_file() {
            // Skip FIFOs, sockets, and device nodes so `copy_local` never hangs
            // a blocking worker thread on a named pipe.
            ensure_parent_dir(&target.to_string_lossy(), "cannot create dir for copy")?;
            std::fs::copy(path, &target)
                .with_context(|| format!("cannot copy {path:?} to {target:?}"))?;
        }
        Ok(())
    })
}

/// Recursively visit every entry under `root`, skipping symbolic links and
/// capping depth at 32 (see 已知坑 15/17). `on_node` is invoked for each
/// visited file or directory with its path and metadata; the root itself is
/// visited at `depth` 0.
///
/// Shared by the recursive copy and the streaming ZIP archive walker so both
/// apply the same symlink/depth rules.
pub(crate) fn walk_local<F>(root: &Path, depth: u32, on_node: &mut F) -> Result<()>
where
    F: FnMut(&Path, &std::fs::Metadata) -> Result<()>,
{
    if depth > 32 {
        return Ok(());
    }
    let meta = std::fs::symlink_metadata(root).with_context(|| format!("cannot stat {root:?}"))?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    on_node(root, &meta)?;
    if meta.is_dir() {
        for entry in std::fs::read_dir(root).with_context(|| format!("cannot read dir {root:?}"))? {
            let entry = entry?;
            walk_local(&entry.path(), depth + 1, on_node)?;
        }
    }
    Ok(())
}

/// Cap on entries inspected during a single local properties summary so a huge
/// tree (e.g. `/`) cannot monopolise a blocking thread.
const MAX_LOCAL_PROPS_ENTRIES: u64 = 200_000;
/// Wall-clock budget for a local properties walk before returning a partial
/// (`truncated = true`) summary.
const LOCAL_PROPS_BUDGET: Duration = Duration::from_secs(10);

/// Walk the children of `dir` for [`props_local`], skipping symlinks and
/// capping recursion depth at 32 (已知坑 15/17). Unreadable nested
/// subdirectories are skipped so a partial-permission tree still reports its
/// readable contents.
fn walk_local_props(
    dir: &Path,
    depth: u32,
    deadline: Instant,
    visited: &mut u64,
    info: &mut SftpPropsInfo,
) {
    if depth > 32 || info.truncated {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for item in rd {
        if *visited >= MAX_LOCAL_PROPS_ENTRIES || Instant::now() >= deadline {
            info.truncated = true;
            return;
        }
        let Ok(entry) = item else { continue };
        let child_path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&child_path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        *visited += 1;
        if meta.is_dir() {
            info.dir_count += 1;
            walk_local_props(&child_path, depth + 1, deadline, visited, info);
        } else if meta.is_file() {
            info.file_count += 1;
            info.total_size = info.total_size.saturating_add(meta.len());
        }
    }
}

/// Compute properties (recursive file/folder counts, total byte size, and
/// single-target metadata) for one or more local paths.
pub fn props_local(paths: &[String]) -> Result<SftpPropsInfo> {
    let deadline = Instant::now() + LOCAL_PROPS_BUDGET;
    let mut visited = 0u64;
    let mut info = SftpPropsInfo::default();

    if paths.len() == 1 {
        let target = resolve_entry(&paths[0]);
        let link_meta = std::fs::symlink_metadata(&target)
            .with_context(|| format!("cannot stat {}", target.display()))?;
        let meta = if link_meta.file_type().is_symlink() {
            std::fs::metadata(&target).unwrap_or(link_meta)
        } else {
            link_meta
        };
        info.modified = unix_secs(meta.modified().ok());
        info.created = unix_secs(meta.created().ok());
        info.mode = entry_mode(&meta);
        if meta.is_dir() {
            walk_local_props(&target, 1, deadline, &mut visited, &mut info);
        } else if meta.is_file() {
            info.file_count = 1;
            info.total_size = meta.len();
        }
        return Ok(info);
    }

    for path in paths {
        if visited >= MAX_LOCAL_PROPS_ENTRIES || Instant::now() >= deadline {
            info.truncated = true;
            break;
        }
        let target = resolve_entry(path);
        let Ok(link_meta) = std::fs::symlink_metadata(&target) else {
            continue;
        };
        if link_meta.file_type().is_symlink() {
            visited += 1;
            if let Ok(tmd) = std::fs::metadata(&target) {
                if tmd.is_dir() {
                    info.dir_count += 1;
                } else if tmd.is_file() {
                    info.file_count += 1;
                    info.total_size = info.total_size.saturating_add(tmd.len());
                }
            }
            continue;
        }
        visited += 1;
        if link_meta.is_dir() {
            info.dir_count += 1;
            walk_local_props(&target, 1, deadline, &mut visited, &mut info);
        } else if link_meta.is_file() {
            info.file_count += 1;
            info.total_size = info.total_size.saturating_add(link_meta.len());
        }
    }
    Ok(info)
}

/// Maximum tail read size (512 KiB) so tailing a multi-GB log stays instant.
pub const MAX_TAIL_BYTES: u32 = 512 * 1024;
/// Maximum search hits returned per `SftpSearch`.
const MAX_SEARCH_HITS: usize = 200;
/// Maximum file size scanned during content grep (2 MiB).
const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum entries visited during a single local search.
const MAX_SEARCH_VISITED: u64 = 100_000;

/// Change Unix permission bits (`mode & 0o7777`) on a local file or directory
/// (optionally recursively, skipping symlinks and capping depth at 32).
#[cfg(unix)]
pub fn chmod_local(path: &str, mode: u32, recursive: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let perm_bits = mode & 0o7777;
    let target = resolve_entry(path);
    if !recursive {
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(perm_bits))
            .with_context(|| format!("cannot chmod {}", target.display()))?;
        return Ok(());
    }
    walk_local(&target, 0, &mut |entry_path, _meta| {
        std::fs::set_permissions(entry_path, std::fs::Permissions::from_mode(perm_bits))
            .with_context(|| format!("cannot chmod {}", entry_path.display()))
    })
}

#[cfg(not(unix))]
pub fn chmod_local(_path: &str, _mode: u32, _recursive: bool) -> Result<()> {
    anyhow::bail!("chmod is only supported on Unix")
}

/// Read the last `max_bytes` (clamped to [`MAX_TAIL_BYTES`]) of a local file
/// without reading the whole file into memory. Returns `(bytes, file_size,
/// truncated)`.
pub fn tail_local(path: &str, max_bytes: u32) -> Result<(Bytes, u64, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let target = resolve_entry(path);
    let mut file = std::fs::File::open(&target)
        .with_context(|| format!("cannot open {}", target.display()))?;
    let file_size = file.metadata()?.len();
    let want = u64::from(max_bytes.clamp(1024, MAX_TAIL_BYTES));
    let truncated = file_size > want;
    let start = file_size.saturating_sub(want);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut buf = Vec::with_capacity(file_size.saturating_sub(start) as usize);
    file.read_to_end(&mut buf)?;
    Ok((Bytes::from(buf), file_size, truncated))
}

/// Recursively search filenames or file contents under a local directory.
pub fn search_local(
    root: &str,
    query: &str,
    content_mode: bool,
    _regex_mode: bool,
) -> Result<(Vec<SftpSearchHit>, bool)> {
    let needle = query.trim();
    if needle.is_empty() {
        return Ok((Vec::new(), false));
    }
    let needle_lower = needle.to_lowercase();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut hits = Vec::new();
    let mut visited = 0u64;
    let mut truncated = false;

    fn visit(
        dir: &Path,
        depth: u32,
        needle_lower: &str,
        content_mode: bool,
        deadline: Instant,
        visited: &mut u64,
        hits: &mut Vec<SftpSearchHit>,
        truncated: &mut bool,
    ) {
        if depth > 16 || *truncated {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for item in rd {
            if *visited >= MAX_SEARCH_VISITED
                || hits.len() >= MAX_SEARCH_HITS
                || Instant::now() >= deadline
            {
                *truncated = true;
                return;
            }
            let Ok(entry) = item else { continue };
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            *visited += 1;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path_str = path.to_string_lossy().into_owned();
            if !content_mode {
                if name.to_lowercase().contains(needle_lower) {
                    hits.push(SftpSearchHit {
                        path: path_str.clone(),
                        line: 0,
                        text: if meta.is_dir() {
                            "[dir]".into()
                        } else {
                            String::new()
                        },
                    });
                }
            } else if meta.is_file() && meta.len() <= MAX_GREP_FILE_BYTES {
                if let Ok(bytes) = std::fs::read(&path) {
                    // Skip obvious binary files (NUL byte in first 4 KiB).
                    let probe_len = bytes.len().min(4096);
                    if !bytes[..probe_len].contains(&0) {
                        let text = String::from_utf8_lossy(&bytes);
                        for (idx, line) in text.lines().enumerate() {
                            if line.to_lowercase().contains(needle_lower) {
                                let preview: String = line.trim().chars().take(180).collect();
                                hits.push(SftpSearchHit {
                                    path: path_str.clone(),
                                    line: (idx + 1) as u32,
                                    text: preview,
                                });
                                if hits.len() >= MAX_SEARCH_HITS {
                                    *truncated = true;
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            if meta.is_dir() {
                visit(
                    &path,
                    depth + 1,
                    needle_lower,
                    content_mode,
                    deadline,
                    visited,
                    hits,
                    truncated,
                );
            }
        }
    }

    let root_path = resolve_entry(root);
    visit(
        &root_path,
        0,
        &needle_lower,
        content_mode,
        deadline,
        &mut visited,
        &mut hits,
        &mut truncated,
    );
    Ok((hits, truncated))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A scratch directory that removes itself.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "sshweb-local-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A name that is not valid UTF-8 — exactly what an old Info-ZIP `unzip`
    /// produces from a UTF-8 zip (已知坑 101). Only Unix allows creating it.
    #[cfg(unix)]
    fn create_non_utf8_name(dir: &Path, suffix: &str) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        // 0x41 'A', then a lone 0xD5 continuation-less byte: invalid UTF-8.
        let mut name = vec![b'A', 0xD5, b'B'];
        name.extend_from_slice(suffix.as_bytes());
        let path = dir.join(std::ffi::OsStr::from_bytes(&name));
        std::fs::write(&path, b"x").unwrap();
        path
    }

    /// The listing shows the U+FFFD form; deleting with that string must still
    /// find and remove the real file instead of failing with ENOENT.
    #[cfg(unix)]
    #[test]
    fn remove_local_resolves_a_lossy_name() {
        let scratch = Scratch::new("remove");
        let real = create_non_utf8_name(&scratch.0, ".txt");
        let listed = format!(
            "{}/{}",
            scratch.0.display(),
            real.file_name().unwrap().to_string_lossy()
        );

        remove_local(&listed, false).expect("the lossy path must resolve to the real entry");
        assert!(!real.exists());
    }

    /// Same for rename — the format path of "fix the name by renaming it".
    #[cfg(unix)]
    #[test]
    fn rename_local_resolves_a_lossy_name() {
        let scratch = Scratch::new("rename");
        let real = create_non_utf8_name(&scratch.0, ".txt");
        let listed = format!(
            "{}/{}",
            scratch.0.display(),
            real.file_name().unwrap().to_string_lossy()
        );
        let target = scratch.0.join("fixed.txt");

        rename_local(&listed, target.to_str().unwrap()).unwrap();
        assert!(target.exists());
        assert!(!real.exists());
    }

    /// An existing path still takes the fast path unchanged, and a path that
    /// matches nothing is passed through (so the caller sees the real error).
    #[test]
    fn resolve_entry_passes_through_existing_and_unknown_paths() {
        let scratch = Scratch::new("resolve");
        let file = scratch.0.join("ok.txt");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(resolve_entry(file.to_str().unwrap()), file);

        let missing = scratch.0.join("missing.txt");
        assert_eq!(resolve_entry(missing.to_str().unwrap()), missing);
    }

    #[test]
    fn props_local_summarises_single_dir_and_multiple_targets() {
        let scratch = Scratch::new("props");
        let sub = scratch.0.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let f1 = scratch.0.join("a.bin");
        let f2 = sub.join("b.bin");
        std::fs::write(&f1, b"12345").unwrap();
        std::fs::write(&f2, b"1234567890").unwrap();

        // Single directory: counts its contents (2 files, 1 subdir, 15 bytes).
        let dir_props = props_local(&[scratch.0.to_str().unwrap().to_string()]).unwrap();
        assert_eq!(dir_props.file_count, 2);
        assert_eq!(dir_props.dir_count, 1);
        assert_eq!(dir_props.total_size, 15);
        assert!(!dir_props.truncated);
        assert!(dir_props.modified.is_some());

        // Multi-select: file + subdir (counts the selected dir itself too).
        let multi = props_local(&[
            f1.to_str().unwrap().to_string(),
            sub.to_str().unwrap().to_string(),
        ])
        .unwrap();
        assert_eq!(multi.file_count, 2);
        assert_eq!(multi.dir_count, 1);
        assert_eq!(multi.total_size, 15);
        assert!(!multi.truncated);
    }
}
