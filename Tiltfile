# Tiltfile for RIND DNS server local development with k3d

allow_k8s_contexts('k3d-rind-dev')

update_settings(suppress_unused_image_warnings=['rind'])

custom_build(
    'rind',
    'docker build -f docker/Dockerfile.simple -t $EXPECTED_REF . && k3d image import $EXPECTED_REF --cluster rind-dev',
    deps=['src/', 'benches/', 'Cargo.toml', 'Cargo.lock', 'docker/Dockerfile.simple'],
    disable_push=True,
    skips_local_docker=True,
)

k8s_yaml(helm(
    'charts/rind',
    name='rind',
    namespace='rind-system',
    values=['charts/rind/values-k3d.yaml'],
    set=['image.pullPolicy=Never', 'canary.enabled=false'],
))

k8s_resource(
    'rind',
    port_forwards=['8080:8080'],
)
