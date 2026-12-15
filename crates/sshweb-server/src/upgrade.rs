//! In-place self-upgrade for the single-binary `sshweb` executable.
//!
//! Safety pipeline for an uploaded raw binary:
//! 1. Stream the upload into a private (`0o700`) temporary file inside the
//!    current executable's directory, bounded by [`MAX_UPGRADE_BYTES`].
//! 2. Validate the ELF header (magic, 64/32-bit class, endianness, executable
//!    type, and CPU architecture matching the running binary).
//! 3. Smoke-test the candidate by running `<tmp> version` with a clean
//!    environment and a hard timeout, verifying exit status 0 and a valid
//!    `sshweb <semver>` output (also catches glibc / dynamic-linker
//!    incompatibilities before touching the live binary).
//! 4. Back up the current executable (`<exe>.bak`) and atomically `rename` the
//!    validated binary into place (`rename` swaps the directory entry so Linux
//!    never fails with `ETXTBSY` on the running executable).
//! 5. After the HTTP response is flushed, `main.rs` tears down listeners and
//!    re-execs the new binary in place with the original arguments (stripping
//!    `-d`/`--detach`/`--log` because a daemonized process already owns its
//!    detached session and log file descriptors).

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::Serialize;

/// Maximum accepted raw binary size (32 MiB; normal static builds are 2–6 MiB).
pub(crate) const MAX_UPGRADE_BYTES: usize = 32 * 1024 * 1024;

/// Minimum bytes needed to inspect a 64-bit ELF header.
const MIN_ELF_HEADER_BYTES: usize = 64;

/// Hard deadline for `<candidate> version` smoke-test execution.
const SMOKE_TEST_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum stdout/stderr bytes read from the smoke-test child process.
const SMOKE_OUTPUT_CAP: usize = 4096;

/// Monotonic sequence number so concurrent/repeated temp filenames never clash.
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Current server version compiled into this binary.
pub(crate) const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Environment marker passed across an in-place `execv` restart so the new
/// process logs a clear "server restarted" line with the previous version.
pub const RESTARTED_FROM_ENV: &str = "SSHWEB_RESTARTED_FROM";

/// Environment marker preserved across `-d` daemonization and in-place `execv`
/// restarts so the running process still knows it is detached (e.g. for
/// `SIGHUP` handling and startup logging).
pub const DETACHED_ENV: &str = "SSHWEB_DETACHED";

/// Status returned by `GET /api/system/upgrade` so the UI knows up front
/// whether this deployment can self-upgrade in place.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpgradeInfo {
    /// Currently running `sshweb` version.
    pub version: String,
    /// Human-readable target CPU architecture (e.g. `x86_64`, `ARM64`).
    pub arch: String,
    /// Whether the executable directory is writable for an in-place replace.
    pub can_upgrade: bool,
    /// Human-readable reason when `can_upgrade` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Maximum upload size in bytes.
    pub max_bytes: usize,
}

/// Outcome returned after a candidate binary passes verification and replaces
/// the on-disk executable.
#[derive(Debug, Clone)]
pub(crate) struct UpgradeOutcome {
    /// Previously running version string.
    pub old_version: String,
    /// Version reported by the validated new binary.
    pub new_version: String,
    /// Path to the replaced executable (to `execv` after shutdown).
    pub exe_path: PathBuf,
    /// Path to the backup of the previous executable, if created.
    pub backup_path: Option<PathBuf>,
}

/// Classification of upgrade errors so HTTP handlers return precise statuses.
#[derive(Debug)]
pub(crate) enum UpgradeError {
    /// Client supplied an invalid / incompatible binary or empty body (`400`).
    InvalidBinary(String),
    /// Upload exceeded [`MAX_UPGRADE_BYTES`] (`413`).
    TooLarge,
    /// Target executable path cannot be replaced (`403` / `500`).
    NotWritable(String),
    /// Unexpected I/O or internal failure (`500`).
    Internal(anyhow::Error),
}

impl std::fmt::Display for UpgradeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidBinary(msg) => f.write_str(msg),
            Self::TooLarge => write!(
                f,
                "升级包过大（上限 {} MiB）",
                MAX_UPGRADE_BYTES / (1024 * 1024)
            ),
            Self::NotWritable(msg) => f.write_str(msg),
            Self::Internal(err) => write!(f, "{err:#}"),
        }
    }
}

/// RAII guard that removes a staging temporary file on drop unless disarmed
/// after a successful atomic rename.
pub(crate) struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    /// Create a guard that owns `path`.
    pub(crate) fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    /// Borrow the staged path.
    pub(crate) fn path(&self) -> &Path {
        self.path
            .as_deref()
            .expect("TempFileGuard accessed after disarm")
    }

    /// Disarm the guard (called right after `rename` takes ownership).
    pub(crate) fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Resolve the live executable path and verify it is replaceable on disk.
pub(crate) fn resolve_live_exe() -> std::result::Result<PathBuf, UpgradeError> {
    let raw = std::env::current_exe()
        .map_err(|e| UpgradeError::NotWritable(format!("无法定位当前程序路径：{e}")))?;
    // On Linux `/proc/self/exe` appends " (deleted)" when the running binary
    // was unlinked externally; replacing that bogus path would write a wrong
    // filename instead of the deployment target.
    if raw.to_string_lossy().ends_with(" (deleted)") {
        return Err(UpgradeError::NotWritable(
            "当前程序文件已被外部删除或替换，无法原地升级，请手动重启服务".into(),
        ));
    }
    let canonical = fs::canonicalize(&raw).unwrap_or(raw);
    let Some(dir) = canonical.parent() else {
        return Err(UpgradeError::NotWritable("无法定位程序所在目录".into()));
    };
    if !dir.is_dir() {
        return Err(UpgradeError::NotWritable("程序所在目录不可访问".into()));
    }
    Ok(canonical)
}

/// Probe whether the current process can perform an in-place binary upgrade.
/// Must be called from a blocking context.
pub(crate) fn probe_upgrade_info() -> UpgradeInfo {
    let arch = current_arch_label().to_string();
    let (can_upgrade, reason) = match resolve_live_exe().and_then(|exe| {
        let dir = exe
            .parent()
            .ok_or_else(|| UpgradeError::NotWritable("无法定位程序所在目录".into()))?;
        check_dir_writable(dir)?;
        Ok(())
    }) {
        Ok(()) => (true, None),
        Err(err) => (false, Some(err.to_string())),
    };

    UpgradeInfo {
        version: CURRENT_VERSION.to_string(),
        arch,
        can_upgrade,
        reason,
        max_bytes: MAX_UPGRADE_BYTES,
    }
}

/// Create and immediately unlink a probe file in `dir` to verify real write
/// permission (avoids stale `metadata.permissions().readonly()` checks that
/// ignore Unix UID/GID/ACLs and read-only mount flags).
fn check_dir_writable(dir: &Path) -> std::result::Result<(), UpgradeError> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let probe = dir.join(format!(".sshweb.probe.{}.{seq}.tmp", std::process::id()));
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        Err(err) => Err(UpgradeError::NotWritable(format!(
            "程序目录 {} 不可写，无法在线升级（{err}）",
            dir.display()
        ))),
    }
}

/// Create a private (`0o700`) staging file in `exe_path`'s parent directory.
pub(crate) fn create_staging_file(
    exe_path: &Path,
) -> std::result::Result<(File, TempFileGuard), UpgradeError> {
    let dir = exe_path
        .parent()
        .ok_or_else(|| UpgradeError::NotWritable("无法定位程序所在目录".into()))?;
    let name = exe_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("sshweb");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".{name}.upgrade.{}.{seq}.tmp", std::process::id()));
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&tmp_path)
        .map_err(|err| {
            UpgradeError::NotWritable(format!("无法在 {} 创建升级临时文件：{err}", dir.display()))
        })?;
    Ok((file, TempFileGuard::new(tmp_path)))
}

/// Validate a staged binary, back up `exe_path`, and atomically swap it in.
/// Must be called from a blocking context after the staging write handle has
/// been flushed, synced and closed.
pub(crate) fn verify_and_install(
    exe_path: &Path,
    mut staged: TempFileGuard,
) -> std::result::Result<UpgradeOutcome, UpgradeError> {
    validate_elf_file(staged.path())?;
    let new_version = smoke_test_binary(staged.path())?;

    // Preserve executable permissions (default 0o755 if the existing binary's
    // mode cannot be read).
    let mode = fs::metadata(exe_path)
        .map(|m| m.permissions().mode() | 0o111)
        .unwrap_or(0o755);
    fs::set_permissions(staged.path(), fs::Permissions::from_mode(mode))
        .with_context(|| format!("设置新程序权限失败：{}", staged.path().display()))
        .map_err(UpgradeError::Internal)?;

    let backup_path = backup_existing(exe_path);

    replace_executable(staged.path(), exe_path, backup_path.as_deref())?;
    staged.disarm();

    if let Some(parent) = exe_path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }

    Ok(UpgradeOutcome {
        old_version: CURRENT_VERSION.to_string(),
        new_version,
        exe_path: exe_path.to_path_buf(),
        backup_path,
    })
}

/// Atomically replace `exe_path` with `staged`, retrying briefly on
/// `PermissionDenied` to survive transient host-side locks (e.g. Windows
/// Defender scanning a freshly written UPX binary on WSL `/mnt/*`), with a
/// two-step move-aside fallback before surfacing an actionable error.
fn replace_executable(
    staged: &Path,
    exe_path: &Path,
    backup_path: Option<&Path>,
) -> std::result::Result<(), UpgradeError> {
    const RETRY_DELAYS_MS: &[u64] = &[100, 200, 300, 500, 800];

    let mut last_err = match fs::rename(staged, exe_path) {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };

    if last_err.kind() == std::io::ErrorKind::PermissionDenied {
        for &ms in RETRY_DELAYS_MS {
            std::thread::sleep(Duration::from_millis(ms));
            match fs::rename(staged, exe_path) {
                Ok(()) => return Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => last_err = err,
                Err(err) => {
                    last_err = err;
                    break;
                }
            }
        }
    }

    // Two-step fallback for filesystems that disallow overwriting an open
    // target directly but permit renaming the target aside first.
    if last_err.kind() == std::io::ErrorKind::PermissionDenied {
        let mut aside_os = exe_path.as_os_str().to_os_string();
        aside_os.push(".old");
        let aside = PathBuf::from(aside_os);
        let _ = fs::remove_file(&aside);
        if fs::rename(exe_path, &aside).is_ok() {
            match fs::rename(staged, exe_path) {
                Ok(()) => {
                    if let Some(bak) = backup_path {
                        let _ = fs::remove_file(bak);
                        let _ = fs::rename(&aside, bak);
                    } else {
                        let _ = fs::remove_file(&aside);
                    }
                    return Ok(());
                }
                Err(err) => {
                    // Roll back immediately so the live binary stays in place.
                    let _ = fs::rename(&aside, exe_path);
                    last_err = err;
                }
            }
        }
    }

    if last_err.kind() == std::io::ErrorKind::PermissionDenied {
        let hint = if exe_path.starts_with("/mnt/") {
            "（WSL `/mnt/*` 盘若被 Windows \
             进程或安全软件占用会触发拒绝访问，请勿直接上传运行中的同一路径文件，或将程序部署到 \
             Linux 原生目录如 /home/sshweb/ 后重试）"
        } else {
            "（目标文件或目录权限不足，或文件正被占用）"
        };
        return Err(UpgradeError::NotWritable(format!(
            "替换程序文件 {} 失败：{last_err}{hint}",
            exe_path.display()
        )));
    }

    Err(UpgradeError::Internal(
        anyhow::Error::new(last_err).context(format!("替换程序文件 {} 失败", exe_path.display())),
    ))
}

/// Best-effort backup of `exe_path` to `<exe>.bak` before replacing it.
/// Prefers `hard_link` (instant, zero extra disk space, preserves the old inode
/// even while it is executing) and falls back to `fs::copy` on filesystems that
/// disallow hard links.
fn backup_existing(exe_path: &Path) -> Option<PathBuf> {
    let mut bak_os = exe_path.as_os_str().to_os_string();
    bak_os.push(".bak");
    let bak_path = PathBuf::from(bak_os);

    let _ = fs::remove_file(&bak_path);
    if fs::hard_link(exe_path, &bak_path).is_ok() {
        return Some(bak_path);
    }
    match fs::copy(exe_path, &bak_path) {
        Ok(_) => Some(bak_path),
        Err(err) => {
            tracing::warn!(?err, path = %bak_path.display(), "failed to back up current binary");
            None
        }
    }
}

/// Expected ELF `e_machine` constant for the architecture this binary was built
/// for.
fn expected_elf_machine() -> Option<u16> {
    match std::env::consts::ARCH {
        "x86_64" => Some(62),       // EM_X86_64
        "aarch64" => Some(183),     // EM_AARCH64
        "x86" => Some(3),           // EM_386
        "arm" => Some(40),          // EM_ARM
        "riscv64" => Some(243),     // EM_RISCV
        "loongarch64" => Some(258), // EM_LOONGARCH
        _ => None,
    }
}

/// Short human-readable label for the running architecture.
fn current_arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "ARM64",
        "x86" => "x86",
        "arm" => "ARM",
        "riscv64" => "RISC-V64",
        other => other,
    }
}

/// Human-readable label for an ELF `e_machine` value (used in mismatch errors).
fn elf_machine_name(machine: u16) -> &'static str {
    match machine {
        3 => "x86",
        40 => "ARM",
        62 => "x86_64",
        183 => "ARM64",
        243 => "RISC-V64",
        258 => "LoongArch64",
        _ => "未知架构",
    }
}

/// Validate the ELF header of `path` on disk.
fn validate_elf_file(path: &Path) -> std::result::Result<(), UpgradeError> {
    let mut file = File::open(path)
        .with_context(|| format!("读取临时文件失败：{}", path.display()))
        .map_err(UpgradeError::Internal)?;
    let mut header = [0u8; MIN_ELF_HEADER_BYTES];
    let mut read_total = 0;
    while read_total < header.len() {
        let n = file
            .read(&mut header[read_total..])
            .with_context(|| "读取 ELF 文件头失败")
            .map_err(UpgradeError::Internal)?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    validate_elf_header(&header[..read_total])
}

/// Pure ELF header verification: magic, class, endianness, executable type, and
/// CPU architecture.
fn validate_elf_header(header: &[u8]) -> std::result::Result<(), UpgradeError> {
    if header.len() < MIN_ELF_HEADER_BYTES || &header[0..4] != b"\x7fELF" {
        return Err(UpgradeError::InvalidBinary(
            "上传的文件不是有效的 Linux 可执行文件（ELF），请上传裸二进制 sshweb".into(),
        ));
    }

    let expected_class: u8 = if cfg!(target_pointer_width = "64") {
        2
    } else {
        1
    };
    if header[4] != expected_class {
        return Err(UpgradeError::InvalidBinary(
            "程序位数与当前运行环境不匹配（请检查 64 位 / 32 位构建）".into(),
        ));
    }

    let expected_data: u8 = if cfg!(target_endian = "little") { 1 } else { 2 };
    if header[5] != expected_data {
        return Err(UpgradeError::InvalidBinary(
            "程序字节序与当前运行环境不匹配".into(),
        ));
    }

    let read_u16 = |offset: usize| -> u16 {
        let pair = [header[offset], header[offset + 1]];
        if expected_data == 1 {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    };

    let e_type = read_u16(16);
    // ET_EXEC (2) or ET_DYN (3, PIE executable / static-pie).
    if e_type != 2 && e_type != 3 {
        return Err(UpgradeError::InvalidBinary(
            "上传的 ELF 文件不是可执行程序".into(),
        ));
    }

    let e_machine = read_u16(18);
    if let Some(expected) = expected_elf_machine() {
        if e_machine != expected {
            return Err(UpgradeError::InvalidBinary(format!(
                "架构不匹配：上传文件为 {}，当前运行环境为 {}",
                elf_machine_name(e_machine),
                current_arch_label()
            )));
        }
    }

    Ok(())
}

/// Execute `<candidate> version` in a minimal environment with a hard timeout
/// and parse the `sshweb <semver>` output.
fn smoke_test_binary(path: &Path) -> std::result::Result<String, UpgradeError> {
    let mut child = Command::new(path)
        .arg("version")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            UpgradeError::InvalidBinary(format!(
                "新程序无法在当前系统运行（可能缺少动态库或架构不兼容）：{err}"
            ))
        })?;

    let deadline = Instant::now() + SMOKE_TEST_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(UpgradeError::InvalidBinary(
                        "新程序校验超时，已中止升级".into(),
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(UpgradeError::Internal(err.into()));
            }
        }
    };

    let stdout = read_capped(child.stdout.take(), SMOKE_OUTPUT_CAP);
    let stderr = read_capped(child.stderr.take(), SMOKE_OUTPUT_CAP);

    if !status.success() {
        let detail = stderr.trim();
        let msg = if detail.is_empty() {
            format!("新程序运行校验失败（退出码 {:?}）", status.code())
        } else {
            let short: String = detail.chars().take(240).collect();
            format!("新程序无法在当前环境运行：{short}")
        };
        return Err(UpgradeError::InvalidBinary(msg));
    }

    parse_sshweb_version(&stdout).ok_or_else(|| {
        UpgradeError::InvalidBinary(
            "上传的程序不是有效的 sshweb 可执行文件（version 输出格式不符）".into(),
        )
    })
}

/// Read at most `cap` bytes from an optional child pipe into a UTF-8 string.
fn read_capped<R: Read>(pipe: Option<R>, cap: usize) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take(cap as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Parse `sshweb <semver>` from `sshweb version` stdout.
/// Accepts versions like `0.5.0`, `1.2.3-rc.1`, `0.6.0+meta`.
pub(crate) fn parse_sshweb_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?.trim();
    let ver = line.strip_prefix("sshweb ")?.trim();
    if ver.is_empty() || ver.len() > 64 {
        return None;
    }
    let core = ver.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let (a, b, c) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    if [a, b, c]
        .iter()
        .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    if !ver
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'))
    {
        return None;
    }
    Some(ver.to_string())
}

/// Filter original `argv` for an in-place `execv` restart: strips `-d` /
/// `--detach` and `--log <PATH>` / `--log=<PATH>` while keeping every other
/// flag and its value intact.
///
/// A process that originally started with `-d` is already detached from the
/// controlling terminal and already has stdout/stderr redirected to its log
/// file; re-passing `-d` on `execv` would fork again, change the PID, and
/// re-open `--log` needlessly. Stripping `-d` + `--log` lets the new image
/// inherit the exact same PID, session, and log file descriptors.
pub fn filter_restart_args(args: &[OsString]) -> Vec<OsString> {
    let mut out = Vec::with_capacity(args.len());
    let Some((first, rest)) = args.split_first() else {
        return out;
    };
    out.push(first.clone());

    let mut iter = rest.iter();
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else {
            out.push(arg.clone());
            continue;
        };
        if s == "-d" || s == "--detach" {
            continue;
        }
        if s == "--log" {
            // Drop its value too.
            let _ = iter.next();
            continue;
        }
        if s.starts_with("--log=") {
            continue;
        }
        // Options that take a following argument: copy both the flag and its
        // value verbatim so a value literally named `-d` or `--log` is never
        // mistaken for a flag.
        if matches!(
            s,
            "-p" | "--port"
                | "--listen"
                | "--shell"
                | "--config"
                | "--tls-cert"
                | "--tls-key"
                | "--session-ttl"
        ) {
            out.push(arg.clone());
            if let Some(val) = iter.next() {
                out.push(val.clone());
            }
            continue;
        }
        out.push(arg.clone());
    }
    out
}

/// Replace the current process image with `exe_path` using the filtered
/// original command-line arguments.
///
/// Must be called **after** the Tokio runtime has shut down (single-threaded
/// context in `main`), so all listening sockets and worker threads are gone.
/// Closes every file descriptor `>= 3` (leaving stdin/stdout/stderr intact)
/// before `execv` so no stray socket can hold the port open.
pub fn exec_restart(exe_path: &Path, backup_path: Option<&Path>) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let raw_args: Vec<OsString> = std::env::args_os().collect();
    let mut filtered = filter_restart_args(&raw_args);
    if filtered.is_empty() {
        filtered.push(exe_path.as_os_str().to_os_string());
    }

    let c_args: Vec<CString> = filtered
        .iter()
        .map(|a| CString::new(a.as_bytes()).context("invalid NUL in argv"))
        .collect::<Result<_>>()?;
    let c_exe = CString::new(exe_path.as_os_str().as_bytes()).context("invalid NUL in exe path")?;

    // Single-threaded here (tokio runtime has already exited), so updating the
    // process environment before `execv` is safe and lets the new image record
    // a dedicated "server restarted" startup entry.
    std::env::set_var(RESTARTED_FROM_ENV, CURRENT_VERSION);

    tracing::info!(
        pid = std::process::id(),
        version = CURRENT_VERSION,
        exe = %exe_path.display(),
        "executing new binary via execv"
    );
    let _ = std::io::Write::flush(&mut std::io::stderr());

    // Close every descriptor >= 3 (listeners, proxies, pipes) while keeping
    // stdin(0), stdout(1), stderr(2) so detached log output continues unbroken.
    unsafe {
        close_fds::close_open_fds(3, &[]);
    }

    let Err(err) = nix::unistd::execv(&c_exe, &c_args);
    std::env::remove_var(RESTARTED_FROM_ENV);
    tracing::error!(?err, path = %exe_path.display(), "execv new binary failed");

    // Best-effort rollback: if execv of the new binary failed and we still have
    // the backup, restore it and re-exec the previous version.
    if let Some(bak) = backup_path {
        if fs::rename(bak, exe_path).is_ok() {
            tracing::warn!("rolled back to previous binary, attempting restart");
            let _ = nix::unistd::execv(&c_exe, &c_args);
        }
    }

    bail!("execv {} 失败：{err}", exe_path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_elf_header_for_host() -> [u8; MIN_ELF_HEADER_BYTES] {
        let mut h = [0u8; MIN_ELF_HEADER_BYTES];
        h[0..4].copy_from_slice(b"\x7fELF");
        h[4] = if cfg!(target_pointer_width = "64") {
            2
        } else {
            1
        };
        h[5] = if cfg!(target_endian = "little") { 1 } else { 2 };
        let put_u16 = |buf: &mut [u8], off: usize, val: u16| {
            let b = if cfg!(target_endian = "little") {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            buf[off] = b[0];
            buf[off + 1] = b[1];
        };
        put_u16(&mut h, 16, 3); // ET_DYN (PIE)
        put_u16(&mut h, 18, expected_elf_machine().unwrap_or(62));
        h
    }

    #[test]
    fn elf_header_accepts_host_binary_and_rejects_bad_inputs() {
        let ok = valid_elf_header_for_host();
        assert!(validate_elf_header(&ok).is_ok());

        // Non-ELF (e.g. zip / text / truncated)
        assert!(validate_elf_header(b"PK\x03\x04not an elf").is_err());
        assert!(validate_elf_header(&ok[..16]).is_err());

        // Wrong architecture
        if let Some(expected) = expected_elf_machine() {
            let mut wrong_arch = ok;
            let other: u16 = if expected == 62 { 183 } else { 62 };
            let b = if cfg!(target_endian = "little") {
                other.to_le_bytes()
            } else {
                other.to_be_bytes()
            };
            wrong_arch[18] = b[0];
            wrong_arch[19] = b[1];
            let err = validate_elf_header(&wrong_arch).unwrap_err().to_string();
            assert!(err.contains("架构不匹配"), "got: {err}");
        }

        // Non-executable ELF (ET_REL = 1)
        let mut rel = ok;
        rel[16] = 1;
        rel[17] = 0;
        assert!(validate_elf_header(&rel).is_err());
    }

    #[test]
    fn parse_version_validates_sshweb_banner() {
        assert_eq!(parse_sshweb_version("sshweb 0.5.0\n"), Some("0.5.0".into()));
        assert_eq!(
            parse_sshweb_version("sshweb 1.2.3-rc.1\r\n"),
            Some("1.2.3-rc.1".into())
        );
        assert_eq!(parse_sshweb_version("sshweb-server 0.5.0\n"), None);
        assert_eq!(parse_sshweb_version("GNU coreutils 9.1\n"), None);
        assert_eq!(parse_sshweb_version("sshweb notaversion\n"), None);
        assert_eq!(parse_sshweb_version(""), None);
    }

    #[test]
    fn filter_restart_args_strips_detach_and_log_only() {
        let to_os =
            |slice: &[&str]| -> Vec<OsString> { slice.iter().map(OsString::from).collect() };

        assert_eq!(
            filter_restart_args(&to_os(&[
                "./sshweb",
                "-d",
                "--log",
                "/tmp/sshweb.log",
                "-p",
                "40009",
                "--shell",
                "/bin/bash",
            ])),
            to_os(&["./sshweb", "-p", "40009", "--shell", "/bin/bash"])
        );

        assert_eq!(
            filter_restart_args(&to_os(&[
                "./sshweb",
                "--detach",
                "--log=/var/log/a.log",
                "--listen",
                "0.0.0.0",
            ])),
            to_os(&["./sshweb", "--listen", "0.0.0.0"])
        );

        // Option values that happen to look like `-d` or `--log` stay intact.
        assert_eq!(
            filter_restart_args(&to_os(&["./sshweb", "--config", "-d", "-d"])),
            to_os(&["./sshweb", "--config", "-d"])
        );
    }

    #[test]
    fn invalid_staged_binary_is_rejected_and_cleaned_up() {
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "sshweb-upgrade-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake_exe = dir.join("sshweb");
        fs::write(&fake_exe, b"original-binary").unwrap();

        let (mut file, guard) = create_staging_file(&fake_exe).unwrap();
        let staged_path = guard.path().to_path_buf();
        file.write_all(b"not an elf binary").unwrap();
        drop(file);

        let err = verify_and_install(&fake_exe, guard).unwrap_err();
        assert!(matches!(err, UpgradeError::InvalidBinary(_)));
        assert!(!staged_path.exists(), "staging temp file must be removed");
        assert_eq!(
            fs::read(&fake_exe).unwrap(),
            b"original-binary",
            "existing binary must remain untouched on validation failure"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
