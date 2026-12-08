import os
import re
import secrets
from pathlib import Path

import pytest

from .auth import complete_setup, login
from .target import configured_target


def pytest_collection_modifyitems(items):
    for item in items:
        if not item.path.is_relative_to(Path(__file__).parent):
            continue
        marker = item.get_closest_marker("known_bug")
        if marker is None:
            continue
        reason = marker.kwargs.get("reason")
        issue = marker.kwargs.get("issue")
        if not isinstance(reason, str) or not reason.strip() or not (
            isinstance(issue, str) and re.fullmatch(r"https://github\.com/[^/]+/[^/]+/issues/\d+", issue)
        ):
            raise pytest.UsageError(f"{item.nodeid} needs a known_bug reason and a GitHub issue URL.")
        if os.environ.get("ACCEPTANCE_TARGET", "python") == "python":
            item.add_marker(pytest.mark.xfail(
                reason=f"{reason} ({issue})", strict=True, raises=marker.kwargs.get("raises"),
            ))


@pytest.fixture
def target(tmp_path):
    return configured_target(tmp_path)


@pytest.fixture
def manager(target):
    with target.start() as running:
        yield running


@pytest.fixture
def admin_password():
    return secrets.token_urlsafe(24)


@pytest.fixture
def admin_client(manager, admin_password):
    with manager.client() as client:
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        yield client
