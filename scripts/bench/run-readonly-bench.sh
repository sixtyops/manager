#!/usr/bin/env bash
if [ "${BASH_VERSINFO[0]:-0}" -lt 4 ]; then
  for bash_path in /opt/homebrew/bin/bash /usr/local/bin/bash; do
    if [ -x "$bash_path" ]; then
      exec "$bash_path" "$0" "$@"
    fi
  done
  echo "run-readonly-bench: REFUSED: lab-update requires Bash 4 or newer" >&2
  exit 2
fi
# Run bench checks against the lab devices without printing
# credentials.
#
# Usage, from the root of the checkout under test:
#   /path/to/run-readonly-bench.sh <full-commit-sha> \
#     [--mode integration|local-poll|rust-peer-poll|rust-scheduled-ntp|session-proof|local-switch|firmware-stop|lab-update|hardware-acceptance] [--dry-run] [--duration-min N] [--stop-id N] [--firmware-file NAME] [--bank-mode one] [--target ap|cpe|both] [--owner-reservation RUN]
#
# Run this script from a trusted checkout of main. It tests the checkout in
# the current directory, so the commit under test does not need to contain it.
#
# Set SIXTYOPS_BENCH_MANAGER_ACCESS_FILE and SIXTYOPS_BENCH_AP_ACCESS_FILE to
# separate private files with "Key: value" lines. SIXTYOPS_BENCH_ACCESS_FILE
# remains available for one-file setups. This script parses each file in a
# subshell, runs one fixed mode, limits device output, and writes a summary
# outside the repository. The scheduled NTP lane can take AP model, AP firmware,
# and NTP server from SIXTYOPS_BENCH_AP_MODEL, SIXTYOPS_BENCH_AP_FIRMWARE, and
# SIXTYOPS_BENCH_NTP_SERVER when the AP access file omits them. See docs/dev-hardware-validation.md.
#
# Do not add tracing (set -x) or an environment dump to this script.

set -euo pipefail
set +x

PYTEST_MARKER="integration and dev_blocking and not slow"

# The integration mode runs only against the authorized dev host.
ALLOWED_TEST_HOST="sixtyops-dev.infra.treehouse.mn"
ALLOWED_DEV_HOSTNAME="manager-dev01"

# Write-lane inputs. The script removes them from the child environment, so
# a write test fixture skips even if it is collected.
WRITE_LANE_VARS="SIXTYOPS_TEST_FIRMWARE_AP_IP SIXTYOPS_TEST_OIDC_PROVIDER_URL SIXTYOPS_TEST_OIDC_CLIENT_ID SIXTYOPS_TEST_OIDC_CLIENT_SECRET SIXTYOPS_TEST_OIDC_REDIRECT_URI SIXTYOPS_TEST_OIDC_ALLOWED_GROUP SIXTYOPS_TEST_OIDC_ADMIN_GROUP"

# Changes to these paths in the commit under test stop the run. The operator
# must review such a change and run the bench manually.
PROTECTED_PATHS="tests/integration tests/conftest.py conftest.py pyproject.toml"

refuse() {
  echo "run-readonly-bench: REFUSED: $*" >&2
  exit 2
}

usage() {
  echo "usage: run-readonly-bench.sh <full-commit-sha> [--mode integration|local-poll|rust-peer-poll|rust-scheduled-ntp|session-proof|local-switch|firmware-stop|lab-update|hardware-acceptance] [--dry-run] [--duration-min N] [--stop-id N] [--firmware-file NAME] [--bank-mode one] [--target ap|cpe|both] [--owner-reservation RUN]" >&2
  exit 2
}

# Print the physical path of a directory.
physical_dir() {
  (cd "$1" 2>/dev/null && pwd -P)
}

# Remove leading and trailing white space.
trim() {
  local s=$1
  s="${s#"${s%%[![:space:]]*}"}"
  s="${s%"${s##*[![:space:]]}"}"
  printf '%s' "$s"
}

# Reject symlinks in every component before resolving the path.
has_symlink_component() {
  local path=$1 current part
  [[ $path = /* ]] || path="$PWD/$path"
  current=""
  IFS=/ read -r -a path_parts <<< "$path"
  for part in "${path_parts[@]}"; do
    [ -n "$part" ] || continue
    if [ "$part" = . ]; then
      continue
    elif [ "$part" = .. ]; then
      current="$current/.."
    else
      current="$current/$part"
    fi
    [ ! -L "$current" ] || return 0
  done
  return 1
}

[ $# -ge 1 ] || usage
expected_sha=$1
shift
mode=integration
duration_min=35
duration_explicit=0
stop_id=""
firmware_file=""
bank_mode=one
target=ap
owner_reservation=""
dry_run=0
while [ $# -gt 0 ]; do
  case $1 in
    --mode)
      [ $# -ge 2 ] || usage
      mode=$2
      shift
      ;;
    --duration-min)
      [ $# -ge 2 ] || usage
      duration_min=$2
      duration_explicit=1
      shift
      ;;
    --stop-id)
      [ $# -ge 2 ] || usage
      stop_id=$2
      shift
      ;;
    --firmware-file)
      [ $# -ge 2 ] || usage
      firmware_file=$2
      shift
      ;;
    --bank-mode)
      [ $# -ge 2 ] || usage
      bank_mode=$2
      shift
      ;;
    --target)
      [ $# -ge 2 ] || usage
      target=$2
      shift
      ;;
    --owner-reservation)
      [ $# -ge 2 ] || usage
      owner_reservation=$2
      shift
      ;;
    --dry-run)
      dry_run=1
      ;;
    *) refuse "unknown option" ;;
  esac
  shift
done
case $mode in
  integration | local-poll | rust-peer-poll | rust-scheduled-ntp | session-proof | local-switch | firmware-stop | lab-update | hardware-acceptance) ;;
  *) refuse "unknown mode" ;;
esac
if [ "$mode" = hardware-acceptance ] && { [ "${CI+x}" ] || [ "${GITHUB_ACTIONS+x}" ]; }; then
  refuse "hardware acceptance must run outside CI"
fi
if [ "$mode" = lab-update ]; then
  [ -n "$firmware_file" ] || refuse "lab-update requires --firmware-file"
  [[ $firmware_file != */* && $firmware_file != *\\* && $firmware_file = *.bin ]] || refuse "lab-update requires a .bin filename without a path"
  [ "$bank_mode" = one ] || refuse "--bank-mode must be one"
  [ "$target" = ap ] || [ "$target" = cpe ] || [ "$target" = both ] || refuse "--target must be ap, cpe, or both"
elif [ -n "$firmware_file" ] || [ "$bank_mode" != one ] || [ "$target" != ap ]; then
  refuse "--firmware-file, --bank-mode, and --target are only valid with lab-update"
fi
if [ "$mode" = firmware-stop ]; then
  [[ $stop_id =~ ^[1-9][0-9]*$ ]] || refuse "firmware-stop requires a positive --stop-id"
elif [ -n "$stop_id" ]; then
  refuse "--stop-id is only valid with firmware-stop"
fi
if [ "$mode" = session-proof ] && [ "$duration_explicit" = 0 ]; then
  duration_min=3
fi
if [ "$dry_run" = 1 ] && [ "$mode" != rust-peer-poll ] && [ "$mode" != rust-scheduled-ntp ]; then
  refuse "--dry-run is only valid with rust-peer-poll"
fi
[[ $duration_min =~ ^[1-9][0-9]{0,2}$ ]] || refuse "--duration-min must be a whole number from 1 to 999"

bench_dir=$(physical_dir "$(dirname "$0")")
wrapper="$bench_dir/${0##*/}"

# 1. Exact-head proof. This runs before the script reads the access file.
[[ $expected_sha =~ ^[0-9a-f]{40}$ ]] || refuse "the SHA must be a full 40-character lowercase commit ID"
repo=$(git rev-parse --show-toplevel 2>/dev/null) || refuse "run this script inside the checkout under test"
repo=$(physical_dir "$repo")
cd "$repo"
head_sha=$(git rev-parse HEAD)
[ "$head_sha" = "$expected_sha" ] || refuse "HEAD is $head_sha, not $expected_sha"
[ -z "$(git status --porcelain)" ] || refuse "the working tree has changes or untracked files"

base=$(git merge-base origin/main HEAD 2>/dev/null) || refuse "cannot find the merge base with origin/main"
source_sha=$head_sha
if [ "$mode" = hardware-acceptance ]; then
  source_sha=$(git rev-parse --verify 'origin/main^{commit}') || refuse "merged origin/main is unavailable"
  git diff --quiet --no-ext-diff --no-textconv "$source_sha" "$head_sha" -- \
    acceptance scripts/bench scripts/__init__.py conftest.py pyproject.toml \
    || refuse "live bench code or pytest hooks differ from merged origin/main"
  git show "$source_sha:scripts/bench/run-readonly-bench.sh" | cmp -s - "$wrapper" \
    || refuse "the live wrapper differs from merged origin/main"
  [[ $owner_reservation =~ ^[a-zA-Z0-9][a-zA-Z0-9._-]{0,79}$ ]] \
    || refuse "hardware acceptance requires --owner-reservation RUN"
elif [ -n "$owner_reservation" ]; then
  refuse "--owner-reservation is only valid with hardware-acceptance"
fi
# shellcheck disable=SC2086
git diff --quiet "$base" HEAD -- $PROTECTED_PATHS || refuse "the commit changes test infrastructure; the operator must run it manually"

redacted_status() {
  local command_status=$1 redact_status=$2
  if [ "$redact_status" -ne 0 ]; then
    echo "run-readonly-bench: FAIL: redaction failed (exit $redact_status)" >&2
    if [ "$command_status" -eq 0 ]; then
      return "$redact_status"
    fi
  fi
  return "$command_status"
}

# Build before reading private access files. Keep the shared Cargo artifact
# locked through the copy into this run's private directory.
work_dir=""
rust_run_dir=""
cleanup() {
  [ -z "$work_dir" ] || rm -rf "$work_dir"
  [ -z "$rust_run_dir" ] || rm -rf "$rust_run_dir"
}
trap cleanup EXIT
rust_binary=""
if [ "$mode" = rust-peer-poll ] || [ "$mode" = rust-scheduled-ntp ]; then
  if [ -n "${SIXTYOPS_BENCH_PYTHON:-}" ]; then
    python=$SIXTYOPS_BENCH_PYTHON
  elif [ -x "$repo/.venv/bin/python" ]; then
    python="$repo/.venv/bin/python"
  else
    python=$(command -v python3) || refuse "python3 is not available"
  fi
  if [ "$mode" = rust-peer-poll ] && { [ ! -f "$repo/rust/src/main.rs" ] \
    || ! grep -q '__rust-peer-poll' "$repo/rust/src/main.rs" \
    || ! grep -q '^bench = \[\]' "$repo/rust/Cargo.toml"; }; then
    refuse "checked-out head lacks the feature-gated bench subcommand"
  fi
  toolchain=$(rustc --version 2>/dev/null | awk '{print $2}')
  host=$(rustc -vV 2>/dev/null | sed -n 's/^host: //p')
  [ -n "$toolchain" ] && [ -n "$host" ] || refuse "Rust toolchain information is unavailable"
  export CARGO_TARGET_DIR="$HOME/.cache/manager/cargo-target/$toolchain-$host"
  mkdir -p "$CARGO_TARGET_DIR"
  rust_run_dir=$(mktemp -d "${TMPDIR:-/tmp}/sixtyops-rust-bench-XXXXXX")
  chmod 700 "$rust_run_dir"
  rust_binary="$rust_run_dir/sixtyops-manager"
  if [ "$mode" = rust-scheduled-ntp ]; then
    trap 'exit 130' INT
    trap 'exit 143' TERM
    trap 'exit 129' HUP
    rust_binary="$rust_run_dir/tachyon_scheduled_ntp_bench"
    echo "== lane: rust-scheduled-ntp (checked-out scheduled NTP example)"
    "$python" -IB "$bench_dir/scheduled_ntp.py" build "$repo" "$head_sha" "$host" "$rust_binary"
  else
    echo "== lane: rust-peer-poll (checked-out Rust poller)"
    "$python" -c '
import fcntl
import os
import subprocess
import sys
import textwrap

lock_path, repo, target_dir, run_dir, run_binary = sys.argv[1:]
build_env = {name: os.environ[name] for name in ("PATH", "HOME") if name in os.environ}
build_env["CARGO_TARGET_DIR"] = target_dir
for name in ("CARGO_HOME", "RUSTUP_HOME"):
    if name in os.environ:
        build_env[name] = os.environ[name]
with open(lock_path, "a+") as lock_file:
    fcntl.flock(lock_file, fcntl.LOCK_EX)
    linker = os.path.join(run_dir, "linker")
    with open(linker, "w") as linker_file:
        linker_file.write(textwrap.dedent("""\
            #!/usr/bin/env python3
            import os
            import shutil
            import subprocess
            import sys
            args = sys.argv[1:]
            result = subprocess.run([os.environ["SIXTYOPS_BENCH_HOST_LINKER"], *args])
            if result.returncode:
                raise SystemExit(result.returncode)
            output = args[args.index("-o") + 1]
            shutil.copy2(output, os.environ["SIXTYOPS_BENCH_PRIVATE_BINARY"])
            os.chmod(os.environ["SIXTYOPS_BENCH_PRIVATE_BINARY"], 0o700)
        """))
    os.chmod(linker, 0o700)
    build_env["SIXTYOPS_BENCH_HOST_LINKER"] = subprocess.check_output(["sh", "-c", "command -v cc"], text=True).strip()
    build_env["SIXTYOPS_BENCH_PRIVATE_BINARY"] = run_binary
    result = subprocess.run(
        ["cargo", "rustc", "--locked", "--features", "bench", "--bin", "sixtyops-manager", "--", "-C", "linker=" + linker],
        cwd=os.path.join(repo, "rust"), env=build_env,
    )
    if result.returncode:
        raise SystemExit(result.returncode)
' "$CARGO_TARGET_DIR/bench-build.lock" "$repo" "$CARGO_TARGET_DIR" "$rust_run_dir" "$rust_binary" 2>&1 \
    | "$python" "$bench_dir/redact.py"
    redacted_status "${PIPESTATUS[@]}"
    build_status=$?
    [ "$build_status" = 0 ] || exit "$build_status"
  fi
  [ -x "$rust_binary" ] || refuse "Rust build did not produce a private executable"
fi

if [ "$mode" = integration ]; then
  READONLY_TESTS=()
  while IFS= read -r test_file; do
    [ -n "$test_file" ] && READONLY_TESTS+=("$test_file")
  done < "$bench_dir/readonly-tests.txt"
  DESELECT=()
  while IFS= read -r test_node; do
    [ -n "$test_node" ] && DESELECT+=("$test_node")
  done < "$bench_dir/readonly-deselect.txt"
fi

# 2. Validate every supplied source. Do not print paths or file contents.
manager_access_file=${SIXTYOPS_BENCH_MANAGER_ACCESS_FILE:-}
ap_access_file=${SIXTYOPS_BENCH_AP_ACCESS_FILE:-}
legacy_access_file=${SIXTYOPS_BENCH_ACCESS_FILE:-}
legacy_mode=0
if [ -n "$legacy_access_file" ]; then
  [ -z "$manager_access_file" ] && [ -z "$ap_access_file" ] || refuse "use either the legacy access file or separate source files"
  manager_access_file=$legacy_access_file
  ap_access_file=$legacy_access_file
  legacy_mode=1
fi
if [ "$mode" = rust-peer-poll ] && [ -z "$manager_access_file" ]; then
  refuse "rust-peer-poll requires the Manager access source"
fi
need_manager=0
case $mode in integration | firmware-stop | lab-update | hardware-acceptance) need_manager=1 ;; esac
if [ "$need_manager" = 1 ] && { [ -z "$manager_access_file" ] || [ -z "$ap_access_file" ]; }; then
  refuse "Manager and AP access sources are required for this mode"
fi
case $mode in
  local-poll | rust-peer-poll | session-proof | local-switch | lab-update | hardware-acceptance) [ -n "$ap_access_file" ] || refuse "the AP access source is required for this mode" ;;
esac
if [ "$mode" = rust-scheduled-ntp ] && [ -z "$ap_access_file" ] &&
    { [ "$dry_run" = 0 ] || [ -n "$manager_access_file" ]; }; then
  refuse "rust-scheduled-ntp requires the AP access source"
fi
for access_file in "$manager_access_file" "$ap_access_file"; do
  [ -n "$access_file" ] || continue
  has_symlink_component "$access_file" && refuse "an access source path contains a symlink"
  [ -f "$access_file" ] && [ -r "$access_file" ] || refuse "an access source is missing or not a readable regular file"
  [ -O "$access_file" ] || refuse "an access source is not owned by the current user"
  access_mode=$(stat -c %a "$access_file" 2>/dev/null || stat -f %Lp "$access_file")
  case $access_mode in 600 | 400) ;; *) refuse "an access source mode must be 600 or 400" ;; esac
  access_dir=$(physical_dir "$(dirname "$access_file")")
  case "$access_dir/" in
    "$repo"/* | "$bench_dir"/*) refuse "an access source must be outside the repository" ;;
  esac
done

# 3. Summary location, outside the repository.
umask 077
summary_dir=${SIXTYOPS_BENCH_SUMMARY_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/sixtyops-bench}
mkdir -p "$summary_dir" 2>/dev/null || refuse "cannot create the summary directory"
if [ "$mode" = local-switch ] || [ "$mode" = firmware-stop ]; then
  [ ! -L "$summary_dir" ] && [ -O "$summary_dir" ] || refuse "the summary directory must belong to the current user and must not be a symlink"
  summary_mode=$(stat -c %a "$summary_dir" 2>/dev/null || stat -f %Lp "$summary_dir")
  [ "$summary_mode" = 700 ] || refuse "the summary directory mode must be 700"
fi
summary_dir=$(physical_dir "$summary_dir")
case "$summary_dir/" in
  "$repo"/*) refuse "the summary directory must be outside the repository" ;;
esac
run_id="$(date -u +%Y%m%dT%H%M%SZ)-${head_sha:0:12}-$mode"
log_file="$summary_dir/$run_id.log"
summary_file="$summary_dir/$run_id.summary.txt"

# Reserve private output files before a local reader can log in.
if [ "$mode" = local-switch ] || [ "$mode" = firmware-stop ]; then
  for output_file in "$log_file" "$summary_file"; do
    (set -o noclobber; : > "$output_file") 2>/dev/null || refuse "cannot reserve a private output file"
    output_mode=$(stat -c %a "$output_file" 2>/dev/null || stat -f %Lp "$output_file")
    [ -O "$output_file" ] && [ "$output_mode" = 600 ] || refuse "the output file must be owned by the current user with mode 600"
  done
fi

if [ "$mode" = hardware-acceptance ]; then
  python=${SIXTYOPS_BENCH_PYTHON:-}
  [[ $python = /* && -x $python ]] || refuse "set SIXTYOPS_BENCH_PYTHON to the trusted Python outside the checkout"
  python_dir=$(physical_dir "$(dirname "$python")")
  python_binary=$(realpath "$python") || refuse "cannot resolve the trusted Python"
  case "$python_dir/:$python_binary" in
    "$repo"/* | *:"$repo"/*) refuse "the live Python must be outside the checkout" ;;
  esac
  (cd / && "$python" -I -c "import pytest, pytest_timeout") 2>/dev/null \
    || refuse "pytest and pytest-timeout are required in the trusted Python"
elif [ -n "${SIXTYOPS_BENCH_PYTHON:-}" ]; then
  python=$SIXTYOPS_BENCH_PYTHON
elif [ -x "$repo/.venv/bin/python" ]; then
  python="$repo/.venv/bin/python"
else
  python=$(command -v python3) || refuse "python3 is not available"
fi
if [ "$mode" = integration ]; then
  "$python" -c "import pytest, pytest_timeout" 2>/dev/null || refuse "pytest and pytest-timeout are required (pip install -r requirements.txt)"
fi
# The local modes use a temporary archive. Live acceptance uses merged main.
# updater.database creates data/sixtyops.db on import, so the copy gets a
# fresh database and key, and the checkout stays unchanged. The script
# deletes the copy at exit.
code_dir=$repo
if [ "$mode" != integration ] && [ "$mode" != rust-scheduled-ntp ]; then
  work_dir=$(mktemp -d "${TMPDIR:-/tmp}/sixtyops-bench-XXXXXX")
  code_dir="$work_dir/src"
  archive_file="$work_dir/source.tar"
  mkdir "$code_dir"
  git archive "$source_sha" > "$archive_file"
  tar -x -f "$archive_file" -C "$code_dir"
  if [ "$mode" = hardware-acceptance ]; then
    bench_dir="$code_dir/scripts/bench"
  fi
  if [ "$mode" != local-switch ] && [ "$mode" != firmware-stop ] && [ "$mode" != hardware-acceptance ] && [ "$mode" != rust-peer-poll ]; then
    (cd "$code_dir" && "$python" -c "from updater import database; database.init_db(); import updater.poller" >/dev/null 2>&1) || refuse "the commit dependencies are not installed for this Python (set SIXTYOPS_BENCH_PYTHON)"
  fi
fi

dev_lock_pid=""
dev_lock_host=""
dev_lock_helper_read_fd=""
dev_lock_helper_write_fd=""
dev_lock_read_fd=""
dev_lock_write_fd=""
stop_dev_hardware_lock() {
  if [ -n "$dev_lock_helper_write_fd" ]; then
    exec {dev_lock_helper_write_fd}>&-
  fi
  if [ -n "$dev_lock_helper_read_fd" ]; then
    exec {dev_lock_helper_read_fd}<&-
  fi
  dev_lock_helper_write_fd=""
  dev_lock_helper_read_fd=""
  if [ -n "$dev_lock_write_fd" ]; then
    exec {dev_lock_write_fd}>&-
  fi
  if [ -n "$dev_lock_read_fd" ]; then
    exec {dev_lock_read_fd}<&-
  fi
  if [ "$dev_lock_pid" != 0 ] && [ -n "$dev_lock_pid" ]; then
    if [ "${1:-}" = 75 ]; then
      kill "$dev_lock_pid" 2>/dev/null || true
    fi
    wait "$dev_lock_pid" 2>/dev/null || true
  fi
  dev_lock_pid=""
  dev_lock_read_fd=""
  dev_lock_write_fd=""
}
validate_dev_hardware_host() {
  local lock_host=$1 ssh_hostname
  [[ $lock_host =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || return 1
  ssh_hostname=$(ssh -T "$lock_host" hostname 2>/dev/null) || return 1
  [ "$ssh_hostname" = "$ALLOWED_DEV_HOSTNAME" ]
}
acquire_dev_hardware_lock() {
  local lock_host=$1 lock_result holder
  [[ $lock_host =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || return 1
  dev_lock_host=$lock_host
  holder=$(base64 < "$bench_dir/acceptance_lock.py" | tr -d '\n') || return 1
  coproc DEV_LOCK_SESSION {
    exec ssh -T "$dev_lock_host" "flock -n /var/lock/sixtyops-dev-hardware.lock python3 -c 'import base64;exec(base64.b64decode(\"$holder\"))'" 2>/dev/null
  }
  dev_lock_pid=${DEV_LOCK_SESSION_PID:-0}
  dev_lock_read_fd=${DEV_LOCK_SESSION[0]:-}
  dev_lock_write_fd=${DEV_LOCK_SESSION[1]:-}
  if [ -n "$dev_lock_read_fd" ] && IFS= read -r -t 5 lock_result <&"$dev_lock_read_fd" && [ "$lock_result" = ACQUIRED ]; then
    # Duplicate the coprocess pipes so the helper can inherit them.
    if exec {dev_lock_helper_read_fd}<&"$dev_lock_read_fd" {dev_lock_helper_write_fd}>&"$dev_lock_write_fd"; then
      return 0
    fi
  fi
  stop_dev_hardware_lock
  return 1
}
release_dev_hardware_lock() {
  stop_dev_hardware_lock "$@"
}

# 4. Parse the access file and run one mode in a subshell. The credential
# values exist only in this subshell and its children.
set +e
(
  set +x
  # Only values parsed from the selected access source can satisfy a mode.
  unset SIXTYOPS_TEST_URL SIXTYOPS_TEST_CA_FILE SIXTYOPS_TEST_USER SIXTYOPS_TEST_PASS
  unset SIXTYOPS_TEST_AP_IP SIXTYOPS_TEST_CONFIG_AP_IP SIXTYOPS_TEST_SWITCH_IP
  unset SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_SM_303L_IP SIXTYOPS_BENCH_SM_303X_IP
  unset SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS
  unset SIXTYOPS_BENCH_AP_SERIAL SIXTYOPS_BENCH_AP_CERT_SHA256
  # Keep the scheduled NTP lane's non-secret environment inputs available.
  reserved_ap_run=""
  redact_n=0
  seen_keys="|"
  declare -A ntp_access=()
  parse_access_source() {
    local access_file=$1 source_kind=$2 line key value
    while IFS= read -r line || [ -n "$line" ]; do
      line=${line%$'\r'}
      case $line in "#"* | "") continue ;; *:*) ;; *) echo "run-readonly-bench: REFUSED: an access source has an invalid line" >&2; return 2 ;; esac
      key=$(trim "${line%%:*}")
      value=$(trim "${line#*:}")
      case "$seen_keys" in *"|$key|"*) echo "run-readonly-bench: REFUSED: an access source has a duplicate key" >&2; return 2 ;; esac
      seen_keys="$seen_keys$key|"
      case $key in
        "Manager URL" | "Manager CA file" | "Manager username" | "Manager password")
          [ "$source_kind" = manager ] || [ "$source_kind" = legacy ] || { echo "run-readonly-bench: REFUSED: a key is in the wrong access source" >&2; return 2; }
          ;;
        "AP IP" | "TNS-100 IP" | "303L SM IP" | "303X SM IP" | "Shared device username" | "Shared device password" | "AP serial" | "AP certificate SHA256" | "AP owner reservation" | "303X SM serial" | "303X SM MAC" | "303X SM certificate SHA256")
          [ "$source_kind" = ap ] || [ "$source_kind" = legacy ] || { echo "run-readonly-bench: REFUSED: a key is in the wrong access source" >&2; return 2; }
          ;;
        "AP model" | "AP firmware" | "NTP server")
          [ "$source_kind" = ap ] || [ "$source_kind" = legacy ] || { echo "run-readonly-bench: REFUSED: a key is in the wrong access source" >&2; return 2; }
          ;;
        *) echo "run-readonly-bench: REFUSED: an access source has an unsupported key" >&2; return 2 ;;
      esac
      if [ -n "$value" ] && [ "${#value}" -lt 3 ]; then
        echo "run-readonly-bench: REFUSED: an access source value is too short" >&2
        return 2
      fi
      if [ "$mode" = rust-scheduled-ntp ]; then
        ntp_access[$key]=$value
        continue
      fi
      case $key in
        "Manager URL") export SIXTYOPS_TEST_URL="$value" ;;
        "Manager CA file") export SIXTYOPS_TEST_CA_FILE="$value" ;;
        "Manager username") export SIXTYOPS_TEST_USER="$value" ;;
        "Manager password") export SIXTYOPS_TEST_PASS="$value" ;;
        "AP IP") export SIXTYOPS_TEST_AP_IP="$value" SIXTYOPS_TEST_CONFIG_AP_IP="$value" SIXTYOPS_BENCH_AP_IP="$value" ;;
        "AP serial") export SIXTYOPS_BENCH_AP_SERIAL="$value" ;;
        "AP certificate SHA256") export SIXTYOPS_BENCH_AP_CERT_SHA256="$value" ;;
        "AP owner reservation") reserved_ap_run="$value" ;;
        "TNS-100 IP") export SIXTYOPS_TEST_SWITCH_IP="$value" ;;
        "303L SM IP") export SIXTYOPS_BENCH_SM_303L_IP="$value" ;;
        "303X SM IP") export SIXTYOPS_BENCH_SM_303X_IP="$value" ;;
        "Shared device username") export SIXTYOPS_BENCH_AP_USER="$value" ;;
        "Shared device password") export SIXTYOPS_BENCH_AP_PASS="$value" ;;
      esac
      if [ -n "$value" ]; then
        redact_n=$((redact_n + 1))
        export "SIXTYOPS_BENCH_REDACT_$redact_n=$value"
      fi
    done < "$access_file"
  }
  if [ "$legacy_mode" = 1 ]; then
    parse_access_source "$legacy_access_file" legacy || exit 2
  else
    [ -z "$manager_access_file" ] || parse_access_source "$manager_access_file" manager || exit 2
  fi
  if [ "$legacy_mode" = 0 ] && [ -n "$ap_access_file" ]; then
    parse_access_source "$ap_access_file" ap || exit 2
  fi

  # Also redact the Manager host name alone.
  url_host=${SIXTYOPS_TEST_URL:-}
  url_host=${url_host#*://}
  url_host=${url_host%%/*}
  if [ -n "$url_host" ] && [ "${#url_host}" -lt 3 ]; then
    echo "run-readonly-bench: REFUSED: the Manager host name is shorter than 3 characters" >&2
    exit 2
  fi
  export SIXTYOPS_BENCH_REDACT_HOST="$url_host"

  case $mode in
    rust-scheduled-ntp) required="" ;;
    local-switch) required="SIXTYOPS_TEST_SWITCH_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS" ;;
    firmware-stop) required="SIXTYOPS_TEST_URL SIXTYOPS_TEST_CA_FILE SIXTYOPS_TEST_USER SIXTYOPS_TEST_PASS SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS" ;;
    lab-update) required="SIXTYOPS_TEST_URL SIXTYOPS_TEST_CA_FILE SIXTYOPS_TEST_USER SIXTYOPS_TEST_PASS SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS SIXTYOPS_BENCH_DEV_HOST_ALIAS" ;;
    hardware-acceptance) required="SIXTYOPS_TEST_URL SIXTYOPS_TEST_CA_FILE SIXTYOPS_TEST_USER SIXTYOPS_TEST_PASS SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS SIXTYOPS_BENCH_DEV_HOST_ALIAS SIXTYOPS_BENCH_AP_SERIAL SIXTYOPS_BENCH_AP_CERT_SHA256" ;;
    rust-peer-poll) required="SIXTYOPS_TEST_URL SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS SIXTYOPS_BENCH_AP_SERIAL SIXTYOPS_BENCH_AP_CERT_SHA256" ;;
    integration) required="SIXTYOPS_TEST_URL SIXTYOPS_TEST_USER SIXTYOPS_TEST_PASS SIXTYOPS_TEST_AP_IP SIXTYOPS_TEST_SWITCH_IP" ;;
    *) required="SIXTYOPS_BENCH_AP_IP SIXTYOPS_BENCH_AP_USER SIXTYOPS_BENCH_AP_PASS" ;;
  esac
  missing=""
  for name in $required; do
    [ -n "${!name:-}" ] || missing="$missing $name"
  done
  if [ -n "$missing" ]; then
    echo "run-readonly-bench: REFUSED: required access fields are missing" >&2
    exit 2
  fi
  if [ "$mode" = hardware-acceptance ]; then
    [ "$reserved_ap_run" = "$SIXTYOPS_BENCH_AP_IP $SIXTYOPS_BENCH_AP_SERIAL $owner_reservation" ] \
      || refuse "the protected owner reservation does not match the selected AP and run"
    ap_access_dir=$(physical_dir "$(dirname "$ap_access_file")") || refuse "the AP access source is unavailable"
    export SIXTYOPS_BENCH_AP_ACCESS_FILE="$ap_access_dir/${ap_access_file##*/}"
  fi
  if [ "$mode" = rust-peer-poll ]; then
    export SIXTYOPS_BENCH_MANAGER_ACCESS_FILE="$manager_access_file"
    export SIXTYOPS_BENCH_AP_ACCESS_FILE="$ap_access_file"
  fi
  if [ "$mode" = lab-update ] && [ -z "${SIXTYOPS_BENCH_SM_303L_IP:-}" ] && [ -z "${SIXTYOPS_BENCH_SM_303X_IP:-}" ]; then
    echo "run-readonly-bench: REFUSED: lab-update requires at least one approved SM IP" >&2
    exit 2
  fi

  if [ "$need_manager" = 1 ] && { [ "${SIXTYOPS_TEST_URL%%://*}" != https ] || [ "$url_host" != "$ALLOWED_TEST_HOST" ]; }; then
    echo "run-readonly-bench: REFUSED: the Manager URL is not the authorized dev host" >&2
    exit 2
  fi

  if [ "$need_manager" = 1 ] && [ "$mode" != hardware-acceptance ]; then
    if ! "$python" "$bench_dir/manager_login.py" "$mode"; then
      echo "run-readonly-bench: REFUSED: stored bench login for Manager dev is rejected; the bench account must not change; see docs/dev-hardware-validation.md (Bench account)" >&2
      exit 2
    fi
  fi

  unset_args=()
  for name in $WRITE_LANE_VARS; do
    unset_args+=(-u "$name")
  done

  case $mode in
    integration)
      deselect_args=()
      for node in "${DESELECT[@]}"; do
        deselect_args+=(--deselect "$node")
      done
      echo "== lane: integration (read-only allowlist)"
      env "${unset_args[@]}" "$python" -m pytest \
        -p no:cacheprovider -o addopts= \
        -m "$PYTEST_MARKER" --timeout=900 \
        -rfEs --tb=short --show-capture=no \
        "${deselect_args[@]}" "${READONLY_TESTS[@]}" 2>&1 \
        | "$python" "$bench_dir/redact.py"
      redacted_status "${PIPESTATUS[@]}"
      status=$?
      ;;
    local-switch)
      env "${unset_args[@]}" "$python" "$bench_dir/readonly_switch.py" --repo "$code_dir" 2>/dev/null
      status=$?
      ;;
    firmware-stop)
      env "${unset_args[@]}" "$python" "$bench_dir/readonly_stop.py" --repo "$code_dir" --checkout "$repo" --stop-id "$stop_id" 2>/dev/null
      status=$?
      ;;
    hardware-acceptance)
      if ! validate_dev_hardware_host "$SIXTYOPS_BENCH_DEV_HOST_ALIAS" \
        || ! acquire_dev_hardware_lock "$SIXTYOPS_BENCH_DEV_HOST_ALIAS"; then
        echo "hardware-acceptance: FAIL: dev lock is unavailable"
        status=1
      else
        trap 'release_dev_hardware_lock 75' EXIT
        (
          cd "$code_dir" || exit 2
          export ACCEPTANCE_DEV_HARDWARE=1
          export SIXTYOPS_BENCH_OWNER_RESERVATION="$owner_reservation"
          # Bash can close coprocess pipe duplicates above fd 2 at exec.
          # Pass the lock on stdin and stdout until Python can copy the pipes.
          env "${unset_args[@]}" -u PYTEST_ADDOPTS -u PYTEST_PLUGINS -u ACCEPTANCE_TARGET \
            PYTEST_DISABLE_PLUGIN_AUTOLOAD=1 "$python" -I -c '
import os
import sys

os.environ["SIXTYOPS_BENCH_LOCK_READ_FD"] = str(os.dup(0))
os.environ["SIXTYOPS_BENCH_LOCK_WRITE_FD"] = str(os.dup(1))
os.dup2(2, 1)
with open(os.devnull, "rb") as empty_input:
    os.dup2(empty_input.fileno(), 0)

import pytest

sys.path.insert(0, os.getcwd())
raise SystemExit(pytest.main(sys.argv[1:]))
' \
            -c pyproject.toml --confcutdir "$code_dir" -p pytest_timeout -p no:cacheprovider \
            -q -s acceptance/hardware/test_live.py \
            <&"$dev_lock_helper_read_fd" >&"$dev_lock_helper_write_fd" \
            {dev_lock_helper_read_fd}<&- {dev_lock_helper_write_fd}>&-
        ) 2>&1 | "$python" -I "$bench_dir/redact.py" {dev_lock_helper_read_fd}<&- {dev_lock_helper_write_fd}>&-
        redacted_status "${PIPESTATUS[@]}"
        status=$?
      fi
      ;;
    lab-update)
      if ! validate_dev_hardware_host "$SIXTYOPS_BENCH_DEV_HOST_ALIAS"; then
        echo "lab-update: FAIL: SSH alias does not reach the authorized dev host"
        status=1
      elif ! acquire_dev_hardware_lock "$SIXTYOPS_BENCH_DEV_HOST_ALIAS"; then
        echo "lab-update: FAIL: shared dev hardware lock is held or unavailable"
        status=1
      else
        lab_job_unresolved=1
        job_unresolved_reported=0
        trap 'if [ "$lab_job_unresolved" = 1 ]; then if [ "$job_unresolved_reported" = 0 ]; then echo "lab-update: FAIL: job still running; closing the SSH lock session"; fi; fi; release_dev_hardware_lock "${status:-75}" >/dev/null 2>&1 || true' EXIT
        echo "== lane: lab-update (operator-approved lab AP write)"
        env "${unset_args[@]}" "$python" "$bench_dir/lab_update.py" --repo "$code_dir" --firmware-file "$firmware_file" --bank-mode "$bank_mode" --target "$target" --lock-stdio \
          2>&1 <&"$dev_lock_helper_read_fd" >&"$dev_lock_helper_write_fd" \
          {dev_lock_helper_read_fd}<&- {dev_lock_helper_write_fd}>&- \
          | "$python" "$bench_dir/redact.py" {dev_lock_helper_read_fd}<&- {dev_lock_helper_write_fd}>&-
        update_statuses=("${PIPESTATUS[@]}")
        status=${update_statuses[0]}
        if [ "$status" = 75 ]; then
          job_unresolved_reported=1
        elif [ "$status" = 0 ] || [ "$status" = 1 ]; then
          lab_job_unresolved=0
        else
          echo "lab-update: FAIL: job still running; closing the SSH lock session"
          job_unresolved_reported=1
          status=75
        fi
        if [ "$status" = 0 ]; then
          env "${unset_args[@]}" "$python" "$bench_dir/readonly_poll.py" --repo "$code_dir" 2>&1 \
            | "$python" "$bench_dir/redact.py"
          redacted_status "${PIPESTATUS[@]}"
          status=$?
        fi
        if [ "$lab_job_unresolved" = 0 ]; then
          if release_dev_hardware_lock; then
            trap - EXIT
          else
            echo "lab-update: FAIL: shared dev hardware lock did not release"
            status=1
          fi
        fi
        redacted_status "$status" "${update_statuses[1]}"
        status=$?
      fi
      ;;
    local-poll)
      echo "== lane: local-poll (checked-out commit, read-only)"
      env "${unset_args[@]}" "$python" "$bench_dir/readonly_poll.py" --repo "$code_dir" 2>&1 \
        | "$python" "$bench_dir/redact.py"
      redacted_status "${PIPESTATUS[@]}"
      status=$?
      ;;
    rust-peer-poll)
      command=("$rust_binary" __rust-peer-poll)
      [ "$dry_run" = 0 ] || command+=(--dry-run)
      env "${unset_args[@]}" \
        SIXTYOPS_BENCH_MANAGER_ACCESS_FILE="$manager_access_file" \
        SIXTYOPS_BENCH_AP_ACCESS_FILE="$ap_access_file" \
        SIXTYOPS_RUST_PEER_POLL_BENCH=1 \
        "${command[@]}" 2>&1 | "$python" "$bench_dir/redact.py"
      redacted_status "${PIPESTATUS[@]}"
      status=$?
      ;;
    rust-scheduled-ntp)
      {
        for key in "${!ntp_access[@]}"; do
          printf '%s\0%s\0' "$key" "${ntp_access[$key]}"
        done
      } | "$python" -IB "$bench_dir/scheduled_ntp.py" run "$rust_binary" "$head_sha" "$dry_run" "${ap_access_file:+supplied}"
      status=$?
      ;;
    session-proof)
      echo "== lane: session-proof (checked-out commit, $duration_min min)"
      env "${unset_args[@]}" "$python" "$bench_dir/session_proof.py" \
        --repo "$code_dir" --duration-min "$duration_min" 2>&1 \
        | "$python" "$bench_dir/redact.py"
      redacted_status "${PIPESTATUS[@]}"
      status=$?
      ;;
  esac
  if [ "$mode" != local-switch ]; then
    echo "== lane result: $mode exit=$status"
  fi
  exit "$status"
) 2>&1 | tee "$log_file"
run_statuses=("${PIPESTATUS[@]}")
run_status=${run_statuses[0]}
if [ "${run_statuses[1]}" -ne 0 ]; then
  echo "run-readonly-bench: FAIL: log writer failed (exit ${run_statuses[1]})" >&2
  if [ "$run_status" -eq 0 ]; then
    run_status=${run_statuses[1]}
  fi
fi
set -e

# The switch reader emits only fixed fields. Keep its summary private.
if [ "$mode" = local-switch ] || [ "$mode" = firmware-stop ]; then
  {
    echo "commit: $head_sha"
    cat "$log_file"
    if [ "$run_status" = 0 ]; then
      echo "overall: PASS"
    else
      echo "overall: FAIL"
    fi
  } > "$summary_file"
  exit "$run_status"
fi

# 5. Summary. The log is already redacted.
pytest_line=$(grep -E '^=+ .*(passed|failed|error|skipped|no tests ran|deselected).* =+$' "$log_file" | tail -n 1 || true)
{
  echo "run_id: $run_id"
  echo "utc_finished: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
  echo "commit: $head_sha"
  echo "working_tree: clean"
  echo "mode: $mode"
  if [ "$mode" = integration ]; then
    echo "integration_files: ${READONLY_TESTS[*]}"
    echo "deselected: ${DESELECT[*]}"
    echo "integration_result: ${pytest_line:-none}"
  fi
  if [ "$dry_run" = 1 ]; then
    if [ "$run_status" = 0 ]; then
      echo "input_validation: PASS"
    else
      echo "input_validation: FAIL (exit $run_status)"
    fi
  else
    grep -E '^== lane result: ' "$log_file" || true
    grep -E '^(local-poll|rust-peer-poll|session-proof): ' "$log_file" || true
    if [ "$mode" = rust-scheduled-ntp ]; then
      grep -E '^(SHA |Target |Job |State |ap_pending -> held |Outbound config write requests |NTP before |NTP after )' "$log_file" || true
    fi
    if [ "$run_status" = 0 ]; then
      echo "overall: PASS"
    else
      echo "overall: FAIL (exit $run_status)"
    fi
  fi
  echo "log: $log_file"
} > "$summary_file"

echo
cat "$summary_file"
echo "summary: $summary_file"
exit "$run_status"
