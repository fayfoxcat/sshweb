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
            let probe = if crate::ssh::detect_remote_os_cached(&target, &handle).await
                == crate::ssh::RemoteOs::Windows
            {
                let cmd = crate::ssh::ps_encoded_cmd(WINDOWS_HEALTH_PROBE_PS);
                crate::ssh::exec_capture(&handle, &cmd, 8192, Duration::from_secs(10)).await
            } else {
                crate::ssh::exec_capture(&handle, HEALTH_PROBE_CMD, 8192, Duration::from_secs(8))
                    .await
            };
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
    #[serde(default)]
    ip: String,
    #[serde(default)]
    ipv6: String,
    #[serde(default)]
    gateway: String,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ports: Vec<u16>,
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
    #[serde(default)]
    cpu_phys_cores: u32,
    #[serde(default)]
    cpu_topology: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_temp: Option<f64>,
    load: String,
    #[serde(default)]
    disk_io_read_bps: u64,
    #[serde(default)]
    disk_io_write_bps: u64,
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
echo '===PHYS==='; sysctl -n hw.physicalcpu 2>/dev/null || echo 0
echo '===TOPO==='; p=$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null); e=$(sysctl -n hw.perflevel1.physicalcpu 2>/dev/null); if [ -n "$p" ] && [ -n "$e" ] && [ "$e" -gt 0 ]; then printf '%s+%s\n' "$p" "$e"; fi
echo '===CPUTEMP==='; if command -v osx-cpu-temp >/dev/null 2>&1; then osx-cpu-temp 2>/dev/null; elif command -v istats >/dev/null 2>&1; then istats cpu temp --value-only 2>/dev/null; fi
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
echo '===NETADDR==='
for iface in $(ifconfig -l 2>/dev/null); do
  case "$iface" in lo*) continue;; esac
  ip=$(ipconfig getifaddr "$iface" 2>/dev/null)
  [ -z "$ip" ] && ip=$(ifconfig "$iface" 2>/dev/null | awk '$1=="inet" && $2!="127.0.0.1" {print $2; exit}')
  [ -n "$ip" ] && printf 'IP\t%s\t%s\n' "$iface" "$ip"
  ip6=$(ifconfig "$iface" 2>/dev/null | awk '$1=="inet6" && $2 !~ /^fe80:/ && $2 != "::1" {sub(/%.*/, "", $2); print $2; exit}')
  [ -z "$ip6" ] && ip6=$(ifconfig "$iface" 2>/dev/null | awk '$1=="inet6" && $2 != "::1" {sub(/%.*/, "", $2); print $2; exit}')
  [ -n "$ip6" ] && printf 'IP6\t%s\t%s\n' "$iface" "$ip6"
done
route -n get default 2>/dev/null | awk '/gateway:/{gw=$2} /interface:/{dev=$2} END{if(dev&&gw) printf "GW\t%s\t%s\n", dev, gw}'
echo '===PROC==='
ps -erww -o pid,user,pcpu,pmem,rss,args 2>/dev/null | awk 'NR>1' | head -n 300
echo '===LSOF==='
lsof -nP -iTCP -sTCP:LISTEN -F pn 2>/dev/null | head -n 600
else
echo '===CORES==='; nproc 2>/dev/null || grep -c ^processor /proc/cpuinfo 2>/dev/null || echo 1
echo '===PHYS==='; (for c in /sys/devices/system/cpu/cpu[0-9]*; do [ -r "$c/topology/core_id" ] || continue; printf '%s:%s\n' "$(cat "$c/topology/physical_package_id" 2>/dev/null || echo 0)" "$(cat "$c/topology/core_id" 2>/dev/null)"; done | sort -u | wc -l) 2>/dev/null || echo 0
echo '===TOPO==='; (for c in /sys/devices/system/cpu/cpu[0-9]*; do [ -r "$c/topology/core_id" ] || continue; pk="$(cat "$c/topology/physical_package_id" 2>/dev/null || echo 0):$(cat "$c/topology/core_id" 2>/dev/null)"; cap="$(cat "$c/cpu_capacity" 2>/dev/null || cat "$c/cpufreq/cpuinfo_max_freq" 2>/dev/null || echo 0)"; printf '%s\t%s\n' "$pk" "$cap"; done | sort -u | awk -F'\t' '{ if ($2+0 > 0) cnt[$2+0]++ } END { n=0; for (k in cnt) { ks[++n]=k } if (n >= 2) { for (i=1;i<=n;i++) for (j=i+1;j<=n;j++) if (ks[j]+0 > ks[i]+0) { t=ks[i]; ks[i]=ks[j]; ks[j]=t } out=""; for (i=1;i<=n;i++) out=(out=="" ? cnt[ks[i]] : out"+"cnt[ks[i]]); print out } }') 2>/dev/null
echo '===CPUTEMP==='
(
  found=""
  for z in /sys/class/thermal/thermal_zone*; do
    [ -r "$z/temp" ] || continue
    zt=$(cat "$z/type" 2>/dev/null | tr 'A-Z' 'a-z')
    zv=$(cat "$z/temp" 2>/dev/null)
    case "$zt" in *x86_pkg_temp*|*cpu*|*soc*|*core*|*k10temp*|*acpitz*)
      if [ -n "$zv" ] && [ "$zv" -gt 0 ] 2>/dev/null && [ "$zv" -lt 150000 ] 2>/dev/null; then
        found="$zv"; break
      fi;;
    esac
  done
  if [ -z "$found" ]; then
    for h in /sys/class/hwmon/hwmon*; do
      [ -r "$h/name" ] && [ -r "$h/temp1_input" ] || continue
      hn=$(cat "$h/name" 2>/dev/null | tr 'A-Z' 'a-z')
      case "$hn" in *coretemp*|*k10temp*|*zenpower*|*cpu_thermal*|*soc_thermal*)
        hv=$(cat "$h/temp1_input" 2>/dev/null)
        if [ -n "$hv" ] && [ "$hv" -gt 0 ] 2>/dev/null && [ "$hv" -lt 150000 ] 2>/dev/null; then
          found="$hv"; break
        fi;;
      esac
    done
  fi
  [ -n "$found" ] && awk -v v="$found" 'BEGIN { if (v > 200) printf "%.1f\n", v/1000; else printf "%.1f\n", v }'
) 2>/dev/null
echo '===UP==='; awk '{print int($1)}' /proc/uptime 2>/dev/null
echo '===LOAD==='; awk '{print $1, $2, $3}' /proc/loadavg 2>/dev/null
echo '===MEM==='; awk '/^(MemTotal|MemAvailable|MemFree|Buffers|Cached|SwapTotal|SwapFree):/{print $1, $2}' /proc/meminfo 2>/dev/null
echo '===DISK==='; df -Pk 2>/dev/null | awk 'NR>1 && $1 !~ /^(tmpfs|devtmpfs|overlay|squashfs|udev|none|shm)$/ { mnt=$6; for (i=7; i<=NF; i++) mnt=mnt" "$i; print $1"\t"$2"\t"$3"\t"$4"\t"$5"\t"mnt }'
echo '===DISKIO==='
if [ -r /proc/diskstats ]; then
  d1=$(awk '$3 ~ /^(sd[a-z]+|vd[a-z]+|hd[a-z]+|xvd[a-z]+|nvme[0-9]+n[0-9]+|mmcblk[0-9]+)$/ { r+=$6; w+=$10 } END { printf "%d %d", r, w }' /proc/diskstats 2>/dev/null)
  sleep 0.2
  d2=$(awk '$3 ~ /^(sd[a-z]+|vd[a-z]+|hd[a-z]+|xvd[a-z]+|nvme[0-9]+n[0-9]+|mmcblk[0-9]+)$/ { r+=$6; w+=$10 } END { printf "%d %d", r, w }' /proc/diskstats 2>/dev/null)
  awk -v a="$d1" -v b="$d2" 'BEGIN { split(a, x, " "); split(b, y, " "); dr=y[1]-x[1]; dw=y[2]-x[2]; if (dr<0) dr=0; if (dw<0) dw=0; printf "%.0f\t%.0f\n", dr*512*5, dw*512*5 }'
fi
echo '===NET==='; awk 'NR>2 { sub(":", " "); if ($1 != "lo" && NF >= 10) print $1"\t"$2"\t"$10 }' /proc/net/dev 2>/dev/null
echo '===NETADDR==='; if command -v ip >/dev/null 2>&1; then ip -o -4 addr show 2>/dev/null | awk '{print "IP\t"$2"\t"$4}'; ip -o -6 addr show scope global 2>/dev/null | awk '{print "IP6\t"$2"\t"$4}'; ip -o -6 addr show scope link 2>/dev/null | awk '{print "IP6\t"$2"\t"$4}'; ip route show default 2>/dev/null | awk '{for(i=1;i<=NF;i++){if($i=="via")gw=$(i+1);if($i=="dev")dev=$(i+1)} if(dev&&gw) print "GW\t"dev"\t"gw}'; fi
echo '===PROC==='; (ps -eww -o pid=,user=,pcpu=,pmem=,rss=,args= --sort=-pcpu 2>/dev/null || ps -eo pid,user,pcpu,pmem,rss,args 2>/dev/null | awk 'NR>1') | awk 'substr($6,1,1) != "["' | head -n 300
echo '===LISTEN==='
SS=$(command -v ss 2>/dev/null || true)
if [ -n "$SS" ]; then
  SSCMD="$SS"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1 && sudo -n "$SS" -V >/dev/null 2>&1; then
    SSCMD="sudo -n $SS"
  fi
  $SSCMD -tlnpH 2>/dev/null
elif command -v netstat >/dev/null 2>&1; then
  NCMD="netstat"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1 && sudo -n netstat -V >/dev/null 2>&1; then
    NCMD="sudo -n netstat"
  fi
  $NCMD -tlnp 2>/dev/null | awk 'NR>2'
fi
fi"#;

const WINDOWS_HEALTH_PROBE_PS: &str = r#"[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$ErrorActionPreference = 'SilentlyContinue'
$os = Get-CimInstance Win32_OperatingSystem
if ($os -and $os.TotalVisibleMemorySize -gt 0) {
  $pct = (($os.TotalVisibleMemorySize - $os.FreePhysicalMemory) / $os.TotalVisibleMemorySize) * 100
  Write-Output ("MEM {0:F1}" -f $pct)
}
if ($os -and $os.LastBootUpTime) {
  $up = [int64]((Get-Date) - $os.LastBootUpTime).TotalSeconds
  if ($up -ge 0) { Write-Output ("UP {0}" -f $up) }
}
$d = Get-CimInstance Win32_LogicalDisk -Filter "DeviceID='C:'"
if ($d -and $d.Size -gt 0) {
  $pct = (($d.Size - $d.FreeSpace) / $d.Size) * 100
  Write-Output ("DISK {0:F1}%" -f $pct)
}"#;

const WINDOWS_HOST_DETAIL_PS: &str = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference=$ProgressPreference='SilentlyContinue'
$o=gcim Win32_OperatingSystem;$c=gcim Win32_ComputerSystem;$p=@(gcim Win32_Processor -Pr NumberOfCores)
"===HOST===";$env:COMPUTERNAME
"===KERN===";if($o){"$($o.Caption.Trim()) $($o.Version.Trim()) $($o.OSArchitecture)"}else{'Windows'}
"===CORES===";$lg=if($c.NumberOfLogicalProcessors){[int]$c.NumberOfLogicalProcessors}else{[int]$env:NUMBER_OF_PROCESSORS};if($lg -le 0){$lg=1};$lg
"===PHYS===";$ph=($p|measure NumberOfCores -s).Sum;if(-not $ph){$ph=$lg};[int]$ph
"===CPUTEMP===";$tz=gcim -N root/wmi MSAcpi_ThermalZoneTemperature|select -f 1;if($tz.CurrentTemperature -gt 2732){$tc=($tz.CurrentTemperature-2732)/10;if($tc -lt 150){"{0:F1}" -f $tc}}
"===UP===";if($o.LastBootUpTime){$u=[int64]((Get-Date)-$o.LastBootUpTime).TotalSeconds;if($u -ge 0){$u}}
"===MEM==="
if($o.TotalVisibleMemorySize -gt 0){
"MemTotal: $([int64]$o.TotalVisibleMemorySize)";"MemAvailable: $([int64]$o.FreePhysicalMemory)"
$pf=gcim Win32_PageFileUsage;$st=($pf|measure AllocatedBaseSize -s).Sum;$su=($pf|measure CurrentUsage -s).Sum
if($st -gt 0){"SwapTotal: $([int64]$st*1024)";"SwapFree: $([math]::Max(0,[int64](($st-$su)*1024)))"}
}
"===DISK==="
[IO.DriveInfo]::GetDrives()|?{$_.DriveType -eq 'Fixed' -and $_.IsReady -and $_.TotalSize -gt 0}|%{
$sk=[int64]($_.TotalSize/1024);$ak=[int64]($_.AvailableFreeSpace/1024);$uk=$sk-$ak
"$($_.DriveFormat)`t$sk`t$uk`t$ak`t$([int]($uk*100/$sk))%`t$($_.Name.TrimEnd('\'))"
}
$a=@();"===NET==="
[Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces()|?{$_.NetworkInterfaceType -ne 'Loopback'}|%{
$s=$_.GetIPStatistics();$rx=[int64]$s.BytesReceived;$tx=[int64]$s.BytesSent
if($_.OperationalStatus -eq 'Up' -or $rx -gt 0 -or $tx -gt 0){
$n=$_.Name -replace '\s+','_';"$n`t$rx`t$tx"
$ip=$_.GetIPProperties();$ua=$ip.UnicastAddresses
$v4=($ua|?{$_.Address.AddressFamily -eq 2}|select -f 1).Address.IPAddressToString
if($v4){$a+="IP`t$n`t$v4"}
$v6=($ua|?{$_.Address.AddressFamily -eq 23 -and -not $_.Address.IsIPv6LinkLocal}|select -f 1).Address.IPAddressToString
if(-not $v6){$v6=($ua|?{$_.Address.AddressFamily -eq 23}|select -f 1).Address.IPAddressToString}
if($v6){$a+="IP6`t$n`t$v6"}
$gw=($ip.GatewayAddresses|?{$_.Address.AddressFamily -eq 2 -and $_.Address.IPAddressToString -ne '0.0.0.0'}|select -f 1).Address.IPAddressToString
if($gw){$a+="GW`t$n`t$gw"}
}
}
"===NETADDR===";$a;"===PROC==="
$mt=if($o){[double]$o.TotalVisibleMemorySize*1024}else{1}
gps|sort WS -Desc|select -f 300|%{$rk=[int64]($_.WS/1024);$cm=if($_.Path){$_.Path}else{$_.Name};"$($_.Id) - 0.0 $("{0:F1}" -f ($_.WS*100/$mt)) $rk $cm"}
"===LISTEN==="
Get-NetTCPConnection -St Listen|%{"$($_.OwningProcess)`t$($_.LocalPort)"}"#;

const WINDOWS_HOST_CONNECTIONS_PS: &str = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$pr=@{}
"===EXE==="
Get-Process|%{
$pr["$($_.Id)"]=$_.ProcessName
if($_.Path){"$($_.Id)`t$($_.Path)"}
}
"===SS==="
Get-NetTCPConnection|?{$_.State -and $_.State -ne 'Bound'}|Select -First 400|%{
$s="$($_.State)".ToUpper()
if($s -eq 'LISTEN'){$s='LISTEN'}elseif($s -eq 'ESTABLISHED'){$s='ESTAB'}
$la=if($_.LocalAddress -match ':'){"[$($_.LocalAddress)]:$($_.LocalPort)"}else{"$($_.LocalAddress):$($_.LocalPort)"}
$ra=if($_.RemoteAddress -match ':'){"[$($_.RemoteAddress)]:$($_.RemotePort)"}else{"$($_.RemoteAddress):$($_.RemotePort)"}
$pn=$pr["$($_.OwningProcess)"]
"tcp $s 0 0 $la $ra users:((""$pn"",pid=$($_.OwningProcess),fd=0))"
}
Get-NetUDPEndpoint|Select -First 200|%{
$la=if($_.LocalAddress -match ':'){"[$($_.LocalAddress)]:$($_.LocalPort)"}else{"$($_.LocalAddress):$($_.LocalPort)"}
$pn=$pr["$($_.OwningProcess)"]
"udp UNCONN 0 0 $la *:* users:((""$pn"",pid=$($_.OwningProcess),fd=0))"
}"#;

const WINDOWS_HOST_CONTAINERS_PS: &str = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$ProgressPreference='SilentlyContinue'
$crt=''
foreach($c in @('docker','podman','nerdctl')){
if(Get-Command $c -CommandType Application){
$out=& $c ps -a --format "{{.ID}}`t{{.Names}}`t{{.Image}}`t{{.State}}`t{{.Status}}`t{{.Ports}}" 2>&1
if($LASTEXITCODE -eq 0){
$crt=$c
"===RUNTIME===";$c
"===PS===";$out
$q=& $c ps -q 2>$null
if($q){"===STATS===";& $c stats --no-stream --format "{{.ID}}`t{{.CPUPerc}}`t{{.MemUsage}}`t{{.MemPerc}}`t{{.NetIO}}`t{{.BlockIO}}`t{{.PIDs}}" 2>$null}
break
}
}
}
if(-not $crt -and (Get-Command wslc -CommandType Application)){
$raw=& wslc ps -a --format json 2>$null
if($LASTEXITCODE -eq 0){
"===RUNTIME===";'wslc'
"===PS==="
if($raw){
$items=@($raw|ConvertFrom-Json)
foreach($i in $items){
$id=if($i.ID){$i.ID}else{$i.Id}
$nm=if($i.Names){$i.Names}else{$i.Name}
$im=$i.Image
$st=if($i.State){"$($i.State)".ToLower()}else{'unknown'}
$su=$i.Status
$pt=$i.Ports
"$id`t$nm`t$im`t$st`t$su`t$pt"
}
}
}
}"#;

async fn exec_host_probe_os(
    state: &ServerState,
    query: &HostDetailQuery,
    cmd: &str,
    windows_ps: Option<&str>,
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
        let actual_cmd = if let Some(ps) = windows_ps {
            if crate::ssh::detect_remote_os_cached(&target, &handle).await
                == crate::ssh::RemoteOs::Windows
            {
                crate::ssh::ps_encoded_cmd(ps)
            } else {
                cmd.to_string()
            }
        } else {
            cmd.to_string()
        };
        let res = crate::ssh::exec_capture(&handle, &actual_cmd, max_bytes, timeout).await;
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
    match exec_host_probe_os(
        &state,
        &query,
        HOST_DETAIL_CMD,
        Some(WINDOWS_HOST_DETAIL_PS),
        512 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((target, name, stdout)) => {
            Json(parse_host_detail(target, name, &stdout)).into_response()
        }
        Err(resp) => resp,
    }
}

// ---- Disk SMART / hardware detail ------------------------------------------

#[derive(Deserialize, Default)]
pub(crate) struct DiskDetailQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    fs: String,
    #[serde(default)]
    mount: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskSmartItem {
    device: String,
    model: String,
    serial: String,
    health: String,
    temperature: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    busy_percent: Option<u8>,
    power_on_hours: Option<u64>,
    power_cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    percentage_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_spare: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_errors: Option<u64>,
    size: String,
    note: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiskSmartDetail {
    device: String,
    fs: String,
    mount: String,
    model: String,
    serial: String,
    health: String,
    temperature: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    busy_percent: Option<u8>,
    power_on_hours: Option<u64>,
    power_cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    percentage_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_spare: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    media_errors: Option<u64>,
    size: String,
    note: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    disks: Vec<DiskSmartItem>,
}

fn build_disk_detail_cmd(fs: &str, mount: &str) -> String {
    let fs_q = crate::utils::shell_quote(fs.trim());
    let mnt_q = crate::utils::shell_quote(mount.trim());
    format!(
        r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/opt/homebrew/sbin:/opt/homebrew/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin"
FS='{fs_q}'; MNT='{mnt_q}'
OS=$(uname -s 2>/dev/null)
if [ "$OS" = Darwin ]; then
  echo '===OS==='; echo darwin
  echo '===ITEM==='
  if [ -n "$FS" ] && command -v diskutil >/dev/null 2>&1; then
    INFO=$(diskutil info "$FS" 2>/dev/null)
    echo '===DISKUTIL==='
    printf '%s\n' "$INFO"
    WHOLE=$(printf '%s\n' "$INFO" | awk -F':' '/Part of Whole:/{{gsub(/^[ \t]+|[ \t]+$/, "", $2); print $2; exit}}')
    [ -n "$WHOLE" ] && DEV="/dev/$WHOLE" || DEV="$FS"
  else
    DEV="$FS"
  fi
  echo '===DEV==='; printf '%s\n' "$DEV"
  SCMD=$(command -v smartctl 2>/dev/null)
  if [ -n "$SCMD" ] && [ -n "$DEV" ]; then
    if $SCMD -j -V >/dev/null 2>&1; then
      echo '===SMARTJSON==='
      $SCMD -H -i -A -j "$DEV" 2>&1
    else
      echo '===SMART==='
      $SCMD -H -i -A "$DEV" 2>&1
    fi
  else
    echo '===SMART==='
    echo 'SMARTCTL_MISSING'
  fi
else
  echo '===OS==='; echo linux
  SMARTCTL=$(command -v smartctl 2>/dev/null)
  [ -z "$SMARTCTL" ] && [ -x /usr/sbin/smartctl ] && SMARTCTL=/usr/sbin/smartctl
  [ -z "$SMARTCTL" ] && [ -x /sbin/smartctl ] && SMARTCTL=/sbin/smartctl
  [ -z "$SMARTCTL" ] && [ -x /usr/local/sbin/smartctl ] && SMARTCTL=/usr/local/sbin/smartctl
  SCMD="$SMARTCTL"
  SUDO_PFX=""
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1; then
    SUDO_PFX="sudo -n"
    if [ -n "$SMARTCTL" ] && sudo -n "$SMARTCTL" -V >/dev/null 2>&1; then
      SCMD="sudo -n $SMARTCTL"
    fi
  fi
  HAS_JSON=""
  if [ -n "$SCMD" ] && $SCMD -j -V >/dev/null 2>&1; then
    HAS_JSON=1
  fi
  SCAN_OPEN=""
  if [ -n "$SCMD" ]; then
    SCAN_OPEN=$($SCMD --scan-open 2>/dev/null || true)
    [ -z "$SCAN_OPEN" ] && SCAN_OPEN=$($SCMD --scan 2>/dev/null || true)
  fi
  NVMEBIN=$(command -v nvme 2>/dev/null)
  [ -z "$NVMEBIN" ] && [ -x /usr/sbin/nvme ] && NVMEBIN=/usr/sbin/nvme
  [ -z "$NVMEBIN" ] && [ -x /sbin/nvme ] && NVMEBIN=/sbin/nvme
  NCMD=""
  if [ -n "$NVMEBIN" ]; then
    NCMD="$NVMEBIN"
    if [ -n "$SUDO_PFX" ] && sudo -n "$NVMEBIN" version >/dev/null 2>&1; then
      NCMD="$SUDO_PFX $NVMEBIN"
    fi
  fi

  strip_part() {{
    _p="$1"
    case "$_p" in
      /dev/nvme[0-9]*n[0-9]*p[0-9]*) _p="${{_p%p*}}";;
      /dev/mmcblk[0-9]*p[0-9]*) _p="${{_p%p*}}";;
      /dev/sd[a-z]*[0-9]|/dev/vd[a-z]*[0-9]|/dev/hd[a-z]*[0-9]|/dev/xvd[a-z]*[0-9]) _p=$(printf '%s' "$_p" | sed 's/[0-9]*$//');;
    esac
    printf '%s' "$_p"
  }}

  PDEVS=""
  add_pdev() {{
    _cand=$(strip_part "$1")
    [ -z "$_cand" ] && return
    case " $PDEVS " in
      *" $_cand "*) return;;
    esac
    PDEVS="${{PDEVS:+$PDEVS }}$_cand"
  }}

  resolve_dev() {{
    _in="$1"
    [ -z "$_in" ] && return
    _real="$_in"
    [ -e "$_in" ] && _real=$(readlink -f "$_in" 2>/dev/null || printf '%s' "$_in")
    [ -b "$_real" ] || return
    _found=""
    if command -v lsblk >/dev/null 2>&1; then
      _disks=$(lsblk -s -n -r -o NAME,TYPE "$_real" 2>/dev/null | awk '$2=="disk"{{print $1}}')
      [ -z "$_disks" ] && _disks=$(lsblk -s -n -l -o NAME,TYPE "$_real" 2>/dev/null | awk '$2=="disk"{{print $1}}')
      for _dn in $_disks; do
        if [ -b "/dev/$_dn" ]; then
          add_pdev "/dev/$_dn"
          _found=1
        fi
      done
    fi
    if [ -z "$_found" ]; then
      _queue=$(basename "$_real")
      _depth=0
      while [ -n "$_queue" ] && [ "$_depth" -lt 6 ]; do
        _next=""
        for _cur in $_queue; do
          _has_sl=""
          if [ -d "/sys/block/$_cur/slaves" ]; then
            for _sl in /sys/block/"$_cur"/slaves/*; do
              [ -e "$_sl" ] || continue
              _has_sl=1
              _sn=$(basename "$_sl")
              _next="${{_next:+$_next }}$_sn"
            done
          fi
          if [ -z "$_has_sl" ]; then
            add_pdev "/dev/$_cur"
            _found=1
          fi
        done
        _queue="$_next"
        _depth=$((_depth + 1))
      done
    fi
    [ -z "$_found" ] && add_pdev "$_real"
  }}

  resolve_dev "$FS"

  if [ -n "$MNT" ] && command -v btrfs >/dev/null 2>&1; then
    _bdevs=$(btrfs filesystem show "$MNT" 2>/dev/null | awk '/path \/dev\//{{print $NF}}')
    for _bd in $_bdevs; do
      resolve_dev "$_bd"
    done
  fi

  if [ -z "$PDEVS" ] && [ -n "$FS" ] && command -v zpool >/dev/null 2>&1; then
    _pool="${{FS%%/*}}"
    _zdevs=$(zpool status -P "$_pool" 2>/dev/null | awk '$1 ~ /^\/dev\//{{print $1}}')
    for _zd in $_zdevs; do
      resolve_dev "$_zd"
    done
  fi

  if [ -z "$PDEVS" ]; then
    echo '===SCOPE_NOTE==='
    echo '该挂载点为聚合/虚拟文件系统，已列出宿主机检测到的物理磁盘'
    if [ -n "$SCAN_OPEN" ]; then
      _sdevs=$(printf '%s\n' "$SCAN_OPEN" | awk '$1 ~ /^\/dev\//{{print $1}}' | sort -u)
      for _sd in $_sdevs; do
        case "$_sd" in
          /dev/bus/*) continue;;
          /dev/nvme[0-9]*)
            if [ -b "${{_sd}}n1" ]; then add_pdev "${{_sd}}n1"; else add_pdev "$_sd"; fi;;
          *) add_pdev "$_sd";;
        esac
      done
    fi
    for _sb in /sys/block/*; do
      [ -d "$_sb" ] || continue
      _bn=$(basename "$_sb")
      case "$_bn" in
        loop*|ram*|dm-*|md*|zram*|sr*|fd*|nbd*|mmcblk*boot*|mmcblk*rpmb*) continue;;
      esac
      [ -b "/dev/$_bn" ] && add_pdev "/dev/$_bn"
    done
  fi

  smart_has_data() {{
    _txt="$1"
    if [ -n "$HAS_JSON" ]; then
      printf '%s\n' "$_txt" | grep -qiE '"smart_status"|"model_name"|"scsi_model_name"|"nvme_smart_health_information_log"|"ata_smart_attributes"|"power_on_time"' \
        && ! printf '%s\n' "$_txt" | grep -qiE '"exit_status":[[:space:]]*2,|open device:.*failed|INQUIRY failed|Unable to detect device type'
    else
      ! printf '%s\n' "$_txt" | grep -qiE 'open device:.*failed|INQUIRY failed|Read Device Identity failed|Unable to detect device type' \
        && printf '%s\n' "$_txt" | grep -qiE 'SMART overall-health|SMART Health Status|Device Model:|Model Number:|Product:|Serial [Nn]umber:|Power On Hours|Power_On_Hours|Accumulated power on time|Current Drive Temperature'
    fi
  }}

  emit_smart() {{
    if [ -n "$HAS_JSON" ]; then
      echo '===SMARTJSON==='
    else
      echo '===SMART==='
    fi
    printf '%s\n' "$1"
  }}

  run_smart_cmd() {{
    _dev="$1"
    _dt="$2"
    if [ -n "$HAS_JSON" ]; then
      if [ -n "$_dt" ]; then
        $SCMD -d "$_dt" -H -i -A -j "$_dev" 2>&1
      else
        $SCMD -H -i -A -j "$_dev" 2>&1
      fi
    else
      if [ -n "$_dt" ]; then
        $SCMD -d "$_dt" -H -i -A "$_dev" 2>&1
      else
        $SCMD -H -i -A "$_dev" 2>&1
      fi
    fi
  }}

  scan_dtype_for() {{
    _dev="$1"
    _nc="$2"
    [ -z "$SCAN_OPEN" ] && return
    _dt=$(printf '%s\n' "$SCAN_OPEN" | awk -v d="$_dev" '$1==d{{for(i=2;i<=NF;i++) if($i=="-d" && i+1<=NF){{print $(i+1); exit}}}}')
    if [ -z "$_dt" ] && [ -n "$_nc" ]; then
      _dt=$(printf '%s\n' "$SCAN_OPEN" | awk -v d="/dev/$_nc" '$1==d{{for(i=2;i<=NF;i++) if($i=="-d" && i+1<=NF){{print $(i+1); exit}}}}')
    fi
    printf '%s' "$_dt"
  }}

  emit_sysfs_for() {{
    _base="$1"
    _nc="$2"
    if [ -n "$_base" ] && [ -d "/sys/block/$_base" ]; then
      if [ -r "/sys/block/$_base/device/model" ]; then
        echo '===SYSMODEL==='; cat "/sys/block/$_base/device/model" 2>/dev/null
      elif [ -r "/sys/block/$_base/device/name" ]; then
        echo '===SYSMODEL==='; cat "/sys/block/$_base/device/name" 2>/dev/null
      fi
      [ -r "/sys/block/$_base/device/serial" ] && {{ echo '===SYSSERIAL==='; cat "/sys/block/$_base/device/serial" 2>/dev/null; }}
      [ -r "/sys/block/$_base/size" ] && {{ echo '===SYSSIZE==='; cat "/sys/block/$_base/size" 2>/dev/null; }}
      [ -r "/sys/block/$_base/device/life_time" ] && {{ echo '===EMMC_LIFE==='; cat "/sys/block/$_base/device/life_time" 2>/dev/null; }}
      [ -r "/sys/block/$_base/device/pre_eol_info" ] && {{ echo '===EMMC_EOL==='; cat "/sys/block/$_base/device/pre_eol_info" 2>/dev/null; }}
      _tf=""
      for _hf in /sys/block/"$_base"/device/hwmon/hwmon*/temp1_input /sys/block/"$_base"/device/nvme/"$_nc"/hwmon/hwmon*/temp1_input /sys/class/nvme/"$_nc"/hwmon*/temp1_input /sys/class/nvme/"$_nc"/device/hwmon/hwmon*/temp1_input; do
        if [ -r "$_hf" ]; then
          echo '===HWMONTEMP==='; cat "$_hf" 2>/dev/null
          _tf=1; break
        fi
      done
      if [ -z "$_tf" ] && [ -n "$_nc" ]; then
        for _h in /sys/class/hwmon/hwmon*; do
          [ -r "$_h/name" ] && [ -r "$_h/temp1_input" ] || continue
          if [ "$(cat "$_h/name" 2>/dev/null)" = "nvme" ]; then
            echo '===HWMONTEMP==='; cat "$_h/temp1_input" 2>/dev/null
            break
          fi
        done
      fi
    fi
    if [ -n "$_nc" ] && [ -d "/sys/class/nvme/$_nc" ]; then
      [ -r "/sys/class/nvme/$_nc/model" ] && {{ echo '===SYSMODEL==='; cat "/sys/class/nvme/$_nc/model" 2>/dev/null; }}
      [ -r "/sys/class/nvme/$_nc/serial" ] && {{ echo '===SYSSERIAL==='; cat "/sys/class/nvme/$_nc/serial" 2>/dev/null; }}
    fi
  }}

  probe_megaraid() {{
    _pdev="$1"
    _base="$2"
    _raw_out="$3"
    _scsi_addr=""
    [ -L "/sys/block/$_base/device" ] && _scsi_addr=$(basename "$(readlink -f "/sys/block/$_base/device" 2>/dev/null)" 2>/dev/null)
    _scsi_t=$(printf '%s' "$_scsi_addr" | cut -d: -f3)
    case "$_scsi_t" in ''|*[!0-9]*) _scsi_t="";; esac

    _cli_dids=""
    _rcli=""
    for _bin in storcli64 storcli perccli64 perccli /opt/MegaRAID/storcli/storcli64 /opt/MegaRAID/perccli/perccli64; do
      if command -v "$_bin" >/dev/null 2>&1; then _rcli=$(command -v "$_bin"); break
      elif [ -x "$_bin" ]; then _rcli="$_bin"; break; fi
    done
    if [ -n "$_rcli" ] && [ -n "$_scsi_t" ]; then
      if [ -n "$SUDO_PFX" ]; then
        if sudo -n "$_rcli" -v >/dev/null 2>&1; then _rcli="$SUDO_PFX $_rcli"; else _rcli=""; fi
      fi
      [ -n "$_rcli" ] && _cli_dids=$($_rcli /call/v"$_scsi_t" show all 2>/dev/null | awk '/^[0-9]+:[0-9]+[[:space:]]+[0-9]+/{{print $2}}')
    fi
    if [ -z "$_cli_dids" ] && [ -n "$_scsi_t" ]; then
      _mcli=""
      for _bin in megacli MegaCli64 /opt/MegaRAID/MegaCli/MegaCli64; do
        if command -v "$_bin" >/dev/null 2>&1; then _mcli=$(command -v "$_bin"); break
        elif [ -x "$_bin" ]; then _mcli="$_bin"; break; fi
      done
      if [ -n "$_mcli" ]; then
        if [ -n "$SUDO_PFX" ]; then
          if sudo -n "$_mcli" -v >/dev/null 2>&1; then _mcli="$SUDO_PFX $_mcli"; else _mcli=""; fi
        fi
        [ -n "$_mcli" ] && _cli_dids=$($_mcli -LdPdInfo -aALL -NoLog 2>/dev/null | awk -v vd="$_scsi_t" '/^Virtual Drive:/{{in_vd=($3==vd)}} in_vd && /^Device Id:/{{print $3}}')
      fi
    fi

    _emitted=0
    try_one_did() {{
      _did="$1"
      _o=$(run_smart_cmd "$_pdev" "megaraid,$_did")
      if smart_has_data "$_o"; then
        [ "$_emitted" -gt 0 ] && echo '===ITEM==='
        printf '===DEV===\n%s (megaraid,%s)\n' "$_pdev" "$_did"
        emit_smart "$_o"
        _emitted=$((_emitted + 1))
        return 0
      fi
      if printf '%s\n' "$_o" | grep -qiE 'No such device|INQUIRY failed|does not exist'; then
        return 1
      fi
      _o=$(run_smart_cmd "$_pdev" "sat+megaraid,$_did")
      if smart_has_data "$_o"; then
        [ "$_emitted" -gt 0 ] && echo '===ITEM==='
        printf '===DEV===\n%s (sat+megaraid,%s)\n' "$_pdev" "$_did"
        emit_smart "$_o"
        _emitted=$((_emitted + 1))
        return 0
      fi
      return 1
    }}

    if [ -n "$_cli_dids" ]; then
      for _d in $_cli_dids; do
        try_one_did "$_d" || true
        [ "$_emitted" -ge 12 ] && break
      done
    fi
    if [ "$_emitted" -eq 0 ] && [ -n "$_scsi_t" ]; then
      try_one_did "$_scsi_t" || true
    fi
    if [ "$_emitted" -eq 0 ]; then
      _scan_dids=$(printf '%s\n' "$SCAN_OPEN" | grep -oE 'megaraid,[0-9]+' | cut -d, -f2 | sort -nu)
      _cand="$_scan_dids"
      [ -z "$_cand" ] && _cand="0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31"
      for _d in $_cand; do
        [ "$_d" = "$_scsi_t" ] && continue
        try_one_did "$_d" || true
        [ "$_emitted" -ge 8 ] && break
      done
      if [ "$_emitted" -eq 0 ] && [ -z "$_scan_dids" ]; then
        for _d in 32 33 34 35 36 37 38 39 40 41 42 43 44 45 46 47 48 49 50 51 52 53 54 55 56 57 58 59 60 61 62 63; do
          [ "$_d" = "$_scsi_t" ] && continue
          try_one_did "$_d" || true
          [ "$_emitted" -ge 8 ] && break
        done
      fi
    fi
    if [ "$_emitted" -eq 0 ]; then
      emit_smart "$_raw_out"
    fi
  }}

  probe_one_disk() {{
    _pdev="$1"
    echo '===ITEM==='
    echo '===DEV==='; printf '%s\n' "$_pdev"
    _base=$(basename "$_pdev" 2>/dev/null)
    _nc=""
    case "$_base" in
      nvme[0-9]*n[0-9]*) _nc=$(printf '%s' "$_base" | sed 's/n[0-9]*$//');;
      nvme[0-9]*) _nc="$_base";;
    esac
    emit_sysfs_for "$_base" "$_nc"

    if [ -z "$SCMD" ]; then
      echo '===SMART==='
      echo 'SMARTCTL_MISSING'
    elif [ -b "$_pdev" ] || [ -c "$_pdev" ]; then
      _dt=$(scan_dtype_for "$_pdev" "$_nc")
      _target="$_pdev"
      [ -n "$_nc" ] && [ -c "/dev/$_nc" ] && [ "$_dt" = "nvme" ] && _target="/dev/$_nc"
      _out=$(run_smart_cmd "$_target" "$_dt")
      if printf '%s\n' "$_out" | grep -qi 'megaraid'; then
        probe_megaraid "$_pdev" "$_base" "$_out"
      elif printf '%s\n' "$_out" | grep -qi 'cciss'; then
        _cok=""
        for _ci in 0 1 2 3 4 5 6 7; do
          _co=$(run_smart_cmd "$_pdev" "cciss,$_ci")
          if smart_has_data "$_co"; then
            printf '===DEV===\n%s (cciss,%s)\n' "$_pdev" "$_ci"
            emit_smart "$_co"
            _cok=1; break
          fi
        done
        [ -z "$_cok" ] && emit_smart "$_out"
      elif smart_has_data "$_out"; then
        emit_smart "$_out"
      else
        _fb_ok=""
        if [ -n "$_nc" ] && [ -c "/dev/$_nc" ]; then
          _no=$(run_smart_cmd "/dev/$_nc" "nvme")
          if smart_has_data "$_no"; then
            emit_smart "$_no"
            _fb_ok=1
          fi
        else
          case "$_base" in
            mmcblk*) ;;
            *)
              for _try_dt in sat sat,12 scsi; do
                [ "$_try_dt" = "$_dt" ] && continue
                _fo=$(run_smart_cmd "$_pdev" "$_try_dt")
                if smart_has_data "$_fo"; then
                  emit_smart "$_fo"
                  _fb_ok=1; break
                fi
              done;;
          esac
        fi
        [ -z "$_fb_ok" ] && emit_smart "$_out"
      fi
    else
      echo '===SMART==='
      echo 'DEVICE_NOT_BLOCK'
    fi

    if [ -n "$_nc" ] && [ -n "$NCMD" ]; then
      echo '===NVMELOG==='
      $NCMD smart-log "$_pdev" 2>&1 || $NCMD smart-log "/dev/$_nc" 2>&1
    fi
  }}

  if [ -z "$PDEVS" ]; then
    echo '===ITEM==='
    echo '===DEV==='; printf '%s\n' "$FS"
    echo '===SMART==='
    echo 'DEVICE_NOT_BLOCK'
  else
    IO_T0=$(awk '{{printf "%.0f", $1*1000}}' /proc/uptime 2>/dev/null || echo 0)
    IO_SNAP=""
    for _pd in $PDEVS; do
      _bn=$(basename "$_pd" 2>/dev/null)
      if [ -r "/sys/block/$_bn/stat" ]; then
        _tk=$(awk '{{print $10}}' "/sys/block/$_bn/stat" 2>/dev/null || echo "")
        [ -n "$_tk" ] && IO_SNAP="${{IO_SNAP:+$IO_SNAP }}$_bn=$_tk"
      fi
    done

    _cnt=0
    for _pd in $PDEVS; do
      probe_one_disk "$_pd"
      _cnt=$((_cnt + 1))
      [ "$_cnt" -ge 16 ] && break
    done

    if [ -n "$IO_SNAP" ] && [ "$IO_T0" -gt 0 ] 2>/dev/null; then
      IO_T1=$(awk '{{printf "%.0f", $1*1000}}' /proc/uptime 2>/dev/null || echo 0)
      if [ $((IO_T1 - IO_T0)) -lt 400 ] 2>/dev/null; then
        sleep 0.4 2>/dev/null || sleep 1
        IO_T1=$(awk '{{printf "%.0f", $1*1000}}' /proc/uptime 2>/dev/null || echo 0)
      fi
      IO_DT=$((IO_T1 - IO_T0))
      if [ "$IO_DT" -gt 0 ] 2>/dev/null; then
        echo '===BUSY==='
        for _kv in $IO_SNAP; do
          _bn="${{_kv%%=*}}"
          _t0="${{_kv#*=}}"
          [ -r "/sys/block/$_bn/stat" ] || continue
          _t1=$(awk '{{print $10}}' "/sys/block/$_bn/stat" 2>/dev/null || echo "")
          [ -n "$_t1" ] || continue
          awk -v d="/dev/$_bn" -v a="$_t0" -v b="$_t1" -v dt="$IO_DT" 'BEGIN{{
            diff = b - a;
            if (diff < 0) diff = 0;
            pct = int((diff * 100 / dt) + 0.5);
            if (pct > 100) pct = 100;
            printf "%s\t%d\n", d, pct;
          }}'
        done
      fi
    fi
  fi
fi"#
    )
}

fn build_windows_disk_detail_ps(mount: &str) -> String {
    let dl = mount
        .trim()
        .chars()
        .next()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .unwrap_or('C');
    format!(
        r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$ProgressPreference='SilentlyContinue'
$part=Get-Partition -DriveLetter '{dl}'
if($part){{
$disk=Get-Disk -Number $part.DiskNumber
if($disk){{
"===DEV===";"Disk $($disk.Number)"
"===SYSMODEL===";$disk.Model
"===SYSSERIAL===";$disk.SerialNumber
"===HEALTH===";"$($disk.HealthStatus)"
"===SYSSIZE===";[int64]($disk.Size/512)
$pd=gcim Win32_PerfFormattedData_PerfDisk_PhysicalDisk|?{{$_.Name -like "$($disk.Number) *"}}|select -f 1
if($pd -and $null -ne $pd.PercentDiskTime){{"===BUSY===";"$([math]::Min(100,[int]$pd.PercentDiskTime))"}}
$rel=$disk|Get-StorageReliabilityCounter
if($rel){{
if($null -ne $rel.Temperature){{"===TEMP===";"$($rel.Temperature)"}}
if($null -ne $rel.PowerOnHours){{"===POH===";"$($rel.PowerOnHours)"}}
if($null -ne $rel.StartStopCycleCount){{"===PCC===";"$($rel.StartStopCycleCount)"}}
}}else{{
"===NOTE===";"需要管理员权限读取 S.M.A.R.T. 计数器"
}}
}}
}}else{{
"===NOTE===";"未找到对应物理磁盘"
}}"#
    )
}

fn parse_first_u64(s: &str) -> Option<u64> {
    let cleaned: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == ',')
        .collect::<String>()
        .replace(',', "");
    if cleaned.is_empty() {
        None
    } else {
        cleaned.parse::<u64>().ok()
    }
}

fn format_bytes_human(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TiB", b / TIB)
    } else if b >= GIB {
        format!("{:.1} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.0} MiB", b / MIB)
    } else {
        format!("{bytes} B")
    }
}

#[derive(Default)]
struct SmartParseFlags {
    smart_missing: bool,
    smart_perm_denied: bool,
    smart_not_supported: bool,
    smart_err_line: String,
    notes: Vec<String>,
}

fn parse_smart_json(out: &mut DiskSmartItem, flags: &mut SmartParseFlags, raw: &str) {
    let Some(start) = raw.find('{') else {
        return;
    };
    let Some(end) = raw.rfind('}') else {
        return;
    };
    if end <= start {
        return;
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw[start..=end]) else {
        return;
    };

    if let Some(msgs) = val
        .get("smartctl")
        .and_then(|s| s.get("messages"))
        .and_then(|m| m.as_array())
    {
        for msg in msgs {
            if let Some(s) = msg.get("string").and_then(|v| v.as_str()) {
                let lower = s.to_ascii_lowercase();
                if lower.contains("permission denied") || lower.contains("operation not permitted")
                {
                    flags.smart_perm_denied = true;
                }
                if lower.contains("smart support is: unavailable")
                    || lower.contains("unable to detect device type")
                    || lower.contains("operation not supported")
                {
                    flags.smart_not_supported = true;
                }
                if flags.smart_err_line.is_empty()
                    && (lower.contains("failed:")
                        || lower.starts_with("smartctl open device:")
                        || lower.starts_with("read device identity failed"))
                {
                    flags.smart_err_line = s.trim().to_string();
                }
            }
        }
    }

    if let Some(m) = val
        .get("model_name")
        .or_else(|| val.get("scsi_model_name"))
        .or_else(|| val.get("scsi_product"))
        .or_else(|| val.get("model_family"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.model = m.to_string();
    }
    if let Some(s) = val
        .get("serial_number")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.serial = s.to_string();
    }
    if let Some(bytes) = val
        .get("user_capacity")
        .and_then(|u| u.get("bytes"))
        .and_then(|v| v.as_u64())
        .or_else(|| val.get("nvme_total_capacity").and_then(|v| v.as_u64()))
    {
        if bytes > 0 {
            out.size = format_bytes_human(bytes);
        }
    }
    if let Some(passed) = val
        .get("smart_status")
        .and_then(|s| s.get("passed"))
        .and_then(|v| v.as_bool())
    {
        out.health = if passed {
            "PASSED".to_string()
        } else {
            "FAILED".to_string()
        };
    }
    if let Some(t) = val
        .get("temperature")
        .and_then(|t| t.get("current"))
        .and_then(|v| v.as_i64())
    {
        if (0..150).contains(&t) {
            out.temperature = Some(t as i32);
        }
    }
    if let Some(h) = val
        .get("power_on_time")
        .and_then(|p| p.get("hours"))
        .and_then(|v| v.as_u64())
    {
        out.power_on_hours = Some(h);
    }
    if let Some(c) = val
        .get("power_cycle_count")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            val.get("scsi_start_stop_cycle_counter")
                .and_then(|s| s.get("accumulated_start_stop_cycles"))
                .and_then(|v| v.as_u64())
        })
    {
        out.power_cycles = Some(c);
    }
    if let Some(defects) = val.get("scsi_grown_defect_list").and_then(|v| v.as_u64()) {
        if out.media_errors.is_none() {
            out.media_errors = Some(defects);
        }
    }

    if let Some(nvme) = val.get("nvme_smart_health_information_log") {
        if out.health.is_empty() {
            if let Some(cw) = nvme.get("critical_warning").and_then(|v| v.as_u64()) {
                out.health = if cw == 0 {
                    "PASSED".to_string()
                } else {
                    format!("WARNING ({cw})")
                };
            }
        }
        if out.temperature.is_none() {
            if let Some(t) = nvme.get("temperature").and_then(|v| v.as_i64()) {
                if (0..150).contains(&t) {
                    out.temperature = Some(t as i32);
                }
            }
        }
        if out.power_on_hours.is_none() {
            out.power_on_hours = nvme.get("power_on_hours").and_then(|v| v.as_u64());
        }
        if out.power_cycles.is_none() {
            out.power_cycles = nvme.get("power_cycles").and_then(|v| v.as_u64());
        }
        if out.percentage_used.is_none() {
            out.percentage_used = nvme.get("percentage_used").and_then(|v| v.as_u64());
        }
        if out.available_spare.is_none() {
            out.available_spare = nvme.get("available_spare").and_then(|v| v.as_u64());
        }
        if out.media_errors.is_none() {
            out.media_errors = nvme.get("media_errors").and_then(|v| v.as_u64());
        }
    }

    if let Some(table) = val
        .get("ata_smart_attributes")
        .and_then(|a| a.get("table"))
        .and_then(|t| t.as_array())
    {
        for attr in table {
            let id = attr.get("id").and_then(|v| v.as_u64()).unwrap_or(0);
            let name = attr.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let raw_val = attr
                .get("raw")
                .and_then(|r| r.get("value"))
                .and_then(|v| v.as_u64());
            let raw_str = attr
                .get("raw")
                .and_then(|r| r.get("string"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let norm_val = attr.get("value").and_then(|v| v.as_u64());

            if (id == 9 || name == "Power_On_Hours") && out.power_on_hours.is_none() {
                let h = raw_str
                    .split(['h', ' ', '+', '('])
                    .next()
                    .and_then(parse_first_u64)
                    .or_else(|| raw_val.map(|v| v & 0xFFFF_FFFF));
                if let Some(h) = h {
                    out.power_on_hours = Some(h);
                }
            } else if (id == 12 || name == "Power_Cycle_Count") && out.power_cycles.is_none() {
                if let Some(c) = raw_val.or_else(|| parse_first_u64(raw_str)) {
                    out.power_cycles = Some(c);
                }
            } else if (id == 194
                || id == 190
                || name == "Temperature_Celsius"
                || name == "Airflow_Temperature_Cel")
                && out.temperature.is_none()
            {
                let t = raw_str
                    .split([' ', '(', '/', 'C', '°'])
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .or_else(|| raw_val.map(|v| (v & 0xFF) as i32));
                if let Some(t) = t {
                    if (0..150).contains(&t) {
                        out.temperature = Some(t);
                    }
                }
            } else if matches!(id, 231 | 233)
                && out.percentage_used.is_none()
                && norm_val.is_some_and(|v| v <= 100)
            {
                if let Some(left) = norm_val {
                    out.percentage_used = Some(100u64.saturating_sub(left));
                }
            } else if matches!(id, 5 | 197 | 198) && out.media_errors.is_none() {
                if let Some(e) = raw_val {
                    if e > 0 {
                        out.media_errors = Some(e);
                    }
                }
            }
        }
    }
}

fn parse_emmc_hex(s: &str) -> Option<u64> {
    let t = s.trim();
    let hex = t
        .strip_prefix("0x")
        .or_else(|| t.strip_prefix("0X"))
        .unwrap_or(t);
    u64::from_str_radix(hex, 16).ok()
}

fn parse_disk_item(default_device: &str, block: &str) -> DiskSmartItem {
    let mut out = DiskSmartItem {
        device: default_device.to_string(),
        ..Default::default()
    };
    let mut section = "";
    let mut flags = SmartParseFlags::default();
    let mut json_buf = String::new();

    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(tag) = trimmed
            .strip_prefix("===")
            .and_then(|s| s.strip_suffix("==="))
        {
            if section == "SMARTJSON" && !json_buf.is_empty() {
                parse_smart_json(&mut out, &mut flags, &json_buf);
                json_buf.clear();
            }
            section = tag;
            continue;
        }
        match section {
            "DEV" => out.device = trimmed.to_string(),
            "SYSMODEL" if out.model.is_empty() => out.model = trimmed.to_string(),
            "SYSSERIAL" if out.serial.is_empty() => out.serial = trimmed.to_string(),
            "HEALTH" if out.health.is_empty() => out.health = trimmed.to_string(),
            "TEMP" if out.temperature.is_none() => {
                out.temperature = trimmed.parse::<i32>().ok();
            }
            "BUSY" if out.busy_percent.is_none() => {
                if let Ok(v) = trimmed.parse::<u8>() {
                    out.busy_percent = Some(v.min(100));
                }
            }
            "POH" if out.power_on_hours.is_none() => {
                out.power_on_hours = trimmed.parse::<u64>().ok();
            }
            "PCC" if out.power_cycles.is_none() => {
                out.power_cycles = trimmed.parse::<u64>().ok();
            }
            "SYSSIZE" if out.size.is_empty() => {
                if let Ok(sectors) = trimmed.parse::<u64>() {
                    if sectors > 0 {
                        out.size = format_bytes_human(sectors.saturating_mul(512));
                    }
                }
            }
            "EMMC_EOL" if out.health.is_empty() => {
                if let Some(v) = parse_emmc_hex(trimmed) {
                    out.health = match v {
                        1 => "PASSED".to_string(),
                        2 => "WARNING".to_string(),
                        3 => "FAILED".to_string(),
                        _ => String::new(),
                    };
                }
            }
            "EMMC_LIFE" if out.percentage_used.is_none() => {
                let max_est = trimmed
                    .split_whitespace()
                    .filter_map(parse_emmc_hex)
                    .filter(|&v| (1..=11).contains(&v))
                    .max();
                if let Some(est) = max_est {
                    out.percentage_used = Some((est.saturating_mul(10)).min(100));
                }
            }
            "HWMONTEMP" if out.temperature.is_none() => {
                if let Ok(v) = trimmed.parse::<f64>() {
                    let c = if v > 200.0 { v / 1000.0 } else { v };
                    if (0.0..150.0).contains(&c) {
                        out.temperature = Some(c.round() as i32);
                    }
                }
            }
            "NOTE" => {
                if !flags.notes.contains(&trimmed.to_string()) {
                    flags.notes.push(trimmed.to_string());
                }
            }
            "DISKUTIL" => {
                if let Some((k, v)) = trimmed.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("Device / Media Name") && out.model.is_empty() {
                        out.model = val.to_string();
                    } else if key.eq_ignore_ascii_case("SMART Status") && out.health.is_empty() {
                        out.health = val.to_string();
                    } else if key.eq_ignore_ascii_case("Disk Size") && out.size.is_empty() {
                        out.size = val.to_string();
                    }
                }
            }
            "SMARTJSON" => {
                json_buf.push_str(line);
                json_buf.push('\n');
            }
            "SMART" => {
                if trimmed == "SMARTCTL_MISSING" {
                    flags.smart_missing = true;
                    continue;
                }
                if trimmed == "DEVICE_NOT_BLOCK" {
                    flags.notes.push("该挂载点不是块设备".to_string());
                    continue;
                }
                let lower = trimmed.to_ascii_lowercase();
                if lower.contains("permission denied") || lower.contains("operation not permitted")
                {
                    flags.smart_perm_denied = true;
                }
                if flags.smart_err_line.is_empty()
                    && (lower.starts_with("smartctl open device:")
                        || lower.starts_with("read device identity failed")
                        || lower.contains("failed:"))
                {
                    flags.smart_err_line = trimmed.to_string();
                }
                if lower.contains("smart support is: unavailable")
                    || lower.contains("unable to detect device type")
                    || lower.contains("operation not supported")
                {
                    flags.smart_not_supported = true;
                }

                if lower.starts_with("accumulated power on time") {
                    if let Some(tok) = trimmed.split_whitespace().last() {
                        if let Some(h) = tok.split(':').next().and_then(parse_first_u64) {
                            out.power_on_hours = Some(h);
                        }
                    }
                } else if lower.starts_with("number of hours powered up") {
                    if let Some((_, rhs)) = trimmed.split_once('=') {
                        if let Some(h) = rhs.trim().split('.').next().and_then(parse_first_u64) {
                            out.power_on_hours = Some(h);
                        }
                    }
                }

                if let Some((k, v)) = trimmed.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    match key {
                        "Device Model" | "Model Number" | "Product" if !val.is_empty() => {
                            out.model = val.to_string();
                        }
                        "Serial Number" | "Serial number" if !val.is_empty() => {
                            out.serial = val.to_string();
                        }
                        "SMART overall-health self-assessment test result"
                        | "SMART Health Status"
                            if !val.is_empty() =>
                        {
                            out.health = val.to_string();
                        }
                        "User Capacity" | "Total NVM Capacity" if !val.is_empty() => {
                            if let Some(idx) = val.find('[') {
                                if let Some(end) = val[idx + 1..].find(']') {
                                    out.size = val[idx + 1..idx + 1 + end].to_string();
                                }
                            } else if out.size.is_empty() {
                                out.size = val.to_string();
                            }
                        }
                        "Power On Hours" => {
                            if let Some(h) = parse_first_u64(val) {
                                out.power_on_hours = Some(h);
                            }
                        }
                        "Power Cycles" | "Accumulated start-stop cycles" => {
                            if let Some(c) = parse_first_u64(val) {
                                out.power_cycles = Some(c);
                            }
                        }
                        "Percentage Used" => {
                            out.percentage_used = parse_first_u64(val);
                        }
                        "Available Spare" => {
                            out.available_spare = parse_first_u64(val);
                        }
                        "Media and Data Integrity Errors" => {
                            out.media_errors = parse_first_u64(val);
                        }
                        "Elements in grown defect list" if out.media_errors.is_none() => {
                            out.media_errors = parse_first_u64(val);
                        }
                        "Temperature" | "Current Drive Temperature" | "Temperature Sensor 1" => {
                            if out.temperature.is_none() || key == "Temperature" {
                                if let Some(t) = val
                                    .split([' ', '°', 'C'])
                                    .next()
                                    .and_then(|s| s.parse::<i32>().ok())
                                {
                                    if (0..150).contains(&t) {
                                        out.temperature = Some(t);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }

                // SATA SMART attribute table: ID# ATTRIBUTE_NAME ... RAW_VALUE
                let cols: Vec<&str> = trimmed.split_whitespace().collect();
                if cols.len() >= 10 && cols[0].chars().all(|c| c.is_ascii_digit()) {
                    let attr = cols[1];
                    let raw_val = cols[9];
                    match attr {
                        "Power_On_Hours" if out.power_on_hours.is_none() => {
                            if let Some(h) = raw_val
                                .split(['h', ' ', '+'])
                                .next()
                                .and_then(parse_first_u64)
                            {
                                out.power_on_hours = Some(h);
                            }
                        }
                        "Power_Cycle_Count" if out.power_cycles.is_none() => {
                            if let Some(c) = parse_first_u64(raw_val) {
                                out.power_cycles = Some(c);
                            }
                        }
                        "Temperature_Celsius" | "Airflow_Temperature_Cel"
                            if out.temperature.is_none() =>
                        {
                            if let Some(t) = raw_val
                                .split(['(', '/', 'C'])
                                .next()
                                .and_then(|s| s.parse::<i32>().ok())
                            {
                                if (0..150).contains(&t) {
                                    out.temperature = Some(t);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            "NVMELOG" => {
                let lower = trimmed.to_ascii_lowercase();
                if lower.contains("permission denied") || lower.contains("operation not permitted")
                {
                    flags.smart_perm_denied = true;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim();
                    match key.as_str() {
                        "critical_warning" if out.health.is_empty() => {
                            if let Some(cw) = parse_first_u64(val) {
                                out.health = if cw == 0 {
                                    "PASSED".to_string()
                                } else {
                                    format!("WARNING ({cw})")
                                };
                            }
                        }
                        "temperature" if out.temperature.is_none() => {
                            if let Some(t) = val
                                .split([' ', '°', 'C'])
                                .next()
                                .and_then(|s| s.parse::<i32>().ok())
                            {
                                if (0..150).contains(&t) {
                                    out.temperature = Some(t);
                                }
                            }
                        }
                        "power_on_hours" if out.power_on_hours.is_none() => {
                            out.power_on_hours = parse_first_u64(val);
                        }
                        "power_cycles" if out.power_cycles.is_none() => {
                            out.power_cycles = parse_first_u64(val);
                        }
                        "percentage_used" if out.percentage_used.is_none() => {
                            out.percentage_used = parse_first_u64(val);
                        }
                        "available_spare" if out.available_spare.is_none() => {
                            out.available_spare = parse_first_u64(val);
                        }
                        "media_errors" if out.media_errors.is_none() => {
                            out.media_errors = parse_first_u64(val);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if section == "SMARTJSON" && !json_buf.is_empty() {
        parse_smart_json(&mut out, &mut flags, &json_buf);
    }

    if out.health.is_empty()
        && out.power_on_hours.is_none()
        && out.power_cycles.is_none()
        && out.percentage_used.is_none()
    {
        if flags.smart_missing {
            flags
                .notes
                .push("目标主机未安装 smartctl（smartmontools）".to_string());
        } else if flags.smart_perm_denied {
            flags
                .notes
                .push("权限不足，需要 root 或免密 sudo 运行 smartctl 读取 SMART 信息".to_string());
        } else if flags.smart_not_supported {
            flags
                .notes
                .push("该设备不支持或未启用 SMART（常见于虚拟机/虚拟磁盘）".to_string());
        } else if !flags.smart_err_line.is_empty() {
            flags.notes.push(flags.smart_err_line);
        }
    }
    out.note = flags.notes.join("；");
    out
}

fn parse_disk_detail(fs: String, mount: String, raw: &str) -> DiskSmartDetail {
    let mut scope_note = String::new();
    let mut in_scope_note = false;
    let mut in_busy_map = false;
    let mut busy_by_dev: std::collections::HashMap<String, u8> = std::collections::HashMap::new();
    let mut item_blocks: Vec<String> = Vec::new();
    let mut cur_block = String::new();
    let mut saw_item_marker = false;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "===SCOPE_NOTE===" {
            in_scope_note = true;
            in_busy_map = false;
            continue;
        }
        if trimmed == "===BUSY===" && saw_item_marker {
            in_busy_map = true;
            in_scope_note = false;
            continue;
        }
        if trimmed == "===ITEM===" {
            in_scope_note = false;
            in_busy_map = false;
            if saw_item_marker && !cur_block.trim().is_empty() {
                item_blocks.push(std::mem::take(&mut cur_block));
            }
            saw_item_marker = true;
            continue;
        }
        if in_busy_map {
            if trimmed.starts_with("===") && trimmed.ends_with("===") {
                in_busy_map = false;
            } else {
                if let Some((dev, pct_s)) = trimmed.split_once('\t') {
                    if let Ok(pct) = pct_s.trim().parse::<u8>() {
                        busy_by_dev.insert(dev.trim().to_string(), pct.min(100));
                    }
                }
                continue;
            }
        }
        if in_scope_note {
            if trimmed.starts_with("===") && trimmed.ends_with("===") {
                in_scope_note = false;
            } else if !trimmed.is_empty() {
                if !scope_note.is_empty() {
                    scope_note.push('；');
                }
                scope_note.push_str(trimmed);
                continue;
            }
        }
        cur_block.push_str(line);
        cur_block.push('\n');
    }
    if !cur_block.trim().is_empty() {
        item_blocks.push(cur_block);
    }

    let mut items: Vec<DiskSmartItem> = item_blocks
        .iter()
        .map(|blk| parse_disk_item(&fs, blk))
        .collect();
    if items.is_empty() {
        items.push(DiskSmartItem {
            device: fs.clone(),
            ..Default::default()
        });
    }

    // Attach per-block-device busy utilization (matches `/dev/sdb` as well as
    // `/dev/sdb (megaraid,1)`).
    if !busy_by_dev.is_empty() {
        for item in &mut items {
            if item.busy_percent.is_some() {
                continue;
            }
            let base_dev = item.device.split_whitespace().next().unwrap_or("");
            if let Some(&pct) = busy_by_dev
                .get(&item.device)
                .or_else(|| busy_by_dev.get(base_dev))
            {
                item.busy_percent = Some(pct);
            }
        }
    }

    // Deduplicate identical physical disks (e.g. same device + serial).
    let mut deduped: Vec<DiskSmartItem> = Vec::with_capacity(items.len());
    for item in items {
        let dup = deduped
            .iter()
            .any(|d| d.device == item.device && d.serial == item.serial);
        if !dup {
            deduped.push(item);
        }
    }

    let first = deduped.first().cloned().unwrap_or_default();
    let mut top_note = first.note.clone();
    if !scope_note.is_empty() {
        if top_note.is_empty() {
            top_note = scope_note;
        } else {
            top_note = format!("{scope_note}；{top_note}");
        }
    }

    DiskSmartDetail {
        device: first.device,
        fs,
        mount,
        model: first.model,
        serial: first.serial,
        health: first.health,
        temperature: first.temperature,
        busy_percent: first.busy_percent,
        power_on_hours: first.power_on_hours,
        power_cycles: first.power_cycles,
        percentage_used: first.percentage_used,
        available_spare: first.available_spare,
        media_errors: first.media_errors,
        size: first.size,
        note: top_note,
        disks: deduped,
    }
}

pub(crate) async fn get_disk_detail(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<DiskDetailQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let fs = query.fs.trim().to_string();
    let mount = query.mount.trim().to_string();
    if fs.is_empty() && mount.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "缺少磁盘设备或挂载点参数");
    }
    let host_query = HostDetailQuery {
        session: query.session,
        sid: query.sid,
    };
    let cmd = build_disk_detail_cmd(&fs, &mount);
    let win_ps = build_windows_disk_detail_ps(&mount);
    match exec_host_probe_os(
        &state,
        &host_query,
        &cmd,
        Some(&win_ps),
        512 * 1024,
        Duration::from_secs(20),
    )
    .await
    {
        Ok((target, _name, stdout)) => {
            let parsed = parse_disk_detail(fs.clone(), mount.clone(), &stdout);
            let preview: String = stdout
                .chars()
                .take(1500)
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                .collect();
            tracing::info!(
                %target,
                %fs,
                %mount,
                disk_count = parsed.disks.len(),
                resolved_dev = %parsed.device,
                model = %parsed.model,
                serial = %parsed.serial,
                health = %parsed.health,
                temp = ?parsed.temperature,
                power_on_hours = ?parsed.power_on_hours,
                power_cycles = ?parsed.power_cycles,
                percentage_used = ?parsed.percentage_used,
                available_spare = ?parsed.available_spare,
                media_errors = ?parsed.media_errors,
                note = %parsed.note,
                stdout_len = stdout.len(),
                stdout_preview = %preview,
                "disk detail probe completed"
            );
            Json(parsed).into_response()
        }
        Err(resp) => {
            tracing::warn!(%fs, %mount, "disk detail probe failed before parsing");
            resp
        }
    }
}

// ---- Systemd service management & journal logs -----------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceItem {
    unit: String,
    load: String,
    active: String,
    sub: String,
    description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ports: Vec<u16>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct HostServicesResponse {
    target: String,
    name: String,
    available: bool,
    note: String,
    services: Vec<ServiceItem>,
}

const HOST_SERVICES_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin"
if command -v systemctl >/dev/null 2>&1; then
  echo '===SERVICES==='
  systemctl list-units --type=service --all --no-pager --no-legend --plain 2>/dev/null | awk '{
    u=$1; l=$2; a=$3; s=$4; d=""
    for (i=5; i<=NF; i++) d=(d=="" ? $i : d" "$i)
    if (u != "") printf "%s\t%s\t%s\t%s\t%s\n", u, l, a, s, d
  }' | head -n 400
elif [ "$(uname -s 2>/dev/null)" = Darwin ] && command -v launchctl >/dev/null 2>&1; then
  echo '===SERVICES==='
  launchctl list 2>/dev/null | awk 'NR>1 {
    pid=$1; st=$2; lbl=$3
    act=(pid ~ /^[0-9]+$/ ? "active" : "inactive")
    sub=(pid ~ /^[0-9]+$/ ? "running" : "stopped")
    if (lbl != "") printf "%s\tloaded\t%s\t%s\tPID %s\n", lbl, act, sub, pid
  }' | head -n 400
elif command -v rc-status >/dev/null 2>&1; then
  echo '===SERVICES==='
  rc-status -a 2>/dev/null | awk '/\[/{
    u=$1; act=($0 ~ /started/ ? "active" : ($0 ~ /crashed/ ? "failed" : "inactive"))
    sub=($0 ~ /started/ ? "running" : ($0 ~ /crashed/ ? "failed" : "stopped"))
    if (u != "" && u != "Runlevel:") printf "%s\tloaded\t%s\t%s\tOpenRC\n", u, act, sub
  }' | head -n 400
elif command -v service >/dev/null 2>&1; then
  echo '===SERVICES==='
  service --status-all 2>&1 | awk '{
    st=$2; u=$4
    if (u != "") {
      act=(st == "+" ? "active" : "inactive")
      sub=(st == "+" ? "running" : "stopped")
      printf "%s\tloaded\t%s\t%s\tSysVinit\n", u, act, sub
    }
  }' | head -n 400
else
  echo '===NO_SYSTEMD==='
fi
echo '===SVCPORTS==='
SS=$(command -v ss 2>/dev/null || true)
if [ -n "$SS" ]; then
  SSCMD="$SS"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1 && sudo -n "$SS" -V >/dev/null 2>&1; then
    SSCMD="sudo -n $SS"
  fi
  $SSCMD -tlnpH 2>/dev/null | while IFS= read -r ln; do
    case "$ln" in *pid=*) ;; *) continue;; esac
    addr=$(printf '%s\n' "$ln" | awk '{print $4}')
    port="${addr##*:}"
    case "$port" in ''|*[!0-9]*) continue;; esac
    pids=$(printf '%s\n' "$ln" | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u)
    for p in $pids; do
      [ -r "/proc/$p/cgroup" ] || continue
      u=$(grep -oE '[A-Za-z0-9@._:-]+\.service' "/proc/$p/cgroup" 2>/dev/null | head -n 1)
      [ -n "$u" ] && printf '%s\t%s\n' "$u" "$port"
    done
  done
fi"#;

const WINDOWS_HOST_SERVICES_PS: &str = r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$ProgressPreference='SilentlyContinue'
"===SERVICES==="
Get-Service|Sort-Object Status,Name|Select-Object -First 400|%{
$st="$($_.Status)".ToLower()
$act=if($st -eq 'running'){'active'}else{'inactive'}
$dn=($_.DisplayName -replace '[\r\n\t]+',' ')
"$($_.Name)`tloaded`t$act`t$st`t$dn"
}
"===SVCPORTS==="
$sp=@{};gcim Win32_Service|?{$_.ProcessId -gt 0}|%{$sp["$($_.ProcessId)"]=$_.Name}
Get-NetTCPConnection -State Listen|%{$u=$sp["$($_.OwningProcess)"];if($u){"$u`t$($_.LocalPort)"}}"#;

fn parse_host_services(target: String, name: String, raw: &str) -> HostServicesResponse {
    let mut section = "";
    let mut available = true;
    let mut services = Vec::new();
    let mut svc_ports: std::collections::HashMap<String, Vec<u16>> =
        std::collections::HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "===NO_SYSTEMD===" {
            available = false;
            continue;
        }
        if trimmed == "===SERVICES===" {
            section = "services";
            continue;
        }
        if trimmed == "===SVCPORTS===" {
            section = "svcports";
            continue;
        }
        if section == "services" {
            let cols: Vec<&str> = line.split('\t').collect();
            if cols.len() >= 4 {
                services.push(ServiceItem {
                    unit: cols[0].trim().to_string(),
                    load: cols[1].trim().to_string(),
                    active: cols[2].trim().to_string(),
                    sub: cols[3].trim().to_string(),
                    description: cols.get(4).map(|s| s.trim()).unwrap_or("").to_string(),
                    ports: Vec::new(),
                });
            }
        } else if section == "svcports" {
            if let Some((u, p)) = trimmed.split_once('\t') {
                if let Ok(port) = p.trim().parse::<u16>() {
                    if port > 0 {
                        svc_ports
                            .entry(u.trim().to_ascii_lowercase())
                            .or_default()
                            .push(port);
                    }
                }
            }
        }
    }
    for svc in &mut services {
        if let Some(mut ps) = svc_ports.remove(&svc.unit.to_ascii_lowercase()) {
            ps.sort_unstable();
            ps.dedup();
            svc.ports = ps;
        }
    }
    HostServicesResponse {
        target,
        name,
        available,
        note: if available {
            String::new()
        } else {
            "目标主机未检测到受支持的服务管理器（systemd / launchctl / OpenRC / SysVinit / Windows \
             服务）"
                .to_string()
        },
        services,
    }
}

fn is_valid_unit_name(unit: &str) -> bool {
    !unit.is_empty()
        && unit.len() <= 160
        && unit
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '_' | '-' | ':'))
}

pub(crate) async fn get_host_services(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<HostDetailQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match exec_host_probe_os(
        &state,
        &query,
        HOST_SERVICES_CMD,
        Some(WINDOWS_HOST_SERVICES_PS),
        256 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((target, name, stdout)) => {
            Json(parse_host_services(target, name, &stdout)).into_response()
        }
        Err(resp) => resp,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServiceActionRequest {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    unit: String,
    action: String,
}

pub(crate) async fn post_host_service_action(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ServiceActionRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let unit = req.unit.trim();
    if !is_valid_unit_name(unit) {
        return error_response(StatusCode::BAD_REQUEST, "无效的服务名称");
    }
    let action = req.action.trim();
    if !matches!(action, "start" | "stop" | "restart" | "enable" | "disable") {
        return error_response(
            StatusCode::BAD_REQUEST,
            format!("不支持的服务操作：{action}"),
        );
    }
    let unit_q = crate::utils::shell_quote(unit);
    let cmd = format!(
        r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin"
if command -v systemctl >/dev/null 2>&1; then
  SC="systemctl"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1; then
    sudo -n true >/dev/null 2>&1 && SC="sudo -n systemctl"
  fi
  out=$($SC {action} '{unit_q}' 2>&1); rc=$?
elif command -v service >/dev/null 2>&1 && [ "{action}" != "enable" ] && [ "{action}" != "disable" ]; then
  SC="service"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1; then
    sudo -n true >/dev/null 2>&1 && SC="sudo -n service"
  fi
  out=$($SC '{unit_q}' {action} 2>&1); rc=$?
else
  out="目标主机不支持该服务控制命令"; rc=1
fi
printf 'RC=%d\n%s\n' "$rc" "$out""#
    );
    let win_ps = match action {
        "start" => format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;try{{Start-Service -Name '{unit_q}' \
             -ErrorAction Stop;'RC=0'}}catch{{'RC=1';$_.Exception.Message}}"
        ),
        "stop" => format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;try{{Stop-Service -Name '{unit_q}' \
             -ErrorAction Stop;'RC=0'}}catch{{'RC=1';$_.Exception.Message}}"
        ),
        "restart" => format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;try{{Restart-Service -Name \
             '{unit_q}' -ErrorAction Stop;'RC=0'}}catch{{'RC=1';$_.Exception.Message}}"
        ),
        "enable" => format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;try{{Set-Service -Name '{unit_q}' \
             -StartupType Automatic -ErrorAction Stop;'RC=0'}}catch{{'RC=1';$_.Exception.Message}}"
        ),
        _ => format!(
            "[Console]::OutputEncoding=[Text.Encoding]::UTF8;try{{Set-Service -Name '{unit_q}' \
             -StartupType Disabled -ErrorAction Stop;'RC=0'}}catch{{'RC=1';$_.Exception.Message}}"
        ),
    };
    let query = HostDetailQuery {
        session: req.session,
        sid: req.sid,
    };
    match exec_host_probe_os(
        &state,
        &query,
        &cmd,
        Some(&win_ps),
        32 * 1024,
        Duration::from_secs(25),
    )
    .await
    {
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
                format!("service.{action}"),
                format!("{target}/{unit}"),
                if ok {
                    format!("systemctl {action} {unit}")
                } else {
                    output.clone()
                },
                ok,
            );
            if ok {
                StatusCode::NO_CONTENT.into_response()
            } else {
                let msg = if output.is_empty() {
                    format!("服务操作失败（退出码 {rc}）")
                } else {
                    output
                };
                error_response(StatusCode::BAD_GATEWAY, msg)
            }
        }
        Err(resp) => resp,
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct ServiceLogsQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    lines: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServiceLogsResponse {
    unit: String,
    logs: String,
}

pub(crate) async fn get_host_service_logs(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<ServiceLogsQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let unit = query.unit.trim().to_string();
    if !is_valid_unit_name(&unit) {
        return error_response(StatusCode::BAD_REQUEST, "无效的服务名称");
    }
    let lines = query.lines.unwrap_or(120).clamp(20, 500);
    let unit_q = crate::utils::shell_quote(&unit);
    let cmd = format!(
        r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/local/sbin:/usr/local/bin:/usr/sbin:/sbin"
if command -v journalctl >/dev/null 2>&1; then
  JC="journalctl"
  if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1; then
    sudo -n true >/dev/null 2>&1 && JC="sudo -n journalctl"
  fi
  $JC -u '{unit_q}' -n {lines} --no-pager -o short-iso 2>&1
else
  echo '目标主机不支持 journalctl'
fi"#
    );
    let unit_ps = unit.replace('\'', "''");
    let win_ps = format!(
        r#"[Console]::OutputEncoding=[Text.Encoding]::UTF8
$ErrorActionPreference='SilentlyContinue'
$ProgressPreference='SilentlyContinue'
$u='{unit_ps}'
$s=Get-Service -Name $u
$n=if($s){{$s.DisplayName}}else{{$u}}
$res=@()
foreach($ln in @('System','Application')){{
  $ev=Get-WinEvent -FilterHashtable @{{LogName=$ln}} -MaxEvents 400
  if($ev){{
    $hit=$ev|?{{
      $m=[string]$_.Message
      ($m -and ($m.IndexOf($n,[StringComparison]::OrdinalIgnoreCase) -ge 0 -or $m.IndexOf($u,[StringComparison]::OrdinalIgnoreCase) -ge 0)) -or ($_.ProviderName -and $_.ProviderName.IndexOf($u,[StringComparison]::OrdinalIgnoreCase) -ge 0)
    }}
    foreach($e in $hit){{
      $t=if($e.TimeCreated){{$e.TimeCreated.ToString('s')}}else{{''}}
      $lv=if($e.LevelDisplayName){{$e.LevelDisplayName}}else{{'Info'}}
      $msg=([string]$e.Message -replace '[\r\n]+',' ').Trim()
      $res+="$t [$ln/$lv] $msg"
      if($res.Count -ge {lines}){{break}}
    }}
  }}
  if($res.Count -ge {lines}){{break}}
}}
if($res.Count -gt 0){{
  $res
}}else{{
  if($s){{"服务: $($s.Name) ($($s.DisplayName)) | 状态: $($s.Status) | 启动类型: $($s.StartType)"}}
  "最近 System/Application 事件日志中未匹配到该服务相关记录。"
}}"#
    );
    let host_query = HostDetailQuery {
        session: query.session,
        sid: query.sid,
    };
    match exec_host_probe_os(
        &state,
        &host_query,
        &cmd,
        Some(&win_ps),
        256 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((_target, _name, stdout)) => {
            Json(ServiceLogsResponse { unit, logs: stdout }).into_response()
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    listen_ports: Vec<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy_host: Option<String>,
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
      Q=$("$c" ps -q 2>/dev/null)
      if [ -n "$Q" ]; then
        echo '===STATS==='
        "$c" stats --no-stream --format '{{.ID}}{{"\t"}}{{.CPUPerc}}{{"\t"}}{{.MemUsage}}{{"\t"}}{{.MemPerc}}{{"\t"}}{{.NetIO}}{{"\t"}}{{.BlockIO}}{{"\t"}}{{.PIDs}}' 2>/dev/null
        echo '===INSPECT==='
        "$c" inspect --format '{{.Id}}{{"\t"}}{{.State.Pid}}{{"\t"}}{{.HostConfig.NetworkMode}}{{"\t"}}{{if .NetworkSettings.IPAddress}}{{.NetworkSettings.IPAddress}}{{else}}{{range .NetworkSettings.Networks}}{{if .IPAddress}}{{.IPAddress}} {{end}}{{end}}{{end}}' $Q 2>/dev/null | while IFS="$(printf '\t')" read -r cid cpid netm cip; do
          cip=$(printf '%s' "$cip" | awk '{print $1}')
          lports=""
          if [ "$netm" != "host" ] && [ -n "$cpid" ] && [ "$cpid" -gt 0 ] 2>/dev/null; then
            lports=$(awk 'FNR>1 && $4=="0A"{split($2,a,":"); print a[2]}' "/proc/$cpid/net/tcp" "/proc/$cpid/net/tcp6" 2>/dev/null | sort -u | tr '\n' ',')
          fi
          printf '%s\t%s\t%s\t%s\t%s\n' "$cid" "$cpid" "$netm" "$cip" "$lports"
        done
        echo '===HOST_LISTEN==='
        SS=$(command -v ss 2>/dev/null || true)
        if [ -n "$SS" ]; then
          SSCMD="$SS"
          if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1 && sudo -n "$SS" -V >/dev/null 2>&1; then
            SSCMD="sudo -n $SS"
          fi
          $SSCMD -tlnpH 2>/dev/null | while IFS= read -r ln; do
            case "$ln" in *pid=*) ;; *) continue;; esac
            addr=$(printf '%s\n' "$ln" | awk '{print $4}')
            port="${addr##*:}"
            case "$port" in ''|*[!0-9]*) continue;; esac
            pids=$(printf '%s\n' "$ln" | grep -oE 'pid=[0-9]+' | cut -d= -f2 | sort -u)
            for p in $pids; do
              cg=$(tr '\n' ' ' < "/proc/$p/cgroup" 2>/dev/null || true)
              printf '%s\t%s\t%s\n' "$p" "$port" "$cg"
            done
          done
        fi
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
    match exec_host_probe_os(
        &state,
        &query,
        HOST_CONTAINERS_CMD,
        Some(WINDOWS_HOST_CONTAINERS_PS),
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
    let win_ps = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8;$o=& {} {action} '{}' \
         2>&1|Out-String;\"RC=$LASTEXITCODE\";$o.Trim()",
        ctr.runtime, ctr.id
    );
    match exec_host_probe_os(
        &state,
        &query,
        &cmd,
        Some(&win_ps),
        32 * 1024,
        Duration::from_secs(30),
    )
    .await
    {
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

fn has_published_host_port(ports: &str) -> bool {
    ports.contains("->")
}

fn parse_host_containers(target: String, name: String, raw: &str) -> HostContainersResponse {
    let mut section = "";
    let mut runtime = String::new();
    let mut err_msg = String::new();
    let mut containers: Vec<ContainerDetail> = Vec::new();
    let mut stats_map: std::collections::HashMap<String, (f64, String, f64, String, String, u64)> =
        std::collections::HashMap::new();
    // short_id -> (full_id, pid, net_mode, ip, proc_net_ports)
    let mut inspect_map: std::collections::HashMap<
        String,
        (String, u32, String, String, Vec<u16>),
    > = std::collections::HashMap::new();
    // (pid, port, cgroup_text) from host-level `ss -tlnpH`
    let mut host_listeners: Vec<(u32, u16, String)> = Vec::new();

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
                        listen_ports: Vec::new(),
                        proxy_host: None,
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
            "INSPECT" => {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 3 {
                    let full_id = cols[0].trim().to_string();
                    let short_id = short_container_id(&full_id);
                    if short_id.is_empty() {
                        continue;
                    }
                    let pid = cols[1].trim().parse::<u32>().unwrap_or(0);
                    let net_mode = cols[2].trim().to_ascii_lowercase();
                    let ip = cols.get(3).map(|s| s.trim()).unwrap_or("").to_string();
                    let mut ports = Vec::new();
                    if let Some(hex_csv) = cols.get(4) {
                        for tok in hex_csv.split(',') {
                            let t = tok.trim();
                            if t.is_empty() {
                                continue;
                            }
                            if let Ok(p) = u16::from_str_radix(t, 16) {
                                if p > 0 {
                                    ports.push(p);
                                }
                            }
                        }
                    }
                    ports.sort_unstable();
                    ports.dedup();
                    inspect_map.insert(short_id, (full_id, pid, net_mode, ip, ports));
                }
            }
            "HOST_LISTEN" => {
                let cols: Vec<&str> = line.split('\t').collect();
                if cols.len() >= 2 {
                    let pid = cols[0].trim().parse::<u32>().unwrap_or(0);
                    let port = cols[1].trim().parse::<u16>().unwrap_or(0);
                    let cg = cols.get(2).map(|s| s.trim()).unwrap_or("").to_string();
                    if port > 0 && (pid > 0 || !cg.is_empty()) {
                        host_listeners.push((pid, port, cg));
                    }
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
        if !has_published_host_port(&ctr.ports) {
            if let Some((full_id, cpid, net_mode, ip, proc_ports)) = inspect_map.get(&ctr.id) {
                if net_mode == "host" {
                    let mut matched = Vec::new();
                    for (lpid, lport, cg) in &host_listeners {
                        if (*cpid > 0 && *lpid == *cpid)
                            || (!full_id.is_empty() && cg.contains(full_id.as_str()))
                            || (!ctr.id.is_empty() && cg.contains(ctr.id.as_str()))
                        {
                            matched.push(*lport);
                        }
                    }
                    matched.sort_unstable();
                    matched.dedup();
                    ctr.listen_ports = matched;
                } else if !proc_ports.is_empty() {
                    ctr.listen_ports = proc_ports.clone();
                    if !ip.is_empty() && ip.parse::<std::net::IpAddr>().is_ok() {
                        ctr.proxy_host = Some(ip.clone());
                    }
                }
            }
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

/// Extract `(pid, local_port)` pairs from one listening socket line emitted by
/// `ss -tlnpH`, `netstat -tlnp`, or Windows `<pid>\t<port>`.
fn parse_listen_line_pid_ports(line: &str) -> Vec<(u32, u16)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Some((pid_s, port_s)) = trimmed.split_once('\t') {
        if let (Ok(pid), Ok(port)) = (pid_s.trim().parse::<u32>(), port_s.trim().parse::<u16>()) {
            if pid > 0 && port > 0 {
                return vec![(pid, port)];
            }
        }
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() < 5 {
        return Vec::new();
    }
    let (_, port) = split_addr_port(parts[3]);
    if port == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    if trimmed.contains("pid=") {
        let mut rest = trimmed;
        while let Some(idx) = rest.find("pid=") {
            rest = &rest[idx + 4..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(pid) = digits.parse::<u32>() {
                if pid > 0 {
                    out.push((pid, port));
                }
            }
        }
    } else if parts.len() >= 7 && parts[5].eq_ignore_ascii_case("LISTEN") {
        if let Some((pid_s, _)) = parts[6].split_once('/') {
            if let Ok(pid) = pid_s.parse::<u32>() {
                if pid > 0 {
                    out.push((pid, port));
                }
            }
        }
    }
    out
}

fn parse_host_detail(target: String, name: String, raw: &str) -> HostDetailResponse {
    let mut section = "";
    let mut hostname = String::new();
    let mut kernel = String::new();
    let mut cpu_cores: u32 = 1;
    let mut cpu_phys_cores: u32 = 0;
    let mut cpu_topology = String::new();
    let mut cpu_temp: Option<f64> = None;
    let mut uptime_secs: Option<u64> = None;
    let mut load = String::new();
    let mut disk_io_read_bps = 0u64;
    let mut disk_io_write_bps = 0u64;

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
    let mut pid_ports: std::collections::HashMap<u32, Vec<u16>> = std::collections::HashMap::new();
    let mut lsof_cur_pid: u32 = 0;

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
            "PHYS" => {
                if let Ok(n) = trimmed.parse::<u32>() {
                    if n > 0 {
                        cpu_phys_cores = n;
                    }
                }
            }
            "TOPO" => {
                if !trimmed.is_empty() {
                    cpu_topology = trimmed.to_string();
                }
            }
            "CPUTEMP" if cpu_temp.is_none() => {
                let raw_t = trimmed.trim_end_matches("°C").trim_end_matches('C').trim();
                if let Ok(v) = raw_t.parse::<f64>() {
                    if (0.0..150.0).contains(&v) {
                        cpu_temp = Some((v * 10.0).round() / 10.0);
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
            "DISKIO" => {
                let cols: Vec<&str> = trimmed.split('\t').collect();
                if cols.len() >= 2 {
                    disk_io_read_bps = cols[0].trim().parse::<u64>().unwrap_or(0);
                    disk_io_write_bps = cols[1].trim().parse::<u64>().unwrap_or(0);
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
                        ip: String::new(),
                        ipv6: String::new(),
                        gateway: String::new(),
                    });
                }
            }
            "NETADDR" => {
                let cols: Vec<&str> = trimmed.split('\t').collect();
                if cols.len() >= 3 {
                    let kind = cols[0];
                    let iface = cols[1].trim();
                    let val = cols[2].trim();
                    if let Some(net) = networks.iter_mut().find(|n| n.iface == iface) {
                        if kind == "IP" && net.ip.is_empty() {
                            net.ip = val.to_string();
                        } else if kind == "IP6" && net.ipv6.is_empty() {
                            net.ipv6 = val.to_string();
                        } else if kind == "GW" && net.gateway.is_empty() {
                            net.gateway = val.to_string();
                        }
                    }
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
                        ports: Vec::new(),
                    });
                }
            }
            "LISTEN" => {
                for (pid, port) in parse_listen_line_pid_ports(trimmed) {
                    pid_ports.entry(pid).or_default().push(port);
                }
            }
            "LSOF" => {
                if let Some(pid_s) = trimmed.strip_prefix('p') {
                    lsof_cur_pid = pid_s.parse::<u32>().unwrap_or(0);
                } else if let Some(addr) = trimmed.strip_prefix('n') {
                    if lsof_cur_pid > 0 {
                        let (_, port) = split_addr_port(addr);
                        if port > 0 {
                            pid_ports.entry(lsof_cur_pid).or_default().push(port);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    for proc in &mut processes {
        if let Some(mut ps) = pid_ports.remove(&proc.pid) {
            ps.sort_unstable();
            ps.dedup();
            proc.ports = ps;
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
        cpu_phys_cores: if cpu_phys_cores > 0 {
            cpu_phys_cores
        } else {
            cpu_cores
        },
        cpu_topology,
        cpu_temp,
        load,
        disk_io_read_bps,
        disk_io_write_bps,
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
===NETADDR===
IP\ten0\t192.168.1.42
IP6\ten0\t2001:db8::42
GW\ten0\t192.168.1.1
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
        assert_eq!(detail.networks[0].ip, "192.168.1.42");
        assert_eq!(detail.networks[0].ipv6, "2001:db8::42");
        assert_eq!(detail.networks[0].gateway, "192.168.1.1");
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

    #[test]
    fn parse_host_connections_classifies_direction_and_exe() {
        let sample = "\
===EXE===
123\t/usr/sbin/nginx
456\t/usr/bin/curl
===SS===
tcp LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=123,fd=6))
tcp ESTAB 0 0 10.0.0.1:80 192.168.1.5:54321 users:((\"nginx\",pid=123,fd=9))
tcp ESTAB 0 0 10.0.0.1:45678 93.184.216.34:443 users:((\"curl\",pid=456,fd=4))
";
        let res = parse_host_connections("local".into(), "local".into(), sample);
        assert_eq!(res.entries.len(), 3);
        let listen = res
            .entries
            .iter()
            .find(|e| e.direction == "listen")
            .unwrap();
        assert_eq!(listen.local_port, 80);
        assert_eq!(listen.program, "nginx");
        assert_eq!(listen.exe_path, "/usr/sbin/nginx");

        let inbound = res
            .entries
            .iter()
            .find(|e| e.direction == "inbound")
            .unwrap();
        assert_eq!(inbound.remote_addr, "192.168.1.5");
        assert_eq!(inbound.remote_port, 54321);
        assert_eq!(inbound.local_port, 80);

        let outbound = res
            .entries
            .iter()
            .find(|e| e.direction == "outbound")
            .unwrap();
        assert_eq!(outbound.remote_addr, "93.184.216.34");
        assert_eq!(outbound.remote_port, 443);
        assert_eq!(outbound.program, "curl");
        assert_eq!(outbound.exe_path, "/usr/bin/curl");
    }

    #[test]
    fn windows_encoded_commands_fit_cmd_exe_limit() {
        for (name, script) in [
            ("WINDOWS_HEALTH_PROBE_PS", WINDOWS_HEALTH_PROBE_PS),
            ("WINDOWS_HOST_DETAIL_PS", WINDOWS_HOST_DETAIL_PS),
            ("WINDOWS_HOST_CONTAINERS_PS", WINDOWS_HOST_CONTAINERS_PS),
            ("WINDOWS_HOST_CONNECTIONS_PS", WINDOWS_HOST_CONNECTIONS_PS),
            ("WINDOWS_HOST_SERVICES_PS", WINDOWS_HOST_SERVICES_PS),
        ] {
            let cmd = crate::ssh::ps_encoded_cmd(script);
            assert!(
                cmd.len() < 7500,
                "{name} encoded command too long for cmd.exe: {} bytes",
                cmd.len()
            );
        }
        let disk_ps = build_windows_disk_detail_ps("C:");
        let disk_cmd = crate::ssh::ps_encoded_cmd(&disk_ps);
        assert!(
            disk_cmd.len() < 7500,
            "WINDOWS_DISK_DETAIL_PS encoded command too long for cmd.exe: {} bytes",
            disk_cmd.len()
        );
    }

    #[test]
    fn parse_disk_detail_handles_sata_and_nvme() {
        let sata = "\
===DEV===
/dev/sda
===SMART===
Device Model:     WDC WD40EFZX-68AWUN0
Serial Number:    WD-WX1234567890
User Capacity:    4,000,787,030,016 bytes [4.00 TB]
SMART overall-health self-assessment test result: PASSED
  9 Power_On_Hours          0x0032   094   094   000    Old_age   Always       -       4321
 12 Power_Cycle_Count       0x0032   100   100   000    Old_age   Always       -       42
194 Temperature_Celsius     0x0022   115   105   000    Old_age   Always       -       37
";
        let d = parse_disk_detail("/dev/sda1".into(), "/data".into(), sata);
        assert_eq!(d.device, "/dev/sda");
        assert_eq!(d.model, "WDC WD40EFZX-68AWUN0");
        assert_eq!(d.serial, "WD-WX1234567890");
        assert_eq!(d.health, "PASSED");
        assert_eq!(d.size, "4.00 TB");
        assert_eq!(d.power_on_hours, Some(4321));
        assert_eq!(d.power_cycles, Some(42));
        assert_eq!(d.temperature, Some(37));

        let nvme = "\
===DEV===
/dev/nvme0n1
===SMART===
Model Number:                       Samsung SSD 980 PRO 1TB
Serial Number:                      S5GXNX0R123456A
Total NVM Capacity:                 1,000,204,886,016 [1.00 TB]
SMART overall-health self-assessment test result: PASSED
Temperature:                        41 Celsius
Power Cycles:                       128
Power On Hours:                     1,234
";
        let n = parse_disk_detail("/dev/nvme0n1p2".into(), "/".into(), nvme);
        assert_eq!(n.device, "/dev/nvme0n1");
        assert_eq!(n.model, "Samsung SSD 980 PRO 1TB");
        assert_eq!(n.serial, "S5GXNX0R123456A");
        assert_eq!(n.health, "PASSED");
        assert_eq!(n.size, "1.00 TB");
        assert_eq!(n.power_on_hours, Some(1234));
        assert_eq!(n.power_cycles, Some(128));
        assert_eq!(n.temperature, Some(41));

        let nvme_cli = "\
===DEV===
/dev/nvme0n1
===SYSMODEL===
WD_BLACK SN850X 2000GB
===SYSSERIAL===
234567890123
===SMART===
SMARTCTL_MISSING
===NVMELOG===
Smart Log for NVME device:nvme0n1 namespace-id:ffffffff
critical_warning                    : 0
temperature                         : 44 °C (317 K)
power_cycles                        : 89
power_on_hours                      : 2,345
";
        let nc = parse_disk_detail("/dev/nvme0n1p1".into(), "/".into(), nvme_cli);
        assert_eq!(nc.model, "WD_BLACK SN850X 2000GB");
        assert_eq!(nc.serial, "234567890123");
        assert_eq!(nc.health, "PASSED");
        assert_eq!(nc.temperature, Some(44));
        assert_eq!(nc.power_cycles, Some(89));
        assert_eq!(nc.power_on_hours, Some(2345));
        assert!(nc.note.is_empty());

        let sas_mega = "\
===DEV===
/dev/sdb
===SYSMODEL===
PERC H730P Mini
===SMART===
===DEV===
/dev/sdb (megaraid,1)
===SMART===
Vendor:               SEAGATE
Product:              ST1200MM0088
Serial number:        S401ABCD
User Capacity:        1,200,243,695,616 bytes [1.20 TB]
SMART Health Status: OK
Current Drive Temperature:     34 C
Accumulated power on time, hours:minutes 45123:15
Accumulated start-stop cycles:  18
Elements in grown defect list: 0
";
        let sm = parse_disk_detail("/dev/sdb1".into(), "/data".into(), sas_mega);
        assert_eq!(sm.device, "/dev/sdb (megaraid,1)");
        assert_eq!(sm.model, "ST1200MM0088");
        assert_eq!(sm.serial, "S401ABCD");
        assert_eq!(sm.health, "OK");
        assert_eq!(sm.size, "1.20 TB");
        assert_eq!(sm.temperature, Some(34));
        assert_eq!(sm.power_on_hours, Some(45123));
        assert_eq!(sm.power_cycles, Some(18));
        assert_eq!(sm.media_errors, Some(0));
        assert!(sm.note.is_empty());

        let cmd = build_disk_detail_cmd("/dev/sdb1", "/data");
        assert!(cmd.contains("--scan-open"));
        assert!(cmd.contains("lsblk -s -n -r -o NAME,TYPE"));
        assert!(cmd.contains("/sys/block/$_cur/slaves"));
        assert!(cmd.contains("megaraid"));
        assert!(cmd.contains("sat+megaraid"));
        #[cfg(unix)]
        {
            let status = std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(&cmd)
                .status()
                .expect("run /bin/sh -n");
            assert!(
                status.success(),
                "disk detail shell script must be valid POSIX sh"
            );
        }

        let multi_json = r#"===SCOPE_NOTE===
该挂载点为聚合/虚拟文件系统，已列出宿主机检测到的物理磁盘
===ITEM===
===DEV===
/dev/nvme0n1
===SMARTJSON===
{
  "model_name": "ZHITAI TiPlus7100 2TB",
  "serial_number": "ZTA42T0BA231763MJB",
  "user_capacity": {"bytes": 2048408248320},
  "smart_status": {"passed": true},
  "temperature": {"current": 36},
  "power_on_time": {"hours": 26470},
  "power_cycle_count": 216,
  "nvme_smart_health_information_log": {
    "available_spare": 100,
    "percentage_used": 1,
    "media_errors": 0
  }
}
===ITEM===
===DEV===
/dev/mmcblk0
===SYSMODEL===
Y0S256
===SYSSERIAL===
0x44472230
===SYSSIZE===
500118192
===EMMC_EOL===
0x01
===EMMC_LIFE===
0x01 0x02
===SMART===
/dev/mmcblk0: Unable to detect device type
===BUSY===
/dev/nvme0n1	12
/dev/mmcblk0	3
"#;
        let mj = parse_disk_detail("trimafs".into(), "/fs".into(), multi_json);
        assert_eq!(mj.disks.len(), 2);
        assert_eq!(mj.device, "/dev/nvme0n1");
        assert_eq!(mj.model, "ZHITAI TiPlus7100 2TB");
        assert_eq!(mj.health, "PASSED");
        assert_eq!(mj.temperature, Some(36));
        assert_eq!(mj.busy_percent, Some(12));
        assert_eq!(mj.power_on_hours, Some(26470));
        assert_eq!(mj.power_cycles, Some(216));
        assert_eq!(mj.percentage_used, Some(1));
        assert_eq!(mj.available_spare, Some(100));
        assert_eq!(mj.media_errors, Some(0));
        assert!(mj.note.contains("聚合/虚拟文件系统"));

        let emmc = &mj.disks[1];
        assert_eq!(emmc.device, "/dev/mmcblk0");
        assert_eq!(emmc.model, "Y0S256");
        assert_eq!(emmc.serial, "0x44472230");
        assert_eq!(emmc.health, "PASSED");
        assert_eq!(emmc.busy_percent, Some(3));
        assert_eq!(emmc.percentage_used, Some(20));
        assert!(emmc.note.is_empty());
    }

    #[test]
    fn parse_host_detail_extracts_cpu_temp() {
        let sample = "\
===HOST===
lab-01
===CPUTEMP===
54.3
";
        let d = parse_host_detail("local".into(), "local".into(), sample);
        assert_eq!(d.cpu_temp, Some(54.3));
    }

    #[test]
    fn proxy_decode_chunked_and_rewrite_html() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(raw), b"hello world");

        let html = br#"<link href="/assets/a.css"><script src="/app.js"></script><img src="//cdn.example/x.png"><a href="/api/proxy/tok/ok">"#;
        let rewritten = String::from_utf8(rewrite_proxy_html(html, "/api/proxy/tok/")).unwrap();
        assert!(rewritten.contains(r#"href="/api/proxy/tok/assets/a.css""#));
        assert!(rewritten.contains(r#"src="/api/proxy/tok/app.js""#));
        assert!(rewritten.contains(r#"src="//cdn.example/x.png""#));
        assert!(rewritten.contains(r#"href="/api/proxy/tok/ok""#));

        assert!(is_proxy_public_meta_asset("manifest.json"));
        assert!(is_proxy_public_meta_asset("sub/app.webmanifest"));
        assert!(is_proxy_public_meta_asset("favicon.ico"));
        assert!(!is_proxy_public_meta_asset("api/users"));
        assert!(!is_proxy_public_meta_asset("dashboard"));

        assert_eq!(
            strip_sshweb_cookie("sshweb_auth=secret; session=abc; theme=dark"),
            "session=abc; theme=dark"
        );
        assert_eq!(
            String::from_utf8(rewrite_proxy_js(br#"r.p="/_next/";"#, "/api/proxy/tok")).unwrap(),
            r#"r.p="/api/proxy/tok/_next/";"#
        );
        assert_eq!(
            String::from_utf8(rewrite_proxy_css(
                b"src:url(/fonts/a.woff2),url(//cdn/b.woff2)",
                "/api/proxy/tok"
            ))
            .unwrap(),
            "src:url(/api/proxy/tok/fonts/a.woff2),url(//cdn/b.woff2)"
        );
        let mut hm = HeaderMap::new();
        hm.insert(
            header::REFERER,
            "http://localhost:2223/api/proxy/abc123def456/login?returnTo=%2F"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            extract_proxy_token_from_referer(&hm).as_deref(),
            Some("abc123def456")
        );
        assert!(chunked_is_complete(b"5\r\nhello\r\n0\r\n\r\n"));
        assert!(!chunked_is_complete(b"5\r\nhello\r\n"));
        let rw_js = rewrite_js_location_pathname(
            "if(!window.location.pathname.startsWith('/login')){window.location.pathname='/login'}",
        );
        assert!(rw_js.contains("(window.__spPath?window.__spPath():location.pathname).startsWith"));
        assert!(rw_js.contains("window.location.pathname='/login'"));

        assert_eq!(normalize_proxy_host(None).unwrap(), "127.0.0.1");
        assert_eq!(
            normalize_proxy_host(Some("localhost")).unwrap(),
            "127.0.0.1"
        );
        assert_eq!(
            normalize_proxy_host(Some("172.17.0.5")).unwrap(),
            "172.17.0.5"
        );
        assert_eq!(normalize_proxy_host(Some("::1")).unwrap(), "::1");
        assert!(normalize_proxy_host(Some("evil.example.com")).is_err());
        assert_eq!(format_host_port("::1", 8080), "[::1]:8080");
        assert_eq!(format_host_port("172.17.0.5", 80), "172.17.0.5:80");
    }

    #[test]
    fn parse_host_detail_attaches_process_listening_ports() {
        let sample = "\
===HOST===
srv-1
===PROC===
100 root 1.5 0.8 12345 /usr/sbin/nginx -g daemon off;
101 www 0.5 0.4 6000 nginx: worker process
200 cat 0.1 0.2 3000 python3 -m http.server 8000
===LISTEN===
LISTEN 0 511 0.0.0.0:80 0.0.0.0:* users:((\"nginx\",pid=100,fd=6),(\"nginx\",pid=101,fd=6))
LISTEN 0 511 [::]:443 [::]:* users:((\"nginx\",pid=100,fd=7))
200\t8000
";
        let d = parse_host_detail("local".into(), "local".into(), sample);
        assert_eq!(d.processes.len(), 3);
        assert_eq!(d.processes[0].ports, vec![80, 443]);
        assert_eq!(d.processes[1].ports, vec![80]);
        assert_eq!(d.processes[2].ports, vec![8000]);
    }

    #[test]
    fn parse_host_services_attaches_unit_listening_ports() {
        let sample = "\
===SERVICES===
nginx.service\tloaded\tactive\trunning\tA high performance web server
sshd.service\tloaded\tactive\trunning\tOpenBSD Secure Shell server
===SVCPORTS===
nginx.service\t443
nginx.service\t80
nginx.service\t80
sshd.service\t22
";
        let res = parse_host_services("local".into(), "local".into(), sample);
        assert_eq!(res.services.len(), 2);
        assert_eq!(res.services[0].ports, vec![80, 443]);
        assert_eq!(res.services[1].ports, vec![22]);
    }

    #[test]
    fn parse_host_containers_detects_host_and_bridge_ports_without_publish() {
        let sample = "\
===RUNTIME===
docker
===PS===
aaaa11112222\thost-app\tmy/app:latest\trunning\tUp 2 hours\t
bbbb33334444\tbridge-web\tnginx:alpine\trunning\tUp 1 hour\t
cccc55556666\tpub-web\tnginx:alpine\trunning\tUp 1 hour\t0.0.0.0:8080->80/tcp
===INSPECT===
aaaa11112222ffffffff\t4321\thost\t\t
bbbb33334444eeeeeeee\t5432\tbridge\t172.17.0.5\t0050,1F90,0050,
cccc55556666dddddddd\t6543\tbridge\t172.17.0.6\t0050,
===HOST_LISTEN===
4321\t9000\t0::/system.slice/docker-aaaa11112222ffffffff.scope
9999\t9001\t0::/system.slice/docker-aaaa11112222ffffffff.scope
8888\t22\t0::/system.slice/ssh.service
";
        let res = parse_host_containers("local".into(), "local".into(), sample);
        assert_eq!(res.containers.len(), 3);
        let host_c = res
            .containers
            .iter()
            .find(|c| c.name == "host-app")
            .unwrap();
        assert_eq!(host_c.listen_ports, vec![9000, 9001]);
        assert_eq!(host_c.proxy_host, None);

        let bridge_c = res
            .containers
            .iter()
            .find(|c| c.name == "bridge-web")
            .unwrap();
        assert_eq!(bridge_c.listen_ports, vec![80, 8080]);
        assert_eq!(bridge_c.proxy_host.as_deref(), Some("172.17.0.5"));

        let pub_c = res.containers.iter().find(|c| c.name == "pub-web").unwrap();
        assert!(pub_c.listen_ports.is_empty());
        assert_eq!(pub_c.proxy_host, None);

        #[cfg(unix)]
        for (label, script) in [
            ("HOST_DETAIL_CMD", HOST_DETAIL_CMD),
            ("HOST_SERVICES_CMD", HOST_SERVICES_CMD),
            ("HOST_CONTAINERS_CMD", HOST_CONTAINERS_CMD),
        ] {
            let status = std::process::Command::new("/bin/sh")
                .arg("-n")
                .arg("-c")
                .arg(script)
                .status()
                .expect("run /bin/sh -n");
            assert!(status.success(), "{label} must be valid POSIX sh");
        }
    }
}

// ---- Host network access records (connections + owning program/exe) --------

const HOST_CONNECTIONS_CMD: &str = r#"LC_ALL=C; export LC_ALL; PATH="$PATH:/usr/sbin:/sbin"
if [ "$(uname -s)" = "Darwin" ]; then
  echo "===LSOF==="
  lsof -i -n -P 2>/dev/null | awk 'NR>1' | head -n 400
else
  echo "===EXE==="
  for p in /proc/[0-9]*; do
    pid=${p#/proc/}
    exe=$(readlink "$p/exe" 2>/dev/null)
    [ -n "$exe" ] && printf '%s\t%s\n' "$pid" "$exe"
  done | head -n 1000
  echo "===SS==="
  if command -v ss >/dev/null 2>&1; then
    ss -tunapH 2>/dev/null | head -n 600
  elif command -v netstat >/dev/null 2>&1; then
    netstat -tunap 2>/dev/null | awk 'NR>2' | head -n 600
  fi
fi"#;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ConnectionEntry {
    proto: String,
    state: String,
    /// `"inbound"` | `"outbound"` | `"listen"`.
    direction: String,
    local_addr: String,
    local_port: u16,
    remote_addr: String,
    remote_port: u16,
    pid: u32,
    program: String,
    exe_path: String,
}

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HostConnections {
    target: String,
    name: String,
    timestamp: u64,
    entries: Vec<ConnectionEntry>,
    note: String,
}

fn split_addr_port(s: &str) -> (String, u16) {
    let trimmed = s.trim();
    if trimmed == "*" || trimmed.is_empty() {
        return ("*".to_string(), 0);
    }
    if let Some((host, port_s)) = trimmed.rsplit_once(':') {
        let port = if port_s == "*" {
            0
        } else {
            port_s.parse::<u16>().unwrap_or(0)
        };
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        return (host, port);
    }
    (trimmed.to_string(), 0)
}

fn is_wildcard_addr(addr: &str) -> bool {
    matches!(addr, "*" | "0.0.0.0" | "::" | "")
}

fn parse_ss_process(proc_col: &str) -> (u32, String) {
    let mut pid = 0u32;
    let mut prog = String::new();
    if let Some(q1) = proc_col.find('"') {
        if let Some(q2) = proc_col[q1 + 1..].find('"') {
            prog = proc_col[q1 + 1..q1 + 1 + q2].to_string();
        }
    }
    if let Some(idx) = proc_col.find("pid=") {
        let digits: String = proc_col[idx + 4..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        pid = digits.parse::<u32>().unwrap_or(0);
    }
    (pid, prog)
}

fn parse_host_connections(target: String, name: String, raw: &str) -> HostConnections {
    let mut section = "";
    let mut exe_by_pid: std::collections::HashMap<u32, String> = std::collections::HashMap::new();
    let mut rows: Vec<(String, String, String, u16, String, u16, u32, String)> = Vec::new();
    let mut listen_ports: std::collections::HashSet<u16> = std::collections::HashSet::new();

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "===EXE===" {
            section = "exe";
            continue;
        }
        if trimmed == "===SS===" {
            section = "ss";
            continue;
        }
        if trimmed == "===LSOF===" {
            section = "lsof";
            continue;
        }
        if trimmed.is_empty() {
            continue;
        }

        if section == "exe" {
            if let Some((pid_s, exe)) = trimmed.split_once('\t') {
                if let Ok(pid) = pid_s.trim().parse::<u32>() {
                    exe_by_pid.insert(pid, exe.trim().to_string());
                }
            }
        } else if section == "ss" {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 5 {
                continue;
            }
            let proto = parts[0].to_lowercase();
            let (state, local_s, remote_s, rest_idx) =
                if proto.starts_with("tcp") || proto.starts_with("udp") {
                    if parts.len() >= 6
                        && parts[2].chars().all(|c| c.is_ascii_digit())
                        && parts[3].chars().all(|c| c.is_ascii_digit())
                    {
                        (parts[1].to_uppercase(), parts[4], parts[5], 6usize)
                    } else {
                        (parts[1].to_uppercase(), parts[3], parts[4], 5usize)
                    }
                } else {
                    continue;
                };
            let (local_addr, local_port) = split_addr_port(local_s);
            let (remote_addr, remote_port) = split_addr_port(remote_s);
            let proc_col = if rest_idx < parts.len() {
                parts[rest_idx..].join(" ")
            } else {
                String::new()
            };
            let (pid, program) = parse_ss_process(&proc_col);
            if state == "LISTEN" || (state == "UNCONN" && remote_port == 0) {
                if local_port > 0 {
                    listen_ports.insert(local_port);
                }
            }
            rows.push((
                proto,
                state,
                local_addr,
                local_port,
                remote_addr,
                remote_port,
                pid,
                program,
            ));
        } else if section == "lsof" {
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            if parts.len() < 9 {
                continue;
            }
            let program = parts[0].to_string();
            let pid = parts[1].parse::<u32>().unwrap_or(0);
            let proto = parts[7].to_lowercase();
            let name_col = parts[8];
            let state = parts
                .get(9)
                .map(|s| s.trim_matches(|c| c == '(' || c == ')').to_uppercase())
                .unwrap_or_default();
            let (local_s, remote_s) = name_col.split_once("->").unwrap_or((name_col, "*:0"));
            let (local_addr, local_port) = split_addr_port(local_s);
            let (remote_addr, remote_port) = split_addr_port(remote_s);
            if state == "LISTEN" && local_port > 0 {
                listen_ports.insert(local_port);
            }
            rows.push((
                proto,
                state,
                local_addr,
                local_port,
                remote_addr,
                remote_port,
                pid,
                program,
            ));
        }
    }

    let entries = rows
        .into_iter()
        .map(
            |(proto, state, local_addr, local_port, remote_addr, remote_port, pid, program)| {
                let direction = if state == "LISTEN"
                    || (state == "UNCONN" && remote_port == 0 && is_wildcard_addr(&remote_addr))
                {
                    "listen"
                } else if listen_ports.contains(&local_port) {
                    "inbound"
                } else {
                    "outbound"
                }
                .to_string();
                let exe_path = exe_by_pid.get(&pid).cloned().unwrap_or_default();
                ConnectionEntry {
                    proto,
                    state,
                    direction,
                    local_addr,
                    local_port,
                    remote_addr,
                    remote_port,
                    pid,
                    program,
                    exe_path,
                }
            },
        )
        .collect();

    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    HostConnections {
        target,
        name,
        timestamp,
        entries,
        note: String::new(),
    }
}

pub(crate) async fn get_host_connections(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<HostDetailQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match exec_host_probe_os(
        &state,
        &query,
        HOST_CONNECTIONS_CMD,
        Some(WINDOWS_HOST_CONNECTIONS_PS),
        512 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((target, name, stdout)) => {
            Json(parse_host_connections(target, name, &stdout)).into_response()
        }
        Err(resp) => resp,
    }
}

// ---- Container HTTP reverse proxy (`/api/ops/container-proxy` +
// `/api/proxy/{token}`)

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerProxyRequest {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    host: Option<String>,
    port: u16,
    #[serde(default)]
    label: Option<String>,
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn normalize_proxy_host(raw: Option<&str>) -> Result<String, &'static str> {
    let Some(h) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok("127.0.0.1".to_string());
    };
    let bare = h.trim_start_matches('[').trim_end_matches(']');
    if bare.eq_ignore_ascii_case("localhost") {
        return Ok("127.0.0.1".to_string());
    }
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return Ok(bare.to_string());
    }
    Err("代理目标主机必须是有效的 IP 地址或 localhost")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContainerProxyResponse {
    token: String,
    url: String,
}

pub(crate) async fn post_container_proxy(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ContainerProxyRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if req.port == 0 {
        return error_response(StatusCode::BAD_REQUEST, "端口无效");
    }
    let target_host = match normalize_proxy_host(req.host.as_deref()) {
        Ok(h) => h,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let mut target_server: Option<ServerConfig> = None;
    if let (Some(name), Some(id)) = (req.session.as_deref(), req.sid) {
        if let Some(session) = state.get(name) {
            match session.shell_server_config(sshweb_core::Sid(id)) {
                Some(Some(cfg)) => target_server = Some(cfg),
                Some(None) => {}
                None => return error_response(StatusCode::NOT_FOUND, "终端不存在"),
            }
        }
    }
    let token = state.register_container_proxy(crate::state::ContainerProxyTarget {
        server: target_server,
        host: target_host,
        port: req.port,
        label: req.label.unwrap_or_default(),
        ssh_handle: Arc::new(tokio::sync::Mutex::new(None)),
    });
    let url = format!("/api/proxy/{token}/");
    Json(ContainerProxyResponse { token, url }).into_response()
}

pub(crate) async fn proxy_container_root(
    State(state): State<Arc<ServerState>>,
    axum::extract::Path(token): axum::extract::Path<String>,
    req: axum::extract::Request,
) -> Response {
    proxy_container_impl(state, token, String::new(), req).await
}

pub(crate) async fn proxy_container_path(
    State(state): State<Arc<ServerState>>,
    axum::extract::Path((token, rest)): axum::extract::Path<(String, String)>,
    req: axum::extract::Request,
) -> Response {
    proxy_container_impl(state, token, rest, req).await
}

/// Forward a root-relative request (e.g. `/_next/...`, `/assets/...`, or an
/// unprefixed container `/api/...` call) whose `Referer` originated from an
/// active `/api/proxy/{token}/` page.
pub(crate) async fn proxy_container_from_referer(
    state: Arc<ServerState>,
    token: String,
    req: axum::extract::Request,
) -> Response {
    let rest = req.uri().path().trim_start_matches('/').to_string();
    proxy_container_impl(state, token, rest, req).await
}

/// Extract an active container proxy token from a `Referer` header URL
/// containing `/api/proxy/<token>` (returns `None` if absent or malformed).
pub(crate) fn extract_proxy_token_from_referer(headers: &HeaderMap) -> Option<String> {
    let referer = headers.get(axum::http::header::REFERER)?.to_str().ok()?;
    let idx = referer.find("/api/proxy/")?;
    let after = &referer[idx + "/api/proxy/".len()..];
    let token = after.split(['/', '?', '#']).next().unwrap_or("");
    if !token.is_empty() && token.len() <= 32 && token.chars().all(|c| c.is_ascii_alphanumeric()) {
        Some(token.to_string())
    } else {
        None
    }
}

/// Strip `sshweb_auth` from an incoming `Cookie` header while preserving any
/// cookies belonging to the proxied container app.
fn strip_sshweb_cookie(raw: &str) -> String {
    raw.split(';')
        .map(str::trim)
        .filter(|part| {
            !part.is_empty()
                && !part
                    .split_once('=')
                    .is_some_and(|(k, _)| k.trim().eq_ignore_ascii_case("sshweb_auth"))
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Rewrite an incoming `Referer` header to target the upstream host:port
/// with the `/api/proxy/{token}` prefix removed.
fn rewrite_upstream_referer(raw: &str, token: &str, host_port: &str) -> String {
    let marker = format!("/api/proxy/{token}");
    if let Some(idx) = raw.find(&marker) {
        let rest = &raw[idx + marker.len()..];
        let path = if rest.is_empty() { "/" } else { rest };
        format!("http://{host_port}{path}")
    } else {
        format!("http://{host_port}/")
    }
}

async fn proxy_container_impl(
    state: Arc<ServerState>,
    token: String,
    rest: String,
    req: axum::extract::Request,
) -> Response {
    let is_public_browser_meta = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && is_proxy_public_meta_asset(&rest);
    if !is_public_browser_meta {
        if let Some(resp) = require_auth(&state, req.headers()) {
            return resp;
        }
    }
    let Some(target) = state.get_container_proxy(&token) else {
        return error_response(StatusCode::NOT_FOUND, "代理目标不存在或已失效");
    };
    let method = req.method().clone();
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let upstream_path = format!("/{rest}{query}");
    let req_headers = req.headers().clone();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return error_response(StatusCode::PAYLOAD_TOO_LARGE, "请求体过大"),
    };

    // Build minimal HTTP/1.1 request: strip only `sshweb_auth` from Cookie so
    // the proxied container's own login cookies still work, ask for identity
    // encoding so HTML/JS/CSS can be rewritten cleanly, and align Origin /
    // Referer with the upstream Host so framework CSRF checks pass.
    let upstream_host_port = format_host_port(&target.host, target.port);
    let mut raw_req = Vec::with_capacity(256 + body_bytes.len());
    raw_req.extend_from_slice(
        format!(
            "{method} {upstream_path} HTTP/1.1\r\nHost: {upstream_host_port}\r\nAccept-Encoding: \
             identity\r\nConnection: close\r\n",
        )
        .as_bytes(),
    );
    for (k, v) in &req_headers {
        let name = k.as_str();
        if matches!(
            name,
            "host" | "connection" | "content-length" | "transfer-encoding" | "accept-encoding"
        ) {
            continue;
        }
        let Ok(val) = v.to_str() else {
            continue;
        };
        if name == "cookie" {
            let cleaned = strip_sshweb_cookie(val);
            if !cleaned.is_empty() {
                raw_req.extend_from_slice(format!("cookie: {cleaned}\r\n").as_bytes());
            }
            continue;
        }
        if name == "origin" {
            raw_req
                .extend_from_slice(format!("origin: http://{upstream_host_port}\r\n").as_bytes());
            continue;
        }
        if name == "referer" {
            let rw = rewrite_upstream_referer(val, &token, &upstream_host_port);
            raw_req.extend_from_slice(format!("referer: {rw}\r\n").as_bytes());
            continue;
        }
        raw_req.extend_from_slice(format!("{name}: {val}\r\n").as_bytes());
    }
    if !body_bytes.is_empty() {
        raw_req.extend_from_slice(format!("Content-Length: {}\r\n", body_bytes.len()).as_bytes());
    }
    raw_req.extend_from_slice(b"\r\n");
    raw_req.extend_from_slice(&body_bytes);

    let proxy_res = tokio::time::timeout(
        Duration::from_secs(15),
        forward_raw_http(&state.config(), &target, &raw_req),
    )
    .await;
    let raw_resp = match proxy_res {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(err)) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                format!("代理访问容器端口 {} 失败：{err:#}", target.port),
            )
        }
        Err(_) => return error_response(StatusCode::GATEWAY_TIMEOUT, "代理访问超时"),
    };

    let Some(hdr_end) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return error_response(StatusCode::BAD_GATEWAY, "容器服务返回了无效的 HTTP 响应");
    };
    let head = String::from_utf8_lossy(&raw_resp[..hdr_end]);
    let raw_body = &raw_resp[hdr_end + 4..];
    let mut lines = head.lines();
    let status_code = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .and_then(|c| StatusCode::from_u16(c).ok())
        .unwrap_or(StatusCode::OK);

    let prefix = format!("/api/proxy/{token}");
    let abs_target_http = format!("http://{upstream_host_port}");
    let abs_local_http = format!("http://127.0.0.1:{}", target.port);
    let abs_localhost_http = format!("http://localhost:{}", target.port);
    let mut is_chunked = false;
    let mut is_gzip = false;
    let mut is_html = false;
    let mut is_js = false;
    let mut is_css = false;
    let mut kept_headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
            is_chunked = true;
            continue;
        }
        if key == "content-encoding" && val.to_ascii_lowercase().contains("gzip") {
            is_gzip = true;
            continue;
        }
        if key == "content-type" {
            let ct = val.to_ascii_lowercase();
            if ct.contains("text/html") {
                is_html = true;
            } else if ct.contains("javascript") || ct.contains("ecmascript") {
                is_js = true;
            } else if ct.contains("text/css") {
                is_css = true;
            }
        }
        if matches!(
            key.as_str(),
            "transfer-encoding"
                | "connection"
                | "content-length"
                | "content-security-policy"
                | "x-frame-options"
                | "link"
        ) {
            continue;
        }
        if key == "set-cookie" {
            kept_headers.push(("set-cookie".to_string(), rewrite_set_cookie(val, &prefix)));
            continue;
        }
        if key == "location" {
            let rewritten = if let Some(rest) = val.strip_prefix(&abs_target_http) {
                format!("{prefix}{rest}")
            } else if let Some(rest) = val.strip_prefix(&abs_local_http) {
                format!("{prefix}{rest}")
            } else if let Some(rest) = val.strip_prefix(&abs_localhost_http) {
                format!("{prefix}{rest}")
            } else if val.starts_with('/')
                && !val.starts_with("//")
                && !val.starts_with(&format!("{prefix}/"))
                && val != prefix
            {
                format!("{prefix}{val}")
            } else {
                val.to_string()
            };
            kept_headers.push(("location".to_string(), rewritten));
            continue;
        }
        kept_headers.push((k.trim().to_string(), val.to_string()));
    }
    let mut body = if is_chunked {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    let should_rewrite = is_html || is_js || is_css;
    if is_gzip {
        if should_rewrite {
            use std::io::Read;
            let mut decoded = Vec::new();
            if flate2::read::GzDecoder::new(&body[..])
                .read_to_end(&mut decoded)
                .is_ok()
            {
                body = decoded;
            } else {
                kept_headers.push(("content-encoding".to_string(), "gzip".to_string()));
            }
        } else {
            kept_headers.push(("content-encoding".to_string(), "gzip".to_string()));
        }
    }
    let body = if is_html {
        rewrite_proxy_html(&body, &format!("{prefix}/"))
    } else if is_js {
        rewrite_proxy_js(&body, &prefix)
    } else if is_css {
        rewrite_proxy_css(&body, &prefix)
    } else {
        body
    };
    let mut builder = Response::builder().status(status_code);
    for (k, v) in kept_headers {
        builder = builder.header(k, v);
    }
    builder
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| error_response(StatusCode::BAD_GATEWAY, "构建代理响应失败"))
}

/// Browser metadata fetches such as `<link rel="manifest">` default to
/// `credentials: "omit"` and therefore do not send the `sshweb_auth` cookie.
/// Allowing GET/HEAD of these static descriptors behind an already-issued
/// active proxy token prevents spurious 401 console errors.
fn is_proxy_public_meta_asset(rest: &str) -> bool {
    let name = rest.rsplit('/').next().unwrap_or(rest).to_ascii_lowercase();
    matches!(
        name.as_str(),
        "manifest.json"
            | "site.webmanifest"
            | "favicon.ico"
            | "favicon.svg"
            | "favicon.png"
            | "apple-touch-icon.png"
    ) || name.ends_with(".webmanifest")
}

/// Decode an HTTP/1.1 `Transfer-Encoding: chunked` body into raw bytes.
/// Falls back to returning the input slice unchanged if malformed.
fn decode_chunked(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel_end) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            return input.to_vec();
        };
        let size_line = &input[pos..pos + rel_end];
        let size_str = String::from_utf8_lossy(size_line);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
            return input.to_vec();
        };
        pos += rel_end + 2;
        if chunk_len == 0 {
            return out;
        }
        if pos + chunk_len > input.len() {
            out.extend_from_slice(&input[pos..]);
            return out;
        }
        out.extend_from_slice(&input[pos..pos + chunk_len]);
        pos += chunk_len;
        if input[pos..].starts_with(b"\r\n") {
            pos += 2;
        }
    }
    out
}

/// Scope upstream `Set-Cookie` headers to the proxy prefix so container
/// auth cookies never collide with `sshweb_auth` or other proxied services.
fn rewrite_set_cookie(val: &str, prefix: &str) -> String {
    let mut parts: Vec<String> = val
        .split(';')
        .map(|s| s.trim())
        .filter(|s| {
            let lower = s.to_ascii_lowercase();
            !lower.starts_with("domain=") && !lower.starts_with("path=")
        })
        .map(str::to_string)
        .collect();
    parts.push(format!("Path={prefix}/"));
    parts.join("; ")
}

/// Rewrite root-relative HTML attribute URLs (`src="/..."`, `href="/..."`,
/// `action="/..."`) and Next.js `/_next/` references to stay under `prefix`
/// (e.g. `"/api/proxy/<token>/"`), and inject a small fetch/XHR bootstrapper.
fn rewrite_proxy_html(raw: &[u8], prefix: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let mut out = String::with_capacity(text.len() + 512);
    let mut s = text.as_ref();
    let base = prefix.trim_end_matches('/');
    while !s.is_empty() {
        let mut best: Option<(usize, &str)> = None;
        for pat in [
            "src=\"/",
            "src='/",
            "href=\"/",
            "href='/",
            "action=\"/",
            "action='/",
        ] {
            if let Some(i) = s.find(pat) {
                if best.is_none_or(|(bi, _)| i < bi) {
                    best = Some((i, pat));
                }
            }
        }
        let Some((idx, pat)) = best else {
            out.push_str(s);
            break;
        };
        out.push_str(&s[..idx]);
        let after = &s[idx + pat.len()..];
        if after.starts_with('/') || after.starts_with("api/proxy/") {
            out.push_str(pat);
        } else {
            out.push_str(&pat[..pat.len() - 1]);
            out.push_str(base);
            out.push('/');
        }
        s = after;
    }
    let out = out
        .replace("\"/_next/", &format!("\"{base}/_next/"))
        .replace("'/_next/", &format!("'{base}/_next/"))
        .replace("\\\"/_next/", &format!("\\\"{base}/_next/"));
    let patch = format!(
        "<script>(function(){{var p={base:?};window.__sp=p;window.__spPath=function(){{var \
         l=location.pathname;if(l.indexOf(p)===0)return l.slice(p.length)||'/';return \
         l;}};function rw(u){{if(typeof \
         u==='string'){{if(u.charAt(0)==='/'&&u.charAt(1)!=='/'&&u.indexOf(p)!==0&&u.indexOf('/\
         api/proxy/')!==0)return p+u;if(u.indexOf(location.origin+'/')===0){{var \
         r=u.slice(location.origin.length);if(r.indexOf(p)!==0&&r.indexOf('/api/proxy/')!\
         ==0)return location.origin+p+r;}}}}return u;}}var \
         f=window.fetch;if(f)window.fetch=function(i,n){{if(typeof i==='string')i=rw(i);else if(i \
         instanceof URL)i=new URL(rw(i.href));else if(i&&typeof i.url==='string'){{var \
         nu=rw(i.url);if(nu!==i.url)i=new Request(nu,i);}}return f.call(this,i,n);}};var \
         x=XMLHttpRequest.prototype.open;XMLHttpRequest.prototype.open=function(m,\
         u){{arguments[1]=rw(u);return \
         x.apply(this,arguments);}};['pushState','replaceState'].forEach(function(k){{var \
         o=history[k];if(o)history[k]=function(s,t,u){{if(u!=null)u=rw(String(u));return \
         o.call(this,s,t,u);}};}});}})();</script>"
    );
    if let Some(pos) = out.to_ascii_lowercase().find("<head") {
        if let Some(gt) = out[pos..].find('>') {
            let insert_at = pos + gt + 1;
            let mut with_patch = String::with_capacity(out.len() + patch.len());
            with_patch.push_str(&out[..insert_at]);
            with_patch.push_str(&patch);
            with_patch.push_str(&out[insert_at..]);
            return with_patch.into_bytes();
        }
    }
    out.into_bytes()
}

/// Rewrite Next.js / Webpack / Turbopack `/_next/` public paths and read-only
/// `location.pathname` checks inside JS bundles so dynamically loaded client
/// chunks and SPA route guards (e.g.
/// `window.location.pathname.startsWith('/login')`) stay aware of the
/// `/api/proxy/{token}` mount prefix.
fn rewrite_proxy_js(raw: &[u8], prefix: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    let has_next = text.contains("/_next/");
    let has_pathname = text.contains("location.pathname");
    if !has_next && !has_pathname {
        return raw.to_vec();
    }
    let base = prefix.trim_end_matches('/');
    let mut s = if has_next {
        text.replace("\"/_next/", &format!("\"{base}/_next/"))
            .replace("'/_next/", &format!("'{base}/_next/"))
            .replace("`/_next/", &format!("`{base}/_next/"))
    } else {
        text.into_owned()
    };
    if has_pathname {
        s = rewrite_js_location_pathname(&s);
    }
    s.into_bytes()
}

/// Replace read-only occurrences of `window.location.pathname` and
/// `location.pathname` with
/// `(window.__spPath?window.__spPath():location.pathname)`. Skips property
/// assignments (`=`, while keeping `==` / `===`) and identifier suffixes (like
/// `my_location.pathname`).
fn rewrite_js_location_pathname(src: &str) -> String {
    const NEEDLE: &str = "location.pathname";
    let mut out = String::with_capacity(src.len() + 128);
    let bytes = src.as_bytes();
    let mut pos = 0;
    while let Some(rel) = src[pos..].find(NEEDLE) {
        let mut start = pos + rel;
        let end = start + NEEDLE.len();
        let has_window_prefix = start >= 7 && &src[start - 7..start] == "window.";
        if has_window_prefix {
            start -= 7;
        }
        let prev_ok = if start == 0 {
            true
        } else {
            let b = bytes[start - 1];
            !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b == b'.')
        };
        let next_ok = if end >= bytes.len() {
            true
        } else {
            let b = bytes[end];
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                false
            } else {
                let mut k = end;
                while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'=' {
                    k + 1 < bytes.len() && bytes[k + 1] == b'='
                } else {
                    true
                }
            }
        };
        if prev_ok && next_ok {
            out.push_str(&src[pos..start]);
            out.push_str("(window.__spPath?window.__spPath():location.pathname)");
            pos = end;
        } else {
            out.push_str(&src[pos..end]);
            pos = end;
        }
    }
    out.push_str(&src[pos..]);
    out
}

/// Rewrite root-relative `url(/...)` asset references inside CSS stylesheets.
fn rewrite_proxy_css(raw: &[u8], prefix: &str) -> Vec<u8> {
    let text = String::from_utf8_lossy(raw);
    if !text.contains("url(") {
        return raw.to_vec();
    }
    let base = prefix.trim_end_matches('/');
    let mut out = String::with_capacity(text.len() + 64);
    let mut s = text.as_ref();
    while !s.is_empty() {
        let mut best: Option<(usize, &str)> = None;
        for pat in ["url(/", "url(\"/", "url('/"] {
            if let Some(i) = s.find(pat) {
                if best.is_none_or(|(bi, _)| i < bi) {
                    best = Some((i, pat));
                }
            }
        }
        let Some((idx, pat)) = best else {
            out.push_str(s);
            break;
        };
        out.push_str(&s[..idx]);
        let after = &s[idx + pat.len()..];
        if after.starts_with('/') || after.starts_with("api/proxy/") {
            out.push_str(pat);
        } else {
            out.push_str(&pat[..pat.len() - 1]);
            out.push_str(base);
            out.push('/');
        }
        s = after;
    }
    out.into_bytes()
}

/// Read a single HTTP/1.1 response from `stream` without waiting for a
/// keep-alive upstream to close the TCP socket once `Content-Length` bytes or
/// the chunked `0\r\n\r\n` terminator have been received.
async fn read_http_response<S: tokio::io::AsyncRead + Unpin>(
    stream: &mut S,
    max_resp: usize,
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::with_capacity(8192);
    let mut tmp = [0u8; 16384];
    let mut hdr_end: Option<usize> = None;
    let mut content_len: Option<usize> = None;
    let mut is_chunked = false;
    let mut no_body = false;

    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        let room = max_resp.saturating_sub(buf.len());
        let take = n.min(room);
        buf.extend_from_slice(&tmp[..take]);
        if hdr_end.is_none() {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                hdr_end = Some(pos);
                let head = String::from_utf8_lossy(&buf[..pos]);
                let mut lines = head.lines();
                if let Some(status_line) = lines.next() {
                    if let Some(code) = status_line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|c| c.parse::<u16>().ok())
                    {
                        if (100..200).contains(&code) || code == 204 || code == 304 {
                            no_body = true;
                        }
                    }
                }
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let key = k.trim().to_ascii_lowercase();
                        let val = v.trim();
                        if key == "content-length" {
                            content_len = val.parse::<usize>().ok();
                        } else if key == "transfer-encoding"
                            && val.to_ascii_lowercase().contains("chunked")
                        {
                            is_chunked = true;
                        }
                    }
                }
            }
        }
        if let Some(h_end) = hdr_end {
            let body_start = h_end + 4;
            let body_len = buf.len().saturating_sub(body_start);
            if no_body {
                break;
            }
            if let Some(cl) = content_len {
                if body_len >= cl {
                    break;
                }
            } else if is_chunked && chunked_is_complete(&buf[body_start..]) {
                break;
            }
        }
        if buf.len() >= max_resp {
            break;
        }
    }
    Ok(buf)
}

/// Returns `true` when `input` contains a complete HTTP/1.1 chunked body
/// terminated by the zero-length chunk and trailing CRLF.
fn chunked_is_complete(input: &[u8]) -> bool {
    let mut pos = 0;
    while pos < input.len() {
        let Some(rel_end) = input[pos..].windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let size_str = String::from_utf8_lossy(&input[pos..pos + rel_end]);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
            return false;
        };
        pos += rel_end + 2;
        if chunk_len == 0 {
            return input[pos..].windows(2).any(|w| w == b"\r\n");
        }
        if pos + chunk_len + 2 > input.len() {
            return false;
        }
        pos += chunk_len + 2;
    }
    false
}

/// Obtain or lazily connect the pooled SSH handle for a remote container proxy.
async fn get_or_connect_proxy_ssh(
    config: &Arc<crate::config::ConfigStore>,
    target: &crate::state::ContainerProxyTarget,
    srv: &ServerConfig,
) -> anyhow::Result<Arc<russh::client::Handle<crate::ssh::SshHandler>>> {
    {
        let guard = target.ssh_handle.lock().await;
        if let Some(h) = guard.as_ref() {
            if !h.is_closed() {
                return Ok(Arc::clone(h));
            }
        }
    }
    let mut resolved = srv.clone();
    config.resolve_auth(&mut resolved)?;
    let handle = Arc::new(crate::ssh::connect(&resolved, Some(config)).await?);
    *target.ssh_handle.lock().await = Some(Arc::clone(&handle));
    Ok(handle)
}

async fn forward_raw_http(
    config: &Arc<crate::config::ConfigStore>,
    target: &crate::state::ContainerProxyTarget,
    raw_req: &[u8],
) -> anyhow::Result<Vec<u8>> {
    use tokio::io::AsyncWriteExt;
    const MAX_RESP: usize = 16 * 1024 * 1024;

    match &target.server {
        None => {
            let mut stream =
                tokio::net::TcpStream::connect((target.host.as_str(), target.port)).await?;
            let _ = stream.set_nodelay(true);
            stream.write_all(raw_req).await?;
            stream.flush().await?;
            read_http_response(&mut stream, MAX_RESP).await
        }
        Some(srv) => {
            let mut handle = get_or_connect_proxy_ssh(config, target, srv).await?;
            let channel = match handle
                .channel_open_direct_tcpip(
                    target.host.as_str(),
                    u32::from(target.port),
                    "127.0.0.1",
                    0,
                )
                .await
            {
                Ok(ch) => ch,
                Err(_) => {
                    *target.ssh_handle.lock().await = None;
                    handle = get_or_connect_proxy_ssh(config, target, srv).await?;
                    handle
                        .channel_open_direct_tcpip(
                            target.host.as_str(),
                            u32::from(target.port),
                            "127.0.0.1",
                            0,
                        )
                        .await?
                }
            };
            let mut stream = channel.into_stream();
            stream.write_all(raw_req).await?;
            stream.flush().await?;
            read_http_response(&mut stream, MAX_RESP).await
        }
    }
}
