//! SSH connection establishment with support for proxy, jump hosts, and
//! preferred MAC algorithms.

use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use bytes::Bytes;
use parking_lot::Mutex;
use russh::client;
use russh::keys::ssh_key;
use russh::ChannelMsg;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::config::ConfigStore;
use crate::web::protocol::{JumpHost, ProxyConfig, ServerConfig};

/// Upper bound on establishing an SSH connection (transport + auth).
///
/// Enforced **inside [`connect`]**, so every path that establishes a
/// connection — the terminal shell, the SFTP pool, the SOCKS5 tunnel, the
/// connection test and the key installer — shares one deadline. Without it, a
/// stalled proxy / jump tunnel / half-dead sshd hangs the caller forever
/// (`russh`'s connect has no timeout of its own): a terminal task never
/// finishes, the frontend shows "连接中" indefinitely and the session can never
/// be reclaimed.
///
/// The SFTP pool and the proxy registry additionally wrap the call in their
/// own timeout of the same length. That outer deadline is created (and thus
/// expires) marginally earlier, so those paths still report their own
/// message; nesting the same bound is otherwise harmless.
pub const SSH_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// Bidirectional byte stream trait (proxy/tunnel/direct connection).
pub(crate) trait ByteStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> ByteStream for T {}

/// SSH client handler with optional host-key verification (TOFU, 安全审查 H2).
///
/// When `expected` is `Some` (a fingerprint recorded from a previous
/// connection to this target) the presented key must match it; when `None`
/// (first connect) any key is accepted and the actual key is captured into
/// `seen` so the caller can record it after a successful authentication.
#[derive(Clone)]
pub struct SshHandler {
    expected: Option<String>,
    seen: Arc<Mutex<Option<String>>>,
    /// Active `-R` remote-to-local port forward targets keyed by bound remote
    /// port: `remote_port -> (local_host, local_port)`. Empty on normal SSH
    /// connections.
    remote_forwards: Arc<Mutex<std::collections::HashMap<u32, (String, u16)>>>,
}

impl SshHandler {
    fn new(
        expected: Option<String>,
        remote_forwards: Arc<Mutex<std::collections::HashMap<u32, (String, u16)>>>,
    ) -> (Self, Arc<Mutex<Option<String>>>) {
        let seen = Arc::new(Mutex::new(None));
        (
            Self {
                expected,
                seen: Arc::clone(&seen),
                remote_forwards,
            },
            seen,
        )
    }

    fn fingerprint(key: &ssh_key::PublicKey) -> String {
        key.fingerprint(ssh_key::HashAlg::Sha256).to_string()
    }
}

/// The target presented a host key that does not match the fingerprint recorded
/// on a previous connection (TOFU, 安全审查 H2 / 已知坑 67).
///
/// Almost always a reinstalled or replaced server: `/etc/ssh/ssh_host_*` are
/// regenerated, so every fingerprint changes at once. Without an explicit way
/// to re-trust, such a target stays unreachable forever — hence the two
/// fingerprints travel with the error so the UI can show them and offer to
/// re-trust (已知坑 80).
#[derive(Debug, Clone)]
pub struct HostKeyChanged {
    /// `user@host:port` — the key this fingerprint is stored under.
    pub target: String,
    /// Fingerprint recorded on the first successful connection.
    pub expected: String,
    /// Fingerprint the server presented this time.
    pub actual: String,
}

impl std::fmt::Display for HostKeyChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} 的 SSH 主机密钥已变更：此前记录 {}，本次为 \
             {}。若该服务器重装过系统或更换过主机密钥，请确认后重新信任。",
            self.target, self.expected, self.actual
        )
    }
}

impl std::error::Error for HostKeyChanged {}

/// Why a `client::connect*` call failed, as far as the host-key check is
/// concerned.
///
/// `check_server_key` returning `false` is the **only** reason russh aborts
/// with its opaque `UnknownKey` ("Unknown server key"), and russh reports it
/// through the handler's own error type (`H::Error` — sshweb's
/// `anyhow::Error`), so the original variant is not reliably downcastable here.
/// Comparing the fingerprint the handler actually saw against the one we
/// expected is both version-proof and more informative: it names the two keys
/// instead of saying "unknown".
fn connect_error(
    err: anyhow::Error,
    target: &str,
    expected: Option<&String>,
    seen: &Mutex<Option<String>>,
) -> anyhow::Error {
    if let Some(expected) = expected {
        if let Some(actual) = seen.lock().clone() {
            if &actual != expected {
                return anyhow::Error::new(HostKeyChanged {
                    target: target.to_string(),
                    expected: expected.clone(),
                    actual,
                });
            }
        }
    }
    err
}

impl client::Handler for SshHandler {
    type Error = anyhow::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fp = Self::fingerprint(&key.public_key());
        *self.seen.lock() = Some(fp.clone());
        Ok(match &self.expected {
            Some(expected) => expected == &fp,
            None => true, // first connect: accept, caller records after auth
        })
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let target = self.remote_forwards.lock().get(&connected_port).cloned();
        let Some((local_host, local_port)) = target else {
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let Ok(mut tcp) =
                tokio::net::TcpStream::connect((local_host.as_str(), local_port)).await
            else {
                let _ = channel.close().await;
                return;
            };
            let _ = tcp.set_nodelay(true);
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
        });
        Ok(())
    }
}

/// Log that a requested MAC algorithm is not supported by this build.
fn warn_unsupported_mac(name: &str) {
    tracing::warn!(mac = %name, "MAC algorithm not supported by this build");
}

/// Map a user-facing MAC alias to russh's `mac::Name`, or `None` if
/// unsupported. The terminal (plain russh) and the SFTP pool
/// (openssh-sftp-client over a russh channel) both authenticate through
/// `crate::ssh::connect`, so this is the single decision point for which MAC
/// algorithms are negotiated.
fn mac_alias(alias: &str) -> Option<russh::mac::Name> {
    use russh::mac;
    match alias {
        "hmac-sha2-512-etm" => Some(mac::HMAC_SHA512_ETM),
        "hmac-sha2-256-etm" => Some(mac::HMAC_SHA256_ETM),
        "hmac-sha2-512" => Some(mac::HMAC_SHA512),
        "hmac-sha2-256" => Some(mac::HMAC_SHA256),
        "hmac-sha1" => Some(mac::HMAC_SHA1),
        _ => None,
    }
}

/// Iterate the server's requested MAC algorithms, keeping only the ones this
/// build supports (warning about the skipped ones), as russh `mac::Name`s.
fn supported_macs(server: &ServerConfig) -> impl Iterator<Item = russh::mac::Name> + '_ {
    server.macs.iter().filter_map(|name| match mac_alias(name) {
        Some(n) => Some(n),
        None => {
            warn_unsupported_mac(name);
            None
        }
    })
}

/// Build the russh client config, applying preferred MAC algorithms.
fn make_config(server: &ServerConfig) -> client::Config {
    let mut config = client::Config::default();
    let names: Vec<russh::mac::Name> = supported_macs(server).collect();
    if !names.is_empty() {
        tracing::debug!(macs = ?names.iter().map(|n| n.as_ref()).collect::<Vec<_>>(), "setting preferred MACs");
        config.preferred.mac = std::borrow::Cow::Owned(names);
    }
    // Widen the SSH channel receive window and packet queue above russh's
    // 2 MiB / 100-packet defaults so the remote `sftp-server` can keep
    // streaming 4 MiB sliding-window reads without stalling on `WINDOW_ADJUST`.
    config.window_size = 8 * 1024 * 1024;
    config.channel_buffer_size = 512;
    // Keep long-lived connections (terminals, big SFTP copies) alive across
    // NAT/idle gaps: send an SSH keepalive if nothing arrives, and drop the
    // connection after a few unanswered ones so a dead tunnel is detected
    // promptly instead of hanging mid-transfer.
    config.keepalive_interval = Some(std::time::Duration::from_secs(30));
    config.keepalive_max = 3;
    config
}

/// Whether the target needs a custom transport (HTTP/SOCKS5 proxy or SSH jump
/// hosts) rather than a plain TCP connection.
///
/// This is the **single decision point** for the transport: it picks the arm of
/// [`connect_inner`] and is also the precondition [`connect_stream`]
/// `debug_assert`s. Every connection — terminal, SFTP pool, SOCKS5 tunnel,
/// connection test, key installer — goes through [`connect`], so the two paths
/// can never drift on this decision. Do not re-derive `proxy.is_some() ||
/// !hosts.is_empty()` at a call site.
pub fn uses_custom_transport(server: &ServerConfig) -> bool {
    server.proxy.is_some() || !server.hosts.is_empty()
}

/// When `host_keys` is provided the target's SSH host key is verified against
/// the stored fingerprint (TOFU, 安全审查 H2): the first successful connection
/// records the key, later connections reject a mismatched key.
///
/// The whole establishment — transport (TCP / proxy / jump chain) **and**
/// authentication — is bounded by [`SSH_CONNECT_TIMEOUT`]. Only the deadline is
/// new here: a failure raised by the connection itself (including the
/// [`HostKeyChanged`] mismatch, which callers downcast to offer "重新信任";
/// 已知坑 80) is returned exactly as before, never wrapped into the timeout
/// error.
pub async fn connect(
    server: &ServerConfig,
    host_keys: Option<&ConfigStore>,
) -> Result<client::Handle<SshHandler>> {
    connect_with_forwards(
        server,
        host_keys,
        Arc::new(Mutex::new(std::collections::HashMap::new())),
    )
    .await
}

/// Same as [`connect`], attaching a shared remote-to-local (`-R`) forward table
/// to the [`SshHandler`] so incoming `forwarded-tcpip` channels are bridged.
pub async fn connect_with_forwards(
    server: &ServerConfig,
    host_keys: Option<&ConfigStore>,
    remote_forwards: Arc<Mutex<std::collections::HashMap<u32, (String, u16)>>>,
) -> Result<client::Handle<SshHandler>> {
    with_connect_timeout(connect_inner(server, host_keys, remote_forwards)).await
}

/// Captured result of running a single bounded command over an SSH exec
/// channel.
#[derive(Debug, Clone)]
pub struct ExecOutput {
    /// Exit status code (None if the remote closed without sending
    /// `exit-status`).
    pub exit_code: Option<u32>,
    /// Captured stdout (UTF-8 lossy, capped at `max_bytes`).
    pub stdout: String,
    /// Captured stderr (UTF-8 lossy, capped at `max_bytes`).
    pub stderr: String,
    /// True if either stream hit `max_bytes`.
    pub truncated: bool,
}

/// Raw byte output of a short-lived SSH `exec` command with optional stdin.
#[derive(Debug, Default)]
pub struct RawExecOutput {
    pub exit_code: Option<u32>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub truncated: bool,
}

/// Execute `command` on an existing SSH `handle`, optionally writing `stdin`
/// bytes before sending EOF, and capturing raw `stdout` bytes up to
/// `max_bytes`.
pub async fn exec_capture_raw(
    handle: &client::Handle<SshHandler>,
    command: &str,
    stdin: Option<&[u8]>,
    max_bytes: usize,
    timeout: std::time::Duration,
) -> Result<RawExecOutput> {
    tokio::time::timeout(timeout, async {
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| anyhow!("打开 exec 通道失败: {e}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| anyhow!("执行命令失败: {e}"))?;
        if let Some(input) = stdin {
            for chunk in input.chunks(32 * 1024) {
                channel
                    .data(chunk)
                    .await
                    .map_err(|e| anyhow!("写入命令输入失败: {e}"))?;
            }
            channel
                .eof()
                .await
                .map_err(|e| anyhow!("结束命令输入失败: {e}"))?;
        }
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;
        let mut truncated = false;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if stdout.len() < max_bytes {
                        let take = (max_bytes - stdout.len()).min(data.len());
                        stdout.extend_from_slice(&data[..take]);
                        if take < data.len() {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                ChannelMsg::ExtendedData { data, ext } if ext == 1 => {
                    if stderr.len() < 64 * 1024 {
                        let take = (64 * 1024 - stderr.len()).min(data.len());
                        stderr.extend_from_slice(&data[..take]);
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = Some(exit_status);
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(RawExecOutput {
            exit_code,
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            truncated,
        })
    })
    .await
    .map_err(|_| anyhow!("命令执行超时（{}s）", timeout.as_secs()))?
}

/// Execute `command` on an existing SSH `handle` with hard wall-clock and
/// output byte limits (known pit 124).
pub async fn exec_capture(
    handle: &client::Handle<SshHandler>,
    command: &str,
    max_bytes: usize,
    timeout: std::time::Duration,
) -> Result<ExecOutput> {
    tokio::time::timeout(timeout, async {
        let mut channel = handle
            .channel_open_session()
            .await
            .map_err(|e| anyhow!("打开 exec 通道失败: {e}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| anyhow!("执行命令失败: {e}"))?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code = None;
        let mut truncated = false;
        while let Some(msg) = channel.wait().await {
            match msg {
                ChannelMsg::Data { data } => {
                    if stdout.len() < max_bytes {
                        let take = (max_bytes - stdout.len()).min(data.len());
                        stdout.extend_from_slice(&data[..take]);
                        if take < data.len() {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                ChannelMsg::ExtendedData { data, ext } if ext == 1 => {
                    if stderr.len() < max_bytes {
                        let take = (max_bytes - stderr.len()).min(data.len());
                        stderr.extend_from_slice(&data[..take]);
                        if take < data.len() {
                            truncated = true;
                        }
                    } else {
                        truncated = true;
                    }
                }
                ChannelMsg::ExitStatus { exit_status } => {
                    exit_code = Some(exit_status);
                }
                ChannelMsg::Eof | ChannelMsg::Close => break,
                _ => {}
            }
        }
        Ok(ExecOutput {
            exit_code,
            stdout: String::from_utf8_lossy(&stdout).into_owned(),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            truncated,
        })
    })
    .await
    .map_err(|_| anyhow!("命令执行超时（{}s）", timeout.as_secs()))?
}

/// Detected OS family of a remote SSH target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteOs {
    Linux,
    Darwin,
    Windows,
    Other,
}

/// Encode a PowerShell script as UTF-16LE Base64 for `-EncodedCommand` so it
/// executes identically under `cmd.exe`, `powershell.exe`, and `pwsh.exe`
/// without any shell-quoting issues.
pub(crate) fn ps_encoded_cmd(script: &str) -> String {
    use base64::Engine as _;
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let b64 = base64::engine::general_purpose::STANDARD.encode(utf16);
    format!("powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -EncodedCommand {b64}")
}

/// Probe the remote SSH target's OS family using a fast `uname -s` first,
/// falling back to `cmd /c echo %OS%` only when `uname` is unavailable (native
/// Windows OpenSSH with `cmd.exe` or PowerShell default shell).
pub(crate) async fn detect_remote_os(handle: &client::Handle<SshHandler>) -> RemoteOs {
    let timeout = std::time::Duration::from_secs(4);
    if let Ok(out) = exec_capture(handle, "uname -s", 512, timeout).await {
        let s = out.stdout.trim().to_ascii_lowercase();
        if s.starts_with("linux") {
            return RemoteOs::Linux;
        }
        if s.starts_with("darwin") {
            return RemoteOs::Darwin;
        }
        if s.contains("mingw")
            || s.contains("msys")
            || s.contains("cygwin")
            || s.contains("windows")
        {
            return RemoteOs::Windows;
        }
        if out.exit_code == Some(0) && !s.is_empty() {
            return RemoteOs::Other;
        }
    }
    if let Ok(out) = exec_capture(handle, "cmd /c echo %OS%", 256, timeout).await {
        if out.stdout.to_ascii_lowercase().contains("windows_nt") {
            return RemoteOs::Windows;
        }
    }
    RemoteOs::Other
}

/// Cached variant of [`detect_remote_os`] keyed by target (`user@host:port`).
///
/// A host's OS family never changes while running; caching avoids repeating
/// `uname -s` (+ `cmd /c echo %OS%` on Windows) on every monitor / container /
/// connection refresh.
pub(crate) async fn detect_remote_os_cached(
    key: &str,
    handle: &client::Handle<SshHandler>,
) -> RemoteOs {
    use std::sync::OnceLock;
    static CACHE: OnceLock<dashmap::DashMap<String, RemoteOs>> = OnceLock::new();
    let cache = CACHE.get_or_init(dashmap::DashMap::new);
    if let Some(os) = cache.get(key) {
        return *os;
    }
    let started = std::time::Instant::now();
    let os = detect_remote_os(handle).await;
    tracing::debug!(
        target_key = %key,
        ?os,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "detect_remote_os"
    );
    cache.insert(key.to_string(), os);
    os
}

/// Strip optional IPv6 brackets and surrounding whitespace before DNS/TCP
/// resolution (e.g. `"[::1]"` → `"::1"`).
pub(crate) fn normalize_host(host: &str) -> &str {
    let trimmed = host.trim();
    trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed)
}

/// Connect TCP to `(host, port)` with staggered Happy-Eyeballs-style fallback
/// across resolved IPv6/IPv4 addresses so a blackholed AAAA or A record does
/// not stall the entire connection until [`SSH_CONNECT_TIMEOUT`].
pub(crate) async fn connect_tcp_fast(host: &str, port: u16) -> Result<tokio::net::TcpStream> {
    let bare = normalize_host(host);
    let addrs: Vec<std::net::SocketAddr> = if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        vec![std::net::SocketAddr::new(ip, port)]
    } else {
        tokio::net::lookup_host((bare, port))
            .await
            .with_context(|| format!("DNS resolve failed for {bare}:{port}"))?
            .collect()
    };
    if addrs.is_empty() {
        bail!("DNS resolve returned no addresses for {bare}:{port}");
    }
    if addrs.len() == 1 {
        let stream = tokio::net::TcpStream::connect(addrs[0])
            .await
            .with_context(|| format!("TCP connect to {} failed", addrs[0]))?;
        let _ = stream.set_nodelay(true);
        return Ok(stream);
    }

    // Interleave IPv6 and IPv4 so neither family monopolizes the head.
    let (mut v6, mut v4): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6());
    let mut ordered = Vec::with_capacity(v6.len() + v4.len());
    let (mut i6, mut i4) = (v6.drain(..), v4.drain(..));
    loop {
        match (i6.next(), i4.next()) {
            (Some(a), Some(b)) => {
                ordered.push(a);
                ordered.push(b);
            }
            (Some(a), None) => ordered.push(a),
            (None, Some(b)) => ordered.push(b),
            (None, None) => break,
        }
    }

    let mut set = tokio::task::JoinSet::new();
    let mut iter = ordered.into_iter();
    let mut last_err: Option<anyhow::Error> = None;
    let stagger = tokio::time::sleep(std::time::Duration::from_millis(250));
    tokio::pin!(stagger);
    let mut next_ready = true;

    loop {
        if next_ready {
            if let Some(addr) = iter.next() {
                set.spawn(async move {
                    let s = tokio::net::TcpStream::connect(addr)
                        .await
                        .map_err(|e| anyhow!("TCP connect to {addr} failed: {e}"))?;
                    let _ = s.set_nodelay(true);
                    Ok::<_, anyhow::Error>(s)
                });
                stagger
                    .as_mut()
                    .reset(tokio::time::Instant::now() + std::time::Duration::from_millis(250));
                next_ready = false;
            }
        }
        if set.is_empty() {
            return Err(last_err.unwrap_or_else(|| anyhow!("TCP connect to {bare}:{port} failed")));
        }
        tokio::select! {
            res = set.join_next() => {
                match res {
                    Some(Ok(Ok(stream))) => {
                        set.abort_all();
                        return Ok(stream);
                    }
                    Some(Ok(Err(err))) => {
                        last_err = Some(err);
                        next_ready = true;
                    }
                    Some(Err(err)) => {
                        last_err = Some(anyhow!("TCP connect task failed: {err}"));
                        next_ready = true;
                    }
                    None => {}
                }
            }
            _ = &mut stagger, if iter.len() > 0 => {
                next_ready = true;
            }
        }
    }
}

/// Apply [`SSH_CONNECT_TIMEOUT`] to the establishment future.
///
/// On expiry the future is dropped (closing whatever transport was half-open)
/// and a clear Chinese error is returned. A future that *fails* is passed
/// through untouched — the error value (including [`HostKeyChanged`]) is not
/// wrapped, so callers can keep downcasting it (已知坑 80).
async fn with_connect_timeout<F, T>(fut: F) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    match tokio::time::timeout(SSH_CONNECT_TIMEOUT, fut).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!(
            "SSH 连接超时（{}s）",
            SSH_CONNECT_TIMEOUT.as_secs()
        )),
    }
}

/// Establish and authenticate one SSH connection; the bounded part of
/// [`connect`]. Never called directly — it must run under the shared deadline
/// or a stalled tunnel hangs the caller forever.
async fn connect_inner(
    server: &ServerConfig,
    host_keys: Option<&ConfigStore>,
    remote_forwards: Arc<Mutex<std::collections::HashMap<u32, (String, u16)>>>,
) -> Result<client::Handle<SshHandler>> {
    let config = Arc::new(make_config(server));
    let target = server.target_key();
    let expected = host_keys.and_then(|c| c.host_key_for(&target));
    let (handler, seen) = SshHandler::new(expected.clone(), remote_forwards);
    tracing::debug!(
        proxy = server.proxy.is_some(),
        jumps = server.hosts.len(),
        "establishing ssh connection"
    );

    // Two transports, chosen once, here:
    //
    // * no proxy and no jump host → russh's built-in `client::connect`. It
    //   resolves the address and produces the error text users/logs have seen
    //   since day one, so a plain target keeps byte-for-byte the same failure
    //   messages.
    // * proxy or jump chain → [`connect_stream`] builds the stream and russh
    //   handshakes over it.
    //
    // The alternative (routing *everything* through `connect_stream`) would
    // have meant re-deriving the address/error behaviour of `client::connect`
    // by hand for no benefit; keeping the direct branch here is also what makes
    // `connect_stream` provably custom-transport-only. Do not add a
    // direct-connect fallback back into `connect_stream`: it is unreachable
    // from this call site and only makes the transport list look longer than
    // it is.
    let mut handle = if uses_custom_transport(server) {
        // Proxy / jump: handshake over a custom stream.
        let stream = connect_stream(server).await?;
        client::connect_stream(config, stream, handler)
            .await
            .map_err(|e| {
                connect_error(
                    anyhow!("SSH connect failed: {e}"),
                    &target,
                    expected.as_ref(),
                    &seen,
                )
            })?
    } else {
        // Plain direct connection: normalize optional IPv6 brackets and race
        // dual-stack DNS addresses with staggered fallback.
        let stream = connect_tcp_fast(&server.host, server.port).await?;
        client::connect_stream(config, stream, handler)
            .await
            .map_err(|e| {
                connect_error(
                    anyhow!("SSH connect failed: {e}"),
                    &target,
                    expected.as_ref(),
                    &seen,
                )
            })?
    };

    // Authenticate to the target host with the shared credential decision
    // (key-mode when `resolve_auth` populated the private key, else password).
    authenticate(
        &mut handle,
        &server.username,
        &AuthCredential::resolve(server.private_key.as_deref(), &server.password),
        "SSH",
    )
    .await?;

    // Record the host key on the first successful connection (TOFU).
    if expected.is_none() {
        if let Some(fp) = seen.lock().clone() {
            if let Some(c) = host_keys {
                c.record_host_key(&target, fp);
            }
        }
    }

    Ok(handle)
}

/// The credential used to authenticate an SSH connection: a resolved private
/// key (key-mode) or the configured password.
///
/// [`Self::resolve`] is the **single decision point** between key and password
/// auth, shared by the terminal shell path (`ssh.rs`) and the SFTP pool
/// (`sftp/pool.rs`). `resolve_auth` (config.rs) guarantees a key-mode server
/// has its private key populated by the time either path runs, so this choice
/// can never silently fall back to a password (已知坑 36).
pub enum AuthCredential {
    /// OpenSSH PEM private key (public-key authentication).
    Key(String),
    /// Password authentication.
    Password(String),
}

impl AuthCredential {
    /// Choose key-mode when a resolved private key is present, else password.
    /// Do not re-implement this `match` in the connection paths.
    pub fn resolve(private_key: Option<&str>, password: &str) -> Self {
        match private_key {
            Some(pem) => AuthCredential::Key(pem.to_string()),
            None => AuthCredential::Password(password.to_string()),
        }
    }
}

/// Authenticate a connected SSH handle with the resolved credential.
/// `context` names the hop in error messages ("SSH" for the target host,
/// "jump" for jump hosts).
async fn authenticate(
    handle: &mut client::Handle<SshHandler>,
    username: &str,
    credential: &AuthCredential,
    context: &str,
) -> Result<()> {
    match credential {
        AuthCredential::Key(pem) => {
            let key = ssh_key::PrivateKey::from_openssh(pem.as_bytes())
                .map_err(|e| anyhow!("invalid saved SSH private key: {e}"))?;
            let hash = handle
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten();
            let auth = handle
                .authenticate_publickey(
                    username,
                    russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
                .map_err(|e| anyhow!("{context} authentication failed: {e}"))?;
            if !auth.success() {
                bail!("{context} key authentication rejected for user {username}");
            }
        }
        AuthCredential::Password(password) => {
            let auth = handle
                .authenticate_password(username, password)
                .await
                .map_err(|e| anyhow!("{context} authentication failed: {e}"))?;
            if !auth.success() {
                bail!("{context} authentication rejected for user {username}");
            }
        }
    }
    Ok(())
}

/// Open the transport for a target that needs a proxy or a jump chain.
///
/// **Only valid when [`uses_custom_transport`] is true.** A plain target is
/// connected by russh's own `client::connect` in [`connect_inner`]: it resolves
/// the address, honours the client config and reports failures in russh's
/// wording, which is exactly the behaviour the direct path has always had.
///
/// There is deliberately **no direct-connect fallback** at the end of this
/// function. There used to be one, but it could never run: the only caller
/// reaches this helper from the `uses_custom_transport(server)` arm of
/// [`connect_inner`], and that predicate is `proxy.is_some() ||
/// !hosts.is_empty()` — so one of the two branches below always returns.
/// Keeping a `TcpStream::connect` tail there meant a future reader had to prove
/// unreachability before trusting the transport list; now the last statement is
/// a real call and the `debug_assert` states the precondition.
async fn connect_stream(server: &ServerConfig) -> Result<Box<dyn ByteStream>> {
    debug_assert!(
        uses_custom_transport(server),
        "connect_stream is only for proxy / jump hosts; a plain target goes through russh's \
         client::connect (see connect_inner)"
    );

    // Proxy first (applies to the outermost hop to the target).
    if let Some(proxy) = &server.proxy {
        return connect_via_proxy(proxy, &server.host, server.port).await;
    }

    // Jump hosts: connect through each in order. `uses_custom_transport` has
    // already ruled out an empty chain (that case is a plain direct target).
    connect_via_jumps(server, &server.hosts).await
}

/// Connect through a chain of SSH jump hosts to the target.
async fn connect_via_jumps(
    server: &ServerConfig,
    hosts: &[JumpHost],
) -> Result<Box<dyn ByteStream>> {
    if hosts.is_empty() {
        bail!("empty jump host chain");
    }

    let mut transport: Option<Box<dyn ByteStream>> = None;
    for (i, hop) in hosts.iter().enumerate() {
        let handle = ssh_connect_host(hop, transport).await?;
        let (next_host, next_port) = match hosts.get(i + 1) {
            Some(next) => (next.host.as_str(), next.port),
            None => (server.host.as_str(), server.port),
        };
        transport = Some(Box::new(open_target(&handle, next_host, next_port).await?));
    }

    transport.ok_or_else(|| anyhow!("empty jump host chain"))
}

async fn ssh_connect_host(
    host: &JumpHost,
    transport: Option<Box<dyn ByteStream>>,
) -> Result<client::Handle<SshHandler>> {
    let config = Arc::new(client::Config::default());
    let (handler, _seen) =
        SshHandler::new(None, Arc::new(Mutex::new(std::collections::HashMap::new())));
    let mut handle = match transport {
        Some(stream) => client::connect_stream(config, stream, handler)
            .await
            .map_err(|e| anyhow!("jump SSH connect failed: {e}"))?,
        None => {
            let stream = connect_tcp_fast(&host.host, host.port)
                .await
                .map_err(|e| anyhow!("jump TCP connect to {} failed: {e}", host.host))?;
            client::connect_stream(config, stream, handler)
                .await
                .map_err(|e| anyhow!("jump SSH connect to {} failed: {e}", host.host))?
        }
    };
    authenticate(
        &mut handle,
        &host.username,
        &AuthCredential::resolve(host.private_key.as_deref(), &host.password),
        "jump",
    )
    .await?;
    Ok(handle)
}

/// Open a direct-tcpip channel to the target through an SSH handle. Shared by
/// the jump-host chain (`connect_via_jumps`) and the SOCKS5 tunnel proxy
/// (`proxy.rs`) — both forward a local byte stream over the SSH connection.
pub(crate) async fn open_target(
    handle: &client::Handle<SshHandler>,
    host: &str,
    port: u16,
) -> Result<impl AsyncRead + AsyncWrite + Send + Unpin> {
    let channel = handle
        .channel_open_direct_tcpip(host, u32::from(port), "localhost", 0)
        .await
        .context("failed to open direct-tcpip channel")?;
    Ok(channel.into_stream())
}

/// Connect to `host:port` through an HTTP or SOCKS5 proxy.
async fn connect_via_proxy(
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
) -> Result<Box<dyn ByteStream>> {
    let stream = connect_tcp_fast(&proxy.host, proxy.port)
        .await
        .with_context(|| format!("proxy connect to {}:{} failed", proxy.host, proxy.port))?;
    match proxy.kind.as_str() {
        "http" => http_connect(stream, proxy, host, port).await,
        "socks5" => socks5_connect(stream, proxy, host, port).await,
        other => bail!("unsupported proxy kind: {other}"),
    }
}

/// HTTP CONNECT tunneling through a proxy.
async fn http_connect(
    mut stream: tokio::net::TcpStream,
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
) -> Result<Box<dyn ByteStream>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_ascii_control() || c.is_ascii_whitespace())
    {
        bail!("invalid target host for HTTP proxy CONNECT");
    }
    let target = format!("{host}:{port}");
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !proxy.username.is_empty() {
        use base64::prelude::{Engine as _, BASE64_STANDARD};
        let token = BASE64_STANDARD.encode(format!("{}:{}", proxy.username, proxy.password));
        request.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    request.push_str("\r\n");

    stream.write_all(request.as_bytes()).await?;
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let response = String::from_utf8_lossy(&buf[..n]);
    let mut lines = response.lines();
    let status = lines.next().unwrap_or("");
    if !status.contains(" 200 ") {
        bail!("HTTP proxy CONNECT failed: {status}");
    }
    Ok(Box::new(stream))
}

/// SOCKS5 handshake through a proxy.
async fn socks5_connect(
    mut stream: tokio::net::TcpStream,
    proxy: &ProxyConfig,
    host: &str,
    port: u16,
) -> Result<Box<dyn ByteStream>> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Greeting: version 5, NMETHODS = 1, method 0x00 (no auth) or 0x02
    // (user/pass).
    let has_auth = !proxy.username.is_empty();
    stream
        .write_all(&[0x05, 1, if has_auth { 0x02 } else { 0x00 }])
        .await?;
    let mut resp = [0u8; 2];
    stream.read_exact(&mut resp).await?;
    if resp[0] != 0x05 {
        bail!("SOCKS5 unsupported version");
    }
    if has_auth {
        if resp[1] == 0x02 {
            let user = proxy.username.as_bytes();
            let pass = proxy.password.as_bytes();
            if user.len() > u8::MAX as usize || pass.len() > u8::MAX as usize {
                bail!("SOCKS5 credentials exceed 255 bytes");
            }
            let mut auth = vec![0x01, user.len() as u8];
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream.write_all(&auth).await?;
            let mut auth_resp = [0u8; 2];
            stream.read_exact(&mut auth_resp).await?;
            if auth_resp[1] != 0x00 {
                bail!("SOCKS5 authentication failed");
            }
        } else {
            bail!("SOCKS5 proxy requires no-auth only");
        }
    } else if resp[1] != 0x00 {
        bail!("SOCKS5 no acceptable auth method");
    }

    // Connect request: version 5, CONNECT (1), reserved (0), ATYP + address +
    // port.
    let mut req = vec![0x05, 0x01, 0x00];
    if host.contains(':') {
        // IPv6
        let ip: std::net::Ipv6Addr = host.parse().map_err(|_| anyhow!("invalid IPv6 host"))?;
        req.push(0x04);
        req.extend_from_slice(&ip.octets());
    } else if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip.octets());
    } else {
        if host.len() > u8::MAX as usize {
            bail!("SOCKS5 target hostname exceeds 255 bytes");
        }
        req.push(0x03);
        req.push(host.len() as u8);
        req.extend_from_slice(host.as_bytes());
    }
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;

    // Read the reply (variable length).
    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0x00 {
        bail!("SOCKS5 connect failed, status {}", reply[1]);
    }
    // Skip address + port (varies by ATYP).
    let atyp = reply[3];
    let addr_len = match atyp {
        0x01 => 4,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize
        }
        0x04 => 16,
        _ => bail!("SOCKS5 unknown address type"),
    };
    let mut skip = vec![0u8; addr_len + 2];
    stream.read_exact(&mut skip).await?;

    Ok(Box::new(stream))
}

// ---- Channel read helper --------------------------------------------------

/// Classified outcome of one message read from a russh channel, so the
/// terminal / stats / key-install read loops don't each re-match the raw
/// [`ChannelMsg`] surface. `Eof` is kept separate from `Closed` because the
/// key-install loop (`web/keys.rs`) keeps reading after `Eof` to collect a
/// trailing `ExitStatus`.
pub(crate) enum ChannelEvent {
    /// Terminal data (stdout for PTY channels).
    Data(Bytes),
    /// Extended data (stderr).
    Extended(Bytes),
    /// The remote process's exit status.
    ExitStatus(u32),
    /// `Eof` from the peer: the channel is half-closed.
    Eof,
    /// `Close` or the stream ended: stop reading.
    Closed,
    /// Any other message (window adjust, xon/xoff, …): ignore and keep going.
    Ignore,
}

/// Classify one raw [`ChannelMsg`] from `Channel::wait()`.
pub(crate) fn channel_event(msg: Option<ChannelMsg>) -> ChannelEvent {
    match msg {
        Some(ChannelMsg::Data { data }) => ChannelEvent::Data(Bytes::copy_from_slice(&data)),
        Some(ChannelMsg::ExtendedData { data, .. }) => {
            ChannelEvent::Extended(Bytes::copy_from_slice(&data))
        }
        Some(ChannelMsg::ExitStatus { exit_status }) => ChannelEvent::ExitStatus(exit_status),
        Some(ChannelMsg::Eof) => ChannelEvent::Eof,
        Some(ChannelMsg::Close) | None => ChannelEvent::Closed,
        _ => ChannelEvent::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mismatch is what russh hides behind "Unknown server key"; both
    /// fingerprints must survive into the error the UI renders (已知坑 80).
    #[test]
    fn host_key_change_carries_both_fingerprints() {
        let seen = Mutex::new(Some("SHA256:new".to_string()));
        let expected = Some("SHA256:old".to_string());
        let err = connect_error(
            anyhow!("SSH connect failed: Unknown server key"),
            "root@host:22",
            expected.as_ref(),
            &seen,
        );
        let mismatch = err
            .downcast_ref::<HostKeyChanged>()
            .expect("a changed fingerprint must be reported as a typed mismatch");
        assert_eq!(mismatch.target, "root@host:22");
        assert_eq!(mismatch.expected, "SHA256:old");
        assert_eq!(mismatch.actual, "SHA256:new");
        // The rendering (logs, terminal, SFTP errors) must name both keys too.
        let text = err.to_string();
        assert!(
            text.contains("SHA256:old") && text.contains("SHA256:new"),
            "{text}"
        );
    }

    /// A failure that is not a host-key mismatch keeps its original message —
    /// a refused connection must not be dressed up as a key change.
    #[test]
    fn unrelated_connect_failure_keeps_its_message() {
        let seen = Mutex::new(Some("SHA256:same".to_string()));
        let expected = Some("SHA256:same".to_string());
        let err = connect_error(
            anyhow!("SSH connect failed: Connection refused"),
            "root@host:22",
            expected.as_ref(),
            &seen,
        );
        assert!(err.downcast_ref::<HostKeyChanged>().is_none());
        assert_eq!(err.to_string(), "SSH connect failed: Connection refused");
    }

    /// First connect (nothing recorded yet): `check_server_key` accepts any
    /// key, so a later failure is never a mismatch.
    #[test]
    fn first_connect_is_never_a_mismatch() {
        let seen = Mutex::new(Some("SHA256:any".to_string()));
        let err = connect_error(
            anyhow!("SSH connect failed: Connection timeout"),
            "root@host:22",
            None,
            &seen,
        );
        assert!(err.downcast_ref::<HostKeyChanged>().is_none());
    }

    /// The connect timeout is applied inside `connect`, but a failure raised
    /// inside the bounded future must pass through **unwrapped** — callers
    /// `downcast_ref::<HostKeyChanged>()` to offer "重新信任" (已知坑 80), and
    /// wrapping it into a timeout error would silently break that path.
    #[tokio::test]
    async fn timeout_passes_the_inner_error_through_untouched() {
        let inner: Result<()> = Err(anyhow::Error::new(HostKeyChanged {
            target: "root@host:22".into(),
            expected: "SHA256:old".into(),
            actual: "SHA256:new".into(),
        }));
        let err = with_connect_timeout(async { inner })
            .await
            .expect_err("the inner error must be returned");
        assert!(
            err.downcast_ref::<HostKeyChanged>().is_some(),
            "the typed mismatch must survive the timeout wrapper: {err:#}"
        );
    }

    /// A future that never completes is cut off after the shared deadline with
    /// a clear message, instead of hanging the caller forever (the terminal
    /// shell path had no timeout at all: a stalled proxy / jump chain left the
    /// frontend on "连接中" and the session unreclaimable).
    #[tokio::test(start_paused = true)]
    async fn connect_timeout_fires_on_a_stalled_handshake() {
        let err = with_connect_timeout(std::future::pending::<Result<()>>())
            .await
            .expect_err("a stalled connect must time out");
        assert_eq!(
            err.to_string(),
            format!("SSH 连接超时（{}s）", SSH_CONNECT_TIMEOUT.as_secs())
        );
        assert!(err.downcast_ref::<HostKeyChanged>().is_none());
    }

    #[test]
    fn normalize_host_strips_ipv6_brackets_and_spaces() {
        assert_eq!(normalize_host("  [::1]  "), "::1");
        assert_eq!(normalize_host("[2001:db8::1]"), "2001:db8::1");
        assert_eq!(normalize_host("2001:db8::1"), "2001:db8::1");
        assert_eq!(normalize_host(" example.com "), "example.com");
    }
}
