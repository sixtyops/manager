"""Add unverified reader cases to the local Wave fake."""

import hashlib
import json
import ssl
import subprocess
import sys
from http.server import ThreadingHTTPServer
from pathlib import Path
from time import sleep

root = Path(__file__).resolve().parents[5]
sys.path.insert(0, str(root))

from acceptance.fakes.wave import API, CONFIG, LOGIN, SUCCESS, FakeWave

PUBLIC = f"{API}/public/device"
DEVICE = f"{API}/device"
LOGOUT = f"{API}/user/logout"
STATISTICS = f"{API}/statistics"
INTERFACES = f"{API}/interfaces"
AP_EXPORT = Path(__file__).with_name("ap-export.json").read_bytes()
CPE_EXPORT = Path(__file__).with_name("cpe-export.json").read_bytes()
HOST = "127.0.0.1"


def handler(mode, traffic):
    base = FakeWave(
        HOST,
        configuration_read=mode,
        session_ttl=0 if mode == "always_expired" else 60,
        firmware="2.4.0" if mode == "stale" else "2.3.4",
    ).handler()
    active_token = None
    config_reads = 0
    ap = (
        mode == "ap"
        or mode.startswith("ap_without_")
        or mode.startswith("ap_peers")
        or mode in {"dual_radio", "all_disabled", "ap_conflict"}
    )
    model = "Wave-AP" if ap else "Wave-Nano"
    if mode == "ap_peers_micro":
        model = "Wave-AP-Micro"
    identity = {"family": "wave", "model": model}
    export = AP_EXPORT if ap else CPE_EXPORT

    class Handler(base):
        def dispatch(self):
            with traffic.open("a") as log:
                log.write(f"{self.command} {self.path}\n")
            if (self.path, mode) in {(CONFIG, "slow_export"), (LOGIN, "slow_login")}:
                sleep(4)
            super().dispatch()

        do_GET = do_POST = dispatch

        def route(self, body):
            nonlocal active_token
            request = self.command, self.path
            match request:
                case ("GET", path) if path == PUBLIC:
                    public = {**identity, "family": "airmax"} if mode == "wrong_family" else identity
                    return self.reply({"identification": public})
                case ("POST", path) if path == LOGIN:
                    if mode == "locked":
                        return self.reply({"error": 1}, 423)
                    if mode == "limited":
                        return self.reply({"statusCode": 429, "error": 1})
                    if mode == "change_password":
                        return self.reply(
                            {"passwordChangeRequired": True}, token="first-login-fixture-token",
                        )
                    if mode == "html_login":
                        return self.reply(b"<html>Sign in</html>", content_type="text/html")
                    return super().route(body)
                case ("POST", path) if path == LOGOUT:
                    if active_token is None or self.headers.get("x-auth-token") != active_token:
                        return self.reply({"error": "unexpected logout token"}, 403)
                    if mode in {"logout_failed", "expired_logout_failed"}:
                        return self.reply({"error": 1}, 503)
                    if mode == "logout_html":
                        return self.reply(b"<html>Sign in</html>", content_type="text/html")
                    if mode == "logout_empty_object":
                        return self.reply({})
                    active_token = None
                    if mode == "always_expired":
                        return self.reply({"error": "expired"}, 401)
                    if mode == "logout_json_success":
                        return self.reply(SUCCESS)
                    return self.reply(b"", 204)
                case ("GET", path) if path in (STATISTICS, INTERFACES):
                    if active_token is None or self.headers.get("x-auth-token") != active_token:
                        return self.reply({"error": "unauthorized"}, 401)
                    if path == STATISTICS:
                        if mode == "ap_peers_micro":
                            return self.reply([{"wireless": {"peers": [{
                                "common": {
                                    "identification": {"mac": "ac:8b:a9:bf:c7:98"},
                                    "mgmtIp": "192.0.2.52",
                                },
                                "local": [{}, {}],
                                "remote": [{}, {}],
                            }]}}])
                        if mode == "ap_peers_statistics":
                            return self.reply([
                                {"wireless": {"stations": [
                                    {"mac": "ac:8b:a9:bf:c7:96",
                                     "remote": {"ipAddress": "192.0.2.50"}},
                                    {"mac": "ac:8b:a9:bf:c7:97", "ipv4": "192.0.2.51"},
                                ]}},
                            ])
                        return self.reply({"error": "not found"}, 404)
                    if mode == "ap_peers_interfaces":
                        return self.reply({"interfaces": [
                            {"wireless": {"stations": [
                                {"macAddress": "ac:8b:a9:bf:c7:98", "lastIp": "192.0.2.52"},
                            ]}},
                        ]})
                    return self.reply({"error": "not found"}, 404)
                case ("GET", path) if path in (DEVICE, CONFIG):
                    if active_token is None or self.headers.get("x-auth-token") != active_token:
                        return self.reply({"error": "unauthorized"}, 401)
                    return super().route(body)
                case _:
                    return self.reply({"error": "unexpected request"}, 405)

        def reply(self, value, status=200, *, token=None, **options):
            nonlocal active_token, config_reads
            if token is not None:
                active_token = token
                if mode == "login_redirect":
                    status = 302
            if status == 200 and self.path == DEVICE:
                value["identification"].update(identity)
                value["identification"]["serialNumber"] = "FIXTURE-SERIAL"
                if mode == "ap":
                    value["identification"]["firmware"] = "MGMP.ipq807x.v2.3.4.1234abcd.260101.1200"
                mac_modes = {
                    "ap_peers_micro": "ac:8b:a9:bf:c7:95",
                    "mac_only": "ac:8b:a9:bf:c7:95",
                    "mac_malformed": "ac:8b:a9:bf:c7:9g",
                    "mac_zero": "00:00:00:00:00:00",
                    "mac_broadcast": "ff:ff:ff:ff:ff:ff",
                    "mac_and_serial": "ac:8b:a9:bf:c7:95",
                }
                if mode in mac_modes:
                    value["identification"]["mac"] = mac_modes[mode]
                if mode in mac_modes and mode != "mac_and_serial":
                    del value["identification"]["serialNumber"]
                elif mode == "mac_missing":
                    del value["identification"]["serialNumber"]
                if mode == "bad_firmware":
                    value["identification"]["firmwareVersion"] = " "
                if mode == "changed_model":
                    value["identification"]["model"] = "Wave-LR"
            if status == 200 and self.path == CONFIG and isinstance(value, dict):
                value = export
                if mode in {"stale", "expired_logout_failed"} and config_reads == 0:
                    status, value = 401, {"error": "expired"}
                elif mode == "html_export":
                    value = b"<html>Sign in</html>"
                    options["content_type"] = "text/html"
                elif "_without_" in mode:
                    value = json.loads(export)
                    del value[mode.split("_without_", 1)[1]]
                elif mode == "ptp":
                    value = json.loads(export)
                    value["wireless"]["interfaces"][0]["ptpMode"] = True
                elif mode == "dual_radio":
                    value = json.loads(export)
                    value["wireless"]["interfaces"] = [
                        {"apMode": True, "ptpMode": False, "enabled": True},
                        {"apMode": False, "ptpMode": True, "enabled": False},
                    ]
                elif mode == "all_disabled":
                    value = json.loads(export)
                    value["wireless"]["interfaces"] = [
                        {"apMode": True, "ptpMode": False, "enabled": False},
                        {"apMode": False, "ptpMode": True, "enabled": False},
                    ]
                elif mode == "ap_conflict":
                    value = json.loads(export)
                    value["wireless"]["interfaces"] = [
                        {"apMode": True, "ptpMode": False, "enabled": True},
                        {"apMode": False, "ptpMode": False, "enabled": True},
                    ]
                elif mode == "oversized":
                    value = b" " * (1024 * 1024 + 1)
                config_reads += 1
            try:
                return super().reply(value, status, token=token, **options)
            except (ConnectionError, ssl.SSLEOFError):
                pass

        def send_response(self, code, message=None):
            super().send_response(code, message)
            if code == 302:
                self.send_header("Location", "/unexpected-redirect")

    return Handler


def main():
    mode, directory = sys.argv[1:]
    directory = Path(directory)
    cert, key = directory / "cert.pem", directory / "key.pem"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
         "-subj", "/CN=Fake Wave", "-addext", "basicConstraints=critical,CA:FALSE",
         "-keyout", str(key), "-out", str(cert)],
        check=True, capture_output=True, timeout=10,
    )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(cert, key)
    pin = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).digest()
    with ThreadingHTTPServer((HOST, 0), handler(mode, directory / "traffic")) as server:
        server.socket = context.wrap_socket(server.socket, server_side=True)
        ready = directory / "ready.tmp"
        ready.write_text(json.dumps([f"{HOST}:{server.server_port}", list(pin)]))
        ready.rename(directory / "ready")
        server.serve_forever()


if __name__ == "__main__":
    main()
