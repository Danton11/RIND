# AWS Load Balancer Controller
resource "helm_release" "lb_controller" {
  name       = "aws-load-balancer-controller"
  repository = "https://aws.github.io/eks-charts"
  chart      = "aws-load-balancer-controller"
  namespace  = "kube-system"
  version    = "1.7.1"

  set {
    name  = "clusterName"
    value = var.cluster_name
  }
  set {
    name  = "serviceAccount.create"
    value = "true"
  }
  set {
    name  = "serviceAccount.name"
    value = "aws-load-balancer-controller"
  }
  set {
    name  = "serviceAccount.annotations.eks\\.amazonaws\\.com/role-arn"
    value = aws_iam_role.lb_controller.arn
  }
  set {
    name  = "region"
    value = var.region
  }
  set {
    name  = "vpcId"
    value = aws_vpc.main.id
  }

  depends_on = [module.eks]
}

# RIND itself is deployed by scripts/eks-setup.sh after `terraform apply`
# completes — terraform owns the infrastructure (cluster, ECR, monitoring
# stack, gp3 StorageClass), the app deploy is a separate step. This avoids
# the chicken-and-egg of pushing the image before the chart references it,
# and keeps a single source of truth for the helm install.

# Monitoring stack (Prometheus + Grafana). Pinned for reproducibility.
resource "helm_release" "monitoring" {
  count = var.deploy_monitoring ? 1 : 0

  name             = "monitoring"
  repository       = "https://prometheus-community.github.io/helm-charts"
  chart            = "kube-prometheus-stack"
  version          = "62.7.0"
  namespace        = "monitoring"
  create_namespace = true

  values = [file("${path.module}/../k8s/monitoring/values.yaml")]

  depends_on = [module.eks]
}

# Loki for log aggregation
resource "helm_release" "loki" {
  count = var.deploy_monitoring ? 1 : 0

  name       = "loki"
  repository = "https://grafana.github.io/helm-charts"
  chart      = "loki"
  version    = "7.0.0"
  namespace  = "monitoring"

  values = [file("${path.module}/../k8s/monitoring/loki-values.yaml")]

  depends_on = [helm_release.monitoring]
}

# Promtail for shipping logs to Loki
resource "helm_release" "promtail" {
  count = var.deploy_monitoring ? 1 : 0

  name       = "promtail"
  repository = "https://grafana.github.io/helm-charts"
  chart      = "promtail"
  version    = "6.16.6"
  namespace  = "monitoring"

  set {
    name  = "config.clients[0].url"
    value = "http://loki-gateway.monitoring.svc.cluster.local/loki/api/v1/push"
  }

  depends_on = [helm_release.loki]
}

# Tempo for distributed tracing
resource "helm_release" "tempo" {
  count = var.deploy_monitoring ? 1 : 0

  name       = "tempo"
  repository = "https://grafana.github.io/helm-charts"
  chart      = "tempo"
  version    = "1.12.0"
  namespace  = "monitoring"

  values = [file("${path.module}/../k8s/monitoring/tempo-values.yaml")]

  depends_on = [helm_release.monitoring]
}
