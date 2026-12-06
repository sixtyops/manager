import importlib.util
import json
from copy import deepcopy
from pathlib import Path
from unittest.mock import Mock

import pytest

ROOT = Path(__file__).parents[1]
SPEC = importlib.util.spec_from_file_location(
    "candidate_route", ROOT / "dev-host/bench-controller/candidate_route.py"
)
module = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(module)
CID = "a" * 64
NID = "b" * 64
RUN = "1" * 32
NAME = "sb" + RUN[:13]
ADDRESS = "172.20.0.254"
DEVICES = [("192.0.2.10", 443), ("192.0.2.11", 443)]


class Host:
    def __init__(self):
        self.calls = []
        self.rules = ""
        self.ipv6_rules = ""
        self.network = None
        self.container = None
        self.alter_readback = False

    def command(self, args, operation, **kwargs):
        command = args[2:]
        self.calls.append(tuple(command))
        if command == ["list", "tables"]:
            return "\n".join(table for table, rules in (
                (f"table inet {NAME}", self.rules),
                (f"table bridge {NAME}", self.ipv6_rules),
            ) if rules)
        if command == ["-f", "-"]:
            update = kwargs["input"]
            if update.startswith(f"delete table inet {NAME}\n"):
                self.rules = update.split("\n", 1)[1]
            else:
                self.rules, bridge = update.split("table bridge ")
                self.ipv6_rules = "table bridge " + bridge
        if command == ["list", "table", "bridge", NAME]:
            return self.ipv6_rules
        if command[:2] == ["list", "table"]:
            return self.rules.replace("drop", "accept", 1) if self.alter_readback else self.rules
        if command == ["delete", "table", "bridge", NAME]:
            self.ipv6_rules = ""
            return
        if command[:2] == ["delete", "table"]:
            self.rules = ""

    def docker(self, *args, **kwargs):
        self.calls.append(args)
        match args:
            case ("network", "ls", *_):
                return "" if self.network is None else (
                    f"{NID} {NAME}" if "{{.Name}}" in args[-1] else NID)
            case ("network", "create", *_):
                self.network = {
                    "Id": NID, "Name": NAME, "Driver": "bridge", "EnableIPv6": False,
                    "Labels": {module.RUN_LABEL: RUN}, "IPAM": {
                        "Config": [{"Subnet": "172.20.0.0/24", "Gateway": "172.20.0.1"}]},
                    "Options": {"com.docker.network.bridge.name": NAME}, "Containers": {},
                }
                return NID
            case ("network", "inspect", _):
                return json.dumps([self.network])
            case ("network", "rm", _):
                self.network = None
            case ("create", *_):
                self.container = {
                    "Id": CID, "Name": f"/{NAME}", "Image": "image",
                    "Config": {"Labels": {module.RUN_LABEL: RUN}},
                    "HostConfig": {"NetworkMode": NID}, "State": {"Running": False},
                    "NetworkSettings": {"Networks": {
                        NAME: {"IPAddress": ADDRESS, "NetworkID": NID}}},
                }
                return CID
            case ("start", _):
                self.container["State"]["Running"] = True
                self.network["Containers"] = {CID: {"IPv4Address": ADDRESS + "/24"}}
            case ("rm", "-f", _):
                self.container = None
            case ("container", "ls", *_):
                return CID if self.container else ""
            case _:
                raise AssertionError(args)


@pytest.fixture
def route():
    host = Host()
    journal = []
    state = {"run_id": RUN, "candidate_image_id": "image"}
    route = module.CandidateRoute(
        host, state, lambda value: journal.append(deepcopy(value)),
        lambda *_: CID if host.container else None, lambda *_: host.container,
    )
    return route, host, journal


def test_firewall_readback_precedes_start(route):
    candidate, host, journal = route
    candidate.prepare("lab0", DEVICES)
    candidate.start(["create"], NAME)
    assert host.calls.index(("-f", "-")) < host.calls.index(("create",))
    assert host.calls[-3:] == [
        ("list", "table", "inet", NAME), ("list", "table", "bridge", NAME), ("start", CID),
    ]
    assert journal[-1]["candidate_route"]["ipv6_table"] == NAME
    assert journal[-2]["candidate_route"]["candidate_pending"]
    assert journal[-1]["candidate_route"]["candidate_id"] == CID


def test_rule_mismatch_blocks_start(route):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES)
    host.alter_readback = True
    with pytest.raises(module.RouteError, match="readback differs"):
        candidate.start(["create"], NAME)
    assert ("start", CID) not in host.calls


@pytest.mark.parametrize("missing", [True, False], ids=["missing", "mismatched"])
def test_ipv6_rule_readback_blocks_start(route, missing):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES)
    rule = f'meta ibrname "{NAME}" ether type ip6 drop;'
    host.ipv6_rules = host.ipv6_rules.replace(
        rule, "" if missing else rule.replace("drop", "accept"), 1,
    )
    with pytest.raises(module.RouteError, match="IPv6 firewall readback differs"):
        candidate.start(["create"], NAME)
    assert ("start", CID) not in host.calls


def test_ipv6_egress_drops_at_bridge_input_and_forward(route):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES)
    for hook in ("input", "forward"):
        chain = host.ipv6_rules.split(f"chain {hook} {{\n")[1].split("}")[0]
        assert chain.splitlines() == [
            f"type filter hook {hook} priority 0; policy accept;",
            f'meta ibrname "{NAME}" ether type ip6 drop;',
        ]


def test_forward_rules_deny_unapproved_ipv4_egress(route):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES)
    forward = host.rules.split("chain forward {")[1]
    egress = [line for line in forward.splitlines()
              if line.startswith(f'iifname "{NAME}" ') and line.endswith("accept;")]
    assert egress == [
        f'iifname "{NAME}" oifname "lab0" ip saddr {ADDRESS} ip daddr {address} '
        f'tcp dport {port} ct direction original ct state {{ established, new }} accept;'
        for address, port in DEVICES
    ]
    assert forward.endswith(f'iifname "{NAME}" drop;\noifname "{NAME}" drop;\n}}\n}}\n')
    assert host.rules.startswith("table inet ")


def test_proxy_refuses_a_different_container(route):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES)
    candidate.start(["create"], NAME)
    assert candidate.upstream(NAME) == ADDRESS
    host.container["Id"] = "c" * 64
    with pytest.raises(module.RouteError, match="container identity"):
        with candidate.proxy(Mock(), Mock()):
            pytest.fail("proxy opened with a different container ID")


def test_interrupted_network_create_keeps_journal(route, monkeypatch):
    candidate, host, journal = route
    docker = host.docker

    def interrupt(*args, **kwargs):
        if args[:2] == ("network", "create"):
            raise TimeoutError
        return docker(*args, **kwargs)

    monkeypatch.setattr(host, "docker", interrupt)
    with pytest.raises(TimeoutError):
        candidate.prepare("lab0", DEVICES)
    with pytest.raises(module.RouteError, match="network creation is unconfirmed"):
        candidate.cleanup()
    assert journal[-1]["candidate_route"] == {
        "name": NAME, "network_pending": True, "ipv6_table": NAME,
    }


def test_interrupted_candidate_removal_keeps_firewall(route, monkeypatch):
    candidate, host, journal = route
    candidate.prepare("lab0", DEVICES)
    candidate.start(["create"], NAME)
    docker = host.docker

    def interrupt(*args, **kwargs):
        if args[:2] == ("rm", "-f"):
            raise TimeoutError
        return docker(*args, **kwargs)

    monkeypatch.setattr(host, "docker", interrupt)
    with pytest.raises(TimeoutError):
        candidate.cleanup()
    assert host.rules
    assert host.ipv6_rules
    assert journal[-1]["candidate_route"]["candidate_id"] == CID
    assert journal[-1]["candidate_route"]["ipv6_table"] == NAME
    monkeypatch.setattr(host, "docker", docker)
    candidate.cleanup()
    assert journal[-1]["candidate_route"]["candidate_removed"]
    assert not host.rules
    assert not host.ipv6_rules


def test_interrupted_candidate_create_keeps_firewall(route, monkeypatch):
    candidate, host, journal = route
    candidate.prepare("lab0", DEVICES)
    docker = host.docker

    def interrupt(*args, **kwargs):
        if args[0] == "create":
            raise TimeoutError
        return docker(*args, **kwargs)

    monkeypatch.setattr(host, "docker", interrupt)
    with pytest.raises(TimeoutError):
        candidate.start(["create"], NAME)
    with pytest.raises(module.RouteError, match="candidate creation is unconfirmed"):
        candidate.cleanup()
    assert host.rules
    assert journal[-1]["candidate_route"]["candidate_pending"]
    assert "candidate_id" not in journal[-1]["candidate_route"]


def test_provisioning_route_denies_device_traffic(route):
    candidate, host, _ = route
    candidate.prepare("lab0", DEVICES, allow_devices=False)
    candidate.start(["create"], NAME)
    assert all(address not in host.rules for address, _ in DEVICES)
    assert f'iifname "{NAME}" drop' in host.rules


def test_lab_admission_journals_atomic_policy_replacement(route):
    candidate, host, journal = route
    candidate.prepare("lab0", DEVICES, allow_devices=False)
    candidate.start(["create"], NAME)
    assert all(address not in host.rules for address, _ in DEVICES)
    ipv6_rules = host.ipv6_rules

    candidate.admit_devices("lab0", DEVICES)

    assert journal[-2]["candidate_route"]["admission_pending"] is True
    assert journal[-1]["candidate_route"]["admission_pending"] is False
    assert journal[-1]["candidate_route"]["devices_admitted"] is True
    assert all(address in host.rules for address, _ in DEVICES)
    assert host.ipv6_rules == ipv6_rules
    candidate.cleanup()
    assert host.container is None and not host.rules and not host.ipv6_rules
