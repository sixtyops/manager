import os
import re
import secrets
import sys
import tempfile
from pathlib import Path

import pytest

from .auth import complete_setup, login
from .fakes import FakeTachyon, serve_fake_devices
from .rust_contracts import REQUIRED_TESTS
from .target import REPO, configured_target


def _is_rust_test_selected(nodeid, *, include_load, include_ui=False, include_hardware=False):
    return (
        nodeid in REQUIRED_TESTS
        or (include_hardware and nodeid.startswith("acceptance/hardware/"))
        or (include_load and nodeid.startswith("acceptance/load/"))
        or (include_ui and nodeid.startswith("acceptance/ui/"))
    )


def pytest_collection_modifyitems(config, items):
    include_load = os.environ.get("ACCEPTANCE_RUST_LOAD") == "1"
    include_ui = os.environ.get("ACCEPTANCE_RUST_UI") == "1"
    hardware = Path(__file__).parent / "hardware"
    include_hardware = any(Path(arg.split("::", 1)[0]).resolve().is_relative_to(hardware)
                           for arg in config.args)
    deselected = []
    for item in items:
        if not item.path.is_relative_to(Path(__file__).parent):
            continue
        if not _is_rust_test_selected(
            item.nodeid, include_load=include_load, include_ui=include_ui, include_hardware=include_hardware
        ):
            deselected.append(item)
            continue
        timeout = item.get_closest_marker("timeout")
        timeout_args = timeout.args[:1] if timeout else ()
        timeout_options = dict(timeout.kwargs) if timeout else {}
        timeout_options.update(method="signal", func_only=True)
        item.add_marker(pytest.mark.timeout(*timeout_args, **timeout_options), append=False)

        marker = item.get_closest_marker("known_bug")
        if marker is None:
            continue
        reason = marker.kwargs.get("reason")
        issue = marker.kwargs.get("issue")
        if not isinstance(reason, str) or not reason.strip() or not (
            isinstance(issue, str) and re.fullmatch(r"https://github\.com/[^/]+/[^/]+/issues/\d+", issue)
        ):
            raise pytest.UsageError(f"{item.nodeid} needs a known_bug reason and a GitHub issue URL.")

    if deselected:
        config.hook.pytest_deselected(items=deselected)
        items[:] = [item for item in items if item not in deselected]


@pytest.fixture
def target(request):
    basetemp = request.config.option.basetemp
    excluded = (REPO, Path(basetemp).resolve()) if basetemp else (REPO,)
    for location in ("/tmp", "/var/tmp"):
        root = Path(location).resolve()
        if root.is_dir() and not any(root.is_relative_to(path) for path in excluded):
            with tempfile.TemporaryDirectory(prefix="manager-acceptance-", dir=root) as workspace:
                yield configured_target(Path(workspace))
            return
    raise pytest.UsageError("Acceptance tests need a temporary directory outside the checkout and --basetemp.")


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


@pytest.fixture(params=[
    pytest.param(("127.0.0.1",), id="one-ap"),
    pytest.param(("127.1.0.2", "127.1.0.3"), id="two-aps", marks=pytest.mark.skipif(
        sys.platform == "darwin", reason="Additional loopback addresses need macOS routing setup.",
    )),
])
def fake_tachyons(request):
    devices = [
        FakeTachyon(ip=ip, firmware=f"1.0.{index}")
        for index, ip in enumerate(request.param)
    ]
    with serve_fake_devices({device.ip: device.handler() for device in devices}) as fingerprint:
        devices = [FakeTachyon(ip=device.ip, firmware=device.firmware, fingerprint=fingerprint)
                   for device in devices]
        yield devices
