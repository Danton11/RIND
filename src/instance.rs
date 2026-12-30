//! Single-entrypoint wiring for a RIND instance.
//!
//! `build_instance` binds the DNS + REST sockets, opens the LMDB env,
//! spawns the dispatch tasks, and hands back an `Instance` with the
//! real bound addresses. Same wiring for production (main.rs) and
//! in-process tests — no duplicate setup code and no drift.

use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use thiserror::Error;
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::RwLock;
use tokio::task::JoinHandle;
use tracing::{error, info};

use crate::health;
use crate::metrics::{self, MetricsRegistry};
use crate::server;
use crate::storage::{LmdbStore, StorageError};
use crate::update;

/// Operating mode for the RIND instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RindMode {
    /// LMDB is the authoritative store. REST writes go directly to LMDB.
    Standalone,
    /// etcd (via K8s CRD) is the authoritative store. LMDB is a local cache
    /// populated by the CRD watcher. REST writes proxy to the K8s API.
    #[cfg(feature = "kubernetes")]
    Kubernetes { namespace: String },
}

impl RindMode {
    pub fn from_env() -> Self {
        match std::env::var("RIND_MODE").as_deref() {
            #[cfg(feature = "kubernetes")]
            Ok("kubernetes") => {
                let namespace =
                    std::env::var("RIND_NAMESPACE").unwrap_or_else(|_| "rind-system".to_string());
                RindMode::Kubernetes { namespace }
            }
            _ => RindMode::Standalone,
        }
    }
}

/// Inputs needed to stand up an instance. `127.0.0.1:0` for dns_bind/api_bind
/// picks an ephemeral port; the real addr is reported back on `Instance`.
pub struct InstanceConfig {
    pub dns_bind: SocketAddr,
    pub api_bind: SocketAddr,
    pub lmdb_path: PathBuf,
    pub server_id: String,
    /// When `Some`, starts the Prometheus scrape endpoint. Tests leave this
    /// `None` so multiple instances can run in-process without port clashes.
    pub metrics_bind: Option<SocketAddr>,
    /// Operating mode. Defaults to `Standalone` for backward compatibility.
    pub mode: RindMode,
}

/// A running instance. Tasks keep running until the handles are awaited or
/// aborted. Tests wrap this in a harness that aborts on drop; main.rs awaits
/// `dns_task` to block forever.
pub struct Instance {
    pub dns_addr: SocketAddr,
    pub api_addr: SocketAddr,
    pub metrics_registry: Arc<RwLock<MetricsRegistry>>,
    pub store: Arc<LmdbStore>,
    pub ready: Arc<std::sync::atomic::AtomicBool>,
    pub dns_task: JoinHandle<()>,
    pub api_task: JoinHandle<()>,
}

#[derive(Debug, Error)]
pub enum InstanceError {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("storage: {0}")]
    Storage(#[from] StorageError),
    #[error("metrics: {0}")]
    Metrics(#[from] prometheus::Error),
}

pub async fn build_instance(cfg: InstanceConfig) -> Result<Instance, InstanceError> {
    std::fs::create_dir_all(&cfg.lmdb_path)?;
    let store = Arc::new(LmdbStore::open(&cfg.lmdb_path)?);
    info!("LMDB env opened at {}", cfg.lmdb_path.display());

    let metrics_registry = Arc::new(RwLock::new(MetricsRegistry::new()?));

    // Seed active_records gauge so dashboards don't start at zero on restart.
    {
        let count = store.record_count()?;
        let metrics_guard = metrics_registry.read().await;
        metrics_guard
            .dns_metrics()
            .set_active_records_count(count as f64);
        info!("Initialized active records count: {}", count);
    }

    // Bind the DNS socket up front so we can report the real port (ephemeral
    // :0 binds don't resolve until local_addr() is called).
    let dns_socket = Arc::new(UdpSocket::bind(cfg.dns_bind).await?);
    let dns_addr = dns_socket.local_addr()?;
    std::env::set_var("SERVER_ID", &cfg.server_id);

    // Build the write backend.
    #[cfg(feature = "kubernetes")]
    let write_backend = if let RindMode::Kubernetes { ref namespace } = cfg.mode {
        let client = kube::Client::try_default()
            .await
            .expect("Failed to create kube client for write shim");
        WriteBackend::Kubernetes(Arc::new(crate::crd::KubeWriteClient::new(
            client,
            namespace,
            Arc::clone(&store),
        )))
    } else {
        WriteBackend::Local
    };
    #[cfg(not(feature = "kubernetes"))]
    let write_backend = WriteBackend::Local;

    let ready = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let last_sync_timestamp = Arc::new(std::sync::atomic::AtomicI64::new(0));

    let app_state = AppState {
        store: Arc::clone(&store),
        metrics_registry: Arc::clone(&metrics_registry),
        write_backend,
        ready: Arc::clone(&ready),
        last_sync_timestamp: Arc::clone(&last_sync_timestamp),
        requires_sync: cfg.mode != RindMode::Standalone,
    };

    let app = build_router(app_state);

    let listener = TcpListener::bind(cfg.api_bind).await?;
    let api_addr = listener.local_addr()?;
    let api_task = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            error!("API server error: {}", e);
        }
    });
    info!("API server listening on {}", api_addr);

    // Optional Prometheus endpoint — skipped in tests.
    if let Some(addr) = cfg.metrics_bind {
        let server = metrics::MetricsServer::new(Arc::clone(&metrics_registry));
        tokio::spawn(async move {
            if let Err(e) = server.start(addr).await {
                error!("Metrics server failed to start: {}", e);
            }
        });
        info!("Metrics server listening on http://{}/metrics", addr);
    }

    // In kubernetes mode, spawn the CRD watcher that syncs records to LMDB.
    #[cfg(feature = "kubernetes")]
    if let RindMode::Kubernetes { ref namespace } = cfg.mode {
        let watcher = crate::watcher::CrdWatcher::new(
            Arc::clone(&store),
            kube::Client::try_default()
                .await
                .expect("Failed to create kube client — is KUBECONFIG set or running in-cluster?"),
            namespace.clone(),
            Arc::clone(&metrics_registry),
            Arc::clone(&last_sync_timestamp),
        )
        .expect("Failed to create CRD watcher");

        watcher
            .register_metrics()
            .await
            .expect("Failed to register watcher metrics");

        tokio::spawn(async move { watcher.run().await });
        info!(namespace = %namespace, "CRD watcher spawned");
    }

    let store_for_server = Arc::clone(&store);
    let metrics_for_server = Arc::clone(&metrics_registry);
    let dns_socket_for_server = Arc::clone(&dns_socket);
    let dns_task = tokio::spawn(async move {
        if let Err(e) =
            server::run(dns_socket_for_server, store_for_server, metrics_for_server).await
        {
            error!("DNS server error: {}", e);
        }
    });
    info!("DNS server listening on {}", dns_addr);

    Ok(Instance {
        dns_addr,
        api_addr,
        metrics_registry,
        store,
        ready,
        dns_task,
        api_task,
    })
}

#[derive(Clone)]
struct AppState {
    store: Arc<LmdbStore>,
    metrics_registry: Arc<RwLock<MetricsRegistry>>,
    write_backend: WriteBackend,
    ready: Arc<std::sync::atomic::AtomicBool>,
    /// Unix timestamp of the watcher's most recent successful full sync, 0
    /// until the first sync completes. The CRD watcher writes this directly
    /// so /readyz can read it in O(1) instead of scraping the Prometheus
    /// text format.
    last_sync_timestamp: Arc<std::sync::atomic::AtomicI64>,
    /// True in kubernetes mode, where a pod must not take traffic until its
    /// cache has been filled from the cluster.
    requires_sync: bool,
}

#[derive(Clone)]
enum WriteBackend {
    Local,
    #[cfg(feature = "kubernetes")]
    Kubernetes(Arc<crate::crd::KubeWriteClient>),
}

fn build_router(state: AppState) -> Router {
    // /livez and /healthz both expose the same minimal "process alive"
    // check today — startup and liveness probes have different *probe
    // semantics* but the same predicate. Route both at the shared handler;
    // split into two functions only when the checks diverge.
    Router::new()
        .route("/livez", get(liveness_handler))
        .route("/healthz", get(liveness_handler))
        .route("/readyz", get(readyz_handler))
        .route(
            "/records",
            get(list_records_handler).post(create_record_handler),
        )
        .route(
            "/records/{id}",
            get(get_record_handler)
                .put(update_record_handler)
                .delete(delete_record_handler),
        )
        .with_state(state)
}

async fn liveness_handler() -> impl IntoResponse {
    let resp = health::check_liveness();
    let status = if resp.is_healthy() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(resp))
}

async fn readyz_handler(State(state): State<AppState>) -> impl IntoResponse {
    let resp = health::check_readiness(
        &state.store,
        state.requires_sync,
        &state.last_sync_timestamp,
        &state.ready,
    )
    .await;
    let status = if resp.is_healthy() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(resp))
}

#[tracing::instrument(name = "GET /records/{id}", skip(state), fields(record_id = %id))]
async fn get_record_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let start = Instant::now();

    match update::get_record(state.store, &id, Some(state.metrics_registry.clone())).await {
        Ok(record) => {
            record_api_metrics("/records/{id}", "GET", 200, start, &state.metrics_registry).await;
            (StatusCode::OK, Json(update::ApiResponse::success(record))).into_response()
        }
        Err(e) => {
            let code = status_for(e.to_status_code());
            record_api_metrics(
                "/records/{id}",
                "GET",
                code.as_u16(),
                start,
                &state.metrics_registry,
            )
            .await;
            (
                code,
                Json(update::ApiResponse::<update::DnsRecord>::error(
                    e.to_string(),
                )),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(name = "POST /records", skip(state, create_request))]
async fn create_record_handler(
    State(state): State<AppState>,
    Json(create_request): Json<update::CreateRecordRequest>,
) -> impl IntoResponse {
    let start = Instant::now();

    let result = match state.write_backend {
        WriteBackend::Local => update::create_record_from_request(
            state.store,
            create_request,
            Some(state.metrics_registry.clone()),
        )
        .await
        .map_err(|e| (status_for(e.to_status_code()), e.to_string())),
        #[cfg(feature = "kubernetes")]
        WriteBackend::Kubernetes(ref client) => client
            .create(&create_request)
            .await
            .map_err(|e| (status_for(e.to_status_code()), e.to_string())),
    };

    match result {
        Ok(record) => {
            record_api_metrics("/records", "POST", 201, start, &state.metrics_registry).await;
            (
                StatusCode::CREATED,
                Json(update::ApiResponse::success(record)),
            )
                .into_response()
        }
        Err((code, e)) => {
            record_api_metrics(
                "/records",
                "POST",
                code.as_u16(),
                start,
                &state.metrics_registry,
            )
            .await;
            (
                code,
                Json(update::ApiResponse::<update::DnsRecord>::error(e)),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(name = "GET /records", skip(state, query_params))]
async fn list_records_handler(
    State(state): State<AppState>,
    Query(query_params): Query<std::collections::HashMap<String, String>>,
) -> impl IntoResponse {
    let start = Instant::now();

    let page = query_params
        .get("page")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(1);
    let per_page = query_params
        .get("per_page")
        .and_then(|p| p.parse::<usize>().ok())
        .unwrap_or(50);

    match update::list_records(
        state.store,
        page,
        per_page,
        Some(state.metrics_registry.clone()),
    )
    .await
    {
        Ok(list) => {
            record_api_metrics("/records", "GET", 200, start, &state.metrics_registry).await;
            (StatusCode::OK, Json(update::ApiResponse::success(list))).into_response()
        }
        Err(e) => {
            let code = status_for(e.to_status_code());
            record_api_metrics(
                "/records",
                "GET",
                code.as_u16(),
                start,
                &state.metrics_registry,
            )
            .await;
            (
                code,
                Json(update::ApiResponse::<update::RecordListResponse>::error(
                    e.to_string(),
                )),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(name = "PUT /records/{id}", skip(state, update_request), fields(record_id = %id))]
async fn update_record_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(update_request): Json<update::UpdateRecordRequest>,
) -> impl IntoResponse {
    let start = Instant::now();

    let result = match state.write_backend {
        WriteBackend::Local => update::update_record(
            state.store,
            &id,
            update_request,
            Some(state.metrics_registry.clone()),
        )
        .await
        .map_err(|e| (status_for(e.to_status_code()), e.to_string())),
        #[cfg(feature = "kubernetes")]
        WriteBackend::Kubernetes(ref client) => client
            .update(&id, &update_request)
            .await
            .map_err(|e| (status_for(e.to_status_code()), e.to_string())),
    };

    match result {
        Ok(record) => {
            record_api_metrics("/records/{id}", "PUT", 200, start, &state.metrics_registry).await;
            (StatusCode::OK, Json(update::ApiResponse::success(record))).into_response()
        }
        Err((code, e)) => {
            record_api_metrics(
                "/records/{id}",
                "PUT",
                code.as_u16(),
                start,
                &state.metrics_registry,
            )
            .await;
            (
                code,
                Json(update::ApiResponse::<update::DnsRecord>::error(e)),
            )
                .into_response()
        }
    }
}

#[tracing::instrument(name = "DELETE /records/{id}", skip(state), fields(record_id = %id))]
async fn delete_record_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let start = Instant::now();

    let result = match state.write_backend {
        WriteBackend::Local => {
            update::delete_record(state.store, &id, Some(state.metrics_registry.clone()))
                .await
                .map_err(|e| (status_for(e.to_status_code()), e.to_string()))
        }
        #[cfg(feature = "kubernetes")]
        WriteBackend::Kubernetes(ref client) => client
            .delete(&id)
            .await
            .map_err(|e| (status_for(e.to_status_code()), e.to_string())),
    };

    match result {
        Ok(()) => {
            record_api_metrics(
                "/records/{id}",
                "DELETE",
                204,
                start,
                &state.metrics_registry,
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err((code, e)) => {
            record_api_metrics(
                "/records/{id}",
                "DELETE",
                code.as_u16(),
                start,
                &state.metrics_registry,
            )
            .await;
            (code, Json(update::ApiResponse::<()>::error(e))).into_response()
        }
    }
}

async fn record_api_metrics(
    endpoint: &str,
    method: &str,
    status_code: u16,
    start: Instant,
    metrics_registry: &Arc<RwLock<MetricsRegistry>>,
) {
    let duration = start.elapsed().as_secs_f64();
    let registry = metrics_registry.read().await;
    let status_str = status_code.to_string();
    registry
        .dns_metrics()
        .record_api_request(endpoint, method, &status_str, duration);

    if status_code >= 400 {
        let error_type = match status_code {
            400 => "bad_request",
            401 => "unauthorized",
            403 => "forbidden",
            404 => "not_found",
            409 => "conflict",
            500 => "internal_server_error",
            _ => "other_error",
        };
        registry
            .dns_metrics()
            .record_api_error(endpoint, error_type);
    }
}

fn status_for(code: u16) -> StatusCode {
    match code {
        400 => StatusCode::BAD_REQUEST,
        404 => StatusCode::NOT_FOUND,
        409 => StatusCode::CONFLICT,
        500 => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}
