use std::{
    ffi::OsString,
    fmt,
    io::{IsTerminal, Read, Write},
    net::{IpAddr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    process::ExitCode,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use lexopt::prelude::*;
use sshweb_server::{Server, ServerOptions, DETACHED_ENV, RESTARTED_FROM_ENV};
use tokio::signal::unix::{signal, SignalKind};
use tracing::{error, info, warn};

/// The sshweb server CLI arguments.
#[derive(Debug, PartialEq, Eq)]
struct Args {
    /// Subcommand (export/import config, or run the server).
    command: Option<Command>,
    /// Specify port to listen on.
    port: u16,
    /// Which IP address or network interface to listen on. Defaults to `::`
    /// (dual-stack IPv4+IPv6); use `0.0.0.0` for IPv4 only.
    listen: IpAddr,
    /// Command used to spawn terminal shells.
    shell: Option<String>,
    /// Path to the encrypted server configuration file.
    config: Option<PathBuf>,
    /// PEM TLS certificate; both this and `--tls-key` enable HTTPS serving.
    tls_cert: Option<PathBuf>,
    /// PEM TLS private key; both this and `--tls-cert` enable HTTPS serving.
    tls_key: Option<PathBuf>,
    /// How long (seconds) an idle session (no connected browser) is kept
    /// alive before its terminal processes are reaped.
    session_ttl: Option<u64>,
    /// Run the server in the background, detached from the terminal. Logs are
    /// appended to the `--log` file (default: `sshweb.log` in the working
    /// directory); the launching shell prompt returns immediately.
    detach: bool,
    /// Log file for a detached (`-d`) server. Only meaningful with `-d`.
    log: Option<PathBuf>,
}

#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// Export the whole encrypted configuration to stdout or a file.
    Export { output: Option<PathBuf> },
    /// Import a previously-exported encrypted configuration file.
    Import { input: PathBuf },
    /// List saved SSH keys (public parts only).
    Keys,
    /// Change the page access password.
    ResetPassword,
    /// Print the configuration store status.
    Status,
    /// List configured servers (without passwords).
    Servers,
    /// Print the version of the sshweb server.
    Version,
}

#[derive(Debug, PartialEq, Eq)]
enum CliOutcome {
    Run(Args),
    Help,
    Version,
}

const HELP_TEXT: &str = "\
A browser-based web SSH terminal and remote file manager.

Usage: sshweb [OPTIONS] [COMMAND]

Commands:
  export [-o <FILE>]   Export the encrypted configuration (defaults to stdout)
  import <FILE>        Import and replace the encrypted configuration
  keys                 List saved SSH keys (prompts for access password)
  reset-password       Reset the access password (re-encrypts all settings)
  status               Show configuration store status
  servers              List configured servers (prompts for access password)
  version              Print version

Options:
  -p, --port <PORT>          Port to listen on [default: 2223]
      --listen <IP>          IP address to listen on [default: ::]
      --shell <CMD>          Command used to spawn local terminal shells
      --config <PATH>        Path to the encrypted configuration file
      --tls-cert <PATH>      PEM TLS certificate (requires --tls-key)
      --tls-key <PATH>       PEM TLS private key (requires --tls-cert)
      --session-ttl <SECS>   Idle session timeout in seconds [default: 1800]
  -d, --detach               Run detached in the background
      --log <PATH>           Log file for -d [default: sshweb.log]
  -h, --help                 Print help
  -V, --version              Print version";

fn parse_args_from<I, T>(iter: I) -> std::result::Result<CliOutcome, String>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    let mut parser = lexopt::Parser::from_iter(iter);
    let mut args = Args {
        command: None,
        port: 2223,
        listen: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        shell: None,
        config: None,
        tls_cert: None,
        tls_key: None,
        session_ttl: None,
        detach: false,
        log: None,
    };

    while let Some(arg) = parser.next().map_err(|e| e.to_string())? {
        match arg {
            Short('h') | Long("help") => return Ok(CliOutcome::Help),
            Short('V') | Long("version") => return Ok(CliOutcome::Version),
            Short('p') | Long("port") => {
                args.port = parser
                    .value()
                    .map_err(|e| e.to_string())?
                    .parse()
                    .map_err(|e: lexopt::Error| e.to_string())?;
            }
            Long("listen") => {
                args.listen = parser
                    .value()
                    .map_err(|e| e.to_string())?
                    .parse()
                    .map_err(|e: lexopt::Error| e.to_string())?;
            }
            Long("shell") => {
                args.shell = Some(
                    parser
                        .value()
                        .map_err(|e| e.to_string())?
                        .string()
                        .map_err(|e| e.to_string())?,
                );
            }
            Long("config") => {
                args.config = Some(PathBuf::from(parser.value().map_err(|e| e.to_string())?));
            }
            Long("tls-cert") => {
                args.tls_cert = Some(PathBuf::from(parser.value().map_err(|e| e.to_string())?));
            }
            Long("tls-key") => {
                args.tls_key = Some(PathBuf::from(parser.value().map_err(|e| e.to_string())?));
            }
            Long("session-ttl") => {
                args.session_ttl = Some(
                    parser
                        .value()
                        .map_err(|e| e.to_string())?
                        .parse()
                        .map_err(|e: lexopt::Error| e.to_string())?,
                );
            }
            Short('d') | Long("detach") => {
                args.detach = true;
            }
            Long("log") => {
                args.log = Some(PathBuf::from(parser.value().map_err(|e| e.to_string())?));
            }
            Value(val) => {
                let sub = val.string().map_err(|e| e.to_string())?;
                args.command = Some(match sub.as_str() {
                    "export" => {
                        let mut output = None;
                        while let Some(sub_arg) = parser.next().map_err(|e| e.to_string())? {
                            match sub_arg {
                                Short('h') | Long("help") => return Ok(CliOutcome::Help),
                                Short('o') | Long("output") => {
                                    output = Some(PathBuf::from(
                                        parser.value().map_err(|e| e.to_string())?,
                                    ));
                                }
                                Long("config") => {
                                    args.config = Some(PathBuf::from(
                                        parser.value().map_err(|e| e.to_string())?,
                                    ));
                                }
                                other => return Err(other.unexpected().to_string()),
                            }
                        }
                        Command::Export { output }
                    }
                    "import" => {
                        let mut input = None;
                        while let Some(sub_arg) = parser.next().map_err(|e| e.to_string())? {
                            match sub_arg {
                                Short('h') | Long("help") => return Ok(CliOutcome::Help),
                                Long("config") => {
                                    args.config = Some(PathBuf::from(
                                        parser.value().map_err(|e| e.to_string())?,
                                    ));
                                }
                                Value(v) if input.is_none() => input = Some(PathBuf::from(v)),
                                other => return Err(other.unexpected().to_string()),
                            }
                        }
                        let Some(input) = input else {
                            return Err("missing required argument <FILE> for `import`".into());
                        };
                        Command::Import { input }
                    }
                    "keys" | "reset-password" | "status" | "servers" | "version" => {
                        while let Some(sub_arg) = parser.next().map_err(|e| e.to_string())? {
                            match sub_arg {
                                Short('h') | Long("help") => return Ok(CliOutcome::Help),
                                Long("config") => {
                                    args.config = Some(PathBuf::from(
                                        parser.value().map_err(|e| e.to_string())?,
                                    ));
                                }
                                other => return Err(other.unexpected().to_string()),
                            }
                        }
                        match sub.as_str() {
                            "keys" => Command::Keys,
                            "reset-password" => Command::ResetPassword,
                            "status" => Command::Status,
                            "servers" => Command::Servers,
                            "version" => Command::Version,
                            _ => unreachable!(),
                        }
                    }
                    other => return Err(format!("unrecognized subcommand '{other}'")),
                });
                break;
            }
            other => return Err(other.unexpected().to_string()),
        }
    }

    if args.log.is_some() && !args.detach {
        return Err("the '--log' option requires '-d' / '--detach'".into());
    }

    Ok(CliOutcome::Run(args))
}

enum StartOutcome {
    Exit,
    Restart(sshweb_server::RestartRequest),
}

struct LaunchContext {
    detached: bool,
    restarted_from: Option<String>,
}

#[tokio::main]
async fn start(args: Args, launch: LaunchContext) -> Result<StartOutcome> {
    let started_at = Instant::now();
    let pid = std::process::id();
    let version = env!("CARGO_PKG_VERSION");
    let addr = SocketAddr::new(args.listen, args.port);
    let tls_enabled = args.tls_cert.is_some() && args.tls_key.is_some();
    let config_display = args
        .config
        .clone()
        .unwrap_or_else(sshweb_server::ConfigStore::default_path);
    let mode = if launch.detached {
        "detached"
    } else {
        "foreground"
    };

    if let Some(prev) = launch.restarted_from.as_deref() {
        info!(
            pid,
            version,
            previous_version = prev,
            mode,
            addr = %addr,
            tls = tls_enabled,
            config = %config_display.display(),
            session_ttl = args.session_ttl.unwrap_or(1800),
            "server restarted"
        );
    } else {
        info!(
            pid,
            version,
            mode,
            addr = %addr,
            tls = tls_enabled,
            config = %config_display.display(),
            session_ttl = args.session_ttl.unwrap_or(1800),
            "server starting"
        );
    }

    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sighup = signal(SignalKind::hangup())?;

    let mut options = ServerOptions::default();
    options.shell = args.shell;
    options.config_path = args.config;
    options.session_ttl = args.session_ttl;
    options.tls_cert = args.tls_cert.clone();
    options.tls_key = args.tls_key.clone();

    // Warn when serving plaintext on a non-loopback interface without TLS
    // (安全审查 M2): the auth cookie and all terminal content then travel in
    // cleartext over the network.
    if args.tls_cert.is_none() && args.tls_key.is_none() && !(args.listen.is_loopback()) {
        warn!(
            listen = %args.listen,
            "正在以明文 HTTP 监听非回环地址，页面访问密码与终端内容将明文传输；建议用 `--tls-cert` / `--tls-key` 启用 HTTPS，或仅监听 127.0.0.1/::1"
        );
    }

    let server = Server::new(options)?;

    // First-boot: print the one-time setup key so the operator can log in and
    // set the access password. It goes to stdout (the log file under `-d`),
    // never over the network.
    if let Some(key) = server.setup_key() {
        println!("====================================================");
        println!("首次启动:请在浏览器打开本服务,使用下面的安装密钥登录,");
        println!("登录后将强制设置访问密码。此密钥仅打印一次,请妥善保存。");
        println!("安装密钥: {key}");
        println!("====================================================");
    }

    let serve_task = server.bind(&addr);
    tokio::pin!(serve_task);

    let (outcome, stop_reason) = loop {
        tokio::select! {
            res = &mut serve_task => {
                let uptime_secs = started_at.elapsed().as_secs();
                match res {
                    Ok(()) => {
                        warn!(pid, uptime_secs, "server listener exited unexpectedly");
                        return Ok(StartOutcome::Exit);
                    }
                    Err(err) => {
                        return Err(err);
                    }
                }
            }
            Some(()) = sigterm.recv() => {
                let uptime_secs = started_at.elapsed().as_secs();
                info!(pid, signal = "SIGTERM", uptime_secs, "received shutdown signal, stopping server...");
                server.shutdown();
                break (StartOutcome::Exit, "SIGTERM");
            }
            Some(()) = sigint.recv() => {
                let uptime_secs = started_at.elapsed().as_secs();
                info!(pid, signal = "SIGINT", uptime_secs, "received shutdown signal, stopping server...");
                server.shutdown();
                break (StartOutcome::Exit, "SIGINT");
            }
            Some(()) = sighup.recv() => {
                let uptime_secs = started_at.elapsed().as_secs();
                if launch.detached {
                    warn!(pid, signal = "SIGHUP", uptime_secs, "received SIGHUP in detached mode, ignoring");
                    continue;
                }
                warn!(pid, signal = "SIGHUP", uptime_secs, "received SIGHUP, stopping server...");
                server.shutdown();
                break (StartOutcome::Exit, "SIGHUP");
            }
            req = server.wait_restart() => {
                let uptime_secs = started_at.elapsed().as_secs();
                info!(
                    pid,
                    exe = %req.exe_path.display(),
                    uptime_secs,
                    "shutting down for in-place binary restart..."
                );
                server.shutdown();
                break (StartOutcome::Restart(req), "upgrade");
            }
        }
    };

    // Wait briefly for the listener and in-flight HTTP responses to finish
    // gracefully; bound the wait on upgrade so a lingering download stream
    // cannot stall the restart indefinitely.
    match outcome {
        StartOutcome::Restart(req) => {
            if tokio::time::timeout(std::time::Duration::from_secs(3), serve_task)
                .await
                .is_err()
            {
                warn!(
                    pid,
                    "graceful drain timed out after 3s, proceeding with restart"
                );
            }
            info!(
                pid,
                exe = %req.exe_path.display(),
                uptime_secs = started_at.elapsed().as_secs(),
                "server shutdown complete, restarting..."
            );
            Ok(StartOutcome::Restart(req))
        }
        StartOutcome::Exit => {
            serve_task.await?;
            info!(
                pid,
                reason = stop_reason,
                uptime_secs = started_at.elapsed().as_secs(),
                "server stopped"
            );
            Ok(StartOutcome::Exit)
        }
    }
}

/// Run an `export` / `import` config subcommand (no server started).
fn run_config_command(args: &Args) -> Result<()> {
    let Some(cmd) = &args.command else {
        return Ok(());
    };
    // The config path is required for export/import; fall back to the server's
    // default path so `sshweb-server export` works without --config.
    let path = args
        .config
        .clone()
        .unwrap_or_else(sshweb_server::ConfigStore::default_path);
    let store = sshweb_server::ConfigStore::new(path)?;

    match cmd {
        Command::Export { output } => {
            let bytes = store.export_backup()?;
            match output {
                Some(out) => {
                    std::fs::write(out, &bytes)
                        .with_context(|| format!("write export file {}", out.display()))?;
                    println!("导出配置到 {}", out.display());
                }
                None => {
                    // Write raw bytes to stdout (no trailing newline, so the
                    // file can be piped straight into `import`).
                    let mut stdout = std::io::stdout().lock();
                    stdout.write_all(&bytes)?;
                    stdout.flush()?;
                }
            }
        }
        Command::Import { input } => {
            let mut bytes = Vec::new();
            std::fs::File::open(input)
                .with_context(|| format!("open import file {}", input.display()))?
                .read_to_end(&mut bytes)?;
            store.import_backup(&bytes)?;
            println!("已导入配置(重启服务后用备份的访问密码登录)");
        }
        Command::Keys => {
            let password = read_password("访问密码: ")?;
            let settings = store.decrypt(&password)?;
            if settings.keys.is_empty() {
                println!("暂无保存的 SSH 密钥");
            } else {
                println!("{:<20} {:<16} 指纹", "ID", "名称");
                for k in &settings.keys {
                    println!("{:<20} {:<16} {}", k.id, k.name, k.fingerprint);
                }
            }
        }
        Command::ResetPassword => {
            let old = read_password("当前访问密码: ")?;
            let new = read_password("新访问密码: ")?;
            let confirm = read_password("确认新访问密码: ")?;
            if new != confirm {
                anyhow::bail!("两次输入的新密码不一致");
            }
            store.reencrypt(&old, &new)?;
            println!("访问密码已重置(重启服务后用新密码登录)");
        }
        Command::Status => match store.status() {
            Some(st) => {
                println!("配置文件: {}", st.path);
                println!("访问密码: 已设置");
                println!("服务器:   {}", st.server_count);
                println!("密钥:     {}", st.key_count);
            }
            None => {
                println!("配置文件: {}", store.path().display());
                println!("访问密码: 未设置(首次访问网页时设置)");
            }
        },
        Command::Servers => {
            let password = read_password("访问密码: ")?;
            let rows = store.servers(&password)?;
            if rows.is_empty() {
                println!("暂无已配置的服务器");
            } else {
                println!(
                    "{:<16} {:<16} {:<32} {:<8} {:<12} {:<8} 认证",
                    "ID", "名称", "主机", "端口", "用户名", "方式"
                );
                for r in &rows {
                    println!(
                        "{:<16} {:<16} {:<32} {:<8} {:<12} {:<8} {}",
                        r.id,
                        r.name,
                        r.host,
                        r.port,
                        r.username,
                        r.auth,
                        match &r.key_id {
                            Some(k) => format!("密钥 {}", k),
                            None if r.has_password => "密码".into(),
                            None => "无凭据".into(),
                        }
                    );
                }
            }
        }
        Command::Version => {
            println!("sshweb {}", env!("CARGO_PKG_VERSION"));
        }
    }
    Ok(())
}

/// Prompt for a password. Uses an echo-off prompt on a terminal; falls back to
/// reading a line from stdin (so `echo pass | sshweb keys` works in scripts).
fn read_password(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    if std::io::stdin().is_terminal() {
        print!("{prompt}");
        std::io::stdout().flush()?;
        Ok(rpassword::read_password()?)
    } else {
        let mut line = String::new();
        std::io::stdin().lock().read_line(&mut line)?;
        Ok(line.trim().to_string())
    }
}

/// Detach the server into the background: fork, start a new session (no
/// controlling terminal) and redirect stdio so the launching shell prompt
/// returns immediately. In the daemon, stdin is read from `/dev/null` and
/// stdout/stderr are appended to `log` (default `sshweb.log` in the working
/// directory), so background logs stay inspectable. The parent process exits
/// with success once the fork is complete; only the child returns `Ok`.
///
/// Must run **before** the tokio runtime is built and tracing is initialised:
/// the child's stderr redirect must be in place before the logger probes
/// whether stderr is a terminal (otherwise the daemon log would carry ANSI
/// colour codes). Forking single-threaded (pre-runtime) is also the only safe
/// place to fork.
fn daemonize(log: Option<PathBuf>) -> Result<()> {
    use nix::unistd::{dup2_stderr, dup2_stdin, dup2_stdout, fork, setsid, ForkResult};

    match unsafe { fork() }.context("fork 失败")? {
        ForkResult::Parent { .. } => {
            // Hand the terminal back to the launching shell.
            std::process::exit(0);
        }
        ForkResult::Child => {
            setsid().context("setsid 失败")?;
            use std::os::unix::fs::OpenOptionsExt;

            let log_path = log.unwrap_or_else(|| PathBuf::from("sshweb.log"));
            let log_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .mode(0o600)
                .open(&log_path)
                .with_context(|| format!("打开日志文件 {} 失败", log_path.display()))?;
            let devnull = std::fs::File::open("/dev/null").context("打开 /dev/null 失败")?;
            // stdin from /dev/null; stdout + stderr appended to the log file.
            dup2_stdin(&devnull).context("重定向 stdin 失败")?;
            dup2_stdout(&log_file).context("重定向 stdout 失败")?;
            dup2_stderr(&log_file).context("重定向 stderr 失败")?;
            // Dropping the original `File` handles closes their fds cleanly
            // (fds 0/1/2 now own the duplicated descriptors).
            drop(devnull);
            drop(log_file);
            // Mark detached mode in the environment so even after an in-place
            // `execv` restart (which strips `-d`), the new process still knows
            // it is running detached.
            std::env::set_var(DETACHED_ENV, "1");
            Ok(())
        }
    }
}

/// Parse a global log level from `RUST_LOG` (e.g. `debug`, `warn`, or
/// `crate=debug`), defaulting to `INFO`. Avoids pulling `env-filter` / `regex`
/// into the binary (~270 KiB `.text`).
fn max_log_level() -> tracing::level_filters::LevelFilter {
    use std::str::FromStr;

    use tracing::level_filters::LevelFilter;

    let Ok(raw) = std::env::var("RUST_LOG") else {
        return LevelFilter::INFO;
    };
    let token = raw
        .split(',')
        .next()
        .unwrap_or("")
        .rsplit('=')
        .next()
        .unwrap_or("")
        .trim();
    LevelFilter::from_str(token).unwrap_or(LevelFilter::INFO)
}

/// Fixed UTC+8 offset for Beijing Time (China Standard Time has no DST).
const BEIJING_OFFSET_SECS: i64 = 8 * 3600;

/// Convert days since 1970-01-01 (Unix epoch) into a proleptic Gregorian
/// `(year, month, day)` triple using Howard Hinnant's civil calendar algorithm.
fn civil_from_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

/// Format a [`SystemTime`] as an RFC 3339 Beijing Time (`+08:00`) timestamp
/// with millisecond precision (`YYYY-MM-DDTHH:MM:SS.mmm+08:00`).
fn format_beijing_time(time: SystemTime, out: &mut impl fmt::Write) -> fmt::Result {
    let (unix_secs, millis) = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_millis()),
        Err(err) => {
            let d = err.duration();
            if d.subsec_nanos() == 0 {
                (-(d.as_secs() as i64), 0)
            } else {
                (
                    -(d.as_secs() as i64) - 1,
                    (1_000 - d.subsec_millis()) % 1_000,
                )
            }
        }
    };
    let cst_secs = unix_secs + BEIJING_OFFSET_SECS;
    let days = cst_secs.div_euclid(86_400);
    let secs_of_day = cst_secs.rem_euclid(86_400) as u32;
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    write!(
        out,
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}+08:00"
    )
}

/// Zero-dependency tracing timer that always emits Beijing Time (`+08:00`).
struct BeijingTimer;

impl tracing_subscriber::fmt::time::FormatTime for BeijingTimer {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> fmt::Result {
        format_beijing_time(SystemTime::now(), w)
    }
}

/// Initialise the tracing subscriber (stderr; timestamps in Beijing Time
/// `+08:00`; ANSI colours enabled only when stderr is an interactive terminal
/// so redirected daemon logs stay clean plain text).
fn init_tracing() {
    tracing_subscriber::fmt()
        .with_timer(BeijingTimer)
        .with_ansi(std::io::stderr().is_terminal())
        .with_max_level(max_log_level())
        .with_writer(std::io::stderr)
        .init();
}

/// Log unexpected panics through tracing (with Beijing timestamp and PID)
/// before the process aborts, so crashes leave a clear diagnostic entry in the
/// log file whenever panic hooks are active.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            *s
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.as_str()
        } else {
            "non-string panic payload"
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("unnamed");
        error!(
            pid = std::process::id(),
            thread = thread_name,
            location = %location,
            payload = %payload,
            "fatal panic, process aborting"
        );
        let _ = std::io::stderr().flush();
    }));
}

fn main() -> ExitCode {
    let args = match parse_args_from(std::env::args_os()) {
        Ok(CliOutcome::Run(args)) => args,
        Ok(CliOutcome::Help) => {
            println!("{HELP_TEXT}");
            return ExitCode::SUCCESS;
        }
        Ok(CliOutcome::Version) => {
            println!("sshweb {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("error: {err}\n\nFor more information, try '--help'.");
            return ExitCode::from(2);
        }
    };

    // Config subcommands (export/import/keys/...) run in the foreground and
    // never start the server, so `-d` does not apply to them.
    if args.command.is_some() {
        init_tracing();
        return match run_config_command(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                error!("{err:?}");
                ExitCode::FAILURE
            }
        };
    }

    // Server run: `-d` detaches into the background before tracing is set up,
    // so the daemon's logs land in the redirect target (plain text, no ANSI).
    if args.detach {
        if let Err(err) = daemonize(args.log.clone()) {
            eprintln!("无法后台启动: {err:#}");
            return ExitCode::FAILURE;
        }
    }

    // Consume restart marker while still single-threaded (before Tokio starts).
    let restarted_from = std::env::var(RESTARTED_FROM_ENV).ok();
    if restarted_from.is_some() {
        std::env::remove_var(RESTARTED_FROM_ENV);
    }
    let detached = args.detach || std::env::var(DETACHED_ENV).is_ok();

    init_tracing();
    install_panic_hook();

    match start(
        args,
        LaunchContext {
            detached,
            restarted_from,
        },
    ) {
        Ok(StartOutcome::Exit) => {
            let _ = std::io::stderr().flush();
            ExitCode::SUCCESS
        }
        Ok(StartOutcome::Restart(req)) => {
            // Tokio runtime has completely shut down here; exec the newly
            // installed binary in-place (preserving PID, session and log fds).
            if let Err(err) = sshweb_server::exec_restart(&req.exe_path, req.backup_path.as_deref())
            {
                error!(pid = std::process::id(), "{err:?}");
                let _ = std::io::stderr().flush();
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            error!(pid = std::process::id(), "{err:?}");
            let _ = std::io::stderr().flush();
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_server_flags_parse() {
        let CliOutcome::Run(args) = parse_args_from([
            "sshweb",
            "--listen",
            "0.0.0.0",
            "-p",
            "40009",
            "-d",
            "--log",
            "/tmp/a.log",
            "--session-ttl",
            "600",
            "--shell",
            "/bin/bash",
            "--config",
            "/tmp/c.enc",
        ])
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(args.listen, "0.0.0.0".parse::<IpAddr>().unwrap());
        assert_eq!(args.port, 40009);
        assert!(args.detach);
        assert_eq!(args.log, Some(PathBuf::from("/tmp/a.log")));
        assert_eq!(args.session_ttl, Some(600));
        assert_eq!(args.shell.as_deref(), Some("/bin/bash"));
        assert_eq!(args.config, Some(PathBuf::from("/tmp/c.enc")));
        assert!(args.command.is_none());
    }

    #[test]
    fn log_requires_detach() {
        let err = parse_args_from(["sshweb", "--log", "/tmp/a.log"]).unwrap_err();
        assert!(err.contains("--detach"), "got: {err}");
    }

    #[test]
    fn subcommands_accept_config_before_or_after() {
        let CliOutcome::Run(args) =
            parse_args_from(["sshweb", "--config", "/a.enc", "export", "-o", "/b.enc"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(args.config, Some(PathBuf::from("/a.enc")));
        assert_eq!(
            args.command,
            Some(Command::Export {
                output: Some(PathBuf::from("/b.enc"))
            })
        );

        let CliOutcome::Run(args) =
            parse_args_from(["sshweb", "import", "--config", "/a.enc", "/b.enc"]).unwrap()
        else {
            panic!("expected Run");
        };
        assert_eq!(args.config, Some(PathBuf::from("/a.enc")));
        assert_eq!(
            args.command,
            Some(Command::Import {
                input: PathBuf::from("/b.enc")
            })
        );
    }

    #[test]
    fn help_and_version_flags() {
        assert_eq!(
            parse_args_from(["sshweb", "-V"]).unwrap(),
            CliOutcome::Version
        );
        assert_eq!(
            parse_args_from(["sshweb", "--help"]).unwrap(),
            CliOutcome::Help
        );
        let CliOutcome::Run(args) = parse_args_from(["sshweb", "version"]).unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(args.command, Some(Command::Version));
    }

    #[test]
    fn beijing_time_formats_utc_plus_8_and_boundaries() {
        use std::time::Duration;

        let fmt = |secs: u64, millis: u64| {
            let mut s = String::new();
            format_beijing_time(
                UNIX_EPOCH + Duration::from_secs(secs) + Duration::from_millis(millis),
                &mut s,
            )
            .unwrap();
            s
        };

        // Unix epoch 1970-01-01T00:00:00Z -> 1970-01-01T08:00:00.000+08:00
        assert_eq!(fmt(0, 0), "1970-01-01T08:00:00.000+08:00");
        // Leap day 2024-02-29T16:00:00.123Z -> 2024-03-01T00:00:00.123+08:00
        assert_eq!(fmt(1_709_222_400, 123), "2024-03-01T00:00:00.123+08:00");
        // Leap day 2024-02-29T15:59:59.999Z -> 2024-02-29T23:59:59.999+08:00
        assert_eq!(fmt(1_709_222_399, 999), "2024-02-29T23:59:59.999+08:00");
        // Year rollover 2025-12-31T23:59:59.500Z ->
        // 2026-01-01T07:59:59.500+08:00
        assert_eq!(fmt(1_767_225_599, 500), "2026-01-01T07:59:59.500+08:00");
        // Century leap 2000-02-29T00:00:00Z -> 2000-02-29T08:00:00.000+08:00
        assert_eq!(fmt(951_782_400, 0), "2000-02-29T08:00:00.000+08:00");
        // Century non-leap 2100-03-01T00:00:00Z ->
        // 2100-03-01T08:00:00.000+08:00
        assert_eq!(fmt(4_107_542_400, 0), "2100-03-01T08:00:00.000+08:00");
    }
}
