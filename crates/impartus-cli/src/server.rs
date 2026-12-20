//! Optional loopback REST API server (`--features server`) backed by `axum`
//! and `impartus-core`. Always binds strictly to `127.0.0.1:<port>`.

use axum::{Json, Router, extract::State, http::StatusCode, routing::get};
use impartus_core::doctor::{DoctorOptions, DoctorReport, run_doctor};
use impartus_core::library::LibraryHandle;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::OnceCell;
use tokio::task::spawn_blocking;

#[derive(Clone)]
pub struct ServerState {
    pub library_path: PathBuf,
    pub doctor_opts: DoctorOptions,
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
