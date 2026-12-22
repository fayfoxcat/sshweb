//! Saved SSH key management: list / generate / delete, plus one-click install
//! of a public key onto a target server over a bootstrap password connection,
//! and a connection test for unsaved server configurations.

use std::sync::Arc;

use anyhow::Result;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::auth::cookie_header;
use super::{config_error_response, error_response, error_response_host_key, require_auth};
use crate::config::ConfigStore;
use crate::web::protocol::ServerConfig;
use crate::ServerState;

/// Upper bound on the bootstrap SSH connection and install command.
const INSTALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Upper bound on a connection test (transport + authentication only).
const TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

/// Upper bound on the architecture / distribution probe that decorates the
/// server list. Runs **after** authentication on the same connection, so it is
/// bounded separately: a target whose `cat /etc/os-release` hangs must not turn
/// a working connection test into a timeout (坑 109).
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateKeyPayload {
    /// Optional user-facing name for the new key.
    #[serde(default)]
    name: String,
}

/// `PUT /api/keys/{id}` body: the new user-facing name for the key.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RenameKeyPayload {
    name: String,
}

/// Validate that a server config has a host and username, returning an error
/// response otherwise.
fn validate_host_user(server: &ServerConfig) -> Option<Response> {
    (server.host.is_empty() || server.username.is_empty())
        .then(|| error_response(StatusCode::BAD_REQUEST, "主机或用户名不能为空"))
}

/// Human-readable `user@host:port` label for a target server.
fn target_label(server: &ServerConfig) -> String {
    server.target_key()
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallPayload {
    /// The target server (connection fields). The server connects with the
    /// config's OWN authentication (key-mode private key or password), not a
    /// forced one.
    server: ServerConfig,
    /// ID of the saved key whose public part is installed.
    key_id: String,
    /// Legacy bootstrap password, kept for old-frontend compatibility: only
    /// used when a password-mode server carries no password of its own.
    #[serde(default)]
    password: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TestConnectionPayload {
    /// The (possibly unsaved) server configuration to test.
    server: ServerConfig,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallResult {
    message: String,
    /// Architecture + distribution probed on the connection this request just
    /// opened (`None` when the probe could not run). The server list stores it
    /// with the server config so the distro icon and arch chip are right
    /// immediately after 添加 / 编辑 / 测试连接, without waiting for the first
    /// terminal connect (坑 109).
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<crate::sysinfo::SystemInfo>,
}

/// `GET /api/keys` — list saved keys (public parts only).
pub(crate) async fn list_keys(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    let config = state.config();
    match config.list_keys(cookie_header(&headers)) {
        Ok(keys) => Json(keys).into_response(),
        Err(err) => config_error_response(err),
    }
}

/// `POST /api/keys` — generate a new Ed25519 keypair and persist it.
///
/// The store call does its own (blocking) disk write, so it runs on the
/// blocking pool: a key-generation + save must not occupy a runtime worker.
pub(crate) async fn create_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<CreateKeyPayload>,
) -> Response {
    let name = payload.name.trim().to_string();
    let name = if name.is_empty() {
        format!("sshweb-{}", sshweb_core::rand_alphanumeric(4))
    } else {
        name
    };
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let result = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || config.create_key(cookie.as_deref(), name)).await
    };
    match result {
        Ok(Ok(key)) => (StatusCode::CREATED, Json(key)).into_response(),
        Ok(Err(err)) => config_error_response(err),
        Err(err) => {
            tracing::warn!(?err, "create-key task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "生成密钥失败，请稍后重试",
            )
        }
    }
}

/// `DELETE /api/keys/{id}` — delete a saved key.
pub(crate) async fn delete_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let result = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || config.delete_key(cookie.as_deref(), &id)).await
    };
    match result {
        Ok(Ok(true)) => StatusCode::NO_CONTENT.into_response(),
        Ok(Ok(false)) => error_response(StatusCode::NOT_FOUND, "密钥不存在"),
        Ok(Err(err)) => config_error_response(err),
        Err(err) => {
            tracing::warn!(?err, "delete-key task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "删除密钥失败，请稍后重试",
            )
        }
    }
}

/// `PUT /api/keys/{id}` — rename a saved key.
pub(crate) async fn rename_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(payload): Json<RenameKeyPayload>,
) -> Response {
    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "密钥名称不能为空");
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let result = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || config.rename_key(cookie.as_deref(), &id, name)).await
    };
    match result {
        Ok(Ok(key)) => Json(key).into_response(),
        // A missing id is a 404 (not 401): the caller is authenticated, the
        // item simply is not there. The status comes from the store's own
        // error class, so no Chinese-text matching happens here.
        Ok(Err(err)) => config_error_response(err),
        Err(err) => {
            tracing::warn!(?err, "rename-key task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "重命名密钥失败，请稍后重试",
            )
        }
    }
}

/// `POST /api/test-connection` — try to establish an SSH transport connection
/// and authenticate to the (possibly unsaved) server configuration, so the
/// form's "测试" button can validate credentials before saving. No shell or
/// SFTP subsystem is opened; the connection is dropped right after auth.
pub(crate) async fn test_connection(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<TestConnectionPayload>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let mut server = payload.server;
    if server.is_serial() {
        let device = server.host.clone();
        let baud = server.baud_rate.unwrap_or(crate::serial::DEFAULT_BAUD_RATE);
        return match tokio::task::spawn_blocking(move || crate::serial::test_serial(&device, baud))
            .await
        {
            Ok(Ok(message)) => Json(InstallResult {
                message,
                system: None,
            })
            .into_response(),
            Ok(Err(err)) => error_response(StatusCode::BAD_GATEWAY, format!("{err:#}")),
            Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}")),
        };
    }
    if server.is_telnet() {
        if server.host.trim().is_empty() || server.port == 0 {
            return error_response(StatusCode::BAD_REQUEST, "请填写主机地址与端口");
        }
        return match crate::telnet::connect(&server.host, server.port).await {
            Ok(_) => Json(InstallResult {
                message: format!("Telnet 端口可达：{}:{}", server.host, server.port),
                system: None,
            })
            .into_response(),
            Err(err) => error_response(StatusCode::BAD_GATEWAY, format!("{err:#}")),
        };
    }
    if let Some(resp) = validate_host_user(&server) {
        return resp;
    }
    // Key mode: resolve the saved key (rejects a missing/deleted key clearly).
    if let Err(err) = state.config().resolve_auth(&mut server) {
        return error_response(StatusCode::BAD_REQUEST, err.to_string());
    }
    if server.auth_method.as_deref() != Some("key") && server.password.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "请填写 SSH 密码");
    }
    match tokio::time::timeout(
        TEST_TIMEOUT,
        crate::ssh::connect(&server, Some(&state.config())),
    )
    .await
    {
        Ok(Ok(handle)) => {
            // The connection is already authenticated and still open: probe
            // the target's architecture + distribution on it, so the list gets
            // its icon and arch chip without a second handshake (坑 109). A
            // failed probe must not fail the test — the credentials work,
            // which is what this endpoint promises.
            let system =
                match tokio::time::timeout(PROBE_TIMEOUT, crate::sysinfo::probe_remote(&handle))
                    .await
                {
                    Ok(info) => info,
                    Err(_) => {
                        tracing::debug!(target = %target_label(&server), "system probe timed out");
                        None
                    }
                };
            let message = match &system {
                Some(info) if !info.distro_name.is_empty() => format!(
                    "连接成功：{}（{}，{}）",
                    target_label(&server),
                    info.distro_name,
                    if info.arch.is_empty() {
                        info.machine.clone()
                    } else {
                        info.arch.clone()
                    },
                ),
                _ => format!("连接成功：{}", target_label(&server)),
            };
            // A saved server gets the probe recorded server-side too, so the
            // list's icon survives a browser that never came back (坑 109).
            // An unsaved form's target matches no row and is dropped.
            if let Some(info) = &system {
                state
                    .config()
                    .record_system_info(&server.target_key(), info.clone());
            }
            // Validate configured startup directory on the already-open
            // authenticated connection (no extra handshake).
            let startup_dir = server.startup_dir.trim();
            if !startup_dir.is_empty() && startup_dir != "~" && startup_dir != "~/" {
                let target = server.target_key();
                let is_windows = crate::ssh::detect_remote_os_cached(&target, &handle).await
                    == crate::ssh::RemoteOs::Windows;
                let check_cmd = if is_windows {
                    let escaped = startup_dir.replace('\'', "''");
                    crate::ssh::ps_encoded_cmd(&format!(
                        "if(Test-Path -LiteralPath '{escaped}' -PathType \
                         Container){{'__SSHWEB_DIR_OK__'}}else{{'__SSHWEB_DIR_MISSING__'}}"
                    ))
                } else if let Some(rest) = startup_dir.strip_prefix("~/") {
                    format!(
                        "cd ~/'{}' 2>/dev/null && echo __SSHWEB_DIR_OK__ || echo \
                         __SSHWEB_DIR_MISSING__",
                        crate::utils::shell_quote(rest)
                    )
                } else if startup_dir.starts_with('/') {
                    format!(
                        "cd '{}' 2>/dev/null && echo __SSHWEB_DIR_OK__ || echo \
                         __SSHWEB_DIR_MISSING__",
                        crate::utils::shell_quote(startup_dir)
                    )
                } else {
                    format!(
                        "cd ~/'{}' 2>/dev/null && echo __SSHWEB_DIR_OK__ || echo \
                         __SSHWEB_DIR_MISSING__",
                        crate::utils::shell_quote(startup_dir)
                    )
                };
                match crate::ssh::exec_capture(&handle, &check_cmd, 4096, PROBE_TIMEOUT).await {
                    Ok(out) if out.stdout.contains("__SSHWEB_DIR_MISSING__") => {
                        return error_response(
                            StatusCode::BAD_REQUEST,
                            format!("连接成功，但启动目录不存在或无权访问：{startup_dir}"),
                        );
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(target = %target_label(&server), ?err, "startup dir check failed");
                    }
                }
            }
            Json(InstallResult { message, system }).into_response()
        }
        // A host-key mismatch is the one connection failure the user can fix
        // themselves, so it travels with both fingerprints instead of the bare
        // "Unknown server key" russh produces (已知坑 80).
        Ok(Err(err)) => {
            let message = format!("连接失败：{err:#}");
            match err.downcast_ref::<crate::ssh::HostKeyChanged>() {
                Some(mismatch) => {
                    error_response_host_key(StatusCode::BAD_REQUEST, message, mismatch)
                }
                None => error_response(StatusCode::BAD_REQUEST, message),
            }
        }
        Err(_) => error_response(
            StatusCode::GATEWAY_TIMEOUT,
            format!("连接超时：{}", target_label(&server)),
        ),
    }
}

/// `POST /api/host-keys/forget` body: the `user@host:port` to re-trust.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForgetHostKeyPayload {
    target: String,
}

/// `POST /api/host-keys/forget` — drop a target's recorded SSH host key
/// fingerprint (TOFU reset), so the next connection counts as a first connect
/// and records whatever the server presents (已知坑 80).
///
/// This is the "重新信任" action behind the host-key-changed dialog: the user
/// has seen both fingerprints and confirmed the change is expected (a
/// reinstalled or replaced server). Reaching this endpoint requires an
/// authenticated session, which already grants access to every saved
/// credential, so re-trusting a host key is not a privilege escalation — and
/// forgetting a target that was never recorded just reports 404.
pub(crate) async fn forget_host_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<ForgetHostKeyPayload>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let target = payload.target.trim();
    if target.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "缺少目标服务器标识");
    }
    // The reset must reach the disk before the 204 (see
    // `ConfigStore::forget_host_key`), and it is a blocking write.
    let config = Arc::clone(&state.config());
    let target = target.to_string();
    let forgotten = match tokio::task::spawn_blocking(move || config.forget_host_key(&target)).await
    {
        Ok(forgotten) => forgotten,
        Err(err) => {
            tracing::warn!(?err, "forget-host-key task failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "清除主机密钥失败");
        }
    };
    if forgotten {
        StatusCode::NO_CONTENT.into_response()
    } else {
        error_response(StatusCode::NOT_FOUND, "没有该服务器的主机密钥记录")
    }
}

/// `POST /api/keys/install` — install a saved key's public part onto the target
/// server's `~/.ssh/authorized_keys`.
///
/// The connection uses the **form's own authentication**: a key-mode server
/// connects with its selected saved private key, a password-mode server with
/// its password (the frontend merges the saved/typed password into the config
/// before sending). So any credential that can already reach the server works,
/// regardless of which key is being installed. The install is idempotent: the
/// key line is appended only if not already present.
pub(crate) async fn install_key(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<InstallPayload>,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    let config = state.config();
    let public_key = match config.key_public_key(&payload.key_id) {
        Some(key) => key,
        None => {
            tracing::warn!(key_id = %payload.key_id, "install: key not found");
            return error_response(StatusCode::BAD_REQUEST, "密钥不存在或已删除");
        }
    };
    if let Some(resp) = validate_host_user(&payload.server) {
        tracing::warn!(host = %payload.server.host, user = %payload.server.username, "install: empty host/user");
        return resp;
    }

    // Connect with the form's own authentication, not a forced password. The
    // `password` field is kept for old-frontend compatibility: it only fills
    // in when a password-mode server carries no password at all.
    let mut server = payload.server.clone();
    if server.auth_method.as_deref() != Some("key") && server.password.is_empty() {
        server.password = payload.password;
    }
    if let Err(err) = config.resolve_auth(&mut server) {
        tracing::warn!(%err, "install: resolve_auth failed");
        return error_response(StatusCode::BAD_REQUEST, err.to_string());
    }
    // There must be a usable credential (private key or password), otherwise
    // the bootstrap connection cannot authenticate.
    if server.private_key.is_none() && server.password.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "请输入 SSH 密码，或选择密钥认证方式以连接服务器",
        );
    }

    let target = target_label(&server);
    match tokio::time::timeout(
        INSTALL_TIMEOUT,
        install_authorized_key(&server, &public_key, state.config()),
    )
    .await
    {
        Ok(Ok(())) => Json(InstallResult {
            message: format!("公钥已安装到 {target}"),
            // Installing a key also opens an authenticated connection, but
            // that one is consumed inside `install_authorized_key`; the probe
            // belongs to the connection-test path, so this stays `None` and
            // the frontend keeps whatever it already knows.
            system: None,
        })
        .into_response(),
        Ok(Err(err)) => {
            tracing::warn!(target = %target, ?err, "install_authorized_key failed");
            let msg = err.to_string();
            // Auth rejection during the bootstrap connection means the one-time
            // password is wrong, or the server disallows password login for the
            // user (e.g. PermitRootLogin prohibit-password /
            // PasswordAuthentication no) — make that actionable instead of a
            // bare ssh error.
            let hint = if msg.contains("authentication rejected")
                || msg.contains("authentication failed")
            {
                "；请检查一次性密码是否正确，或该服务器是否允许该用户密码登录（如 root \
                 被禁止密码登录）"
            } else {
                ""
            };
            error_response(
                StatusCode::BAD_REQUEST,
                format!("安装公钥失败（{target}）：{err:#}{hint}"),
            )
        }
        Err(_) => error_response(StatusCode::GATEWAY_TIMEOUT, "安装公钥超时，请稍后重试"),
    }
}

/// Connect to `server` over a bootstrap password connection and append
/// `public_key` to `~/.ssh/authorized_keys` idempotently.
async fn install_authorized_key(
    server: &ServerConfig,
    public_key: &str,
    config: Arc<ConfigStore>,
) -> Result<()> {
    let handle = crate::ssh::connect(server, Some(&config)).await?;
    let mut channel = handle.channel_open_session().await?;
    let quoted = crate::utils::shell_quote(public_key);
    let command = format!(
        "mkdir -p ~/.ssh && chmod 700 ~/.ssh && (grep -qF '{quoted}' ~/.ssh/authorized_keys \
         2>/dev/null || printf '%s\\n' '{quoted}' >> ~/.ssh/authorized_keys); chmod 600 \
         ~/.ssh/authorized_keys"
    );
    channel.exec(true, command).await?;

    // Read until the channel closes. `Eof` may precede `ExitStatus`, so keep
    // reading through it (the classifier reports `Eof` separately from
    // `Closed`; matching russh-extra's command loop).
    const MAX_INSTALL_OUTPUT: usize = 64 * 1024;
    let mut status: Option<u32> = None;
    let mut output = Vec::new();
    loop {
        match crate::ssh::channel_event(channel.wait().await) {
            crate::ssh::ChannelEvent::Data(data) | crate::ssh::ChannelEvent::Extended(data) => {
                let room = MAX_INSTALL_OUTPUT.saturating_sub(output.len());
                if room > 0 {
                    output.extend_from_slice(&data[..data.len().min(room)]);
                }
            }
            crate::ssh::ChannelEvent::ExitStatus(code) => status = Some(code),
            // `Eof` falls through (`_`): keep reading for the exit status.
            crate::ssh::ChannelEvent::Closed => break,
            _ => {}
        }
    }
    if status == Some(0) {
        Ok(())
    } else {
        let snippet = String::from_utf8_lossy(&output)
            .trim()
            .chars()
            .take(300)
            .collect::<String>();
        anyhow::bail!(
            "远程命令退出码 {:?}{}",
            status,
            if snippet.is_empty() {
                String::new()
            } else {
                format!("：{snippet}")
            }
        )
    }
}
