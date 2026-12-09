from contextlib import contextmanager, nullcontext
from dataclasses import replace
import hashlib
import http.client
import json
import ssl
import subprocess
import sys
from time import monotonic

import pytest

from ..fakes import serve_fake_devices
from . import stage
from .dev_bench import DevBench, Radio, encode, from_environment
from .test_tachyon_selection import CONFIG, DEV_SERIAL, FAKE_IP, LocalManagerSession, recording_handler
from scripts.bench import acceptance_lock, lab_update

AP = stage.Device(FAKE_IP, "ap")
RESERVATION = "offline-round-trip"
CPE_IP = "127.0.0.2"
CPE_MAC = "02:00:00:00:02:02"
WIRELESS = "/cgi.lua/status", "wireless,zones"


def ap_access_file(tmp_path, reservation, *, serial=DEV_SERIAL):
    path = tmp_path.resolve() / "ap.env"
    path.write_text(f"AP IP: {FAKE_IP}\nAP serial: {serial}\n{reservation}")
    path.chmod(0o600)
    return path


@contextmanager
def holder(path):
    script = "from pathlib import Path; from scripts.bench.acceptance_lock import serve; import sys; sys.exit(serve(Path(sys.argv[1])))"
    with subprocess.Popen([sys.executable, "-c", script, str(path)],
                          stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0) as process:
        try:
            yield process
        finally:
            if process.poll() is None:
                process.kill()


class ManagerFake:
    def __init__(self, handler, *, managed_child=False):
        self.handler = handler
        self.children = ([{"ip": CPE_IP, "ap_ip": FAKE_IP, "mac": CPE_MAC, "auth_status": "ok"}]
                         if managed_child else [])
        self.management_reads = 0
        self.management_available = True
        self.snapshot = None
        self.ap_present = True
        self.jobs = []
        self.enforce_running = False
        self.writer_check_failed = False

    def json(self, method, path):
        if path == "/api/active-jobs":
            if self.writer_check_failed:
                raise stage.manager_login.ClientError("Writer API unavailable")
            return {"jobs": self.jobs}
        if path == "/api/config-enforce/status":
            return {"running": self.enforce_running}
        if path == "/api/settings":
            return {"settings": {key: False for key in
                                 ("schedule_enabled", "autoupdate_enabled", "config_auto_enforce")}}
        if path == "/api/aps":
            return {"aps": [{"ip": FAKE_IP, "enabled": 1}] if self.ap_present else []}
        if path == "/api/cpes":
            return {"cpes": self.children}
        if path == "/api/switches":
            return {"switches": []}
        if path == f"/api/configs/{FAKE_IP}/poll":
            body = self.handler.replies[CONFIG, ""]
            self.snapshot = {"id": 1, "ip": FAKE_IP, "config_hash": hashlib.sha256(body).hexdigest(),
                             "config_json": json.loads(body)}
            return {"success": True, **self.snapshot}
        if path == f"/api/configs/{FAKE_IP}?limit=1":
            return {"history": [self.snapshot]}
        if path == f"/api/configs/{FAKE_IP}/snapshot/1":
            return self.snapshot
        if method == "POST" and path == f"/api/configs/{CPE_IP}/poll":
            self.management_reads += 1
            if not self.management_available:
                raise stage.manager_login.ClientError("CPE read unavailable")
            return {"success": True, "config_hash": "fake-cpe-config-hash"}
        pytest.fail(f"Unexpected Manager request {method} {path}")


def set_peers(handler, *peers):
    wireless = json.loads(handler.replies[WIRELESS])
    wireless["wireless"]["peers"] = [{"ipv4": ip, "mac": mac} for ip, mac in peers]
    handler.replies[WIRELESS] = encode(wireless)


def radio_fixture(*, peer=False, lose_reply=False, requests=None):
    parent = recording_handler(DEV_SERIAL, [] if requests is None else requests)
    config = {"system": {"location": "Starting location"}}
    parent.replies[CONFIG, ""] = encode(config)
    if peer:
        set_peers(parent, (CPE_IP, CPE_MAC))
    writes = []
    dry_runs = []

    class Handler(parent):
        def do_POST(self):
            if self.path == "/cgi.lua/login":
                self.rfile.read(int(self.headers["Content-Length"]))
            if self.path not in (CONFIG, CONFIG + "?dry_run=true"):
                return super().do_POST()
            body = self.rfile.read(int(self.headers["Content-Length"]))
            if self.path == CONFIG:
                writes.append(json.loads(body)["system"]["location"])
                if not dry_runs or body != dry_runs[-1]:
                    self.reply(b'{"success":false}')
                    return
                self.replies[CONFIG, ""] = body
                if lose_reply:
                    self.close_connection = True
                    return
            else:
                dry_runs.append(body)
            self.reply(b'{"success":true}')

    return Handler, writes


def certificate_fingerprint():
    context = ssl._create_unverified_context()
    connection = http.client.HTTPSConnection(FAKE_IP, context=context, timeout=2)
    try:
        connection.connect()
        return hashlib.sha256(connection.sock.getpeercert(binary_form=True)).hexdigest()
    finally:
        connection.close()


@pytest.mark.parametrize("fault", [
    None, "unknown peer", "managed child", "wrong serial", "wrong certificate",
    "unvalidated", "firmware", "lost reply", "AP removed", "firmware writer",
    "config writer", "writer check failed", "reservation removed",
])
def test_adapter_uses_exact_ap_plan(tmp_path, fault, monkeypatch):
    handler, config_writes = radio_fixture(peer=fault == "unknown peer", lose_reply=fault == "lost reply")
    journal = tmp_path / "recovery"
    with serve_fake_devices({FAKE_IP: handler}), holder(journal) as lock:
        assert lock.stdout.readline() == b"ACQUIRED\n"
        fingerprint = "0" * 64 if fault == "wrong certificate" else certificate_fingerprint()
        radio = Radio(FAKE_IP, "other" if fault == "wrong serial" else DEV_SERIAL,
                      fingerprint, "fake-user", "fake-password")
        access = ap_access_file(tmp_path, f"AP owner reservation: {FAKE_IP} {radio.serial} {RESERVATION}\n",
                                serial=radio.serial)
        bench = DevBench(radio, lock.stdout.fileno(), lock.stdin.fileno(),
                         owner_reservation=RESERVATION, ap_access_file=access)
        bench.session = ManagerFake(handler, managed_child=fault in ("managed child", "firmware"))
        monkeypatch.setattr(stage, "READ_POLL_SECONDS", 0)
        deadline = monotonic() + 10
        def connection():
            return nullcontext(bench.session)

        late_faults = {
            "AP removed": {"ap_present": False},
            "firmware writer": {"jobs": [{"job_id": "running", "status": "running"}]},
            "config writer": {"enforce_running": True},
            "writer check failed": {"writer_check_failed": True},
        }
        if fault in late_faults or fault == "reservation removed":
            exchange = acceptance_lock.exchange

            def change_during_dispatch(read_fd, write_fd, command, data=None):
                confirmed = exchange(read_fd, write_fd, command, data)
                if confirmed and command == "audit" and data["status"] == "dispatch":
                    if fault == "reservation removed":
                        access.unlink()
                    else:
                        vars(bench.session).update(late_faults[fault])
                return confirmed

            monkeypatch.setattr(acceptance_lock, "exchange", change_during_dispatch)
            with pytest.raises(stage.Refused, match="Write completion is unknown"):
                stage.run(bench, connection=connection, plans=(stage.config_plan,))
            reservation, dispatch = map(json.loads, journal.read_text().splitlines())
            assert reservation["owner_reservation"] == RESERVATION
            assert reservation["ap"] == FAKE_IP
            assert dispatch["status"] == "dispatch"
            assert config_writes == []
            return
        if fault == "unvalidated":
            with pytest.raises(stage.Refused, match="no passing dry run"):
                bench.write(stage.Change(AP, "config write", None, None), deadline=deadline)
        elif fault == "firmware":
            set_peers(handler, (CPE_IP, CPE_MAC))
            with pytest.raises(stage.FirmwarePlanUnavailable, match="two-bank restore plan"):
                stage.run(bench, connection=connection, plans=(stage.firmware_plan,))
            state = bench.read(AP, deadline=deadline)
            change = stage.Change(AP, "firmware write", state, replace(state, active_bank=2))
            bench.validated = change
            with pytest.raises(stage.FirmwarePlanUnavailable):
                bench.write(change, deadline=deadline)
        elif fault:
            message = {
                "unknown peer": "Unknown CPE peer in AP read-back",
                "managed child": "Unknown CPE peer in Manager dev inventory",
                "wrong serial": "No approved Tachyon AP",
                "wrong certificate": "Protected AP certificate differs",
                "lost reply": "Write completion is unknown",
            }[fault]
            with pytest.raises(stage.Refused, match=message):
                stage.run(bench, connection=connection, plans=(stage.config_plan,))
        else:
            original = bench.read(AP, deadline=deadline)
            stage.run(bench, connection=connection, plans=(stage.config_plan,))
            assert bench.read(AP, deadline=deadline) == original
        if fault == "lost reply":
            assert journal.exists()
            assert config_writes == ["Manager dev acceptance"]
            return
        assert not journal.exists()
        assert config_writes == ([] if fault else ["Manager dev acceptance", "Starting location"])


@pytest.mark.parametrize(("fault", "refusal"), [
    (None, None),
    ("returns", None),
    ("missing", "read-back expired"),
    ("missing after restore", "read-back expired"),
    ("unknown", "Unknown CPE peer"),
    ("reparented", "CPE peer reparented"),
    ("identity changed", "Unknown CPE peer"),
    ("unreachable", "read-back expired"),
    ("reparented at write dispatch", "Write completion is unknown"),
    ("reparented at restore dispatch", "Write completion is unknown"),
    ("inventory MAC changed on second restore read", "Unknown CPE peer in Manager dev inventory"),
    ("reparented after restore read-back", "CPE peer reparented"),
    ("unknown with config read failure", "Unknown CPE peer in AP read-back"),
])
def test_adapter_verifies_cpe_witnesses(tmp_path, monkeypatch, fault, refusal):
    requests = []
    handler, writes = radio_fixture(peer=True, requests=requests)
    journal = tmp_path / "recovery"
    with serve_fake_devices({FAKE_IP: handler}) as fingerprint, holder(journal) as lock:
        assert lock.stdout.readline() == b"ACQUIRED\n"
        radio = Radio(FAKE_IP, DEV_SERIAL, fingerprint, "fake-user", "fake-password")
        access = ap_access_file(tmp_path, f"AP owner reservation: {FAKE_IP} {DEV_SERIAL} {RESERVATION}\n")
        bench = DevBench(radio, lock.stdout.fileno(), lock.stdin.fileno(),
                         owner_reservation=RESERVATION, ap_access_file=access)
        session = bench.session = ManagerFake(handler, managed_child=True)
        exchange = acceptance_lock.exchange
        manager_request = session.json
        read_counts = []
        elapsed = 0
        fault_at_poll = None
        rejected_config_read = None
        request_offset = None

        def witness_fault(read_fd, write_fd, command, data=None):
            nonlocal fault_at_poll, rejected_config_read, request_offset
            if command == "audit" and data["status"] == "dispatch":
                phase = "restore" if data["operation"] == "config restore" else "write"
                if fault == f"reparented at {phase} dispatch":
                    fault_at_poll = session.management_reads + 1
            if command == "audit" and data["status"] == "read-back started":
                read_counts.append(session.management_reads)
                if data["operation"] == "config write":
                    if fault in ("returns", "missing", "reparented"):
                        set_peers(handler)
                    if fault == "reparented":
                        session.children[0]["ap_ip"] = "127.0.0.3"
                    if fault == "unknown":
                        set_peers(handler, (CPE_IP, CPE_MAC), ("127.0.0.3", "02:00:00:00:02:03"))
                    if fault == "identity changed":
                        set_peers(handler, (CPE_IP, "02:00:00:00:02:03"))
                    if fault == "unreachable":
                        session.management_available = False
                    if fault == "unknown with config read failure":
                        set_peers(handler, (CPE_IP, CPE_MAC), ("127.0.0.3", "02:00:00:00:02:03"))
                        rejected_config_read = handler.replies.pop((CONFIG, ""))
                        request_offset = len(requests)
                elif fault == "missing after restore":
                    set_peers(handler)
                elif fault == "inventory MAC changed on second restore read":
                    fault_at_poll = session.management_reads + 2
            if command == "audit" and data["status"] == "read-back passed":
                assert session.management_reads - read_counts[-1] == 2
            confirmed = exchange(read_fd, write_fd, command, data)
            if (confirmed and fault == "reparented after restore read-back" and command == "audit"
                    and data == {"operation": "config restore", "status": "read-back passed"}):
                session.children[0]["ap_ip"] = "127.0.0.3"
            return confirmed

        def change_inventory_after_poll(method, path):
            response = manager_request(method, path)
            if path == f"/api/configs/{CPE_IP}/poll" and session.management_reads == fault_at_poll:
                if fault == "inventory MAC changed on second restore read":
                    session.children[0]["mac"] = "02:00:00:00:02:03"
                else:
                    session.children[0]["ap_ip"] = "127.0.0.3"
            return response

        def wait_for_peer(_seconds):
            nonlocal elapsed, rejected_config_read
            if fault == "returns":
                set_peers(handler, (CPE_IP, CPE_MAC))
            if rejected_config_read is not None:
                set_peers(handler, (CPE_IP, CPE_MAC))
                handler.replies[CONFIG, ""] = rejected_config_read
                rejected_config_read = None
            if fault in ("missing", "unreachable") or fault == "missing after restore" and len(read_counts) == 2:
                elapsed += stage.READ_BACK_SECONDS

        monkeypatch.setattr(acceptance_lock, "exchange", witness_fault)
        monkeypatch.setattr(session, "json", change_inventory_after_poll)
        monkeypatch.setattr(stage, "monotonic", lambda: monotonic() + elapsed)
        monkeypatch.setattr(stage, "sleep", wait_for_peer)
        with (pytest.raises(stage.Refused, match=refusal) if refusal else nullcontext()):
            stage.run(bench, connection=lambda: nullcontext(session), plans=(stage.config_plan,))
        restore_read_back = not refusal or fault in (
            "missing after restore", "inventory MAC changed on second restore read",
            "reparented after restore read-back",
        )
        if fault == "reparented at write dispatch":
            assert not read_counts
            assert writes == []
        else:
            assert len(read_counts) == (2 if restore_read_back else 1)
            assert writes == ["Manager dev acceptance"] + (["Starting location"] if restore_read_back else [])
        if fault == "unknown with config read failure":
            assert request_offset is not None
            assert ("GET", CONFIG) not in requests[request_offset:]
        assert bench.has_lock(stage.LOCK_PATH)
        assert journal.exists() == bool(refusal)
        verified_records = list(tmp_path.glob("verified-*"))
        assert len(verified_records) == (0 if refusal else 1)
        record = journal if refusal else verified_records[0]
        saved = json.loads(record.read_text().splitlines()[0])
        assert saved["cpe_witnesses"] == {CPE_IP: CPE_MAC.replace(":", "")}


@pytest.mark.parametrize("entry,mode,accepted", [
    ("", 0o600, False),
    (f"{FAKE_IP} {DEV_SERIAL} another-run", 0o600, False),
    (f"192.0.2.20 {DEV_SERIAL} {RESERVATION}", 0o600, False),
    (f"{FAKE_IP} other-serial {RESERVATION}", 0o600, False),
    (f"{FAKE_IP} {DEV_SERIAL} {RESERVATION}", 0o644, False),
    (f"{FAKE_IP} {DEV_SERIAL} {RESERVATION}", 0o600, True),
])
def test_adapter_requires_protected_reservation(tmp_path, monkeypatch, entry, mode, accepted):
    access = ap_access_file(tmp_path, f"AP owner reservation: {entry}\n" if entry else "")
    access.chmod(mode)
    for key, value in {
        "AP_IP": FAKE_IP,
        "AP_SERIAL": DEV_SERIAL,
        "AP_CERT_SHA256": "0" * 64,
        "AP_USER": "fake-user",
        "AP_PASS": "fake-password",
        "AP_ACCESS_FILE": str(access),
        "OWNER_RESERVATION": RESERVATION,
        "LOCK_READ_FD": "-1",
        "LOCK_WRITE_FD": "-1",
    }.items():
        monkeypatch.setenv(f"SIXTYOPS_BENCH_{key}", value)
    if accepted:
        bench = from_environment()
        assert bench.ap == AP
        assert bench.owner_reservation == RESERVATION
    else:
        with pytest.raises(stage.Refused, match="owner reservation"):
            from_environment()


def test_pending_holder_keeps_record_and_replacement_refuses(tmp_path):
    journal = tmp_path / "recovery"
    with holder(journal) as process:
        assert process.stdout.readline() == b"ACQUIRED\n"
        fds = process.stdout.fileno(), process.stdin.fileno()
        lab_update.require_lock_session(*fds)
        assert acceptance_lock.exchange(*fds, "reserve", {"snapshot": 1})
        process.stdin.close()
        with pytest.raises(subprocess.TimeoutExpired):
            process.wait(timeout=0.1)
    assert json.loads(journal.read_text()) == {"snapshot": 1}
    with holder(journal) as replacement:
        assert replacement.stdout.readline() == b""
        assert replacement.wait(timeout=2) == 1


def test_python_config_round_trip_uses_existing_api(target, admin_password, tmp_path):
    from ..auth import complete_setup, login

    handler, writes = radio_fixture()
    journal = tmp_path / "recovery"
    with (serve_fake_devices({FAKE_IP: handler}), target.start(fake_device_ips=(FAKE_IP,)) as manager,
          manager.client() as client, holder(journal) as lock):
        assert lock.stdout.readline() == b"ACQUIRED\n"
        complete_setup(client, admin_password)
        login(client, "admin", admin_password)
        client.put("/api/settings", json={
            "schedule_enabled": "false", "autoupdate_enabled": "false",
            "config_auto_enforce": "false", "timezone": "UTC", "temperature_unit": "f",
        }).raise_for_status()
        client.post("/api/aps", data={"ip": FAKE_IP, "username": "admin",
                                      "password": "fake-password"}).raise_for_status()
        radio = Radio(FAKE_IP, DEV_SERIAL, certificate_fingerprint(), "fake-user", "fake-password")
        access = ap_access_file(tmp_path, f"AP owner reservation: {FAKE_IP} {DEV_SERIAL} {RESERVATION}\n")
        bench = DevBench(radio, lock.stdout.fileno(), lock.stdin.fileno(),
                         owner_reservation=RESERVATION, ap_access_file=access)
        bench.session = LocalManagerSession(client)
        stage.run(bench, connection=lambda: nullcontext(bench.session), plans=(stage.config_plan,))
        assert client.get("/api/active-jobs").json() == {"jobs": []}
    assert writes == ["Manager dev acceptance", "Starting location"]
    assert not journal.exists()
