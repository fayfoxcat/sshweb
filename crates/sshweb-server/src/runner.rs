//! Asynchronous tasks that run a single shell with process I/O.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use bytes::Bytes;
use sshweb_core::Sid;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
};
use tracing::{debug, trace};

use crate::session::Session;
use crate::ssh;
use crate::terminal::Terminal;
use crate::web::protocol::{LocalSettings, ServerConfig, WsServer};

/// Internal message routed to shell runners.
pub enum ShellData {
    /// Sequence of input bytes from the server.
    Data(Vec<u8>),
    /// Resize the shell to a different number of rows and columns.
    Size(u32, u32),
    /// Query the shell's current working directory. **Local** shells never
    /// reach the runner: `Session::pwd_request` answers them from
    /// `/proc/<pid>/cwd`. A **remote** shell answers from the prompt its runner
    /// parsed (`feed_prompt_cwd`), through
    /// [`crate::session::Session::report_pwd`] — zero terminal pollution, no
    /// injected command.
    PwdRequest,
}

/// Asynchronous task to run a single shell with process I/O.
///
/// Reads output from the terminal and stores it in the session, from where it
/// is streamed to connected browsers. Incoming input is written to the PTY.
///
/// `local` carries the 「本机」settings that apply to this shell (已知坑 81):
/// the terminal encoding and the startup snippet. Both go through exactly the
/// same helpers the remote path uses, so a setting means the same thing on
/// either side. The su/prompt scanners stay remote-only — there is no login
/// over a local PTY, and the working directory is read from `/proc/<pid>/cwd`
/// (see `Session::pwd_request`) rather than parsed out of a prompt.
pub async fn shell_task(
    id: Sid,
    shell: String,
    local: LocalSettings,
    cwd: Option<String>,
    container: Option<crate::web::protocol::ContainerTarget>,
    mut shell_rx: mpsc::Receiver<ShellData>,
    session: Arc<Session>,
) -> Result<()> {
    // Terminal transcoding: only applies to the terminal (file browsing and
    // downloads are raw byte streams; the editor picks the file's encoding).
    let mut transcode = Transcode::new(&local.encoding);
    tracing::debug!(%id, enc = %local.encoding, transcode = transcode.needed(), "local terminal encoding");

    // 已知坑 97: a local shell is the only shell in this product that does not
    // come from a login program, so it inherits *this* process's locale — often
    // `C` — and coreutils then escapes every non-ASCII filename instead of
    // printing it. Give it the locale a real login would get, but only for a
    // UTF-8 terminal: with a non-UTF-8 编码 the shell is *supposed* to emit
    // that codeset's bytes for `Transcode` to decode, and forcing UTF-8 would
    // break exactly the setup the encoding setting asks for.
    let locale = if transcode.needed() {
        None
    } else {
        crate::utils::local_shell_locale_fix().await
    };
    let is_container = container.is_some();
    let mut term = if let Some(ctr) = &container {
        let cmd = crate::sftp::container_exec_shell_cmd(ctr, cwd.as_deref());
        Terminal::new_command(
            &cmd,
            locale.as_ref().map(|(name, value)| (*name, value.as_str())),
        )
        .await?
    } else {
        Terminal::new(
            &shell,
            cwd.as_deref(),
            locale.as_ref().map(|(name, value)| (*name, value.as_str())),
        )
        .await?
    };
    term.set_winsize(24, 80)?;
    debug!(%id, is_container, "spawning new shell");
    // Record the shell's pid so the session can read its live cwd via
    // /proc/<pid>/cwd (no terminal echo, unlike injecting a `pwd` command).
    session.set_shell_pid(id, term.pid());

    // Startup snippet: typed line by line with the same pacing as the remote
    // side (已知坑 45 — a whole-snippet write is eaten by readline, which would
    // strand an interactive `su` password prompt). Skipped for container exec
    // terminals because host startup snippets do not apply inside containers.
    let mut injector = if is_container {
        None
    } else {
        SnippetInjector::new(&local.startup)
    };
    let mut injecting = injector.is_some();

    // 64 KiB coalescing buffer: after `term.read()` wakes, drain any
    // immediately-buffered bytes via non-blocking `try_read_nonblocking()` up
    // to 64 KiB so bulk output packs into far fewer locks and CBOR frames
    // while interactive keystrokes still flush with zero added latency.
    const MAX_COALESCE: usize = 64 * 1024;
    let mut buf = vec![0u8; MAX_COALESCE];
    let mut finished = false;

    while !finished {
        tokio::select! {
            line = async { injector.as_mut().expect("guarded by `injecting`").next_line().await }, if injecting => {
                match line {
                    Some(line) => {
                        if let Err(err) = term.write_all(format!("{line}\r").as_bytes()).await {
                            debug!(%id, ?err, "failed to send startup snippet line");
                        }
                    }
                    None => injecting = false,
                }
            }
            result = term.read(&mut buf) => {
                // The PTY returns EIO when the shell's session leader exits.
                let mut total = match result {
                    Err(err)
                        if err.raw_os_error() == Some(5)
                            || err.to_string().contains("Input/output error") =>
                    {
                        trace!(%id, ?err, "shell read returned EIO");
                        0
                    }
                    result => result?,
                };
                if total == 0 {
                    finished = true;
                } else {
                    while total < MAX_COALESCE {
                        match term.try_read_nonblocking(&mut buf[total..]) {
                            Ok(0) => {
                                finished = true;
                                break;
                            }
                            Ok(m) => total += m,
                            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(err)
                                if err.raw_os_error() == Some(5)
                                    || err.to_string().contains("Input/output error") =>
                            {
                                finished = true;
                                break;
                            }
                            Err(err) => return Err(err.into()),
                        }
                    }
                    match transcode.decode(&buf[..total]) {
                        // Transcoded: hand the UTF-8 text on.
                        Some(text) => session.add_data(id, vec![Bytes::from(text.into_bytes())])?,
                        // UTF-8 shell: pass the **original** bytes through.
                        None => session.add_data(id, vec![Bytes::copy_from_slice(&buf[..total])])?,
                    }
                }
            }
            item = shell_rx.recv() => {
                match item {
                    Some(ShellData::Data(data)) => match transcode.encode(&data) {
                        Some(out) => term.write_all(&out).await?,
                        None => term.write_all(&data).await?,
                    },
                    Some(ShellData::Size(rows, cols)) => {
                        term.set_winsize(rows as u16, cols as u16)?;
                    }
                    // Local shells answer pwd via /proc/<pid>/cwd in
                    // `Session::pwd_request`, never through the runner.
                    Some(ShellData::PwdRequest) => {}
                    None => finished = true, // Server closed this shell.
                }
            }
        }
    }

    trace!(%id, "shell task finished");
    session.remove_shell(id);
    Ok(())
}

/// Asynchronous task that connects to a remote SSH server and proxies a
/// remote shell session between the browser and the SSH channel.
///
/// If the server declares a non-UTF-8 terminal encoding, remote output is
/// transcoded to UTF-8 and inbound input back to that encoding.
pub async fn ssh_task(
    id: Sid,
    server: ServerConfig,
    cwd: Option<String>,
    container: Option<crate::web::protocol::ContainerTarget>,
    mut shell_rx: mpsc::Receiver<ShellData>,
    session: Arc<Session>,
) -> Result<()> {
    let handle = ssh::connect(&server, Some(&session.config())).await?;

    let channel = handle.channel_open_session().await?;
    channel
        .request_pty(true, "xterm-256color", 80, 24, 0, 0, &[])
        .await?;
    let is_container = container.is_some();
    if let Some(ctr) = &container {
        let cmd = crate::sftp::container_exec_shell_cmd(ctr, cwd.as_deref());
        channel
            .exec(true, cmd)
            .await
            .map_err(|e| anyhow::anyhow!("启动容器终端失败: {e}"))?;
    } else {
        match cwd.as_deref() {
            Some(cwd) if cwd != "~" && cwd != "~/" && !cwd.is_empty() => {
                let is_windows = crate::utils::is_windows_drive_path(cwd)
                    || ssh::detect_remote_os_cached(&server.target_key(), &handle).await
                        == ssh::RemoteOs::Windows;
                let cmd = if is_windows {
                    let win_cwd = crate::utils::normalize_windows_shell_path(cwd);
                    let escaped = win_cwd.replace('"', "");
                    format!("cmd.exe /K \"cd /d \\\"{escaped}\\\"\"")
                } else if let Some(rest) = cwd.strip_prefix("~/") {
                    format!(
                        "cd ~/'{}' && exec \"${{SHELL:-/bin/sh}}\" -l",
                        crate::utils::shell_quote(rest)
                    )
                } else if cwd.starts_with('/') {
                    format!(
                        "cd '{}' && exec \"${{SHELL:-/bin/sh}}\" -l",
                        crate::utils::shell_quote(cwd)
                    )
                } else {
                    // Bare relative path (e.g. `project`): home-anchored like
                    // `~/…`.
                    format!(
                        "cd ~/'{}' && exec \"${{SHELL:-/bin/sh}}\" -l",
                        crate::utils::shell_quote(cwd)
                    )
                };
                channel
                    .exec(true, cmd)
                    .await
                    .map_err(|e| anyhow::anyhow!("failed to start shell in directory: {e}"))?;
            }
            _ => {
                channel.request_shell(true).await?;
            }
        }
    }

    /// Aborts auxiliary per-shell SSH tasks (stats, latency, sysinfo probe)
    /// when `ssh_task` exits so none can outlive the shell or pin `Session`.
    struct HelperTasks(Vec<tokio::task::JoinHandle<()>>);
    impl Drop for HelperTasks {
        fn drop(&mut self) {
            for handle in &self.0 {
                handle.abort();
            }
        }
    }
    let mut _helpers = HelperTasks(Vec::with_capacity(3));

    // Second channel on the same connection: sample the remote host's
    // CPU / memory / network / time once per second (nav bar stats).
    match crate::stats::stats_channel(&server.target_key(), &handle).await {
        Ok(channel) => {
            _helpers.0.push(tokio::spawn(read_remote_stats(
                id,
                channel,
                Arc::clone(&session),
            )));
        }
        Err(err) => {
            debug!(%id, ?err, "remote stats channel unavailable");
        }
    }

    // Latency probe for the nav bar's link light: one keepalive ping per second
    // on this connection, timing the pong.
    let handle = Arc::new(handle);
    _helpers.0.push(tokio::spawn(probe_remote_latency(
        id,
        Arc::clone(&handle),
        Arc::clone(&session),
    )));

    // Architecture + distribution for the server list's arch chip and distro
    // icon (坑 109).
    _helpers.0.push(tokio::spawn(probe_server_info(
        id,
        Arc::clone(&handle),
        Arc::clone(&session),
    )));

    let (mut read_half, write_half) = channel.split();

    // Startup snippet injection: one line at a time, paced so interactive
    // commands (`su - root` + password) work. A whole-snippet write fails
    // because the shell's readline consumes the buffered lines, leaving the
    // `su` password prompt with an empty tty buffer.
    let mut injector = if is_container {
        None
    } else {
        SnippetInjector::new(&server.startup)
    };
    let mut injecting = injector.is_some();

    // Encoding transcoding (if not UTF-8).
    let mut transcode = Transcode::new(&server.encoding);
    tracing::debug!(%id, enc = %server.encoding, transcode = transcode.needed(), "terminal encoding");

    // Zero-intrusion `su` detection: watch the terminal output for an
    // interactive `su`/`sudo` command echo followed by a `Password:` prompt.
    // Used only to tell the user (the switched identity is NOT reused for a
    // new connection — see `Session::shell_detected_su`).
    let mut su_pending: Option<String> = None;
    let mut su_line_buf = crate::utils::LineBuffer::new();
    // Parse the current working directory from the shell's prompt line (e.g.
    // `linx:/home/elss_company#`), updated as the user `cd`s — zero terminal
    // pollution (no injection).
    let mut prompt_buf = crate::utils::LineBuffer::new();
    let mut last_cwd: Option<String> = None;

    let mut finished = false;
    while !finished {
        tokio::select! {
            line = async { injector.as_mut().expect("guarded by `injecting`").next_line().await }, if injecting => {
                match line {
                    Some(line) => {
                        let body = format!("{line}\r");
                        if let Err(err) = write_half.data(body.as_bytes()).await {
                            debug!(%id, ?err, "failed to send startup snippet line");
                        }
                    }
                    None => injecting = false,
                }
            }
            msg = read_half.wait() => {
                match crate::ssh::channel_event(msg) {
                    crate::ssh::ChannelEvent::Data(data) => {
                        match transcode.decode(&data) {
                            Some(text) => {
                                scan_su_output(id, &text, &mut su_pending, &mut su_line_buf, &session);
                                if let Some(cwd) = feed_prompt_cwd(&mut prompt_buf, &text) {
                                    last_cwd = Some(cwd);
                                }
                                session.add_data(id, vec![Bytes::from(text.into_bytes())])?;
                            }
                            None => {
                                // Not transcoding: pass the original bytes
                                // through; only the scan/parse view is lossy.
                                let text = String::from_utf8_lossy(&data);
                                scan_su_output(id, &text, &mut su_pending, &mut su_line_buf, &session);
                                if let Some(cwd) = feed_prompt_cwd(&mut prompt_buf, &text) {
                                    last_cwd = Some(cwd);
                                }
                                session.add_data(id, vec![data])?;
                            }
                        }
                    }
                    crate::ssh::ChannelEvent::Eof | crate::ssh::ChannelEvent::Closed => {
                        finished = true;
                    }
                    _ => {}
                }
            }
            item = shell_rx.recv() => {
                match item {
                    Some(ShellData::Data(data)) => match transcode.encode(&data) {
                        Some(out) => write_half.data(&out[..]).await?,
                        None => write_half.data(&data[..]).await?,
                    },
                    Some(ShellData::Size(rows, cols)) => {
                        write_half.window_change(cols, rows, 0, 0).await?;
                    }
                    Some(ShellData::PwdRequest) => {
                        // Answer from the last prompt-parsed cwd (no injection,
                        // zero terminal noise). Empty when no prompt was seen
                        // yet (fall back to the SFTP home on the client).
                        session.report_pwd(id, last_cwd.clone().unwrap_or_default());
                    }
                    None => {
                        write_half.eof().await?;
                        finished = true;
                    }
                }
            }
        }
    }

    trace!(%id, "ssh task finished");
    session.remove_shell(id);
    Ok(())
}

/// Bridge a browser terminal tab to a remote Telnet TCP endpoint (RFC 854).
///
/// Reuses the same `Transcode`, `ShellData`, and `Session` buffering pipeline
/// as [`ssh_task`]. No SFTP, exec probe, or host-key verification applies.
pub async fn telnet_task(
    id: Sid,
    server: ServerConfig,
    mut shell_rx: mpsc::Receiver<ShellData>,
    session: Arc<Session>,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let stream = crate::telnet::connect(&server.host, server.port).await?;
    let (mut read_half, mut write_half) = stream.into_split();
    let mut parser = crate::telnet::TelnetParser::new(80, 24);
    let mut transcode = Transcode::new(&server.encoding);
    let mut buf = vec![0u8; 4096];

    loop {
        tokio::select! {
            n = read_half.read(&mut buf) => {
                match n {
                    Ok(0) => break,
                    Ok(n) => {
                        let parsed = parser.feed(&buf[..n]);
                        if !parsed.replies.is_empty() {
                            if let Err(err) = write_half.write_all(&parsed.replies).await {
                                debug!(%id, ?err, "failed to write telnet negotiation reply");
                                break;
                            }
                        }
                        if !parsed.data.is_empty() {
                            let bytes = if let Some(decoded) = transcode.decode(&parsed.data) {
                                Bytes::from(decoded)
                            } else {
                                Bytes::copy_from_slice(&parsed.data)
                            };
                            let _ = session.add_data(id, vec![bytes]);
                        }
                    }
                    Err(err) => {
                        debug!(%id, ?err, "telnet read failed");
                        break;
                    }
                }
            }
            msg = shell_rx.recv() => {
                match msg {
                    Some(ShellData::Data(data)) => {
                        let encoded = transcode.encode(&data);
                        let raw = encoded.as_deref().unwrap_or(&data);
                        let escaped = crate::telnet::escape_input(raw);
                        if write_half.write_all(&escaped).await.is_err() {
                            break;
                        }
                    }
                    Some(ShellData::Size(rows, cols)) => {
                        if let Some(naws) = parser.resize(cols as u16, rows as u16) {
                            if write_half.write_all(&naws).await.is_err() {
                                break;
                            }
                        }
                    }
                    Some(ShellData::PwdRequest) => {
                        session.report_pwd(id, String::new());
                    }
                    None => break,
                }
            }
        }
    }

    trace!(%id, "telnet task finished");
    session.remove_shell(id);
    Ok(())
}

/// Bridge a browser terminal tab to a local Unix serial device (UART /
/// USB-Serial). Uses blocking read/write threads so the tokio runtime never
/// stalls on serial I/O.
pub async fn serial_task(
    id: Sid,
    server: ServerConfig,
    mut shell_rx: mpsc::Receiver<ShellData>,
    session: Arc<Session>,
) -> Result<()> {
    use std::io::{Read, Write};

    let device = server.host.clone();
    let baud = server.baud_rate.unwrap_or(crate::serial::DEFAULT_BAUD_RATE);
    let mut read_file =
        tokio::task::spawn_blocking(move || crate::serial::open_serial(&device, baud)).await??;
    let mut write_file = read_file.try_clone()?;

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(64);
    let _reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match read_file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.blocking_send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    });

    let (wtx, mut wrx) = mpsc::channel::<Vec<u8>>(64);
    let _writer = std::thread::spawn(move || {
        while let Some(bytes) = wrx.blocking_recv() {
            if write_file.write_all(&bytes).is_err() {
                break;
            }
            let _ = write_file.flush();
        }
    });

    let mut transcode = Transcode::new(&server.encoding);
    loop {
        tokio::select! {
            chunk = rx.recv() => {
                match chunk {
                    Some(raw) if !raw.is_empty() => {
                        let bytes = if let Some(decoded) = transcode.decode(&raw) {
                            Bytes::from(decoded)
                        } else {
                            Bytes::from(raw)
                        };
                        let _ = session.add_data(id, vec![bytes]);
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            msg = shell_rx.recv() => {
                match msg {
                    Some(ShellData::Data(data)) => {
                        let encoded = transcode.encode(&data);
                        let raw = encoded.unwrap_or(data);
                        if wtx.send(raw).await.is_err() {
                            break;
                        }
                    }
                    Some(ShellData::Size(_, _)) => {}
                    Some(ShellData::PwdRequest) => {
                        session.report_pwd(id, String::new());
                    }
                    None => break,
                }
            }
        }
    }

    trace!(%id, "serial task finished");
    session.remove_shell(id);
    Ok(())
}

/// Split a startup snippet into the lines to type, skipping blanks and
/// comment-only lines. Returns `None` when nothing should be typed.
fn startup_snippet_lines(snippet: &str) -> Option<Vec<String>> {
    let lines: Vec<String> = snippet
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.to_string())
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(lines)
    }
}

/// Types a startup snippet into a freshly started shell, one line at a time,
/// with the pacing interactive commands need (已知坑 45).
///
/// The pace is measured from the **previous** line: a user-switch command
/// (`su - root`) is followed by a short beat so the password can go in, the
/// password line is followed by a long one so `su` has finished, and ordinary
/// lines get a plain short beat. Writing the whole snippet at once does not
/// work — the shell's readline consumes the buffered lines and the `su`
/// password prompt ends up with an empty tty buffer.
struct SnippetInjector {
    lines: VecDeque<String>,
    /// When the next line may be typed.
    deadline: tokio::time::Instant,
    /// Whether the previously injected line was a user-switch command.
    last_was_switch: bool,
}

impl SnippetInjector {
    /// Build an injector for `snippet`, or `None` when there is nothing to
    /// type.
    pub fn new(snippet: &str) -> Option<Self> {
        let lines: VecDeque<String> = startup_snippet_lines(snippet)?.into();
        Some(Self {
            lines,
            deadline: tokio::time::Instant::now(),
            last_was_switch: false,
        })
    }

    /// The next line to type, after waiting out its pacing delay. `None` once
    /// the snippet is exhausted.
    ///
    /// **Cancel-safe**: the queue is only popped *after* the sleep has
    /// completed, so losing a `select!` race to terminal traffic can delay a
    /// line but can never drop one.
    pub async fn next_line(&mut self) -> Option<String> {
        tokio::time::sleep_until(self.deadline).await;
        let line = self.lines.pop_front()?;
        let is_switch = user_switch_line(&line).is_some();
        let gap = if is_switch {
            Duration::from_millis(250)
        } else if self.last_was_switch {
            Duration::from_millis(1000)
        } else {
            Duration::from_millis(350)
        };
        self.last_was_switch = is_switch;
        self.deadline = tokio::time::Instant::now() + gap;
        Some(line)
    }
}

/// Terminal transcoding for a shell whose encoding is not UTF-8: decodes shell
/// output for the browser (which always speaks UTF-8) and re-encodes typed
/// input back to the shell's encoding.
///
/// The decoder is **persistent across reads** on purpose: a multi-byte
/// character can be split across two PTY/channel reads, and only a stateful
/// decoder carries the partial sequence over — decoding each chunk
/// independently would corrupt it into replacement characters.
pub struct Transcode {
    decoder: Option<encoding_rs::Decoder>,
    encoder: Option<encoding_rs::Encoder>,
}

impl Transcode {
    /// Build a transcoder for `encoding`. An unknown label falls back to the
    /// UTF-8 fast path, matching the previous behavior.
    pub fn new(encoding: &str) -> Self {
        match encoding_rs::Encoding::for_label(encoding.as_bytes()) {
            Some(enc) if enc != encoding_rs::UTF_8 => Self {
                decoder: Some(enc.new_decoder()),
                encoder: Some(enc.new_encoder()),
            },
            _ => Self {
                decoder: None,
                encoder: None,
            },
        }
    }

    /// Whether any transcoding is configured (`false` = the fast path, where
    /// bytes must be passed through untouched).
    pub fn needed(&self) -> bool {
        self.decoder.is_some()
    }

    /// Decode one output chunk to UTF-8. `None` means the shell is UTF-8: the
    /// caller must forward the **original bytes** (a lossy string view is only
    /// good for scanning/parsing) and do no transcoding at all.
    pub fn decode(&mut self, data: &[u8]) -> Option<String> {
        let decoder = self.decoder.as_mut()?;
        let mut text = String::new();
        // `decode_to_string` writes only into the string's **existing
        // capacity** and never grows it, so the obvious `String::new()` handed
        // it a zero-length buffer and every decoded chunk came back empty — a
        // non-UTF-8 terminal showed nothing at all. Reserve the worst case
        // first (已知坑 85).
        text.reserve(
            decoder
                .max_utf8_buffer_length(data.len())
                .unwrap_or(0)
                .max(data.len() * 4)
                + 8,
        );
        let _ = decoder.decode_to_string(data, &mut text, false);
        Some(text)
    }

    /// Encode browser input back to the shell's encoding. `None` means the
    /// bytes are already what the shell wants and must be written as-is.
    pub fn encode(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let encoder = self.encoder.as_mut()?;
        let src = std::str::from_utf8(data).unwrap_or("");
        let mut out = Vec::new();
        // Same trap as `decode`: the `…_to_vec_…` variant writes into the vec's
        // existing capacity only, so a fresh `Vec` swallowed the whole input —
        // every keystroke vanished on a non-UTF-8 remote (已知坑 85). Reserve
        // the worst case first (unmappable characters become NCRs).
        out.reserve(
            encoder
                .max_buffer_length_from_utf8_if_no_unmappables(src.len())
                .unwrap_or(0)
                .max(src.len() * 4)
                + 8,
        );
        let _ = encoder.encode_from_utf8_to_vec_without_replacement(src, &mut out, false);
        Some(out)
    }
}

/// Match a user-switch command line: `su`, `su -`, `su <user>`, `su - <user>`,
/// `sudo -i`, `sudo -iu <user>`, `sudo su` (plus the token parser's additional
/// `sudo -s` / `sudo -u <user>` forms). Used to pace the interactive password
/// line during startup injection (the snippet itself only affects the terminal
/// — SFTP never reads it).
///
/// The switch command must be the **first** token of the line — a startup line
/// like `echo su` must not trigger a password line. The shared token parser
/// [`switch_user_from_tokens`] additionally drives the output scanner, where
/// the echoed switch word can appear anywhere in the line.
fn user_switch_line(line: &str) -> Option<&str> {
    let tokens: Vec<&str> = line.trim().split_whitespace().collect();
    if matches!(tokens.first().copied(), Some("su") | Some("sudo")) {
        switch_user_from_tokens(&tokens)
    } else {
        None
    }
}

/// Interval between the keepalive pings that measure the server → SSH target
/// round trip. One second, matching the client's own probe and the stats
/// cadence: the light then reacts to a degrading link within a couple of
/// seconds, and a per-second global request is negligible next to the
/// terminal's own traffic (OpenSSH's default keepalive is tens of seconds
/// precisely because it only cares about liveness — here the number *is* the
/// feature, so smoothing has to come from the consumer, not a slower probe).
const LATENCY_PROBE_INTERVAL: Duration = Duration::from_secs(1);

/// Upper bound on one ping: a pong that takes longer than this is reported as
/// "no measurement" rather than as a huge latency, so a stalled link cannot
/// pin the task or leave a 30-second value frozen on the nav bar.
const LATENCY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Measure the server → SSH target round trip once a second and publish it for
/// the nav-bar link light ([`WsServer::Latency`]).
///
/// Uses `keepalive@openssh.com` with `want_reply`, which every sshd answers
/// (and russh resolves the reply through a oneshot, so the timing is the wire,
/// not a poll). Deliberately **not** `send_keepalive(false)`: without a reply
/// there is nothing to time, and the connection's own 30 s keepalive already
/// covers liveness (坑 in `make_config`). A timed-out probe publishes `None`
/// and keeps going — the light falls back to "unknown" instead of lying.
///
/// The task ends when the connection is closed or the shell is gone; it holds
/// only the `Handle` (cheap), so it cannot keep a dead session alive.
async fn probe_remote_latency(
    id: Sid,
    handle: Arc<russh::client::Handle<crate::ssh::SshHandler>>,
    session: Arc<Session>,
) {
    loop {
        let started = std::time::Instant::now();
        let pong = tokio::time::timeout(LATENCY_PROBE_TIMEOUT, handle.send_ping()).await;
        let ms = match pong {
            Ok(Ok(())) => {
                let ms = started.elapsed().as_secs_f64() * 1000.0;
                session.send(WsServer::Latency(id, Some(ms)));
                Some(ms)
            }
            Ok(Err(err)) => {
                // The connection is gone (channel closed). The shell task will
                // notice on its own; stop probing so we don't spin.
                debug!(%id, ?err, "latency probe stopped: connection closed");
                session.send(WsServer::Latency(id, None));
                break;
            }
            Err(_) => {
                debug!(%id, "latency probe timed out");
                session.send(WsServer::Latency(id, None));
                None
            }
        };
        if !session.has_shell(id) {
            debug!(%id, "latency probe stopped: shell removed");
            break;
        }
        if ms.is_none() && handle.is_closed() {
            break;
        }
        tokio::time::sleep(LATENCY_PROBE_INTERVAL).await;
    }
}

/// Probe the SSH target's architecture and distribution for the server list
/// (28 px distro icon + arch chip, 坑 109) and publish it as
/// [`WsServer::ServerInfo`].
///
/// Best-effort by design: the shell already works by the time this runs, so a
/// failed probe only means the list shows the fallback icon. Never blocks the
/// shell loop — it owns its own channel and its own task.
async fn probe_server_info(
    id: Sid,
    handle: Arc<russh::client::Handle<crate::ssh::SshHandler>>,
    session: Arc<Session>,
) {
    let Some(info) = crate::sysinfo::probe_remote(&handle).await else {
        debug!(%id, "system probe: could not open a channel");
        return;
    };
    debug!(%id, arch = %info.arch, distro = %info.distro, "system probe");
    // Persist it against the saved server row as well: the config is the single
    // source of truth for the list's icon, and a browser that closes before it
    // stores the reply must not lose it (坑 109). An unsaved/ad-hoc server has
    // no row, which `record_system_info` reports as `false` — not an error.
    if let Some(target) = session.shell_target_key(id) {
        session.config().record_system_info(&target, info.clone());
    }
    session.send(WsServer::ServerInfo(id, info));
}

/// Read the remote stats channel, publishing one HostStats per second into the
/// session. Terminates once the channel closes (SSH connection gone) or the
/// shell is removed.
async fn read_remote_stats(
    id: Sid,
    channel: russh::Channel<russh::client::Msg>,
    session: Arc<Session>,
) {
    let (mut read_half, _write_half) = channel.split();
    let mut decoder = crate::stats::RemoteStatsDecoder::default();
    loop {
        match crate::ssh::channel_event(read_half.wait().await) {
            crate::ssh::ChannelEvent::Data(data) => {
                if !session.has_shell(id) {
                    debug!(%id, "remote stats stopped: shell removed");
                    break;
                }
                if decoder.decode(&data) {
                    session.set_remote_stats(id, decoder.latest().clone());
                }
            }
            crate::ssh::ChannelEvent::Eof | crate::ssh::ChannelEvent::Closed => {
                debug!(%id, "remote stats channel closed");
                break;
            }
            _ => {}
        }
    }
}

/// Feed terminal output through the su/sudo detection state machine. Matches
/// the echoed `su - <user>` command line followed by a password prompt.
fn scan_su_output(
    id: Sid,
    text: &str,
    pending: &mut Option<String>,
    line_buf: &mut crate::utils::LineBuffer,
    session: &Arc<Session>,
) {
    line_buf.feed(text.as_bytes(), |line| {
        let line = String::from_utf8_lossy(line);
        check_su_line(id, &line, pending, session);
    });
}

/// Examine one terminal output line for su/sudo signals.
fn check_su_line(id: Sid, line: &str, pending: &mut Option<String>, session: &Arc<Session>) {
    let clean = strip_ansi(line);
    let lower = clean.to_lowercase();
    if lower.contains("incorrect password") || lower.contains("authentication failure") {
        // A failed switch: forget the pending target.
        *pending = None;
        return;
    }
    if lower.contains("password") && lower.contains(':') {
        if let Some(user) = pending.take() {
            session.mark_su_detected(id, user);
        }
        return;
    }
    let tokens: Vec<&str> = clean.split_whitespace().collect();
    if let Some(user) = switch_user_from_tokens(&tokens) {
        *pending = Some(user.to_string());
    }
}

/// Extract the target user from a `su`/`sudo` command line (tokens). The
/// prompt (`user@host:~$`) is usually glued to the echo of the typed command
/// without a newline, so the switch word is located anywhere in the line.
fn switch_user_from_tokens<'a>(tokens: &[&'a str]) -> Option<&'a str> {
    let idx = tokens.iter().position(|t| matches!(*t, "su" | "sudo"))?;
    let parts = &tokens[idx..];
    let first = parts[0];
    if first == "su" {
        // `su`, `su -`, `su - <user>`, `su <user>`
        let rest = &parts[1..];
        if rest.is_empty() {
            return Some("root");
        }
        if rest == ["-"] {
            return Some("root");
        }
        if rest[0] == "-" {
            return rest.get(1).copied();
        }
        return rest.first().copied();
    }
    if first == "sudo" {
        let rest = &parts[1..];
        if rest.is_empty() {
            return None;
        }
        if rest == ["-i"] || rest == ["su"] || rest == ["-s"] {
            return Some("root");
        }
        if rest[0] == "-iu" {
            return rest.get(1).copied();
        }
        if rest[0] == "-u" {
            return rest.get(1).copied();
        }
        return None;
    }
    None
}

/// Strip ANSI escape sequences from a terminal output line.
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for c2 in chars.by_ref() {
                        if c2.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    for c2 in chars.by_ref() {
                        if c2 == '\x07' || c2 == '\x1b' {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Feed terminal output into the prompt-cwd parser: each complete line (and
/// the partial tail, where the cursor sits after a prompt like `…~$ `) is
/// checked for a shell prompt carrying the current directory. Returns the
/// parsed cwd when the line looks like a prompt (no ANSI, ends in `$`/`#`).
fn feed_prompt_cwd(buf: &mut crate::utils::LineBuffer, text: &str) -> Option<String> {
    buf.feed(text.as_bytes(), |_line| {});
    // The prompt is the last (usually incomplete) line; check both the
    // complete lines fed above and the leftover partial in the buffer.
    let leftover = buf.leftover();
    let clean = strip_ansi(&String::from_utf8_lossy(leftover))
        .trim()
        .to_string();
    extract_prompt_cwd(&clean)
}

/// Extract the working directory from a cleaned prompt line.
///
/// Accepts `[user@]host:path` followed by `$`/`#` (optionally with a trailing
/// space), where `path` is absolute, `~`, or `~/…` (prompts show `~` for the
/// home dir). Also accepts a bare absolute-path prompt like `/home/foo# `.
/// Returns `None` for output lines that aren't prompts.
fn extract_prompt_cwd(line: &str) -> Option<String> {
    let line = line.trim_end();
    if line.len() < 2 {
        return None;
    }
    let last = line.as_bytes()[line.len() - 1];
    if last != b'$' && last != b'#' {
        return None;
    }
    let body = &line[..line.len() - 1];
    let Some(colon) = body.rfind(':') else {
        // No colon: the whole body could be a bare path (`/x#` or `~#`).
        return if body.starts_with('/') || body == "~" || body.starts_with("~/") {
            if body.contains(' ') {
                None
            } else {
                Some(body.to_string())
            }
        } else {
            None
        };
    };
    let path = &body[colon + 1..];
    if (path.starts_with('/') || path == "~" || path.starts_with("~/")) && !path.contains(' ') {
        Some(path.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{switch_user_from_tokens, user_switch_line, SnippetInjector, Transcode};

    #[test]
    fn user_switch_line_matches_command_forms() {
        // Every form the injection pacer must recognize.
        assert_eq!(user_switch_line("su"), Some("root"));
        assert_eq!(user_switch_line("su -"), Some("root"));
        assert_eq!(user_switch_line("su alice"), Some("alice"));
        assert_eq!(user_switch_line("su - alice"), Some("alice"));
        assert_eq!(user_switch_line("sudo -i"), Some("root"));
        assert_eq!(user_switch_line("sudo -iu alice"), Some("alice"));
        assert_eq!(user_switch_line("sudo su"), Some("root"));
        // Union additions from the token parser (previously unmatched).
        assert_eq!(user_switch_line("sudo -s"), Some("root"));
        assert_eq!(user_switch_line("sudo -u bob"), Some("bob"));
    }

    #[test]
    fn user_switch_line_requires_leading_command() {
        // A line whose first word is not su/sudo must never trigger a password
        // line (the merged parser must not treat `echo su` as a switch).
        assert_eq!(user_switch_line("echo su"), None);
        assert_eq!(user_switch_line("ls -l"), None);
        assert_eq!(user_switch_line(""), None);
        assert_eq!(user_switch_line("   "), None);
    }

    #[test]
    fn switch_user_from_tokens_finds_word_anywhere() {
        // The output scanner locates the switch word anywhere in the line.
        fn tokens(s: &str) -> Vec<&str> {
            s.split_whitespace().collect()
        }
        assert_eq!(switch_user_from_tokens(&tokens("su")), Some("root"));
        assert_eq!(switch_user_from_tokens(&tokens("su -")), Some("root"));
        assert_eq!(switch_user_from_tokens(&tokens("su alice")), Some("alice"));
        assert_eq!(
            switch_user_from_tokens(&tokens("su - alice")),
            Some("alice")
        );
        assert_eq!(switch_user_from_tokens(&tokens("sudo -i")), Some("root"));
        assert_eq!(
            switch_user_from_tokens(&tokens("sudo -iu alice")),
            Some("alice")
        );
        assert_eq!(switch_user_from_tokens(&tokens("sudo su")), Some("root"));
        assert_eq!(switch_user_from_tokens(&tokens("sudo -s")), Some("root"));
        assert_eq!(switch_user_from_tokens(&tokens("sudo -u bob")), Some("bob"));
        // Echoed prompt glued to the command, e.g. `alice@host:~$ su alice`.
        assert_eq!(
            switch_user_from_tokens(&tokens("alice@host:~$ su alice")),
            Some("alice")
        );
        assert_eq!(switch_user_from_tokens(&tokens("ls")), None);
    }

    /// The injector types every non-comment line, in order, then stops.
    /// `start_paused` makes the pacing sleeps resolve instantly.
    #[tokio::test(start_paused = true)]
    async fn snippet_injector_yields_lines_in_order() {
        let mut injector = SnippetInjector::new("export FOO=bar\n# a comment\n\ncd /tmp").unwrap();
        assert_eq!(
            injector.next_line().await.as_deref(),
            Some("export FOO=bar")
        );
        assert_eq!(injector.next_line().await.as_deref(), Some("cd /tmp"));
        assert_eq!(injector.next_line().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn snippet_injector_is_none_when_nothing_to_type() {
        assert!(SnippetInjector::new("").is_none());
        assert!(SnippetInjector::new("   \n\n").is_none());
        assert!(SnippetInjector::new("# only a comment").is_none());
    }

    /// GBK text survives an encode → decode round trip.
    #[test]
    fn transcode_round_trips_gbk() {
        let mut transcode = Transcode::new("gbk");
        assert!(transcode.needed());
        let bytes = transcode.encode("你好".as_bytes()).unwrap();
        // GBK is not UTF-8: the two must actually differ for this to be a test.
        assert_ne!(bytes, "你好".as_bytes());
        assert_eq!(transcode.decode(&bytes).unwrap(), "你好");
    }

    /// A multi-byte character split across two reads must survive: this is why
    /// the decoder is kept across chunks instead of being rebuilt per read.
    #[test]
    fn transcode_keeps_partial_multibyte_sequences() {
        let mut transcode = Transcode::new("gbk");
        let bytes = transcode.encode("你好".as_bytes()).unwrap();
        assert_eq!(bytes.len(), 4);
        let (head, tail) = bytes.split_at(3);
        assert_eq!(transcode.decode(head).unwrap(), "你");
        assert_eq!(transcode.decode(tail).unwrap(), "好");
    }

    /// UTF-8 (and an unknown label) must take the no-transcoding fast path so
    /// the caller passes raw bytes through.
    #[test]
    fn transcode_is_a_no_op_for_utf8() {
        for label in ["utf-8", "UTF-8", "not-an-encoding"] {
            let mut transcode = Transcode::new(label);
            assert!(!transcode.needed(), "label {label}");
            assert!(transcode.decode(b"hi").is_none(), "label {label}");
            assert!(transcode.encode(b"hi").is_none(), "label {label}");
        }
    }
}
