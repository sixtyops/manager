import importlib.util
import json
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Barrier
from types import SimpleNamespace

import pytest

BENCH = Path(__file__).parents[1] / "dev-host/bench-controller"
SPEC = importlib.util.spec_from_file_location("bench_controller", BENCH / "controller.py")
controller = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(controller)
SUBMIT_SPEC = importlib.util.spec_from_file_location("bench_submit", BENCH / "submit.py")
submit = importlib.util.module_from_spec(SUBMIT_SPEC)
SUBMIT_SPEC.loader.exec_module(submit)

SOURCE_TAG_CASES = [
    ("v2.0.0", True), ("v2.0.0-dev1", True), ("v1.4.1-dev10", True),
    ("v2.0.1", False), ("v1.4.1", False), ("v2.0.0-dev", False), ("v2.0.0-rc1", False),
    ("v2.0.0\n", False), ("xv2.0.0", False), ("v2.0.0x", False), ("v2x0x0", False),
    ("2.0.0", False), ("latest", False), ("", False),
]
REQUEST = {"digest": "sha256:" + "a" * 64, "sha": "b" * 40, "tag": "v1.4.1-dev10", "request_id": "123456-1"}
ORIGINAL = "1" * 64
CANDIDATE = "2" * 64
STALE = "3" * 64
IMAGE_ID = "sha256:" + "4" * 64
CANDIDATE_IMAGE = "sha256:" + "5" * 64
BASELINE = {
    "Id": ORIGINAL, "Image": IMAGE_ID, "Name": "/sixtyops-dev",
    "State": {"Running": True},
    "Config": {"Image": controller.IMAGE + ":" + REQUEST["tag"], "Env": ["PORT=8000"]},
    "HostConfig": {"PortBindings": {"8000/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8002"}]}},
}

FAKE_CLI = r"""
import json
import os
import signal
import sys
from pathlib import Path

base = Path(sys.argv[0]).parent
db = base / "docker.json"
saved = base / "state/previous.json"
service = json.loads(db.read_text())
tool = Path(sys.argv[0]).name
args = sys.argv[1:]
key = args[0]
if key in ("container", "image", "volume"):
    key += "/" + args[1]
with (base / "commands.log").open("a") as log:
    log.write(json.dumps([tool, *args]) + "\n")

if tool == "gh":
    if "--help" in args:
        print("--signer-digest")
    elif service.get("gh_fail"):
        sys.exit(1)
    elif "--format" in args:
        print(json.dumps(service["attestations"]))
    sys.exit(0)
if tool == "setup-hook":
    mode, _, _, run_id, *counts = args
    state = json.loads(saved.read_text())
    name = "sixtyops-bench-" + mode
    assert state == {"setup_container": name, "candidate_image_id": service["candidate_image"],
                     "run_id": run_id}
    assert any(data["Name"] == "/sixtyops-dev" and data["State"]["Running"]
               for data in service["containers"].values())
    if mode == "preflight" and service.get("setup_status"):
        sys.exit(service["setup_status"])
    if mode == service.get("interrupt_setup"):
        cid = "a" * 64
        service["containers"][cid] = {
            "Id": cid, "Name": "/" + name, "Image": service["candidate_image"],
            "State": {"Running": False, "Status": "created"},
            "Config": {"Labels": {"com.sixtyops.bench.run": run_id}},
        }
        db.write_text(json.dumps(service))
        os.kill(os.getpid(), signal.SIGKILL)
    cid = "a" * 64
    temp = saved.with_suffix(".tmp")
    temp.write_text(json.dumps({**state, "setup_container_id": cid}))
    temp.replace(saved)
    if mode == service.get("lose_setup_lookup"):
        service["fail_setup_lookup"] = "/" + name
        db.write_text(json.dumps(service))
        sys.exit(45)
    if mode == "preflight" and service.get("incompatible_host"):
        print("untrusted error details", file=sys.stderr)
        sys.exit(43)
    if mode == "fixture-setup":
        assert counts in (["100"], ["200"])
        print(json.dumps({"storage_verified": True, "cgroup_peak_bytes": 1024, "host_rss_kib": {
            "baseline": 15, "final": 20, "sampled_max": 22, "high_water": 24,
        }}))
    sys.exit(0)
if tool == "timeout":
    name, count, _ = args[-3:]
    state = json.loads(saved.read_text())
    assert state["memory_probes"] == {name: None}
    assert name == f"bench-{state['run_id']}-memory-{count}"
    if service.get("hook_status") in (42, 48):
        sys.exit(service["hook_status"])
    probe = {
        "Id": service["probe_id"], "Name": "/" + name, "Image": service["candidate_image"],
        "State": {"Running": False}, "Config": {"Labels": {"com.sixtyops.bench.run": state["run_id"]}},
    }
    if service.get("probe_deferred"):
        service["deferred_probe"] = probe
    else:
        service["containers"][probe["Id"]] = probe
    db.write_text(json.dumps(service))
    if service.get("fail_second_probe") and count == "200":
        sys.exit(1)
    count = int(count)
    row = {"configs": count, "successful_fetches": count, "stored_snapshots": count,
           "retained_rss_mb": count / 10, "peak_rss_mb": count / 5, "allocation_growth_mb": 2}
    print(service.get("hook_output", json.dumps({f"memory_{count}": row})))
    sys.exit(service.get("hook_status", 0))

containers = service["containers"]
volumes = service["volumes"]
status = 0
if key == "info":
    print(json.dumps(service["security"]))
elif key == "image/inspect":
    if ".Config.Volumes" in args[-2]:
        print(json.dumps(service.get("declared_volumes")))
    else:
        print(service["candidate_image"])
elif key == "container/ls":
    if args[-1].startswith("id="):
        cid = args[-1].removeprefix("id=")
        if cid in containers:
            print(cid)
    else:
        name = args[-1].removeprefix("name=^").removesuffix("$")
        if name == service.get("fail_setup_lookup"):
            sys.exit(1)
        print("\n".join(cid for cid, data in containers.items() if data["Name"] == name))
        deferred = service.get("deferred_probe")
        if deferred and deferred["Name"] == name:
            service["probe_deferred"] -= 1
            if service["probe_deferred"] == 0:
                containers[deferred["Id"]] = service.pop("deferred_probe")
elif key == "container/inspect":
    matches = [data for cid, data in containers.items() if args[2] in (cid, data["Name"][1:])]
    if not matches or service.get("fail_inspect") == args[2]:
        sys.exit(1)
    print(json.dumps(matches))
elif key == "stop":
    assert saved.is_file()
    if not service.get("stop_deferred"):
        containers[args[-1]]["State"]["Running"] = False
    status = service.get("stop_status", 0)
elif key == "wait":
    assert saved.is_file()
    if containers[args[-1]]["State"]["Running"]:
        sys.exit(1)
    print(137)
elif key == "rename":
    assert saved.is_file()
    containers[args[1]]["Name"] = "/" + args[2]
    if args[2] == "sixtyops-dev-rollback":
        status = service.get("rename_status", 0)
elif key == "start":
    status = service.get("start_status", 0)
    containers[args[1]]["State"]["Running"] = not status
elif key == "rm":
    if service.get("keep_container") == args[-1]:
        status = 1
    else:
        del containers[args[-1]]
        print(args[-1])
elif key == "exec":
    assert containers[args[1]]["State"]["Running"]
elif key == "volume/create":
    assert args[-1] in json.loads(saved.read_text())["volumes"]
    volumes.setdefault(args[-1], args[args.index("--label") + 1])
elif key == "volume/inspect":
    label = volumes[args[-1]].split("=", 1)
    print(json.dumps(dict([label])))
elif key == "volume/ls":
    print("\n".join(vol for vol, label in volumes.items() if label == args[-1].removeprefix("label=")))
elif key == "volume/rm":
    if args[-1] == service.get("keep_volume"):
        status = 1
    else:
        del volumes[args[-1]]
elif key == "run":
    cid = service["candidate_id"]
    label = args[args.index("--label") + 1].split("=", 1)
    containers[cid] = {
        "Id": cid, "Image": service["candidate_image"], "Name": "/sixtyops-dev",
        "State": {"Running": True}, "Config": {"Labels": dict([label])},
    }
    print(cid)
elif key != "pull":
    raise AssertionError(args)
db.write_text(json.dumps(service))
sys.exit(status)
"""


def verified_source(**changes):
    return {"verificationResult": {"statement": {
        "predicateType": controller.SOURCE_PREDICATE,
        "predicate": {"tag": REQUEST["tag"], "sha": REQUEST["sha"]},
        "subject": [{"name": controller.IMAGE, "digest": {"sha256": REQUEST["digest"][7:]}}],
        **changes,
    }}}


@pytest.fixture
def host(tmp_path, monkeypatch):
    root = tmp_path / "state"
    spool = tmp_path / "spool"
    root.mkdir(mode=0o700)
    spool.mkdir()
    spool.chmod(0o1730)
    (spool / ".claim").mkdir(mode=0o700)
    results = spool / "results"
    results.mkdir()
    results.chmod(0o750)
    monkeypatch.setattr(controller, "ROOT", root)
    monkeypatch.setattr(controller, "PENDING_RESULT", root / "result-pending.json")
    monkeypatch.setattr(controller, "SPOOL", spool)
    monkeypatch.setattr(controller, "ROOT_UID", os.getuid())
    monkeypatch.setattr(controller.pwd, "getpwnam", lambda user: SimpleNamespace(pw_uid=os.getuid()))
    monkeypatch.setattr(controller, "check_hook", lambda: None)
    monkeypatch.setattr(controller, "check_storage_verifier", lambda: None)
    mount_info = Path("/proc/self/mountinfo")
    mount = f"1 2 0:1 / {spool} rw - tmpfs tmpfs rw"
    read_text = Path.read_text
    monkeypatch.setattr(Path, "read_text", lambda path, *args, **kwargs:
                        mount if path == mount_info else read_text(path, *args, **kwargs))
    storage = SimpleNamespace(f_blocks=256, f_frsize=4096, f_files=64)
    monkeypatch.setattr(controller.os, "statvfs", lambda path: storage)
    for tool in ("docker", "gh", "timeout"):
        executable = tmp_path / tool
        executable.write_text(f"#!{sys.executable}\n" + FAKE_CLI)
        executable.chmod(0o755)
        monkeypatch.setattr(controller, tool.upper(), str(executable))
    setup_hook = tmp_path / "setup-hook"
    setup_hook.write_text(f"#!{sys.executable}\n" + FAKE_CLI)
    setup_hook.chmod(0o755)
    monkeypatch.setattr(controller, "HOOK", setup_hook)
    setup_hook.with_name("rust-memory-probe").touch()
    monkeypatch.setattr(controller, "PREFLIGHT_HELPER", setup_hook)
    trusted_path = controller.trusted_path
    monkeypatch.setattr(controller, "trusted_path", lambda path, kind, mode:
                        path.lstat() if path in (setup_hook, *setup_hook.parents)
                        else trusted_path(path, kind, mode))
    db = tmp_path / "docker.json"
    db.write_text(json.dumps({
        "containers": {ORIGINAL: BASELINE}, "volumes": {}, "candidate_id": CANDIDATE,
        "candidate_image": CANDIDATE_IMAGE, "probe_id": STALE, "security": ["name=seccomp,profile=builtin", "name=userns"],
        "attestations": [verified_source()],
    }))
    log = tmp_path / "commands.log"
    log.touch()
    return SimpleNamespace(db=db, log=log, state=root / "previous.json", request=spool / "request.json",
                           results=results, storage=storage)


def setup_docker(host, **changes):
    host.db.write_text(json.dumps({**json.loads(host.db.read_text()), **changes}))


def commands(host, tool="docker"):
    return [entry[1:] for line in host.log.read_text().splitlines()
            if (entry := json.loads(line))[0] == tool]


def interrupt_run(host, *, running_candidate=True):
    run_id = "f" * 32
    volumes = [f"bench-{run_id}-{i}" for i in range(3)]
    controller.record_state({
        "container_id": ORIGINAL, "image_id": IMAGE_ID, "candidate_image_id": CANDIDATE_IMAGE,
        "run_id": run_id, "volumes": volumes,
    })
    containers = {
        ORIGINAL: {**BASELINE, "Name": "/sixtyops-dev-rollback", "State": {"Running": False}},
    }
    if running_candidate:
        containers[CANDIDATE] = {
            "Id": CANDIDATE, "Image": CANDIDATE_IMAGE, "Name": "/sixtyops-dev",
            "State": {"Running": True}, "Config": {"Labels": {controller.RUN_LABEL: run_id}},
        }
    setup_docker(host, containers=containers, volumes={v: f"{controller.RUN_LABEL}={run_id}" for v in volumes})
    return volumes


def test_incompatible_probe_host_leaves_dev_service_running(host, capsys):
    setup_docker(host, incompatible_host=True)

    with pytest.raises(controller.BenchError, match="host preflight failed") as failure:
        controller.run_candidate(REQUEST)
    controller.print_failure(failure.value)
    assert capsys.readouterr().err == (
        "bench controller failed: memory probe host preflight failed (missing host counter)\n"
    )

    assert [args[0] for args in commands(host, "setup-hook")] == ["preflight"]
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not any(args[0] == "stop" for args in commands(host))
    controller.restore()
    assert not host.state.exists()


@pytest.mark.parametrize("status", ["created", "exited"])
def test_setup_recovery_keeps_record_until_late_create(host, status):
    setup_docker(host, setup_status=1)
    with pytest.raises(controller.BenchError, match="host preflight failed"):
        controller.run_candidate(REQUEST)
    saved = host.state.read_text()

    with pytest.raises(controller.BenchError, match="setup container creation is still unconfirmed"):
        controller.restore()
    assert host.state.read_text() == saved
    state = json.loads(saved)
    setup_id = "a" * 64
    setup_docker(host, containers={
        ORIGINAL: BASELINE,
        setup_id: {
            "Id": setup_id, "Name": "/" + state["setup_container"], "Image": CANDIDATE_IMAGE,
            "State": {"Running": False, "Status": status},
            "Config": {"Labels": {controller.RUN_LABEL: state["run_id"]}},
        },
    })

    controller.restore()

    assert not host.state.exists()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert [args for args in commands(host) if args[0] == "rm"] == [["rm", setup_id]]
    assert not any(args[0] == "stop" for args in commands(host))


def test_setup_recovery_clears_record_when_create_did_not_start(host):
    setup_docker(host, setup_status=controller.HOOK_NO_CREATE)
    with pytest.raises(controller.BenchError, match="host preflight failed"):
        controller.run_candidate(REQUEST)

    assert not host.state.exists()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not any(args[0] == "stop" for args in commands(host))


def test_setup_journal_write_failure_blocks_hook_and_service_stop(host, monkeypatch):
    def fail_record(state):
        raise OSError("setup journal write failed")

    monkeypatch.setattr(controller, "record_state", fail_record)
    with pytest.raises(OSError, match="setup journal write failed"):
        controller.run_candidate(REQUEST)

    assert not host.state.exists()
    assert not commands(host, "setup-hook")
    assert not any(args[0] == "stop" for args in commands(host))


@pytest.mark.parametrize("mode", ["preflight", "fixture-setup"])
def test_next_request_recovers_when_setup_lookup_fails_after_removal(host, mode, monkeypatch):
    name = controller.SETUP_NAMES[mode]
    cid = "a" * 64
    setup_docker(host, lose_setup_lookup=mode)
    with pytest.raises(controller.BenchError, match="setup cleanup failure"):
        controller.run_candidate(REQUEST)
    saved = host.state.read_text()
    assert json.loads(saved)["setup_container_id"] == cid
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    with pytest.raises(controller.BenchError, match="Docker container ls failed"):
        controller.restore()
    assert host.state.read_text() == saved
    assert not any(args[0] == "stop" for args in commands(host))

    setup_docker(host, lose_setup_lookup=None, fail_setup_lookup=None)
    host.request.write_text(json.dumps(REQUEST))
    monkeypatch.setattr(sys, "argv", ["controller", str(host.request)])
    before = len(commands(host))
    assert controller.main() == 0
    assert [args[-1] for args in commands(host)[before:] if args[:2] == ["container", "ls"]][:3] == [
        f"name=^/{name}$", f"name=^/{name}$", f"id={cid}",
    ]
    controller.restore()
    assert (host.results / f"{REQUEST['request_id']}.result.json").is_file()


@pytest.mark.parametrize("renamed", [False, True])
def test_setup_recovery_preserves_record_when_identity_differs(host, renamed):
    name = controller.SETUP_NAMES["preflight"]
    run_id = "b" * 32
    known_id = "a" * 64
    state = {"setup_container": name, "setup_container_id": known_id,
             "run_id": run_id, "candidate_image_id": CANDIDATE_IMAGE}
    controller.record_state(state)
    cid = known_id if renamed else STALE
    setup_docker(host, containers={
        ORIGINAL: BASELINE,
        cid: {"Id": cid, "Name": "/renamed" if renamed else f"/{name}",
              "Image": CANDIDATE_IMAGE, "Config": {"Labels": {controller.RUN_LABEL: run_id}}},
    })

    with pytest.raises(controller.BenchError, match="identity changed|different container"):
        controller.restore()

    assert json.loads(host.state.read_text()) == state
    assert not any(args[0] in ("rm", "stop") for args in commands(host))


@pytest.mark.parametrize("mode", ["preflight", "fixture-setup"])
def test_next_request_recovers_interrupted_probe_setup(host, mode, monkeypatch):
    setup_id = "a" * 64
    setup_docker(host, interrupt_setup=mode, keep_container=setup_id)
    host.request.write_text(json.dumps(REQUEST))
    monkeypatch.setattr(sys, "argv", ["controller", str(host.request)])
    with pytest.raises(controller.BenchError, match="setup failed|preflight failed"):
        controller.main()
    assert json.loads(host.state.read_text())["setup_container"] == controller.SETUP_NAMES[mode]
    assert setup_id in json.loads(host.db.read_text())["containers"]

    setup_docker(host, interrupt_setup=None)
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    with pytest.raises(controller.BenchError, match="Docker rm failed"):
        controller.main()
    assert host.state.exists()
    assert not any(args[0] == "stop" for args in commands(host))
    assert json.loads(host.db.read_text())["containers"][ORIGINAL] == BASELINE

    setup_docker(host, keep_container=None)
    host.request.write_text(json.dumps({**REQUEST, "request_id": "123456-2"}))
    monkeypatch.setattr(sys, "argv", ["controller", str(host.request)])
    assert controller.main() == 0
    assert setup_id not in json.loads(host.db.read_text())["containers"]
    docker = commands(host)
    first_stop = next(index for index, args in enumerate(docker) if args[0] == "stop")
    assert docker[:first_stop].count(["rm", setup_id]) == 2
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    assert controller.main() == 0
    assert (host.results / "123456-2.result.json").is_file()


def test_request_validation_is_strict():
    assert controller.validate_request(REQUEST) == REQUEST
    for bad in ({"command": "id"}, {"digest": "sha256:" + "A" * 64}, {"sha": "b" * 39},
                {"request_id": "not-a-run"}):
        with pytest.raises(ValueError):
            controller.validate_request({**REQUEST, **bad})


@pytest.mark.parametrize(("tag", "accepted"), SOURCE_TAG_CASES)
def test_request_accepts_only_supported_source_tags(tag, accepted):
    request = {**REQUEST, "tag": tag}
    if accepted:
        assert controller.validate_request(request) == request
    else:
        with pytest.raises(ValueError, match="invalid request tag"):
            controller.validate_request(request)


def test_result_publication_binds_request_and_retires_previous_results(host, monkeypatch):
    old = host.results / "old.result.json"
    old.write_text("{}")
    foreign = host.request.parent / "foreign.result.json"
    foreign.symlink_to(old)
    controller.run_candidate(REQUEST)
    pending = json.loads(controller.PENDING_RESULT.read_text())
    assert pending["run_id"] == json.loads(host.state.read_text())["run_id"]
    assert controller.PENDING_RESULT.stat().st_mode & 0o777 == 0o600
    published = host.results / f"{REQUEST['request_id']}.result.json"
    assert not published.exists()

    read_text = Path.read_text
    with monkeypatch.context() as patch:
        patch.setattr(Path, "read_text", lambda path, *args, **kwargs:
                      "" if path == Path("/proc/self/mountinfo") else read_text(path, *args, **kwargs))
        with pytest.raises(controller.BenchError, match="request spool must be a tmpfs"):
            controller.restore()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()
    assert controller.PENDING_RESULT.exists()
    assert not published.exists()
    assert old.exists()
    assert list((controller.SPOOL / ".claim").iterdir()) == []

    controller.restore()

    assert pending["storage_verified"] is True
    assert json.loads(published.read_text()) == {
        key: value for key, value in pending.items() if key not in {"run_id", "storage_verified"}
    }
    assert not old.exists()
    assert foreign.is_symlink()
    assert not controller.PENDING_RESULT.exists()


def test_failed_second_probe_leaves_no_pending_result(host):
    setup_docker(host, fail_second_probe=True)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    assert len(commands(host, "timeout")) == 2
    controller.restore()
    assert not controller.PENDING_RESULT.exists()
    assert not list(host.results.glob("*.result.json"))


@pytest.mark.parametrize("output", [
    pytest.param(" " * 8193, id="oversized"),
    pytest.param('{"memory_100": {}, "memory_100": {}}', id="duplicate-key"),
    pytest.param('{"memory_200": {}}', id="wrong-size"),
])
def test_invalid_hook_output_still_cleans_probe(host, output):
    setup_docker(host, hook_output=output)
    with pytest.raises(controller.BenchError, match="result|memory row"):
        controller.run_candidate(REQUEST)
    assert json.loads(host.state.read_text())["memory_probes"] == {}
    assert not controller.PENDING_RESULT.exists()


def test_failed_restore_blocks_publication_and_new_request(host):
    controller.run_candidate(REQUEST)
    setup_docker(host, start_status=1)
    with pytest.raises(controller.BenchError, match="service restore"):
        controller.restore()
    assert controller.PENDING_RESULT.exists()
    assert not list(host.results.glob("*.result.json"))
    host.request.write_text(json.dumps({**REQUEST, "request_id": "123456-2"}))
    controller.process_request(host.request)
    assert not host.request.exists()
    assert len(commands(host, "timeout")) == 2
    setup_docker(host, start_status=0)
    controller.restore()
    assert (host.results / f"{REQUEST['request_id']}.result.json").exists()


@pytest.mark.parametrize("key,value", [
    ("run_id", "0" * 32), ("sha", "0" * 40), ("digest", "sha256:" + "0" * 64), ("request_id", "1-1"),
])
def test_pending_result_must_match_saved_run(host, key, value):
    controller.run_candidate(REQUEST)
    pending = json.loads(controller.PENDING_RESULT.read_text())
    controller.PENDING_RESULT.write_text(json.dumps({**pending, key: value}))
    with pytest.raises(controller.BenchError, match="does not match the saved run"):
        controller.restore()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert host.state.exists()
    assert not list(host.results.glob("*.result.json"))


def test_expired_pending_result_is_retired_after_restore(host):
    controller.run_candidate(REQUEST)
    os.utime(controller.PENDING_RESULT, (1, 1))
    controller.restore()
    assert not controller.PENDING_RESULT.exists()
    assert not host.state.exists()
    assert not list(host.results.glob("*.result.json"))


@pytest.mark.parametrize("kind", ["fifo", "symlink", "directory", "hardlink", "wrong_owner", "large", "duplicate"])
def test_invalid_request_is_retired(host, kind, monkeypatch, capsys):
    path = host.request
    if kind == "fifo":
        os.mkfifo(path)
    elif kind == "symlink":
        path.symlink_to(host.db)
    elif kind == "directory":
        path.mkdir()
        (path / "nested").touch()
    elif kind == "hardlink":
        path.hardlink_to(host.db)
    elif kind == "wrong_owner":
        path.write_text(json.dumps(REQUEST))
        monkeypatch.setattr(controller.pwd, "getpwnam", lambda user: SimpleNamespace(pw_uid=os.getuid() + 1))
    elif kind == "large":
        path.write_text(" " * (controller.REQUEST_LIMIT + 1))
    else:
        path.write_text(json.dumps(REQUEST)[:-1] + ', "tag": "v1.4.1-dev10"}')
    controller.process_request(path)
    assert "invalid request" in capsys.readouterr().err
    assert not path.exists() and not path.is_symlink()
    assert not list((controller.SPOOL / ".claim").iterdir())
    assert commands(host) == []


def test_claim_preserves_concurrent_submission(host, monkeypatch):
    (controller.SPOOL / ".claim" / "request.json").write_text("interrupted claim")
    host.request.write_text(json.dumps(REQUEST))
    read = controller.read_request
    handled = []

    def submit_again(claimed):
        next_file = host.request.with_suffix(".next")
        next_file.write_text("next submission")
        next_file.rename(host.request)
        return read(claimed)

    monkeypatch.setattr(controller, "read_request", submit_again)
    monkeypatch.setattr(controller, "run_candidate", lambda request, lock_fds: handled.append(request))
    controller.process_request(host.request)
    assert handled == [REQUEST]
    assert host.request.read_text() == "next submission"


def test_concurrent_publish_reports_busy_and_preserves_winner(host, monkeypatch, capsys):
    monkeypatch.setattr(submit, "SPOOL", host.request.parent)
    if sys.platform == "darwin":
        libc = submit.ctypes.CDLL(None, use_errno=True)

        def renameat2(old_fd, old, new_fd, new, flags):
            assert (old_fd, new_fd, flags) == (-100, -100, 1)
            return libc.renamex_np(old, new, 0x00000004)

        monkeypatch.setattr(submit.ctypes, "CDLL", lambda *args, **kwargs: SimpleNamespace(renameat2=renameat2))
    sources = [host.request.with_suffix(f".staged-{index}") for index in range(2)]
    for source in sources:
        source.write_text(source.name)
    ready = Barrier(2)

    def publish(source):
        ready.wait(timeout=5)
        return submit.publish(source)

    with ThreadPoolExecutor(max_workers=2) as pool:
        results = list(pool.map(publish, sources))
    assert sorted(results) == [False, True]
    winner, loser = sorted(sources, key=Path.exists)
    assert host.request.read_text() == winner.name
    assert host.request.stat().st_nlink == 1
    assert loser.read_text() == loser.name
    monkeypatch.setattr(sys, "argv", ["sixtyops-bench-submit", str(loser)])
    assert submit.main() == 1
    assert "bench request slot is busy" in capsys.readouterr().err
    assert host.request.read_text() == winner.name


def test_busy_request_is_retired_and_lock_inode_is_kept(host, monkeypatch, capsys):
    host.state.write_text("{}")
    host.request.write_text(json.dumps(REQUEST))
    monkeypatch.setattr(sys, "argv", ["controller", str(host.request)])
    assert controller.main() == 0
    assert "recovery is incomplete" in capsys.readouterr().err
    assert not host.request.exists()
    lock = controller.ROOT / "controller.lock"
    info = lock.stat()
    assert info.st_mode & 0o777 == 0o600
    assert controller.main() == 0
    assert lock.stat().st_ino == info.st_ino


def test_lock_does_not_follow_links(host, monkeypatch):
    (controller.ROOT / "controller.lock").symlink_to(host.db)
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    with pytest.raises(OSError):
        controller.main()
    assert json.loads(host.db.read_text())["containers"][ORIGINAL] == BASELINE


def test_candidate_from_tagged_image_restores_original(host, monkeypatch):
    record = controller.record_state
    states = []

    def capture_durable_state(state):
        record(state)
        assert host.state.stat().st_mode & 0o777 == 0o600
        if "stop_pending" in state:
            states.append(json.loads(host.state.read_text()))

    monkeypatch.setattr(controller, "record_state", capture_durable_state)
    controller.run_candidate(REQUEST)
    assert [state["stop_pending"] for state in states] == [True] + [False] * 7
    controller.restore()
    assert (states[0]["container_id"], states[0]["image_id"]) == (ORIGINAL, IMAGE_ID)
    assert states[0]["image"] == BASELINE["Config"]["Image"]
    assert states[0]["config"] == BASELINE["Config"]
    assert states[0]["host_config"] == BASELINE["HostConfig"]
    logs = [json.loads(line) for line in host.log.read_text().splitlines()]
    image = controller.IMAGE + "@" + REQUEST["digest"]
    pull = logs.index(["docker", "pull", image])
    attestations = [call for call in logs[:pull] if call[0] == "gh"]
    assert len(attestations) == 2
    for call in attestations:
        assert call[1:4] == ["attestation", "verify", "oci://" + image]
        assert call[call.index("--signer-workflow") + 1] == controller.WORKFLOW
        assert call[call.index("--signer-digest") + 1] == controller.SIGNER_SHA
        assert "--deny-self-hosted-runners" in call
    assert "--predicate-type" in attestations[1]
    args = next(call for call in commands(host) if call[0] == "run")
    for option, value in (
        ("--user", "10001:10001"), ("--entrypoint", "/usr/local/bin/sixtyops-manager"), ("--cgroupns", "private"),
        ("--cap-drop", "ALL"), ("--log-driver", "none"), ("--network", "none"),
        ("--security-opt", "no-new-privileges"), ("--pull", "never"),
    ):
        assert args[args.index(option) + 1] == value
    assert "--read-only" in args
    assert args[-1] == image
    assert all("volume-nocopy" in args[i + 1] for i, item in enumerate(args) if item == "--mount")
    volume_creates = [call for call in commands(host) if call[:2] == ["volume", "create"]]
    assert len(volume_creates) == 3
    for call, (_, size) in zip(volume_creates, controller.DATA_MOUNTS):
        assert "type=tmpfs" in call and f"o=size={size},mode=1777,nosuid,nodev,noexec" in call
    execs = [call for call in commands(host) if call[0] == "exec"]
    assert execs[0][1] == CANDIDATE and "mktemp" in execs[0][-1] and "uid_map" in execs[0][-1]
    assert [call[1] for call in execs[1:]] == [CANDIDATE, ORIGINAL]
    hook = commands(host, "timeout")
    assert len(hook) == 2
    for call, count in zip(hook, (100, 200)):
        run_id = states[0]["run_id"]
        name = f"bench-{run_id}-memory-{count}"
        assert call[3:-1] == [str(controller.HOOK), REQUEST["digest"], run_id, name, str(count)]
        assert 0 < int(call[2]) < controller.PROBE_LIMIT
    assert commands(host).count(["rm", "-f", STALE]) == 2
    docker = json.loads(host.db.read_text())
    assert docker["containers"] == {ORIGINAL: BASELINE}
    assert docker["volumes"] == {}
    assert not host.state.exists()


@pytest.mark.parametrize("failure", ["verify", "sha", "tag", "digest", "namespace", "collision", "declared_volumes"])
def test_predeployment_checks_refuse_before_stop(host, failure):
    changes = {
        "verify": {"gh_fail": True},
        "sha": {"attestations": [verified_source(predicate={"tag": REQUEST["tag"], "sha": "1" * 40})]},
        "tag": {"attestations": [verified_source(predicate={"tag": "v9.9.9-dev9", "sha": REQUEST["sha"]})]},
        "digest": {"attestations": [verified_source(subject=[{"name": controller.IMAGE, "digest": {"sha256": "0" * 64}}])]},
        "namespace": {"security": ["name=seccomp,profile=builtin"]},
        "declared_volumes": {"declared_volumes": {"/extra": {}}},
        "collision": {"containers": {ORIGINAL: BASELINE, STALE: {**BASELINE, "Name": "/sixtyops-dev-rollback"}}},
    }
    setup_docker(host, **changes[failure])
    with pytest.raises(controller.BenchError):
        controller.run_candidate(REQUEST)
    calls = commands(host)
    if failure not in ("collision", "declared_volumes"):
        assert not any(call[0] == "pull" for call in calls)
    assert not any(call[0] in ("stop", "rename", "run") for call in calls)
    assert not host.state.exists()


@pytest.mark.parametrize("failed", ["stop", "rename", "hook"])
def test_post_record_failure_restores_service(host, failed):
    setup_docker(host, **{f"{failed}_status": 1})
    with pytest.raises(controller.BenchError, match=failed):
        controller.run_candidate(REQUEST)
    assert host.state.exists()
    controller.restore()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_stop_timeout_after_docker_stopped_original_restores_service(host, monkeypatch):
    run = subprocess.run

    def time_out_after_stop(args, **kwargs):
        result = run(args, **kwargs)
        if args[0] == controller.DOCKER and args[1] == "stop":
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        return result

    monkeypatch.setattr(controller.subprocess, "run", time_out_after_stop)
    with pytest.raises(controller.BenchError, match="Docker stop failed"):
        controller.run_candidate(REQUEST)
    controller.restore()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_recovery_stops_original_when_first_stop_never_reaches_docker(host, monkeypatch):
    record = controller.record_state

    def interrupt_after_recording(state):
        record(state)
        if state.get("stop_pending"):
            raise InterruptedError

    with monkeypatch.context() as patch:
        patch.setattr(controller, "record_state", interrupt_after_recording)
        with pytest.raises(InterruptedError):
            controller.run_candidate(REQUEST)

    assert json.loads(host.state.read_text())["stop_pending"]
    assert not any(call[0] == "stop" for call in commands(host))
    controller.restore()
    calls = commands(host)
    assert calls.index(["stop", "--time", "20", ORIGINAL]) < calls.index(["start", ORIGINAL])
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_boot_recovery_stops_original_that_docker_restarted(host, monkeypatch):
    setup_docker(host, stop_status=1)
    with pytest.raises(controller.BenchError, match="Docker stop failed"):
        controller.run_candidate(REQUEST)
    assert json.loads(host.state.read_text())["stop_pending"]
    assert not json.loads(host.db.read_text())["containers"][ORIGINAL]["State"]["Running"]

    setup_docker(host, containers={ORIGINAL: BASELINE}, stop_status=0)
    host.log.write_text("")
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    assert controller.main() == 0
    calls = commands(host)
    assert calls.index(["stop", "--time", "20", ORIGINAL]) < calls.index(["start", ORIGINAL])
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_recovery_waits_for_stop_that_outlives_client(host, monkeypatch):
    run = subprocess.run

    def timeout_before_stop_finishes(args, **kwargs):
        result = run(args, **kwargs)
        if args[0] == controller.DOCKER and args[1] == "stop":
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        return result

    setup_docker(host, stop_deferred=True)
    with monkeypatch.context() as patch:
        patch.setattr(controller.subprocess, "run", timeout_before_stop_finishes)
        with pytest.raises(controller.BenchError, match="Docker stop failed"):
            controller.run_candidate(REQUEST)
    assert json.loads(host.db.read_text())["containers"][ORIGINAL]["State"]["Running"]

    with pytest.raises(controller.BenchError, match="Docker wait failed"):
        controller.restore()
    assert json.loads(host.state.read_text())["stop_pending"]
    assert not any(call[0] in ("exec", "start") for call in commands(host))

    setup_docker(host, stop_deferred=False)
    controller.restore()
    calls = commands(host)
    start = calls.index(["start", ORIGINAL])
    assert calls[start - 2:start] == [["wait", ORIGINAL], ["container", "inspect", ORIGINAL]]
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_hook_surviving_term_leaves_restore_to_post_stop(host, monkeypatch):
    run = subprocess.run
    with subprocess.Popen([sys.executable, "-c", """
import signal
signal.signal(signal.SIGTERM, lambda *args: print('term', flush=True))
print('ready', flush=True)
while True:
    signal.pause()
"""], stdout=subprocess.PIPE, text=True) as hook:
        try:
            assert hook.stdout.readline() == "ready\n"

            def timeout_with_hook_still_active(args, **kwargs):
                if args[0] == controller.TIMEOUT:
                    hook.terminate()
                    assert hook.stdout.readline() == "term\n"
                    raise subprocess.TimeoutExpired(args, kwargs["timeout"])
                return run(args, **kwargs)

            monkeypatch.setattr(controller.subprocess, "run", timeout_with_hook_still_active)
            with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
                controller.run_candidate(REQUEST)
            assert hook.poll() is None and host.state.exists()
            assert not any(call[0] in ("rm", "start") for call in commands(host))
        finally:
            hook.kill()
            hook.wait(timeout=5)

    with pytest.raises(controller.BenchError, match="memory probe creation is still unconfirmed"):
        controller.restore()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert list(json.loads(host.state.read_text())["memory_probes"].values()) == [None]


def test_container_exec_discards_both_output_streams(host, monkeypatch):
    run = subprocess.run
    execs = []

    def check_exec_output(args, **kwargs):
        if args[:2] == [controller.DOCKER, "exec"]:
            assert kwargs["stdout"] == kwargs["stderr"] == subprocess.DEVNULL
            execs.append(args[2])
        return run(args, **kwargs)

    monkeypatch.setattr(controller.subprocess, "run", check_exec_output)
    controller.run_candidate(REQUEST)
    assert execs == [CANDIDATE, CANDIDATE]


def test_recovery_removes_only_owned_objects_and_retries_failed_cleanup(host, monkeypatch):
    volumes = interrupt_run(host)
    docker = json.loads(host.db.read_text())
    setup_docker(host, keep_volume=volumes[0], volumes={
        **docker["volumes"], volumes[2]: "foreign=run",
        "outside-persisted-list": docker["volumes"][volumes[0]],
    })
    monkeypatch.setattr(sys, "argv", ["controller", "--recover"])
    with pytest.raises(controller.BenchError, match="failed to remove disposable volumes"):
        controller.main()
    assert host.state.exists()
    docker = json.loads(host.db.read_text())
    assert docker["containers"] == {ORIGINAL: BASELINE}
    assert set(docker["volumes"]) == {volumes[0], volumes[2], "outside-persisted-list"}
    setup_docker(host, keep_volume=None)
    assert controller.main() == 0
    assert not host.state.exists()
    assert set(json.loads(host.db.read_text())["volumes"]) == {volumes[2], "outside-persisted-list"}


@pytest.mark.parametrize("failure", ["missing_original", "inspect_error", "wrong_image", "foreign_candidate"])
def test_recovery_preserves_state_and_foreign_containers(host, failure):
    interrupt_run(host)
    containers = json.loads(host.db.read_text())["containers"]
    if failure == "missing_original":
        del containers[ORIGINAL]
    elif failure == "wrong_image":
        containers[ORIGINAL]["Image"] = CANDIDATE_IMAGE
    elif failure == "foreign_candidate":
        containers[CANDIDATE]["Config"]["Labels"] = {}
    setup_docker(host, containers=containers, fail_inspect=ORIGINAL if failure == "inspect_error" else None)
    with pytest.raises(controller.BenchError):
        controller.restore()
    assert host.state.exists()
    assert not any(call[0] in ("rm", "rename", "start") for call in commands(host))


def test_recovery_retains_state_on_failed_start_or_health(host, monkeypatch):
    interrupt_run(host, running_candidate=False)
    setup_docker(host, start_status=17)
    with pytest.raises(controller.BenchError, match="Docker start"):
        controller.restore()
    assert host.state.exists()
    setup_docker(host, start_status=0)

    def unhealthy(*args):
        raise controller.BenchError("container health check failed")

    monkeypatch.setattr(controller, "wait_health", unhealthy)
    with pytest.raises(controller.BenchError, match="health check"):
        controller.restore()
    assert host.state.exists()


def test_full_run_budget_bounds_each_command(monkeypatch):
    now = 100
    monkeypatch.setattr(controller.time, "monotonic", lambda: now)
    calls = []

    def run(args, **kwargs):
        calls.append(kwargs["timeout"])
        return SimpleNamespace(stdout="ok")

    monkeypatch.setattr(controller.subprocess, "run", run)
    budget = controller.Budget(30)
    budget.docker("pull", "image", timeout=300)
    now = 125
    budget.docker("start", ORIGINAL, timeout=60)
    now = 130
    with pytest.raises(controller.BenchError, match="time budget expired"):
        budget.docker("exec", ORIGINAL)
    assert calls == [30, 5]


def test_service_exit_and_boot_recovery_get_separate_budgets():
    service = (BENCH / "sixtyops-bench.service").read_text()
    boot = (BENCH / "sixtyops-bench-recover.service").read_text()
    assert "ExecStopPost=/usr/local/sbin/sixtyops-bench-controller --recover" in service
    assert "KillMode=control-group" in service
    assert "TimeoutStartSec=35min" in service and controller.RUN_LIMIT + controller.RECOVERY_LIMIT < 35 * 60
    assert "TimeoutStopSec=5min" in service and "TimeoutStartSec=5min" in boot
    assert controller.RECOVERY_LIMIT < 5 * 60
    mount = r"var-spool-sixtyops\x2dbench.mount"
    assert "RequiresMountsFor=" not in boot
    assert f"Wants={mount}" in boot
    after = next(line for line in boot.splitlines() if line.startswith("After="))
    assert mount in after.split()
    assert "ReadWritePaths=/var/lib/sixtyops-bench -/var/spool/sixtyops-bench" in boot


def test_request_service_waits_for_recovery_without_ordering_the_watcher():
    service = (BENCH / "sixtyops-bench.service").read_text()
    boot = (BENCH / "sixtyops-bench-recover.service").read_text()
    watcher = (BENCH / "sixtyops-bench.path").read_text()
    assert "sixtyops-bench-recover.service" not in watcher
    assert "sixtyops-bench.path" not in boot
    after = next(line.removeprefix("After=").split() for line in service.splitlines() if line.startswith("After="))
    assert {"docker.service", "sixtyops-bench-recover.service"} <= set(after)
    assert "Wants=sixtyops-bench-recover.service" in service
    assert "After=docker.service" in boot
    assert "Requires=docker.service" in service and "Requires=docker.service" in boot


def test_hook_check_rejects_writable_hook_or_parent(monkeypatch, tmp_path):
    hook = tmp_path / "libexec/sixtyops-bench-hook"
    hook.parent.mkdir()
    hook.touch(mode=0o750)
    monkeypatch.setattr(controller, "HOOK", hook)
    monkeypatch.setattr(controller, "ROOT_UID", os.getuid())
    real_check = controller.trusted_path

    def check(path, *args):
        if path in (hook, hook.parent):
            return real_check(path, *args)
        return None

    monkeypatch.setattr(controller, "trusted_path", check)
    controller.check_hook()
    hook.chmod(0o770)
    with pytest.raises(controller.BenchError, match="sixtyops-bench-hook"):
        controller.check_hook()
    hook.chmod(0o750)
    hook.parent.chmod(0o777)
    with pytest.raises(controller.BenchError, match="libexec"):
        controller.check_hook()


def test_spool_must_be_bounded_for_preflight(host):
    controller.preflight()
    host.storage.f_files = 65
    with pytest.raises(controller.BenchError, match="request spool must be a tmpfs"):
        controller.preflight()


def test_install_checks_hook_and_runner_before_enabling_pickup():
    mount = (BENCH / r"var-spool-sixtyops\x2dbench.mount").read_text()
    assert "Options=size=1M,nr_inodes=64,mode=1700,nodev,nosuid,noexec" in mount
    install = (BENCH / "INSTALL.md").read_text()
    pickup = install.index("systemctl enable --now sixtyops-bench.path")
    for check in ("/root/sixtyops-manager/scripts/bench/controller_hook.py /usr/local/libexec/sixtyops-bench-hook",
                  "/usr/local/libexec/rust-memory-probe",
                  "/root/sixtyops-manager/scripts/bench/memory_probe_contract.py",
                  "sudo -l -U gh-runner-bench", "runuser -u gh-runner-bench",
                  "/usr/local/sbin/sixtyops-bench-controller --preflight"):
        assert install.index(check) < pickup



@pytest.mark.parametrize("legacy_state", [False, True])
def test_recovery_force_removes_owned_memory_probe_and_retries_failure(host, legacy_state):
    setup_docker(host, hook_status=1, keep_container=STALE)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed") as error:
        controller.run_candidate(REQUEST)
    assert isinstance(error.value.__cause__, subprocess.CalledProcessError)
    assert error.value.__cause__.returncode == 1
    assert commands(host).count(["rm", "-f", STALE]) == 1
    assert list(json.loads(host.state.read_text())["memory_probes"].values()) == [STALE]
    probe = json.loads(host.db.read_text())["containers"][STALE]
    if legacy_state:
        state = json.loads(host.state.read_text())
        state["memory_probes"] = list(state["memory_probes"])
        controller.record_state(state)
    with pytest.raises(controller.BenchError, match="Docker rm failed"):
        controller.restore()
    assert host.state.exists()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE, STALE: probe}

    setup_docker(host, keep_container=None)
    controller.restore()
    assert ["rm", "-f", STALE] in commands(host)
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


@pytest.mark.parametrize("status", [1, 124])
def test_recovery_retains_pending_create_until_late_registration(host, capsys, status):
    setup_docker(host, hook_status=status, probe_deferred=3)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    pending = json.loads(host.state.read_text())["memory_probes"]
    assert len(pending) == 1 and list(pending.values()) == [None]

    for _ in range(2):
        with pytest.raises(controller.BenchError, match="memory probe creation is still unconfirmed"):
            controller.restore()
        assert json.loads(host.state.read_text())["memory_probes"] == pending
    assert json.loads(host.db.read_text())["containers"][ORIGINAL] == BASELINE
    assert ["rm", "-f", STALE] not in commands(host)
    host.request.write_text(json.dumps(REQUEST))
    controller.process_request(host.request)
    assert "recovery is incomplete" in capsys.readouterr().err
    assert len(commands(host, "timeout")) == 1

    controller.restore()
    assert ["rm", "-f", STALE] in commands(host)
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not host.state.exists()


def test_recovery_clears_confirmed_create_rejection_and_next_request_runs(host):
    setup_docker(host, hook_status=controller.HOOK_CREATE_REJECTED)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    state = json.loads(host.state.read_text())
    assert state["memory_probes"] == {}
    assert not state["memory_probe_rejections"]

    controller.restore()

    setup_docker(host, hook_status=0)
    controller.process_request(host.request)
    assert not host.state.exists()


@pytest.mark.parametrize(("stdout", "stderr", "expected"), [
    ("", "Error response from daemon: image missing", 48),
    ("", "", RuntimeError),
    ("", "cannot connect to daemon", RuntimeError),
    ("", "Error response from daemon: Conflict: name is already in use", RuntimeError),
])
def test_hook_classifies_only_daemon_rejection_as_confirmed(monkeypatch, stdout, stderr, expected):
    monkeypatch.syspath_prepend(str(Path(__file__).parents[1] / "scripts/bench"))
    from scripts.bench import controller_hook

    class Process:
        returncode = 1

        def __init__(self, *args, **kwargs):
            pass

        def __enter__(self):
            return self

        def __exit__(self, *args):
            pass

        def communicate(self, **kwargs):
            return stdout, stderr

        def poll(self):
            return 1

    monkeypatch.setattr(controller_hook.subprocess, "Popen", Process)
    if expected == 48:
        with pytest.raises(SystemExit) as error:
            controller_hook._run_probe("sha256:" + "a" * 64, "b" * 32,
                                        "bench-b-memory-100", 100, 10**20)
        assert error.value.code == expected
    else:
        with pytest.raises(expected, match="Docker create failed"):
            controller_hook._run_probe("sha256:" + "a" * 64, "b" * 32,
                                        "bench-b-memory-100", 100, 10**20)


def test_recovery_restores_and_checks_health_before_slow_probe_cleanup(host, monkeypatch):
    setup_docker(host, hook_status=124, keep_container=STALE)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    run = subprocess.run
    now = 100
    monkeypatch.setattr(controller.time, "monotonic", lambda: now)

    def slow_lookup(args, **kwargs):
        nonlocal now
        if args[:3] == [controller.DOCKER, "container", "ls"] and "-memory-" in args[-1]:
            now += kwargs["timeout"]
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        return run(args, **kwargs)

    monkeypatch.setattr(controller, "RECOVERY_PROBE_LIMIT", 10)
    with monkeypatch.context() as patch:
        patch.setattr(controller.subprocess, "run", slow_lookup)
        with pytest.raises(controller.BenchError, match="Docker container ls failed"):
            controller.restore()
    assert now == 110
    assert ["start", ORIGINAL] in commands(host)
    assert any(call[:2] == ["exec", ORIGINAL] and "/healthz" in call[-1] for call in commands(host))
    assert json.loads(host.db.read_text())["containers"][ORIGINAL] == BASELINE
    assert list(json.loads(host.state.read_text())["memory_probes"].values()) == [STALE]
    setup_docker(host, keep_container=None)
    controller.restore()
    assert not host.state.exists()


def test_recovery_reconciles_remove_that_finishes_after_cli_timeout(host, monkeypatch):
    setup_docker(host, hook_status=124, keep_container=STALE)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    run = subprocess.run
    setup_docker(host, keep_container=None)

    def timeout_after_remove(args, **kwargs):
        result = run(args, **kwargs)
        if args == [controller.DOCKER, "rm", "-f", STALE]:
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        return result

    with monkeypatch.context() as patch:
        patch.setattr(controller.subprocess, "run", timeout_after_remove)
        with pytest.raises(controller.BenchError, match="Docker rm failed"):
            controller.restore()
    assert list(json.loads(host.state.read_text())["memory_probes"].values()) == [STALE]
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    controller.restore()
    assert commands(host).count(["rm", "-f", STALE]) == 2
    assert not host.state.exists()


@pytest.mark.parametrize("launcher_missing", [False, True])
def test_definite_no_create_allows_next_request(host, monkeypatch, launcher_missing):
    with monkeypatch.context() as patch:
        if launcher_missing:
            patch.setattr(controller, "TIMEOUT", str(host.state.parent / "missing-timeout"))
        else:
            setup_docker(host, hook_status=controller.HOOK_NO_CREATE)
        with pytest.raises(controller.BenchError, match="trusted bench hook"):
            controller.run_candidate(REQUEST)

    assert json.loads(host.state.read_text())["memory_probes"] == {}
    assert ["rm", "-f", STALE] not in commands(host)
    controller.restore()
    assert not host.state.exists()
    setup_docker(host, hook_status=0)
    host.request.write_text(json.dumps(REQUEST))
    controller.process_request(host.request)
    assert commands(host).count(["rm", "-f", STALE]) == 2
    controller.restore()
    assert not host.state.exists()


@pytest.mark.parametrize("remove_fails", [False, True])
def test_unhealthy_original_still_gets_verified_probe_cleanup(host, monkeypatch, remove_fails):
    setup_docker(host, hook_status=1, keep_container=STALE)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed"):
        controller.run_candidate(REQUEST)
    host.log.write_text("")

    now = 100
    monkeypatch.setattr(controller.time, "monotonic", lambda: now)

    def unhealthy(budget, container_id):
        nonlocal now
        assert container_id == ORIGINAL
        now = budget.end
        raise controller.BenchError("container health check failed")

    name, = json.loads(host.state.read_text())["memory_probes"]
    setup_docker(host, keep_container=STALE if remove_fails else None)
    with monkeypatch.context() as patch:
        patch.setattr(controller, "wait_health", unhealthy)
        with pytest.raises(controller.BenchError, match="container health check failed") as error:
            controller.restore()
    assert ("Docker rm failed" in str(error.value)) == remove_fails
    calls = commands(host)
    assert calls.index(["start", ORIGINAL]) < calls.index(["container", "inspect", STALE])
    assert calls.index(["container", "inspect", STALE]) < calls.index(["rm", "-f", STALE])
    assert not any(call[:2] == ["volume", "rm"] for call in calls)
    assert json.loads(host.state.read_text())["memory_probes"] == (
        {name: STALE} if remove_fails else {}
    )

    setup_docker(host, keep_container=None)
    controller.restore()
    assert not host.state.exists()


@pytest.mark.parametrize("remove_fails", [False, True])
def test_hook_timeout_attempts_owned_probe_removal_before_deadline(host, monkeypatch, remove_fails):
    interrupt_run(host)
    setup_docker(host, keep_container=STALE if remove_fails else None)
    state = json.loads(host.state.read_text())
    name = f"bench-{state['run_id']}-memory-100"
    now = 100
    run_limit = 200
    end = now + min(run_limit, controller.PROBE_LIMIT)
    monkeypatch.setattr(controller.time, "monotonic", lambda: now)
    run = subprocess.run

    def timeout_after_create(args, **kwargs):
        nonlocal now
        if args[0] == controller.TIMEOUT:
            run(args, **kwargs)
            now += kwargs["timeout"]
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        if args[:3] in ([controller.DOCKER, "container", "ls"],
                        [controller.DOCKER, "container", "inspect"]):
            now += 14
        if args == [controller.DOCKER, "rm", "-f", STALE]:
            assert 0 < kwargs["timeout"] == end - now < 15
        return run(args, **kwargs)

    monkeypatch.setattr(controller.subprocess, "run", timeout_after_create)
    with pytest.raises(controller.BenchError, match="trusted bench hook failed") as error:
        controller.run_memory_probe(controller.Budget(run_limit), state, REQUEST["digest"], name, 100)

    assert isinstance(error.value.__cause__, subprocess.TimeoutExpired)
    calls = commands(host)
    assert calls.index(["container", "inspect", STALE]) < calls.index(["rm", "-f", STALE])
    assert (STALE in json.loads(host.db.read_text())["containers"]) == remove_fails
    assert json.loads(host.state.read_text())["memory_probes"] == ({name: STALE} if remove_fails else {})


@pytest.mark.parametrize("run_limit", [controller.RUN_LIMIT, 200])
def test_probe_result_and_cleanup_share_one_deadline(host, monkeypatch, run_limit):
    interrupt_run(host)
    state = json.loads(host.state.read_text())
    now = 100
    end = now + min(run_limit, controller.PROBE_LIMIT)
    name = f"bench-{state['run_id']}-memory-100"
    monkeypatch.setattr(controller.time, "monotonic", lambda: now)
    run = subprocess.run

    def consume_budget(args, **kwargs):
        nonlocal now
        if args[0] == controller.TIMEOUT:
            work_end = end - controller.PROBE_CLEANUP_LIMIT - controller.HOOK_KILL_GRACE
            assert float(args[-1]) == work_end
            assert now + int(args[3]) == work_end
            assert now + kwargs["timeout"] == end - controller.PROBE_CLEANUP_LIMIT
            now += kwargs["timeout"]
        elif args[:3] == [controller.DOCKER, "container", "ls"]:
            now += 12
            assert now < end
        elif args[:3] == [controller.DOCKER, "container", "inspect"]:
            now += 13
            assert now < end
        elif args == [controller.DOCKER, "rm", "-f", STALE]:
            now += kwargs["timeout"]
            assert now == end
            raise subprocess.TimeoutExpired(args, kwargs["timeout"])
        return run(args, **kwargs)

    with monkeypatch.context() as patch:
        patch.setattr(controller.subprocess, "run", consume_budget)
        with pytest.raises(controller.BenchError, match="Docker rm failed"):
            controller.run_memory_probe(controller.Budget(run_limit), state, REQUEST["digest"], name, 100)

    assert json.loads(host.state.read_text())["memory_probes"] == {name: STALE}
    controller.restore()
    assert not host.state.exists()


@pytest.mark.parametrize("status", [0, 44, 1], ids=["confirmed", "timeout", "identity-error"])
def test_recovery_freezes_running_measurement_before_removal(host, monkeypatch, status):
    run_id = "b" * 32
    name = controller.SETUP_NAMES["fixture-setup"]
    state = {"setup_container": name, "setup_container_id": STALE,
             "candidate_image_id": CANDIDATE_IMAGE, "run_id": run_id,
             "measurement_deadline": 1.0}
    controller.record_state(state)
    setup_docker(host, containers={
        ORIGINAL: BASELINE,
        STALE: {"Id": STALE, "Name": f"/{name}", "Image": CANDIDATE_IMAGE,
                "State": {"Running": True}, "Config": {"Labels": {controller.RUN_LABEL: run_id}}},
    })
    command = controller.Budget.command
    freezes = []
    failure_status = status

    def fake_command(budget, args, operation, *pos, **kwargs):
        if args[:2] == [str(controller.HOOK), "recover-freeze"]:
            assert args[2] == STALE
            assert json.loads(host.state.read_text()) == state
            assert not any(call[0] == "rm" for call in commands(host))
            freezes.append(args[2])
            if failure_status:
                raise controller.BenchError(operation) from subprocess.CalledProcessError(failure_status, args)
            return ""
        return command(budget, args, operation, *pos, **kwargs)

    monkeypatch.setattr(controller.Budget, "command", fake_command)
    if status:
        with pytest.raises(controller.BenchError, match="probe recovery freeze"):
            controller.restore()
        assert json.loads(host.state.read_text()) == state
        assert not any(call[0] == "rm" for call in commands(host))
        host.request.write_text(json.dumps(REQUEST))
        with pytest.raises(controller.BenchError, match="probe recovery freeze"):
            controller.process_request(host.request)
        assert json.loads(host.state.read_text()) == state
        assert not any(call[0] in ("rm", "stop") for call in commands(host))
        assert freezes == [STALE, STALE]
        failure_status = 0

    controller.restore()

    assert freezes == [STALE] * (3 if status else 1)
    assert [call for call in commands(host) if call[0] == "rm"] == [["rm", "-f", STALE]]
    assert not host.state.exists()
    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}


def test_final_freeze_timeout_retains_journal_until_recovery(host, monkeypatch):
    command = controller.Budget.command

    def fail_measurement(budget, args, operation, *pos, **kwargs):
        if args[:2] == [str(controller.HOOK), "fixture-setup"]:
            state = json.loads(host.state.read_text())
            state.update(setup_container_id=STALE, measurement_deadline=1.0,
                         final_freeze_requested=True)
            controller.record_state(state)
            raise controller.BenchError(operation) from subprocess.CalledProcessError(44, args)
        return command(budget, args, operation, *pos, **kwargs)

    monkeypatch.setattr(controller.Budget, "command", fail_measurement)
    with pytest.raises(controller.BenchError, match="freeze timeout"):
        controller.run_candidate(REQUEST)
    assert json.loads(host.state.read_text())["final_freeze_requested"]
    assert not any(call[0] == "stop" for call in commands(host))
    controller.restore()
    assert not host.state.exists()


def test_host_rss_is_evidence_separate_from_cgroup_ceiling():
    evidence = {
        "cgroup_peak_bytes": 1024 ** 3,
        "host_rss_kib": {"baseline": 12, "final": 2 * 1024 ** 2,
                         "sampled_max": 20, "high_water": 2 * 1024 ** 2},
    }
    controller.validate_interval_evidence(evidence)
    with pytest.raises(controller.BenchError, match="invalid cgroup peak"):
        controller.validate_interval_evidence({**evidence, "cgroup_peak_bytes": 1024 ** 3 + 1})


def test_services_can_write_cgroup_freeze_during_measurement_and_recovery():
    for name in ("sixtyops-bench.service", "sixtyops-bench-recover.service"):
        paths = next(line for line in (BENCH / name).read_text().splitlines()
                     if line.startswith("ReadWritePaths="))
        assert "/sys/fs/cgroup" in paths.split("=", 1)[1].split()


@pytest.mark.parametrize(("size", "mode"), [(100, "failed"), (200, "missing"), (200, "invalid")])
def test_trusted_storage_verdict_blocks_bench_acceptance(host, monkeypatch, size, mode, capsys):
    command = controller.Budget.command

    def without_storage(budget, args, operation, *pos, **kwargs):
        output = command(budget, args, operation, *pos, **kwargs)
        if args[:2] == [str(controller.HOOK), "fixture-setup"] and args[-1] == str(size):
            if mode == "failed":
                raise controller.BenchError(operation) from subprocess.CalledProcessError(47, args)
            evidence = json.loads(output)
            evidence.pop("storage_verified")
            if mode == "invalid":
                evidence["storage_verified"] = 1
            return json.dumps(evidence)
        return output

    monkeypatch.setattr(controller.Budget, "command", without_storage)
    with pytest.raises(controller.BenchError, match="storage verification failed|no storage verdict"):
        controller.run_candidate(REQUEST)
    assert not host.state.exists()
    assert not controller.PENDING_RESULT.exists()
    assert not commands(host, "timeout")
    assert not any(call[0] == "stop" for call in commands(host))
    assert f"memory probe {size} storage verdict: PASS" not in capsys.readouterr().out


def test_legacy_pending_result_without_storage_proof_is_retired(host):
    controller.run_candidate(REQUEST)
    pending = json.loads(controller.PENDING_RESULT.read_text())
    del pending["storage_verified"]
    controller.PENDING_RESULT.write_text(json.dumps(pending))

    controller.restore()

    assert json.loads(host.db.read_text())["containers"] == {ORIGINAL: BASELINE}
    assert not controller.PENDING_RESULT.exists()
    assert not host.state.exists()
    assert not list(host.results.glob("*.result.json"))


def test_candidate_route_recovery_record_blocks_new_request(host, monkeypatch, capsys):
    controller.record_state({"candidate_route": {"network_pending": True}})
    run = []
    monkeypatch.setattr(controller, "run_candidate", lambda *args: run.append(args))
    host.request.write_text(json.dumps(REQUEST))

    controller.process_request(host.request)

    assert "recovery is incomplete" in capsys.readouterr().err
    assert not run
    assert json.loads(host.state.read_text()) == {"candidate_route": {"network_pending": True}}


def test_provision_inputs_pass_privately(tmp_path, monkeypatch):
    import hashlib

    digest = hashlib.sha256(b"firmware").hexdigest()
    endpoints = [("192.0.2.10", 443), ("192.0.2.11", 443)]
    config = tmp_path / "candidate-inputs.json"
    config.write_text(json.dumps({
        "endpoints": endpoints, "username": "fake-lab-user", "password": "fake-lab-password",
        "firmware": {"target.bin": digest},
    }))
    config.chmod(0o600)
    artifacts = tmp_path / "candidate-firmware"
    artifacts.mkdir(mode=0o700)
    artifact = artifacts / digest
    artifact.write_bytes(b"firmware")
    artifact.chmod(0o600)
    monkeypatch.setattr(controller, "ROOT", tmp_path)
    monkeypatch.setattr(controller, "ROOT_UID", os.getuid())

    def command(args, operation, *, input, pass_fds, discard_output, **kwargs):
        plan = json.loads(input)
        assert plan["bootstrap"] == "fake-bootstrap-password"
        assert len(plan["operator"]) >= 32
        assert plan["defaults"]["password"] == "fake-lab-password"
        assert all(secret not in str(args) + operation + str(kwargs) for secret in (
            plan["bootstrap"], plan["operator"], plan["defaults"]["password"],
        ))
        assert discard_output
        assert kwargs["env"] == {}
        assert plan["artifacts"] == [["target.bin", digest, pass_fds[0]]]
        assert os.read(pass_fds[0], 32) == b"firmware"

    budget = SimpleNamespace(command=command)
    inputs = controller.candidate_inputs(endpoints)
    controller.provision_candidate(budget, "https://127.0.0.1:8123", inputs, "fake-bootstrap-password")
    with pytest.raises(controller.BenchError, match="approved endpoints"):
        controller.candidate_inputs(endpoints[::-1])


def test_host_recovery_preserves_unverified_lab_block(host, monkeypatch, capsys):
    callbacks = []
    monkeypatch.setattr(controller, "restore_service", lambda *_: callbacks.append("service"))
    monkeypatch.setattr(controller, "remove_memory_probes", lambda *_: callbacks.append("probes"))
    monkeypatch.setattr(controller, "remove_disposable_volumes", lambda *_: callbacks.append("volumes"))
    block = {"active": {"role": "cpe", "phase": "restore", "baseline": {"firmware": "2.5.0"}}}
    host.state.write_text(json.dumps({"lab_firmware": block}))

    for _ in range(2):
        with pytest.raises(controller.BenchError, match="lab firmware recovery is unverified"):
            controller.restore()
    assert callbacks == ["service", "probes", "volumes"]
    assert json.loads(host.state.read_text()) == {"lab_firmware": block, "lab_host_recovered": True}

    host.request.write_text(json.dumps(REQUEST))
    monkeypatch.setattr(controller, "run_candidate", lambda *_: pytest.fail("request must stay blocked"))
    controller.process_request(host.request)
    assert "recovery is incomplete" in capsys.readouterr().err


def observation(role, version, bank, started):
    return {"model": "TNA", "serial": role, "firmware": version, "active_bank": bank,
            "started": started, "observed": started + 0.5}


@pytest.fixture
def acceptance_result(host, monkeypatch):
    request = {key: REQUEST[key] for key in ("request_id", "sha", "digest")}
    state = {"request": request, "run_id": "e" * 32}
    pending = {**request, "run_id": state["run_id"], "storage_verified": True}
    for count in (100, 200):
        pending[f"memory_{count}"] = {
            "configs": count, "successful_fetches": count, "stored_snapshots": count,
            "retained_rss_mb": 10, "peak_rss_mb": 20, "allocation_growth_mb": 2,
        }
    for operation in ("restore_service", "remove_memory_probes", "remove_disposable_volumes"):
        monkeypatch.setattr(controller, operation, lambda *_: None)
    devices = {}
    for role, offset in (("cpe", 0), ("ap", 10)):
        devices[role] = {
            "baseline": observation(role, "2.5.0", 1, 1),
            "target": observation(role, "2.6.0", 2, 3 + offset),
            "restored": observation(role, "2.5.0", 1, 5 + offset),
            "final": observation(role, "2.5.0", 1, 30),
        }
    activation = {
        "api": controller.API_RESULT,
        "suite_revision": "sha256:" + "c" * 64,
        "lab_manifest": "sha256:" + "d" * 64,
        "completed_at": controller.time.time(),
        "devices": devices,
    }
    state.update(lab_access="verified", acceptance=activation, candidate_route={"candidate_removed": True})
    controller.record_state(state)
    monkeypatch.setattr(controller, "candidate_route", lambda *_: SimpleNamespace(cleanup=lambda: None))
    pending.update(acceptance=activation, recovery_verified=False)
    controller.write_pending_result(pending)
    return state, pending, host.results / f"{REQUEST['request_id']}.acceptance.json"


@pytest.mark.parametrize("phase", ["restore_service", "route", "remove_memory_probes",
                                  "remove_disposable_volumes", "seal", "publish"])
def test_acceptance_recovery_retries_at_each_boundary(host, acceptance_result, monkeypatch, phase):
    state, pending, public = acceptance_result

    def interrupt(*_):
        raise controller.BenchError("interrupted")

    with monkeypatch.context() as patch:
        if phase == "route":
            patch.setattr(controller, "candidate_route", lambda *_: SimpleNamespace(cleanup=interrupt))
        else:
            operation = {"seal": "write_pending_result", "publish": "publish_pending_result"}.get(phase, phase)
            patch.setattr(controller, operation, interrupt)
        with pytest.raises(controller.BenchError, match="interrupted"):
            controller.restore()
    assert not public.exists()

    controller.restore()
    result = json.loads(public.read_text())
    assert result == {**pending["acceptance"], **state["request"], "run_id": state["run_id"],
                      "schema_version": 1, "verdict": "PASS",
                      "storage_verified": True, "recovery_verified": True}
    assert public.stat().st_mode & 0o777 == 0o640
    assert not controller.PENDING_RESULT.exists()


def test_acceptance_is_public_before_the_result(acceptance_result, monkeypatch):
    # The dev bench workflow waits only for the result, then reads acceptance once.
    write = controller.write_public_result
    published = []
    monkeypatch.setattr(controller, "write_public_result",
                        lambda results, name, *args: (published.append(name), write(results, name, *args)))
    controller.restore()
    request_id = REQUEST["request_id"]
    assert published == [f"{request_id}.acceptance.json", f"{request_id}.result.json"]


@pytest.mark.parametrize("phase", ["accounts", "admission", "update", "final_read"])
def test_interrupted_lab_run_never_publishes(host, acceptance_result, phase):
    state, _, public = acceptance_result
    controller.PENDING_RESULT.unlink()
    del state["acceptance"]
    state["accounts"] = "pending" if phase == "accounts" else "verified"
    state["lab_access"] = "pending" if phase != "accounts" else None
    state["lab_firmware"] = {"active": {"phase": "update"}} if phase == "update" else {"active": None}
    controller.record_state(state)
    if phase == "accounts":
        controller.restore()
        assert not host.state.exists()
    else:
        with pytest.raises(controller.BenchError, match="lab firmware recovery is unverified"):
            controller.restore()
        assert json.loads(host.state.read_text())["lab_host_recovered"]
    assert not public.exists()


@pytest.mark.parametrize("defect", ["forged", "wrong_suite", "stale", "future", "skipped",
                                    "oversized", "missing_storage", "unsealed", "missing_observation"])
def test_invalid_acceptance_cannot_publish(host, acceptance_result, defect):
    state, pending, public = acceptance_result
    now = pending["acceptance"]["completed_at"]
    if defect == "forged":
        host.state.unlink()
        controller.PENDING_RESULT.chmod(0o644)
    elif defect == "unsealed":
        host.state.unlink()
    elif defect == "oversized":
        controller.PENDING_RESULT.write_bytes(b" " * (controller.RESULT_LIMIT + 1))
    elif defect in {"stale", "future"}:
        clock = (lambda: now + controller.RESULT_MAX_AGE) if defect == "stale" else (lambda: now - 1)
        assert controller.read_pending_result(state, clock=clock) is None
    elif defect == "missing_storage":
        pending.pop("storage_verified")
        controller.write_pending_result(pending)
        assert controller.read_pending_result(state, clock=lambda: now) is None
    else:
        if defect == "skipped":
            pending["acceptance"]["api"] = {"version": 1, "cases": ["health"], "verdict": "PASS"}
            controller.record_state(state)
        elif defect == "missing_observation":
            del pending["acceptance"]["devices"]["ap"]["restored"]
            controller.record_state(state)
        else:
            state["acceptance"] = {**pending["acceptance"], "suite_revision": REQUEST["digest"]}
        controller.write_pending_result(pending)
    if defect not in {"stale", "future", "missing_storage"}:
        with pytest.raises(controller.BenchError):
            controller.read_pending_result(state if host.state.exists() else None, clock=lambda: now)
    assert not public.exists()


def test_lab_approval_is_exact_and_single_use(host):
    path = controller.ROOT / "lab-approval.json"
    bound = {key: REQUEST[key] for key in ("request_id", "sha", "digest")}
    plan = {"ap": {}, "cpe": {}}
    path.write_text(json.dumps({"request": bound, "firmware": plan}))
    path.chmod(0o600)
    with pytest.raises(controller.BenchError, match="approval does not match"):
        controller.approved_lab_request({**REQUEST, "request_id": "123456-2"})
    assert controller.approved_lab_request(REQUEST) == plan
    with pytest.raises(controller.BenchError, match="path is unavailable"):
        controller.approved_lab_request(REQUEST)


def test_acceptance_checks_baseline_after_candidate_removal(host, acceptance_result):
    state, pending, _ = acceptance_result
    devices = state["acceptance"]["devices"]
    state["accounts"] = state["inventory"] = "verified"
    state["device_observer"] = {"baseline": {role: row["baseline"] for role, row in devices.items()}}
    state["lab_firmware"] = {"active": None, "completed": {
        role: {phase: row[phase] for phase in ("target", "restored")} for role, row in devices.items()
    }}

    def post_operation(role, *, after):
        assert after == 29
        return devices[role]["final"]

    observer = SimpleNamespace(post_operation=post_operation)
    evidence = controller.acceptance_evidence(
        state, observer, pending["acceptance"]["suite_revision"], pending["acceptance"]["lab_manifest"],
        clock=lambda: pending["acceptance"]["completed_at"], monotonic=lambda: 29,
    )
    assert evidence == pending["acceptance"]
    state["candidate_route"]["candidate_removed"] = False
    with pytest.raises(controller.BenchError, match="acceptance is incomplete"):
        controller.acceptance_evidence(state, observer, "", "")
    state["candidate_route"]["candidate_removed"] = True
    devices["ap"]["final"]["active_bank"] = 2
    with pytest.raises(controller.BenchError, match="invalid lab acceptance evidence"):
        controller.acceptance_evidence(
            state, observer, evidence["suite_revision"], evidence["lab_manifest"], monotonic=lambda: 29,
        )


@pytest.mark.parametrize("second_probe_passes", [True, False])
def test_routed_candidate_requires_lab_and_both_storage_checks(
    host, acceptance_result, monkeypatch, second_probe_passes,
):
    from contextlib import nullcontext

    _, pending, public = acceptance_result
    controller.PENDING_RESULT.unlink()
    events = []
    endpoints = [("192.0.2.10", 443), ("192.0.2.11", 443)]
    devices = pending["acceptance"]["devices"]
    plan = {role: {"baseline_file": "baseline.bin", "baseline_version": "2.5.0",
                   "target_file": "target.bin", "target_version": "2.6.0"} for role in devices}
    inputs = {"firmware": {"target.bin": "a" * 64, "baseline.bin": "b" * 64}}

    class Budget:
        def __init__(self, seconds):
            self.end = seconds

        def remaining(self):
            return self.end

        def docker(self, *args, **_):
            if args[:2] == ("image", "inspect"):
                return "null" if ".Config.Volumes" in args[-2] else CANDIDATE_IMAGE
            if args[:2] == ("volume", "inspect"):
                state = json.loads(host.state.read_text())
                return json.dumps({controller.RUN_LABEL: state["run_id"]})
            assert args[0] in {"pull", "stop", "rename", "exec", "volume"}

    def baseline(_, __, state):
        state["lab_devices"] = {role: {"serial": role} for role in devices}
        state["device_observer"] = {"baseline": {role: row["baseline"] for role, row in devices.items()}}
        controller.record_state(state)
        return SimpleNamespace(post_operation=lambda role, **_: devices[role]["final"])

    def route(_, state):
        def prepare(*_, allow_devices):
            assert allow_devices is False
            state["candidate_route"] = {"name": "bench-route", "network_id": "network", "address": "address"}
            controller.record_state(state)

        def admit(*_):
            journal = json.loads(host.state.read_text())
            assert journal["lab_access"] == "pending" and journal["accounts"] == "verified"
            events.append("admit")

        def cleanup():
            state["candidate_route"]["candidate_removed"] = True
            controller.record_state(state)
            events.append("cleanup")

        return SimpleNamespace(
            prepare=prepare, admit_devices=admit, cleanup=cleanup,
            proxy=lambda *_: nullcontext("https://127.0.0.1:8123"),
            start=lambda *_, **__: CANDIDATE, route={"name": "bench-route", "network_id": "network",
                                                    "address": "address"},
        )

    def provision(*_, acceptance):
        assert acceptance and json.loads(host.state.read_text())["accounts"] == "pending"
        events.append("accounts")
        return "operator"

    def firmware(_, __, ___, ____, state, *args, operator_approved_hardware):
        assert operator_approved_hardware
        events.append("firmware")
        state["inventory"] = "verified"
        state["lab_firmware"] = {"active": None, "completed": {
            role: {phase: row[phase] for phase in ("target", "restored")} for role, row in devices.items()
        }}
        controller.record_state(state)

    def probe(_, state, __, ___, count):
        assert state["lab_access"] == "verified"
        events.append(count)
        if count == 200 and not second_probe_passes:
            raise controller.BenchError("storage verification failed")
        return pending[f"memory_{count}"]

    monkeypatch.syspath_prepend(str(BENCH))
    overrides = {
        "Budget": Budget, "route_config": lambda: ("lab0", endpoints),
        "approved_lab_request": lambda _: plan,
        "suite_revision": lambda: pending["acceptance"]["suite_revision"],
        "check_user_namespace": lambda _: None, "verify_image": lambda *_: None,
        "named_container": lambda *_: None, "inspect": lambda *_: BASELINE,
        "wait_health": lambda *_: None, "check_probe_setup": lambda *_: None,
        "candidate_inputs": lambda _: inputs, "record_device_baseline": baseline,
        "candidate_route": route, "provision_candidate": provision,
        "run_lab_firmware": firmware, "run_memory_probe": probe,
    }
    for name, implementation in overrides.items():
        monkeypatch.setattr(controller, name, implementation)

    if second_probe_passes:
        controller.run_candidate(REQUEST)
    else:
        with pytest.raises(controller.BenchError, match="storage verification failed"):
            controller.run_candidate(REQUEST)
    assert events == ["accounts", "admit", "firmware", "cleanup", 100, 200]
    assert not public.exists()
    controller.restore()
    assert public.exists() is second_probe_passes
