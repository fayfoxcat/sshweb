//! Embedded frontend assets (the SvelteKit `build/` directory).
//!
//! The whole SPA is compiled into the `sshweb` binary at build time and served
//! from memory — no `build/` directory is needed at runtime. Precompressed
//! `.gz` / `.br` variants (produced by the adapter's gzip/brotli prerender)
//! are served when the client advertises the matching encoding.

use std::borrow::Cow;
use std::io::Read as _;

use axum::body::Body;
use axum::http::header;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use flate2::read::GzDecoder;
use rust_embed::RustEmbed;

/// The embedded `build/` directory (frontend static output). Path is relative
/// to this crate's manifest dir (`crates/sshweb-server`), so `../../build` is
/// the repo-root frontend build output.
#[derive(RustEmbed)]
#[folder = "../../build/"]
struct Assets;

/// SPA fallback shell: unknown routes (no leading dot / not a hashed asset)
/// serve `index.html` so client-side routing works.
const SPA_SHELL: &str = "index.html";

/// Cache policy for content-addressed assets: the name of a hashed chunk
/// changes with its content, so no revalidation is ever needed.
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";

/// Cache policy for unhashed files that must be revalidated before reuse.
///
/// `_app/version.json` is the deployment probe the page fetches to decide
/// whether a newer frontend has been deployed (已知坑 92 compares the build id
/// from this file). It is **not** content-addressed, so without an explicit
/// directive a browser is free to apply heuristic freshness and keep serving
/// the old id — the app would then never notice a deploy.
const NO_CACHE: &str = "no-cache";

/// The MIME type of a path (subset that covers the build output).
fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "application/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "json" | "map" => "application/json",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

/// Whether a path names a JSON document.
fn is_json(path: &str) -> bool {
    path.rsplit('.').next() == Some("json")
}

/// Whether a path looks like a real file request (has a file extension)
/// rather than a client-side route. Such paths get a 404 when missing instead
/// of the SPA shell, so a stale hashed chunk never renders as HTML.
fn looks_like_file(path: &str) -> bool {
    match path.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.contains('.'),
        _ => false,
    }
}

/// The `Cache-Control` value for an asset path.
///
/// Three cases:
///
/// * **Content-addressed** outputs are cached forever: SvelteKit's hashed
///   bundle (`_app/immutable/…`, the name is derived from the content) and the
///   distro logos shipped under `distro/` (they change only together with the
///   binary).
/// * **Unhashed JSON** (`_app/version.json`, the deployment probe) is
///   `no-cache`: the browser may keep a copy but must revalidate it, otherwise
///   heuristic freshness hides a new deploy (已知坑 92).
/// * Everything else (`index.html`, `favicon.svg`) is left to the
///   `no_cache_html` middleware in `web.rs`, which revalidates the shell so a
///   rebuild is picked up (已知坑 54).
fn cache_control(path: &str) -> Option<&'static str> {
    let path = path.trim_start_matches('/');
    let hashed = path.starts_with("_app/immutable/") || path.starts_with("distro/");
    if hashed {
        return Some(IMMUTABLE_CACHE);
    }
    is_json(path).then_some(NO_CACHE)
}

/// The headers of one asset response.
///
/// `path` is the path the response is **actually** built from (the SPA shell
/// for a fallback, never the requested client route), and `encoding` is the
/// negotiated precompressed variant, if any.
///
/// `Vary: Accept-Encoding` is emitted unconditionally: the response depends on
/// `Accept-Encoding`, so without it a shared cache can store the brotli variant
/// and hand it to a client that cannot decode it.
fn headers_for(path: &str, encoding: Option<&str>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(path)),
    );
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    if let Some(encoding) = encoding {
        if let Ok(value) = HeaderValue::from_str(encoding) {
            headers.insert(header::CONTENT_ENCODING, value);
        }
        // `Content-Length` is derived by axum from the body.
    }
    if let Some(policy) = cache_control(path) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(policy));
    }
    headers
}

/// Wrap asset bytes as a response body **without copying them**.
///
/// rust-embed hands out `Cow::Borrowed` slices that point straight into the
/// binary, which `Bytes::from_static` can wrap as-is; only an owned variant
/// (a decompressed embed in a `debug-embed` build) needs its allocation
/// adopted. The previous `data.as_ref().to_vec()` copied every embedded asset
/// once per request.
fn body_bytes(data: Cow<'static, [u8]>) -> Bytes {
    match data {
        Cow::Borrowed(slice) => Bytes::from_static(slice),
        Cow::Owned(vec) => Bytes::from(vec),
    }
}

/// Decompress a gzip-encoded embedded asset on the fly for clients that do not
/// advertise `Accept-Encoding: gzip` (e.g. plain `curl`). All modern browsers
/// accept `gzip` and hit the zero-copy `Cow::Borrowed` path instead.
fn gunzip(compressed: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = GzDecoder::new(compressed);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).ok()?;
    Some(out)
}

/// Look up an embedded asset by logical `path`, negotiating precompressed
/// variants and falling back to on-the-fly gunzip when only `{path}.gz` is
/// embedded (our build prunes plain + `.br` duplicates to save ~3 MB in the
/// shipped binary).
fn load_asset(
    path: &str,
    accept_encoding: &str,
) -> Option<(Cow<'static, [u8]>, Option<&'static str>)> {
    let accepts_br = accept_encoding.contains("br");
    let accepts_gzip = accept_encoding.contains("gzip");

    if accepts_br {
        if let Some(f) = Assets::get(&format!("{path}.br")) {
            return Some((f.data, Some("br")));
        }
    }
    if let Some(gz) = Assets::get(&format!("{path}.gz")) {
        if accepts_gzip {
            return Some((gz.data, Some("gzip")));
        }
        if let Some(plain) = Assets::get(path) {
            return Some((plain.data, None));
        }
        return gunzip(&gz.data).map(|plain| (Cow::Owned(plain), None));
    }
    Assets::get(path).map(|f| (f.data, None))
}

/// Serve a request from the embedded assets, falling back to the SPA shell.
pub(crate) fn serve(path: &str, headers: &HeaderMap) -> Response {
    let path = path.trim_start_matches('/');

    let accept_encoding = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // `is_shell` marks the SPA fallback: it is always served as HTML.
    let (data, encoding, is_shell) = match load_asset(path, accept_encoding) {
        Some((d, enc)) => (d, enc, false),
        None if looks_like_file(path) => {
            // A missing real file (e.g. a stale hashed chunk from an old cached
            // index.html) is a hard 404, never the HTML shell.
            return StatusCode::NOT_FOUND.into_response();
        }
        None => {
            // SPA fallback: any non-file route serves the app shell.
            let Some((d, enc)) = load_asset(SPA_SHELL, accept_encoding) else {
                return StatusCode::NOT_FOUND.into_response();
            };
            (d, enc, true)
        }
    };

    // The SPA shell is always HTML — the requested path (e.g. `/` or a client
    // route) must not leak its own content type, or the browser would download
    // the page or parse it as JS.
    let effective_path = if is_shell { SPA_SHELL } else { path };
    let Ok(mut response) = Response::builder()
        .status(StatusCode::OK)
        .body(Body::from(body_bytes(data)))
    else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    *response.headers_mut() = headers_for(effective_path, encoding);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 已知坑 54: the fallback must be HTML (otherwise the browser downloads
    /// the page or parses it as JS), and a missing real file must 404 instead
    /// of rendering the shell.
    #[test]
    fn spa_shell_is_html_and_missing_files_are_not_shells() {
        assert_eq!(content_type(SPA_SHELL), "text/html; charset=utf-8");
        assert!(looks_like_file("_app/immutable/entry/start.abc.js"));
        assert!(looks_like_file("favicon.svg"));
        // Client routes have no extension: they get the shell.
        assert!(!looks_like_file("servers"));
        assert!(!looks_like_file(""));
    }

    /// Hashed assets may be cached forever; the shell and the other unhashed
    /// names must not (the middleware in `web.rs` revalidates HTML).
    #[test]
    fn only_content_addressed_assets_are_cached_forever() {
        assert_eq!(
            cache_control("_app/immutable/entry/start.abc.js"),
            Some(IMMUTABLE_CACHE)
        );
        assert_eq!(
            cache_control("/_app/immutable/chunks/x.css"),
            Some(IMMUTABLE_CACHE)
        );
        assert_eq!(cache_control("/distro/debian.svg"), Some(IMMUTABLE_CACHE));
        assert_eq!(cache_control(SPA_SHELL), None);
        assert_eq!(cache_control("favicon.svg"), None);
        assert_eq!(cache_control(""), None);
    }

    /// `/_app/version.json` is the deployment probe (已知坑 92): it must be
    /// served as JSON — `application/octet-stream` made the browser treat it as
    /// a download — and it must be revalidated, otherwise heuristic freshness
    /// keeps an old build id and a deploy goes unnoticed.
    #[test]
    fn version_json_is_typed_and_never_cached() {
        assert_eq!(content_type("_app/version.json"), "application/json");
        assert_eq!(cache_control("_app/version.json"), Some(NO_CACHE));
        assert_eq!(cache_control("/_app/version.json"), Some(NO_CACHE));

        // The headers actually sent for the probe.
        let headers = headers_for("_app/version.json", None);
        assert_eq!(
            headers.get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), NO_CACHE);
        // Precompressed variants vary on the encoding, as for every asset.
        assert_eq!(headers.get(header::VARY).unwrap(), "accept-encoding");

        // Hashed JSON stays immutable (content-addressed), and non-JSON
        // unhashed files are not given a JSON cache policy.
        assert_eq!(
            headers_for("_app/immutable/data/x.json", None)
                .get(header::CACHE_CONTROL)
                .unwrap(),
            IMMUTABLE_CACHE
        );
        assert!(headers_for(SPA_SHELL, None)
            .get(header::CACHE_CONTROL)
            .is_none());
        assert!(!is_json("favicon.svg"));
        assert!(!is_json(""));
        assert!(!is_json("servers"));
    }

    /// The negotiated variant must be announced with `Vary: Accept-Encoding` —
    /// without it an intermediary cache can store the brotli body and serve it
    /// to a client that cannot decode it — and carry `Content-Encoding`.
    #[test]
    fn compressed_variants_vary_on_accept_encoding() {
        let js = headers_for("_app/immutable/entry/start.abc.js", Some("br"));
        assert_eq!(js.get(header::VARY).unwrap(), "accept-encoding");
        assert_eq!(js.get(header::CONTENT_ENCODING).unwrap(), "br");
        assert_eq!(
            js.get(header::CONTENT_TYPE).unwrap(),
            "application/javascript; charset=utf-8"
        );
        assert_eq!(js.get(header::CACHE_CONTROL).unwrap(), IMMUTABLE_CACHE);

        // Plain variant: still `Vary` (the resource negotiates), no coding.
        let plain = headers_for(SPA_SHELL, None);
        assert_eq!(plain.get(header::VARY).unwrap(), "accept-encoding");
        assert!(plain.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            plain.get(header::CONTENT_TYPE).unwrap(),
            "text/html; charset=utf-8"
        );
        assert!(
            plain.get(header::CACHE_CONTROL).is_none(),
            "the HTML shell is revalidated by the no_cache_html middleware"
        );
    }

    /// Embedded (borrowed) assets are wrapped without a copy; the owned form is
    /// adopted as-is.
    #[test]
    fn asset_bytes_are_not_copied_twice() {
        static DATA: &[u8] = b"hello";
        let borrowed = body_bytes(Cow::Borrowed(DATA));
        assert_eq!(&borrowed[..], DATA);
        // Points at the same allocation, not a copy of it.
        assert_eq!(borrowed.as_ptr(), DATA.as_ptr());

        let owned = body_bytes(Cow::Owned(b"world".to_vec()));
        assert_eq!(&owned[..], b"world");
    }

    /// Plain-client fallback: gzip-only embedded assets decompress cleanly.
    #[test]
    fn gunzip_restores_original_bytes() {
        use std::io::Write as _;

        use flate2::{write::GzEncoder, Compression};

        let original = b"{\"version\":\"123456\"}";
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(original).unwrap();
        let gz = enc.finish().unwrap();

        assert_eq!(gunzip(&gz).as_deref(), Some(&original[..]));
        assert!(gunzip(b"not-gzip").is_none());
    }
}
