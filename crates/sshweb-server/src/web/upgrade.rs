//! HTTP handlers for in-place raw-binary self-upgrade (`GET/POST
//! /api/system/upgrade`).

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde::Serialize;
use tokio::io::AsyncWriteExt;

use crate::state::RestartRequest;
use crate::upgrade::{self, UpgradeError, MAX_UPGRADE_BYTES};
use crate::ServerState;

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
