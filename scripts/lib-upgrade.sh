# shellcheck shell=bash
# ============================================================================
# Steps that keep the sites up while Pier or Docker is updated. Sourced by
# install.sh. Expects info() and warn(); safe under `set -euo pipefail`.
#
#   wait_for_deploys DB    wait until no service is being deployed
#   ensure_live_restore    containers keep running while Docker restarts
#
# Tests: scripts/tests/upgrade_test.sh
# ============================================================================

# Must match DEPLOYS_SQL in crates/pier-core/src/api/system.rs.
DEPLOYS_SQL="SELECT COUNT(*) FROM services WHERE status = 'deploying' AND updated_at > datetime('now', '-2 hours')"

# Prints how many services are being deployed; fails when it cannot tell.
# Reads as the pier user, so no root-owned file can appear next to the database.
running_deploys() { # database
    if command -v python3 &>/dev/null; then
        runuser -u pier -- python3 -I - "$1" "$DEPLOYS_SQL" 2>/dev/null <<'PY'
import pathlib, sqlite3, sys
db = sqlite3.connect(pathlib.Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True, timeout=5)
print(db.execute(sys.argv[2]).fetchone()[0])
PY
    elif command -v sqlite3 &>/dev/null; then
        runuser -u pier -- sqlite3 -readonly "$1" "$DEPLOYS_SQL" 2>/dev/null
    else
        return 1
    fi
}

# Stopping pier kills a running deploy. Waits up to PIER_DEPLOY_WAIT seconds
# (600) and fails if one is still running then. PIER_IGNORE_DEPLOYS=1 skips it.
wait_for_deploys() { # database
    local limit="${PIER_DEPLOY_WAIT:-600}" count announced=false deadline
    [[ "${PIER_IGNORE_DEPLOYS:-0}" == "1" || ! -f "$1" ]] && return 0
    [[ "$limit" =~ ^[0-9]+$ ]] || limit=600
    deadline=$((SECONDS + limit))
    while :; do
        count=$(running_deploys "$1") || count=""
        if [[ ! "$count" =~ ^[0-9]+$ ]]; then
            # Not a reason to leave the server without updates.
            warn "Could not check for running deployments, continuing"
            return 0
        fi
        [[ "$count" == "0" ]] && return 0
        if ((SECONDS >= deadline)); then
            warn "${count} deployment(s) still running after ${limit} s"
            return 1
        fi
        if [[ "$announced" == false ]]; then
            info "Waiting for ${count} running deployment(s) to finish (at most ${limit} s)..."
            announced=true
        fi
        sleep "${PIER_POLL:-5}"
    done
}

# Writes daemon.json $1 with live-restore turned on to $2, other keys kept.
# Returns 3 when the file turns it off explicitly, 1 when it cannot be edited.
merge_live_restore() { # source, destination
    if [[ ! -e "$1" ]] || ! grep -q '[^[:space:]]' "$1"; then
        printf '{\n  "live-restore": true\n}\n' >"$2"
    elif command -v python3 &>/dev/null; then
        python3 -I - "$1" "$2" 2>/dev/null <<'PY'
import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    conf = json.load(f)
if not isinstance(conf, dict):
    sys.exit(1)
if conf.get("live-restore") is False:
    sys.exit(3)
conf["live-restore"] = True
with open(sys.argv[2], "w", encoding="utf-8") as f:
    json.dump(conf, f, indent=2, ensure_ascii=False)
    f.write("\n")
PY
    elif command -v jq &>/dev/null; then
        jq -e 'type == "object"' "$1" >/dev/null 2>&1 || return 1
        jq -e '."live-restore" == false' "$1" >/dev/null 2>&1 && return 3
        jq '. + {"live-restore": true}' "$1" >"$2" 2>/dev/null
    else
        return 1
    fi
}

live_restore_on() {
    [[ "$(docker info -f '{{.LiveRestoreEnabled}}' 2>/dev/null)" == "true" ]]
}

# Turns on Docker's live-restore with a reload, never a restart. Whatever goes
# wrong, daemon.json ends up as it was and only a warning is printed.
#
# PIER_SKIP_LIVE_RESTORE=1 leaves Docker's configuration alone. The choice is
# kept in a marker, because updates from the panel run without the variable;
# =0 undoes it.
ensure_live_restore() {
    local conf="${PIER_DOCKER_CONF:-/etc/docker/daemon.json}"
    local marker="${PIER_LIVE_RESTORE_MARKER:-/etc/pier/live-restore.disabled}"
    local pid cmdline tmp backup="" rc=0
    case "${PIER_SKIP_LIVE_RESTORE-unset}" in
        unset) ;;
        1)
            mkdir -p "$(dirname "$marker")"
            echo "Pier: Docker's live-restore is not turned on. Delete this file to change that." >"$marker"
            ;;
        *) rm -f "$marker" ;;
    esac
    [[ -e "$marker" ]] && return 0
    live_restore_on && return 0

    # With swarm mode Docker refuses to start when live-restore is on.
    if [[ "$(docker info -f '{{.Swarm.LocalNodeState}}' 2>/dev/null)" != "inactive" ]]; then
        warn "live-restore not turned on: Docker runs in swarm mode"
        return 0
    fi
    # Docker also refuses to start when an option is set both on its command
    # line and in the file, and another --config-file makes ours pointless.
    pid=$(systemctl show -p MainPID --value docker 2>/dev/null) || pid=""
    cmdline=$(tr '\0' ' ' 2>/dev/null <"${PIER_PROC:-/proc}/${pid:-none}/cmdline") || cmdline=""
    if [[ "$cmdline" != *dockerd* || "$cmdline" == *live-restore* || "$cmdline" == *config-file* ]] \
            || ! command -v dockerd &>/dev/null; then
        warn "live-restore not turned on: Docker is not set up through ${conf}"
        return 0
    fi

    # Keep a symlink a symlink.
    [[ -L "$conf" ]] && conf=$(readlink -f "$conf")
    mkdir -p "$(dirname "$conf")"
    tmp=$(mktemp "${conf}.XXXXXX") || return 0
    merge_live_restore "$conf" "$tmp" || rc=$?
    if ((rc == 3)); then
        info "live-restore is turned off in ${conf}, leaving it so"
        rm -f "$tmp"
        return 0
    fi
    if ((rc)) || ! dockerd --validate --config-file "$tmp" >/dev/null 2>&1; then
        warn "live-restore not turned on: could not edit ${conf} safely, it was left as is"
        rm -f "$tmp"
        return 0
    fi

    if [[ -e "$conf" ]]; then
        backup="${conf}.pier-bak"
        if ! cp -p "$conf" "$backup"; then
            warn "live-restore not turned on: could not back up ${conf}"
            rm -f "$tmp"
            return 0
        fi
        chmod --reference="$conf" "$tmp"
        chown --reference="$conf" "$tmp"
    else
        chmod 644 "$tmp"
    fi
    if ! mv -f "$tmp" "$conf"; then
        warn "live-restore not turned on: could not replace ${conf}"
        rm -f "$tmp"
        return 0
    fi

    if systemctl reload docker; then
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            if live_restore_on; then
                info "Turned on Docker's live-restore: containers keep running while Docker restarts"
                return 0
            fi
            sleep "${PIER_POLL:-1}"
        done
    fi
    if [[ -n "$backup" ]]; then
        mv -f "$backup" "$conf"
    else
        rm -f "$conf"
    fi
    warn "Docker did not accept live-restore, ${conf} was put back as it was"
}
