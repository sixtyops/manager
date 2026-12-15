import pytest

from .auth import complete_setup, login


@pytest.mark.known_bug(
    reason="Python v1 serves monitor.html.",
    issue="https://github.com/sixtyops/manager/issues/1303",
)
def test_rust_console_and_embedded_assets(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        redirect = client.get("/", follow_redirects=False)
        assert redirect.status_code in (302, 303)
        assert redirect.headers["location"] == "/login"
        assert client.get("/api/arming/grants").status_code == 401
        public_asset = client.get("/static/app.js")
        assert public_asset.status_code == 200
        assert public_asset.headers["x-content-type-options"] == "nosniff"
        login(client, "admin", admin_password)
        assert client.get("/api/arming/grants").json() == []
        for role in ("viewer", "operator"):
            assert client.post("/api/users", json={
                "username": role, "password": admin_password, "role": role,
            }).status_code == 200
            with manager.client() as limited:
                login(limited, role, admin_password)
                assert limited.get("/api/arming/grants").status_code == 403
        page = client.get("/")
        assert page.status_code == 200
        assert page.headers["content-type"].startswith("text/html")
        assert 'src="/static/start.js"' in page.text
        assert 'href="/static/app.css"' in page.text
        for path in ("/next", "/next/"):
            redirect = client.get(path, follow_redirects=False)
            assert redirect.status_code == 308
            assert redirect.headers["location"] == "/"
        for path in ("/static/v2.css", "/static/v2.js", "/next/app.js"):
            assert client.get(path).status_code == 404
        policy = page.headers["content-security-policy"]
        assert policy == (
            "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; "
            "connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
        )
        for path, content_type in (
            ("/static/app.css", "text/css; charset=utf-8"),
            ("/static/start.js", "application/javascript; charset=utf-8"),
            ("/static/app.js", "application/javascript; charset=utf-8"),
            ("/static/favicon.svg", "image/svg+xml"),
        ):
            asset = client.get(path)
            assert asset.status_code == 200
            assert asset.headers["cache-control"] == "no-store"
            assert asset.headers["content-type"] == content_type
            assert asset.headers["x-content-type-options"] == "nosniff"
        script = client.get("/static/app.js").text
        assert "navigator.credentials.create" in script
        assert "navigator.credentials.get" in script
        assert "allowCredentials" in script
        assert "arming/keys/challenge" in script
        assert "arming/challenges" in script
        assert "firmware/rollouts/auto" in script
