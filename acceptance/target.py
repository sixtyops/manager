import os
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
from datetime import datetime, timedelta, timezone
from contextlib import ExitStack, contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path

import httpx
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from cryptography.x509.oid import NameOID

REPO = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
STARTUP_TIMEOUT = 20
CUSTOM_START_ATTEMPTS = 3


class TargetExited(RuntimeError):
    pass


@dataclass(frozen=True)
class RunningManager:
    url: str
    db_path: Path

    def client(self, *, cookies: httpx.Cookies | None = None) -> httpx.Client:
        return httpx.Client(
            base_url=self.url,
            headers={"Origin": self.url, "Accept": "application/json"},
            timeout=3,
            trust_env=False,
            cookies=cookies,
        )


@dataclass(frozen=True)
class Target:
    name: str
    work_dir: Path
    start_command: list[str] | None
    public_host: str = HOST

    @property
    def data_dir(self) -> Path:
        return self.work_dir / "data"

    @property
    def db_path(self) -> Path:
        return self.data_dir / "sixtyops.db"

    @contextmanager
    def start(self, *, seed_db: Path | None = None, fake_device_ips: tuple[str, ...] = ()):
        self.data_dir.mkdir(mode=0o700 if self.name == "rust" else 0o777, exist_ok=True)
        if seed_db is not None:
            if self.db_path.exists():
                raise ValueError("Use a fresh data directory for a database seed.")
            if self.name == "rust":
                self.db_path.touch(mode=0o600, exist_ok=False)
            shutil.copyfile(seed_db, self.db_path)

        if self.name == "python" and not (self.work_dir / "updater").exists():
            for directory in ("updater", "static"):
                shutil.copytree(
                    REPO / directory,
                    self.work_dir / directory,
                    ignore=shutil.ignore_patterns("__pycache__"),
                )

        log_path = self.work_dir / "manager.log"
        used_ports: set[int] = set()
        attempts = CUSTOM_START_ATTEMPTS if self.start_command else 1
        for attempt in range(attempts):
            log_offset = log_path.stat().st_size if log_path.exists() else 0
            with self._launch(log_path, used_ports, fake_device_ips) as (process, manager):
                try:
                    self._wait_until_ready(process, manager)
                except TargetExited:
                    if attempt + 1 == attempts or not _address_in_use(log_path, log_offset):
                        raise
                    continue
                if self.name == "rust":
                    os.environ["MANAGER_ARMING_ATTESTATION_ROOTS_PEM"] = str(self.work_dir / "arming-root.pem")
                    os.environ["ACCEPTANCE_ARMING_ROOT_KEY"] = str(self.work_dir / "arming-root-key.pem")
                try:
                    yield manager
                finally:
                    if self.name == "rust":
                        os.environ.pop("MANAGER_ARMING_ATTESTATION_ROOTS_PEM", None)
                        os.environ.pop("ACCEPTANCE_ARMING_ROOT_KEY", None)
                        (self.work_dir / "arming-root.pem").unlink(missing_ok=True)
                        (self.work_dir / "arming-root-key.pem").unlink(missing_ok=True)
                return

    @contextmanager
    def _launch(self, log_path: Path, used_ports: set[int], fake_device_ips: tuple[str, ...]):
        with ExitStack() as sockets, socket.socket() as proxy:
            while True:
                listener = sockets.enter_context(socket.socket())
                listener.bind((HOST, 0))
                port = listener.getsockname()[1]
                if port not in used_ports:
                    used_ports.add(port)
                    break
            proxy.bind((HOST, 0))
            refused_proxy = f"http://{HOST}:{proxy.getsockname()[1]}"
            manager = RunningManager(f"http://{self.public_host}:{port}", self.db_path)
            env = {
                "PATH": os.environ.get("PATH", os.defpath),
                "HOME": str(self.work_dir),
                "TZ": "UTC",
                "ACCEPTANCE_HOST": HOST,
                "ACCEPTANCE_PORT": str(port),
                "ACCEPTANCE_DATA_DIR": str(self.data_dir),
                "ACCEPTANCE_DB_PATH": str(self.db_path),
                "SIXTYOPS_DB_PATH": str(self.db_path),
                "PORT": str(port),
                "http_proxy": refused_proxy,
                "https_proxy": refused_proxy,
                "all_proxy": refused_proxy,
                "no_proxy": ",".join(dict.fromkeys((HOST, "localhost", "::1", *fake_device_ips))),
            }
            if "MANAGER_LOAD_TIMINGS" in os.environ:
                env["MANAGER_LOAD_TIMINGS"] = os.environ["MANAGER_LOAD_TIMINGS"]

            command = self.start_command
            if self.name == "rust":
                env["MANAGER_ALLOW_GENERIC_ADMIN_SETUP"] = "1"
                root_key = ec.generate_private_key(ec.SECP256R1())
                name = x509.Name([x509.NameAttribute(NameOID.COMMON_NAME, "Acceptance FIDO Root")])
                root = (x509.CertificateBuilder().subject_name(name).issuer_name(name)
                    .public_key(root_key.public_key()).serial_number(x509.random_serial_number())
                    .not_valid_before(datetime.now(timezone.utc) - timedelta(minutes=1))
                    .not_valid_after(datetime.now(timezone.utc) + timedelta(days=1))
                    .add_extension(x509.BasicConstraints(ca=True, path_length=1), critical=True)
                    .sign(root_key, hashes.SHA256()))
                root_path = self.work_dir / "arming-root.pem"
                root_path.write_bytes(root.public_bytes(serialization.Encoding.PEM))
                root_key_path = self.work_dir / "arming-root-key.pem"
                root_key_path.write_bytes(root_key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption()))
                env["MANAGER_ARMING_ATTESTATION_ROOTS_PEM"] = str(root_path)
                env["ACCEPTANCE_ARMING_ROOT_KEY"] = str(root_key_path)
                env.update(
                    MANAGER_HOST=HOST,
                    MANAGER_PUBLIC_ORIGIN=manager.url,
                    MANAGER_PORT=str(port),
                    MANAGER_DB_PATH=str(self.db_path),
                )
            pass_fds = ()
            if command is None:
                fd = listener.fileno()
                pass_fds = (fd,)
                command = [
                    sys.executable, "-m", "uvicorn", "updater.app:app",
                    "--fd", str(fd),
                ]
            else:
                command = [
                    arg.format(host=HOST, port=port, data_dir=self.data_dir, db_path=self.db_path)
                    for arg in command
                ]
                listener.close()

            with log_path.open("ab") as log:
                log_offset = log.tell()
                process = subprocess.Popen(
                    command,
                    cwd=self.work_dir,
                    env=env,
                    stdin=subprocess.DEVNULL,
                    stdout=log,
                    stderr=subprocess.STDOUT,
                    start_new_session=True,
                    pass_fds=pass_fds,
                )
            try:
                listener.close()
                yield process, manager
            finally:
                _stop_process(process)
                if os.environ.get("MANAGER_LOAD_TIMINGS") == "1":
                    timing_events = (
                        "load.first_contact_timing",
                        "load.poll_contention",
                        "load.site_lease_timing",
                    )
                    with log_path.open("rb") as manager_log:
                        manager_log.seek(log_offset)
                        for raw_line in manager_log:
                            line = raw_line.decode("utf-8", errors="replace")
                            if any(event in line for event in timing_events):
                                print(line.rstrip(), flush=True)

    def _wait_until_ready(self, process: subprocess.Popen, manager: RunningManager) -> None:
        deadline = time.monotonic() + STARTUP_TIMEOUT
        last_status = "no HTTP response"
        with manager.client() as client:
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise TargetExited(
                        f"{self.name} exited with status {process.returncode}."
                    )
                try:
                    response = client.get("/healthz", timeout=0.5)
                    last_status = f"HTTP {response.status_code}"
                    if response.status_code == 200 and process.poll() is None:
                        return
                except httpx.TransportError:
                    pass
                time.sleep(0.05)
        raise RuntimeError(
            f"{self.name} did not become ready within {STARTUP_TIMEOUT} seconds "
            f"({last_status})."
        )


def _address_in_use(log_path: Path, offset: int) -> bool:
    with log_path.open("rb") as log:
        log.seek(offset)
        return any(
            b"address already in use" in line or b"eaddrinuse" in line
            for line in map(bytes.lower, log)
        )


def _stop_process(process: subprocess.Popen) -> None:
    try:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGTERM)
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
    finally:
        with suppress(ProcessLookupError):
            os.killpg(process.pid, signal.SIGKILL)
        process.wait()


def configured_target(work_dir: Path) -> Target:
    name = os.environ.get("ACCEPTANCE_TARGET", "python")
    command = shlex.split(os.environ.get("ACCEPTANCE_START_COMMAND", "")) or None
    if name not in ("python", "rust"):
        raise ValueError("Set ACCEPTANCE_TARGET to python or rust.")
    if name == "rust" and command is None:
        raise ValueError("Set ACCEPTANCE_START_COMMAND to launch the Rust target.")
    return Target(name, work_dir, command)
