"""Host network and TLS route for the API bench candidate."""

import ipaddress
import json
import re
import select
import socket
import socketserver
import ssl
import threading
from contextlib import contextmanager

NFT = "/usr/sbin/nft"
API_PORT = 8000
RUN_LABEL = "com.sixtyops.bench.run"
FULL_ID = re.compile(r"[0-9a-f]{64}")
IFACE = re.compile(r"[a-zA-Z0-9_-]{1,15}")
PROXY_MARK = 0x601015


class RouteError(RuntimeError):
    pass


def settings(data):
    if set(data) != {"interface", "ap", "cpe"} or not IFACE.fullmatch(data["interface"]):
        raise RouteError("invalid lab network configuration")
    devices = []
    for role in ("ap", "cpe"):
        address, port = data[role]
        address = ipaddress.IPv4Address(address)
        if (address.is_loopback or address.is_link_local or address.is_multicast
                or address.is_unspecified or address.is_reserved
                or type(port) is not int or not 1 <= port <= 65535 or port == 53):
            raise RouteError("invalid approved lab endpoint")
        devices.append((str(address), port))
    if devices[0][0] == devices[1][0]:
        raise RouteError("AP and CPE require distinct addresses")
    return data["interface"], devices


def policy(bridge, address, interface, devices):
    incoming = f'iifname "{bridge}"'
    outgoing = f'oifname "{bridge}"'
    reply = "ct direction reply ct state established"
    original = "ct direction original ct state { established, new }"
    device_rules = []
    for device, port in devices:
        device_rules.extend((
            f'{incoming} oifname "{interface}" ip saddr {address} ip daddr {device} '
            f'tcp dport {port} {original} accept',
            f'{outgoing} iifname "{interface}" ip saddr {device} ip daddr {address} '
            f"tcp sport {port} {reply} accept",
        ))
    chains = {
        "input": [f"{incoming} ip saddr {address} tcp sport {API_PORT} {reply} accept",
                  f"{incoming} drop"],
        "output": [f"{outgoing} ip daddr {address} tcp dport {API_PORT} "
                   f"meta mark {PROXY_MARK:#010x} {original} accept", f"{outgoing} drop"],
        "forward": [f"{incoming} ct status dnat drop", *device_rules, f"{incoming} drop", f"{outgoing} drop"],
    }
    lines = [f"table inet {bridge} {{"]
    for hook, rules in chains.items():
        lines += [f"chain {hook} {{", f"type filter hook {hook} priority 10; policy accept;",
                  *(rule + ";" for rule in rules), "}"]
    return "\n".join([*lines, "}", ""])


def require_id(value):
    if not FULL_ID.fullmatch(value):
        raise RouteError("Docker returned an invalid resource ID")
    return value


def ipv6_policy(bridge):
    lines = [f"table bridge {bridge} {{"]
    for hook in ("input", "forward"):
        lines += [f"chain {hook} {{", f"type filter hook {hook} priority 0; policy accept;",
                  f'meta ibrname "{bridge}" ether type ip6 drop;', "}"]
    return "\n".join([*lines, "}", ""])


def normalize_rules(value):
    return re.findall(r'"[^"]*"|[{}]|[^\s;{}"]+', value)


class CandidateRoute:
    def __init__(self, budget, state, save, lookup, inspect):
        self.budget = budget
        self.state = state
        self.save = save
        self.lookup = lookup
        self.inspect = inspect

    @property
    def route(self):
        return self.state["candidate_route"]

    def write(self, **fields):
        self.route.update(fields)
        self.save(self.state)

    def nft(self, *args, **kwargs):
        return self.budget.command([NFT, "-y", *args], "candidate firewall", **kwargs)

    def networks(self):
        name = self.route["name"]
        rows = self.budget.docker("network", "ls", "--no-trunc", "--format", "{{.ID}} {{.Name}}")
        ids = [row.split()[0] for row in rows.splitlines() if row.split()[1:] == [name]]
        if len(ids) > 1:
            raise RouteError("multiple Docker networks use the candidate name")
        return ids

    def network(self, network_id):
        route = self.route
        data, = json.loads(self.budget.docker("network", "inspect", network_id))
        if (data["Id"] != network_id or data["Name"] != route["name"]
                or data["Driver"] != "bridge" or data["EnableIPv6"]
                or (data["Labels"] or {}).get(RUN_LABEL) != self.state["run_id"]
                or data["Options"].get("com.docker.network.bridge.name") != route["name"]):
            raise RouteError("candidate network identity differs")
        return data

    def prepare(self, interface, devices, *, allow_devices=True):
        name = "sb" + self.state["run_id"][:13]
        self.state["candidate_route"] = {
            "name": name, "network_pending": False, "ipv6_table": name,
        }
        self.save(self.state)
        tables = self.nft("list", "tables").splitlines()
        if self.networks() or any(f"table {family} {name}" in tables for family in ("inet", "bridge")):
            raise RouteError("candidate network name is occupied")
        self.write(network_pending=True)
        network_id = require_id(self.budget.docker(
            "network", "create", "--driver", "bridge", "--ipv6=false",
            "--label", f"{RUN_LABEL}={self.state['run_id']}",
            "--opt", f"com.docker.network.bridge.name={name}",
            "--opt", "com.docker.network.bridge.enable_icc=false", name,
        ))
        self.write(network_id=network_id)
        network = self.network(network_id)
        config, = network["IPAM"]["Config"]
        subnet = ipaddress.IPv4Network(config["Subnet"])
        address = str(subnet.broadcast_address - 1)
        if (address == config["Gateway"] or any(ipaddress.IPv4Address(ip) in subnet for ip, _ in devices)
                or interface == name):
            raise RouteError("candidate network overlaps the approved route")
        rules = policy(name, address, interface, devices if allow_devices else ())
        self.write(address=address, rules=rules)
        self.nft("-f", "-", input=rules + ipv6_policy(name))
        self.check_rules()
        self.write(rules_checked=True)

    def admit_devices(self, interface, endpoints):
        self.check_rules()
        self.upstream(self.route["name"])
        name = self.route["name"]
        rules = policy(name, self.route["address"], interface, endpoints)
        self.write(rules=rules, admission_pending=True)
        self.nft("-f", "-", input=f"delete table inet {name}\n" + rules)
        self.check_rules()
        self.write(admission_pending=False, devices_admitted=True)

    def check_rules(self):
        actual = self.nft("list", "table", "inet", self.route["name"])
        if normalize_rules(actual) != normalize_rules(self.route["rules"]):
            raise RouteError("candidate firewall readback differs")
        name = self.route["name"]
        if self.route.get("ipv6_table") != name:
            raise RouteError("candidate IPv6 firewall identity differs")
        actual = self.nft("list", "table", "bridge", name)
        if normalize_rules(actual) != normalize_rules(ipv6_policy(name)):
            raise RouteError("candidate IPv6 firewall readback differs")

    def identity(self, container_id, name):
        data = self.inspect(self.budget, container_id)
        try:
            if (data["Id"] == container_id and data["Name"] == f"/{name}"
                    and data["Image"] == self.state["candidate_image_id"]
                    and data["Config"]["Labels"][RUN_LABEL] == self.state["run_id"]
                    and data["HostConfig"]["NetworkMode"] == self.route["network_id"]):
                return data
        except (TypeError, KeyError):
            pass
        raise RouteError("candidate container identity differs")

    def upstream(self, name):
        cid = self.route["candidate_id"]
        data = self.identity(cid, name)
        network = self.network(self.route["network_id"])
        address = self.route["address"]
        attachments = data["NetworkSettings"]["Networks"]
        if (set(attachments) != {self.route["name"]}
                or attachments[self.route["name"]]["NetworkID"] != self.route["network_id"]
                or not data["State"]["Running"] or set(network["Containers"] or {}) != {cid}
                or attachments[self.route["name"]]["IPAddress"] != address
                or network["Containers"][cid]["IPv4Address"].split("/")[0] != address):
            raise RouteError("candidate API attachment differs")
        return address

    def start(self, args, name, **kwargs):
        if self.lookup(self.budget, name):
            raise RouteError("candidate container name is occupied")
        self.write(candidate_pending=True)
        cid = require_id(self.budget.docker(*args, **kwargs))
        self.write(candidate_id=cid)
        self.identity(cid, name)
        self.check_rules()
        self.budget.docker("start", cid, timeout=30)
        return cid

    def cleanup(self):
        container_name = self.route["name"]
        route = self.route
        if route.get("candidate_pending") and not route.get("candidate_removed"):
            current = self.lookup(self.budget, container_name)
            cid = route.get("candidate_id")
            if current:
                if cid and cid != current:
                    raise RouteError("candidate name refers to a different container")
                cid = require_id(current)
                self.identity(cid, container_name)
                self.write(candidate_id=cid)
                self.budget.docker("rm", "-f", cid, timeout=30)
            if not cid:
                raise RouteError("candidate creation is unconfirmed")
            ids = self.budget.docker("container", "ls", "-aq", "--no-trunc").splitlines()
            if cid in ids or self.lookup(self.budget, container_name):
                raise RouteError("candidate removal is unconfirmed")
            self.write(candidate_removed=True)

        if route["network_pending"]:
            ids = self.networks()
            network_id = route.get("network_id")
            if ids:
                found, = ids
                if network_id and found != network_id:
                    raise RouteError("candidate name refers to a different network")
                network_id = require_id(found)
                self.network(network_id)
                self.write(network_id=network_id)
                self.budget.docker("network", "rm", network_id, timeout=30)
            if not network_id:
                raise RouteError("candidate network creation is unconfirmed")
            rows = self.budget.docker("network", "ls", "--no-trunc", "--format", "{{.ID}}").splitlines()
            if network_id in rows or self.networks():
                raise RouteError("candidate network removal is unconfirmed")

        if "rules" in route:
            expected = [f"table inet {route['name']}"]
            if "ipv6_table" in route:
                expected.append(f"table bridge {route['ipv6_table']}")
            tables = self.nft("list", "tables").splitlines()
            present = [table for table in expected if table in tables]
            if present:
                self.write(rules_checked=True)
                for table in present:
                    self.nft("delete", *table.split())
            if not route.get("rules_checked"):
                raise RouteError("candidate firewall installation is unconfirmed")
            tables = self.nft("list", "tables").splitlines()
            if any(table in tables for table in expected):
                raise RouteError("candidate firewall removal is unconfirmed")

    @contextmanager
    def proxy(self, cert, key):
        self.upstream(self.route["name"])
        self.check_rules()
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        stopped = threading.Event()
        candidate = self

        class Handler(socketserver.BaseRequestHandler):
            def handle(self):
                candidate.check_rules()
                address = candidate.upstream(candidate.route["name"])
                self.request.settimeout(2)
                with context.wrap_socket(self.request, server_side=True) as downstream, socket.socket() as upstream:
                    upstream.settimeout(2)
                    upstream.setsockopt(socket.SOL_SOCKET, getattr(socket, "SO_MARK", 36), PROXY_MARK)
                    upstream.connect((address, API_PORT))
                    relay(downstream, upstream, stopped)

        class Server(socketserver.TCPServer):
            def handle_error(self, *_):
                pass

        with Server(("127.0.0.1", 0), Handler) as server:
            worker = threading.Thread(target=server.serve_forever, daemon=True)
            worker.start()
            try:
                yield f"https://127.0.0.1:{server.server_address[1]}"
            finally:
                stopped.set()
                server.shutdown()
                worker.join()


def relay(client, upstream, stopped):
    peers = {client: upstream, upstream: client}
    while not stopped.is_set():
        ready = [client] if client.pending() else select.select(list(peers), [], [], 0.25)[0]
        for source in ready:
            data = source.recv(16384)
            if not data:
                return
            peers[source].sendall(data)
