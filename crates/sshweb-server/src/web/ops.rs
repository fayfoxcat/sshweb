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

const HEALTH_PROBE_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/sbin:/sbin"
if [ "$(uname -s 2>/dev/null)" = Darwin ]; then
mt=$(sysctl -n hw.memsize 2>/dev/null)
vm_stat 2>/dev/null | awk -v mt="$mt" '
NR==1 { for (i=1; i<=NF; i++) if ($i ~ /^[0-9]+$/) ps=$i+0 }
/^Pages active:/ { gsub(/\./, "", $NF); active=$NF+0 }
/^Pages wired down:/ { gsub(/\./, "", $NF); wired=$NF+0 }
/^Pages purgeable:/ { gsub(/\./, "", $NF); purg=$NF+0 }
/^Anonymous pages:/ { gsub(/\./, "", $NF); anon=$NF+0 }
/^Pages occupied by compressor:/ { gsub(/\./, "", $NF); comp=$NF+0 }
END {
  if (ps <= 0) ps=4096
  tk=int((mt+0)/1024)
  if (tk > 0) {
    up=(anon > 0 ? (anon > purg ? anon - purg : 0) : active) + wired + comp
    uk=int(up * ps / 1024)
    if (uk > tk) uk=tk
    printf "MEM %.1f\n", uk * 100 / tk
  }
}'
sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk 'NF >= 3 { printf "LOAD %s %s %s\n", $1, $2, $3 }'
bt=$(sysctl -n kern.boottime 2>/dev/null | awk -F'sec = ' 'NF>1 { split($2, a, ","); gsub(/[^0-9]/, "", a[1]); print a[1] }')
now=$(date +%s 2>/dev/null)
if [ -n "$bt" ] && [ -n "$now" ]; then printf 'UP %s\n' "$((now - bt))"; fi
(df -Pk /System/Volumes/Data 2>/dev/null || df -Pk / 2>/dev/null) | awk 'NR==2 && $2+0 > 0 { printf "DISK %.1f%%\n", ($2-$4)*100/$2 }'
else
awk '
FILENAME ~ /\/meminfo$/ && /^MemTotal:/ { mt=$2 }
FILENAME ~ /\/meminfo$/ && /^MemAvailable:/ { ma=$2; has=1 }
FILENAME ~ /\/meminfo$/ && /^MemFree:/ { mf=$2 }
FILENAME ~ /\/loadavg$/ { ld=$1" "$2" "$3 }
FILENAME ~ /\/uptime$/ { up=int($1) }
END {
  if (!has) ma=mf
  if (mt>0) printf "MEM %.1f\n", (mt-ma)*100/mt
  if (ld!="") printf "LOAD %s\n", ld
  if (up>0) printf "UP %d\n", up
}' /proc/meminfo /proc/loadavg /proc/uptime 2>/dev/null
df -P / 2>/dev/null | awk 'NR==2 { printf "DISK %s\n", $5 }'
fi"#;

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

// ---- Detailed host diagnostics (Overview + Disks + Net + Processes) --------

#[derive(Deserialize, Default)]
pub(crate) struct HostDetailQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryDetail {
    total_kb: u64,
    used_kb: u64,
    avail_kb: u64,
    percent: f64,
    swap_total_kb: u64,
    swap_used_kb: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskDetail {
    fs: String,
    mount: String,
    size_kb: u64,
    used_kb: u64,
    avail_kb: u64,
    percent: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct NetIfaceDetail {
    iface: String,
    rx_bytes: u64,
    tx_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcessDetail {
    pid: u32,
    user: String,
    cpu: f64,
    mem: f64,
    rss_kb: u64,
    command: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostDetailResponse {
    target: String,
    name: String,
    hostname: String,
    kernel: String,
    uptime: String,
    cpu_cores: u32,
    load: String,
    memory: MemoryDetail,
    disks: Vec<DiskDetail>,
    networks: Vec<NetIfaceDetail>,
    processes: Vec<ProcessDetail>,
}

const HOST_DETAIL_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/sbin:/sbin"
OS=$(uname -s 2>/dev/null)
echo '===HOST==='; hostname 2>/dev/null || uname -n
echo '===KERN==='; uname -srm 2>/dev/null
if [ "$OS" = Darwin ]; then
echo '===CORES==='; sysctl -n hw.ncpu 2>/dev/null || echo 1
echo '===UP==='; bt=$(sysctl -n kern.boottime 2>/dev/null | awk -F'sec = ' 'NF>1 { split($2, a, ","); gsub(/[^0-9]/, "", a[1]); print a[1] }'); now=$(date +%s 2>/dev/null); if [ -n "$bt" ] && [ -n "$now" ]; then printf '%s\n' "$((now - bt))"; fi
echo '===LOAD==='; sysctl -n vm.loadavg 2>/dev/null | tr -d '{}' | awk 'NF >= 3 { print $1, $2, $3 }'
echo '===MEM==='
mt=$(sysctl -n hw.memsize 2>/dev/null)
vm_stat 2>/dev/null | awk -v mt="$mt" '
NR==1 { for (i=1; i<=NF; i++) if ($i ~ /^[0-9]+$/) ps=$i+0 }
/^Pages active:/ { gsub(/\./, "", $NF); active=$NF+0 }
/^Pages wired down:/ { gsub(/\./, "", $NF); wired=$NF+0 }
/^Pages purgeable:/ { gsub(/\./, "", $NF); purg=$NF+0 }
/^Anonymous pages:/ { gsub(/\./, "", $NF); anon=$NF+0 }
/^Pages occupied by compressor:/ { gsub(/\./, "", $NF); comp=$NF+0 }
END {
  if (ps <= 0) ps=4096
  tk=int((mt+0)/1024)
  if (tk > 0) {
    up=(anon > 0 ? (anon > purg ? anon - purg : 0) : active) + wired + comp
    uk=int(up * ps / 1024)
    if (uk > tk) uk=tk
    printf "MemTotal: %.0f\nMemAvailable: %.0f\n", tk, tk - uk
  }
}'
sysctl -n vm.swapusage 2>/dev/null | awk '
function to_kb(s, v) { v=s+0; if (s ~ /[Gg]$/) return int(v*1048576); if (s ~ /[Mm]$/) return int(v*1024); return int(v) }
{ for (i=1; i<=NF; i++) { if ($i=="total") st=to_kb($(i+2)); if ($i=="free") sf=to_kb($(i+2)) } }
END { if (st > 0) printf "SwapTotal: %.0f\nSwapFree: %.0f\n", st, sf }'
echo '===DISK==='
df -Pk 2>/dev/null | awk 'NR>1 && $1 !~ /^(devfs|map|autofs|fdesc)$/ && $2 ~ /^[0-9]+$/ {
  mnt=$6; for (i=7; i<=NF; i++) mnt=mnt" "$i
  if (mnt ~ /^\/System\/Volumes\/(VM|Preboot|Update|xarts|iSCPreboot|Hardware)(\/|$)/) next
  printf "%s\t%s\t%s\t%s\t%s\t%s\n", $1, $2, $3, $4, $5, mnt
}'
echo '===NET==='
netstat -ibn 2>/dev/null | awk '$3 ~ /^<Link#/ && NF >= 10 {
  n=$1; gsub(/\*$/, "", n)
  if (n ~ /^lo[0-9]*$/ || seen[n]++) next
  rx=$(NF-4); tx=$(NF-1)
  if (rx ~ /^[0-9]+$/ && tx ~ /^[0-9]+$/ && (rx+0 > 0 || tx+0 > 0 || n ~ /^en[0-9]+$/))
    printf "%s\t%s\t%s\n", n, rx, tx
}'
echo '===PROC==='
ps -erww -o pid,user,pcpu,pmem,rss,args 2>/dev/null | awk 'NR>1' | head -n 35
else
echo '===CORES==='; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 1
echo '===UP==='; awk '{print int($1)}' /proc/uptime 2>/dev/null
echo '===LOAD==='; awk '{print $1, $2, $3}' /proc/loadavg 2>/dev/null
echo '===MEM==='; awk '/^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SwapTotal|SwapFree):/{print $1, $2}' /proc/meminfo 2>/dev/null
echo '===DISK==='; df -Pk 2>/dev/null | awk 'NR>1 && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm)$/ { mnt=$6; for (i=7; i<=NF; i++) mnt=mnt" "$i; print $1"\t"$2"\t"$3"\t"$4"\t"$5"\t"mnt }'
echo '===NET==='; awk 'NR>2 { sub(":", " "); if ($1 != "lo" && NF >= 10) print $1"\t"$2"\t"$10 }' /proc/net/dev 2>/dev/null
echo '===PROC==='; (ps -eww -o pid=,user=,pcpu=,pmem=,rss=,args= --sort=-pcpu 2>/dev/null || ps -eo pid,user,pcpu,pmem,rss,args 2>/dev/null | awk 'NR>1') | head -n 35
fi"#;

async fn exec_host_probe(
    state: &ServerState,
    query: &HostDetailQuery,
    cmd: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<(String, String, String), Response> {
    let mut target_server: Option<ServerConfig> = None;
    if let (Some(name), Some(id)) = (query.session.as_deref(), query.sid) {
        if let Some(session) = state.get(name) {
            match session.shell_server_config(sshweb_core::Sid(id)) {
                Some(Some(cfg)) => target_server = Some(cfg),
                Some(None) => {}
                None => return Err(error_response(StatusCode::NOT_FOUND, "终端不存在")),
            }
        }
    }

    if let Some(mut server) = target_server {
        let target = format!("{}@{}:{}", server.username, server.host, server.port);
        let name = if server.name.trim().is_empty() {
            server.host.clone()
        } else {
            server.name.clone()
        };
        if let Err(err) = state.config().resolve_auth(&mut server) {
            return Err(error_response(StatusCode::BAD_REQUEST, err.to_string()));
        }
        let config = state.config();
        let handle = match tokio::time::timeout(
            crate::ssh::SSH_CONNECT_TIMEOUT,
            crate::ssh::connect(&server, Some(&config)),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(err)) => {
                if let Some(mismatch) = err.downcast_ref::<crate::ssh::HostKeyChanged>() {
                    return Err(error_response_host_key(
                        StatusCode::BAD_GATEWAY,
                        mismatch.to_string(),
                        mismatch,
                    ));
                }
                return Err(error_response(StatusCode::BAD_GATEWAY, err.to_string()));
            }
            Err(_) => {
                return Err(error_response(StatusCode::GATEWAY_TIMEOUT, "SSH 连接超时"));
            }
        };
        let res = crate::ssh::exec_capture(&handle, cmd, max_bytes, timeout).await;
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await;
        match res {
            Ok(out) => Ok((target, name, out.stdout)),
            Err(err) => Err(error_response(StatusCode::BAD_GATEWAY, err.to_string())),
        }
    } else {
        let local_name = {
            let n = state.config().local_settings().name;
            if n.trim().is_empty() {
                "本机".to_string()
            } else {
                n.trim().to_string()
            }
        };
        let item = run_local_exec("local".into(), local_name.clone(), cmd, timeout).await;
        if let Some(err) = item.error {
            return Err(error_response(StatusCode::INTERNAL_SERVER_ERROR, err));
        }
        Ok(("local".into(), local_name, item.stdout))
    }
}

pub(crate) async fn get_host_detail(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<HostDetailQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match exec_host_probe(
        &state,
        &query,
        HOST_DETAIL_CMD,
        128 * 1024,
        Duration::from_secs(10),
    )
    .await
    {
        Ok((target, name, stdout)) => {
            Json(parse_host_detail(target, name, &stdout)).into_response()
        }
        Err(resp) => resp,
    }
}

// ---- Container monitoring (Docker / Podman / nerdctl) ----------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ContainerDetail {
    id: String,
    name: String,
    image: String,
    state: String,
    status: String,
    ports: String,
    cpu_percent: f64,
    mem_percent: f64,
    mem_usage: String,
    net_io: String,
    block_io: String,
    pids: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostContainersResponse {
    target: String,
    name: String,
    runtime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    containers: Vec<ContainerDetail>,
}

const HOST_CONTAINERS_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/sbin"
CRT=""
ERR=""
for c in docker podman nerdctl; do
  if command -v "$c" >/dev/null 2>&1; then
    out=$("$c" ps -a --format '{{.ID}}{{"\t"}}{{.Names}}{{"\t"}}{{.Image}}{{"\t"}}{{.State}}{{"\t"}}{{.Status}}{{"\t"}}{{.Ports}}' 2>&1)
    rc=$?
    if [ "$rc" -eq 0 ]; then
      CRT="$c"
      echo '===RUNTIME==='
      printf '%s\n' "$CRT"
      echo '===PS==='
      [ -n "$out" ] && printf '%s\n' "$out"
      if [ -n "$("$c" ps -q 2>/dev/null)" ]; then
        echo '===STATS==='
        "$c" stats --no-stream --format '{{.ID}}{{"\t"}}{{.CPUPerc}}{{"\t"}}{{.MemUsage}}{{"\t"}}{{.MemPerc}}{{"\t"}}{{.NetIO}}{{"\t"}}{{.BlockIO}}{{"\t"}}{{.PIDs}}' 2>/dev/null
      fi
      break
    elif [ -z "$ERR" ]; then
      ERR="$c: $(printf '%s' "$out" | head -n 1)"
    fi
  fi
done
if [ -z "$CRT" ] && [ -n "$ERR" ]; then
  echo '===ERR==='
  printf '%s\n' "$ERR"
fi"#;

pub(crate) async fn get_host_containers(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<HostDetailQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match exec_host_probe(
        &state,
        &query,
        HOST_CONTAINERS_CMD,
        256 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((target, name, stdout)) => {
            Json(parse_host_containers(target, name, &stdout)).into_response()
        }
        Err(resp) => resp,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerActionRequest {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    runtime: String,
    container_id: String,
    action: String,
}

pub(crate) async fn post_host_container_action(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ContainerActionRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let ctr = crate::web::protocol::ContainerTarget {
        runtime: req.runtime.trim().to_string(),
        id: req.container_id.trim().to_string(),
        name: String::new(),
    };
    if let Err(err) = ctr.validate() {
        return error_response(StatusCode::BAD_REQUEST, err.to_string());
    }
    let action = req.action.trim();
    if !matches!(action, "start" | "stop" | "restart") {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("不支持的容器操作：{action}"),
        );
    }

    let query = HostDetailQuery {
        session: req.session,
        sid: req.sid,
    };
    let cmd = format!(
        "LC_ALL=C; export LC_ALL; \
         PATH=\"$PATH:/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/sbin\"; out=$({} {action} '{}' \
         2>&1); rc=$?; printf 'RC=%d\\n%s\\n' \"$rc\" \"$out\"",
        ctr.runtime, ctr.id
    );
    match exec_host_probe(&state, &query, &cmd, 32 * 1024, Duration::from_secs(30)).await {
        Ok((target, _name, stdout)) => {
            let mut lines = stdout.lines();
            let rc = lines
                .next()
                .and_then(|l| l.strip_prefix("RC="))
                .and_then(|v| v.trim().parse::<i32>().ok())
                .unwrap_or(1);
            let output: String = lines.collect::<Vec<_>>().join("\n").trim().to_string();
            let ok = rc == 0;
            state.audit().record(
                peer_ip(&addr),
                format!("container.{action}"),
                format!("{target}/{}", ctr.id),
                if ok {
                    format!("{} {action} {}", ctr.runtime, ctr.id)
                } else {
                    output.clone()
                },
                ok,
            );
            if ok {
                StatusCode::NO_CONTENT.into_response()
            } else {
                let msg = if output.is_empty() {
                    format!("容器操作失败（退出码 {rc}）")
                } else {
                    output
                };
                error_response(StatusCode::BAD_GATEWAY, msg)
            }
        }
        Err(resp) => resp,
    }
}

fn short_container_id(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed.chars().take(12).collect()
}

fn parse_pct(raw: &str) -> f64 {
    raw.trim()
        .trim_end_matches('%')
        .parse::<f64>()
        .unwrap_or(0.0)
}

fn parse_host_containers(target: String, name: String, raw: &str) -> HostContainersResponse {
    let mut section = "";
    let mut runtime = String::new();
    let mut err_msg = String::new();
    let mut containers: Vec<ContainerDetail> = Vec::new();
    let mut stats_map: std::collections::HashMap<String, (f64, String, f64, String, String, u64)> =
        std::collections::HashMap::new();

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tag) = trimmed
            .strip_prefix("===")
            .and_then(|s| s.strip_suffix("==="))
        {
            section = tag;
            continue;
        }
        match section {
            "RUNTIME" if runtime.is_empty() => runtime = trimmed.to_string(),
            "ERR" if err_msg.is_empty() => err_msg = trimmed.to_string(),
            "PS" => {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 5 {
                    let id = short_container_id(cols[0]);
                    if id.is_empty() {
                        continue;
                    }
                    let cname = cols[1].trim().trim_start_matches('/').to_string();
                    let image = cols[2].trim().to_string();
                    let state = cols[3].trim().to_ascii_lowercase();
                    let status = cols[4].trim().to_string();
                    let ports = cols.get(5).map(|s| s.trim()).unwrap_or("").to_string();
                    containers.push(ContainerDetail {
                        id,
                        name: cname,
                        image,
                        state,
                        status,
                        ports,
                        cpu_percent: 0.0,
                        mem_percent: 0.0,
                        mem_usage: String::new(),
                        net_io: String::new(),
                        block_io: String::new(),
                        pids: 0,
                    });
                }
            }
            "STATS" => {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 7 {
                    let id = short_container_id(cols[0]);
                    if id.is_empty() {
                        continue;
                    }
                    let cpu_percent = parse_pct(cols[1]);
                    let mem_usage = cols[2].trim().to_string();
                    let mem_percent = parse_pct(cols[3]);
                    let net_io = cols[4].trim().to_string();
                    let block_io = cols[5].trim().to_string();
                    let pids = cols[6].trim().parse::<u64>().unwrap_or(0);
                    stats_map.insert(
                        id,
                        (cpu_percent, mem_usage, mem_percent, net_io, block_io, pids),
                    );
                }
            }
            _ => {}
        }
    }

    for ctr in &mut containers {
        if let Some((cpu, mem_usage, mem_pct, net_io, block_io, pids)) = stats_map.get(&ctr.id) {
            ctr.cpu_percent = *cpu;
            ctr.mem_usage = mem_usage.clone();
            ctr.mem_percent = *mem_pct;
            ctr.net_io = net_io.clone();
            ctr.block_io = block_io.clone();
            ctr.pids = *pids;
        }
    }

    containers.sort_by(|a, b| {
        let a_run = a.state == "running";
        let b_run = b.state == "running";
        b_run
            .cmp(&a_run)
            .then_with(|| {
                b.cpu_percent
                    .partial_cmp(&a.cpu_percent)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    HostContainersResponse {
        target,
        name,
        runtime,
        error: if err_msg.is_empty() {
            None
        } else {
            Some(err_msg)
        },
        containers,
    }
}

fn parse_host_detail(target: String, name: String, raw: &str) -> HostDetailResponse {
    let mut section = "";
    let mut hostname = String::new();
    let mut kernel = String::new();
    let mut cpu_cores: u32 = 1;
    let mut uptime_secs: Option<u64> = None;
    let mut load = String::new();

    let mut mem_total = 0u64;
    let mut mem_avail = 0u64;
    let mut mem_free = 0u64;
    let mut mem_buffers = 0u64;
    let mut mem_cached = 0u64;
    let mut has_avail = false;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;

    let mut disks = Vec::new();
    let mut networks = Vec::new();
    let mut processes = Vec::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tag) = trimmed
            .strip_prefix("===")
            .and_then(|s| s.strip_suffix("==="))
        {
            section = tag;
            continue;
        }
        match section {
            "HOST" if hostname.is_empty() => hostname = trimmed.to_string(),
            "KERN" if kernel.is_empty() => kernel = trimmed.to_string(),
            "CORES" => {
                if let Ok(n) = trimmed.parse::<u32>() {
                    if n > 0 {
                        cpu_cores = n;
                    }
                }
            }
            "UP" => {
                if let Ok(secs) = trimmed.parse::<u64>() {
                    uptime_secs = Some(secs);
                }
            }
            "LOAD" if load.is_empty() => load = trimmed.to_string(),
            "MEM" => {
                let mut parts = trimmed.split_whitespace();
                if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                    if let Ok(kb) = v.parse::<u64>() {
                        match k.trim_end_matches(':') {
                            "MemTotal" => mem_total = kb,
                            "MemAvailable" => {
                                mem_avail = kb;
                                has_avail = true;
                            }
                            "MemFree" => mem_free = kb,
                            "Buffers" => mem_buffers = kb,
                            "Cached" => mem_cached = kb,
                            "SwapTotal" => swap_total = kb,
                            "SwapFree" => swap_free = kb,
                            _ => {}
                        }
                    }
                }
            }
            "DISK" => {
                let cols: Vec<&str> = trimmed.split('\t').collect();
                if cols.len() >= 6 {
                    let size_kb = cols[1].parse::<u64>().unwrap_or(0);
                    let used_kb = cols[2].parse::<u64>().unwrap_or(0);
                    let avail_kb = cols[3].parse::<u64>().unwrap_or(0);
                    let percent =
                        cols[4]
                            .trim_end_matches('%')
                            .parse::<f64>()
                            .unwrap_or_else(|_| {
                                if size_kb > 0 {
                                    (used_kb as f64 / size_kb as f64) * 100.0
                                } else {
                                    0.0
                                }
                            });
                    if size_kb > 0 {
                        disks.push(DiskDetail {
                            fs: cols[0].to_string(),
                            mount: cols[5].to_string(),
                            size_kb,
                            used_kb,
                            avail_kb,
                            percent,
                        });
                    }
                }
            }
            "NET" => {
                let cols: Vec<&str> = trimmed.split_whitespace().collect();
                if cols.len() >= 3 {
                    let iface = cols[0].trim_end_matches(':');
                    if iface == "lo" || iface == "lo0" {
                        continue;
                    }
                    let rx_bytes = cols[1].parse::<u64>().unwrap_or(0);
                    let tx_bytes = cols[2].parse::<u64>().unwrap_or(0);
                    networks.push(NetIfaceDetail {
                        iface: iface.to_string(),
                        rx_bytes,
                        tx_bytes,
                    });
                }
            }
            "PROC" => {
                let mut parts = trimmed.splitn(2, char::is_whitespace);
                let Some(pid_s) = parts.next() else {
                    continue;
                };
                let rest1 = parts.next().unwrap_or("").trim_start();
                let mut p2 = rest1.splitn(2, char::is_whitespace);
                let user = p2.next().unwrap_or("").to_string();
                let rest2 = p2.next().unwrap_or("").trim_start();
                let mut p3 = rest2.splitn(2, char::is_whitespace);
                let cpu_s = p3.next().unwrap_or("");
                let rest3 = p3.next().unwrap_or("").trim_start();
                let mut p4 = rest3.splitn(2, char::is_whitespace);
                let mem_s = p4.next().unwrap_or("");
                let rest4 = p4.next().unwrap_or("").trim_start();
                let mut p5 = rest4.splitn(2, char::is_whitespace);
                let rss_s = p5.next().unwrap_or("");
                let command = p5.next().unwrap_or("").trim().to_string();
                if let Ok(pid) = pid_s.parse::<u32>() {
                    processes.push(ProcessDetail {
                        pid,
                        user,
                        cpu: cpu_s.parse::<f64>().unwrap_or(0.0),
                        mem: mem_s.parse::<f64>().unwrap_or(0.0),
                        rss_kb: rss_s.parse::<u64>().unwrap_or(0),
                        command,
                    });
                }
            }
            _ => {}
        }
    }

    let eff_avail = if has_avail {
        mem_avail
    } else {
        mem_free
            .saturating_add(mem_buffers)
            .saturating_add(mem_cached)
    };
    let mem_used = mem_total.saturating_sub(eff_avail);
    let mem_percent = if mem_total > 0 {
        ((mem_used as f64 / mem_total as f64) * 1000.0).round() / 10.0
    } else {
        0.0
    };

    HostDetailResponse {
        target,
        name,
        hostname,
        kernel,
        uptime: uptime_secs.map(format_uptime).unwrap_or_default(),
        cpu_cores,
        load,
        memory: MemoryDetail {
            total_kb: mem_total,
            used_kb: mem_used,
            avail_kb: eff_avail,
            percent: mem_percent,
            swap_total_kb: swap_total,
            swap_used_kb: swap_total.saturating_sub(swap_free),
        },
        disks,
        networks,
        processes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_host_detail_extracts_all_sections() {
        let sample = "\
===HOST===
prod-web-01
===KERN===
Linux 6.8.0 x86_64
===CORES===
8
===UP===
90061
===LOAD===
0.42 0.35 0.28
===MEM===
MemTotal: 16384000
MemAvailable: 8192000
SwapTotal: 2048000
SwapFree: 1536000
===DISK===
/dev/vda1\t104857600\t41943040\t62914560\t40%\t/
/dev/vdb1\t209715200\t104857600\t104857600\t50%\t/data
===NET===
lo\t1000\t1000
eth0\t123456789\t987654321
===PROC===
  1234 root      12.5  3.2 262144 /usr/bin/sshweb -p 2223
  5678 www-data   1.1  0.8  65536 nginx: worker process
";
        let detail = parse_host_detail("root@10.0.0.1:22".into(), "web-01".into(), sample);
        assert_eq!(detail.hostname, "prod-web-01");
        assert_eq!(detail.cpu_cores, 8);
        assert_eq!(detail.load, "0.42 0.35 0.28");
        assert_eq!(detail.memory.total_kb, 16_384_000);
        assert_eq!(detail.memory.used_kb, 8_192_000);
        assert!((detail.memory.percent - 50.0).abs() < 0.01);
        assert_eq!(detail.memory.swap_used_kb, 512_000);
        assert_eq!(detail.disks.len(), 2);
        assert_eq!(detail.disks[0].mount, "/");
        assert_eq!(detail.networks.len(), 1);
        assert_eq!(detail.networks[0].iface, "eth0");
        assert_eq!(detail.processes.len(), 2);
        assert_eq!(detail.processes[0].pid, 1234);
        assert_eq!(detail.processes[0].command, "/usr/bin/sshweb -p 2223");
    }

    #[test]
    fn parse_host_detail_handles_macos_output() {
        let sample = "\
===HOST===
MacBook-Pro.local
===KERN===
Darwin 23.5.0 arm64
===CORES===
10
===UP===
172860
===LOAD===
2.15 1.98 1.87
===MEM===
MemTotal: 16777216
MemAvailable: 6710886
SwapTotal: 2097152
SwapFree: 1572864
===DISK===
/dev/disk3s1s1\t482797652\t10027412\t206172836\t5%\t/
/dev/disk3s5\t482797652\t260000000\t206172836\t56%\t/System/Volumes/Data
/dev/disk4s1\t976762584\t400000000\t576762584\t41%\t/Volumes/External Drive
===NET===
lo0\t99999\t99999
en0\t987654321\t654321987
===PROC===
  4218 alice            18.4  2.1 524288 /Applications/Google Chrome.app/Contents/MacOS/Google \
                      Chrome
";
        let detail = parse_host_detail("alice@mac.local:22".into(), "MacBook".into(), sample);
        assert_eq!(detail.hostname, "MacBook-Pro.local");
        assert_eq!(detail.kernel, "Darwin 23.5.0 arm64");
        assert_eq!(detail.cpu_cores, 10);
        assert_eq!(detail.uptime, "2d 0h");
        assert_eq!(detail.load, "2.15 1.98 1.87");
        assert_eq!(detail.memory.total_kb, 16_777_216);
        assert_eq!(detail.memory.avail_kb, 6_710_886);
        assert_eq!(detail.memory.swap_total_kb, 2_097_152);
        assert_eq!(detail.memory.swap_used_kb, 524_288);
        assert_eq!(detail.disks.len(), 3);
        assert_eq!(detail.disks[2].mount, "/Volumes/External Drive");
        assert_eq!(detail.networks.len(), 1);
        assert_eq!(detail.networks[0].iface, "en0");
        assert_eq!(detail.processes.len(), 1);
        assert_eq!(detail.processes[0].pid, 4218);
        assert_eq!(
            detail.processes[0].command,
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"
        );
    }

    #[test]
    fn parse_host_containers_joins_ps_and_stats() {
        let sample = "\
===RUNTIME===
docker
===PS===
a1b2c3d4e5f6\t/nginx-web\tnginx:1.25-alpine\trunning\tUp 3 days\t0.0.0.0:8080->80/tcp
deadbeef1234\told-worker\tredis:7\texited\tExited (0) 2 hours ago\t
===STATS===
a1b2c3d4e5f69999\t12.34%\t128.5MiB / 15.6GiB\t0.81%\t1.24GB / 856MB\t45.2MB / 12.8MB\t24
";
        let res = parse_host_containers("root@10.0.0.1:22".into(), "web-01".into(), sample);
        assert_eq!(res.runtime, "docker");
        assert!(res.error.is_none());
        assert_eq!(res.containers.len(), 2);
        assert_eq!(res.containers[0].id, "a1b2c3d4e5f6");
        assert_eq!(res.containers[0].name, "nginx-web");
        assert_eq!(res.containers[0].state, "running");
        assert!((res.containers[0].cpu_percent - 12.34).abs() < 0.01);
        assert!((res.containers[0].mem_percent - 0.81).abs() < 0.01);
        assert_eq!(res.containers[0].mem_usage, "128.5MiB / 15.6GiB");
        assert_eq!(res.containers[0].pids, 24);
        assert_eq!(res.containers[1].name, "old-worker");
        assert_eq!(res.containers[1].ports, "");
        assert_eq!(res.containers[1].state, "exited");
    }

    #[test]
    fn parse_host_containers_handles_error_and_missing_runtime() {
        let err_res = parse_host_containers(
            "local".into(),
            "local".into(),
            "===ERR===\ndocker: permission denied\n",
        );
        assert_eq!(err_res.runtime, "");
        assert_eq!(err_res.error.as_deref(), Some("docker: permission denied"));
        assert!(err_res.containers.is_empty());

        let empty_res = parse_host_containers("local".into(), "local".into(), "");
        assert_eq!(empty_res.runtime, "");
        assert!(empty_res.error.is_none());
        assert!(empty_res.containers.is_empty());
    }
}
