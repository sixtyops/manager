"""Tests for OpenAPI documentation."""

import pytest
from fastapi.testclient import TestClient


class TestOpenAPISchema:
    """Test OpenAPI schema generation."""

    @pytest.mark.parametrize("path", ["/api/license", "/api/license/instance-id", "/api/features"])
    def test_removed_feature_routes_return_404(self, authed_client, path):
        assert authed_client.get(path).status_code == 404

    def test_removed_feature_routes_are_absent_from_openapi(self, authed_client):
        paths = authed_client.get("/openapi.json").json()["paths"]
        assert not {"/api/license", "/api/license/instance-id", "/api/features"} & paths.keys()

    @pytest.mark.parametrize(("method", "path"), [
        ("GET", "/api/auth/radius"),
        ("PUT", "/api/auth/radius"),
        ("POST", "/api/auth/radius/test"),
        ("POST", "/api/auth/radius/restart"),
        ("GET", "/api/auth/radius/status"),
        ("GET", "/api/auth/radius/users"),
        ("POST", "/api/auth/radius/users"),
        ("PUT", "/api/auth/radius/users/1"),
        ("DELETE", "/api/auth/radius/users/1"),
        ("GET", "/api/auth/radius/clients"),
        ("POST", "/api/auth/radius/clients"),
        ("PUT", "/api/auth/radius/clients/1"),
        ("DELETE", "/api/auth/radius/clients/1"),
        ("GET", "/api/auth/radius/stats"),
        ("GET", "/api/auth/radius/auth-log"),
        ("POST", "/api/auth/radius/secret-review"),
        ("POST", "/api/auth/radius/test-ldap"),
        ("GET", "/api/auth/radius/rollout"),
        ("POST", "/api/auth/radius/rollout/start"),
        ("POST", "/api/auth/radius/rollout/1/resume"),
        ("POST", "/api/auth/radius/rollout/1/cancel"),
        ("POST", "/api/auth/radius/push-to-devices"),
    ])
    def test_removed_radius_routes_return_404(self, authed_client, method, path):
        assert authed_client.request(method, path).status_code == 404

    def test_removed_radius_routes_are_absent_from_openapi(self, authed_client):
        paths = authed_client.get("/openapi.json").json()["paths"]
        assert not any(path.startswith("/api/auth/radius") for path in paths)

    def test_pyrad_is_not_imported_by_updater(self):
        from pathlib import Path
        import updater

        package = Path(updater.__file__).parent
        assert all("pyrad" not in path.read_text() for path in package.glob("*.py"))

    @pytest.mark.parametrize(("method", "path"), [
        ("GET", "/api/device-groups"),
        ("POST", "/api/device-groups"),
        ("GET", "/api/device-groups/1"),
        ("PUT", "/api/device-groups/1"),
        ("DELETE", "/api/device-groups/1"),
        ("GET", "/api/device-groups/1/resolve"),
    ])
    def test_removed_device_group_routes_return_404(self, authed_client, method, path):
        assert authed_client.request(method, path).status_code == 404

    def test_removed_device_group_routes_are_absent_from_openapi(self, authed_client):
        paths = authed_client.get("/openapi.json").json()["paths"]
        assert not any(path.startswith("/api/device-groups") for path in paths)

    def test_openapi_json_accessible(self, authed_client):
        resp = authed_client.get("/openapi.json")
        assert resp.status_code == 200
        schema = resp.json()
        assert schema["info"]["title"] == "SixtyOps Firmware Updater"
        assert "version" in schema["info"]
        assert "description" in schema["info"]

    def test_openapi_has_tags(self, authed_client):
        resp = authed_client.get("/openapi.json")
        schema = resp.json()
        tag_names = [t["name"] for t in schema.get("tags", [])]
        assert "devices" in tag_names
        assert "firmware" in tag_names
        assert "jobs" in tag_names
        assert "settings" in tag_names
        assert "auth" in tag_names

    def test_openapi_paths_have_tags(self, authed_client):
        resp = authed_client.get("/openapi.json")
        schema = resp.json()
        paths = schema.get("paths", {})
        # Spot-check a few endpoints
        ap_path = paths.get("/api/access-points", {})
        if "get" in ap_path:
            assert "devices" in ap_path["get"].get("tags", [])

    @pytest.mark.parametrize("path", [
        "/api/analytics/summary", "/api/analytics/trends",
        "/api/analytics/models", "/api/analytics/errors",
        "/api/analytics/reliability", "/api/uptime/fleet",
        "/api/reports/export/jobs", "/api/reports/update-summary",
        "/api/reports/fleet-status", "/api/quick-add",
    ])
    def test_retired_routes_return_404_and_are_absent(self, authed_client, path):
        assert authed_client.get(path, follow_redirects=False).status_code == 404
        schema = authed_client.get("/openapi.json")
        assert schema.status_code == 200
        assert path not in schema.json()["paths"]

    def test_device_export_is_retained(self, authed_client):
        assert authed_client.get("/api/reports/export/devices").status_code == 200

    def test_quick_add_absent_and_registration_paths_present(self, authed_client):
        resp = authed_client.get("/openapi.json")
        assert resp.status_code == 200
        paths = resp.json()["paths"]
        assert "/api/quick-add" not in paths
        for path in ("/api/sites", "/api/aps", "/api/devices"):
            assert "post" in paths[path]

    def test_docs_page_requires_auth(self, client):
        """Swagger UI is auth-gated; unauthenticated callers get redirected
        (HTML accept) or 401 (API accept). Avoids anonymously exposing the
        list of every API route."""
        resp = client.get("/docs", follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_docs_page_accessible_when_authed(self, authed_client):
        resp = authed_client.get("/docs")
        assert resp.status_code == 200
        # Should reference the locally-vendored Swagger UI assets, not
        # cdn.jsdelivr.net — content blockers were dropping the CDN
        # request and leaving the page blank.
        assert "/static/vendor/swagger-ui-bundle.js" in resp.text
        assert "/static/vendor/swagger-ui.css" in resp.text
        assert "jsdelivr" not in resp.text

    def test_redoc_page_requires_auth(self, client):
        resp = client.get("/redoc", follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_redoc_page_accessible_when_authed(self, authed_client):
        resp = authed_client.get("/redoc")
        assert resp.status_code == 200
        assert "/static/vendor/redoc.standalone.js" in resp.text
        assert "jsdelivr" not in resp.text

    def test_openapi_json_requires_auth(self, client):
        resp = client.get("/openapi.json", follow_redirects=False)
        assert resp.status_code in (401, 303)

    def test_all_api_routes_tagged(self, authed_client):
        """Verify that most /api/ routes have tags."""
        resp = authed_client.get("/openapi.json")
        schema = resp.json()
        untagged = []
        for path, methods in schema.get("paths", {}).items():
            if not path.startswith("/api/"):
                continue
            for method, details in methods.items():
                if method in ("get", "post", "put", "delete", "patch"):
                    if not details.get("tags"):
                        untagged.append(f"{method.upper()} {path}")
        # Allow a few untagged, but most should be tagged
        assert len(untagged) <= 5, f"Too many untagged API routes: {untagged}"

    def test_api_doc_matches_routes(self):
        """Guard `docs/api.md` against drifting from the real route table.

        Every in-schema HTTP route (and the /ws WebSocket) must have a matching
        ``### `METHOD /path` `` heading in docs/api.md, and every documented
        heading must correspond to a real route. Catches both undocumented
        endpoints and stale doc entries. The /docs, /redoc, /openapi.json meta
        endpoints are include_in_schema=False and excluded; the /static mount
        is not an APIRoute and is skipped.
        """
        import re
        from pathlib import Path

        from fastapi.routing import APIRoute
        from starlette.routing import WebSocketRoute

        from updater.app import app

        HTTP_METHODS = {"GET", "POST", "PUT", "DELETE", "PATCH"}

        def normalize(path: str) -> str:
            # Strip FastAPI path converters: {filename:path} -> {filename}
            return re.sub(r"\{([^}:]+):[^}]+\}", r"{\1}", path)

        # Documented endpoints from the Markdown reference.
        doc_path = Path(__file__).resolve().parent.parent / "docs" / "api.md"
        documented = set()
        for m in re.finditer(
            r"^###\s+`(GET|POST|PUT|DELETE|PATCH|WebSocket)\s+(\S+)`",
            doc_path.read_text(),
            re.MULTILINE,
        ):
            documented.add((m.group(1).upper(), normalize(m.group(2))))

        # Actual routes from the live app.
        actual = set()
        for route in app.routes:
            if isinstance(route, APIRoute):
                if not route.include_in_schema:
                    continue
                for method in (route.methods or set()) & HTTP_METHODS:
                    actual.add((method, normalize(route.path)))
            elif isinstance(route, WebSocketRoute):
                actual.add(("WEBSOCKET", normalize(route.path)))

        undocumented = sorted(f"{mtd} {p}" for mtd, p in actual - documented)
        stale = sorted(f"{mtd} {p}" for mtd, p in documented - actual)

        assert not undocumented, (
            "Routes missing from docs/api.md (document them, or set "
            "include_in_schema=False if intentionally internal):\n  "
            + "\n  ".join(undocumented)
        )
        assert not stale, (
            "docs/api.md documents routes that don't exist (fix or remove):\n  "
            + "\n  ".join(stale)
        )
