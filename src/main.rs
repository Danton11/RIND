use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use log::{error, info};
use rind::instance::{build_instance, InstanceConfig, RindMode};
use tracing_subscriber::{fmt, layer::SubscriberExt, util::SubscriberInitExt, Layer};

/// Directory that holds the LMDB environment. `RIND_LMDB_PATH` wins;
/// otherwise fall back to `$DATA_DIR/lmdb`.
fn get_lmdb_path() -> PathBuf {
    if let Ok(p) = std::env::var("RIND_LMDB_PATH") {
        return PathBuf::from(p);
    }
    let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(data_dir).join("lmdb")
}

fn setup_otel_layer(
) -> Option<Box<dyn tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync>> {
    #[cfg(not(feature = "otel"))]
    {
        let _ = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT");
        None
    }

    #[cfg(feature = "otel")]
    {
        use opentelemetry::trace::TracerProvider as _;
        use opentelemetry::KeyValue;
        use opentelemetry_otlp::WithExportConfig;
        use opentelemetry_sdk::trace::TracerProvider;
        use opentelemetry_sdk::Resource;

        let endpoint = match std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") {
            Ok(e) => e,
            Err(_) => return None,
        };
        println!("OpenTelemetry tracing enabled, exporting to {}", endpoint);

        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(format!("{}/v1/traces", endpoint))
            .build()
            .expect("Failed to create OTLP exporter");

        let provider = TracerProvider::builder()
            .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
            .with_resource(Resource::new(vec![KeyValue::new("service.name", "rind")]))
            .build();

        opentelemetry::global::set_tracer_provider(provider.clone());
        let tracer = provider.tracer("rind");

        let otel_filter = tracing_subscriber::EnvFilter::new("rind=trace");
        Some(Box::new(
            tracing_opentelemetry::layer()
                .with_tracer(tracer)
                .with_filter(otel_filter),
        ))
    }
}

fn setup_logging() -> Result<(), Box<dyn std::error::Error>> {
    let log_level = std::env::var("LOG_LEVEL").unwrap_or_else(|_| "info".to_string());
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(&log_level));

    let log_format = std::env::var("LOG_FORMAT").unwrap_or_else(|_| "text".to_string());
    let disable_file_logging = std::env::var("DISABLE_FILE_LOGGING")
        .unwrap_or_else(|_| "false".to_string())
        .parse::<bool>()
        .unwrap_or(false);

    let otel_layer = setup_otel_layer();

    if disable_file_logging {
        if log_format == "json" {
            tracing_subscriber::registry()
                .with(otel_layer)
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(std::io::stdout)
                        .with_target(true)
                        .with_thread_ids(true)
                        .with_file(true)
                        .with_line_number(true)
                        .with_filter(env_filter),
                )
                .init();
        } else {
            tracing_subscriber::registry()
                .with(otel_layer)
                .with(
                    fmt::layer()
                        .with_writer(std::io::stdout)
                        .with_target(true)
                        .with_thread_ids(true)
                        .with_file(true)
                        .with_line_number(true)
                        .with_ansi(true)
                        .with_filter(env_filter),
                )
                .init();
        }
        println!("Logging initialized - writing to stdout");
    } else {
        fs::create_dir_all("logs")?;
        let now: DateTime<Utc> = Utc::now();
        let timestamp = now.format("%Y-%m-%d_%H");
        let log_filename = format!("logs/rind_{}.log", timestamp);
        let file_appender =
            tracing_appender::rolling::never("logs", format!("rind_{}.log", timestamp));

        if log_format == "json" {
            tracing_subscriber::registry()
                .with(otel_layer)
                .with(
                    fmt::layer()
                        .json()
                        .with_writer(file_appender)
                        .with_target(true)
                        .with_thread_ids(true)
                        .with_file(true)
                        .with_line_number(true)
                        .with_filter(env_filter),
                )
                .init();
        } else {
            tracing_subscriber::registry()
                .with(otel_layer)
                .with(
                    fmt::layer()
                        .with_writer(file_appender)
                        .with_target(true)
                        .with_thread_ids(true)
                        .with_file(true)
                        .with_line_number(true)
                        .with_ansi(false)
                        .with_filter(env_filter),
                )
                .init();
        }

        println!("Logging initialized - writing to: {}", log_filename);
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = setup_logging() {
        eprintln!("Failed to initialize logging: {}", e);
        std::process::exit(1);
    }

    let dns_bind: SocketAddr = std::env::var("DNS_BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:12312".to_string())
        .parse()
        .expect("DNS_BIND_ADDR must be a valid socket address");
    let api_bind: SocketAddr = std::env::var("API_BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:8080".to_string())
        .parse()
        .expect("API_BIND_ADDR must be a valid socket address");
    let metrics_port = std::env::var("METRICS_PORT")
        .unwrap_or_else(|_| "9090".to_string())
        .parse::<u16>()
        .unwrap_or(9090);
    let metrics_bind: SocketAddr = format!("0.0.0.0:{}", metrics_port)
        .parse()
        .expect("metrics addr");
    let server_id =
        std::env::var("SERVER_ID").unwrap_or_else(|_| format!("dns-server-{}", std::process::id()));

    let mode = RindMode::from_env();
    info!(
        "Starting DNS server with server ID: {}, mode: {:?}",
        server_id, mode
    );

    let cfg = InstanceConfig {
        dns_bind,
        api_bind,
        lmdb_path: get_lmdb_path(),
        server_id,
        metrics_bind: Some(metrics_bind),
        mode,
    };

    let instance = match build_instance(cfg).await {
        Ok(i) => i,
        Err(e) => {
            error!("Failed to build instance: {}", e);
            std::process::exit(1);
        }
    };

    // Graceful shutdown on SIGTERM/SIGINT:
    //   1. Flip `ready` to false so `/readyz` reports fail and the kubelet
    //      readiness probe takes the pod out of rotation.
    //   2. Sleep `RIND_SHUTDOWN_DRAIN_SECS` (default 10s) so in-flight
    //      requests + the LB endpoint update can complete.
    //   3. Abort the DNS / API tasks and flush OTel spans before exit.
    let ready_for_shutdown = Arc::clone(&instance.ready);
    let shutdown = async move {
        wait_for_termination_signal().await;
        info!("Shutdown signal received; draining traffic");
        ready_for_shutdown.store(false, std::sync::atomic::Ordering::Relaxed);
        let drain_secs: u64 = std::env::var("RIND_SHUTDOWN_DRAIN_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        tokio::time::sleep(std::time::Duration::from_secs(drain_secs)).await;
    };

    tokio::select! {
        join = instance.dns_task => {
            // DNS task exited on its own — usually means the socket died.
            if let Err(e) = join {
                error!("DNS task join error: {}", e);
            }
        }
        _ = shutdown => {
            info!("Drain window complete; exiting");
        }
    }

    instance.api_task.abort();

    #[cfg(feature = "otel")]
    opentelemetry::global::shutdown_tracer_provider();
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut sigint = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
