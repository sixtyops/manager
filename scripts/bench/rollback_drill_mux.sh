# Lock holder session for rollback_drill.py. It runs under
# `flock -n -E 75 /var/lock/sixtyops-dev-hardware.lock`, so the lock covers
# acceptance_lock.py and every step. Input lines:
#   H <json>    forward to acceptance_lock.py, print its reply
#   S <step...> run rollback_drill_remote.sh, print its output, then END <rc>
# @STEPS@ and @LOCK@ are base64 placeholders filled by rollback_drill.py.
trap '' PIPE
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
printf %s @STEPS@ | base64 -d >"$d/steps.sh"
coproc H { python3 -c 'import base64;exec(base64.b64decode("@LOCK@"))'; }
hpid=$H_PID
hin=${H[1]}
hout=${H[0]}
if ! IFS= read -r -t 15 first <&"$hout"; then
  wait "$hpid"
  exit 1  # pending record or broken holder; never 75
fi
echo "$first"
while read -r kind rest; do
  case $kind in
  H)
    printf '%s\n' "$rest" >&"$hin"
    IFS= read -r -t 5 reply <&"$hout" || reply=
    echo "$reply"
    ;;
  S)
    # shellcheck disable=SC2086 # step and its arguments
    bash "$d/steps.sh" $rest </dev/null 2>/dev/null
    echo "END $?"
    ;;
  esac
done
# Input closed. The holder exits unless a recovery record is pending; then it
# keeps the lock until the record is resolved.
exec {hin}>&-
wait "$hpid"
