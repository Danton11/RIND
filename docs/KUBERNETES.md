# Running RIND on Kubernetes

RIND runs natively on Kubernetes using a `DnsRecord` Custom Resource Definition.
etcd (via the K8s API) is the authoritative data store; each RIND pod maintains
a local LMDB cache for fast DNS query resolution.

## Architecture

```
Users/CI ──kubectl apply──► K8s API (etcd) ──watch stream──► RIND Pod A ──► LMDB ──► DNS
                                            ──watch stream──► RIND Pod B ──► LMDB ──► DNS
                                            ──watch stream──► RIND Pod N ──► LMDB ──► DNS
```

- **All pods are equal** — no leader, no follower, no write-forwarding
- **DNS queries** hit local LMDB only (no K8s API in the hot path)
- **Writes** go through `kubectl apply` or the REST API shim (which proxies to K8s API)
- **Consistency** is eventual (~50-200ms propagation) which matches DNS TTL semantics

## Quick Start (k3d)

```bash
# One command spins up a local cluster with RIND
./scripts/k3d-setup.sh

# Create a DNS record
kubectl apply -f k8s/examples/sample-records.yaml

# Query it
dig @localhost -p 30053 www.example.com

# Or use the REST API
curl http://localhost:30080/records
```

## Quick Start (EKS)

```bash
# Creates cluster, ECR repo, pushes image, deploys
./scripts/eks-setup.sh

# Get the NLB endpoint
kubectl get svc rind-dns -n rind-system

# Create records
kubectl apply -f k8s/examples/sample-records.yaml
```

## DnsRecord CRD

Records are declared as Kubernetes objects:

```yaml
apiVersion: dns.rind.dev/v1alpha1
kind: DnsRecord
metadata:
  name: my-web-server
  namespace: rind-system
spec:
  name: www.example.com
  ttl: 300
  class: IN
  recordData:
    type: A
    ip: "10.0.1.50"
```

Supported record types: `A`, `AAAA`, `CNAME`, `PTR`, `NS`, `MX`, `TXT`, `SOA`, `SRV`.

### Field reference

| Field | Required | Default | Description |
|-------|----------|---------|-------------|
| `spec.name` | yes | — | DNS name |
| `spec.ttl` | no | 300 | TTL in seconds (max 604800) |
| `spec.class` | no | IN | DNS class (IN, CH, HS) |
| `spec.recordData.type` | yes | — | Record type |
| `spec.recordData.ip` | A/AAAA | — | IP address |
| `spec.recordData.target` | CNAME/PTR/NS/SRV | — | Target hostname |
| `spec.recordData.preference` | MX | — | MX priority |
| `spec.recordData.exchange` | MX | — | MX exchange host |
| `spec.recordData.strings` | TXT | — | TXT string array |
| `spec.recordData.mname`, `rname` | SOA | — | Primary nameserver and contact mailbox |
| `spec.recordData.serial`, `refresh`, `retry`, `expire`, `minimum` | SOA | — | Zone serial and timers |
| `spec.recordData.priority`, `weight`, `port` | SRV | — | SRV selection fields and service port |

### Useful commands

```bash
# List all records
kubectl get dnsrecords -n rind-system

# Short form
kubectl get dr -n rind-system

# Filter by type
kubectl get dr -n rind-system -l dns.rind.dev/record-type=A

# Watch for changes
kubectl get dr -n rind-system -w
```

## Operating Modes

RIND supports two modes, controlled by the `RIND_MODE` environment variable:

| Mode | Authority | REST writes | Use case |
|------|-----------|-------------|----------|
| `standalone` (default) | LMDB | Direct to LMDB | Local dev, Docker Compose |
| `kubernetes` | etcd (CRD) | Proxy to K8s API | k3d, EKS, any K8s cluster |

In `kubernetes` mode:
- A CRD watcher syncs records from etcd → local LMDB on startup and continuously
- REST `POST`/`PUT`/`DELETE` calls create/patch/delete CRD objects via K8s API
- REST `GET` calls read from local LMDB (fast path)
- Periodic full resync every 5min as a safety net (configurable via `RIND_RESYNC_INTERVAL_SECS`)

## Helm Chart

The chart at `charts/rind/` is the only deployment path. Environment
differences live in values files:

```
charts/rind/
├── values.yaml        # Defaults
├── values-k3d.yaml    # NodePort, 2 replicas, low resources, emptyDir
├── values-eks.yaml    # NLB, StatefulSet with 10Gi PVCs, HPA, IRSA, ECR image
├── files/             # Grafana dashboards, DNS canary script
└── templates/
k8s/
├── examples/          # Sample DnsRecord objects
└── monitoring/        # Prometheus, Grafana, Loki and Tempo install
```

The setup scripts run Helm for you. To install by hand:

```bash
helm upgrade --install rind charts/rind -n rind-system --create-namespace \
  -f charts/rind/values-k3d.yaml
```

## Storage

LMDB is used as a local cache (read-only in kubernetes mode — only the watcher writes).
The same filesystem restrictions apply:

| Storage type | Works? | Examples |
|---|---|---|
| Local disk | yes | `emptyDir`, `hostPath`, `local-path-provisioner` |
| Block-level network | yes | AWS EBS, GCP PD, Azure Disk |
| File-level network | **no** | AWS EFS, NFS, CephFS |

For k3d: `emptyDir` is fine (pod restart re-syncs from etcd).
For EKS: EBS-backed PVC provides persistence across restarts (faster startup).

The PVC must be larger than `RIND_LMDB_MAP_SIZE` (1 GiB by default), otherwise
the volume can fill before LMDB reports its map as full. Volume claim templates
are immutable: to grow an existing StatefulSet, resize its PVCs, delete it with
`kubectl delete statefulset rind -n rind-system --cascade=orphan`, then run
`helm upgrade`.

## Migrating from Standalone

If you have existing records in a standalone RIND instance:

```bash
# 1. Dump records and convert to CRD YAML
./scripts/migrate-to-crd.sh http://localhost:8080 > migrated.yaml

# 2. Review the output
less migrated.yaml

# 3. Apply to the cluster
kubectl apply -f migrated.yaml

# 4. Switch to kubernetes mode (update ConfigMap or env)
# Records will be re-synced from etcd on startup
```

Or do it in one shot:
```bash
./scripts/migrate-to-crd.sh --apply http://localhost:8080
```

## Configuration

| Env var | Default | Description |
|---------|---------|-------------|
| `RIND_MODE` | `standalone` | Operating mode (`standalone` or `kubernetes`) |
| `RIND_NAMESPACE` | `rind-system` | K8s namespace to watch for CRDs |
| `RIND_RESYNC_INTERVAL_SECS` | `300` | Full resync interval (seconds) |
| `RIND_LMDB_PATH` | `./lmdb` | LMDB data directory |
| `RIND_LMDB_MAP_SIZE` | `1073741824` | LMDB address space (bytes) |
| `DNS_BIND_ADDR` | `127.0.0.1:12312` | DNS UDP listen address |
| `API_BIND_ADDR` | `127.0.0.1:8080` | REST API listen address |
| `METRICS_PORT` | `9090` | Prometheus metrics port |

## Building with Kubernetes Support

The kubernetes feature is optional and adds ~20MB to the binary (kube-rs + dependencies):

```bash
# Without kubernetes (standalone only)
cargo build --release

# With kubernetes support
cargo build --release --features kubernetes

# Docker
docker build --build-arg FEATURES=kubernetes -f docker/Dockerfile .
```

## RBAC

RIND pods need a `ClusterRole` with permissions to:
- Watch/CRUD `dnsrecords.dns.rind.dev` resources
- Update `dnsrecords/status` subresource
- Create events

See `k8s/base/clusterrole.yaml` for the full definition.
