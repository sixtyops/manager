import secrets
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import pytest

from .auth import complete_setup, login


def test_first_run_setup(manager, admin_password):
    with manager.client() as client:
        response = client.get("/login")
        assert response.status_code == 302
        assert response.headers["location"] == "/setup"
        assert client.get("/setup").status_code == 200

        mismatch = client.post("/setup", data={
            "new_password": admin_password,
            "confirm_password": secrets.token_urlsafe(24),
        })
        assert mismatch.status_code == 400

        assert client.post("/setup", json={
            "username": "Dev-Bench",
            "new_password": admin_password,
            "confirm_password": admin_password,
        }).status_code == 400
        complete_setup(client, admin_password)
        assert client.get("/login").status_code == 200

        response = client.post("/setup", data={
            "new_password": secrets.token_urlsafe(24),
            "confirm_password": secrets.token_urlsafe(24),
        })
        assert response.status_code == 302
        assert response.headers["location"] == "/login"

        login(client, "admin", admin_password)
        response = client.get("/api/users/me")
        assert response.status_code == 200
        assert response.json()["role"] == "admin"
        assert client.post("/api/users", json={
            "username": "dev-bench", "password": admin_password, "role": "admin",
        }).status_code == 400


def test_concurrent_first_run_setup(manager):
    ready = Barrier(2)
    passwords = [secrets.token_urlsafe(24) for _ in range(2)]

    def submit(password):
        with manager.client() as client:
            ready.wait(timeout=3)
            return client.post("/setup", data={
                "new_password": password,
                "confirm_password": password,
            }).status_code

    with ThreadPoolExecutor(max_workers=2) as workers:
        statuses = list(workers.map(submit, passwords))
    assert sorted(statuses) == [302, 303]

    with manager.client() as client:
        loser = client.post("/login", data={
            "username": "admin",
            "password": passwords[statuses.index(302)],
        })
        assert loser.status_code == 401
        login(client, "admin", passwords[statuses.index(303)])
        assert client.get("/api/users/me").json() == {"username": "admin", "role": "admin"}


def test_login_rejects_bad_password_and_authenticates_admin(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        assert client.get("/api/users/me").status_code == 401

        response = client.post("/login", data={
            "username": "admin",
            "password": secrets.token_urlsafe(24),
        })
        assert response.status_code == 401
        assert client.get("/api/users/me").status_code == 401

        login(client, "admin", admin_password)
        response = client.get("/api/users/me")
        assert response.status_code == 200
        assert response.json() == {"username": "admin", "role": "admin"}


def test_logout_revokes_the_session(manager, admin_client):
    with manager.client(cookies=admin_client.cookies) as other_client:
        assert other_client.get("/api/users/me").status_code == 200

        response = admin_client.post("/logout")
        assert response.status_code == 303
        assert response.headers["location"] == "/login"
        cookie_names = list(admin_client.cookies)
        assert not cookie_names
        assert admin_client.get("/api/users/me").status_code == 401
        assert other_client.get("/api/users/me").status_code == 401


@pytest.mark.parametrize("role", ["operator", "viewer"])
def test_non_admin_can_sign_in_but_cannot_list_users(manager, admin_client, role):
    password = secrets.token_urlsafe(24)
    response = admin_client.post("/api/users", json={
        "username": role,
        "password": password,
        "role": role,
    })
    assert response.status_code == 200
    assert admin_client.get("/api/users").status_code == 200

    with manager.client() as client:
        login(client, role, password)
        response = client.get("/api/users/me")
        assert response.status_code == 200
        assert response.json() == {"username": role, "role": role}
        assert client.get("/api/users").status_code == 403
