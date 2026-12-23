use std::{future::Future, sync::Arc};

use anyhow::Result;
use axum::extract::connect_info::Connected;
use axum::http::header;
use axum::http::Request;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::serve::{IncomingStream, Listener};
use tower_http::trace::TraceLayer;

use crate::tls::PeerInfo;
use crate::{web, ServerState};

/// Bind and listen from the application, with a state and termination signal.
///
/// The listener must expose `SocketAddr` (plain `TapIo<TcpListener, _>` or the
/// TLS-wrapped `TlsListener`) so `ConnectInfo<SocketAddr>` — the client peer
/// address used by the auth rate limiter — is available to handlers.
pub(crate) async fn start_server<L>(
    state: Arc<ServerState>,
    listener: L,
    signal: impl Future<Output = ()> + Send + 'static,
) -> Result<()>
where
    L: Listener<Addr = std::net::SocketAddr> + Send + 'static,
    for<'a> PeerInfo: Connected<IncomingStream<'a, L>>,
{
    let secure = state.config().secure_cookies();
    let svc = web::app()
        .with_state(state.clone())
        .layer(middleware::from_fn(move |req, next| {
            security_headers(req, next, secure)
        }))
        .layer(TraceLayer::new_for_http());

    axum::serve(
        listener,
        svc.into_make_service_with_connect_info::<PeerInfo>(),
    )
    .with_graceful_shutdown(signal)
    .await?;

    Ok(())
}

/// Attach baseline HTTP security headers to every response, plus HSTS when
/// serving over HTTPS.
///
/// Container reverse-proxy responses (`/api/proxy/...`) use
/// `Referrer-Policy: same-origin` (instead of `no-referrer`) and
/// `X-Frame-Options: SAMEORIGIN` so root-relative sub-requests and redirects
/// emitted by proxied apps still carry a same-origin `Referer` for fallback
/// routing, while all sshweb routes keep `no-referrer` and `DENY`.
async fn security_headers(req: Request<axum::body::Body>, next: Next, secure: bool) -> Response {
    let is_container_proxy = req.uri().path().starts_with("/api/proxy/");
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static(if is_container_proxy {
            "SAMEORIGIN"
        } else {
            "DENY"
        }),
    );
    headers.insert(
        header::REFERRER_POLICY,
        header::HeaderValue::from_static(if is_container_proxy {
            "same-origin"
        } else {
            "no-referrer"
        }),
    );
    if secure {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            header::HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        );
    }
    res
}
