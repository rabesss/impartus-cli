//! Optional loopback REST API server (`--features server`) backed by `axum`
//! and `impartus-core`. Always binds strictly to `127.0.0.1:<port>`.

use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, extract::State, routing::get};
use impartus_core::doctor::{DoctorOptions, run_doctor};
use impartus_core::library::LibraryHandle;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;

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

pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health_handler))
        .route("/api/v1/doctor", get(doctor_handler))
        .route("/api/v1/library/artifacts", get(list_artifacts_handler))
        .layer(middleware::from_fn(guard_loopback_request))
        .with_state(state)
}

async fn health_handler() -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "impartus",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn doctor_handler(State(state): State<Arc<ServerState>>) -> Json<Value> {
    let report = run_doctor(&state.doctor_opts);
    Json(serde_json::to_value(report).unwrap_or_else(|_| json!({ "ok": false })))
}

async fn list_artifacts_handler(State(state): State<Arc<ServerState>>) -> Json<Value> {
    match LibraryHandle::open(state.library_path.clone()) {
        Ok(handle) => match handle.list_artifact_ids().await {
            Ok(ids) => Json(json!({ "artifacts": ids })),
            Err(e) => Json(json!({ "error": e.to_string(), "artifacts": [] })),
        },
        Err(e) => Json(json!({ "error": e.to_string(), "artifacts": [] })),
    }
}

pub async fn serve_loopback(port: u16, state: Arc<ServerState>) -> std::io::Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let listener = TcpListener::bind(addr).await?;
    axum::serve(listener, build_router(state)).await
}
