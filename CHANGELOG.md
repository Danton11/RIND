# Changelog

## [Unreleased]

### Query latency histogram

- `dns_query_duration_seconds` now has buckets from 5 µs to 100 ms instead of
  the Prometheus defaults, which start at 5 ms. Queries take tens of
  microseconds, so they all fell in the first bucket and the p50 and p95
  panels showed a constant 2.5 ms and 4.75 ms. Quantiles that span the
  upgrade mix both bucket layouts until old samples age out of the range.

### REST framework + health probes (breaking)

- REST API migrated from `warp` to `axum 0.8`. Handlers are cleaner but
  axum's defaults differ from warp's in one user-visible way: requests
  with malformed JSON bodies (e.g. unparseable IP, missing required
  field) now return **422 Unprocessable Entity** instead of **400 Bad
  Request**. Same body shape, different status code.
- Health probe surface split into three endpoints: `GET /healthz` (process
  alive — always pass while the binary's running), `GET /readyz`
  (drillable readiness with `lmdb`, `watcher_sync`, `ready_flag` sub-
  checks), `GET /livez` (same as /healthz today; separate route so we
  can diverge later). The old `GET /health` route is removed. Helm chart
  probes updated; if you depend on a non-chart deployment, repoint
  `readinessProbe.httpGet.path: /readyz` and `livenessProbe: /livez`.

### OpenTelemetry distributed tracing

- New `otel` cargo feature pulls in `opentelemetry 0.27` + OTLP/HTTP +
  `tracing-opentelemetry`. Off by default; opt in with
  `cargo build --features otel`.
- Activates only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set (Tempo, Grafana
  Cloud, etc.). Filtered to `rind=trace` so kube-rs internal noise stays
  out of the trace export.
- `#[instrument]` annotations on the HTTP handlers (axum), LMDB
  read/write operations, and the CRD watcher's event loop, so traces
  cover the full read and write paths.
- Trace propagation through CRDs: REST PUT/POST writes stamp a W3C
  `traceparent` header into the CRD's `rind.dev/traceparent`
  annotation (was the trace-id-only `rind.dev/trace-id`). The watcher
  parses the full `SpanContext` back and adds an OpenTelemetry `Link`
  to its own span, so Grafana navigates between the API trace and the
  watcher trace automatically. The trace_id is also kept as an
  `origin_trace_id` field on the span for log search.

### Kubernetes deployment: helm-only, StatefulSet for persistence

- Kustomize manifests deleted. `k8s/base/` and `k8s/overlays/` are gone;
  the Helm chart at `charts/rind/` is the only deployment path. The
  chart now supplies `values-k3d.yaml` and `values-eks.yaml` overlays
  in place of kustomize overlays.
- When `persistence.enabled=true` (EKS default), the chart renders a
  `StatefulSet` with `volumeClaimTemplates` and
  `persistentVolumeClaimRetentionPolicy: { whenDeleted: Delete,
  whenScaled: Delete }` — so scale-down doesn't leak EBS volumes.
  Persistence off leaves it as a `Deployment` with `emptyDir`.
- Persistent volume size raised from 1Gi to 10Gi: 1Gi was below LMDB's
  default 1 GiB map size. Existing StatefulSets need their PVCs resized and
  the StatefulSet recreated (`--cascade=orphan`) before `helm upgrade`.
- gp3 `StorageClass` moved out of the rind chart into terraform
  (`terraform/storageclass.tf`) so Loki, Tempo, and other consumers
  don't depend on the rind chart being installed first.
- Grafana datasource and dashboard ConfigMaps are now gated on dedicated
  `grafanaSidecar.{loki,tempo,dashboards}` values (was coupled to
  `metrics.serviceMonitor.enabled`). The Loki datasource emits
  `derivedFields` so clicking a log line in Grafana jumps to the
  matching Tempo trace.
- Canary container gets a minimal hardened security context (drop ALL
  caps, no privilege escalation, RuntimeDefault seccomp). Probe
  `initialDelaySeconds` raised to 30s to cover `pip install requests`
  on container start.

### CRD watcher fixes

- The watcher no longer exits on a kube API error. Previously one failed
  initial list (e.g. 429 just after the CRD is installed) or one watch error
  stopped it for good, and the pod kept serving an empty or stale cache.
- `/readyz` fails in kubernetes mode until the first sync completes.
- Full syncs remove cached records whose CRD no longer exists, so a delete
  missed while disconnected is not served forever.
- `.status.lastSyncedAt` is populated (it was sent as `last_synced_at` and
  dropped by the API server) and patched once per spec revision.
- SRV queries are labelled `SRV` in metrics instead of `OTHER`.

### Graceful shutdown

- Process now installs a SIGTERM/SIGINT handler. On signal: flip
  `ready_flag` to false (so `/readyz` reports fail and the kubelet
  removes the pod from rotation), sleep `RIND_SHUTDOWN_DRAIN_SECS`
  (default 10), abort the listener tasks, and flush OTel spans before
  exit. Previously the binary just waited on the DNS task and never
  flushed.

### Terraform

- EBS CSI driver enabled via the EKS module with an IRSA role
  (`aws_iam_role.ebs_csi`) bound to the `ebs-csi-controller-sa`
  service account. Addon depends on the node group so the controller
  has somewhere to land.
- gp3 StorageClass deployed via `kubectl_manifest` (`enable_gp3_storageclass`
  variable, default true).
- Tempo + Promtail Helm releases. All chart versions pinned in both
  `terraform/helm.tf` and `k8s/monitoring/install.sh` (kube-prometheus-stack,
  Loki, Promtail, Tempo). The two install paths must stay in sync.
- IAM least-privilege: the AWS Load Balancer Controller role now binds
  the policy AWS publishes for it (pinned to v2.7.1) instead of
  `ElasticLoadBalancingFullAccess` + `AmazonEC2FullAccess`. The latter
  let the controller terminate arbitrary EC2 instances.
- `null_resource.push_image` and `helm_release.rind` removed from
  terraform. Image push and chart install are owned by
  `scripts/eks-setup.sh` so terraform stops needing a working docker
  daemon and ECR credentials at `apply` time. Single source of truth.
- Speculative `aws_iam_role.rind` (added "for future S3 backup")
  deleted. Re-add when the second caller shows up.

### Local CI

- `scripts/ci-local.sh` smoke step now hits `/readyz` with the new
  body shape (`status: "pass"`). Tests updated to assert 422 instead
  of 400 on malformed JSON bodies.
- `scripts/k3d-setup.sh` and `scripts/eks-setup.sh` detect whether
  rind is a `Deployment` or `StatefulSet` and run `rollout restart`
  against whichever exists. Previously hardcoded the wrong kind for
  the EKS path.
- `scripts/push-image.sh` builds with `kubernetes,otel` features (was
  `kubernetes` only) and now uses the same kind-detection for rollout
  restart. `scripts/eks-setup.sh::build_and_push` delegates to it so
  the build/push logic lives in one place.

### Kubernetes-Native Operation

RIND can now run on Kubernetes with etcd as the authoritative store and LMDB
as a local cache. All pods are equal — no leader/follower needed.

- **DnsRecord CRD** (`dns.rind.dev/v1alpha1`) — declare DNS records as K8s
  objects. Supports A, AAAA, CNAME, PTR, NS, MX, TXT with OpenAPI validation.
- **CRD watcher** (`src/watcher.rs`) — each pod watches the CRD via the K8s
  API and syncs records to its local LMDB. LIST on startup, incremental
  watch afterward, periodic full resync every 5min as a safety net.
- **REST API write shim** — in kubernetes mode, POST/PUT/DELETE proxy to the
  K8s API instead of writing LMDB directly. GET still reads from local LMDB.
- **Status subresource** — the watcher patches `.status.synced=true` and
  `.status.lastSyncedAt` after each successful sync, visible via
  `kubectl get dnsrecords`.
- **`RIND_MODE` env var** — `standalone` (default, backward-compatible) or
  `kubernetes`. Controlled via ConfigMap in K8s deployments.
- **Feature-gated build** — `cargo build --features kubernetes` adds kube-rs
  dependencies (~20MB). Without the feature, the binary is unchanged.
- **Kustomize manifests** (`k8s/`) — shared base + overlays for k3d (local)
  and EKS (production). Includes CRD, RBAC, Deployment, Services, ConfigMap.
- **k3d setup script** — `scripts/k3d-setup.sh` creates a local cluster,
  builds the image, imports it, and applies manifests.
- **EKS setup script** — `scripts/eks-setup.sh` creates an EKS cluster, ECR
  repo, pushes the image, installs EBS CSI, and deploys.
- **Migration script** — `scripts/migrate-to-crd.sh` exports standalone LMDB
  records to CRD YAML for migration to kubernetes mode.
- **Monitoring on K8s** — Prometheus + Grafana + Loki deployed via Helm with
  declarative values files (`k8s/monitoring/`). ServiceMonitors for RIND and
  canary. Dashboards auto-loaded via sidecar ConfigMap.
- **DNS canary on K8s** — runs as a pod, continuously tests DNS resolution and
  full CRUD cycles. Uses poll-based verification for eventual consistency.
- **HPA support** — tested autoscaling 2→4+ pods under CPU load.
- **Dockerfile** — accepts `--build-arg FEATURES=kubernetes` for conditional
  compilation. `imagePullPolicy: Never` in k3d overlay for imported images.

### Previous (LMDB migration)

- New `LmdbStore::put_records_batch(&[DnsRecord])` writes N records in one
  `RwTxn` and commits once. Each record still produces its own version bump
  and changelog entry, so the log stays one-entry-per-mutation — but the
  single `fdatasync` at commit amortizes across the whole batch. On btrfs,
  per-record cost drops from ~3.8 ms (single commit) to ~20 µs at batch
  size 1000 (~190× speedup). Intended for bulk-write paths; no REST caller
  yet. `put_record` now delegates to a shared `put_record_in_txn` helper.
- DNS query path reads directly from LMDB via the `records_by_name`
  secondary index. The `Arc<RwLock<DnsRecords>>` in-memory cache is gone
  along with the `DatastoreProvider` trait and its in-memory test stub;
  every read is a fresh LMDB prefix scan, and every write lands through
  a single `Arc<LmdbStore>` handle. Handlers, the server dispatch loop,
  and `build_instance` all thread the store directly. No more
  cache-coherence bug surface, no more "stub behaves like LMDB"
  assumptions in tests.
- REST handler integration tests (`tests/test_post_endpoint.rs`,
  `tests/test_put_endpoint.rs`, `tests/test_delete_endpoint.rs`,
  `tests/test_list_records_endpoint.rs`) now run against a real
  in-process RIND instance via `TestHarness::spawn()` — real sockets,
  real warp filters, real LMDB tempdir — instead of re-implementing a
  second copy of the routing on top of an in-memory stub.
- `DELETE /records/:id` now returns an empty `204 No Content` body per
  RFC 7230 §3.3.3. Previously we emitted a JSON success envelope with a
  204 status, which some strict clients reject.
- Changelog entries are now written to LMDB in the same `RwTxn` as the
  record mutation itself. Every `put_record` / `delete_record_by_id`
  commit produces exactly one `ChangelogEntry` keyed by the bumped
  version counter, tagged Create / Update / Delete. This is the write
  half of the sync protocol that secondaries will consume later.
- **Breaking**: LMDB is now the persistence backend. `JsonlFileDatastoreProvider`
  and the `dns_records.jsonl` on-disk format are gone. The DNS server opens an
  LMDB environment at `$RIND_LMDB_PATH` (or `$DATA_DIR/lmdb` as a fallback,
  created on first boot) and persists every CRUD mutation as its own LMDB
  transaction. Existing `dns_records.jsonl` files are ignored — recreate
  records through the REST API.
- `DatastoreProvider` trait reshaped around per-record operations:
  `put_record(&DnsRecord)` and `delete_record(&str)` replace the old
  bulk `save_all_records`. CRUD handlers persist first and update the
  in-memory cache only on success, so a failed write no longer leaves a
  phantom cache entry. Errors flow through a new `DatastoreError` enum
  instead of boxed `dyn Error`.
- LMDB storage scaffolding: new `src/storage.rs` module with `LmdbStore`
  handle backed by a heed environment. Five databases (`records`,
  `records_by_name`, `zones`, `changelog`, `metadata`) opened atomically.
  Transactional per-record CRUD with rolling FNV-1a-128 state hash for
  drift detection, monotonically increasing version counter, and an
  on-disk `schema_version` check that fails fast on mismatch.
- Zone model groundwork: `Zone` struct mirroring SOA fields, zone CRUD
  methods, and `find_zone_for()` longest-suffix matching so the query
  path can answer AA/REFUSED correctly once zones are wired into the
  query layer.
- RFC 4343 compliance in the storage index: names are canonicalized
  (ASCII lowercase, trailing dot stripped) on every write and lookup so
  `EXAMPLE.com.` and `example.com` hit the same slot. Stored record
  bodies keep their original case — case-preserving, case-insensitive.
- New operator doc `docs/KUBERNETES.md` covering LMDB filesystem
  requirements (block- vs file-level network storage, CSI driver check),
  cross-architecture snapshot warning, map-size tuning, and StatefulSet
  vs Deployment pod topology.
- Configurable LMDB map size via `RIND_LMDB_MAP_SIZE` env var (default
  1 GiB). Invalid values are a hard startup error — no silent fallback.
- Moved Grafana credentials to environment variables (`.env`)
- **Breaking**: DNS records now use a typed `RecordData` enum. A and AAAA records
  are both first-class; the wire-format query path filters on both name and
  qtype, returning NODATA (NOERROR, ANCOUNT=0) when a name exists but the
  requested type does not.
- CNAME records: new `RecordData::Cname { target }` variant served over both
  REST and UDP. Write path enforces RFC 2181 §10.1 — a name holding a CNAME
  cannot hold any other record type, and vice versa (409 on conflict). Wire
  encoder emits uncompressed target names per RFC 1035 §3.3.1.
- PTR records: new `RecordData::Ptr { target }` variant (type code 12, RFC
  1035 §3.3.12). Same wire shape as CNAME; no exclusivity rule, standard
  singleton `(name, type)` semantics. Zone membership (in-addr.arpa /
  ip6.arpa) is not enforced.
- NS records and multi-value RRSet support: new `RecordData::Ns { target }`
  variant (type code 2, RFC 1035 §3.3.11). Multiple NS records at the same
  name are now permitted — this is the delegation set model required for
  real DNS. The query path returns all matching records for a qtype, not
  just the first, so `dig example.com NS` emits ANCOUNT=N. RFC 2181 §5.2
  uniform-TTL rule enforced at read time via min-clamping across the RRSet.
  RFC 2181 §5 RRSet-as-set invariant enforced at write time: exact-rdata
  duplicates within an RRSet are rejected with 409.
- **Breaking (internal API)**: `packet::build_response` signature changed
  from `(query, Option<&RecordData>, u8, u32)` to `(query, &[(&RecordData,
  u32)], u8)`. Per-answer TTL lives in the slice; empty slice means
  NODATA/NXDOMAIN/FORMERR. Callers outside the crate (there are none in
  tree) will need to update.
- New write-path policy hook: `RecordData::allows_multiple()`. Returns
  `true` for NS/MX/TXT, `false` for A/AAAA/CNAME/PTR. Flip the match arm
  on A/AAAA to enable round-robin DNS if you want it.
- MX records: new `RecordData::Mx { preference, exchange }` variant (type
  code 15, RFC 1035 §3.3.9). First numeric rdata field — `preference` is
  a `u16`. Multi-value: the usual primary + fallback pattern. Clients sort
  by preference per RFC 974; server does not. Null MX (RFC 7505, exchange
  = ".") is not currently supported — the name encoder doesn't handle
  root-label names correctly.
- TXT records: new `RecordData::Txt { strings }` variant (type code 16,
  RFC 1035 §3.3.14). First collection rdata — `strings` is a `Vec<String>`,
  each element a character-string emitted with a 1-byte length prefix on
  the wire. Multi-value at the RRSet level. Two write-time validations:
  empty `strings` Vec is rejected (degenerate record), and per-string
  bytes are capped at 255 (RFC length-field limit). Users with longer
  values split manually into multiple Vec entries.
- New rdata-level validation hook: `RecordData::validate_rdata()` called
  from `DnsRecord::validate`. Currently only TXT has rules; the seam is
  there for SOA/SRV/CAA and the like.
- **Breaking**: REST API payload shape flattened. `POST /records` now takes
  `{"name","ttl","class","type":"A"|"AAAA","ip"}`. `PUT /records/{id}` takes
  partial fields plus an optional nested `"data": {"type":..., "ip":...}` —
  omit `data` to preserve the existing payload, include it to replace wholesale.
  The legacy `/update` endpoint is removed.
- **Breaking**: Record storage format switched from the custom colon format to
  JSON Lines. Default file path is now `dns_records.jsonl`. The pluggable
  `DatastoreProvider` trait is wired through startup + CRUD so alternative
  backends can slot in without touching handlers. `FileDatastoreProvider` is
  renamed to `JsonlFileDatastoreProvider`.

## [0.1.0] - 2026-04-11

Initial tagged release. Draws a line under the existing state before LMDB migration work begins.

### Added
- DNS server with UDP listener and A record resolution
- REST API for record CRUD (POST, GET, PUT, DELETE)
- File-based record persistence (`dns_records.txt`)
- Prometheus metrics endpoint per server instance
- Grafana dashboards (overview, canary, system, protocol, record management, errors)
- Loki log aggregation with structured JSON logging
- AlertManager integration
- HAProxy load balancing (DNS UDP + API HTTP) with health checks
- Primary/secondary DNS server deployment via Docker Compose
- System metrics exporter (Python) for process/container monitoring
- DNS canary monitoring script
- GitHub Actions CI (fmt, clippy, tests)
- MIT license
- Criterion benchmarks for packet parsing and response building
- Integration test suite (server-dependent, marked `#[ignore]`)
- Unit tests for packet parsing, record management, and API endpoints
- Docker dependency caching layer for faster rebuilds

### Changed
- Rewrote all documentation: removed AI-generated fluff, consolidated redundant files
- README now has real architecture description with Mermaid diagram

### Removed
- `dns_records.txt` from version control (runtime data, now gitignored)
- Redundant docs: DASHBOARDS.md, GRAFANA_METRICS_GUIDE.md, MONITORING.md, PROJECT_STRUCTURE.md
