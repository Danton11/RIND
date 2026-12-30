use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;

use crate::storage::LmdbStore;

#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub checks: Vec<CheckResult>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub duration_ms: f64,
}

impl HealthResponse {
    pub fn is_healthy(&self) -> bool {
        self.checks.iter().all(|c| c.status != "fail")
    }
}

/// Liveness check — is the process responsive and not deadlocked?
/// Deliberately minimal: if we can execute this handler, we're alive.
pub fn check_liveness() -> HealthResponse {
    HealthResponse {
        status: "pass",
        checks: vec![CheckResult {
            name: "process",
            status: "pass",
            message: None,
            duration_ms: 0.0,
        }],
    }
}

/// Readiness check — can this pod serve traffic?
///
/// - **lmdb**: prefix-scan of `record_count()` exercises the read path.
/// - **watcher_sync**: kubernetes-mode pods (`requires_sync`) fail until the
///   CRD watcher's first sync, so an empty cache never answers NXDOMAIN for
///   records that exist. Stale syncs (>3x resync interval) are a `warn`.
///   Standalone pods have no watcher and always pass.
/// - **ready_flag**: set to false during graceful shutdown to drain LB
///   traffic before tearing down listeners.
pub async fn check_readiness(
    store: &Arc<LmdbStore>,
    requires_sync: bool,
    last_sync_timestamp: &AtomicI64,
    ready_flag: &AtomicBool,
) -> HealthResponse {
    let mut checks = Vec::with_capacity(3);

    // Check 1: LMDB read
    let start = Instant::now();
    let lmdb_check = match store.record_count() {
        Ok(count) => CheckResult {
            name: "lmdb",
            status: "pass",
            message: Some(format!("{} records", count)),
            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
        },
        Err(e) => CheckResult {
            name: "lmdb",
            status: "fail",
            message: Some(e.to_string()),
            duration_ms: start.elapsed().as_secs_f64() * 1000.0,
        },
    };
    checks.push(lmdb_check);

    // Check 2: Watcher sync. The watcher mirrors its last successful sync
    // timestamp into the shared AtomicI64; 0 means "no sync yet".
    let last_sync = last_sync_timestamp.load(Ordering::Relaxed);
    let watcher_synced = if last_sync == 0 {
        CheckResult {
            name: "watcher_sync",
            status: if requires_sync { "fail" } else { "pass" },
            message: Some(
                if requires_sync {
                    "initial sync pending"
                } else {
                    "standalone mode (no watcher)"
                }
                .to_string(),
            ),
            duration_ms: 0.0,
        }
    } else {
        let age_secs = chrono::Utc::now().timestamp() - last_sync;
        let resync_interval: i64 = std::env::var("RIND_RESYNC_INTERVAL_SECS")
            .unwrap_or_else(|_| "300".to_string())
            .parse()
            .unwrap_or(300);
        let stale_threshold = resync_interval.saturating_mul(3);
        let (status, msg) = if age_secs > stale_threshold {
            ("warn", format!("last sync {}s ago (stale)", age_secs))
        } else {
            ("pass", format!("last sync {}s ago", age_secs))
        };
        CheckResult {
            name: "watcher_sync",
            status,
            message: Some(msg),
            duration_ms: 0.0,
        }
    };
    checks.push(watcher_synced);

    // Check 3: Ready flag (set to false during graceful shutdown).
    let is_ready = ready_flag.load(Ordering::Relaxed);
    checks.push(CheckResult {
        name: "ready_flag",
        status: if is_ready { "pass" } else { "fail" },
        message: if is_ready {
            None
        } else {
            Some("shutting down".to_string())
        },
        duration_ms: 0.0,
    });

    // Status mirrors `is_healthy()`: pass when no check failed (warns are
    // healthy — see is_healthy's contract). Any fail → fail. Otherwise pass.
    // Previously this set status to "fail" on any non-pass, which produced
    // HTTP 200 + `{"status":"fail"}` during the watcher's initial-sync
    // warning window — confusing for anyone reading the body.
    let any_fail = checks.iter().any(|c| c.status == "fail");
    HealthResponse {
        status: if any_fail { "fail" } else { "pass" },
        checks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_liveness_always_passes() {
        let resp = check_liveness();
        assert_eq!(resp.status, "pass");
        assert!(resp.is_healthy());
    }

    #[tokio::test]
    async fn test_readiness_with_healthy_store() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LmdbStore::open(dir.path()).unwrap());
        let last_sync = AtomicI64::new(0);
        let ready = AtomicBool::new(true);

        let resp = check_readiness(&store, false, &last_sync, &ready).await;
        assert_eq!(resp.status, "pass");
        assert!(resp.is_healthy());

        let lmdb_check = &resp.checks[0];
        assert_eq!(lmdb_check.name, "lmdb");
        assert_eq!(lmdb_check.status, "pass");
    }

    #[tokio::test]
    async fn test_readiness_fails_when_not_ready() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LmdbStore::open(dir.path()).unwrap());
        let last_sync = AtomicI64::new(0);
        let ready = AtomicBool::new(false);

        let resp = check_readiness(&store, false, &last_sync, &ready).await;
        assert_eq!(resp.status, "fail");
        assert!(!resp.is_healthy());
    }

    #[tokio::test]
    async fn test_readiness_warns_when_sync_is_stale() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LmdbStore::open(dir.path()).unwrap());
        // Stale: timestamp = now - (4 * 300s) where 300 is the default
        // resync interval. Threshold is 3× → 4× is past it.
        let stale_ts = chrono::Utc::now().timestamp() - 1200;
        let last_sync = AtomicI64::new(stale_ts);
        let ready = AtomicBool::new(true);

        let resp = check_readiness(&store, true, &last_sync, &ready).await;
        // is_healthy treats warn as healthy → response status pass.
        assert_eq!(resp.status, "pass");
        assert!(resp.is_healthy());
        let watcher_check = resp
            .checks
            .iter()
            .find(|c| c.name == "watcher_sync")
            .unwrap();
        assert_eq!(watcher_check.status, "warn");
    }

    #[tokio::test]
    async fn test_readiness_fails_until_first_sync_in_kubernetes_mode() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = Arc::new(LmdbStore::open(dir.path()).unwrap());
        let last_sync = AtomicI64::new(0);
        let ready = AtomicBool::new(true);

        let resp = check_readiness(&store, true, &last_sync, &ready).await;
        assert!(!resp.is_healthy());

        last_sync.store(chrono::Utc::now().timestamp(), Ordering::Relaxed);
        let resp = check_readiness(&store, true, &last_sync, &ready).await;
        assert!(resp.is_healthy());
    }
}
