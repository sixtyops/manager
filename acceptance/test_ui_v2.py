import pytest

from .auth import complete_setup, login


@pytest.mark.known_bug(
    reason="Python v1 serves the legacy monitor.html UI rather than the Rust v2 /static/v2.* assets.",
    issue="https://github.com/sixtyops/manager/issues/1303",
)
def test_rust_v2_dashboard_and_embedded_assets(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        redirect = client.get("/", follow_redirects=False)
        assert redirect.status_code in (302, 303)
        assert redirect.headers["location"] == "/login"
        public_asset = client.get("/static/v2.js")
        assert public_asset.status_code == 200
        assert public_asset.headers["x-content-type-options"] == "nosniff"
        login(client, "admin", admin_password)
        page = client.get("/")
        assert page.status_code == 200
        assert page.headers["content-type"].startswith("text/html")
        for text in ("Fleet", "Firmware &amp; Rollouts", "Config Compliance",
                     "Hardware YubiKey Arming", "Global Stop", "Audit",
                     '<form method="post" action="/logout">',
                     'href="/static/v2.css"', 'src="/static/v2.js"'):
            assert text in page.text
        policy = page.headers["content-security-policy"]
        assert policy == (
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; "
            "connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
        )
        for path, content_type in (
            ("/static/v2.css", "text/css; charset=utf-8"),
            ("/static/v2.js", "application/javascript; charset=utf-8"),
            ("/static/favicon.svg", "image/svg+xml"),
        ):
            asset = client.get(path)
            assert asset.status_code == 200
            assert asset.headers["content-type"] == content_type
            assert asset.headers["x-content-type-options"] == "nosniff"
        script = client.get("/static/v2.js").text
        assert "navigator.credentials.create" in script
        assert "navigator.credentials.get" in script
        assert "residentKey: required ? 'discouraged' : 'preferred'" in script
        assert "attestation: required ? 'direct' : 'none'" in script
        assert "allowCredentials" in script
        assert "/api/standards?scope=global:all" in script
        assert "/api/arming/keys/challenge" in script
        assert "/api/arming/challenges" in script
