use crate::auth::EmailCheck;
use crate::error::{ProxyError, UpstreamFetchError};
use crate::playlist::{load_playlist, serialize_custom_playlist, serialize_guest_playlist, serialize_playlist};
use crate::proxy::{attach_to_preview, attach_to_stream, prewarm as prewarm_upstream};
use crate::state::AppState;
use crate::sync::{sync_delete, sync_sse, sync_update};
use axum::http::{HeaderMap, Response};
use axum::middleware;
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    routing::{get, post},
};
use bytes::Bytes;
use m3u_parser::M3uParser;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{Ipv6Addr, SocketAddrV6},
};
use tokio::{net::TcpListener, sync::broadcast};
use tower_http::cors::CorsLayer;

#[derive(Serialize)]
struct PrewarmResponse {
    success: bool,
    message: String,
}

pub async fn serve() {
    let app_state = load_playlist().await;
    let app_state_clone = app_state.clone();
    let auth_layer = EmailCheck::new(
        app_state_clone.config.admin_email,
        app_state_clone.config.whitelisted_emails,
        app_state_clone.config.env,
    );
    let guest_auth_layer = auth_layer.clone();

    let cors = CorsLayer::permissive(); // TODO(caio): make cors configurable - only allow origin from config

    // Route-scoped layers apply only to routes already registered, so keep
    // admin and shared authenticated surfaces in explicit subrouters.
    let admin_routes = Router::new()
        .route("/", get(load))
        .route("/channel/{title}", get(proxy))
        .route("/prewarm/{title}", post(prewarm_channel))
        .route_layer(middleware::from_fn(move |req, next| {
            let check = auth_layer.clone();
            check.admin_middleware(req, next)
        }));
    let shared_routes = Router::new()
        .route("/guest", get(guest))
        .route("/guest/playlist", get(guest_playlist))
        .route("/playlist", get(custom_playlist))
        .route("/epg", get(epg))
        .route("/stream", get(stream_any))
        .route("/sync", get(sync_sse).post(sync_update).delete(sync_delete))
        .route_layer(middleware::from_fn(move |req, next| {
            let check = guest_auth_layer.clone();
            check.guest_middleware(req, next)
        }));
    let app = Router::new()
        .merge(admin_routes)
        .merge(shared_routes)
        .with_state(app_state)
        .layer(cors);

    let listener = bind_listener(app_state_clone.config.port).unwrap();
    println!("Starting to listen in port {}", app_state_clone.config.port);
    axum::serve(listener, app).await.unwrap();
}

fn bind_listener(port: u16) -> io::Result<TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    // Tailscale advertises both addresses. Accept IPv4 even if the OS defaults to IPv6-only sockets.
    socket.set_only_v6(false)?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0).into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

#[cfg(test)]
mod tests {
    use super::bind_listener;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpStream;

    #[tokio::test]
    async fn proxy_listens_on_ipv4_and_ipv6() {
        let listener = bind_listener(0).unwrap();
        let port = listener.local_addr().unwrap().port();

        TcpStream::connect((Ipv4Addr::LOCALHOST, port))
            .await
            .expect("connect over IPv4");
        TcpStream::connect((Ipv6Addr::LOCALHOST, port))
            .await
            .expect("connect over IPv6");
    }
}

/*
 * We need this for the proxy to be transparent and "backwards compatible"
 * i.e.: user can set the proxy url as if it was talking with the upstream
 */
async fn load(
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Response<Body>, UpstreamFetchError> {
    // Extract Host header (falls back to localhost:port if absent)
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("localhost:{}", state.config.port));

    let body = serialize_playlist(&state, &host);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Cache-Control", "no-cache")
        .body(Body::from(body.unwrap()))
        .map_err(|e| {
            tracing::error!("failed to build response: {}", e);
            UpstreamFetchError::ResponseBuild { source: e }
        })?)
}

#[derive(Deserialize)]
struct ChannelParams {
    /// Set by browse previews, which must never interrupt anyone.
    preview: Option<String>,
}

async fn proxy(
    Path(title): Path<String>,
    Query(params): Query<ChannelParams>,
    State(state): State<AppState>,
) -> Result<Response<Body>, ProxyError> {
    // get the actual upstream URL from the proxied one
    let url = state
        .channels
        .get(&title)
        .ok_or_else(|| ProxyError::ChannelNotFound {
            title: title.clone(),
        })?
        .url
        .clone();

    let body = if params.preview.is_some() {
        Body::from_stream(attach_to_preview(&state, &title, &url).await?)
    } else {
        Body::from_stream(attach_to_stream(&state, &title, &url).await?)
    };

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Access-Control-Allow-Origin", "*")
        .body(body)
        .map_err(|_| ProxyError::DownstreamSend {
            source: broadcast::error::SendError(Bytes::new()),
        })
}

/*
 * Only allow a guest to connect if there is already some stream initiated by someone else
 * i.e.: the admin controls which streams get initiated, and allows guests to attach to it
 */
pub async fn guest(State(state): State<AppState>) -> Result<Response<Body>, ProxyError> {
    // Somebody browsing is not somebody watching.
    if state.upstream_manager.is_previewing() {
        return Err(ProxyError::GuestError);
    }
    let active_title = state.upstream_manager.stream_title.read().await.clone();
    let stream = match (
        active_title.as_deref(),
        state.upstream_manager.stream_url.read().await.as_deref(),
    ) {
        (Some(title), Some(url)) => attach_to_stream(&state, title, url).await,
        _ => Err(ProxyError::GuestError),
    }?;

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Access-Control-Allow-Origin", "*")
        .body(Body::from_stream(stream))
        .map_err(|_| ProxyError::DownstreamSend {
            source: broadcast::error::SendError(Bytes::new()),
        })
}

pub async fn guest_playlist(
    State(_): State<AppState>,
    headers: HeaderMap,
) -> Result<Response<Body>, ProxyError> {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");

    let body = serialize_guest_playlist(host);

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Cache-Control", "no-cache")
        .body(Body::from(body.unwrap()))
        .map_err(|e| {
            tracing::error!("failed to build guest response: {}", e);
            ProxyError::GuestError
        })?)
}

async fn prewarm_channel(
    Path(title): Path<String>,
    State(state): State<AppState>,
) -> Result<Json<PrewarmResponse>, StatusCode> {
    prewarm_upstream(&state, &title).await.map_err(|e| {
        tracing::warn!(channel = %title, error = %e, "prewarm failed");
        StatusCode::BAD_GATEWAY
    })?;

    Ok(Json(PrewarmResponse {
        success: true,
        message: format!("Stream prewarmed: {}", title),
    }))
}

#[derive(Deserialize)]
struct CustomPlaylistParams {
    url: String,
}

/*
 * Fetch an arbitrary M3U playlist server-side and rewrite every channel URL to
 * point at the proxy's generic `/stream` endpoint. This powers "Just me" mode:
 * the pasted IPTV link is never fetched directly from the browser, so CORS
 * restrictions and the need for a public reachable provider are both avoided.
 */
async fn custom_playlist(
    Query(params): Query<CustomPlaylistParams>,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response<Body>, StatusCode> {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| format!("localhost:{}", state.config.port));

    let mut playlist = M3uParser::new(None);
    playlist.parse_m3u(&params.url, false, false).await;

    let channels = playlist.get_vector();
    if channels.is_empty() {
        tracing::warn!(url = %params.url, "custom playlist returned no channels");
        return Err(StatusCode::BAD_GATEWAY);
    }

    let body = serialize_custom_playlist(&channels, &host).unwrap();

    Ok(Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .header("Cache-Control", "no-cache")
        .body(Body::from(body))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?)
}

#[derive(Deserialize)]
struct EpgParams {
    url: String,
}

/// Fetch an XMLTV/JSON guide server-side so a provider's missing CORS headers
/// do not prevent Just Me users from loading an optional EPG source.
async fn epg(Query(params): Query<EpgParams>) -> Result<Response<Body>, StatusCode> {
    let upstream = reqwest::get(&params.url)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;

    if !upstream.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }

    let content_type = upstream
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/xml")
        .to_owned();
    let mut response = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache");
    if let Some(content_length) = upstream.content_length() {
        response = response.header(header::CONTENT_LENGTH, content_length);
    }

    response
        .body(Body::from_stream(upstream.bytes_stream()))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Deserialize)]
struct StreamAnyParams {
    url: String,
    title: String,
}

/*
 * Generic stream proxy: relays any upstream URL through the shared
 * UpstreamManager, applying the same passthrough/transcode logic used by
 * `/channel/{title}`. Channel URLs produced by `serialize_custom_playlist`
 * target this endpoint.
 */
async fn stream_any(
    Query(params): Query<StreamAnyParams>,
    State(state): State<AppState>,
) -> Result<Response<Body>, ProxyError> {
    let stream = attach_to_stream(&state, &params.title, &params.url).await?;

    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "video/mp2t")
        .header("Access-Control-Allow-Origin", "*")
        .body(Body::from_stream(stream))
        .map_err(|_| ProxyError::DownstreamSend {
            source: broadcast::error::SendError(Bytes::new()),
        })
}
