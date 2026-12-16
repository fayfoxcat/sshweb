//! Operations & governance HTTP endpoints:
//! - `POST /api/ops/batch-exec`   — run one command concurrently across
//!   selected hosts
//! - `POST /api/ops/health-check` — batch reachability + latency +
//!   CPU/MEM/Disk/Load probe
//! - `GET/POST /api/forwards`, `DELETE /api/forwards/{id}` — SSH `-L` / `-R`
//!   port forwards
//! - `GET /api/audit`             — recent audit log entries (or `?download=1`
//!   JSONL)
//! - `GET /api/sessions`, `DELETE /api/sessions/auth/{id}`, `DELETE
//!   /api/sessions/term/{name}`
//! - `GET /api/totp/setup`, `POST /api/totp/enable`, `POST /api/totp/disable`
//! - `POST /api/config/export-file`, `POST /api/config/import-file`

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::auth::cookie_header;
use super::{config_error_response, error_response, error_response_host_key, require_auth};
use crate::forward::CreateForwardRequest;
use crate::tls::PeerInfo;
use crate::web::protocol::ServerConfig;
use crate::ServerState;

/// Hard cap on hosts per batch-exec or health-check request.
const MAX_BATCH_HOSTS: usize = 64;
/// Bounded concurrency for parallel SSH connections during batch ops.
const MAX_BATCH_CONCURRENCY: usize = 8;
/// Max bytes captured per stream (stdout/stderr) per host in batch-exec.
const MAX_BATCH_OUTPUT_BYTES: usize = 64 * 1024;
/// Max encrypted config backup upload size (16 MiB).
const MAX_BACKUP_UPLOAD_BYTES: usize = 16 * 1024 * 1024;

fn peer_ip(addr: &PeerInfo) -> String {
    addr.0.ip().to_string()
}

// ---- Batch command execution -----------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BatchExecRequest {
    /// Target server ids (and/or `"local"` for this machine).
    targets: Vec<String>,
    /// Shell command to execute on every target.
    command: String,
    /// Optional per-host timeout in seconds (clamped to 5..=60, default 20).
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BatchExecItem {
    id: String,
    name: String,
    ok: bool,
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    truncated: bool,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub(crate) async fn post_batch_exec(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<BatchExecRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let command = req.command.trim().to_string();
    if command.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "命令不能为空");
    }
    if req.targets.is_empty() || req.targets.len() > MAX_BATCH_HOSTS {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("目标数量须在 1 到 {MAX_BATCH_HOSTS} 之间"),
        );
    }
    let timeout = Duration::from_secs(req.timeout_secs.unwrap_or(20).clamp(5, 60));
    let settings = match state.config().settings(cookie_header(&headers)) {
        Ok(s) => s,
        Err(err) => return config_error_response(err),
    };
    let config = state.config();
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_BATCH_CONCURRENCY));
    let mut handles = Vec::with_capacity(req.targets.len());

    for target_id in req.targets {
        let cmd = command.clone();
        let sem = Arc::clone(&sem);
        let config = Arc::clone(&config);
        if target_id == "local" {
            let local_name = if settings.local.name.trim().is_empty() {
                "本机".to_string()
            } else {
                settings.local.name.trim().to_string()
            };
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                run_local_exec(target_id, local_name, &cmd, timeout).await
            }));
            continue;
        }
        let Some(row) = settings.servers.iter().find(|s| s.id == target_id) else {
            handles.push(tokio::spawn(async move {
                BatchExecItem {
                    id: target_id,
                    name: "未知服务器".into(),
                    ok: false,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    duration_ms: 0,
                    error: Some("服务器不存在".into()),
                }
            }));
            continue;
        };
        let mut server = row.config.clone();
        let name = server.name.clone();
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let started = Instant::now();
            if let Err(err) = config.resolve_auth(&mut server) {
                return BatchExecItem {
                    id: target_id,
                    name,
                    ok: false,
                    exit_code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(err.to_string()),
                };
            }
            run_remote_exec(target_id, name, &server, &config, &cmd, timeout, started).await
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            results.push(item);
        }
    }
    let ok_count = results.iter().filter(|r| r.ok).count();
    state.audit().record(
        peer_ip(&addr),
        "ops.batch_exec",
        format!("{} 台主机", results.len()),
        format!("成功 {ok_count}/{} | {command}", results.len()),
        ok_count == results.len(),
    );
    Json(results).into_response()
}

async fn run_local_exec(id: String, name: String, cmd: &str, timeout: Duration) -> BatchExecItem {
    let started = Instant::now();
    let cmd_owned = cmd.to_string();
    let res = tokio::task::spawn_blocking(
        move || -> anyhow::Result<(Option<i32>, Vec<u8>, Vec<u8>, bool, bool)> {
            use std::io::Read;
            use std::process::{Command, Stdio};

            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(&cmd_owned)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;

            let mut stdout_pipe = child.stdout.take();
            let mut stderr_pipe = child.stderr.take();

            let out_thread = std::thread::spawn(move || -> (Vec<u8>, bool) {
                let mut buf = Vec::new();
                let mut truncated = false;
                if let Some(ref mut r) = stdout_pipe {
                    let mut tmp = [0u8; 8192];
                    while let Ok(n) = r.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        let remain = MAX_BATCH_OUTPUT_BYTES.saturating_sub(buf.len());
                        if remain > 0 {
                            let take = remain.min(n);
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
            let err_thread = std::thread::spawn(move || -> (Vec<u8>, bool) {
                let mut buf = Vec::new();
                let mut truncated = false;
                if let Some(ref mut r) = stderr_pipe {
                    let mut tmp = [0u8; 8192];
                    while let Ok(n) = r.read(&mut tmp) {
                        if n == 0 {
                            break;
                        }
                        let remain = MAX_BATCH_OUTPUT_BYTES.saturating_sub(buf.len());
                        if remain > 0 {
                            let take = remain.min(n);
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
                std::thread::sleep(Duration::from_millis(20));
            };

            let (stdout, out_trunc) = out_thread.join().unwrap_or_default();
            let (stderr, err_trunc) = err_thread.join().unwrap_or_default();
            Ok((
                status.and_then(|s| s.code()),
                stdout,
                stderr,
                out_trunc || err_trunc,
                timed_out,
            ))
        },
    )
    .await;

    match res {
        Ok(Ok((code, stdout, stderr, truncated, timed_out))) => {
            if timed_out {
                BatchExecItem {
                    id,
                    name,
                    ok: false,
                    exit_code: None,
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    truncated,
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(format!("命令执行超时（{}s）", timeout.as_secs())),
                }
            } else {
                BatchExecItem {
                    id,
                    name,
                    ok: code == Some(0),
                    exit_code: code,
                    stdout: String::from_utf8_lossy(&stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&stderr).into_owned(),
                    truncated,
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: None,
                }
            }
        }
        Ok(Err(err)) => BatchExecItem {
            id,
            name,
            ok: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(err.to_string()),
        },
        Err(err) => BatchExecItem {
            id,
            name,
            ok: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(err.to_string()),
        },
    }
}

async fn run_remote_exec(
    id: String,
    name: String,
    server: &ServerConfig,
    config: &crate::config::ConfigStore,
    cmd: &str,
    timeout: Duration,
    started: Instant,
) -> BatchExecItem {
    let handle = match crate::ssh::connect(server, Some(config)).await {
        Ok(h) => h,
        Err(err) => {
            return BatchExecItem {
                id,
                name,
                ok: false,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(err.to_string()),
            };
        }
    };
    let res = crate::ssh::exec_capture(&handle, cmd, MAX_BATCH_OUTPUT_BYTES, timeout).await;
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    match res {
        Ok(out) => {
            let code = out.exit_code.map(|c| c as i32);
            BatchExecItem {
                id,
                name,
                ok: code.unwrap_or(0) == 0,
                exit_code: code,
                stdout: out.stdout,
                stderr: out.stderr,
                truncated: out.truncated,
                duration_ms: started.elapsed().as_millis() as u64,
                error: None,
            }
        }
        Err(err) => BatchExecItem {
            id,
            name,
            ok: false,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(err.to_string()),
        },
    }
}

// ---- Batch health check ----------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HealthCheckRequest {
    /// Optional subset of server ids; empty = check all saved servers + local.
    #[serde(default)]
    targets: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthCheckItem {
    id: String,
    name: String,
    target: String,
    ok: bool,
    latency_ms: u64,
    cpu: Option<f64>,
    memory: Option<f64>,
    disk: Option<f64>,
    load: String,
    uptime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

const HEALTH_PROBE_CMD: &str = concat!(
    "awk '",
    "FILENAME ~ /\\/meminfo$/ && /^MemTotal:/ { mt=$2 } ",
    "FILENAME ~ /\\/meminfo$/ && /^MemAvailable:/ { ma=$2; has=1 } ",
    "FILENAME ~ /\\/meminfo$/ && /^MemFree:/ { mf=$2 } ",
    "FILENAME ~ /\\/loadavg$/ { ld=$1\" \"$2\" \"$3 } ",
    "FILENAME ~ /\\/uptime$/ { up=int($1) } ",
    "END { if (!has) ma=mf; if (mt>0) printf \"MEM %.1f\\n\", (mt-ma)*100/mt; ",
    "printf \"LOAD %s\\nUP %d\\n\", ld, up }' /proc/meminfo /proc/loadavg /proc/uptime \
     2>/dev/null; ",
    "df -P / 2>/dev/null | awk 'NR==2 { printf \"DISK %s\\n\", $5 }'"
);

pub(crate) async fn post_health_check(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<HealthCheckRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let settings = match state.config().settings(cookie_header(&headers)) {
        Ok(s) => s,
        Err(err) => return config_error_response(err),
    };
    let filter: Option<std::collections::HashSet<&str>> = if req.targets.is_empty() {
        None
    } else {
        Some(req.targets.iter().map(String::as_str).collect())
    };
    let config = state.config();
    let sem = Arc::new(tokio::sync::Semaphore::new(MAX_BATCH_CONCURRENCY));
    let mut handles = Vec::new();

    if filter.as_ref().is_none_or(|f| f.contains("local")) {
        let local_name = if settings.local.name.trim().is_empty() {
            "本机".to_string()
        } else {
            settings.local.name.trim().to_string()
        };
        let state_clone = Arc::clone(&state);
        handles.push(tokio::spawn(async move {
            let started = Instant::now();
            let sample = tokio::task::spawn_blocking(move || state_clone.stats().sample())
                .await
                .ok();
            let uptime = tokio::task::spawn_blocking(local_uptime_str)
                .await
                .unwrap_or_default();
            match sample {
                Some(s) => HealthCheckItem {
                    id: "local".into(),
                    name: local_name,
                    target: "local".into(),
                    ok: true,
                    latency_ms: started.elapsed().as_millis() as u64,
                    cpu: Some(s.cpu),
                    memory: Some(s.memory),
                    disk: Some(s.disk),
                    load: s.load,
                    uptime,
                    error: None,
                },
                None => HealthCheckItem {
                    id: "local".into(),
                    name: local_name,
                    target: "local".into(),
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    cpu: None,
                    memory: None,
                    disk: None,
                    load: String::new(),
                    uptime: String::new(),
                    error: Some("读取本机状态失败".into()),
                },
            }
        }));
    }

    for row in settings.servers.iter().take(MAX_BATCH_HOSTS) {
        if let Some(ref f) = filter {
            if !f.contains(row.id.as_str()) {
                continue;
            }
        }
        let id = row.id.clone();
        let mut server = row.config.clone();
        let name = server.name.clone();
        let target = server.target_key();
        let config = Arc::clone(&config);
        let sem = Arc::clone(&sem);
        handles.push(tokio::spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let started = Instant::now();
            if let Err(err) = config.resolve_auth(&mut server) {
                return HealthCheckItem {
                    id,
                    name,
                    target,
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    cpu: None,
                    memory: None,
                    disk: None,
                    load: String::new(),
                    uptime: String::new(),
                    error: Some(err.to_string()),
                };
            }
            let handle = match crate::ssh::connect(&server, Some(&config)).await {
                Ok(h) => h,
                Err(err) => {
                    return HealthCheckItem {
                        id,
                        name,
                        target,
                        ok: false,
                        latency_ms: started.elapsed().as_millis() as u64,
                        cpu: None,
                        memory: None,
                        disk: None,
                        load: String::new(),
                        uptime: String::new(),
                        error: Some(err.to_string()),
                    };
                }
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let probe =
                crate::ssh::exec_capture(&handle, HEALTH_PROBE_CMD, 8192, Duration::from_secs(8))
                    .await;
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "")
                .await;
            let (mut memory, mut disk, mut load, mut uptime) =
                (None, None, String::new(), String::new());
            if let Ok(out) = probe {
                for line in out.stdout.lines() {
                    if let Some(v) = line.strip_prefix("MEM ") {
                        memory = v.trim().parse::<f64>().ok();
                    } else if let Some(v) = line.strip_prefix("DISK ") {
                        disk = v.trim().trim_end_matches('%').parse::<f64>().ok();
                    } else if let Some(v) = line.strip_prefix("LOAD ") {
                        load = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("UP ") {
                        if let Ok(secs) = v.trim().parse::<u64>() {
                            uptime = format_uptime(secs);
                        }
                    }
                }
            }
            HealthCheckItem {
                id,
                name,
                target,
                ok: true,
                latency_ms,
                cpu: None,
                memory,
                disk,
                load,
                uptime,
                error: None,
            }
        }));
    }

    let mut results = Vec::with_capacity(handles.len());
    for h in handles {
        if let Ok(item) = h.await {
            results.push(item);
        }
    }
    let ok_count = results.iter().filter(|r| r.ok).count();
    state.audit().record(
        peer_ip(&addr),
        "ops.health_check",
        format!("{} 台主机", results.len()),
        format!("在线 {ok_count}/{}", results.len()),
        true,
    );
    Json(results).into_response()
}

fn local_uptime_str() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/uptime") else {
        return String::new();
    };
    text.split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|secs| format_uptime(secs as u64))
        .unwrap_or_default()
}

fn format_uptime(secs: u64) -> String {
    let days = secs / 86400;
    let hours = (secs % 86400) / 3600;
    let mins = (secs % 3600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

// ---- SSH fixed port forwards (-L / -R) -------------------------------------

pub(crate) async fn list_forwards(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    Json(state.forwards().list().await).into_response()
}

pub(crate) async fn create_forward(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<CreateForwardRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let settings = match state.config().settings(cookie_header(&headers)) {
        Ok(s) => s,
        Err(err) => return config_error_response(err),
    };
    let Some(row) = settings.servers.iter().find(|s| s.id == req.server_id) else {
        return error_response(StatusCode::NOT_FOUND, "服务器不存在");
    };
    let mut server = row.config.clone();
    if let Err(err) = state.config().resolve_auth(&mut server) {
        return error_response(StatusCode::BAD_REQUEST, err.to_string());
    }
    let server_id = row.id.clone();
    match state.forwards().start(server_id, server, req).await {
        Ok(status) => {
            state.audit().record(
                peer_ip(&addr),
                "forward.start",
                &status.server_key,
                format!(
                    "{:?} {}:{} <-> {}:{}",
                    status.kind,
                    status.local_host,
                    status.local_port,
                    status.remote_host,
                    status.remote_port
                ),
                true,
            );
            Json(status).into_response()
        }
        Err(err) => {
            if let Some(mismatch) = err.downcast_ref::<crate::ssh::HostKeyChanged>() {
                return error_response_host_key(
                    StatusCode::BAD_GATEWAY,
                    mismatch.to_string(),
                    mismatch,
                );
            }
            error_response(StatusCode::BAD_REQUEST, err.to_string())
        }
    }
}

pub(crate) async fn delete_forward(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if state.forwards().stop(&id).await {
        state
            .audit()
            .record(peer_ip(&addr), "forward.stop", &id, "已停止端口转发", true);
        StatusCode::NO_CONTENT.into_response()
    } else {
        error_response(StatusCode::NOT_FOUND, "端口转发规则不存在")
    }
}

// ---- Audit log -------------------------------------------------------------

#[derive(Deserialize, Default)]
pub(crate) struct AuditQuery {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    download: Option<u8>,
}

pub(crate) async fn get_audit(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if query.download == Some(1) {
        let jsonl = state.audit().export_jsonl();
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"sshweb-audit.jsonl\"",
            )
            .body(Body::from(jsonl))
            .expect("valid audit download");
    }
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    Json(state.audit().recent(limit)).into_response()
}

// ---- Active sessions management --------------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionsOverview {
    auth_sessions: Vec<crate::config::AuthSessionInfo>,
    terminal_sessions: Vec<crate::state::TerminalSessionInfo>,
}

pub(crate) async fn get_sessions(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let auth_sessions = match state.config().list_auth_sessions(cookie_header(&headers)) {
        Ok(list) => list,
        Err(err) => return config_error_response(err),
    };
    let terminal_sessions = state.list_terminal_sessions();
    Json(SessionsOverview {
        auth_sessions,
        terminal_sessions,
    })
    .into_response()
}

pub(crate) async fn delete_auth_session(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match state
        .config()
        .revoke_auth_session(cookie_header(&headers), &id)
    {
        Ok(true) => {
            state.audit().record(
                peer_ip(&addr),
                "session.revoke_auth",
                &id,
                "强制下线登录会话",
                true,
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(StatusCode::NOT_FOUND, "登录会话不存在"),
        Err(err) => config_error_response(err),
    }
}

pub(crate) async fn delete_term_session(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if state.kill_terminal_session(&name) {
        state.audit().record(
            peer_ip(&addr),
            "session.kill_term",
            &name,
            "终止终端会话",
            true,
        );
        StatusCode::NO_CONTENT.into_response()
    } else {
        error_response(StatusCode::NOT_FOUND, "终端会话不存在")
    }
}

// ---- TOTP 2FA setup / enable / disable -------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TotpSetupResponse {
    enabled: bool,
    secret: String,
    otpauth_uri: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpEnableRequest {
    secret: String,
    code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TotpDisableRequest {
    password: String,
}

pub(crate) async fn get_totp_setup(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let enabled = state.config().totp_enabled();
    let secret = crate::totp::generate_secret();
    let otpauth_uri = crate::totp::otpauth_uri(&secret, "admin", "sshweb");
    Json(TotpSetupResponse {
        enabled,
        secret,
        otpauth_uri,
    })
    .into_response()
}

pub(crate) async fn post_totp_enable(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<TotpEnableRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let res = tokio::task::spawn_blocking(move || {
        config.enable_totp(cookie.as_deref(), &req.secret, &req.code)
    })
    .await;
    match res {
        Ok(Ok(())) => {
            state.audit().record(
                peer_ip(&addr),
                "auth.totp_enable",
                "2fa",
                "已启用 TOTP",
                true,
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "启用二次验证失败"),
    }
}

pub(crate) async fn post_totp_disable(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<TotpDisableRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let res =
        tokio::task::spawn_blocking(move || config.disable_totp(cookie.as_deref(), &req.password))
            .await;
    match res {
        Ok(Ok(())) => {
            state.audit().record(
                peer_ip(&addr),
                "auth.totp_disable",
                "2fa",
                "已关闭 TOTP",
                true,
            );
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "关闭二次验证失败"),
    }
}

// ---- Web encrypted config backup export / import ---------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExportConfigRequest {
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ImportBackupRequest {
    password: String,
    content: String,
}

pub(crate) async fn post_export_config(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ExportConfigRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let res = tokio::task::spawn_blocking(move || {
        config.export_backup_authed(cookie.as_deref(), &req.password)
    })
    .await;
    match res {
        Ok(Ok(bytes)) => {
            state.audit().record(
                peer_ip(&addr),
                "config.export",
                "sshweb-config.enc",
                format!("导出加密配置 ({} bytes)", bytes.len()),
                true,
            );
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .header(
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"sshweb-config.enc\"",
                )
                .body(Body::from(bytes))
                .expect("valid export response")
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "导出配置失败"),
    }
}

pub(crate) async fn post_import_backup(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ImportBackupRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if req.content.len() > MAX_BACKUP_UPLOAD_BYTES {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "备份文件过大");
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let bytes = req.content.into_bytes();
    let res = tokio::task::spawn_blocking(move || {
        config.import_backup_authed(cookie.as_deref(), &req.password, &bytes)
    })
    .await;
    match res {
        Ok(Ok(settings)) => {
            state.audit().record(
                peer_ip(&addr),
                "config.import",
                "sshweb-config.enc",
                format!("导入加密备份 ({} 台服务器)", settings.servers.len()),
                true,
            );
            Json(crate::config::PublicSettings::from(&settings)).into_response()
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "导入配置失败"),
    }
}
