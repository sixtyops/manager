"""Check the Rust Manager container configuration."""

from pathlib import Path

import pytest
import yaml


ROOT = Path(__file__).resolve().parent.parent
COMPOSE_PATH = ROOT / "docker-compose.yml"
DOCKERFILE_PATH = ROOT / "Dockerfile"


@pytest.fixture(scope="module")
def compose_doc():
    with COMPOSE_PATH.open() as compose_file:
        return yaml.safe_load(compose_file)


def test_compose_yaml_parses(compose_doc):
    assert "services" in compose_doc
    assert "sixtyops-mgmt" in compose_doc["services"]


def test_manager_uses_host_network_for_loopback_binding(compose_doc):
    service = compose_doc["services"]["sixtyops-mgmt"]
    assert service["network_mode"] == "host"
    assert "ports" not in service


def test_manager_has_requested_resource_limits(compose_doc):
    service = compose_doc["services"]["sixtyops-mgmt"]
    assert service["mem_limit"] == "2g"
    assert service["cpus"] == "2.0"
    assert service["pids_limit"] == 256
    assert service["tmpfs"] == ["/tmp:rw,noexec,nosuid,nodev,size=64m"]


def test_manager_environment_exposes_v2_settings(compose_doc):
    environment = compose_doc["services"]["sixtyops-mgmt"]["environment"]
    assert "MANAGER_PUBLIC_ORIGIN" in environment
    assert "MANAGER_KEY_DIR=/app/keys" in environment
    assert "MANAGER_ARMING_ATTESTATION_ROOTS_PEM" in environment
    assert "MANAGER_AUDIT_SYSLOG_ADDR" in environment
    assert "MANAGER_FIRMWARE_WORKER_ENABLED=${MANAGER_FIRMWARE_WORKER_ENABLED:-false}" in environment


def test_manager_drops_all_capabilities_and_has_no_privilege_escalation(compose_doc):
    service = compose_doc["services"]["sixtyops-mgmt"]
    assert service["cap_drop"] == ["ALL"]
    assert "cap_add" not in service
    assert "no-new-privileges:true" in service["security_opt"]


def test_manager_has_no_docker_socket_mount(compose_doc):
    volumes = compose_doc["services"]["sixtyops-mgmt"].get("volumes", [])
    assert not any("docker.sock" in volume for volume in volumes)


def test_image_runs_as_non_root_user():
    dockerfile = DOCKERFILE_PATH.read_text()
    assert "USER 10001:10001" in dockerfile
    assert "ENTRYPOINT [\"/usr/local/bin/sixtyops-manager\"]" in dockerfile
    assert "-m 0700 /app/data /app/keys" in dockerfile
    from_lines = [line for line in dockerfile.splitlines() if line.startswith("FROM ")]
    assert from_lines and all("@sha256:" in line for line in from_lines)


def test_docker_build_sources_exist_in_the_build_context():
    dockerfile = DOCKERFILE_PATH.read_text()
    ignored = (ROOT / ".dockerignore").read_text().splitlines()
    assert "COPY static/favicon.svg ./static/" in dockerfile
    assert "COPY rust/src ./rust/src" in dockerfile
    assert (ROOT / "static/favicon.svg").is_file()
    assert (ROOT / "web/src/routes/console.css").is_file()
    assert (ROOT / "web/src/routes/+page.svelte").is_file()
    assert "static/favicon.svg" not in ignored
    assert "web/src/routes/console.css" not in ignored
    assert "web/src/routes/+page.svelte" not in ignored
    assert "data/" in ignored
    assert "keys/" in ignored
    assert dockerfile.index("RUN npm run build") < dockerfile.index("cargo build")
    assert "COPY --from=console /src/web/build ./web/build" in dockerfile
    assert "MANAGER_KEY_DIR" not in dockerfile


def test_website_deploy_and_cloudfront_security_headers():
    workflow = (ROOT / ".github/workflows/deploy-website.yml").read_text()
    assert '--exclude "infra.yml"' in workflow
    assert "runs-on: ubuntu-latest" in workflow
    assert "persist-credentials: false" in workflow
    assert "${{ vars." not in workflow.split("run: |", 1)[1].split("- name: Invalidate", 1)[0]

    infra = (ROOT / "website/infra.yml").read_text()
    assert "AWS::CloudFront::ResponseHeadersPolicy" in infra
    assert "ResponseHeadersPolicyId: !Ref SecurityHeadersPolicy" in infra
    assert "FrameOption: DENY" in infra
    assert "StrictTransportSecurity:" in infra
    assert "ContentSecurityPolicy:" in infra
