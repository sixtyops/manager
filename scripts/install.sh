#!/bin/bash
# Remote installer for SixtyOps Manager
# Usage: curl -sSL https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
#    or: wget -qO- https://raw.githubusercontent.com/sixtyops/manager/main/scripts/install.sh | sudo bash
#
# SIXTYOPS_GH_TOKEN is optional for the installer fetch.

set -euo pipefail

INSTALL_DIR="${SIXTYOPS_INSTALL_DIR:-/opt/sixtyops}"
BRANCH="${SIXTYOPS_BRANCH:-main}"
COMPOSE="docker compose -f docker-compose.yml"

if [[ ! "$INSTALL_DIR" =~ ^/[A-Za-z0-9._/-]+$ ]]; then
    echo "Error: SIXTYOPS_INSTALL_DIR must be an absolute path without special characters." >&2
    exit 1
fi
# ProtectHome hides both the configured path and any symlink target under these directories.
check_service_path() {
    case "$1/" in
        /home/*|/root/*|/run/user/*)
            echo "Error: SIXTYOPS_INSTALL_DIR must be outside /home, /root and /run/user (ProtectHome)." >&2
            exit 1
            ;;
    esac
}
configured_path=$(realpath -ms "$INSTALL_DIR")
resolved_path=$(realpath -m "$INSTALL_DIR")
check_service_path "$configured_path"
check_service_path "$resolved_path"

if [[ ! "$BRANCH" =~ ^[A-Za-z0-9._/-]+$ ]]; then
    echo "Error: SIXTYOPS_BRANCH contains invalid characters." >&2
    exit 1
fi

echo "=========================================="
echo "  SixtyOps Manager - Installer"
echo "=========================================="
echo

# Check for root/sudo
if [ "$EUID" -ne 0 ]; then
    echo "Please run as root or with sudo"
    exit 1
fi

# Resolve the repository URL without embedding credentials in command lines or .git/config.
REPO_URL="${SIXTYOPS_REPO_URL:-https://github.com/sixtyops/manager.git}"
ASKPASS_SCRIPT=""
cleanup() {
    if [ -n "$ASKPASS_SCRIPT" ] && [ -e "$ASKPASS_SCRIPT" ]; then
        rm -f "$ASKPASS_SCRIPT"
    fi
}
trap cleanup EXIT

if [ -z "${SIXTYOPS_REPO_URL:-}" ] && [ -n "${SIXTYOPS_GH_TOKEN:-}" ]; then
    OLD_UMASK="$(umask)"
    umask 077
    ASKPASS_SCRIPT="$(mktemp)"
    cat > "$ASKPASS_SCRIPT" << 'ASKPASS'
#!/bin/sh
case "$1" in
    *Username*) printf '%s\n' "oauth2" ;;
    *Password*) printf '%s\n' "${SIXTYOPS_GH_TOKEN:-}" ;;
    *) printf '\n' ;;
esac
ASKPASS
    chmod 700 "$ASKPASS_SCRIPT"
    umask "$OLD_UMASK"
    export GIT_ASKPASS="$ASKPASS_SCRIPT"
    export GIT_TERMINAL_PROMPT=0
fi

# Check for docker
if ! command -v docker &> /dev/null; then
    echo "Docker not found. Installing..."
    curl -fsSL https://get.docker.com | sh
    systemctl enable docker
    systemctl start docker
    echo "Docker installed."
fi

# Check for docker compose
if ! docker compose version &> /dev/null; then
    echo "Error: Docker Compose plugin not found"
    echo "Try: apt install docker-compose-plugin"
    exit 1
fi

# Check for git
if ! command -v git &> /dev/null; then
    echo "Installing git..."
    apt-get update && apt-get install -y git
fi

# Clone or update repo
if [ -d "$INSTALL_DIR" ]; then
    echo "Updating existing installation..."
    git config --global --add safe.directory "$INSTALL_DIR" 2>/dev/null || true
    cd "$INSTALL_DIR"
    # Refresh remote URL so token rotation works without reinstall.
    git -c safe.directory="$INSTALL_DIR" remote set-url origin "$REPO_URL"
    git -c safe.directory="$INSTALL_DIR" fetch origin
    git -c safe.directory="$INSTALL_DIR" reset --hard "origin/$BRANCH"
else
    echo "Cloning repository..."
    git clone --quiet --branch "$BRANCH" "$REPO_URL" "$INSTALL_DIR"
    cd "$INSTALL_DIR"
fi

# Create the persistent Rust Manager directories. The service runs as UID 10001.
mkdir -p data keys
chown 10001:10001 data keys
chmod 700 data keys

# Restore the configured remote URL after the installer fetch.
CLEAN_REPO_URL="${SIXTYOPS_REPO_URL:-https://github.com/sixtyops/manager.git}"
git -c safe.directory="$INSTALL_DIR" remote set-url origin "$CLEAN_REPO_URL"
unset GIT_ASKPASS GIT_TERMINAL_PROMPT
cleanup

# Build and start
echo "Building and starting services..."
$COMPOSE up -d --build

# Wait for services to be healthy
echo "Waiting for services to start..."
HEALTHY=false
for i in $(seq 1 30); do
    if curl --fail --silent --show-error -o /dev/null http://127.0.0.1:8000/healthz 2>/dev/null; then
        HEALTHY=true
        break
    fi
    sleep 2
done

if [ "$HEALTHY" != "true" ]; then
    echo
    echo "WARNING: Services may not have started correctly."
    echo "Check container status with: cd $INSTALL_DIR && $COMPOSE ps"
    echo "Check logs with: cd $INSTALL_DIR && $COMPOSE logs"
    echo
fi

# Create systemd service for auto-start when systemd is available
if command -v systemctl &> /dev/null && [ -d /run/systemd/system ]; then
    cat > /etc/systemd/system/sixtyops.service << EOF
[Unit]
Description=SixtyOps Manager
Requires=docker.service
After=docker.service

[Service]
Type=oneshot
RemainAfterExit=yes
NoNewPrivileges=true
PrivateTmp=true
ProtectHome=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
RestrictSUIDSGID=true
LockPersonality=true
WorkingDirectory=$INSTALL_DIR
ExecStart=/usr/bin/docker compose -f docker-compose.yml up -d
ExecStop=/usr/bin/docker compose -f docker-compose.yml down

[Install]
WantedBy=multi-user.target
EOF

    systemctl daemon-reload
    systemctl enable sixtyops.service
else
    echo "Systemd not detected; skipping sixtyops.service creation."
fi

echo
echo "=========================================="
echo "  Installation complete!"
echo "=========================================="
echo
echo "Installed to: $INSTALL_DIR"
echo
echo "Local access: http://127.0.0.1:8000"
echo "For remote access, use an HTTPS reverse proxy on this host and set MANAGER_PUBLIC_ORIGIN."
echo
echo "On first run, create the first admin account in Manager."
echo
echo "Commands:"
echo "  cd $INSTALL_DIR && $COMPOSE logs -f    # View logs"
echo "  cd $INSTALL_DIR && $COMPOSE restart    # Restart"
echo "  systemctl status sixtyops                     # Service status"
echo
