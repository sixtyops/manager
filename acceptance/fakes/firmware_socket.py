"""Serve one HTTPS fake on an ephemeral port for the Rust firmware engine tests."""

import json
import sys
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Lock

from .epmp import FakeEPMP
from .server import _tls_context
from .tns100 import FakeSwitch
from .wave import FakeWave


def main():
    vendor, version, target, fault, directory = sys.argv[1:]
    directory = Path(directory)
    if vendor == "tachyon":
        device = FakeSwitch(version, target, fault)
    elif vendor == "ubiquiti":
        reported = {
            "wrong_target": "4.1.3-RC3",
            "rc_spelling": "4.1.3rc.2",
        }.get(fault, target)
        device = FakeWave("127.0.0.1", firmware=version, target_version=reported,
                          extra_config={"network": {}})
        if fault == "no_upgrade":
            device.initial_upgrade = None
        if fault == "active_upgrade":
            device.initial_upgrade = {"status": "uploading", "progressPercent": 10}
        if fault == "ambiguous_upgrade":
            device.initial_upgrade = {"status": "ready"}
        if fault == "upload_rejected":
            device.reject_firmware_upload = True
        if fault == "system_cfg":
            device.system_cfg = (
                Path(__file__).resolve().parents[2]
                / "rust/src/devices/ubiquiti/fixtures/system.cfg"
            ).read_bytes()
    else:
        device = FakeEPMP("127.0.0.1", running=version, image_version=target,
                          fault=fault, production_read=True, firmware_bench=True)
        device.sku = 43
    context, fingerprint = _tls_context()
    rotated = _tls_context()[0] if fault == "rotate_pin" else context

    class Handler(device.handler()):
        def persist_state(self):
            temporary = directory / "state.tmp"
            with device.lock, self.server.state_lock:
                state = [device.write_requests, getattr(device, "logout_count", 0),
                         list(getattr(device, "reads", []))]
                temporary.write_text(json.dumps(state))
                temporary.replace(directory / "state")

        def reply(self, *args, **kwargs):
            self.persist_state()
            super().reply(*args, **kwargs)

        def finish(self):
            try:
                super().finish()
            finally:
                self.persist_state()

    class Server(ThreadingHTTPServer):
        def get_request(self):
            sock, address = super().get_request()
            tls = rotated if fault == "rotate_pin" and device.running != version else context
            try:
                return tls.wrap_socket(sock, server_side=True), address
            except OSError:
                sock.close()
                raise

    with Server(("127.0.0.1", 0), Handler) as server:
        server.state_lock = Lock()
        (directory / "ready").write_text(json.dumps([
            f"127.0.0.1:{server.server_port}", list(bytes.fromhex(fingerprint)),
        ]))
        server.serve_forever()


if __name__ == "__main__":
    main()
