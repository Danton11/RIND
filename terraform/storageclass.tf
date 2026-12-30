# gp3 StorageClass for EBS-backed PVCs used by rind, Loki, and Tempo. Lives
# in terraform rather than the rind Helm chart because the StorageClass is
# cluster-scoped and consumed by other releases — owning it in the app chart
# would create install-order coupling. The chart references it by name via
# `values-eks.yaml`'s `persistence.storageClass: gp3`.
resource "kubectl_manifest" "gp3_storageclass" {
  count = var.enable_gp3_storageclass ? 1 : 0

  yaml_body = <<-YAML
    apiVersion: storage.k8s.io/v1
    kind: StorageClass
    metadata:
      name: gp3
    provisioner: ebs.csi.aws.com
    parameters:
      type: gp3
      fsType: ext4
    reclaimPolicy: Delete
    volumeBindingMode: WaitForFirstConsumer
    allowVolumeExpansion: true
  YAML

  # EBS CSI driver must exist before the StorageClass becomes usable.
  depends_on = [module.eks]
}
