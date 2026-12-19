"""Resolve and build Rust acceptance example binaries using the shared Cargo target."""

from functools import cache
import os
from pathlib import Path
import shlex
import subprocess

REPO = Path(__file__).resolve().parents[1]
SHARED_CACHE_SUBPATH = Path(".cache") / "manager" / "cargo-target"


def _shared_cache_root() -> Path | None:
    candidates = [Path.home() / SHARED_CACHE_SUBPATH]
    sudo_user = os.environ.get("SUDO_USER")
    if sudo_user:
        try:
            import pwd

            candidates.append(Path(pwd.getpwnam(sudo_user).pw_dir) / SHARED_CACHE_SUBPATH)
        except (ImportError, KeyError):
            pass
    for candidate in candidates:
        if candidate.is_dir():
            return candidate
    return None


def resolve_cargo_target_dir(repo_root: Path = REPO) -> Path:
    """Resolve the effective Cargo target directory for acceptance probe builds."""
    raw = os.environ.get("CARGO_TARGET_DIR", "").strip()
    if raw:
        target = Path(raw)
        return target if target.is_absolute() else repo_root / "rust" / target

    shared_root = _shared_cache_root()
    if shared_root is not None:
        try:
            active = subprocess.run(
                ["rustup", "show", "active-toolchain"],
                cwd=repo_root / "rust",
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                check=True,
            ).stdout.split()
            if active:
                return shared_root / active[0]
        except (OSError, subprocess.CalledProcessError):
            pass
        children = sorted(child for child in shared_root.iterdir() if child.is_dir())
        if len(children) == 1:
            return children[0]

    return repo_root / "rust" / "target"


def example_command(
    example: str,
    env_var: str | None = None,
    *,
    repo_root: Path = REPO,
    capture_output: bool = False,
) -> list[str]:
    """Return the command for a Rust acceptance example, avoiding root Cargo builds."""
    if env_var:
        override = os.environ.get(env_var, "").strip()
        if override:
            return shlex.split(override)

    target_dir = resolve_cargo_target_dir(repo_root)
    executable = target_dir / "debug" / "examples" / example

    if hasattr(os, "geteuid") and os.geteuid() == 0:
        if executable.exists():
            return [str(executable)]
        hint = f" or set {env_var}" if env_var else ""
        raise RuntimeError(
            f"Refusing to run `cargo build` as root for example `{example}` "
            f"(missing {executable}). Build it as a non-root user with "
            f"`CARGO_TARGET_DIR={target_dir} cargo build --locked --example {example}`{hint}."
        )

    _build_example(example, repo_root, target_dir, capture_output)
    return [str(executable)]


@cache
def _build_example(
    example: str, repo_root: Path, target_dir: Path, capture_output: bool
) -> None:
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(target_dir)
    subprocess.run(
        ["cargo", "build", "--locked", "--example", example],
        cwd=repo_root / "rust",
        env=env,
        check=True,
        timeout=300,
        capture_output=capture_output,
    )
