//! Authentication and encrypted-config handlers.

use std::sync::Arc;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::header;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::{
    config_error_response, error_response, error_response_totp_required, require_auth_any,
};
use crate::tls::PeerInfo;
use crate::ServerState;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuthStatus {
    setup: bool,
    authenticated: bool,
    /// Whether TOTP 2FA is currently known to be enabled (when the store is
    /// already unlocked in memory).
    totp_required: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PasswordPayload {
    password: String,
    #[serde(default)]
    confirmation: String,
    /// Current password, only used by the change-password endpoint.
    #[serde(default)]
    old_password: String,
    /// Optional 6-digit TOTP code when 2FA is enabled.
    #[serde(default)]
    totp_code: String,
}

pub(crate) fn cookie_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
}

/// Build the auth cookie. `Secure` is only set when serving over HTTPS, so the
/// cookie keeps working on plain HTTP while still being protected from
/// sniffing on a TLS deployment.
fn auth_cookie(token: &str, secure: bool) -> String {
    format!(
        "{}={token}; Path=/; HttpOnly; SameSite=Lax; {}Max-Age=2592000",
        crate::config::cookie_name(),
        if secure { "Secure; " } else { "" },
    )
}

fn cleared_auth_cookie(secure: bool) -> String {
    format!(
        "{}=; Path=/; HttpOnly; SameSite=Lax; {}Max-Age=0",
        crate::config::cookie_name(),
        if secure { "Secure; " } else { "" },
    )
}

pub(crate) async fn get_auth_status(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Json<AuthStatus> {
    let config = state.config();
    Json(AuthStatus {
        setup: config.is_setup(),
        authenticated: config.is_authenticated(cookie_header(&headers)),
        totp_required: config.totp_enabled(),
    })
}

/// Login with the configured access password (and optional 6-digit TOTP code).
///
/// Per-source-IP attempts are rate limited (安全审查 M1). The budget is
/// claimed **atomically, once per request** (`RateLimiter::try_acquire`): the
/// old "check, then record the failure later" split let a concurrent burst all
/// pass the check. A wrong password therefore needs no second recording, and a
/// successful login hands the budget back.
pub(crate) async fn post_auth_login(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<PasswordPayload>,
) -> Response {
    let ip = addr.0.ip();
    let ip_str = ip.to_string();
    if !state.auth_limiter().try_acquire(ip) {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试");
    }
    let config = state.config();
    let password = payload.password;
    let totp_code = payload.totp_code;
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let attempt = {
        let config = Arc::clone(&config);
        let ip_for_meta = ip_str.clone();
        tokio::task::spawn_blocking(move || {
            config.login_with_meta(&password, Some(&totp_code), ip_for_meta, ua)
        })
        .await
    };
    match attempt {
        Ok(Ok(token)) => {
            state.auth_limiter().clear(ip);
            state
                .audit()
                .record(&ip_str, "auth.login", "web", "登录成功", true);
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header(
                    header::SET_COOKIE,
                    auth_cookie(&token, config.secure_cookies()),
                )
                .body(Body::empty())
                .expect("valid auth response")
        }
        Ok(Err(err)) if err.to_string() == "TOTP_REQUIRED" => {
            // Password was valid — give back the rate-limit slot and ask the
            // browser to prompt for the 6-digit TOTP code.
            state.auth_limiter().clear(ip);
            error_response_totp_required()
        }
        Ok(Err(err)) => {
            state
                .audit()
                .record(&ip_str, "auth.login", "web", err.to_string(), false);
            error_response(StatusCode::UNAUTHORIZED, err.to_string())
        }
        Err(err) => {
            tracing::error!(?err, "login task failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "登录失败，请稍后重试")
        }
    }
}

/// Set the initial access password (on a fresh install without a password yet)
/// or change the existing access password (requires an authenticated session
/// and the current password).
pub(crate) async fn post_auth_change_password(
    ConnectInfo(addr): ConnectInfo<PeerInfo>,
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(payload): Json<PasswordPayload>,
) -> Response {
    let ip = addr.0.ip();
    let ip_str = ip.to_string();
    let config = state.config();

    if !config.is_setup() {
        if !state.auth_limiter().try_acquire(ip) {
            return error_response(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试");
        }
        let ua = headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let attempt = {
            let config = Arc::clone(&config);
            let ip_for_meta = ip_str.clone();
            tokio::task::spawn_blocking(move || {
                config.setup_initial_password(
                    &payload.password,
                    &payload.confirmation,
                    ip_for_meta,
                    ua,
                )
            })
            .await
        };
        return match attempt {
            Ok(Ok(token)) => {
                state.auth_limiter().clear(ip);
                state
                    .audit()
                    .record(&ip_str, "auth.setup", "web", "首次设置访问密码成功", true);
                Response::builder()
                    .status(StatusCode::NO_CONTENT)
                    .header(
                        header::SET_COOKIE,
                        auth_cookie(&token, config.secure_cookies()),
                    )
                    .body(Body::empty())
                    .expect("valid auth response")
            }
            Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
            Err(err) => {
                tracing::error!(?err, "initial setup-password task failed");
                error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "设置密码失败，请稍后重试",
                )
            }
        };
    }

    // Authenticate **before** claiming an attempt slot: an expired cookie is
    // not a password guess and must not burn the legitimate user's budget.
    if let Some(resp) = require_auth_any(&state, &headers) {
        return resp;
    }
    if !state.auth_limiter().try_acquire(ip) {
        return error_response(StatusCode::TOO_MANY_REQUESTS, "尝试次数过多，请稍后再试");
    }
    let cookie = cookie_header(&headers).map(str::to_owned);
    // Same reason as the login path: the new password's Argon2 derivation (and
    // the old one's verification) is synchronous CPU work.
    let attempt = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || {
            config.change_password(
                cookie.as_deref(),
                &payload.old_password,
                &payload.password,
                &payload.confirmation,
            )
        })
        .await
    };
    match attempt {
        Ok(Ok(())) => {
            state.auth_limiter().clear(ip);
            state
                .audit()
                .record(ip_str, "auth.password", "web", "修改访问密码成功", true);
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(Err(err)) => error_response(StatusCode::BAD_REQUEST, err.to_string()),
        Err(err) => {
            tracing::error!(?err, "change-password task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "修改密码失败，请稍后重试",
            )
        }
    }
}

pub(crate) async fn post_auth_logout(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    let secure = state.config().secure_cookies();
    state.config().logout(cookie_header(&headers));
    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(header::SET_COOKIE, cleared_auth_cookie(secure))
        .body(Body::empty())
        .expect("valid logout response")
}

pub(crate) async fn get_config(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
) -> Response {
    match state.config().settings(cookie_header(&headers)) {
        Ok(settings) => Json(crate::config::PublicSettings::from(&settings)).into_response(),
        Err(err) => config_error_response(err),
    }
}

/// `PUT /api/config` — the browser's settings save.
///
/// The merge itself is cheap, but the store writes the encrypted file before
/// returning, so the whole call runs on the blocking pool (a slow disk must not
/// stall the runtime). A write failure is reported as 500 with its own text —
/// answering 401 would send the frontend to the login page while the settings
/// were never saved.
pub(crate) async fn put_config(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(settings): Json<crate::config::SaveSettingsRequest>,
) -> Response {
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let result = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || config.save_settings(cookie.as_deref(), settings)).await
    };
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(err)) => config_error_response(err),
        Err(err) => {
            tracing::warn!(?err, "save-settings task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "保存配置失败，请稍后重试",
            )
        }
    }
}

pub(crate) async fn import_config(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Json(settings): Json<crate::config::ServerSettings>,
) -> Response {
    let cookie = cookie_header(&headers).map(str::to_owned);
    let config = state.config();
    let result = {
        let config = Arc::clone(&config);
        tokio::task::spawn_blocking(move || config.import_settings(cookie.as_deref(), settings))
            .await
    };
    match result {
        Ok(Ok(settings)) => Json(crate::config::PublicSettings::from(&settings)).into_response(),
        Ok(Err(err)) => config_error_response(err),
        Err(err) => {
            tracing::warn!(?err, "import-config task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "导入配置失败，请稍后重试",
            )
        }
    }
}
