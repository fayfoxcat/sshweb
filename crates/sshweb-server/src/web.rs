//! HTTP and WebSocket handlers for the sshweb web interface.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};

use crate::session::Session;
use crate::ServerState;

mod auth;
mod download;
mod embed;
mod keys;
mod ops;
pub mod protocol;
mod proxies;
pub(crate) mod ratelimit;
pub(crate) mod socket;
mod upgrade;

/// Query parameters for `/api/stats`: an optional target shell. When both
/// are supplied the payload describes that shell's server (remote SSH host or
/// the local machine); without them the local machine is reported.
#[derive(Deserialize)]
struct StatsQuery {
    session: Option<String>,
    sid: Option<u32>,
}

#[derive(Serialize)]
struct ErrorPayload {
    error: String,
    /// Present only for a host-key mismatch (已知坑 80): the two fingerprints,
    /// so the frontend can render a "该服务器主机密钥已变更" confirmation and
    /// offer to re-trust instead of showing a bare "Unknown server key".
    #[serde(rename = "hostKeyChanged", skip_serializing_if = "Option::is_none")]
    host_key_changed: Option<HostKeyChangedPayload>,
    /// Present when password authentication succeeded on a TOTP-enabled server
    /// and a 6-digit 2FA code must be supplied.
    #[serde(rename = "totpRequired", skip_serializing_if = "Option::is_none")]
    totp_required: Option<bool>,
}

/// The detail behind a host-key mismatch — mirrors
/// [`crate::ssh::HostKeyChanged`].
#[derive(Serialize)]
struct HostKeyChangedPayload {
    /// `user@host:port` the fingerprint is stored under.
    target: String,
    /// Fingerprint recorded on the first successful connection.
    expected: String,
    /// Fingerprint the server presented this time.
    actual: String,
}

/// Returns the web application server, routed with Axum.
///
/// The frontend is **embedded in the binary** (`embed::Assets`, the whole
/// `build/` directory) and served from memory — no `build/` directory needed
/// at runtime. Unknown non-API routes fall back to the SPA shell.
pub fn app() -> Router<Arc<ServerState>> {
    Router::new()
        .nest(
            "/api",
            backend().layer(axum::middleware::from_fn(same_origin_guard)),
        )
        .fallback(embed_handler)
        // The SPA entry HTML must never be cached: a stale index.html would
        // reference old hashed chunks, so users keep getting the previous
        // frontend after a rebuild. The hashed JS/CSS assets are immutable and
        // can be cached long-term; only the HTML is revalidated.
        .layer(axum::middleware::from_fn(no_cache_html))
}

/// Reject cross-origin requests on state-changing HTTP methods and WebSocket
/// upgrades (blocks CSWSH from same-site ports/subdomains and cross-site CSRF).
///
/// Browsers always send `Origin` on WebSocket upgrades and cross-origin
/// `POST`/`PUT`/`DELETE` requests. When `Origin` is present its host[:port]
/// must match `Host` (and require `https` when TLS is active). When
/// `Sec-Fetch-Site` is present it must be `same-origin` or `none`.
pub(crate) fn verify_same_origin(headers: &HeaderMap, secure: bool) -> Option<Response> {
    if let Some(fetch_site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    {
        if !fetch_site.eq_ignore_ascii_case("same-origin")
            && !fetch_site.eq_ignore_ascii_case("none")
        {
            return Some(error_response(
                StatusCode::FORBIDDEN,
                "拒绝跨站请求（Sec-Fetch-Site 不匹配）",
            ));
        }
    }

    let Some(origin_raw) = headers.get(axum::http::header::ORIGIN) else {
        return None;
    };
    let Ok(origin) = origin_raw.to_str().map(str::trim) else {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            "无效的 Origin 请求头",
        ));
    };
    let Some((scheme, rest)) = origin.split_once("://") else {
        return Some(error_response(StatusCode::FORBIDDEN, "拒绝跨源请求"));
    };
    if secure && !scheme.eq_ignore_ascii_case("https") {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            "拒绝非 HTTPS 跨源请求",
        ));
    }
    let origin_host = rest.split('/').next().unwrap_or("");
    let Some(host) = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
    else {
        return Some(error_response(StatusCode::FORBIDDEN, "缺少 Host 请求头"));
    };
    if !origin_host.eq_ignore_ascii_case(host) {
        return Some(error_response(StatusCode::FORBIDDEN, "拒绝跨源请求"));
    }
    None
}

async fn same_origin_guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let method = req.method();
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        if let Some(resp) = verify_same_origin(req.headers(), false) {
            return resp;
        }
    }
    next.run(req).await
}

/// Serve a non-API request from the embedded frontend assets, or forward
/// escaped root-relative requests (`/_next/...`, `/assets/...`, container APIs)
/// whose `Referer` came from an active `/api/proxy/{token}/` tab.
async fn embed_handler(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
) -> Response {
    let path = req.uri().path();
    let is_sshweb_static =
        path.starts_with("/_app/") || path.starts_with("/distro/") || path == "/favicon.svg";
    if !is_sshweb_static {
        if let Some(token) = ops::extract_proxy_token_from_referer(req.headers()) {
            if state.get_container_proxy(&token).is_some() {
                if req.method() != axum::http::Method::GET
                    && req.method() != axum::http::Method::HEAD
                {
                    if let Some(resp) = verify_same_origin(req.headers(), false) {
                        return resp;
                    }
                }
                let is_doc_nav = req.method() == axum::http::Method::GET
                    && (req
                        .headers()
                        .get("sec-fetch-dest")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.eq_ignore_ascii_case("document"))
                        || req
                            .headers()
                            .get(axum::http::header::ACCEPT)
                            .and_then(|v| v.to_str().ok())
                            .is_some_and(|v| v.contains("text/html")));
                if is_doc_nav {
                    let query = req
                        .uri()
                        .query()
                        .map(|q| format!("?{q}"))
                        .unwrap_or_default();
                    let target = format!("/api/proxy/{token}{path}{query}");
                    return axum::response::Redirect::temporary(&target).into_response();
                }
                return ops::proxy_container_from_referer(state, token, req).await;
            }
        }
    }
    embed::serve(path, req.headers())
}

/// Add `Cache-Control: no-cache` to HTML responses (the SPA shells and any
/// unhashed HTML), so the browser revalidates them and picks up new hashed
/// asset references after a frontend rebuild.
async fn no_cache_html(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut res = next.run(req).await;
    let is_html = res
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.contains("text/html"))
        .unwrap_or(false);
    if is_html {
        res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        );
    }
    res
}

/// Routes for the backend web API server.
fn backend() -> Router<Arc<ServerState>> {
    Router::new()
        .route("/auth/status", get(auth::get_auth_status))
        .route("/auth/login", axum::routing::post(auth::post_auth_login))
        .route(
            "/auth/password",
            axum::routing::post(auth::post_auth_change_password),
        )
        .route("/auth/logout", axum::routing::post(auth::post_auth_logout))
        .route("/config", get(auth::get_config).put(auth::put_config))
        .route("/config/import", axum::routing::post(auth::import_config))
        .route(
            "/config/export-file",
            axum::routing::post(ops::post_export_config),
        )
        .route(
            "/config/import-file",
            axum::routing::post(ops::post_import_backup)
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/totp/setup", get(ops::get_totp_setup))
        .route("/totp/enable", axum::routing::post(ops::post_totp_enable))
        .route("/totp/disable", axum::routing::post(ops::post_totp_disable))
        .route("/audit", get(ops::get_audit))
        .route("/sessions", get(ops::get_sessions))
        .route(
            "/sessions/auth/{id}",
            axum::routing::delete(ops::delete_auth_session),
        )
        .route(
            "/sessions/term/{name}",
            axum::routing::delete(ops::delete_term_session),
        )
        .route("/ops/batch-exec", axum::routing::post(ops::post_batch_exec))
        .route(
            "/ops/health-check",
            axum::routing::post(ops::post_health_check),
        )
        .route("/ops/host-detail", get(ops::get_host_detail))
        .route("/ops/disk-detail", get(ops::get_disk_detail))
        .route("/ops/host-services", get(ops::get_host_services))
        .route(
            "/ops/host-services/action",
            axum::routing::post(ops::post_host_service_action),
        )
        .route("/ops/host-services/logs", get(ops::get_host_service_logs))
        .route("/ops/host-containers", get(ops::get_host_containers))
        .route("/ops/host-connections", get(ops::get_host_connections))
        .route(
            "/ops/host-containers/action",
            axum::routing::post(ops::post_host_container_action),
        )
        .route(
            "/ops/host-containers/logs",
            get(ops::get_host_container_logs),
        )
        .route(
            "/ops/host-containers/inspect",
            get(ops::get_host_container_inspect),
        )
        .route(
            "/ops/host-containers/recreate",
            axum::routing::post(ops::post_host_container_recreate),
        )
        .route(
            "/ops/sftp-extract",
            axum::routing::post(ops::post_sftp_extract),
        )
        .route(
            "/ops/container-proxy",
            axum::routing::post(ops::post_container_proxy),
        )
        .route(
            "/proxy/{token}",
            axum::routing::any(ops::proxy_container_root),
        )
        .route(
            "/proxy/{token}/",
            axum::routing::any(ops::proxy_container_root),
        )
        .route(
            "/proxy/{token}/{*rest}",
            axum::routing::any(ops::proxy_container_path),
        )
        .route(
            "/forwards",
            get(ops::list_forwards).post(ops::create_forward),
        )
        .route("/forwards/{id}", axum::routing::delete(ops::delete_forward))
        .route("/keys", get(keys::list_keys).post(keys::create_key))
        .route("/keys/install", axum::routing::post(keys::install_key))
        .route(
            "/keys/{id}",
            axum::routing::delete(keys::delete_key).put(keys::rename_key),
        )
        .route(
            "/test-connection",
            axum::routing::post(keys::test_connection),
        )
        .route(
            "/host-keys/forget",
            axum::routing::post(keys::forget_host_key),
        )
        .route(
            "/proxies",
            get(proxies::list_proxies).post(proxies::start_proxy),
        )
        .route(
            // DELETE 必须挂在这一条静态路径上:参数路由 `/proxies/{server_key}`
            // 兜不住同段的静态路径,只会回 405(已知坑 86)。
            "/proxies/local",
            axum::routing::post(proxies::start_local_proxy).delete(proxies::stop_local_proxy),
        )
        .route(
            "/proxies/{server_key}",
            axum::routing::delete(proxies::stop_proxy),
        )
        .route("/s/{name}", any(socket::get_session_ws))
        .route(
            "/s/{name}/sftp/{sid}/download",
            get(download::get_sftp_download),
        )
        .route(
            "/s/{name}/sftp/{sid}/archive",
            get(download::get_sftp_archive),
        )
        .route("/stats", get(get_stats))
        .route("/system", get(get_system))
        .route(
            "/system/upgrade",
            get(upgrade::get_upgrade_info)
                .post(upgrade::post_upgrade)
                // Raw binary uploads exceed axum's 2 MiB default body cap;
                // `post_upgrade` enforces `MAX_UPGRADE_BYTES` (32 MiB) while
                // streaming and returns a structured 413 JSON error.
                .layer(axum::extract::DefaultBodyLimit::disable()),
        )
        .route("/system/upgrade/check", get(upgrade::get_upgrade_check))
        .route(
            "/system/upgrade/online",
            axum::routing::post(upgrade::post_upgrade_online),
        )
}

fn error_response(status: StatusCode, error: impl Into<String>) -> Response {
    error_response_detail(status, error.into(), None)
}

/// Error response that also carries a host-key mismatch, so the frontend can
/// show both fingerprints and offer to re-trust (已知坑 80). The plain-text
/// `error` field stays populated, so a client that only reads that (or a log
/// line) still gets the full human-readable explanation.
pub(crate) fn error_response_host_key(
    status: StatusCode,
    error: impl Into<String>,
    mismatch: &crate::ssh::HostKeyChanged,
) -> Response {
    error_response_detail(
        status,
        error.into(),
        Some(HostKeyChangedPayload {
            target: mismatch.target.clone(),
            expected: mismatch.expected.clone(),
            actual: mismatch.actual.clone(),
        }),
    )
}

fn error_response_detail(
    status: StatusCode,
    error: String,
    host_key_changed: Option<HostKeyChangedPayload>,
) -> Response {
    (
        status,
        Json(ErrorPayload {
            error,
            host_key_changed,
            totp_required: None,
        }),
    )
        .into_response()
}

pub(crate) fn error_response_totp_required() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorPayload {
            error: "请输入二次验证（TOTP）动态口令".to_string(),
            host_key_changed: None,
            totp_required: Some(true),
        }),
    )
        .into_response()
}

fn unauthorized() -> Response {
    error_response(StatusCode::UNAUTHORIZED, "需要登录")
}

/// Turn a configuration-store error into the right HTTP response.
///
/// Every configuration/key endpoint used to answer 401 「需要登录」 for *any*
/// error, so a full disk or a permission failure looked like an expired login:
/// the frontend bounced the user to the login page while the settings were
/// never written. The status now follows the error class (see
/// [`crate::config::error_kind`]) and the original text is preserved for the
/// 500 case, where it is the only clue the operator gets.
pub(crate) fn config_error_response(err: anyhow::Error) -> Response {
    let kind = crate::config::error_kind(&err);
    match kind {
        crate::config::ErrorKind::Unauthorized => unauthorized(),
        crate::config::ErrorKind::NotFound => {
            error_response(StatusCode::NOT_FOUND, err.to_string())
        }
        crate::config::ErrorKind::Internal => {
            tracing::warn!(?err, "config operation failed");
            error_response(kind.status(), err.to_string())
        }
    }
}

/// Require a valid authentication cookie for the request to proceed. A session
/// that logged in with the setup key and is still pending a forced password
/// change is also rejected here, so pending sessions can only reach the status
/// / change-password / logout endpoints.
pub(crate) fn require_auth(state: &ServerState, headers: &HeaderMap) -> Option<Response> {
    require_auth_inner(state, headers, true)
}

/// Like [`require_auth`], but allows sessions that are still pending a forced
/// password change (used by the change-password and logout endpoints).
pub(crate) fn require_auth_any(state: &ServerState, headers: &HeaderMap) -> Option<Response> {
    require_auth_inner(state, headers, false)
}

fn require_auth_inner(
    state: &ServerState,
    headers: &HeaderMap,
    reject_pending: bool,
) -> Option<Response> {
    let config = state.config();
    let cookie = auth::cookie_header(headers);
    if !config.is_authenticated(cookie) {
        return Some(unauthorized());
    }
    if reject_pending && config.is_pending_change_session(cookie) {
        return Some(error_response(
            StatusCode::FORBIDDEN,
            "首次登录需先设置访问密码",
        ));
    }
    None
}

/// Look up an active session by name, mapping an unknown name to the standard
/// 404 response.
fn find_session(state: &ServerState, name: &str) -> Result<Arc<Session>, Response> {
    state
        .get(name)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "session not found").into_response())
}

/// Require authentication and look up a session by name, returning the error
/// response to send when either step fails.
pub(crate) fn auth_session(
    state: &ServerState,
    headers: &HeaderMap,
    name: &str,
) -> Result<Arc<Session>, Response> {
    if let Some(resp) = require_auth(state, headers) {
        return Err(resp);
    }
    find_session(state, name)
}

/// Handler for the system statistics endpoint.
///
/// With `?session=<name>&sid=<n>` the values describe the server backing that
/// terminal: the remote SSH host for remote shells (sampled over the existing
/// connection), or the machine running sshweb-server for local shells. Without
/// the parameters the local machine is reported.
///
/// Sampling the local machine reads `/proc/stat`, `/proc/net/dev` and
/// `/proc/meminfo`, so it runs on the blocking pool: the frontend polls this
/// endpoint once per second and those reads must never occupy a runtime worker.
async fn get_stats(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<StatsQuery>,
    headers: HeaderMap,
) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    if let (Some(name), Some(id)) = (query.session.as_deref(), query.sid) {
        if let Some(session) = state.get(name) {
            match session.shell_stats(sshweb_core::Sid(id)) {
                crate::session::ShellStats::Remote(stats) => return Json(stats).into_response(),
                crate::session::ShellStats::Machine => {
                    // Local shell: report this machine below.
                }
                crate::session::ShellStats::Unknown => {
                    return error_response(StatusCode::NOT_FOUND, "终端不存在");
                }
            }
        }
    }
    // The tracker lives in `ServerState`, which is behind `Arc`: moving the
    // `Arc` into the blocking task keeps the borrow `'static` (the sample
    // sequence itself is serialized by the tracker's own lock).
    let owner = Arc::clone(&state);
    let sample = match tokio::task::spawn_blocking(move || owner.stats().sample()).await {
        Ok(sample) => sample,
        Err(err) => {
            // Only reachable if the sampling task panicked or the runtime is
            // shutting down; falling back to an inline sample here would block
            // the very worker this endpoint is keeping free.
            tracing::warn!(?err, "stats sampling task failed");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "无法读取本机系统状态");
        }
    };
    Json(crate::stats::HostStats {
        cpu: sample.cpu,
        memory: sample.memory,
        disk: sample.disk,
        gpu: sample.gpu,
        load: sample.load,
        up: sample.up,
        down: sample.down,
        time: sample.time,
    })
    .into_response()
}

/// `GET /api/system` — architecture + distribution of **this** machine (the one
/// running sshweb-server), for the 「本机」 row of the server list.
///
/// The list shows a distro logo and an arch label for every row; the remote
/// ones get theirs from the probe on their own connection, and this endpoint is
/// how the local row gets the same decoration (坑 109). Cheap: two file reads,
/// no process spawns — but still file reads, so they run on the blocking pool
/// (`probe_local`'s own docs say it must be called from a blocking context).
async fn get_system(State(state): State<Arc<ServerState>>, headers: HeaderMap) -> Response {
    if let Some(resp) = require_auth(&state, &headers) {
        return resp;
    }
    match tokio::task::spawn_blocking(crate::sysinfo::probe_local).await {
        Ok(info) => Json(info).into_response(),
        Err(err) => {
            tracing::warn!(?err, "local system probe failed");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "无法读取本机系统信息")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use super::{app, ServerState};
    use crate::ServerOptions;

    /// 路由表契约(已知坑 86):同一段上**静态路径优先于参数路径**,所以
    /// `/proxies/local` 与 `/proxies/{server_key}` 必须各自挂全自己的方法。
    /// 只挂 POST 时,`DELETE /api/proxies/local` 会得到 405(`allow: POST`)而
    /// 不回落——前端把它读成「服务端返回了无效响应」,本机代理就关不掉了。
    ///
    /// 未带 cookie,因此这三条为真的断言都是 401(鉴权闸门先响):拿到 405
    /// 就说明路由根本没挂上。
    #[tokio::test]
    async fn proxy_stop_routes_reach_their_handlers() {
        let dir = std::env::temp_dir().join(format!("sshweb-routes-{}", std::process::id()));
        let options = ServerOptions {
            config_path: Some(dir.join("config.enc")),
            ..Default::default()
        };
        let router = app().with_state(Arc::new(ServerState::new(options).unwrap()));

        for (method, path) in [
            ("DELETE", "/api/proxies/local"),
            ("POST", "/api/proxies/local"),
            ("DELETE", "/api/proxies/nobody%40host%3A22"),
            ("GET", "/api/system/upgrade"),
            ("POST", "/api/system/upgrade"),
            ("GET", "/api/system/upgrade/check"),
            ("POST", "/api/system/upgrade/online"),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(path)
                        // `Json` 提取器先于 handler 校验请求体:空体 + 无
                        // content-type 会得到 415,而不是我们想看的 401。
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .body(Body::from("{}"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} 应进入 handler(401),拿到 405 说明方法没挂在这个路径上"
            );
        }
    }

    #[tokio::test]
    async fn cross_origin_mutations_and_ws_are_rejected() {
        let dir = std::env::temp_dir().join(format!("sshweb-origin-{}", std::process::id()));
        let options = ServerOptions {
            config_path: Some(dir.join("config.enc")),
            ..Default::default()
        };
        let router = app().with_state(Arc::new(ServerState::new(options).unwrap()));

        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/logout")
                    .header("host", "127.0.0.1:2223")
                    .header("origin", "http://127.0.0.1:3000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);

        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/auth/logout")
                    .header("host", "127.0.0.1:2223")
                    .header("origin", "http://127.0.0.1:2223")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn upgrade_route_accepts_bodies_past_default_2mib_cap_and_rejects_oversized() {
        let dir = std::env::temp_dir().join(format!("sshweb-upgrade-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let options = ServerOptions {
            config_path: Some(dir.join("config.enc")),
            ..Default::default()
        };
        let state = Arc::new(ServerState::new(options).unwrap());
        let setup_key = state.config().setup_key().unwrap();
        let token = state.config().login(&setup_key).unwrap();
        let cookie_header = format!("sshweb_auth={token}");
        state
            .config()
            .change_password(Some(&cookie_header), &setup_key, "newpass123", "newpass123")
            .unwrap();
        let router = app().with_state(state);

        // > 2 MiB body (axum's default limit) must still reach the handler and
        // fail ELF validation with 400 rather than axum's 413 default cap.
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/system/upgrade")
                    .header("cookie", &cookie_header)
                    .header("content-type", "application/octet-stream")
                    .body(Body::from(vec![0u8; 3 * 1024 * 1024]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Oversized Content-Length fast-fails with 413.
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/system/upgrade")
                    .header("cookie", &cookie_header)
                    .header("content-type", "application/octet-stream")
                    .header(
                        "content-length",
                        (crate::upgrade::MAX_UPGRADE_BYTES + 1).to_string(),
                    )
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
