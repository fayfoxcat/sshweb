//! Container filesystem operations over `<runtime> exec` (`docker` / `podman` /
//! `nerdctl`), supporting both local hosts and remote SSH hosts (via a cached
//! SSH handle pool).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use bytes::Bytes;
use tokio::sync::Mutex;

use super::reader::DownloadReader;
use super::MAX_LIST_ENTRIES;
use crate::config::ConfigStore;
use crate::ssh::{self, SshHandler};
use crate::utils::shell_quote;
use crate::web::protocol::{
    ContainerTarget, ServerConfig, SftpEntry, SftpPropsInfo, SftpSearchHit,
};

const CONTAINER_OP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CMD_OUTPUT: usize = 10 * 1024 * 1024;
const CONTAINER_PATH_PREFIX: &str =
    "LC_ALL=C; export LC_ALL; PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/sbin\"";

/// Cached SSH connection pool for remote container `exec` file operations.
#[derive(Clone, Default)]
pub struct ContainerPool {
    handle: Arc<Mutex<Option<Arc<russh::client::Handle<SshHandler>>>>>,
    config: Option<Arc<ConfigStore>>,
}

impl ContainerPool {
    pub fn with_config(config: Arc<ConfigStore>) -> Self {
        Self {
            handle: Arc::new(Mutex::new(None)),
            config: Some(config),
        }
    }

    pub async fn invalidate(&self) {
        let old = self.handle.lock().await.take();
        if let Some(h) = old {
            let _ = h.disconnect(russh::Disconnect::ByApplication, "", "").await;
        }
    }

    async fn get_handle(
        &self,
        server: &ServerConfig,
    ) -> Result<Arc<russh::client::Handle<SshHandler>>> {
        let mut guard = self.handle.lock().await;
        if let Some(existing) = guard.as_ref() {
            if !existing.is_closed() {
                return Ok(Arc::clone(existing));
            }
        }
        let h = Arc::new(ssh::connect(server, self.config.as_deref()).await?);
        *guard = Some(Arc::clone(&h));
        Ok(h)
    }
}

/// Interactive shell command executed inside a container PTY (remote SSH or
/// local PTY). Optionally `cd`s into `cwd` first, then prefers `bash` when
/// available, falling back to POSIX `sh`.
pub fn container_exec_shell_cmd(container: &ContainerTarget, cwd: Option<&str>) -> String {
    let cd_prefix = cwd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|d| format!("cd '{}' 2>/dev/null; ", shell_quote(d)))
        .unwrap_or_default();
    let inner =
        format!("{cd_prefix}if command -v bash >/dev/null 2>&1; then exec bash; else exec sh; fi");
    let q_inner = shell_quote(&inner);
    format!(
        "{CONTAINER_PATH_PREFIX}; exec {} exec -it '{}' sh -c '{q_inner}'",
        container.runtime, container.id
    )
}

fn build_host_exec_cmd(container: &ContainerTarget, inner: &str, with_stdin: bool) -> String {
    let q_inner = shell_quote(inner);
    let i_flag = if with_stdin { "-i " } else { "" };
    format!(
        "{CONTAINER_PATH_PREFIX}; {} exec {i_flag}'{}' sh -c '{q_inner}'",
        container.runtime, container.id
    )
}

async fn exec_in_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    inner_cmd: &str,
    stdin: Option<&[u8]>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<ssh::RawExecOutput> {
    container.validate()?;
    let host_cmd = build_host_exec_cmd(container, inner_cmd, stdin.is_some());
    if let Some(srv) = server {
        let handle = pool.get_handle(srv).await?;
        let res = ssh::exec_capture_raw(&handle, &host_cmd, stdin, max_bytes, timeout).await;
        if res.is_err() && handle.is_closed() {
            pool.invalidate().await;
        }
        res
    } else {
        exec_local_raw(&host_cmd, stdin, max_bytes, timeout).await
    }
}

async fn exec_local_raw(
    cmd: &str,
    stdin_bytes: Option<&[u8]>,
    max_bytes: usize,
    timeout: Duration,
) -> Result<ssh::RawExecOutput> {
    let cmd_owned = cmd.to_string();
    let input_owned = stdin_bytes.map(|b| b.to_vec());
    tokio::task::spawn_blocking(move || -> Result<ssh::RawExecOutput> {
        use std::io::{Read, Write};
        use std::process::{Command, Stdio};
        use std::time::Instant;

        let started = Instant::now();
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd_owned)
            .stdin(if input_owned.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let mut stdin_pipe = child.stdin.take();

        let in_thread = input_owned.map(|data| {
            std::thread::spawn(move || {
                if let Some(ref mut w) = stdin_pipe {
                    let _ = w.write_all(&data);
                }
            })
        });

        let out_thread = std::thread::spawn(move || -> (Vec<u8>, bool) {
            let mut buf = Vec::new();
            let mut truncated = false;
            if let Some(ref mut r) = stdout_pipe {
                let mut tmp = [0u8; 16384];
                while let Ok(n) = r.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    let room = max_bytes.saturating_sub(buf.len());
                    if room > 0 {
                        let take = room.min(n);
                        buf.extend_from_slice(&tmp[..take]);
                        if take < n {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
            }
            (buf, truncated)
        });

        let err_thread = std::thread::spawn(move || -> String {
            let mut buf = Vec::new();
            if let Some(ref mut r) = stderr_pipe {
                let mut tmp = [0u8; 4096];
                while let Ok(n) = r.read(&mut tmp) {
                    if n == 0 {
                        break;
                    }
                    let room = (64 * 1024usize).saturating_sub(buf.len());
                    if room > 0 {
                        buf.extend_from_slice(&tmp[..room.min(n)]);
                    }
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        });

        let mut timed_out = false;
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break Some(st);
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            std::thread::sleep(Duration::from_millis(15));
        };

        if let Some(t) = in_thread {
            let _ = t.join();
        }
        let (stdout, truncated) = out_thread.join().unwrap_or_default();
        let stderr = err_thread.join().unwrap_or_default();
        if timed_out {
            bail!("容器命令执行超时（{}s）", timeout.as_secs());
        }
        Ok(ssh::RawExecOutput {
            exit_code: status.and_then(|s| s.code()).map(|c| c as u32),
            stdout,
            stderr,
            truncated,
        })
    })
    .await
    .map_err(|e| anyhow!("容器命令任务异常: {e}"))?
}

fn check_ok(out: &ssh::RawExecOutput, fallback: &str) -> Result<()> {
    if out.exit_code.unwrap_or(0) == 0 {
        return Ok(());
    }
    let msg = out.stderr.trim();
    if msg.is_empty() {
        bail!("{fallback}（退出码 {}）", out.exit_code.unwrap_or(1));
    }
    bail!("{msg}");
}

/// Probe initial working directory and username inside a running container.
pub async fn probe_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
) -> Result<(String, String)> {
    let out = exec_in_container(
        pool,
        server,
        container,
        "pwd 2>/dev/null || echo /; printf 'USER=%s\\n' \"$(id -un 2>/dev/null || whoami \
         2>/dev/null || echo root)\"",
        None,
        8192,
        Duration::from_secs(10),
    )
    .await?;
    check_ok(&out, "无法连接容器")?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut cwd = "/".to_string();
    let mut user = "root".to_string();
    for line in text.lines() {
        let t = line.trim();
        if let Some(u) = t.strip_prefix("USER=") {
            if !u.is_empty() {
                user = u.to_string();
            }
        } else if t.starts_with('/') && cwd == "/" {
            cwd = t.to_string();
        }
    }
    Ok((cwd, user))
}

/// Build the in-container shell snippet that lists `dir` (batch `stat` works
/// on GNU coreutils and BusyBox/Alpine; the symlink-dir check uses shell
/// built-ins). `exit 0` at the end is load-bearing: the `for … [ -L "$f" ] &&
/// [ -d "$f" ] && printf …` loop ends with a failed test whenever the last
/// entry is not a symlink-to-directory, and that status would otherwise become
/// the script's exit status and make `check_ok` reject an otherwise valid
/// listing (已知坑 128).
fn list_dir_command(dir: &str, cap: usize) -> String {
    let q_dir = shell_quote(dir);
    format!(
        "cd '{q_dir}' || exit 1; if command -v stat >/dev/null 2>&1; then (find . -maxdepth 1 ! \
         -name . -exec stat -c 'E\t%f\t%s\t%Y\t%n' {{}} + 2>/dev/null || stat -c \
         'E\t%f\t%s\t%Y\t%n' -- .* * 2>/dev/null) | head -n {cap}; for f in .* *; do [ -L \"$f\" \
         ] && [ -d \"$f\" ] && printf 'D\t%s\\n' \"$f\"; done; else ls -lan 2>/dev/null | awk \
         'NR>1 && $NF != \".\" && $NF != \"..\" {{ name=$9; for(i=10;i<=NF;i++) name=name\" \"$i; \
         printf \"L\t%s\t%s\t%s\\n\", $1, $5, name }}' | head -n {cap}; fi; exit 0"
    )
}

/// List a directory inside a container using batch `stat` (works on GNU
/// coreutils and BusyBox/Alpine) plus shell built-in symlink-dir checks.
pub async fn list_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    dir: &str,
) -> Result<(Vec<SftpEntry>, bool)> {
    let inner = list_dir_command(dir, MAX_LIST_ENTRIES + 1);
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        None,
        4 * 1024 * 1024,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "列出容器目录失败")?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(parse_container_list(&text))
}

fn parse_container_list(text: &str) -> (Vec<SftpEntry>, bool) {
    let mut entries = Vec::new();
    let mut link_dirs = HashSet::new();
    let mut truncated = false;

    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if let Some(rest) = line.strip_prefix("D\t") {
            let name = rest.strip_prefix("./").unwrap_or(rest);
            link_dirs.insert(name.to_string());
            continue;
        }
        if let Some(rest) = line.strip_prefix("E\t") {
            let mut cols = rest.splitn(4, '\t');
            let (Some(hex_mode), Some(sz_s), Some(mt_s), Some(raw_name)) =
                (cols.next(), cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let name = raw_name.strip_prefix("./").unwrap_or(raw_name);
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                continue;
            }
            let mode = u32::from_str_radix(hex_mode.trim(), 16).unwrap_or(0);
            let ftype = mode & 0o170000;
            let is_dir = ftype == 0o040000;
            let is_link = ftype == 0o120000;
            let size = sz_s.trim().parse::<u64>().unwrap_or(0);
            let modified = mt_s.trim().parse::<u64>().ok().filter(|&v| v > 0);
            entries.push(SftpEntry {
                name: name.to_string(),
                is_dir,
                is_link,
                size,
                modified,
                created: None,
                mode,
            });
            continue;
        }
        if let Some(rest) = line.strip_prefix("L\t") {
            let mut cols = rest.splitn(3, '\t');
            let (Some(perm), Some(sz_s), Some(raw_name)) = (cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let name = raw_name.split(" -> ").next().unwrap_or(raw_name);
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                continue;
            }
            let is_dir = perm.starts_with('d');
            let is_link = perm.starts_with('l');
            let size = sz_s.trim().parse::<u64>().unwrap_or(0);
            entries.push(SftpEntry {
                name: name.to_string(),
                is_dir,
                is_link,
                size,
                modified: None,
                created: None,
                mode: parse_ls_mode(perm),
            });
        }
    }

    for entry in &mut entries {
        if entry.is_link && link_dirs.contains(&entry.name) {
            entry.is_dir = true;
        }
    }
    (entries, truncated)
}

fn parse_ls_mode(perm: &str) -> u32 {
    let b = perm.as_bytes();
    if b.len() < 10 {
        return 0;
    }
    let ftype: u32 = match b[0] {
        b'd' => 0o040000,
        b'l' => 0o120000,
        b'-' => 0o100000,
        _ => 0,
    };
    let bit = |idx: usize, ch: u8, val: u32| if b[idx] == ch { val } else { 0 };
    ftype
        | bit(1, b'r', 0o400)
        | bit(2, b'w', 0o200)
        | bit(3, b'x', 0o100)
        | bit(4, b'r', 0o040)
        | bit(5, b'w', 0o020)
        | bit(6, b'x', 0o010)
        | bit(7, b'r', 0o004)
        | bit(8, b'w', 0o002)
        | bit(9, b'x', 0o001)
}

pub async fn suggest_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    dir: &str,
) -> Result<Vec<String>> {
    let q_dir = shell_quote(dir);
    let inner = format!(
        "cd '{q_dir}' 2>/dev/null || exit 0; for f in .* *; do [ \"$f\" = '.' ] || [ \"$f\" = \
         '..' ] && continue; [ -d \"$f\" ] && printf '%s\\n' \"$f\"; done"
    );
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        None,
        256 * 1024,
        Duration::from_secs(10),
    )
    .await?;
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .map(str::to_string)
        .collect())
}

pub async fn size_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
) -> Result<u64> {
    let q_path = shell_quote(path);
    let inner = format!("wc -c < '{q_path}'");
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        None,
        1024,
        Duration::from_secs(10),
    )
    .await?;
    check_ok(&out, "获取容器文件大小失败")?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.trim()
        .parse::<u64>()
        .map_err(|_| anyhow!("无法解析容器文件大小"))
}

pub async fn read_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
) -> Result<Bytes> {
    let q_path = shell_quote(path);
    let inner = format!("cat -- '{q_path}'");
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        None,
        MAX_CMD_OUTPUT,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "读取容器文件失败")?;
    Ok(Bytes::from(out.stdout))
}

/// Open a streaming [`DownloadReader`] over a byte range inside a container.
pub async fn reader_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    offset: u64,
    length: u64,
) -> Result<DownloadReader> {
    container.validate()?;
    let q_path = shell_quote(path);
    let inner = if offset == 0 {
        format!("head -c {length} -- '{q_path}' 2>/dev/null || cat -- '{q_path}'")
    } else {
        let start = offset.saturating_add(1);
        format!("tail -c +{start} -- '{q_path}' | head -c {length}")
    };
    let host_cmd = build_host_exec_cmd(container, &inner, false);
    let (tx, rx) = tokio::sync::mpsc::channel(8);

    if let Some(srv) = server {
        let handle = pool.get_handle(srv).await?;
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| anyhow!("打开容器下载通道失败: {e}"))?;
        channel
            .exec(true, host_cmd)
            .await
            .map_err(|e| anyhow!("启动容器下载命令失败: {e}"))?;
        tokio::spawn(async move {
            let mut sent = 0u64;
            while let Some(msg) = channel.wait().await {
                match msg {
                    russh::ChannelMsg::Data { data } => {
                        let remain = length.saturating_sub(sent);
                        if remain == 0 {
                            break;
                        }
                        let take = (data.len() as u64).min(remain) as usize;
                        sent += take as u64;
                        if tx
                            .send(Ok(Bytes::copy_from_slice(&data[..take])))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    russh::ChannelMsg::Eof | russh::ChannelMsg::Close => break,
                    _ => {}
                }
            }
        });
    } else {
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            use std::process::{Command, Stdio};

            let Ok(mut child) = Command::new("/bin/sh")
                .arg("-c")
                .arg(&host_cmd)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                let _ = tx.blocking_send(Err(anyhow!("启动本地容器下载进程失败")));
                return;
            };
            let Some(mut stdout) = child.stdout.take() else {
                let _ = tx.blocking_send(Err(anyhow!("无法读取容器输出流")));
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            let mut sent = 0u64;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let remain = length.saturating_sub(sent);
                if remain == 0 {
                    let _ = child.kill();
                    break;
                }
                let want = (buf.len() as u64).min(remain) as usize;
                match stdout.read(&mut buf[..want]) {
                    Ok(0) => break,
                    Ok(n) => {
                        sent += n as u64;
                        if tx
                            .blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                            .is_err()
                        {
                            let _ = child.kill();
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.blocking_send(Err(err.into()));
                        break;
                    }
                }
            }
            let _ = child.wait();
        });
    }

    Ok(DownloadReader::from_stream(rx))
}

pub async fn write_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    data: &[u8],
) -> Result<()> {
    let q_path = shell_quote(path);
    let inner = format!("mkdir -p -- \"$(dirname '{q_path}')\" && cat > '{q_path}'");
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        Some(data),
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "写入容器文件失败")
}

pub async fn write_at_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    offset: u64,
    data: &[u8],
) -> Result<()> {
    let q_path = shell_quote(path);
    let inner = if offset == 0 {
        format!("mkdir -p -- \"$(dirname '{q_path}')\" && cat > '{q_path}'")
    } else {
        format!("cat >> '{q_path}'")
    };
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        Some(data),
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "写入容器文件分块失败")
}

pub async fn mkdir_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
) -> Result<()> {
    let q_path = shell_quote(path);
    let out = exec_in_container(
        pool,
        server,
        container,
        &format!("mkdir -p -- '{q_path}'"),
        None,
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "创建容器目录失败")
}

pub async fn remove_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    is_dir: bool,
) -> Result<()> {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed == "/" {
        bail!("禁止删除根目录");
    }
    let q_path = shell_quote(trimmed);
    let cmd = if is_dir {
        format!("rm -rf -- '{q_path}'")
    } else {
        format!("rm -f -- '{q_path}'")
    };
    let out = exec_in_container(
        pool,
        server,
        container,
        &cmd,
        None,
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "删除容器路径失败")
}

pub async fn rename_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    from: &str,
    to: &str,
) -> Result<()> {
    let q_from = shell_quote(from);
    let q_to = shell_quote(to);
    let out = exec_in_container(
        pool,
        server,
        container,
        &format!("mv -- '{q_from}' '{q_to}'"),
        None,
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "重命名容器路径失败")
}

pub async fn copy_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    from: &str,
    to: &str,
) -> Result<()> {
    let q_from = shell_quote(from);
    let q_to = shell_quote(to);
    let out = exec_in_container(
        pool,
        server,
        container,
        &format!("cp -a -- '{q_from}' '{q_to}' 2>/dev/null || cp -r -- '{q_from}' '{q_to}'"),
        None,
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "复制容器路径失败")
}

pub async fn chmod_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    mode: u32,
    recursive: bool,
) -> Result<()> {
    let q_path = shell_quote(path);
    let r_flag = if recursive { "-R " } else { "" };
    let oct = format!("{:o}", mode & 0o7777);
    let out = exec_in_container(
        pool,
        server,
        container,
        &format!("chmod {r_flag}{oct} -- '{q_path}'"),
        None,
        4096,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "修改容器文件权限失败")
}

pub async fn tail_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    path: &str,
    max_bytes: u32,
) -> Result<(Bytes, u64, bool)> {
    let size = size_container(pool, server, container, path).await?;
    let max_b = u64::from(max_bytes.clamp(1024, 512 * 1024));
    let q_path = shell_quote(path);
    let out = exec_in_container(
        pool,
        server,
        container,
        &format!("tail -c {max_b} -- '{q_path}'"),
        None,
        max_b as usize,
        CONTAINER_OP_TIMEOUT,
    )
    .await?;
    check_ok(&out, "读取容器日志尾部失败")?;
    let truncated = size > max_b;
    Ok((Bytes::from(out.stdout), size, truncated))
}

pub async fn props_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    paths: &[String],
) -> Result<SftpPropsInfo> {
    let mut info = SftpPropsInfo::default();
    if paths.len() == 1 {
        let q = shell_quote(&paths[0]);
        let inner = format!(
            "stat -c 'META\t%f\t%s\t%Y' -- '{q}' 2>/dev/null; if [ -d '{q}' ]; then fc=$(find \
             '{q}' -type f 2>/dev/null | wc -l); dc=$(find '{q}' -mindepth 1 -type d 2>/dev/null \
             | wc -l); sz=$(du -sb '{q}' 2>/dev/null | awk '{{print $1}}'); if [ -z \"$sz\" ]; \
             then sz=$(($(du -sk '{q}' 2>/dev/null | awk '{{print $1}}') * 1024)); fi; printf \
             'STAT\t%s\t%s\t%s\\n' \"$sz\" \"$fc\" \"$dc\"; fi"
        );
        let out = exec_in_container(
            pool,
            server,
            container,
            &inner,
            None,
            16 * 1024,
            CONTAINER_OP_TIMEOUT,
        )
        .await?;
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("META\t") {
                let cols: Vec<&str> = rest.split('\t').collect();
                if cols.len() >= 3 {
                    info.mode = u32::from_str_radix(cols[0].trim(), 16).unwrap_or(0);
                    info.total_size = cols[1].trim().parse().unwrap_or(0);
                    info.modified = cols[2].trim().parse().ok().filter(|&v| v > 0);
                    if (info.mode & 0o170000) == 0o040000 {
                        info.dir_count = 0;
                    } else {
                        info.file_count = 1;
                    }
                }
            } else if let Some(rest) = line.strip_prefix("STAT\t") {
                let cols: Vec<&str> = rest.split('\t').collect();
                if cols.len() >= 3 {
                    info.total_size = cols[0].trim().parse().unwrap_or(info.total_size);
                    info.file_count = cols[1].trim().parse().unwrap_or(0);
                    info.dir_count = cols[2].trim().parse().unwrap_or(0);
                }
            }
        }
    } else {
        for p in paths {
            let q = shell_quote(p);
            let inner = format!(
                "if [ -d '{q}' ]; then fc=$(find '{q}' -type f 2>/dev/null | wc -l); dc=$(find \
                 '{q}' -type d 2>/dev/null | wc -l); sz=$(du -sb '{q}' 2>/dev/null | awk '{{print \
                 $1}}'); if [ -z \"$sz\" ]; then sz=$(($(du -sk '{q}' 2>/dev/null | awk '{{print \
                 $1}}') * 1024)); fi; printf '%s\t%s\t%s\\n' \"$sz\" \"$fc\" \"$dc\"; elif [ -e \
                 '{q}' ]; then sz=$(wc -c < '{q}' 2>/dev/null || echo 0); printf '%s\t1\t0\\n' \
                 \"$sz\"; fi"
            );
            if let Ok(out) = exec_in_container(
                pool,
                server,
                container,
                &inner,
                None,
                4096,
                Duration::from_secs(10),
            )
            .await
            {
                let text = String::from_utf8_lossy(&out.stdout);
                if let Some(line) = text.lines().next() {
                    let cols: Vec<&str> = line.split('\t').collect();
                    if cols.len() >= 3 {
                        info.total_size += cols[0].trim().parse::<u64>().unwrap_or(0);
                        info.file_count += cols[1].trim().parse::<u64>().unwrap_or(0);
                        info.dir_count += cols[2].trim().parse::<u64>().unwrap_or(0);
                    }
                }
            }
        }
    }
    Ok(info)
}

pub async fn search_container(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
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
    let q_root = shell_quote(root);
    let q_needle = shell_quote(needle);
    let inner = if content_mode {
        let mode_flag = if regex_mode { "-E" } else { "-F" };
        format!(
            "if printf 'a\\n' | grep -m 1 a >/dev/null 2>&1; then M='-m 50'; else M=''; fi; if \
             printf 'a\\n' | grep -I a >/dev/null 2>&1; then I='-I'; else I=''; fi; grep -rniH $I \
             {mode_flag} $M -- '{q_needle}' '{q_root}' 2>/dev/null | head -n {}",
            MAX_HITS + 1
        )
    } else if regex_mode {
        format!(
            "(find '{q_root}' -maxdepth 12 -regextype posix-extended -iregex '.*{q_needle}.*' \
             2>/dev/null || find '{q_root}' -maxdepth 12 2>/dev/null | grep -Ei -- '{q_needle}') \
             | head -n {}",
            MAX_HITS + 1
        )
    } else {
        format!(
            "find '{q_root}' -maxdepth 12 -iname '*{q_needle}*' 2>/dev/null | head -n {}",
            MAX_HITS + 1
        )
    };
    let out = exec_in_container(
        pool,
        server,
        container,
        &inner,
        None,
        128 * 1024,
        Duration::from_secs(15),
    )
    .await?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut hits = Vec::new();
    let mut truncated = out.truncated;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if hits.len() >= MAX_HITS {
            truncated = true;
            break;
        }
        if content_mode {
            if let Some((path, rest)) = line.split_once(':') {
                if let Some((ln, snippet)) = rest.split_once(':') {
                    let line_no = ln.parse::<u32>().unwrap_or(1);
                    let preview: String = snippet.trim().chars().take(180).collect();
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

/// Build the POSIX sh listing command used by `archive_container_stream` to
/// collect regular files and directories under `root` without following
/// symlinks (depth-capped at 32).
fn archive_list_command(root: &str) -> String {
    let q = shell_quote(root);
    format!(
        "if [ -L '{q}' ]; then exit 0; fi; if [ -f '{q}' ]; then sz=$(wc -c < '{q}' 2>/dev/null \
         || echo 0); printf 'F\\t%s\\t%s\\n' \"$sz\" '{q}'; elif [ -d '{q}' ]; then find -P '{q}' \
         -maxdepth 32 -type d -exec printf 'D\\t0\\t%s\\n' '{{}}' + 2>/dev/null; find -P '{q}' \
         -maxdepth 32 -type f -exec sh -c 'for p do sz=$(wc -c < \"$p\" 2>/dev/null || echo 0); \
         printf \"F\\t%s\\t%s\\n\" \"$sz\" \"$p\"; done' _ '{{}}' + 2>/dev/null; fi; exit 0"
    )
}

/// Stream a ZIP archive of `paths` inside a container directly into `tx`.
pub async fn archive_container_stream(
    pool: &ContainerPool,
    server: Option<&ServerConfig>,
    container: &ContainerTarget,
    paths: &[String],
    flat: bool,
    tx: tokio::sync::mpsc::Sender<Result<Bytes, anyhow::Error>>,
) -> Result<()> {
    let mut zip = super::zip::StreamZip::new();
    let (dos_time, dos_date) = super::zip::dos_datetime(None);
    for root in paths {
        let cmd = archive_list_command(root);
        let out = exec_in_container(
            pool,
            server,
            container,
            &cmd,
            None,
            4 * 1024 * 1024,
            Duration::from_secs(30),
        )
        .await?;
        check_ok(&out, "列出容器归档内容失败")?;
        let base = if flat {
            String::new()
        } else {
            super::file_basename(root)
        };
        let listing = String::from_utf8_lossy(&out.stdout);
        for line in listing.lines() {
            let mut cols = line.splitn(3, '\t');
            let (Some(kind), Some(sz_s), Some(fs_path)) = (cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let rel = fs_path.strip_prefix(root.as_str()).unwrap_or(fs_path);
            let is_root = rel.is_empty();
            let entry_name = super::zip::zip_name(&base, rel);
            if entry_name.is_empty() {
                continue;
            }
            if kind == "D" {
                if !(flat && is_root) {
                    zip.add_dir(&entry_name, dos_time, dos_date)?;
                }
            } else if kind == "F" {
                let size = sz_s.trim().parse::<u64>().unwrap_or(0);
                let mut reader =
                    reader_container(pool, server, container, fs_path, 0, size).await?;
                let mut entry = zip.begin_file(entry_name, dos_time, dos_date)?;
                while let Some(chunk) = reader.next_chunk().await? {
                    entry.push(&mut zip, &chunk)?;
                    zip.drain_async(&tx).await?;
                }
                entry.finish(&mut zip)?;
                reader.close().await;
            }
            zip.drain_async(&tx).await?;
        }
    }
    let mut zip = zip.finish()?;
    zip.drain_async(&tx).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_container_list_parses_stat_and_symlink_dirs() {
        let sample = "\
E\t41ed\t4096\t1715400000\t./etc
E\t81a4\t1234\t1715400100\t./nginx.conf
E\ta1ff\t7\t1715400200\t./bin
D\tbin
";
        let (entries, truncated) = parse_container_list(sample);
        assert!(!truncated);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "etc");
        assert!(entries[0].is_dir);
        assert!(!entries[0].is_link);
        assert_eq!(entries[1].name, "nginx.conf");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[1].size, 1234);
        assert_eq!(entries[2].name, "bin");
        assert!(entries[2].is_link);
        assert!(entries[2].is_dir);
    }

    #[test]
    fn container_target_validation_blocks_injection() {
        let ok = ContainerTarget {
            runtime: "docker".into(),
            id: "a1b2c3d4e5f6".into(),
            name: "web".into(),
        };
        assert!(ok.validate().is_ok());

        let bad_rt = ContainerTarget {
            runtime: "sh".into(),
            id: "abc".into(),
            name: "".into(),
        };
        assert!(bad_rt.validate().is_err());

        let bad_id = ContainerTarget {
            runtime: "docker".into(),
            id: "abc;rm -rf /".into(),
            name: "".into(),
        };
        assert!(bad_id.validate().is_err());

        let flag_id = ContainerTarget {
            runtime: "docker".into(),
            id: "--privileged".into(),
            name: "".into(),
        };
        assert!(flag_id.validate().is_err());
    }

    /// Regression for 已知坑 128: the old list snippet ended with a failed
    /// `[ -L "$f" ] && [ -d "$f" ] && printf …` test in the common case (no
    /// symlink-to-directory in the listing), so an otherwise successful
    /// listing exited 1 and `check_ok` reported 列出容器目录失败, leaving the
    /// container file manager empty. This exercises the real snippet with
    /// `/bin/sh` and parses its stdout (also covering the literal tabs the
    /// `stat` format relies on).
    #[test]
    fn list_command_exits_zero_and_parses_without_symlink_dirs() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-container-list-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("file.txt"), b"hello").unwrap();

        let cmd = list_dir_command(dir.to_str().unwrap(), MAX_LIST_ENTRIES + 1);
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .expect("run list command");
        assert!(
            out.status.success(),
            "listing snippet must exit 0; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let (entries, truncated) = parse_container_list(&text);
        assert!(!truncated);
        let file = entries
            .iter()
            .find(|e| e.name == "file.txt")
            .unwrap_or_else(|| panic!("file.txt missing from listing: {text}"));
        assert!(!file.is_dir);
        assert_eq!(file.size, 5);
        let sub = entries
            .iter()
            .find(|e| e.name == "sub")
            .unwrap_or_else(|| panic!("sub missing from listing: {text}"));
        assert!(sub.is_dir);
        assert!(!sub.is_link);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn archive_list_command_lists_dirs_files_and_skips_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "sshweb-container-archive-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"world!").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link.txt")).unwrap();

        let cmd = archive_list_command(dir.to_str().unwrap());
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .expect("run archive_list_command");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("a.txt"), "missing a.txt in {text}");
        assert!(text.contains("sub/b.txt"), "missing sub/b.txt in {text}");
        assert!(
            !text.contains("link.txt"),
            "symlink must be skipped: {text}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn container_exec_shell_cmd_includes_cwd_when_provided() {
        let ctr = ContainerTarget {
            runtime: "docker".into(),
            id: "abc123def456".into(),
            name: "web".into(),
        };
        let without = container_exec_shell_cmd(&ctr, None);
        assert!(!without.contains("cd "));
        let with = container_exec_shell_cmd(&ctr, Some("/var/log"));
        assert!(with.contains("/var/log"));
        assert!(with.contains("cd "));
    }
}
