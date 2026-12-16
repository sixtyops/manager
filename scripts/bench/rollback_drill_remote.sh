#!/usr/bin/env bash
# Dev host steps for the Manager 2.0 rollback drill. rollback_drill.py pipes
# this file over SSH. Each step prints key=value lines. Run only under the
# shared bench lock, except for "check".
set -euo pipefail
D=/opt/docker/compose/sixtyops-manager-v2
W=/opt/docker/compose/rollback-drill
SVC=sixtyops-manager-v2
DRILL_A=sixtyops-manager-v2:rollback-drill-a
DRILL_B=sixtyops-manager-v2:rollback-drill-b
HEALTHZ=http://100.126.15.40:8000/healthz
cd "$D"
IMG=$(docker compose config --images | grep -v nginx)

db_level() {
  sudo -n python3 -c "import sqlite3,sys;c=sqlite3.connect('file:'+sys.argv[1]+'?mode=ro',uri=True);print('level=%s devices=%s'%(c.execute('select max(version) from _sqlx_migrations').fetchone()[0],c.execute('select count(*) from devices').fetchone()[0]))" "$1"
}
state() {
  echo "image=$(docker inspect $SVC --format '{{.Image}}')"
  echo "health=$(docker inspect $SVC --format '{{.State.Health.Status}}')"
  echo "healthz=$(curl -s -m5 $HEALTHZ | tr -d ' \n')"
}
wait_healthy() {
  for _ in $(seq 1 60); do
    [ "$(docker inspect $SVC --format '{{.State.Health.Status}}' 2>/dev/null)" = healthy ] && return 0
    sleep 3
  done
  return 1
}
src_level() { ls src/rust/migrations | sed -n 's/^0*\([0-9][0-9]*\)_.*\.sql$/\1/p' | sort -n | tail -1; }
keys_sum() { sudo -n sh -c "cd '$1' && find keys -type f -exec sha256sum {} + | sort | sha256sum | cut -c1-16"; }

case $1 in
check)
  state
  db_level db/manager.db
  echo "keys=$(keys_sum "$D")"
  echo "src_level=$(src_level)"
  echo "free_gb=$(df -BG --output=avail "$D" | tail -1 | tr -dc 0-9)"
  ;;
build)
  n=$(( $(src_level) + 1 ))
  rm -rf "$W/build"
  mkdir -p "$W/build"
  cp -a Dockerfile src "$W/build/"
  printf -- '-- Rollback drill only. Never commit.\nCREATE TABLE rollback_drill_marker (id INTEGER PRIMARY KEY);\n' \
    > "$W/build/src/rust/migrations/$(printf %04d $n)_rollback_drill.sql"
  docker build -q -t $DRILL_B "$W/build" >/dev/null
  echo "b_image=$(docker image inspect $DRILL_B --format '{{.Id}}')"
  ;;
backup)
  bk=$2
  docker tag "$(docker inspect $SVC --format '{{.Image}}')" $DRILL_A
  docker compose stop $SVC >/dev/null
  db_level db/manager.db
  echo "keys=$(keys_sum "$D")"
  sudo -n tar -C "$D" --numeric-owner -czpf "$bk" db keys
  t=$(mktemp -d)
  sudo -n tar -C "$t" -xzpf "$bk"
  echo "backup_$(db_level "$t/db/manager.db" | tr ' ' '\n' | head -1)"
  echo "backup_keys=$(keys_sum "$t")"
  sudo -n rm -rf "$t"
  ;;
upgrade)
  docker tag $DRILL_B "$IMG"
  docker compose up -d --no-build --force-recreate $SVC >/dev/null
  wait_healthy || true
  state
  db_level db/manager.db
  ;;
restore)
  # Idempotent: keep whatever data is live, then restore the backup and image A.
  bk=$2
  docker compose stop $SVC >/dev/null
  aside="$W/data-$(date -u +%Y%m%dT%H%M%SZ)"
  sudo -n mkdir -p "$aside"
  for d in db keys; do [ ! -e "$d" ] || sudo -n mv "$d" "$aside/"; done
  sudo -n tar -C "$D" -xzpf "$bk"
  docker tag $DRILL_A "$IMG"
  docker compose up -d --no-build --force-recreate $SVC >/dev/null
  wait_healthy || true
  state
  db_level db/manager.db
  echo "keys=$(keys_sum "$D")"
  ;;
start)
  # The service stopped before B ran, so the live data is still A's.
  docker tag $DRILL_A "$IMG"
  docker compose up -d --no-build --force-recreate $SVC >/dev/null
  wait_healthy || true
  state
  db_level db/manager.db
  echo "keys=$(keys_sum "$D")"
  ;;
cleanup)
  sudo -n rm -rf "$W" "$2"
  docker image rm $DRILL_A $DRILL_B >/dev/null 2>&1 || true
  echo "cleaned=1"
  ;;
*)
  echo "unknown step $1" >&2
  exit 2
  ;;
esac
