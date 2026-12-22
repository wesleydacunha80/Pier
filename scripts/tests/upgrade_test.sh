#!/usr/bin/env bash
# Tests for scripts/lib-upgrade.sh. Runs without root: Docker, systemd and
# runuser are stubs. Usage: bash scripts/tests/upgrade_test.sh
# Also run by `cargo test` (crates/pier-core/src/api/system.rs).
set -euo pipefail

DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
FAILS=0
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

check() { # name, expected, actual
    if [[ "$2" == "$3" ]]; then
        echo "ok   $1"
    else
        echo "FAIL $1"
        echo "     expected: $2"
        echo "     actual:   $3"
        FAILS=$((FAILS + 1))
    fi
}
info() { echo "INFO $*" >>"$TMP/log"; }
warn() { echo "WARN $*" >>"$TMP/log"; }
# shellcheck source=../lib-upgrade.sh
source "${DIR}/../lib-upgrade.sh"

for script in install.sh bootstrap.sh pier-update.sh lib-upgrade.sh; do
    check "syntax: ${script}" ok "$(bash -n "${DIR}/../${script}" 2>&1 && echo ok)"
done

mkdir -p "$TMP/bin" "$TMP/proc/42"
cat >"$TMP/bin/docker" <<'STUB'
#!/usr/bin/env bash
case "$3" in
    *LiveRestoreEnabled*) cat "$FAKE/live" ;;
    *Swarm*) cat "$FAKE/swarm" ;;
esac
STUB
cat >"$TMP/bin/dockerd" <<'STUB'
#!/usr/bin/env bash
echo "dockerd $*" >>"$FAKE/calls"
[[ ! -e "$FAKE/invalid" ]]
STUB
cat >"$TMP/bin/systemctl" <<'STUB'
#!/usr/bin/env bash
[[ "$1" != show ]] || { echo 42; exit 0; }
echo "systemctl $*" >>"$FAKE/calls"
[[ ! -e "$FAKE/reload-fails" ]] || exit 1
[[ -e "$FAKE/reload-ignored" ]] || echo true >"$FAKE/live"
STUB
cat >"$TMP/bin/runuser" <<'STUB'
#!/usr/bin/env bash
shift 3
exec "$@"
STUB
chmod +x "$TMP"/bin/*
export FAKE="$TMP/fake" PATH="$TMP/bin:$PATH" PIER_POLL=0.1 PIER_PROC="$TMP/proc"
export PIER_DOCKER_CONF="$TMP/etc/daemon.json" PIER_LIVE_RESTORE_MARKER="$TMP/etc/marker"

setup() { # [content of daemon.json]
    rm -rf "$FAKE" "$TMP/etc"
    mkdir -p "$FAKE" "$TMP/etc"
    : >"$TMP/log"
    : >"$FAKE/calls"
    echo false >"$FAKE/live"
    echo inactive >"$FAKE/swarm"
    printf '/usr/bin/dockerd\0-H\0fd://\0' >"$TMP/proc/42/cmdline"
    if (($#)); then printf '%s' "$1" >"$PIER_DOCKER_CONF"; fi
}
conf() { if [[ -e "$PIER_DOCKER_CONF" ]]; then tr -d ' \n' <"$PIER_DOCKER_CONF"; else echo none; fi; }
reloads() { grep -c '^systemctl reload docker$' "$FAKE/calls" || true; }
warned() { grep -c '^WARN' "$TMP/log" || true; }

setup
ensure_live_restore
check "no file: created" '{"live-restore":true}' "$(conf)"
check "no file: reloaded once" 1 "$(reloads)"
check "no file: nothing but a reload" 0 "$(grep -c restart "$FAKE/calls" || true)"
ensure_live_restore
check "second run does nothing" 1 "$(reloads)"

setup '{"log-driver": "local", "dns": ["1.1.1.1"]}'
chmod 600 "$PIER_DOCKER_CONF"
ensure_live_restore
check "other keys kept" '{"log-driver":"local","dns":["1.1.1.1"],"live-restore":true}' "$(conf)"
check "mode kept" 600 "$(stat -c %a "$PIER_DOCKER_CONF")"

setup '{"dns": ["1.1.1.1"]}'
mv "$PIER_DOCKER_CONF" "$TMP/etc/real.json"
ln -s real.json "$PIER_DOCKER_CONF"
ensure_live_restore
check "symlink kept" real.json "$(readlink "$PIER_DOCKER_CONF")"
check "symlink target edited" '{"dns":["1.1.1.1"],"live-restore":true}' "$(conf)"

unchanged() { # name, content, expected warnings
    check "$1: file unchanged" "$(tr -d ' \n' <<<"$2")" "$(conf)"
    check "$1: warnings" "$3" "$(warned)"
    check "$1: no leftovers" 1 "$(find "$TMP/etc" -type f | wc -l | tr -d ' ')"
}
for bad in '{"dns": [' '["dns"]'; do
    setup "$bad"
    ensure_live_restore
    unchanged "broken file ${bad}" "$bad" 1
    check "broken file ${bad}: not reloaded" 0 "$(reloads)"
done
OLD='{"dns": ["1.1.1.1"]}'
setup "$OLD"
touch "$FAKE/invalid"
ensure_live_restore
unchanged "validation fails" "$OLD" 1
check "validation fails: not reloaded" 0 "$(reloads)"
for how in reload-fails reload-ignored; do
    setup "$OLD"
    touch "$FAKE/$how"
    ensure_live_restore
    unchanged "$how" "$OLD" 1
done
setup
touch "$FAKE/reload-fails"
ensure_live_restore
check "reload fails without a file: removed again" none "$(conf)"
setup "$OLD"
echo active >"$FAKE/swarm"
ensure_live_restore
unchanged "swarm" "$OLD" 1
setup "$OLD"
printf '/usr/bin/dockerd\0--live-restore=false\0' >"$TMP/proc/42/cmdline"
ensure_live_restore
unchanged "set on the command line" "$OLD" 1
setup '{"live-restore": false}'
ensure_live_restore
unchanged "turned off by the operator" '{"live-restore": false}' 0

setup
PIER_SKIP_LIVE_RESTORE=1 ensure_live_restore
ensure_live_restore
check "opt-out is remembered" none "$(conf)"
PIER_SKIP_LIVE_RESTORE=0 ensure_live_restore
check "opt-out is undone" '{"live-restore":true}' "$(conf)"

# -- Deployments --------------------------------------------------------------
setup
DB="$TMP/etc/pier.db"
sql() {
    python3 - "$DB" "$1" <<'PY'
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
db.executescript(sys.argv[2])
PY
}
waits() { PIER_DEPLOY_WAIT="${1:-0}" wait_for_deploys "$DB" && echo go || echo stop; }
check "no database" go "$(waits)"
sql "CREATE TABLE services (status TEXT, updated_at TEXT);
     INSERT INTO services VALUES ('running', datetime('now'));
     INSERT INTO services VALUES ('deploying', datetime('now', '-3 hours'));"
check "nothing being deployed" go "$(waits)"
check "nothing being deployed: checked" 0 "$(warned)"
sql "INSERT INTO services VALUES ('deploying', datetime('now'))"
check "deployment running" stop "$(waits)"
check "deployment ignored on request" go "$(PIER_IGNORE_DEPLOYS=1 waits)"
(sleep 1; sql "UPDATE services SET status = 'running'") &
check "waits for the deployment" go "$(waits 30)"
wait
echo "not a database, and long enough to be read as one" >"$DB"
: >"$TMP/log"
check "unreadable database does not block" go "$(waits)"
check "unreadable database: warned" 1 "$(warned)"

echo
if ((FAILS)); then
    echo "${FAILS} failed"
    exit 1
fi
echo "all passed"
