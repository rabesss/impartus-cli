//! Optional loopback REST API server (`--features server`) backed by `axum`
//! and `impartus-core`. Always binds strictly to `127.0.0.1:<port>`.

use axum::{Json, Router, extract::State, routing::get};
use impartus_core::doctor::{DoctorOptions, run_doctor};
use impartus_core::library::LibraryHandle;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;

#[derive(Clone)]
pub struct ServerState {
    pub library_path: PathBuf,
    pub doctor_opts: DoctorOptions,
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/api/v1/health", get(health_handler))
        .route("/api/v1/doctor", get(doctor_handler))
        .route("/api/v1/library/artifacts", get(list_artifacts_handler))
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
