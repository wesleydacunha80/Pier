#!/usr/bin/env bash
# Moves services with their data between a real panel and a real agent.
#
# The panel runs on this machine. The other server is a container with its own
# Docker daemon and the agent in it. Needs target/debug/{pier,pier-agent}, jq,
# sqlite3 and a Docker that nothing else uses: made for CI, not for a server in
# use.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
WORK=$(mktemp -d)
PANEL=https://127.0.0.1:18443
FAR=pier-e2e-far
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
        echo "=== moves"
        sqlite3 "$WORK/data/pier.db" "SELECT phase, error, log FROM service_moves" || true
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

refused() { # TEXT METHOD PATH JSON
    if api "$2" "$3" "$4" >"$WORK/answer" 2>&1; then fail "$2 $3 was not refused"; fi
    grep -q "409.*$1" "$WORK/answer" || fail "$2 $3: $(cat "$WORK/answer")"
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

wait_move() { # ID PHASE
    for _ in $(seq 240); do
        now=$(api GET "/resources/$1/move")
        [ "$(jq -r .active <<<"$now")" = false ] && break
        sleep 2
    done
    jq -r .last.log <<<"$now"
    is "move of $1 ($(jq -r .last.error <<<"$now"))" "$(jq -r .last.phase <<<"$now")" "$2"
}

move() { # ID SERVER
    plan=$(api POST "/resources/$1/move/check" "{\"server_id\":\"$2\"}")
    is "blockers" "$(jq -c .blockers <<<"$plan")" "[]"
    api POST "/resources/$1/move" "{\"server_id\":\"$2\"}" >/dev/null
}

compose_service() { # NAME YAML
    api POST /resources "$(jq -n --arg name "$1" --arg yaml "$2" \
        '{catalog_id: "docker-compose", name: $name, config: {yaml: $yaml}}')" | jq -r .id
}

say "The other server"
docker network create pier-net >/dev/null 2>&1 || true
docker build -q -t pier-e2e-far - <<'DOCKERFILE' >/dev/null
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends \
    docker.io docker-compose-v2 docker-buildx iptables ca-certificates openssl procps
DOCKERFILE
docker run -d --name "$FAR" --privileged -v /var/lib/docker -v "$ROOT/target/debug:/pier:ro" \
    -e PIER_AGENT_TOKEN="$TOKEN" pier-e2e-far \
    sh -c 'dockerd >/var/log/dockerd.log 2>&1 &
        until docker info >/dev/null 2>&1; do sleep 1; done
        exec /pier/pier-agent' >/dev/null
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
HOME_ID=$(sqlite3 "$WORK/data/pier.db" "SELECT id FROM servers WHERE is_local = 1")

say "PostgreSQL goes with its rows"
DB=$(api POST /resources '{"catalog_id":"postgresql","name":"e2e-db","config":{}}' | jq -r .id)
wait_status "$DB" running
user=$(docker exec pier-e2e-db printenv POSTGRES_USER)
base=$(docker exec pier-e2e-db printenv POSTGRES_DB)
for _ in $(seq 60); do docker exec pier-e2e-db psql -U "$user" "$base" -c 'SELECT 1' >/dev/null 2>&1 && break; sleep 1; done
sleep 5
docker exec pier-e2e-db psql -qU "$user" "$base" -c \
    "CREATE TABLE t AS SELECT g AS id, md5(g::text) AS v FROM generate_series(1, 200000) g"
SUM="SELECT md5(string_agg(v, '' ORDER BY id)) FROM t"
before=$(docker exec pier-e2e-db psql -tAU "$user" "$base" -c "$SUM")
volume=$(docker inspect -f '{{range .Mounts}}{{if eq .Type "volume"}}{{.Name}}{{end}}{{end}}' pier-e2e-db)
move "$DB" far
refused "being moved" POST "/resources/$DB/restart" '{}'
wait_move "$DB" done
is "rows there" "$(far docker exec pier-e2e-db psql -tAU "$user" "$base" -c "$SUM")" "$before"
is "server" "$(api GET "/resources/$DB" | jq -r .server_id)" far
is "containers left here" "$(docker ps -aq --filter name=pier-e2e-db)" ""
docker volume inspect "$volume" >/dev/null || fail "the original data is gone"

say "Back, once the old copy is removed"
plan=$(api POST "/resources/$DB/move/check" "{\"server_id\":\"$HOME_ID\"}")
jq -e --arg v "$volume" '.blockers | any(contains($v))' <<<"$plan" >/dev/null \
    || fail "it would have met the old volume"
old=$(api GET "/resources/$DB/move" | jq -r '.old_copies[0].id')
api DELETE "/resources/$DB/move/old-data" "{\"move_id\":\"$old\",\"confirm\":\"wrong\"}" 2>/dev/null \
    && fail "removed without the name"
refused "before a move" DELETE "/resources/$DB" "$(jq -n --arg p "$PASSWORD" '{password: $p}')"
project=$(api POST /projects '{"name":"other"}' | jq -r .id)
refused "still stands for data" POST /resources "$(jq -n --arg p "$project" \
    '{catalog_id: "postgresql", name: "e2e-db", project_id: $p, config: {}}')"
api DELETE "/resources/$DB/move/old-data" "{\"move_id\":\"$old\",\"confirm\":\"e2e-db\"}" >/dev/null
docker volume inspect "$volume" >/dev/null 2>&1 && fail "the old copy is still there"
far docker exec pier-e2e-db psql -qU "$user" "$base" -c "INSERT INTO t VALUES (0, 'written there')"
before=$(far docker exec pier-e2e-db psql -tAU "$user" "$base" -c "$SUM")
move "$DB" "$HOME_ID"
wait_move "$DB" done
is "rows back" "$(docker exec pier-e2e-db psql -tAU "$user" "$base" -c "$SUM")" "$before"
is "containers left there" "$(far docker ps -aq --filter name=pier-e2e-db)" ""
far docker volume inspect "$volume" >/dev/null || fail "the data on the other server is gone"

say "A copy that does not run brings the service back"
docker run -d --name only-here --network pier-net alpine:3.20 sleep 86400 >/dev/null
APP=$(compose_service e2e-app 'services:
  app:
    image: alpine:3.20
    command: sh -c "getent hosts only-here || exit 3; date >> /data/starts; exec sleep 86400"
    restart: unless-stopped
    volumes:
      - data:/data
volumes:
  data:
')
wait_status "$APP" running
container=$(docker ps -q --no-trunc --filter label=com.docker.compose.project=pier-e2e-app)
docker exec "$container" sh -c 'echo precious > /data/file && chown 1234:4321 /data/file'
move "$APP" far
wait_move "$APP" failed
is "container" "$(docker ps -q --no-trunc --filter label=com.docker.compose.project=pier-e2e-app)" "$container"
is "file" "$(docker exec "$container" sh -c 'cat /data/file; stat -c %u:%g /data/file')" "precious
1234:4321"
is "status" "$(api GET "/resources/$APP" | jq -r .status)" running
is "server after failing" "$(api GET "/resources/$APP" | jq -r .server_id)" null
is "volumes left there" "$(far docker volume ls -q --filter name=pier-e2e-app)" ""
is "containers left there" "$(far docker ps -aq --filter name=pier-e2e-app)" ""

say "A panel that ends in the middle brings it back when it starts"
BIG=$(compose_service e2e-big 'services:
  app:
    image: alpine:3.20
    command: sleep 86400
    init: true
    volumes:
      - data:/data
volumes:
  data:
')
wait_status "$BIG" running
container=$(docker ps -q --no-trunc --filter label=com.docker.compose.project=pier-e2e-big)
docker exec "$container" sh -c 'head -c 1500000000 /dev/urandom > /data/big'
before=$(docker exec "$container" sha256sum /data/big)
move "$BIG" far
for _ in $(seq 100); do
    api GET "/resources/$BIG/move" | jq -r .last.log | grep -q "Copying the volume" && break
    sleep 0.3
done
kill -9 "$PANEL_PID"
is "stopped while copying" "$(docker inspect -f '{{.State.Running}}' "$container")" false
start_panel
wait_move "$BIG" failed
is "same container" "$(docker ps -q --no-trunc --filter label=com.docker.compose.project=pier-e2e-big)" "$container"
is "same data" "$(docker exec "$container" sha256sum /data/big)" "$before"
is "nothing there" "$(far docker volume ls -q --filter name=pier-e2e-big)" ""

say "Cancelled, and then moved after all"
move "$BIG" far
for _ in $(seq 100); do
    api GET "/resources/$BIG/move" | jq -r .last.log | grep -q "Copying the volume" && break
    sleep 0.3
done
api POST "/resources/$BIG/move/cancel" '{}' >/dev/null
wait_move "$BIG" failed
is "same container" "$(docker ps -q --no-trunc --filter label=com.docker.compose.project=pier-e2e-big)" "$container"
move "$BIG" far
wait_move "$BIG" done
there=$(far docker ps -q --filter label=com.docker.compose.project=pier-e2e-big)
is "data there" "$(far docker exec "$there" sha256sum /data/big)" "$before"

say "All of it works"
