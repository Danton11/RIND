#!/usr/bin/env bash
set -euo pipefail

# k3d setup script for RIND DNS server.
# Creates a local k3d cluster, builds the image with kubernetes+otel support,
# imports it, and deploys via Helm.
#
# Usage:
#   ./scripts/k3d-setup.sh          # full setup
#   ./scripts/k3d-setup.sh build    # rebuild and redeploy only
#   ./scripts/k3d-setup.sh teardown # destroy cluster

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

CLUSTER_NAME="${RIND_K3D_CLUSTER:-rind-dev}"
IMAGE_NAME="${RIND_IMAGE:-rind:k8s}"

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

log()  { echo -e "${GREEN}[rind-k3d]${NC} $*"; }
warn() { echo -e "${YELLOW}[rind-k3d]${NC} $*"; }
err()  { echo -e "${RED}[rind-k3d]${NC} $*" >&2; }

check_prerequisites() {
    local missing=()
    command -v docker >/dev/null 2>&1 || missing+=("docker")
    command -v k3d >/dev/null 2>&1    || missing+=("k3d")
    command -v kubectl >/dev/null 2>&1 || missing+=("kubectl")

    if [ ${#missing[@]} -gt 0 ]; then
        err "Missing required tools: ${missing[*]}"
        err "Install them before running this script."
        exit 1
    fi
}

create_cluster() {
    if k3d cluster list 2>/dev/null | grep -q "$CLUSTER_NAME"; then
        log "Cluster '$CLUSTER_NAME' already exists, skipping creation"
        return
    fi

    log "Creating k3d cluster '$CLUSTER_NAME'..."
    k3d cluster create "$CLUSTER_NAME" \
        --port "30053:30053/udp@server:0" \
        --port "30080:30080/tcp@server:0" \
        --port "30090:30090/tcp@server:0" \
        --port "31000:31000/tcp@server:0" \
        --port "31090:31090/tcp@server:0" \
        --port "31093:31093/tcp@server:0" \
        --agents 1 \
        --k3s-arg "--kubelet-arg=eviction-hard=imagefs.available<1%,nodefs.available<1%@server:0" \
        --k3s-arg "--kubelet-arg=eviction-hard=imagefs.available<1%,nodefs.available<1%@agent:0" \
        --wait

    log "Cluster created. Waiting for node readiness..."
    kubectl wait --for=condition=Ready nodes --all --timeout=60s
}

build_image() {
    # CI builds the image in an earlier, layer-cached step.
    if [ "${RIND_SKIP_BUILD:-0}" = "1" ]; then
        log "RIND_SKIP_BUILD=1, using existing image '$IMAGE_NAME'"
        return
    fi

    log "Building RIND image with kubernetes+otel features..."
    docker build \
        -t "$IMAGE_NAME" \
        --build-arg FEATURES=kubernetes,otel \
        -f "$PROJECT_DIR/docker/Dockerfile" \
        "$PROJECT_DIR"
}

import_image() {
    log "Importing image into k3d cluster..."
    k3d image import "$IMAGE_NAME" -c "$CLUSTER_NAME"
}

apply_manifests() {
    # The chart drops Grafana datasource + dashboard ConfigMaps into the
    # `monitoring` namespace so the kube-prometheus-stack Grafana sidecar
    # picks them up when (or before) the monitoring stack is installed. Make
    # sure the namespace exists so helm install doesn't fail in vanilla
    # clusters that haven't run k8s/monitoring/install.sh yet.
    kubectl create namespace monitoring --dry-run=client -o yaml | kubectl apply -f - >/dev/null

    # The chart only renders its ServiceMonitor when the CRD is present. Install
    # the bare CRD first so metrics are scraped as soon as the operator arrives.
    if ! kubectl get crd servicemonitors.monitoring.coreos.com >/dev/null 2>&1; then
        log "Installing ServiceMonitor CRD..."
        kubectl apply --server-side -f https://raw.githubusercontent.com/prometheus-operator/prometheus-operator/v0.75.0/example/prometheus-operator-crd/monitoring.coreos.com_servicemonitors.yaml
    fi

    log "Deploying RIND via Helm..."
    helm upgrade --install rind "$PROJECT_DIR/charts/rind" \
        -n rind-system --create-namespace \
        -f "$PROJECT_DIR/charts/rind/values-k3d.yaml" \
        --set tracing.enabled=true \
        --set "tracing.otlpEndpoint=http://tempo.monitoring.svc.cluster.local:4318" \
        --set metrics.serviceMonitor.enabled=true \
        --wait --timeout 90s
}

show_status() {
    echo ""
    log "=== RIND k3d Deployment Status ==="
    echo ""
    kubectl get pods -n rind-system -o wide
    echo ""
    kubectl get svc -n rind-system
    echo ""
    kubectl get dnsrecords -n rind-system 2>/dev/null || true
    echo ""
    log "=== Access Points ==="
    log "  DNS:         dig @localhost -p 30053 <name>"
    log "  API:         curl http://localhost:30080/records"
    log "  Grafana:     http://localhost:31000  (admin / rind)  [after monitoring install]"
    log "  Prometheus:  http://localhost:31090                   [after monitoring install]"
    echo ""
    log "=== Quick Test ==="
    log "  kubectl apply -f $PROJECT_DIR/k8s/examples/sample-records.yaml"
    log "  dig @localhost -p 30053 www.example.com"
}

teardown() {
    log "Deleting k3d cluster '$CLUSTER_NAME'..."
    k3d cluster delete "$CLUSTER_NAME"
    log "Cluster deleted."
}

# --- Main ---

check_prerequisites

case "${1:-setup}" in
    setup)
        create_cluster
        build_image
        import_image
        apply_manifests
        show_status
        ;;
    build)
        build_image
        import_image
        apply_manifests
        show_status
        ;;
    deploy)
        build_image
        import_image
        apply_manifests
        # rind is a Deployment by default; persistence.enabled flips it to a
        # StatefulSet. Detect whichever the chart rendered.
        kind=$(kubectl get sts,deploy -n rind-system \
            -l app.kubernetes.io/name=rind -o name 2>/dev/null | head -1)
        if [ -n "$kind" ]; then
            log "Restarting $kind to pick up new image..."
            kubectl rollout restart "$kind" -n rind-system
            kubectl rollout status "$kind" -n rind-system --timeout=90s
        else
            warn "No rind workload found to restart"
        fi
        show_status
        ;;
    teardown|destroy|delete)
        teardown
        ;;
    status)
        show_status
        ;;
    *)
        err "Unknown command: $1"
        echo "Usage: $0 [setup|build|deploy|teardown|status]"
        exit 1
        ;;
esac
