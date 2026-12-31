//! Extended ops endpoints:
//! - `POST /api/ops/sftp-extract`             — extract archive in-place
//! - `GET  /api/ops/host-containers/logs`     — fetch container logs
//! - `GET  /api/ops/host-containers/inspect`  — structured container config
//! - `POST /api/ops/host-containers/recreate` — edit & recreate container with
//!   rollback

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::super::{error_response, require_auth};
use super::{cache, exec_host_probe_os, peer_ip, HostDetailQuery};
use crate::tls::PeerInfo;
use crate::utils::shell_quote;
use crate::ServerState;

fn is_valid_runtime(rt: &str) -> bool {
    matches!(rt, "docker" | "podman" | "nerdctl" | "wslc")
}

fn is_valid_container_ref(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn runtime_sudo_wrapper(rt: &str) -> String {
    let qrt = shell_quote(rt);
    format!(
        r#"RT='{qrt}'; CMD="$RT"; if [ "$(id -u 2>/dev/null)" != "0" ] && command -v sudo >/dev/null 2>&1 && ! "$RT" info >/dev/null 2>&1 && sudo -n "$RT" info >/dev/null 2>&1; then CMD="sudo -n $RT"; fi"#
    )
}

// ---- SFTP archive extraction (`POST /api/ops/sftp-extract`) ----------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SftpExtractRequest {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    path: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SftpExtractResponse {
    ok: bool,
    message: String,
}

fn build_extract_cmd(path: &str) -> Result<String, &'static str> {
    let lower = path.to_ascii_lowercase();
    let parent = match path.rfind('/') {
        Some(0) => "/",
        Some(idx) => &path[..idx],
        None => ".",
    };
    let qp = shell_quote(path);
    let qd = shell_quote(parent);
    let cmd = if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        format!("tar -xzf '{qp}' -C '{qd}'")
    } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        format!("tar -xjf '{qp}' -C '{qd}'")
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        format!("tar -xJf '{qp}' -C '{qd}'")
    } else if lower.ends_with(".tar") {
        format!("tar -xf '{qp}' -C '{qd}'")
    } else if lower.ends_with(".zip") {
        format!(
            "if command -v unzip >/dev/null 2>&1; then unzip -o '{qp}' -d '{qd}'; elif command -v \
             python3 >/dev/null 2>&1; then python3 -m zipfile -e '{qp}' '{qd}'; elif command -v \
             busybox >/dev/null 2>&1; then busybox unzip -o '{qp}' -d '{qd}'; else echo '未找到 \
             unzip / python3 解压工具' >&2; exit 127; fi"
        )
    } else if lower.ends_with(".gz") {
        format!("gzip -dkf '{qp}'")
    } else if lower.ends_with(".7z") {
        format!(
            "if command -v 7z >/dev/null 2>&1; then 7z x -y '{qp}' -o'{qd}'; elif command -v 7za \
             >/dev/null 2>&1; then 7za x -y '{qp}' -o'{qd}'; else echo '未找到 7z 解压工具' >&2; \
             exit 127; fi"
        )
    } else if lower.ends_with(".rar") {
        format!(
            "if command -v unrar >/dev/null 2>&1; then unrar x -o+ '{qp}' '{qd}/'; elif command \
             -v bsdtar >/dev/null 2>&1; then bsdtar -xf '{qp}' -C '{qd}'; else echo '未找到 unrar \
             / bsdtar 解压工具' >&2; exit 127; fi"
        )
    } else {
        return Err(
            "不支持的压缩包格式（支持 zip / tar / tar.gz / tgz / tar.bz2 / tar.xz / gz / 7z / \
             rar）",
        );
    };
    Ok(format!(
        "LC_ALL=C; export LC_ALL; OUT=$( ({cmd}) 2>&1 ); RC=$?; echo \"===RC===$RC\"; printf \
         '%s\\n' \"$OUT\""
    ))
}

pub(crate) async fn post_sftp_extract(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<SftpExtractRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let path = req.path.trim().to_string();
    if path.is_empty() || path.contains('\0') {
        return error_response(StatusCode::BAD_REQUEST, "无效的文件路径");
    }
    let cmd = match build_extract_cmd(&path) {
        Ok(c) => c,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let host_query = HostDetailQuery {
        session: req.session,
        sid: req.sid,
    };
    match exec_host_probe_os(
        &state,
        &host_query,
        &cmd,
        None,
        128 * 1024,
        Duration::from_secs(120),
    )
    .await
    {
        Ok((target, _name, stdout)) => {
            let mut rc = -1i32;
            let mut lines = Vec::new();
            for line in stdout.lines() {
                if let Some(rest) = line.strip_prefix("===RC===") {
                    rc = rest.trim().parse::<i32>().unwrap_or(-1);
                } else {
                    lines.push(line);
                }
            }
            let output = lines.join("\n").trim().to_string();
            let ok = rc == 0;
            state.audit().record(
                peer_ip(&addr),
                "sftp.extract",
                format!("{target}:{path}"),
                if ok {
                    "ok".to_string()
                } else {
                    output.chars().take(240).collect()
                },
                ok,
            );
            if ok {
                Json(SftpExtractResponse {
                    ok: true,
                    message: "解压完成".to_string(),
                })
                .into_response()
            } else {
                let msg = if output.is_empty() {
                    format!("解压失败（退出码 {rc}）")
                } else {
                    output.chars().take(400).collect()
                };
                error_response(StatusCode::BAD_GATEWAY, msg)
            }
        }
        Err(resp) => resp,
    }
}

// ---- Container logs (`GET /api/ops/host-containers/logs`) ------------------

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerLogsQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    runtime: String,
    #[serde(default)]
    container_id: String,
    #[serde(default)]
    lines: Option<u32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ContainerLogsResponse {
    container_id: String,
    logs: String,
}

pub(crate) async fn get_host_container_logs(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<ContainerLogsQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let rt = query.runtime.trim();
    let cid = query.container_id.trim();
    if !is_valid_runtime(rt) || !is_valid_container_ref(cid) {
        return error_response(StatusCode::BAD_REQUEST, "无效的容器运行时或容器 ID");
    }
    let lines = query.lines.unwrap_or(300).clamp(50, 2000);
    let qcid = shell_quote(cid);
    let cmd = format!(
        "LC_ALL=C; export LC_ALL; {}; $CMD logs --tail {lines} --timestamps '{qcid}' 2>&1",
        runtime_sudo_wrapper(rt)
    );
    let win_ps = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; & '{}' logs --tail {lines} --timestamps \
         '{}' 2>&1",
        rt, cid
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
        1024 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((_target, _name, stdout)) => Json(ContainerLogsResponse {
            container_id: cid.to_string(),
            logs: stdout,
        })
        .into_response(),
        Err(resp) => resp,
    }
}

// ---- Container inspect (`GET /api/ops/host-containers/inspect`) ------------

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerInspectQuery {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    #[serde(default)]
    runtime: String,
    #[serde(default)]
    container_id: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerInspectDetail {
    id: String,
    name: String,
    image: String,
    state: String,
    created: String,
    restart_policy: String,
    network_mode: String,
    networks: Vec<String>,
    ports: Vec<String>,
    mounts: Vec<String>,
    env: Vec<String>,
    cmd: Vec<String>,
    entrypoint: Vec<String>,
    working_dir: String,
    hostname: String,
    privileged: bool,
    labels: Vec<String>,
}

fn parse_container_inspect_json(raw: &str) -> Result<ContainerInspectDetail, String> {
    let val: serde_json::Value =
        serde_json::from_str(raw.trim()).map_err(|e| format!("解析容器 inspect JSON 失败: {e}"))?;
    let obj = val.as_array().and_then(|arr| arr.first()).unwrap_or(&val);
    if !obj.is_object() {
        return Err("容器 inspect 返回内容为空".to_string());
    }

    let id = obj["Id"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(12)
        .collect::<String>();
    let name = obj["Name"]
        .as_str()
        .unwrap_or_default()
        .trim_start_matches('/')
        .to_string();
    let image = obj["Config"]["Image"]
        .as_str()
        .or_else(|| obj["ImageName"].as_str())
        .unwrap_or_default()
        .to_string();
    let state = obj["State"]["Status"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let created = obj["Created"].as_str().unwrap_or_default().to_string();
    let restart_policy = obj["HostConfig"]["RestartPolicy"]["Name"]
        .as_str()
        .unwrap_or("no")
        .to_string();
    let network_mode = obj["HostConfig"]["NetworkMode"]
        .as_str()
        .unwrap_or("default")
        .to_string();
    let networks = obj["NetworkSettings"]["Networks"]
        .as_object()
        .map(|m| m.keys().cloned().collect::<Vec<_>>())
        .unwrap_or_default();

    let mut ports = Vec::new();
    if let Some(pb) = obj["HostConfig"]["PortBindings"].as_object() {
        for (cport, bindings) in pb {
            if let Some(arr) = bindings.as_array() {
                for b in arr {
                    let hip = b["HostIp"].as_str().unwrap_or_default().trim();
                    let hport = b["HostPort"].as_str().unwrap_or_default().trim();
                    if !hport.is_empty() {
                        if !hip.is_empty() && hip != "0.0.0.0" && hip != "::" {
                            ports.push(format!("{hip}:{hport}:{cport}"));
                        } else {
                            ports.push(format!("{hport}:{cport}"));
                        }
                    }
                }
            }
        }
    }

    let mut mounts = Vec::new();
    if let Some(binds) = obj["HostConfig"]["Binds"].as_array() {
        for b in binds {
            if let Some(s) = b.as_str() {
                if !s.trim().is_empty() {
                    mounts.push(s.to_string());
                }
            }
        }
    }
    if mounts.is_empty() {
        if let Some(ms) = obj["Mounts"].as_array() {
            for m in ms {
                let src = m["Source"].as_str().unwrap_or_default();
                let dst = m["Destination"].as_str().unwrap_or_default();
                let rw = m["RW"].as_bool().unwrap_or(true);
                if !src.is_empty() && !dst.is_empty() {
                    mounts.push(format!("{src}:{dst}:{}", if rw { "rw" } else { "ro" }));
                }
            }
        }
    }

    let env = obj["Config"]["Env"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let cmd = obj["Config"]["Cmd"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let entrypoint = obj["Config"]["Entrypoint"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let working_dir = obj["Config"]["WorkingDir"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let hostname = obj["Config"]["Hostname"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    let privileged = obj["HostConfig"]["Privileged"].as_bool().unwrap_or(false);
    let labels = obj["Config"]["Labels"]
        .as_object()
        .map(|m| {
            m.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();

    Ok(ContainerInspectDetail {
        id,
        name,
        image,
        state,
        created,
        restart_policy,
        network_mode,
        networks,
        ports,
        mounts,
        env,
        cmd,
        entrypoint,
        working_dir,
        hostname,
        privileged,
        labels,
    })
}

pub(crate) async fn get_host_container_inspect(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<ContainerInspectQuery>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let rt = query.runtime.trim();
    let cid = query.container_id.trim();
    if !is_valid_runtime(rt) || !is_valid_container_ref(cid) {
        return error_response(StatusCode::BAD_REQUEST, "无效的容器运行时或容器 ID");
    }
    let qcid = shell_quote(cid);
    let cmd = format!(
        "LC_ALL=C; export LC_ALL; {}; $CMD inspect '{qcid}' 2>&1",
        runtime_sudo_wrapper(rt)
    );
    let win_ps = format!(
        "[Console]::OutputEncoding=[Text.Encoding]::UTF8; & '{}' inspect '{}' 2>&1",
        rt, cid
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
        512 * 1024,
        Duration::from_secs(15),
    )
    .await
    {
        Ok((_target, _name, stdout)) => match parse_container_inspect_json(&stdout) {
            Ok(detail) => Json(detail).into_response(),
            Err(err) => error_response(StatusCode::BAD_GATEWAY, err),
        },
        Err(resp) => resp,
    }
}

// ---- Container recreate (`POST /api/ops/host-containers/recreate`) ---------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerRecreateRequest {
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    sid: Option<u32>,
    runtime: String,
    container_id: String,
    name: String,
    image: String,
    #[serde(default)]
    restart_policy: String,
    #[serde(default)]
    network_mode: String,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    mounts: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    cmd: Vec<String>,
    #[serde(default)]
    working_dir: String,
    #[serde(default)]
    privileged: bool,
}

pub(crate) async fn post_host_container_recreate(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<ContainerRecreateRequest>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let rt = req.runtime.trim();
    let cid = req.container_id.trim();
    let new_name = req.name.trim().trim_start_matches('/');
    let image = req.image.trim();
    if !is_valid_runtime(rt) || !is_valid_container_ref(cid) {
        return error_response(StatusCode::BAD_REQUEST, "无效的容器运行时或容器 ID");
    }
    if !is_valid_container_ref(new_name) {
        return error_response(StatusCode::BAD_REQUEST, "无效的容器名称");
    }
    if image.is_empty() || image.contains('\0') || image.contains('\n') {
        return error_response(StatusCode::BAD_REQUEST, "镜像名称不能为空");
    }
    let restart = req.restart_policy.trim();
    if !restart.is_empty()
        && !matches!(restart, "no" | "always" | "unless-stopped" | "on-failure")
        && !restart.starts_with("on-failure:")
    {
        return error_response(StatusCode::BAD_REQUEST, "不支持的重启策略");
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let backup_name = format!("{new_name}__sshweb_bak_{ts}");

    let mut run_args = vec![
        "run".to_string(),
        "-d".to_string(),
        "--name".to_string(),
        format!("'{}'", shell_quote(new_name)),
    ];
    if !restart.is_empty() && restart != "no" {
        run_args.push("--restart".to_string());
        run_args.push(format!("'{}'", shell_quote(restart)));
    }
    let net = req.network_mode.trim();
    if !net.is_empty() && net != "default" {
        run_args.push("--network".to_string());
        run_args.push(format!("'{}'", shell_quote(net)));
    }
    if req.privileged {
        run_args.push("--privileged".to_string());
    }
    let wd = req.working_dir.trim();
    if !wd.is_empty() {
        run_args.push("-w".to_string());
        run_args.push(format!("'{}'", shell_quote(wd)));
    }
    for p in &req.ports {
        let p = p.trim();
        if !p.is_empty() {
            run_args.push("-p".to_string());
            run_args.push(format!("'{}'", shell_quote(p)));
        }
    }
    for m in &req.mounts {
        let m = m.trim();
        if !m.is_empty() {
            run_args.push("-v".to_string());
            run_args.push(format!("'{}'", shell_quote(m)));
        }
    }
    for e in &req.env {
        let e = e.trim();
        if !e.is_empty() {
            run_args.push("-e".to_string());
            run_args.push(format!("'{}'", shell_quote(e)));
        }
    }
    run_args.push(format!("'{}'", shell_quote(image)));
    for c in &req.cmd {
        run_args.push(format!("'{}'", shell_quote(c)));
    }

    let qcid = shell_quote(cid);
    let qbak = shell_quote(&backup_name);
    let run_joined = run_args.join(" ");
    // Atomic recreate with rollback: stop old -> rename to backup -> run new ->
    // remove backup on success, or restore old name & running state on failure.
    let script = format!(
        r#"LC_ALL=C; export LC_ALL; {wrap}
OLD_NAME=$($CMD inspect --format '{{{{.Name}}}}' '{qcid}' 2>/dev/null | sed 's|^/||')
WAS_RUN=$($CMD inspect --format '{{{{.State.Running}}}}' '{qcid}' 2>/dev/null)
if [ "$WAS_RUN" = "true" ]; then
  $CMD stop '{qcid}' >/dev/null 2>&1
fi
if ! $CMD rename '{qcid}' '{qbak}' >/dev/null 2>&1; then
  if [ "$WAS_RUN" = "true" ]; then $CMD start '{qcid}' >/dev/null 2>&1; fi
  echo "===RC===1"
  echo "重命名旧容器失败，已中止重构"
  exit 0
fi
OUT=$($CMD {run_joined} 2>&1)
RC=$?
if [ "$RC" -eq 0 ]; then
  $CMD rm -f '{qbak}' >/dev/null 2>&1
  echo "===RC===0"
  printf '%s\n' "$OUT"
else
  $CMD rm -f '{qnew}' >/dev/null 2>&1
  if [ -n "$OLD_NAME" ]; then $CMD rename '{qbak}' "$OLD_NAME" >/dev/null 2>&1; fi
  if [ "$WAS_RUN" = "true" ]; then $CMD start '{qcid}' >/dev/null 2>&1; fi
  echo "===RC===$RC"
  printf '%s\n' "$OUT"
fi"#,
        wrap = runtime_sudo_wrapper(rt),
        qnew = shell_quote(new_name),
    );

    let host_query = HostDetailQuery {
        session: req.session,
        sid: req.sid,
    };
    match exec_host_probe_os(
        &state,
        &host_query,
        &script,
        None,
        128 * 1024,
        Duration::from_secs(60),
    )
    .await
    {
        Ok((target, _name, stdout)) => {
            let mut rc = -1i32;
            let mut lines = Vec::new();
            for line in stdout.lines() {
                if let Some(rest) = line.strip_prefix("===RC===") {
                    rc = rest.trim().parse::<i32>().unwrap_or(-1);
                } else {
                    lines.push(line);
                }
            }
            let output = lines.join("\n").trim().to_string();
            let ok = rc == 0;
            state.audit().record(
                peer_ip(&addr),
                "container.recreate",
                format!("{target}/{rt}/{new_name}"),
                if ok {
                    format!("recreated from {cid} image={image}")
                } else {
                    output.chars().take(240).collect()
                },
                ok,
            );
            if ok {
                cache::ops_cache().invalidate_prefix(&format!("host-containers:{target}"));
                StatusCode::NO_CONTENT.into_response()
            } else {
                let msg = if output.is_empty() {
                    format!("容器重构失败（退出码 {rc}），已自动回滚原容器")
                } else {
                    format!("容器重构失败（已回滚原容器）: {output}")
                };
                error_response(StatusCode::BAD_GATEWAY, msg)
            }
        }
        Err(resp) => resp,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_cmd_supports_common_formats_and_rejects_unknown() {
        assert!(build_extract_cmd("/tmp/a.zip").unwrap().contains("unzip"));
        assert!(build_extract_cmd("/tmp/a.tar.gz")
            .unwrap()
            .contains("tar -xzf"));
        assert!(build_extract_cmd("/tmp/a.tgz")
            .unwrap()
            .contains("tar -xzf"));
        assert!(build_extract_cmd("/tmp/a.tar.xz")
            .unwrap()
            .contains("tar -xJf"));
        assert!(build_extract_cmd("/tmp/a.7z").unwrap().contains("7z x"));
        assert!(build_extract_cmd("/tmp/a.rar").unwrap().contains("unrar"));
        assert!(build_extract_cmd("/tmp/a.txt").is_err());
    }

    #[test]
    fn parse_container_inspect_extracts_core_fields() {
        let sample = r#"[{
            "Id": "abcdef1234567890",
            "Name": "/web-app",
            "Created": "2026-12-01T00:00:00Z",
            "State": {"Status": "running"},
            "Config": {
                "Image": "nginx:alpine",
                "Env": ["TZ=Asia/Shanghai", "PORT=80"],
                "Cmd": ["nginx", "-g", "daemon off;"],
                "WorkingDir": "/usr/share/nginx/html",
                "Hostname": "web-app",
                "Labels": {"env": "prod"}
            },
            "HostConfig": {
                "RestartPolicy": {"Name": "unless-stopped"},
                "NetworkMode": "bridge",
                "Privileged": false,
                "Binds": ["/data/html:/usr/share/nginx/html:ro"],
                "PortBindings": {"80/tcp": [{"HostIp": "0.0.0.0", "HostPort": "8080"}]}
            },
            "NetworkSettings": {"Networks": {"bridge": {}}}
        }]"#;
        let d = parse_container_inspect_json(sample).unwrap();
        assert_eq!(d.id, "abcdef123456");
        assert_eq!(d.name, "web-app");
        assert_eq!(d.image, "nginx:alpine");
        assert_eq!(d.restart_policy, "unless-stopped");
        assert_eq!(d.network_mode, "bridge");
        assert_eq!(d.ports, vec!["8080:80/tcp"]);
        assert_eq!(d.mounts, vec!["/data/html:/usr/share/nginx/html:ro"]);
        assert_eq!(d.env, vec!["TZ=Asia/Shanghai", "PORT=80"]);
    }
}
