"""Serve one HTTPS fake on an ephemeral port for the Rust firmware engine tests."""

import json
import sys
from http.server import ThreadingHTTPServer
from pathlib import Path

from .epmp import FakeEPMP
from .server import _tls_context
from .wave import FakeWave


def main():
    vendor, version, target, fault, directory = sys.argv[1:]
    directory = Path(directory)
    if vendor == "ubiquiti":
        device = FakeWave("127.0.0.1", firmware=version,
                          target_version="2.5.0" if fault == "wrong_target" else target,
                          extra_config={"network": {}})
    else:
        device = FakeEPMP("127.0.0.1", running=version, image_version=target,
                          fault=fault, production_read=True, firmware_bench=True)
        device.sku = 43
    context, fingerprint = _tls_context()

    class Handler(device.handler()):
        def finish(self):
            super().finish()
            state = [device.write_requests, getattr(device, "logout_count", 0)]
            temporary = directory / "state.tmp"
            with self.server.state_lock:
                temporary.write_text(json.dumps(state))
                temporary.replace(directory / "state")

    from threading import Lock

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.state_lock = Lock()
        server.socket = context.wrap_socket(server.socket, server_side=True)
        (directory / "ready").write_text(json.dumps([
            f"127.0.0.1:{server.server_port}", list(bytes.fromhex(fingerprint)),
        ]))
        server.serve_forever()


if __name__ == "__main__":
    main()
