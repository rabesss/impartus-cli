//! Optional loopback REST API server (`--features server`) backed by `axum`
//! and `impartus-core`. Always binds strictly to `127.0.0.1:<port>`.

use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, extract::State, routing::get};
use impartus_core::doctor::{DoctorOptions, DoctorReport, run_doctor};
use impartus_core::library::LibraryHandle;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::OnceCell;
use tokio::task::spawn_blocking;

const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

#[derive(Clone)]
pub struct ServerState {
    pub library_path: PathBuf,
    pub doctor_opts: DoctorOptions,
}

/// Extracts the host name from a `Host`/`Origin` authority, rejecting
/// userinfo, paths, and malformed ports.
fn authority_host(authority: &str) -> Option<&str> {
    let authority = authority.trim();
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| matches!(c, '@' | '?' | '#' | '/' | '\\'))
    {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = &authority[..end + 2];
        let suffix = &authority[end + 2..];
        let valid_port = suffix
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
        if !suffix.is_empty() && !valid_port {
            return None;
        }
        return Some(host);
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (authority, None),
    };
    if host.is_empty() || host.contains(':') {
        return None;
    }
    if let Some(port) = port {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(host)
}

fn host_is_loopback(host: &str) -> bool {
    LOOPBACK_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
}

fn request_host_allowed(headers: &HeaderMap) -> bool {
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .and_then(authority_host)
        .is_some_and(host_is_loopback)
}

fn request_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    let Some((scheme, authority)) = origin.trim().split_once("://") else {
        return false;
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")) {
        return false;
    }
    authority_host(authority).is_some_and(host_is_loopback)
}

/// Rejects DNS-rebinding style requests whose Host/Origin is not loopback.
async fn guard_loopback_request(request: Request, next: Next) -> Response {
    if !request_host_allowed(request.headers()) || !request_origin_allowed(request.headers()) {
        return (StatusCode::FORBIDDEN, "forbidden\n").into_response();
    }
    next.run(request).await
}

struct AppState {
    options: Arc<ServerState>,
    library: OnceCell<LibraryHandle>,
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health_handler))
        .route("/api/v1/doctor", get(doctor_handler))
        .route("/api/v1/library/artifacts", get(list_artifacts_handler))
        .layer(middleware::from_fn(guard_loopback_request))
        .with_state(Arc::new(AppState {
            options: state,
            library: OnceCell::new(),
        }))
}

async fn health_handler() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "impartus",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

type ApiError = (StatusCode, Json<Value>);

async fn doctor_handler(
    State(state): State<Arc<AppState>>,
) -> Result<Json<DoctorReport>, ApiError> {
    spawn_blocking(move || run_doctor(&state.options.doctor_opts))
        .await
        .map(Json)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": "doctor failed" })),
            )
        })
}

fn library_unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "error": "library unavailable" })),
    )
}

async fn list_artifacts_handler(
    State(state): State<Arc<AppState>>,
) -> Result<Json<Value>, ApiError> {
    let handle = state
        .library
        .get_or_try_init(|| async {
            let path = state.options.library_path.clone();
            spawn_blocking(move || LibraryHandle::open(path))
                .await
                .map_err(|_| library_unavailable())?
                .map_err(|_| library_unavailable())
        })
        .await?;
    let ids = handle
        .list_artifact_ids()
        .await
        .map_err(|_| library_unavailable())?;
    Ok(Json(json!({ "artifacts": ids })))
}

pub async fn serve_loopback(port: u16, state: Arc<ServerState>) -> std::io::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, build_router(state)).await
}
