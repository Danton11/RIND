#!/usr/bin/env bash
set -euo pipefail

# Build and push the RIND image to ECR.
# Reads the ECR URL from terraform output or accepts it as an argument.
#
# Usage:
#   ./scripts/push-image.sh                          # uses terraform output
#   ./scripts/push-image.sh 123456.dkr.ecr.eu-west-2.amazonaws.com/rind  # explicit

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

GREEN='\033[0;32m'
NC='\033[0m'
log() { echo -e "${GREEN}[push-image]${NC} $*"; }

# Get ECR URI
if [ -n "${1:-}" ]; then
    ECR_URI="$1"
else
    log "Reading ECR URL from terraform output..."
    ECR_URI=$(cd "$PROJECT_DIR/terraform" && terraform output -raw ecr_repository_url 2>/dev/null) || {
        echo "Error: No ECR URL provided and terraform output not available."
        echo "Usage: $0 <ecr-repository-url>"
        exit 1
    }
fi

REGION=$(echo "$ECR_URI" | grep -o 'ecr\.[a-z0-9-]*\.' | sed 's/ecr\.//;s/\.//')
REGISTRY="${ECR_URI%%/*}"
TAG="${RIND_IMAGE_TAG:-latest}"

log "ECR:    $ECR_URI"
log "Region: $REGION"
log "Tag:    $TAG"

# Login
log "Authenticating to ECR..."
aws ecr get-login-password --region "$REGION" | docker login --username AWS --password-stdin "$REGISTRY" 2>/dev/null

# Build with kubernetes + otel features (matches the EKS deployment values).
log "Building image..."
docker build \
    -t "${ECR_URI}:${TAG}" \
    --build-arg FEATURES=kubernetes,otel \
    -f "$PROJECT_DIR/docker/Dockerfile" \
    "$PROJECT_DIR"

# Push
log "Pushing ${ECR_URI}:${TAG}..."
docker push "${ECR_URI}:${TAG}"

# Restart pods if kubectl is configured. rind is a StatefulSet on EKS
# (persistence.enabled=true), Deployment otherwise — detect either.
kind=$(kubectl get sts,deploy -n rind-system \
    -l app.kubernetes.io/name=rind -o name 2>/dev/null | head -1)
if [ -n "$kind" ]; then
    log "Restarting $kind to pick up new image..."
    kubectl rollout restart "$kind" -n rind-system
    kubectl rollout status "$kind" -n rind-system --timeout=120s
    log "Done — pods running new image."
else
    log "Done — image pushed. No rind workload found to restart."
fi
