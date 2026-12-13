"""Serve the acceptance radios on unprivileged loopback ports."""

import json
import ssl
import sys
from http.server import ThreadingHTTPServer
from threading import Thread

from acceptance.fakes.epmp import FakeEPMP
from acceptance.fakes.mikrotik import FakeMikroTik
from acceptance.fakes.tachyon import FakeTachyon, FakeTachyonConfig
from acceptance.fakes.wave import FakeWave


class ProtectedTachyon(FakeTachyon):
    def handler(self):
        class Handler(super().handler()):
            def do_GET(self):
                if self.path.startswith("/cgi.lua/status") and not self.headers.get("Cookie"):
                    return self.send_error(401)
                return super().do_GET()

        return Handler


def main():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain("tests/fixtures/tls_probe/probe_cert.pem", "tests/fixtures/tls_probe/probe_key.pem")
    host = "127.0.0.1"
    devices = {
        "mikrotik": FakeMikroTik(),
        "cpe_router": FakeMikroTik(),
        "ambiguous": FakeMikroTik(realm="private"),
        "brand_only": FakeMikroTik(realm="MikroTik"),
        "rejected": FakeMikroTik(reject=True),
        "tachyon": FakeTachyon(host),
        "protected": ProtectedTachyon(host),
        "private": FakeTachyonConfig({}, "1.0.0", []),
        "cambium": FakeEPMP(host, role="AP", production_read=True),
        "ubiquiti": FakeWave(host, ap_mode=True, extra_config={"network": {}, "services": {}}),
    }
    ports = {}
    for vendor, device in devices.items():
        server = ThreadingHTTPServer((host, 0), device.handler())
        server.socket = context.wrap_socket(server.socket, server_side=True)
        Thread(target=server.serve_forever, daemon=True).start()
        ports[vendor] = server.server_port
    print(json.dumps(ports), flush=True)
    sys.stdin.read()
    assert not devices["cpe_router"].auth_paths
    assert not devices["ambiguous"].auth_paths
    assert not devices["brand_only"].auth_paths
    assert devices["rejected"].auth_paths == ["/rest/system/resource"]
    assert devices["mikrotik"].auth_paths == [
        "/rest/system/resource", "/rest/system/license", "/rest/interface/ethernet", "/rest/ip/neighbor"
    ]
    assert not devices["cambium"].write_requests and not devices["ubiquiti"].write_requests


if __name__ == "__main__":
    main()
