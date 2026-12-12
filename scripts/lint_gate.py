"""Run the local worker checks after static lint passes."""

import os
import shutil
import subprocess
import sys
from pathlib import Path


CARGO_CHECKS = (
    "cargo fmt --all -- --check",
    "cargo clippy --workspace --all-targets --all-features --locked -- "
    "-D warnings -D clippy::pedantic -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic",
    "cargo test --workspace --all-features --locked",
)

SHARED_CACHE_SUBPATH = Path(".cache") / "manager" / "cargo-target"
DEFAULT_KEEP_OWN_CRATE_DIRS = 4


def _is_within(path: Path, parent: Path) -> bool:
    try:
        path.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def _prune_newest(directory: Path, keep: int) -> int:
    if not directory.is_dir():
        return 0
    entries: list[tuple[float, Path]] = []
    for child in directory.iterdir():
        if not child.is_dir():
            continue
        try:
            entries.append((child.stat().st_mtime, child))
        except OSError:
            continue
    entries.sort(key=lambda item: item[0], reverse=True)
    removed = 0
    for _, stale in entries[keep:]:
        try:
            shutil.rmtree(stale)
            removed += 1
        except OSError:
            continue
    return removed


def prune_shared_cargo_target(
    target_dir: Path,
    *,
    keep: int = DEFAULT_KEEP_OWN_CRATE_DIRS,
    shared_root: Path | None = None,
) -> int:
    """Prune orphaned per-worktree own-crate build and incremental caches.

    Leaves compiled third-party dependencies intact so rebuilds stay fast
    while preventing unbounded cache growth across short-lived worktrees.
    """
    cache_root = shared_root if shared_root is not None else Path.home() / SHARED_CACHE_SUBPATH
    if not _is_within(target_dir, cache_root):
        return 0
    removed = 0
    removed += _prune_newest(target_dir / "debug" / "build" / "sixtyops-manager", keep)
    removed += _prune_newest(target_dir / "debug" / "incremental", keep)
    return removed


def run_all(root: Path) -> int:
    rust = root / "rust"
    env = os.environ.copy()
    try:
        if not env.get("CARGO_TARGET_DIR"):
            # Resolve the workspace override from rust/rust-toolchain.toml.
            active = subprocess.run(
                ["rustup", "show", "active-toolchain"],
                cwd=rust, stdout=subprocess.PIPE, text=True, check=True,
            ).stdout.split()
            if not active:
                print("rustup returned no active toolchain.", file=sys.stderr)
                return 1
            env["CARGO_TARGET_DIR"] = str(
                Path.home() / SHARED_CACHE_SUBPATH / active[0]
            )

        prune_shared_cargo_target(Path(env["CARGO_TARGET_DIR"]))

        for command in CARGO_CHECKS:
            print(command, flush=True)
            subprocess.run(command.split(), cwd=rust, env=env, check=True)
        subprocess.run(
            [sys.executable, "-m", "unittest", "discover", "-s", "tests",
             "-p", "test_lint_manager.py", "-v"],
            cwd=root, check=True,
        )
    except (OSError, subprocess.CalledProcessError) as error:
        print(f"Worker checks failed. {error}", file=sys.stderr)
        return 1
    return 0
