//! Reverse HTTP proxy for local and remote container/service/process ports.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};

use super::super::{error_response, require_auth};
use crate::web::protocol::ServerConfig;
use crate::ServerState;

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
    // the proxied container's own login cookies still work, advertise `gzip`
    // (never `br`/`zstd`) because some pre-compressed upstreams reject
    // `Accept-Encoding: identity` with "gzip is not supported by this browser"
    // while our response path already decodes gzip via `flate2::GzDecoder`,
    // and align Origin / Referer with the upstream Host so CSRF checks pass.
    let client_accepts_gzip = req_headers
        .get(axum::http::header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("gzip"))
        .unwrap_or(false);
    let upstream_host_port = format_host_port(&target.host, target.port);
    let mut raw_req = Vec::with_capacity(256 + body_bytes.len());
    raw_req.extend_from_slice(
        format!(
            "{method} {upstream_path} HTTP/1.1\r\nHost: {upstream_host_port}\r\nAccept-Encoding: \
             gzip\r\nConnection: close\r\n",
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
                | "cross-origin-opener-policy"
                | "cross-origin-embedder-policy"
                | "cross-origin-resource-policy"
                | "strict-transport-security"
                | "link"
        ) {
            continue;
        }
        if key == "set-cookie" {
            kept_headers.push((
                "set-cookie".to_string(),
                rewrite_set_cookie(val, &prefix, state.config().secure_cookies()),
            ));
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
        if should_rewrite || !client_accepts_gzip {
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
/// Over plain HTTP (`!secure`), also strip `Secure` and downgrade
/// `SameSite=None` to `SameSite=Lax` so browsers do not silently drop the
/// upstream's session cookie (which causes auth redirect/refresh loops).
fn rewrite_set_cookie(val: &str, prefix: &str, secure: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    for raw in val.split(';') {
        let s = raw.trim();
        if s.is_empty() {
            continue;
        }
        let lower = s.to_ascii_lowercase();
        if lower.starts_with("domain=") || lower.starts_with("path=") {
            continue;
        }
        if !secure && lower == "secure" {
            continue;
        }
        if !secure && lower == "samesite=none" {
            parts.push("SameSite=Lax".to_string());
            continue;
        }
        parts.push(s.to_string());
    }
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
    // Rewrite read-only `location.pathname` checks inside inline `<script>`
    // blocks as well, so SPA bootstrappers do not see `/api/proxy/{token}/`
    // and loop on `location.replace('/')`.
    let out = if out.contains("location.pathname") {
        rewrite_js_location_pathname(&out)
    } else {
        out
    };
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
        if start >= 7 && &src[start - 7..start] == "window." {
            start -= 7;
        } else if start >= 9 && &src[start - 9..start] == "document." {
            start -= 9;
        } else if start >= 5 && &src[start - 5..start] == "self." {
            start -= 5;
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

#[cfg(test)]
mod tests {
    use axum::http::header;

    use super::*;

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

        assert_eq!(
            rewrite_set_cookie(
                "sid=abc; Path=/; Domain=example.com; HttpOnly; Secure; SameSite=None",
                "/api/proxy/tok",
                false
            ),
            "sid=abc; HttpOnly; SameSite=Lax; Path=/api/proxy/tok/"
        );
        assert_eq!(
            rewrite_set_cookie("sid=abc; Secure; SameSite=None", "/api/proxy/tok", true),
            "sid=abc; Secure; SameSite=None; Path=/api/proxy/tok/"
        );
        let inline_html = b"<head></head><script>if(document.location.pathname!=='/'){}</script>";
        let rw_inline =
            String::from_utf8(rewrite_proxy_html(inline_html, "/api/proxy/tok/")).unwrap();
        assert!(rw_inline.contains("(window.__spPath?window.__spPath():location.pathname)!=='/'"));
    }
}
