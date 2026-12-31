use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{extract::State, Router};
use prometheus::{Counter, CounterVec, Gauge, HistogramVec, Opts, Registry, TextEncoder};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

/// Configuration for logging setup
#[allow(dead_code)]
pub struct LogConfig {
    pub level: String,
    pub format: LogFormat,
}

/// Log output format options
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum LogFormat {
    Json,
    Text,
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: "info".to_string(),
            format: LogFormat::Json,
        }
    }
}

#[allow(dead_code)]
impl LogConfig {
    /// Create log config from environment variables
    pub fn from_env() -> Self {
        let level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
        let format = match std::env::var("LOG_FORMAT").as_deref() {
            Ok("text") => LogFormat::Text,
            Ok("json") => LogFormat::Json,
            _ => {
                // Default to JSON in production-like environments
                if std::env::var("RUST_ENV").as_deref() == Ok("production") {
                    LogFormat::Json
                } else {
                    LogFormat::Text
                }
            }
        };

        LogConfig { level, format }
    }

    /// Initialize tracing subscriber with the configured settings
    pub fn init_tracing(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let env_filter =
            EnvFilter::try_from_default_env().or_else(|_| EnvFilter::try_new(&self.level))?;

        match self.format {
            LogFormat::Json => {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(fmt::layer().json())
                    .try_init()?;
            }
            LogFormat::Text => {
                tracing_subscriber::registry()
                    .with(env_filter)
                    .with(fmt::layer().pretty())
                    .try_init()?;
            }
        }

        Ok(())
    }
}

/// Bucket bounds for `dns_query_duration_seconds`, from 5 µs to 100 ms.
///
/// The Prometheus defaults start at 5 ms. A query served from LMDB takes tens
/// of microseconds, so every one landed in that first bucket and
/// `histogram_quantile` interpolated a constant p50 of 2.5 ms and p95 of
/// 4.75 ms whatever the real latency was.
const QUERY_DURATION_BUCKETS: &[f64] = &[
    0.000_005, 0.000_01, 0.000_025, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002_5, 0.005,
    0.01, 0.025, 0.05, 0.1,
];

/// DNS-specific metrics collector
pub struct DnsMetrics {
    // Query metrics
    pub queries_total: CounterVec,
    pub query_duration: HistogramVec,
    pub queries_per_second: Gauge,

    // Response metrics
    pub responses_total: CounterVec,
    pub nxdomain_total: Counter,
    pub servfail_total: Counter,

    // System metrics
    pub server_uptime: Gauge,
    pub active_connections: Gauge,
    pub packet_errors_total: Counter,

    // Record management metrics
    pub record_operations_total: CounterVec,
    pub record_operation_duration: HistogramVec,
    pub records_created_total: Counter,
    pub records_updated_total: Counter,
    pub records_deleted_total: Counter,
    pub record_operations_failed_total: CounterVec,
    pub active_records_total: Gauge,

    // API metrics
    pub api_requests_total: CounterVec,
    pub api_request_duration: HistogramVec,
    pub api_errors_total: CounterVec,
}

impl DnsMetrics {
    /// Create a new DnsMetrics instance with all metric definitions
    pub fn new() -> Result<Self, prometheus::Error> {
        let queries_total = CounterVec::new(
            Opts::new("dns_queries_total", "Total number of DNS queries by type"),
            &["query_type", "instance"],
        )?;

        let query_duration = HistogramVec::new(
            prometheus::HistogramOpts::new(
                "dns_query_duration_seconds",
                "DNS query processing duration in seconds",
            )
            .buckets(QUERY_DURATION_BUCKETS.to_vec()),
            &["query_type", "instance"],
        )?;

        let queries_per_second = Gauge::new(
            "dns_queries_per_second",
            "Current DNS queries per second rate",
        )?;

        let responses_total = CounterVec::new(
            Opts::new(
                "dns_responses_total",
                "Total number of DNS responses by code",
            ),
            &["response_code", "instance"],
        )?;

        let nxdomain_total =
            Counter::new("dns_nxdomain_total", "Total number of NXDOMAIN responses")?;

        let servfail_total =
            Counter::new("dns_servfail_total", "Total number of SERVFAIL responses")?;

        let server_uptime =
            Gauge::new("dns_server_uptime_seconds", "DNS server uptime in seconds")?;

        let active_connections =
            Gauge::new("dns_active_connections", "Number of active DNS connections")?;

        let packet_errors_total = Counter::new(
            "dns_packet_errors_total",
            "Total number of DNS packet parsing errors",
        )?;

        // Record management metrics
        let record_operations_total = CounterVec::new(
            Opts::new(
                "record_operations_total",
                "Total number of record operations by type and status",
            ),
            &["operation", "status"],
        )?;

        let record_operation_duration = HistogramVec::new(
            prometheus::HistogramOpts::new(
                "record_operation_duration_seconds",
                "Record operation processing duration in seconds",
            ),
            &["operation"],
        )?;

        let records_created_total =
            Counter::new("records_created_total", "Total number of records created")?;

        let records_updated_total =
            Counter::new("records_updated_total", "Total number of records updated")?;

        let records_deleted_total =
            Counter::new("records_deleted_total", "Total number of records deleted")?;

        let record_operations_failed_total = CounterVec::new(
            Opts::new(
                "record_operations_failed_total",
                "Total number of failed record operations by type and error",
            ),
            &["operation", "error_type"],
        )?;

        let active_records_total = Gauge::new(
            "active_records_total",
            "Current number of active DNS records",
        )?;

        // API metrics
        let api_requests_total = CounterVec::new(
            Opts::new(
                "api_requests_total",
                "Total number of API requests by endpoint, method, and status",
            ),
            &["endpoint", "method", "status"],
        )?;

        let api_request_duration = HistogramVec::new(
            prometheus::HistogramOpts::new(
                "api_request_duration_seconds",
                "API request processing duration in seconds",
            ),
            &["endpoint", "method"],
        )?;

        let api_errors_total = CounterVec::new(
            Opts::new(
                "api_errors_total",
                "Total number of API errors by endpoint and error type",
            ),
            &["endpoint", "error_type"],
        )?;

        Ok(DnsMetrics {
            queries_total,
            query_duration,
            queries_per_second,
            responses_total,
            nxdomain_total,
            servfail_total,
            server_uptime,
            active_connections,
            packet_errors_total,
            record_operations_total,
            record_operation_duration,
            records_created_total,
            records_updated_total,
            records_deleted_total,
            record_operations_failed_total,
            active_records_total,
            api_requests_total,
            api_request_duration,
            api_errors_total,
        })
    }

    /// Register all metrics with the provided registry
    pub fn register(&self, registry: &Registry) -> Result<(), prometheus::Error> {
        registry.register(Box::new(self.queries_total.clone()))?;
        registry.register(Box::new(self.query_duration.clone()))?;
        registry.register(Box::new(self.queries_per_second.clone()))?;
        registry.register(Box::new(self.responses_total.clone()))?;
        registry.register(Box::new(self.nxdomain_total.clone()))?;
        registry.register(Box::new(self.servfail_total.clone()))?;
        registry.register(Box::new(self.server_uptime.clone()))?;
        registry.register(Box::new(self.active_connections.clone()))?;
        registry.register(Box::new(self.packet_errors_total.clone()))?;

        // Register record management metrics
        registry.register(Box::new(self.record_operations_total.clone()))?;
        registry.register(Box::new(self.record_operation_duration.clone()))?;
        registry.register(Box::new(self.records_created_total.clone()))?;
        registry.register(Box::new(self.records_updated_total.clone()))?;
        registry.register(Box::new(self.records_deleted_total.clone()))?;
        registry.register(Box::new(self.record_operations_failed_total.clone()))?;
        registry.register(Box::new(self.active_records_total.clone()))?;

        // Register API metrics
        registry.register(Box::new(self.api_requests_total.clone()))?;
        registry.register(Box::new(self.api_request_duration.clone()))?;
        registry.register(Box::new(self.api_errors_total.clone()))?;

        Ok(())
    }

    /// Record a successful record operation
    pub fn record_operation_success(&self, operation: &str, duration: f64) {
        self.record_operations_total
            .with_label_values(&[operation, "success"])
            .inc();
        self.record_operation_duration
            .with_label_values(&[operation])
            .observe(duration);

        // Update specific operation counters
        match operation {
            "create" => self.records_created_total.inc(),
            "update" => self.records_updated_total.inc(),
            "delete" => self.records_deleted_total.inc(),
            _ => {}
        }
    }

    /// Record a failed record operation
    pub fn record_operation_failure(&self, operation: &str, error_type: &str, duration: f64) {
        self.record_operations_total
            .with_label_values(&[operation, "failure"])
            .inc();
        self.record_operations_failed_total
            .with_label_values(&[operation, error_type])
            .inc();
        self.record_operation_duration
            .with_label_values(&[operation])
            .observe(duration);
    }

    /// Update the active records count
    pub fn set_active_records_count(&self, count: f64) {
        self.active_records_total.set(count);
    }

    /// Record an API request
    pub fn record_api_request(&self, endpoint: &str, method: &str, status: &str, duration: f64) {
        self.api_requests_total
            .with_label_values(&[endpoint, method, status])
            .inc();
        self.api_request_duration
            .with_label_values(&[endpoint, method])
            .observe(duration);
    }

    /// Record an API error
    pub fn record_api_error(&self, endpoint: &str, error_type: &str) {
        self.api_errors_total
            .with_label_values(&[endpoint, error_type])
            .inc();
    }
}

/// Global metrics registry and HTTP server
pub struct MetricsRegistry {
    registry: Registry,
    dns_metrics: DnsMetrics,
}

impl MetricsRegistry {
    /// Create a new metrics registry with DNS metrics
    pub fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        let dns_metrics = DnsMetrics::new()?;
        dns_metrics.register(&registry)?;

        Ok(MetricsRegistry {
            registry,
            dns_metrics,
        })
    }

    /// Get reference to DNS metrics
    pub fn dns_metrics(&self) -> &DnsMetrics {
        &self.dns_metrics
    }

    /// Get reference to the underlying Prometheus registry for registering
    /// additional collectors (e.g. watcher metrics).
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Get metrics in Prometheus text format
    pub fn gather_metrics(&self) -> Result<String, prometheus::Error> {
        let encoder = TextEncoder::new();
        let metric_families = self.registry.gather();
        encoder.encode_to_string(&metric_families)
    }
}

/// HTTP server for exposing metrics endpoint
pub struct MetricsServer {
    registry: Arc<RwLock<MetricsRegistry>>,
}

impl MetricsServer {
    /// Create a new metrics server
    pub fn new(registry: Arc<RwLock<MetricsRegistry>>) -> Self {
        MetricsServer { registry }
    }

    /// Start the metrics HTTP server on the specified address
    pub async fn start(
        &self,
        addr: SocketAddr,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let app = Router::new()
            .route("/metrics", get(metrics_handler))
            .with_state(self.registry.clone());

        let listener = TcpListener::bind(addr).await?;
        log::info!("Metrics server starting on http://{}/metrics", addr);
        axum::serve(listener, app).await?;
        Ok(())
    }
}

async fn metrics_handler(
    State(registry): State<Arc<RwLock<MetricsRegistry>>>,
) -> impl IntoResponse {
    let registry = registry.read().await;
    match registry.gather_metrics() {
        Ok(metrics) => (
            StatusCode::OK,
            [("content-type", "text/plain; version=0.0.4")],
            metrics,
        )
            .into_response(),
        Err(e) => {
            log::error!("Failed to gather metrics: {}", e);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to gather metrics",
            )
                .into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dns_metrics_creation() {
        let metrics = DnsMetrics::new();
        assert!(metrics.is_ok());
    }

    #[test]
    fn query_duration_buckets_separate_microsecond_latencies() {
        let metrics = DnsMetrics::new().unwrap();
        let histogram = metrics.query_duration.with_label_values(&["A", "test"]);
        for seconds in [0.000_02, 0.000_08, 0.000_4] {
            histogram.observe(seconds);
        }

        let families = prometheus::core::Collector::collect(&metrics.query_duration);
        let buckets = families[0].get_metric()[0].get_histogram().get_bucket();
        let count_at = |bound: f64| {
            buckets
                .iter()
                .find(|b| b.get_upper_bound() == bound)
                .unwrap()
                .get_cumulative_count()
        };
        assert_eq!(count_at(0.000_025), 1);
        assert_eq!(count_at(0.000_1), 2);
        assert_eq!(count_at(0.000_5), 3);
    }

    #[test]
    fn test_metrics_registry_creation() {
        let registry = MetricsRegistry::new();
        assert!(registry.is_ok());
    }

    #[test]
    fn test_metrics_gathering() {
        let registry = MetricsRegistry::new().unwrap();
        let metrics_text = registry.gather_metrics();
        assert!(metrics_text.is_ok());

        let text = metrics_text.unwrap();
        // Check for metrics that are always present (Gauge and Counter types)
        assert!(text.contains("dns_server_uptime_seconds"));
        assert!(text.contains("dns_nxdomain_total"));
        assert!(text.contains("dns_servfail_total"));
        assert!(text.contains("dns_packet_errors_total"));

        // Check for new record management metrics
        assert!(text.contains("records_created_total"));
        assert!(text.contains("records_updated_total"));
        assert!(text.contains("records_deleted_total"));
        assert!(text.contains("active_records_total"));
    }

    #[test]
    fn test_log_config_from_env() {
        // Test default configuration
        let config = LogConfig::default();
        assert_eq!(config.level, "info");
        matches!(config.format, LogFormat::Json);

        // Test environment variable parsing
        std::env::set_var("LOG_LEVEL", "debug");
        std::env::set_var("LOG_FORMAT", "text");
        let config = LogConfig::from_env();
        assert_eq!(config.level, "debug");
        matches!(config.format, LogFormat::Text);

        // Clean up
        std::env::remove_var("LOG_LEVEL");
        std::env::remove_var("LOG_FORMAT");
    }

    #[test]
    fn test_record_operation_metrics() {
        let metrics = DnsMetrics::new().unwrap();

        // Test successful operation recording
        metrics.record_operation_success("create", 0.1);
        metrics.record_operation_success("update", 0.05);
        metrics.record_operation_success("delete", 0.02);

        // Test failed operation recording
        metrics.record_operation_failure("create", "validation_error", 0.01);
        metrics.record_operation_failure("update", "not_found", 0.01);

        // Test active records count
        metrics.set_active_records_count(42.0);

        // Test API request recording
        metrics.record_api_request("/records", "POST", "201", 0.1);
        metrics.record_api_request("/records/123", "GET", "200", 0.05);

        // Test API error recording
        metrics.record_api_error("/records/456", "not_found");

        // Verify metrics can be gathered without error
        let registry = prometheus::Registry::new();
        assert!(metrics.register(&registry).is_ok());

        let metric_families = registry.gather();
        assert!(!metric_families.is_empty());
    }
}
