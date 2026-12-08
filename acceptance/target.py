import os
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
from contextlib import contextmanager, suppress
from dataclasses import dataclass
from pathlib import Path

import httpx

REPO = Path(__file__).resolve().parents[1]
HOST = "127.0.0.1"
STARTUP_TIMEOUT = 20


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

    @property
    def data_dir(self) -> Path:
        return self.work_dir / "data"

    @property
    def db_path(self) -> Path:
        return self.data_dir / "sixtyops.db"

    @contextmanager
    def start(self, *, seed_db: Path | None = None):
        self.data_dir.mkdir(exist_ok=True)
        if seed_db is not None:
            if self.db_path.exists():
                raise ValueError("Use a fresh data directory for a database seed.")
            shutil.copyfile(seed_db, self.db_path)

        if self.name == "python" and not (self.work_dir / "updater").exists():
            for directory in ("updater", "static"):
                shutil.copytree(
                    REPO / directory,
                    self.work_dir / directory,
                    ignore=shutil.ignore_patterns("__pycache__"),
                )

        with socket.socket() as listener, socket.socket() as proxy:
            listener.bind((HOST, 0))
            proxy.bind((HOST, 0))
            port = listener.getsockname()[1]
            refused_proxy = f"http://{HOST}:{proxy.getsockname()[1]}"
            manager = RunningManager(f"http://{HOST}:{port}", self.db_path)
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
                "no_proxy": f"{HOST},localhost,::1",
            }

            command = self.start_command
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

            with open(self.work_dir / "manager.log", "ab") as log:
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
            listener.close()
            try:
                self._wait_until_ready(process, manager)
                yield manager
            finally:
                _stop_process(process)

    def _wait_until_ready(self, process: subprocess.Popen, manager: RunningManager) -> None:
        deadline = time.monotonic() + STARTUP_TIMEOUT
        log_path = self.work_dir / "manager.log"
        last_status = "no HTTP response"
        with manager.client() as client:
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError(
                        f"{self.name} exited with status {process.returncode}. See {log_path}."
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
            f"({last_status}). See {log_path}."
        )


def _stop_process(process: subprocess.Popen) -> None:
    with suppress(ProcessLookupError):
        os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass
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
