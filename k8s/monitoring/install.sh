#!/usr/bin/env bash
set -euo pipefail

# Declarative install of the full observability stack into k3d.
# Metrics (Prometheus), Logs (Loki), Traces (Tempo), Dashboards (Grafana).
#
# Usage: ./k8s/monitoring/install.sh

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

GREEN='\033[0;32m'
NC='\033[0m'
log() { echo -e "${GREEN}[monitoring]${NC} $*"; }

# Ensure helm repos are added
log "Adding helm repos..."
helm repo add prometheus-community https://prometheus-community.github.io/helm-charts 2>/dev/null || true
helm repo add grafana https://grafana.github.io/helm-charts 2>/dev/null || true
helm repo update

# Chart versions are pinned — must match terraform/helm.tf so the two
# install paths produce the same stack.
KPS_VERSION="${KPS_VERSION:-62.7.0}"        # kube-prometheus-stack
LOKI_VERSION="${LOKI_VERSION:-7.0.0}"
PROMTAIL_VERSION="${PROMTAIL_VERSION:-6.16.6}"
TEMPO_VERSION="${TEMPO_VERSION:-1.12.0}"

# Install kube-prometheus-stack (Prometheus + Grafana + Alertmanager)
log "Installing kube-prometheus-stack ($KPS_VERSION)..."
helm upgrade --install monitoring prometheus-community/kube-prometheus-stack \
  --version "$KPS_VERSION" \
  --namespace monitoring --create-namespace \
  -f "$SCRIPT_DIR/values.yaml" \
  --wait --timeout 5m

# Install Loki (log aggregation)
log "Installing Loki ($LOKI_VERSION)..."
helm upgrade --install loki grafana/loki \
  --version "$LOKI_VERSION" \
  --namespace monitoring \
  -f "$SCRIPT_DIR/loki-values-k3d.yaml" \
  --wait --timeout 3m

# Install Promtail (ships logs to Loki)
log "Installing Promtail ($PROMTAIL_VERSION)..."
helm upgrade --install promtail grafana/promtail \
  --version "$PROMTAIL_VERSION" \
  --namespace monitoring \
  --set "config.clients[0].url=http://loki-gateway.monitoring.svc.cluster.local/loki/api/v1/push" \
  --wait --timeout 2m

# Install Tempo (distributed tracing)
log "Installing Tempo ($TEMPO_VERSION)..."
helm upgrade --install tempo grafana/tempo \
  --version "$TEMPO_VERSION" \
  --namespace monitoring \
  -f "$SCRIPT_DIR/tempo-values-k3d.yaml" \
  --wait --timeout 3m

# ServiceMonitors and dashboards are deployed by the RIND Helm chart
# (templates/servicemonitor.yaml and templates/grafana-dashboards.yaml)

# Show status
log ""
log "=== Observability Stack Installed ==="
log ""
log "  Grafana:      http://localhost:31000  (admin / rind)"
log "  Prometheus:   http://localhost:31090"
log ""
log "  Datasources (auto-provisioned by RIND Helm chart):"
log "    Prometheus  — metrics"
log "    Loki        — logs     (query: {namespace=\"rind-system\"})"
log "    Tempo       — traces   (query: {resource.service.name=\"rind\"})"
log ""
log "  All ports exposed via k3d node ports."
log ""
