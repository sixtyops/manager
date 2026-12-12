"""Run the local worker checks after static lint passes."""

import os
import subprocess
import sys
from pathlib import Path


CARGO_CHECKS = (
    "cargo fmt --all -- --check",
    "cargo clippy --workspace --all-targets --all-features --locked -- "
    "-D warnings -D clippy::pedantic -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic",
    "cargo test --workspace --all-features --locked",
)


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
                Path.home() / ".cache" / "manager" / "cargo-target" / active[0]
            )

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
