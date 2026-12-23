//! HTTP handlers for in-place raw-binary self-upgrade (`GET/POST
//! /api/system/upgrade`).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::state::RestartRequest;
use crate::upgrade::{self, UpgradeError, CURRENT_VERSION, MAX_UPGRADE_BYTES};
use crate::ServerState;

/// GitHub repository used for online release checks and downloads.
const GITHUB_REPO: &str = "fayfoxcat/sshweb";
/// Only binary URLs hosted under this repository's official GitHub Releases
/// download path are permitted for online self-upgrade.
const GITHUB_DOWNLOAD_PREFIX: &str = "https://github.com/fayfoxcat/sshweb/releases/download/";
/// Timeout for GitHub release metadata queries.
const CHECK_TIMEOUT_SECS: u64 = 20;
/// Timeout for downloading a release binary.
const DOWNLOAD_TIMEOUT_SECS: u64 = 180;

/// Delay between returning the 200 upgrade response and initiating graceful
/// shutdown, giving the socket ample time to flush the JSON body to the client.
const RESTART_DELAY: Duration = Duration::from_millis(250);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeResponse {
    old_version: String,
    new_version: String,
    restarting: bool,
}

fn map_upgrade_error(err: UpgradeError) -> Response {
    let status = match &err {
        UpgradeError::InvalidBinary(_) => StatusCode::BAD_REQUEST,
        UpgradeError::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        UpgradeError::NotWritable(_) => StatusCode::FORBIDDEN,
        UpgradeError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    if matches!(err, UpgradeError::Internal(_)) {
        tracing::warn!(error = %err, "upgrade failed");
    }
    super::error_response(status, err.to_string())
}

/// `GET /api/system/upgrade` — report current version, target architecture,
/// and whether the executable directory is writable for an in-place upgrade.
pub(super) async fn get_upgrade_info(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = super::require_auth(&state, &headers) {
        return resp;
    }
    match tokio::task::spawn_blocking(upgrade::probe_upgrade_info).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => {
            tracing::warn!(?err, "upgrade capability probe failed");
            super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "无法检测升级环境")
        }
    }
}

/// `POST /api/system/upgrade` — stream a raw `sshweb` binary, verify its ELF
/// header and `<tmp> version` smoke test, atomically replace the live
/// executable, and trigger an in-place `execv` restart.
pub(super) async fn post_upgrade(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    if let Some(resp) = super::verify_same_origin(&headers, state.config().secure_cookies()) {
        return resp;
    }
    if let Some(resp) = super::require_auth(&state, &headers) {
        return resp;
    }

    let Some(mut busy_guard) = state.try_begin_upgrade() else {
        return super::error_response(StatusCode::CONFLICT, "升级正在进行中，请勿重复操作");
    };

    // Fast-fail on declared Content-Length before touching disk.
    if let Some(len) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
    {
        if len == 0 {
            return super::error_response(StatusCode::BAD_REQUEST, "上传的升级文件为空");
        }
        if len > MAX_UPGRADE_BYTES {
            return map_upgrade_error(UpgradeError::TooLarge);
        }
    }

    // Locate the running executable and open a private staging file off-thread.
    let (exe_path, std_file, temp_guard) = match tokio::task::spawn_blocking(|| {
        let exe = upgrade::resolve_live_exe()?;
        let (file, guard) = upgrade::create_staging_file(&exe)?;
        Ok::<_, UpgradeError>((exe, file, guard))
    })
    .await
    {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return map_upgrade_error(err),
        Err(err) => {
            tracing::warn!(?err, "staging task panicked");
            return super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "准备升级文件失败");
        }
    };

    // Stream request body directly to the staging file with a hard size cap.
    let mut async_file = tokio::fs::File::from_std(std_file);
    let mut stream = body.into_data_stream();
    let mut total: usize = 0;

    while let Some(chunk) = stream.next().await {
        let data = match chunk {
            Ok(data) => data,
            Err(err) => {
                tracing::warn!(?err, "failed reading upgrade upload stream");
                return super::error_response(StatusCode::BAD_REQUEST, "读取上传数据失败，请重试");
            }
        };
        total = total.saturating_add(data.len());
        if total > MAX_UPGRADE_BYTES {
            return map_upgrade_error(UpgradeError::TooLarge);
        }
        if let Err(err) = async_file.write_all(&data).await {
            tracing::warn!(?err, "failed writing upgrade staging file");
            return super::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("写入升级临时文件失败：{err}"),
            );
        }
    }

    if total == 0 {
        return super::error_response(StatusCode::BAD_REQUEST, "上传的升级文件为空");
    }

    if let Err(err) = async_file.flush().await {
        return super::error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("刷新升级临时文件失败：{err}"),
        );
    }
    if let Err(err) = async_file.sync_all().await {
        return super::error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("同步升级临时文件到磁盘失败：{err}"),
        );
    }
    // Close the writable descriptor BEFORE executing the staged file; Linux
    // rejects execve with ETXTBSY while any process holds a write fd to it.
    drop(async_file);

    // Run ELF header validation, `<tmp> version` smoke test, backup, and
    // atomic rename on the blocking pool.
    let exe_for_install = exe_path.clone();
    let outcome = match tokio::task::spawn_blocking(move || {
        upgrade::verify_and_install(&exe_for_install, temp_guard)
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => return map_upgrade_error(err),
        Err(err) => {
            tracing::warn!(?err, "upgrade verification task panicked");
            return super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "校验升级程序失败");
        }
    };

    tracing::info!(
        old = %outcome.old_version,
        new = %outcome.new_version,
        exe = %outcome.exe_path.display(),
        "binary verified and replaced; scheduling in-place restart"
    );

    // Keep `upgrade_busy` latched until the process restarts so no second
    // upgrade can sneak in during the short flush delay.
    busy_guard.keep_latched();

    let restart_state = Arc::clone(&state);
    let restart_req = RestartRequest {
        exe_path: outcome.exe_path,
        backup_path: outcome.backup_path,
    };
    tokio::spawn(async move {
        tokio::time::sleep(RESTART_DELAY).await;
        restart_state.request_restart(restart_req);
    });

    let mut resp = Json(UpgradeResponse {
        old_version: outcome.old_version,
        new_version: outcome.new_version,
        restarting: true,
    })
    .into_response();
    // Ask hyper / any reverse proxy to close this connection immediately after
    // sending the response so graceful shutdown does not wait on keep-alive.
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    resp
}

// ---- Online GitHub Release check & download upgrade ------------------------

#[derive(Deserialize, Default)]
pub(super) struct UpgradeCheckQuery {
    #[serde(default)]
    channel: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct OnlineUpgradeRequest {
    #[serde(default)]
    channel: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpgradeCheckResponse {
    channel: String,
    current_version: String,
    tag: String,
    name: String,
    published_at: String,
    notes: String,
    html_url: String,
    asset_name: String,
    asset_size: u64,
    has_update: bool,
}

#[derive(Deserialize)]
struct GitHubRelease {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    browser_download_url: String,
}

fn normalize_channel(raw: Option<&str>) -> Result<&'static str, Response> {
    match raw.map(str::trim).unwrap_or("stable") {
        "" | "stable" => Ok("stable"),
        "beta" => Ok("beta"),
        other => Err(super::error_response(
            StatusCode::BAD_REQUEST,
            format!("不支持的更新通道：{other}"),
        )),
    }
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    let clean = raw
        .trim()
        .trim_start_matches(['v', 'V'])
        .split(['-', '+'])
        .next()?;
    let mut parts = clean.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(remote_tag: &str, current: &str) -> bool {
    match (
        parse_semver_triple(remote_tag),
        parse_semver_triple(current),
    ) {
        (Some(r), Some(c)) => r > c,
        _ => false,
    }
}

fn pick_release_asset<'a>(
    release: &'a GitHubRelease,
    arch: &str,
) -> Result<&'a GitHubAsset, (StatusCode, String)> {
    let suffix = format!("-{arch}-linux");
    let asset = release
        .assets
        .iter()
        .find(|a| {
            a.name.starts_with("sshweb-")
                && a.name.ends_with(&suffix)
                && a.browser_download_url.starts_with(GITHUB_DOWNLOAD_PREFIX)
        })
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                format!("该发布版本暂未提供适用于 {arch} 架构的 Linux 程序包"),
            )
        })?;
    if asset.size as usize > MAX_UPGRADE_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "远程升级包过大（上限 {} MiB）",
                MAX_UPGRADE_BYTES / (1024 * 1024)
            ),
        ));
    }
    Ok(asset)
}

async fn http_get_json_bytes(url: &str) -> Result<Vec<u8>, (StatusCode, String)> {
    let url = url.to_string();
    tokio::task::spawn_blocking(move || {
        use std::process::Command;
        let ua = format!("sshweb/{CURRENT_VERSION}");
        let timeout_str = CHECK_TIMEOUT_SECS.to_string();
        let curl = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                &timeout_str,
                "-H",
                "Accept: application/vnd.github+json",
                "-H",
                &format!("User-Agent: {ua}"),
                &url,
            ])
            .output();
        match curl {
            Ok(out) if out.status.success() => return Ok(out.stdout),
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if err_msg.contains("404") {
                    return Err((StatusCode::NOT_FOUND, "未找到对应的发布版本".into()));
                }
                return Err((
                    StatusCode::BAD_GATEWAY,
                    if err_msg.is_empty() {
                        "访问 GitHub Release 失败".into()
                    } else {
                        format!("访问 GitHub Release 失败：{err_msg}")
                    },
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("执行 curl 失败：{err}"),
                ));
            }
        }

        let wget = Command::new("wget")
            .args([
                "-qO-",
                &format!("--timeout={CHECK_TIMEOUT_SECS}"),
                "--header=Accept: application/vnd.github+json",
                &format!("--header=User-Agent: {ua}"),
                &url,
            ])
            .output();
        match wget {
            Ok(out) if out.status.success() => Ok(out.stdout),
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err((
                    StatusCode::BAD_GATEWAY,
                    if err_msg.is_empty() {
                        "访问 GitHub Release 失败".into()
                    } else {
                        format!("访问 GitHub Release 失败：{err_msg}")
                    },
                ))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "服务端未安装 curl 或 wget，无法联网检查更新".into(),
            )),
            Err(err) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("执行 wget 失败：{err}"),
            )),
        }
    })
    .await
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("检查更新任务异常：{err}"),
        )
    })?
}

async fn download_release_file(
    url: &str,
    dest: &std::path::Path,
) -> Result<(), (StatusCode, String)> {
    if !url.starts_with(GITHUB_DOWNLOAD_PREFIX) {
        return Err((StatusCode::BAD_REQUEST, "拒绝下载非官方发布地址".into()));
    }
    let url = url.to_string();
    let dest_str = dest.to_string_lossy().into_owned();
    tokio::task::spawn_blocking(move || {
        use std::process::Command;
        let ua = format!("sshweb/{CURRENT_VERSION}");
        let timeout_str = DOWNLOAD_TIMEOUT_SECS.to_string();
        let max_size_str = MAX_UPGRADE_BYTES.to_string();

        let curl = Command::new("curl")
            .args([
                "-fsSL",
                "--max-time",
                &timeout_str,
                "--max-filesize",
                &max_size_str,
                "-H",
                &format!("User-Agent: {ua}"),
                "-o",
                &dest_str,
                &url,
            ])
            .output();
        match curl {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                return Err((
                    StatusCode::BAD_GATEWAY,
                    if err_msg.is_empty() {
                        "下载更新包失败".into()
                    } else {
                        format!("下载更新包失败：{err_msg}")
                    },
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("执行 curl 失败：{err}"),
                ));
            }
        }

        let wget = Command::new("wget")
            .args([
                "-q",
                &format!("--timeout={DOWNLOAD_TIMEOUT_SECS}"),
                &format!("--header=User-Agent: {ua}"),
                "-O",
                &dest_str,
                &url,
            ])
            .output();
        match wget {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => {
                let err_msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                Err((
                    StatusCode::BAD_GATEWAY,
                    if err_msg.is_empty() {
                        "下载更新包失败".into()
                    } else {
                        format!("下载更新包失败：{err_msg}")
                    },
                ))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "服务端未安装 curl 或 wget，无法在线下载更新".into(),
            )),
            Err(err) => Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("执行 wget 失败：{err}"),
            )),
        }
    })
    .await
    .map_err(|err| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("下载更新任务异常：{err}"),
        )
    })?
}

async fn fetch_channel_release(channel: &str) -> Result<GitHubRelease, (StatusCode, String)> {
    let url = if channel == "beta" {
        format!("https://api.github.com/repos/{GITHUB_REPO}/releases/tags/beta")
    } else {
        format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
    };
    let bytes = http_get_json_bytes(&url).await?;
    serde_json::from_slice::<GitHubRelease>(&bytes).map_err(|err| {
        (
            StatusCode::BAD_GATEWAY,
            format!("解析 GitHub Release 响应失败：{err}"),
        )
    })
}

/// `GET /api/system/upgrade/check?channel=stable|beta` — query GitHub Releases
/// for the latest stable or rolling beta build matching this host's arch.
pub(super) async fn get_upgrade_check(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<UpgradeCheckQuery>,
) -> Response {
    if let Some(resp) = super::require_auth(&state, &headers) {
        return resp;
    }
    let channel = match normalize_channel(query.channel.as_deref()) {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let release = match fetch_channel_release(channel).await {
        Ok(r) => r,
        Err((status, msg)) => return super::error_response(status, msg),
    };
    let asset = match pick_release_asset(&release, std::env::consts::ARCH) {
        Ok(a) => a,
        Err((status, msg)) => return super::error_response(status, msg),
    };
    let has_update = if channel == "beta" {
        true
    } else {
        is_newer_version(&release.tag_name, CURRENT_VERSION)
    };
    let notes: String = release.body.trim().chars().take(4000).collect();
    Json(UpgradeCheckResponse {
        channel: channel.to_string(),
        current_version: CURRENT_VERSION.to_string(),
        tag: release.tag_name.clone(),
        name: if release.name.trim().is_empty() {
            release.tag_name.clone()
        } else {
            release.name.clone()
        },
        published_at: release.published_at.clone(),
        notes,
        html_url: release.html_url.clone(),
        asset_name: asset.name.clone(),
        asset_size: asset.size,
        has_update,
    })
    .into_response()
}

/// `POST /api/system/upgrade/online` — download the selected GitHub Release
/// binary (`stable` or `beta`), run the same ELF + `<tmp> version` smoke test,
/// atomically replace the live executable, and schedule an in-place restart.
pub(super) async fn post_upgrade_online(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(req): Json<OnlineUpgradeRequest>,
) -> Response {
    if let Some(resp) = super::verify_same_origin(&headers, state.config().secure_cookies()) {
        return resp;
    }
    if let Some(resp) = super::require_auth(&state, &headers) {
        return resp;
    }
    let channel = match normalize_channel(req.channel.as_deref()) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let Some(mut busy_guard) = state.try_begin_upgrade() else {
        return super::error_response(StatusCode::CONFLICT, "升级正在进行中，请勿重复操作");
    };

    let release = match fetch_channel_release(channel).await {
        Ok(r) => r,
        Err((status, msg)) => return super::error_response(status, msg),
    };
    let asset = match pick_release_asset(&release, std::env::consts::ARCH) {
        Ok(a) => a,
        Err((status, msg)) => return super::error_response(status, msg),
    };
    let download_url = asset.browser_download_url.clone();

    let (exe_path, std_file, temp_guard) = match tokio::task::spawn_blocking(|| {
        let exe = upgrade::resolve_live_exe()?;
        let (file, guard) = upgrade::create_staging_file(&exe)?;
        Ok::<_, UpgradeError>((exe, file, guard))
    })
    .await
    {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => return map_upgrade_error(err),
        Err(err) => {
            tracing::warn!(?err, "staging task panicked");
            return super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "准备升级文件失败");
        }
    };
    // Close our writable fd before invoking curl/wget to write the target path.
    drop(std_file);

    if let Err((status, msg)) = download_release_file(&download_url, temp_guard.path()).await {
        return super::error_response(status, msg);
    }

    // Verify downloaded file size bounds and executable mode before installing.
    let staged_path = temp_guard.path().to_path_buf();
    let size_check = tokio::task::spawn_blocking(move || -> Result<(), UpgradeError> {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&staged_path)
            .map_err(|e| UpgradeError::Internal(anyhow::anyhow!("读取下载文件失败：{e}")))?;
        let len = meta.len() as usize;
        if len == 0 {
            return Err(UpgradeError::InvalidBinary("下载的升级文件为空".into()));
        }
        if len > MAX_UPGRADE_BYTES {
            return Err(UpgradeError::TooLarge);
        }
        std::fs::set_permissions(&staged_path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| UpgradeError::Internal(anyhow::anyhow!("设置升级文件权限失败：{e}")))?;
        Ok(())
    })
    .await;
    match size_check {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return map_upgrade_error(err),
        Err(err) => {
            tracing::warn!(?err, "download metadata check panicked");
            return super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "校验下载文件失败");
        }
    }

    let exe_for_install = exe_path.clone();
    let outcome = match tokio::task::spawn_blocking(move || {
        upgrade::verify_and_install(&exe_for_install, temp_guard)
    })
    .await
    {
        Ok(Ok(outcome)) => outcome,
        Ok(Err(err)) => return map_upgrade_error(err),
        Err(err) => {
            tracing::warn!(?err, "online upgrade verification task panicked");
            return super::error_response(StatusCode::INTERNAL_SERVER_ERROR, "校验升级程序失败");
        }
    };

    tracing::info!(
        channel,
        tag = %release.tag_name,
        old = %outcome.old_version,
        new = %outcome.new_version,
        exe = %outcome.exe_path.display(),
        "online upgrade binary verified and replaced; scheduling in-place restart"
    );

    busy_guard.keep_latched();

    let restart_state = Arc::clone(&state);
    let restart_req = RestartRequest {
        exe_path: outcome.exe_path,
        backup_path: outcome.backup_path,
    };
    tokio::spawn(async move {
        tokio::time::sleep(RESTART_DELAY).await;
        restart_state.request_restart(restart_req);
    });

    let mut resp = Json(UpgradeResponse {
        old_version: outcome.old_version,
        new_version: outcome.new_version,
        restarting: true,
    })
    .into_response();
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_detects_newer_releases() {
        assert!(is_newer_version("v0.6.1", "0.6.0"));
        assert!(is_newer_version("v0.7.0", "0.6.9"));
        assert!(is_newer_version("v1.0.0", "0.9.9"));
        assert!(!is_newer_version("v0.6.0", "0.6.0"));
        assert!(!is_newer_version("v0.5.9", "0.6.0"));
        assert!(!is_newer_version("beta", "0.6.0"));
    }

    #[test]
    fn pick_release_asset_matches_arch_and_blocks_untrusted_urls() {
        let rel = GitHubRelease {
            tag_name: "beta".into(),
            name: "beta".into(),
            body: String::new(),
            html_url: String::new(),
            published_at: String::new(),
            assets: vec![
                GitHubAsset {
                    name: "sshweb-beta-x86_64-linux".into(),
                    size: 2_600_000,
                    browser_download_url:
                        "https://evil.example/sshweb-beta-x86_64-linux".into(),
                },
                GitHubAsset {
                    name: "sshweb-beta-x86_64-linux".into(),
                    size: 2_600_000,
                    browser_download_url:
                        "https://github.com/fayfoxcat/sshweb/releases/download/beta/sshweb-beta-x86_64-linux"
                            .into(),
                },
            ],
        };
        let picked = pick_release_asset(&rel, "x86_64").unwrap();
        assert!(picked
            .browser_download_url
            .starts_with(GITHUB_DOWNLOAD_PREFIX));
        assert!(pick_release_asset(&rel, "aarch64").is_err());
    }
}
