use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::StreamExt;
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::runtime::watcher::{self, Event};
use kube::runtime::WatchStreamExt;
use kube::Client;
use prometheus::{CounterVec, Gauge, Opts};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::crd::{self, DnsRecord, DnsRecordStatus};
use crate::metrics::MetricsRegistry;
use crate::storage::LmdbStore;

const INITIAL_SYNC_MIN_BACKOFF: Duration = Duration::from_millis(500);
const INITIAL_SYNC_MAX_BACKOFF: Duration = Duration::from_secs(30);

pub struct WatcherMetrics {
    pub events_total: CounterVec,
    pub errors_total: CounterVec,
    pub last_sync_timestamp: Gauge,
    pub synced_records: Gauge,
}

impl WatcherMetrics {
    pub fn new() -> Result<Self, prometheus::Error> {
        let events_total = CounterVec::new(
            Opts::new(
                "rind_watcher_events_total",
                "Total CRD watcher events processed",
            ),
            &["event_type"],
        )?;
        let errors_total = CounterVec::new(
            Opts::new("rind_watcher_errors_total", "Total CRD watcher errors"),
            &["error_type"],
        )?;
        let last_sync_timestamp = Gauge::new(
            "rind_watcher_last_sync_timestamp",
            "Unix timestamp of last successful full sync",
        )?;
        let synced_records = Gauge::new(
            "rind_watcher_synced_records",
            "Number of records synced in last full sync",
        )?;

        Ok(Self {
            events_total,
            errors_total,
            last_sync_timestamp,
            synced_records,
        })
    }

    pub fn register(&self, registry: &prometheus::Registry) -> Result<(), prometheus::Error> {
        registry.register(Box::new(self.events_total.clone()))?;
        registry.register(Box::new(self.errors_total.clone()))?;
        registry.register(Box::new(self.last_sync_timestamp.clone()))?;
        registry.register(Box::new(self.synced_records.clone()))?;
        Ok(())
    }
}

pub struct CrdWatcher {
    store: Arc<LmdbStore>,
    api: Api<DnsRecord>,
    namespace: String,
    metrics: Arc<RwLock<MetricsRegistry>>,
    watcher_metrics: WatcherMetrics,
    resync_interval: Duration,
    /// Unix timestamp of the most recent successful full sync, mirrored from
    /// the `rind_watcher_last_sync_timestamp` Gauge for O(1) reads from
    /// /readyz (no Prometheus text scraping).
    last_sync_timestamp: Arc<std::sync::atomic::AtomicI64>,
    /// `(uid, generation)` this pod last reported as synced, by resource
    /// name. A status patch comes back as another apply event, so without
    /// this check each patch would trigger the next.
    reported: Mutex<HashMap<String, (String, i64)>>,
}

#[derive(Debug, thiserror::Error)]
pub enum WatcherError {
    #[error("kube error: {0}")]
    Kube(#[from] kube::Error),
    #[error("storage error: {0}")]
    Storage(#[from] crate::storage::StorageError),
    #[error("conversion error: {0}")]
    Conversion(#[from] crd::ConversionError),
    #[error("watcher stream error: {0}")]
    Watcher(#[from] kube::runtime::watcher::Error),
    #[error("metrics error: {0}")]
    Metrics(#[from] prometheus::Error),
}

impl CrdWatcher {
    pub fn new(
        store: Arc<LmdbStore>,
        client: Client,
        namespace: String,
        metrics: Arc<RwLock<MetricsRegistry>>,
        last_sync_timestamp: Arc<std::sync::atomic::AtomicI64>,
    ) -> Result<Self, WatcherError> {
        let resync_secs: u64 = std::env::var("RIND_RESYNC_INTERVAL_SECS")
            .unwrap_or_else(|_| "300".to_string())
            .parse()
            .unwrap_or(300);

        let watcher_metrics = WatcherMetrics::new()?;
        let api = Api::namespaced(client.clone(), &namespace);

        Ok(Self {
            store,
            api,
            namespace,
            metrics,
            watcher_metrics,
            resync_interval: Duration::from_secs(resync_secs),
            last_sync_timestamp,
            reported: Mutex::new(HashMap::new()),
        })
    }

    /// Register watcher-specific Prometheus metrics.
    pub async fn register_metrics(&self) -> Result<(), WatcherError> {
        let registry_guard = self.metrics.read().await;
        let registry = registry_guard.registry();
        self.watcher_metrics.register(registry)?;
        Ok(())
    }

    /// Sync CRDs into the local LMDB store for the life of the process.
    ///
    /// Never returns: a pod whose watcher stopped would keep answering DNS
    /// from an increasingly stale cache, so every kube error is retried.
    pub async fn run(&self) {
        info!(namespace = %self.namespace, "Starting CRD watcher, performing initial sync");
        self.initial_sync().await;
        info!("Initial sync complete, switching to incremental watch");
        tokio::join!(self.watch_loop(), self.resync_loop());
    }

    /// Retry the first full sync with capped exponential backoff. The API
    /// server commonly answers 429 for a moment after the CRD is installed.
    async fn initial_sync(&self) {
        let mut delay = INITIAL_SYNC_MIN_BACKOFF;
        while let Err(e) = self.full_sync().await {
            error!(error = %e, retry_in = ?delay, "Initial sync failed, retrying");
            self.watcher_metrics
                .errors_total
                .with_label_values(&["initial_sync"])
                .inc();
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(INITIAL_SYNC_MAX_BACKOFF);
        }
    }

    /// Periodic full resync, a safety net for missed watch events.
    async fn resync_loop(&self) {
        let mut interval = tokio::time::interval(self.resync_interval);
        interval.tick().await; // skip immediate first tick
        loop {
            interval.tick().await;
            match self.full_sync().await {
                Ok(()) => self
                    .watcher_metrics
                    .events_total
                    .with_label_values(&["resync"])
                    .inc(),
                Err(e) => {
                    error!(error = %e, "Periodic resync failed");
                    let kind = match e {
                        WatcherError::Kube(_) => "resync_kube",
                        _ => "resync_storage",
                    };
                    self.watcher_metrics
                        .errors_total
                        .with_label_values(&[kind])
                        .inc();
                }
            }
        }
    }

    /// Apply incremental watch events. Stream errors are recoverable: the
    /// kube watcher re-lists by itself, `default_backoff` paces the retries.
    async fn watch_loop(&self) {
        loop {
            let mut stream = Box::pin(
                watcher::watcher(self.api.clone(), watcher::Config::default()).default_backoff(),
            );
            while let Some(item) = stream.next().await {
                let (result, kind) = match item {
                    Ok(event) => (self.handle_event(event).await, "event_handling"),
                    Err(e) => (Err(e.into()), "watch_stream"),
                };
                if let Err(e) = result {
                    error!(error = %e, kind, "CRD watch error");
                    self.watcher_metrics
                        .errors_total
                        .with_label_values(&[kind])
                        .inc();
                }
            }
            warn!("Watcher stream ended, restarting");
            tokio::time::sleep(INITIAL_SYNC_MIN_BACKOFF).await;
        }
    }

    /// Make the local cache match the cluster: upsert everything listed and
    /// drop records whose CRD is gone.
    #[tracing::instrument(name = "watcher.full_sync", skip(self))]
    async fn full_sync(&self) -> Result<(), WatcherError> {
        // Snapshot ids before listing. Only these are candidates for removal,
        // so a record the watch adds while the list is in flight is safe.
        let cached_ids: Vec<String> = self
            .store
            .list_all_records()?
            .into_iter()
            .map(|r| r.id)
            .collect();

        let list = self.api.list(&ListParams::default()).await?;
        let mut records = Vec::with_capacity(list.items.len());
        let mut listed_ids = HashSet::with_capacity(list.items.len());

        for cr in &list.items {
            let id = cr.metadata.name.as_deref().unwrap_or_default();
            listed_ids.insert(id);
            match cr.spec.to_dns_record(id) {
                Ok(record) => records.push(record),
                Err(e) => {
                    warn!(resource = id, error = %e, "Skipping CRD with conversion error");
                    self.watcher_metrics
                        .errors_total
                        .with_label_values(&["conversion"])
                        .inc();
                }
            }
        }

        self.store.put_records_batch(&records)?;
        let mut removed = 0;
        for id in cached_ids
            .iter()
            .filter(|id| !listed_ids.contains(id.as_str()))
        {
            if self.store.delete_record_by_id(id)? {
                removed += 1;
            }
        }
        info!(count = records.len(), removed, "Full sync complete");

        let now_ts = chrono::Utc::now().timestamp();
        self.watcher_metrics.last_sync_timestamp.set(now_ts as f64);
        self.last_sync_timestamp
            .store(now_ts, std::sync::atomic::Ordering::Relaxed);
        self.watcher_metrics
            .synced_records
            .set(records.len() as f64);

        // Update the active records gauge in the main metrics registry
        let metrics_guard = self.metrics.read().await;
        metrics_guard
            .dns_metrics()
            .set_active_records_count(records.len() as f64);

        Ok(())
    }

    #[tracing::instrument(name = "watcher.handle_event", skip(self, event), fields(event_type = tracing::field::Empty, record_id = tracing::field::Empty, origin_trace_id = tracing::field::Empty))]
    async fn handle_event(&self, event: Event<DnsRecord>) -> Result<(), WatcherError> {
        match event {
            Event::Apply(cr) | Event::InitApply(cr) => {
                let id = cr.metadata.name.as_deref().unwrap_or_default();
                tracing::Span::current().record("event_type", "apply");
                tracing::Span::current().record("record_id", id);

                // Link this span back to the originating API write. The
                // REST handler stamped a W3C traceparent into the CRD
                // annotation; we parse it, add a proper OTel Link so
                // Grafana navigation works, and also drop the trace_id
                // onto the span as a field so log grep still finds it.
                if let Some(annotations) = &cr.metadata.annotations {
                    if let Some(tp) = annotations.get("rind.dev/traceparent") {
                        self.link_origin_trace(tp);
                    }
                }
                let record = cr.spec.to_dns_record(id)?;
                self.store.put_record(&record)?;
                self.watcher_metrics
                    .events_total
                    .with_label_values(&["apply"])
                    .inc();
                info!(id = id, name = %record.name, "Synced record to LMDB");
                self.report_synced(id, &cr).await;
            }
            Event::Delete(cr) => {
                let id = cr.metadata.name.as_deref().unwrap_or_default();
                tracing::Span::current().record("event_type", "delete");
                tracing::Span::current().record("record_id", id);
                self.reported
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(id);
                let deleted = self.store.delete_record_by_id(id)?;
                self.watcher_metrics
                    .events_total
                    .with_label_values(&["delete"])
                    .inc();
                if deleted {
                    info!(id = id, "Deleted record from LMDB");
                } else {
                    warn!(id = id, "Attempted to delete non-existent record from LMDB");
                }
            }
            Event::Init => {
                info!("Watcher stream initialized");
                self.watcher_metrics
                    .events_total
                    .with_label_values(&["init"])
                    .inc();
            }
            Event::InitDone => {
                info!("Watcher initial list complete");
                self.watcher_metrics
                    .events_total
                    .with_label_values(&["init_done"])
                    .inc();
            }
        }
        Ok(())
    }

    /// Add an OpenTelemetry Link from the current watcher span to the API
    /// write that produced this CRD revision. Both branches record the
    /// trace_id as an `origin_trace_id` field so log search still works
    /// when otel is off (or the operator is grepping JSON logs).
    #[cfg(feature = "otel")]
    fn link_origin_trace(&self, traceparent: &str) {
        if let Some(sc) = crd::parse_traceparent(traceparent) {
            use tracing_opentelemetry::OpenTelemetrySpanExt;
            tracing::Span::current().record("origin_trace_id", sc.trace_id().to_string());
            tracing::Span::current().add_link(sc);
        }
    }
    #[cfg(not(feature = "otel"))]
    fn link_origin_trace(&self, traceparent: &str) {
        // Best-effort: drop the trace_id portion on the span so it appears
        // in JSON logs. No Link without the otel feature.
        if let Some(trace_id) = traceparent.split('-').nth(1) {
            tracing::Span::current().record("origin_trace_id", trace_id);
        }
    }

    /// Patch the CRD status once per revision of the spec.
    async fn report_synced(&self, id: &str, cr: &DnsRecord) {
        let revision = (
            cr.metadata.uid.clone().unwrap_or_default(),
            cr.metadata.generation.unwrap_or_default(),
        );
        let already_reported = self
            .reported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            == Some(&revision);
        if already_reported {
            return;
        }
        if self.patch_status_synced(id).await {
            self.reported
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(id.to_string(), revision);
        }
    }

    #[tracing::instrument(name = "watcher.patch_status", skip(self), fields(record_id = %id))]
    async fn patch_status_synced(&self, id: &str) -> bool {
        let now = chrono::Utc::now().to_rfc3339();
        let status = serde_json::json!({
            "status": DnsRecordStatus {
                synced: true,
                last_synced_at: Some(now),
                error: None,
            }
        });
        let patch = Patch::Merge(&status);
        let pp = PatchParams::default();
        match self.api.patch_status(id, &pp, &patch).await {
            Ok(_) => true,
            Err(e) => {
                warn!(id = id, error = %e, "Failed to patch status (non-fatal)");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use axum::extract::State;
    use axum::http::StatusCode;
    use axum::routing::{get, patch};
    use axum::{Json, Router};
    use serde_json::{json, Value};

    const LIST_PATH: &str = "/apis/dns.rind.dev/v1alpha1/namespaces/test/dnsrecords";

    fn cr(name: &str, generation: i64) -> Value {
        json!({
            "apiVersion": "dns.rind.dev/v1alpha1",
            "kind": "DnsRecord",
            "metadata": { "name": name, "namespace": "test", "uid": "u1", "generation": generation },
            "spec": {
                "name": format!("{name}.example.com"),
                "recordData": { "type": "A", "ip": "10.0.0.1" }
            }
        })
    }

    async fn watcher_against(
        app: Router,
    ) -> (
        CrdWatcher,
        Arc<LmdbStore>,
        Arc<AtomicI64>,
        tempfile::TempDir,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = Client::try_from(kube::Config::new(uri.parse().unwrap())).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(LmdbStore::open(dir.path()).unwrap());
        let last_sync = Arc::new(AtomicI64::new(0));
        let watcher = CrdWatcher::new(
            Arc::clone(&store),
            client,
            "test".to_string(),
            Arc::new(RwLock::new(MetricsRegistry::new().unwrap())),
            Arc::clone(&last_sync),
        )
        .unwrap();
        (watcher, store, last_sync, dir)
    }

    fn record(id: &str) -> crate::update::DnsRecord {
        let cr: DnsRecord = serde_json::from_value(cr(id, 1)).unwrap();
        cr.spec.to_dns_record(id).unwrap()
    }

    #[tokio::test]
    async fn initial_sync_retries_after_api_server_error() {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route(
                LIST_PATH,
                get(|State(calls): State<Arc<AtomicUsize>>| async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        let body = json!({
                            "status": "Failure", "message": "storage is (re)initializing",
                            "reason": "TooManyRequests", "code": 429
                        });
                        return (StatusCode::TOO_MANY_REQUESTS, Json(body));
                    }
                    let body = json!({ "metadata": {}, "items": [cr("web", 1)] });
                    (StatusCode::OK, Json(body))
                }),
            )
            .with_state(Arc::clone(&calls));
        let (watcher, store, last_sync, _dir) = watcher_against(app).await;

        tokio::time::timeout(Duration::from_secs(10), watcher.initial_sync())
            .await
            .expect("initial sync should recover");

        assert!(calls.load(Ordering::SeqCst) >= 2);
        assert!(last_sync.load(Ordering::Relaxed) > 0);
        assert!(store.get_record_by_id("web").unwrap().is_some());
    }

    #[tokio::test]
    async fn full_sync_removes_records_deleted_from_the_cluster() {
        let app = Router::new().route(
            LIST_PATH,
            get(|| async { Json(json!({ "metadata": {}, "items": [cr("kept", 1)] })) }),
        );
        let (watcher, store, _last_sync, _dir) = watcher_against(app).await;
        store.put_record(&record("kept")).unwrap();
        store.put_record(&record("gone")).unwrap();

        watcher.full_sync().await.unwrap();

        assert!(store.get_record_by_id("kept").unwrap().is_some());
        assert!(store.get_record_by_id("gone").unwrap().is_none());
    }

    #[tokio::test]
    async fn status_is_patched_once_per_generation() {
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let app = Router::new()
            .route(
                &format!("{LIST_PATH}/web/status"),
                patch(
                    |State(bodies): State<Arc<Mutex<Vec<Value>>>>, body: String| async move {
                        bodies
                            .lock()
                            .unwrap()
                            .push(serde_json::from_str(&body).unwrap());
                        Json(cr("web", 1))
                    },
                ),
            )
            .with_state(Arc::clone(&bodies));
        let (watcher, _store, _last_sync, _dir) = watcher_against(app).await;

        for generation in [1, 1, 2] {
            let cr = serde_json::from_value(cr("web", generation)).unwrap();
            watcher.handle_event(Event::Apply(cr)).await.unwrap();
        }

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2, "one patch per generation");
        assert!(
            bodies[0]["status"]["lastSyncedAt"].is_string(),
            "field name must match the CRD schema"
        );
    }
}
