#!/usr/bin/env bash
# Auto-healing of the services on another server, with a real panel and a real
# agent: a crash comes back, the disk is cleaned and keeps its volumes, and a
# service sleeps and is woken by a visit, stopped or frozen, also without the
# panel.
#
# The panel runs on this machine. The other server is a container with its own
# Docker daemon and the agent in it. Needs target/debug/{pier,pier-agent}, jq,
# sqlite3 and a Docker that nothing else uses: made for CI, not for a server in
# use.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$(mktemp -d)
PANEL=https://127.0.0.1:18443
FAR=pier-heal-far
TOKEN=$(openssl rand -hex 24)
PASSWORD="E2e-$(openssl rand -hex 12)"
PANEL_PID=

if [ "${CI:-}" != "true" ]; then
    echo "This removes containers and volumes. Run it with CI=true on a throwaway machine." >&2
    exit 1
fi

finish() {
    local code=$?
    if [ "$code" != 0 ]; then
        echo "=== panel"; tail -60 "$WORK/panel.log" || true
        echo "=== agent"; docker logs --tail 60 "$FAR" 2>&1 || true
        echo "=== docker there"; docker exec "$FAR" tail -15 /var/log/dockerd.log || true
        echo "=== containers there"; docker exec "$FAR" docker ps -a || true
        echo "=== events"
        sqlite3 "$WORK/data/pier.db" \
            "SELECT key, value FROM settings WHERE key LIKE 'healing.%' OR key LIKE 'auto_sleep.%'" || true
    fi
    [ -z "$PANEL_PID" ] || kill "$PANEL_PID" 2>/dev/null || true
    docker rm -f -v "$FAR" >/dev/null 2>&1 || true
    exit "$code"
}
trap finish EXIT

say() { echo; echo "### $*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }
far() { docker exec "$FAR" "$@"; }
is() { [ "$2" = "$3" ] || fail "$1: expected '$3', got '$2'"; }

api() { # METHOD PATH [JSON]
    local out code
    out=$(curl -sk -b "$WORK/jar" -c "$WORK/jar" -X "$1" "$PANEL/api/v1$2" \
        -H 'Content-Type: application/json' ${3:+-d "$3"} -w '\n%{http_code}')
    code=${out##*$'\n'}
    out=${out%$'\n'*}
    if [ "${code:0:1}" != 2 ]; then
        echo "$1 $2: $code $out" >&2
        return 1
    fi
    echo "$out"
}

start_panel() {
    PIER_DATA_DIR="$WORK/data" PIER_PORT=18443 PIER_HOST=127.0.0.1 \
        "$ROOT/target/debug/pier" >>"$WORK/panel.log" 2>&1 &
    PANEL_PID=$!
    for _ in $(seq 60); do
        curl -skf "$PANEL/health" >/dev/null && return
        sleep 1
    done
    fail "the panel did not start"
}

wait_status() { # ID STATUS
    for _ in $(seq 150); do
        now=$(api GET "/resources/$1" | jq -r .status)
        [ "$now" = "$2" ] && return
        [ "$now" = failed ] && fail "$1 failed to deploy"
        sleep 2
    done
    fail "$1 is $now, not $2"
}

compose_service() { # NAME YAML
    api POST /resources "$(jq -n --arg name "$1" --arg yaml "$2" \
        '{catalog_id: "docker-compose", name: $name, server_id: "far", config: {yaml: $yaml}}')" | jq -r .id
}

event() { # KIND SERVICE: the last event of its kind, as "true text" or "false text"
    api GET /system/auto-healing | jq -r --arg k "$1" --arg s "$2" \
        '[.events[] | select(.kind == $k and .service == $s)][0] // empty | "\(.ok) \(.detail)"'
}

wait_event() { # KIND SERVICE SECONDS
    for _ in $(seq $(($3 / 5))); do
        found=$(event "$1" "$2")
        [ -n "$found" ] && return
        sleep 5
    done
    fail "no $1 of $2 in $3 s"
}

state_of() { far docker inspect -f '{{.State.Status}}' "$1"; }
asleep() { api GET /system/auto-healing | jq -r --arg s "$1" '[.sleeping[] | select(.service == $s)] | length'; }

visit() { # HOST [CURL OPTIONS]: "STATUS BODY"
    curl -sk -m 40 --resolve "$1:443:$ADDRESS" "https://$1/" -w '\n%{http_code}' "${@:2}" |
        awk '{ line[NR] = $0 } END { printf "%s ", line[NR]; for (i = 1; i < NR; i++) print line[i] }'
}

wait_visit() { # HOST TEXT SECONDS
    for _ in $(seq "$3"); do
        got=$(visit "$1" || true)
        [[ "$got" == 200*"$2"* ]] && return
        sleep 1
    done
    fail "$1 answers '${got:0:300}'"
}

domain() { # ID HOST
    local id
    id=$(api POST /domains "$(jq -n --arg s "$1" --arg d "$2" '{service_id: $s, domain: $d}')" | jq -r .id)
    api POST "/domains/$id/activate" '{}' >/dev/null
}

web() { # NAME PORT: a site that says its name
    compose_service "$1" "services:
  web:
    image: nginx:1.27-alpine
    container_name: pier-$1
    command: sh -c \"echo site-$1 > /usr/share/nginx/html/index.html; exec nginx -g 'daemon off;'\"
    restart: unless-stopped
    ports:
      - \"$2:80\"
"
}

put_to_sleep() { # ID NAME
    # Refused while its last requests are still fresh.
    for _ in $(seq 20); do
        if api POST "/resources/$1/sleep" '{}' >/dev/null 2>"$WORK/answer"; then
            is "$2 is listed" "$(asleep "$2")" 1
            return
        fi
        sleep 3
    done
    fail "$2 does not sleep: $(cat "$WORK/answer")"
}

say "The other server"
docker network create pier-net >/dev/null 2>&1 || true
docker build -q -t pier-heal-image - <<'DOCKERFILE' >/dev/null
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
    docker.io docker-compose-v2 docker-buildx iptables ca-certificates openssl procps
DOCKERFILE
docker run -d --name "$FAR" --privileged -v /var/lib/docker -v "$ROOT/target/debug:/pier:ro" \
    -e PIER_AGENT_TOKEN="$TOKEN" pier-heal-image \
    sh -c 'rm -rf /var/run/docker.pid /var/run/docker/containerd /run/containerd
        dockerd >/var/log/dockerd.log 2>&1 &
        until docker info >/dev/null 2>&1; do sleep 1; done
        # What systemd does: the agent ends when the panel gives it a new token.
        while true; do
            if [ -f /etc/pier-agent/auth.env ]; then
                set -a; . /etc/pier-agent/auth.env; set +a
            fi
            /pier/pier-agent; sleep 1
        done' >/dev/null
for _ in $(seq 60); do far docker info >/dev/null 2>&1 && break; sleep 1; done
far docker network create pier-net >/dev/null
for _ in $(seq 30); do
    PRINT=$(docker logs "$FAR" 2>&1 | sed -n 's/.*leaf fingerprint: *//p' | tail -1)
    [ -n "$PRINT" ] && break
    sleep 1
done
ADDRESS=$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$FAR")
curl -skf "https://$ADDRESS:3001/health" >/dev/null || fail "the agent does not answer"

say "The panel"
start_panel
api POST /auth/setup "$(jq -n --arg p "$PASSWORD" \
    '{username: "e2e", email: "e2e@example.com", password: $p}')" >/dev/null
api POST /auth/login "$(jq -n --arg p "$PASSWORD" '{username: "e2e", password: $p}')" >/dev/null
sqlite3 -cmd '.timeout 5000' "$WORK/data/pier.db" \
    "INSERT INTO servers (id, name, host, port, agent_token, is_local, kind, agent_tls_fingerprint)
     VALUES ('far', 'far', '$ADDRESS', 3001, '$TOKEN', 0, 'agent', '$PRINT');"
api PUT /system/auto-healing '{"disk_threshold":50}' >/dev/null

leftovers() { # an untagged image and a volume nothing uses
    far docker volume create "$1" >/dev/null
    far sh -c "printf 'FROM alpine:3.20\nRUN echo $1 > /leftover\n' | docker build -q -" >/dev/null
    [ -n "$(far docker images -qf dangling=true)" ] || fail "no leftover to clean"
}
leftovers keep-auto
# Past the lowest limit there is, whatever this machine has on its disk.
far sh -c 'df --output=size,used -B1 /var/lib/docker | tail -1 | {
    read -r size used
    fill=$((size * 56 / 100 - used))
    [ "$fill" -le 0 ] || fallocate -l "$fill" /var/lib/docker/filler
}'

say "Services there"
CRASH=$(compose_service heal-crash 'services:
  app:
    image: alpine:3.20
    container_name: pier-heal-crash
    command: sh -c "[ -e /data/ran ] && exec sleep 86400; touch /data/ran; sleep 20; exit 7"
    init: true
    volumes:
      - data:/data
volumes:
  data:
')
STOPPED=$(web heal-stopped 18081)
FROZEN=$(web heal-frozen 18082)
IDLE=$(web heal-idle 18083)
for id in "$CRASH" "$STOPPED" "$FROZEN" "$IDLE"; do wait_status "$id" running; done
domain "$STOPPED" stopped.e2e.test
domain "$FROZEN" frozen.e2e.test
domain "$IDLE" idle.e2e.test
wait_visit stopped.e2e.test site-heal-stopped 60
wait_visit frozen.e2e.test site-heal-frozen 30
wait_visit idle.e2e.test site-heal-idle 30

for id in "$STOPPED" "$FROZEN" "$IDLE"; do
    api PUT "/resources/$id/settings" '{"auto_sleep_minutes":15}' >/dev/null
done
api PUT "/resources/$FROZEN/settings" '{"auto_sleep_fast":true}' >/dev/null
# Shorter than the page offers: a test cannot wait a quarter of an hour.
sqlite3 -cmd '.timeout 5000' "$WORK/data/pier.db" \
    "UPDATE settings SET value = '1' WHERE key = 'auto_sleep.minutes.$IDLE'"

say "Stopped, and woken by a visit while the panel is down"
put_to_sleep "$STOPPED" heal-stopped
is "container" "$(state_of pier-heal-stopped)" exited
is "status" "$(api GET "/resources/$STOPPED" | jq -r .status)" running
kill "$PANEL_PID"
wait "$PANEL_PID" 2>/dev/null || true
PANEL_PID=
got=$(visit stopped.e2e.test -H 'Accept: text/html' -H 'Accept-Language: pt-BR,pt;q=0.9')
[[ "$got" == 503*reiniciando* || "$got" == 503*iniciando* ]] || fail "the waiting page says '${got:0:600}'"
wait_visit stopped.e2e.test site-heal-stopped 60
is "container" "$(state_of pier-heal-stopped)" running
start_panel
wait_event wake heal-stopped 180
is "wake" "${found%% *}" true
is "sleeping" "$(asleep heal-stopped)" 0

say "Frozen: the first visit gets the site itself"
put_to_sleep "$FROZEN" heal-frozen
is "container" "$(state_of pier-heal-frozen)" paused
got=$(visit frozen.e2e.test)
[[ "$got" == 200*site-heal-frozen* ]] || fail "the first visit got '${got:0:300}'"
is "container" "$(state_of pier-heal-frozen)" running
wait_event wake heal-frozen 180

say "Woken from the panel, and brought up by a restart while it sleeps"
put_to_sleep "$FROZEN" heal-frozen
api POST "/resources/$FROZEN/wake" '{}' >/dev/null
wait_visit frozen.e2e.test site-heal-frozen 60
is "container" "$(state_of pier-heal-frozen)" running
for _ in $(seq 30); do [ "$(asleep heal-frozen)" = 0 ] && break; sleep 2; done
put_to_sleep "$FROZEN" heal-frozen
api POST "/resources/$FROZEN/restart" '{}' >/dev/null
wait_visit frozen.e2e.test site-heal-frozen 60
is "sleeping" "$(asleep heal-frozen)" 0

say "A crash is brought back"
wait_event crash heal-crash 420
is "crash" "${found%% *}" true
is "container" "$(state_of pier-heal-crash)" running

say "It sleeps through a restart of its server"
put_to_sleep "$STOPPED" heal-stopped
docker restart -t 20 "$FAR" >/dev/null
for _ in $(seq 60); do curl -skf "https://$ADDRESS:3001/health" >/dev/null && break; sleep 1; done
is "container" "$(state_of pier-heal-stopped)" exited
wait_visit stopped.e2e.test site-heal-stopped 90

say "Idle, it sleeps by itself"
wait_event sleep heal-idle 480
is "sleep" "${found%% *}" true
is "container" "$(state_of pier-heal-idle)" exited
wait_visit idle.e2e.test site-heal-idle 60

say "A disk past the limit is cleaned and keeps its volumes"
wait_event disk far 660
is "leftover images" "$(far docker images -qf dangling=true)" ""
far rm -f /var/lib/docker/filler
leftovers keep-manual
api POST /system/auto-healing/run '{"target":"disk","server_id":"far"}' | jq -r .result
is "leftover images" "$(far docker images -qf dangling=true)" ""
leftovers keep-button
far sh -c "printf 'FROM alpine:3.20\nRUN echo old > /old\n' | docker build -q -t pier-gone:abc -" >/dev/null
info=$(api GET '/system/cleanup-info?server_id=far')
jq -e '.dangling_images > 0' <<<"$info" >/dev/null || fail "nothing to clean is shown: $info"
answer=$(api POST /system/cleanup \
    '{"server_id":"far","targets":["images","build_cache","orphan_images","railpack_buildkit_cache"]}')
is "failed targets" "$(jq -c '[.results[] | select(.ok | not)]' <<<"$answer")" "[]"
is "leftover images" "$(far docker images -qf dangling=true)" ""
is "image nothing needs" "$(far docker images -q pier-gone)" ""
for volume in keep-auto keep-manual keep-button; do
    far docker volume inspect "$volume" >/dev/null || fail "the volume $volume is gone"
done

say "The restart of the server took the crashed service down again"
for _ in $(seq 60); do [ "$(state_of pier-heal-crash)" = running ] && break; sleep 5; done
is "container" "$(state_of pier-heal-crash)" running

say "A server that does not answer is no crash and no idle service"
before=$(api GET /system/auto-healing | jq '[.events[] | select(.kind == "crash" or .kind == "sleep")] | length')
docker pause "$FAR" >/dev/null
sleep 150
after=$(api GET /system/auto-healing | jq '[.events[] | select(.kind == "crash" or .kind == "sleep")] | length')
docker unpause "$FAR" >/dev/null
is "events meanwhile" "$after" "$before"

say "All of it works"
