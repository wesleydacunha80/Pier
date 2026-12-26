#!/usr/bin/env bash
# Updates a real agent, a systemd service of this machine, from a real panel.
#
# Needs target/debug/{pier,pier-agent}, jq, sqlite3, systemd, Docker and sudo.
# Made for CI: it puts files in /opt/pier and a unit in /etc/systemd/system.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$(mktemp -d)
PANEL=https://127.0.0.1:18443
BIN=/opt/pier/bin/pier-agent
TOKEN=$(openssl rand -hex 24)
PASSWORD="E2e-$(openssl rand -hex 12)"
PANEL_PID=

if [ "${CI:-}" != "true" ]; then
    echo "This installs an agent. Run it with CI=true on a throwaway machine." >&2
    exit 1
fi

finish() {
    local code=$?
    if [ "$code" != 0 ]; then
        echo "=== panel"; tail -40 "$WORK/panel.log" || true
        echo "=== agent"; sudo journalctl -u pier-agent -u pier-agent-update -n 60 --no-pager || true
        sudo ls -la /opt/pier/bin || true
    fi
    [ -z "$PANEL_PID" ] || kill "$PANEL_PID" 2>/dev/null || true
    sudo systemctl disable --now pier-agent >/dev/null 2>&1 || true
    exit "$code"
}
trap finish EXIT

say() { echo; echo "### $*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }
is() { [ "$2" = "$3" ] || fail "$1: expected '$3', got '$2'"; }

api() { # METHOD PATH [JSON]
    local out code
    out=$(curl -sk -b "$WORK/jar" -c "$WORK/jar" -X "$1" "$PANEL/api/v1$2" \
        -H 'Content-Type: application/json' ${3:+-d "$3"} -w '\n%{http_code}')
    code=${out##*$'\n'}
    out=${out%$'\n'*}
    [ "${code:0:1}" = 2 ] || { echo "$1 $2: $code $out" >&2; return 1; }
    echo "$out"
}

agent() { api GET /servers/agents | jq -r ".far.$1"; }
hash_of() { sudo sha256sum "$1" | cut -d' ' -f1; }
running() { hash_of "/proc/$(systemctl show -p MainPID --value pier-agent)/exe"; }

wait_update() {
    for _ in $(seq 70); do
        [ "$(agent state)" = updating ] || return 0
        sleep 2
    done
    fail "the update did not end"
}

# The panel hands out what sits next to its own binary.
mkdir "$WORK/bin"
cp "$ROOT/target/debug/pier" "$ROOT/target/debug/pier-agent" "$WORK/bin/"

say "The agent, from the last release"
sudo mkdir -p /opt/pier/bin /etc/pier-agent
curl -fsSL -o "$WORK/released" \
    https://github.com/wesleydacunha80/Pier/releases/download/latest/pier-agent-linux-amd64
sudo install -m755 "$WORK/released" "$BIN"
echo "PIER_AGENT_TOKEN=$TOKEN" | sudo tee /etc/pier-agent/auth.env >/dev/null
sudo tee /etc/systemd/system/pier-agent.service >/dev/null <<'UNIT'
[Unit]
After=docker.service
Requires=docker.service
[Service]
EnvironmentFile=/etc/pier-agent/auth.env
Environment="PIER_AGENT_PORT=3001"
Environment="PIER_AGENT_DATA_DIR=/var/lib/pier-agent"
Environment="PIER_AGENT_TLS_DIR=/etc/pier-agent/tls"
ExecStart=/opt/pier/bin/pier-agent
Restart=always
RestartSec=5
[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload
sudo systemctl enable --now pier-agent
for _ in $(seq 30); do curl -skf https://127.0.0.1:3001/health >/dev/null && break; sleep 1; done
PRINT=$(sudo journalctl -u pier-agent --no-pager | sed -n 's/.*leaf fingerprint: *//p' | tail -1)
[ -n "$PRINT" ] || fail "the agent did not start"

say "The panel"
PIER_DATA_DIR="$WORK/data" PIER_PORT=18443 PIER_HOST=127.0.0.1 \
    "$WORK/bin/pier" >>"$WORK/panel.log" 2>&1 &
PANEL_PID=$!
for _ in $(seq 60); do curl -skf "$PANEL/health" >/dev/null && break; sleep 1; done
api POST /auth/setup "$(jq -n --arg p "$PASSWORD" \
    '{username: "e2e", email: "e2e@example.com", password: $p}')" >/dev/null
api POST /auth/login "$(jq -n --arg p "$PASSWORD" '{username: "e2e", password: $p}')" >/dev/null
sqlite3 -cmd '.timeout 5000' "$WORK/data/pier.db" \
    "INSERT INTO servers (id, name, host, port, agent_token, is_local, kind, agent_tls_fingerprint)
     VALUES ('far', 'far', '127.0.0.1', 3001, '$TOKEN', 0, 'agent', '$PRINT');"

say "Pages and answers name the same build"
curl -sk -b "$WORK/jar" -D "$WORK/headers" -o "$WORK/page" "$PANEL/updates"
page=$(tr -d '\r' <"$WORK/headers" | sed -n 's/^x-pier-page: //p')
[ -n "$page" ] && grep -q "mine = '$page'" "$WORK/page" || fail "the page does not name its build: $page"
grep -qi '^cache-control: no-cache' "$WORK/headers" || fail "the page may be kept by a browser"
grep -q 'const PIER_RUN = {.*"running": *false' "$WORK/page" || fail "the page lacks the state of the update"
is "build on an answer" "$(curl -skI "$PANEL/api/v1/health" -X GET | tr -d '\r' | sed -n 's/^x-pier-page: //p')" "$page"

say "The released agent becomes the panel's"
is state "$(agent state)" outdated
docker run -d --name stays alpine sleep 600 >/dev/null
api POST /servers/far/agent-update
if api POST /servers/far/agent-update 2>/dev/null; then fail "a second update started"; fi
percent=$(agent percent)
[ "$percent" -ge 5 ] && [ "$percent" -lt 100 ] || fail "percent: $percent"
wait_update
is error "$(agent error)" null
is state "$(agent state)" current
is "running file" "$(running)" "$(hash_of "$WORK/bin/pier-agent")"
is container "$(docker inspect -f '{{.State.Running}}' stays)" true
api GET /servers/far/containers | jq -e '.containers[] | select(.name == "stays")' >/dev/null \
    || fail "the containers are not listed"

say "It waits for what the agent runs"
echo >>"$WORK/bin/pier-agent"
is state "$(agent state)" outdated
before=$(running)
# As another panel or a script would: this one does not know of it.
curl -skf -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
    -d '{"command": "sleep 30; true"}' https://127.0.0.1:3001/api/v1/agent/shell >/dev/null
api POST /servers/far/agent-update
wait_update
agent error | grep -q "Something is running" || fail "not refused: $(agent error)"
is "running file" "$(running)" "$before"
sleep 25

say "And for a file the panel is yet to fetch"
sudo mkdir -p /var/lib/pier-agent/jobs/dump
sudo touch /var/lib/pier-agent/jobs/dump/output
api POST /servers/far/agent-update
wait_update
agent error | grep -q "Something is running" || fail "not refused: $(agent error)"
sudo rm -r /var/lib/pier-agent/jobs/dump

say "Then it goes"
api POST /servers/far/agent-update
wait_update
is error "$(agent error)" null
is "running file" "$(running)" "$(hash_of "$WORK/bin/pier-agent")"

say "One that does not start is put back"
good=$(running)
printf '#!/bin/sh\nexit 1\n' >"$WORK/bin/pier-agent"
api POST /servers/far/agent-update
wait_update
agent error | grep -q "put back" || fail "not put back: $(agent error)"
is "running file" "$(running)" "$good"
is "file on disk" "$(hash_of "$BIN")" "$good"
is container "$(docker inspect -f '{{.State.Running}}' stays)" true

say "The audit log has each"
is outcomes "$(sqlite3 "$WORK/data/pier.db" \
    "SELECT group_concat(json_extract(details, '\$.outcome'), ' ') FROM
     (SELECT details FROM auth_events WHERE event_type = 'server.agent_update' ORDER BY rowid)")" \
    "updated busy busy updated put_back"
echo; echo "All good."
