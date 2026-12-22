# Shared by measure.sh and panel.sh: start a Pier on this machine with a fresh
# data dir and an admin, the way a new install comes up (self-signed TLS).
PORT="${PORT:-18443}"
BASE="https://127.0.0.1:$PORT"
ADMIN=bench
# Made up for this run and gone with the runner.
PASSWORD="$(openssl rand -base64 30)"
JAR="$(mktemp)"

start_pier() { # <binary> <data dir>
  PIER_DATA_DIR="$2" PIER_HOST=127.0.0.1 PIER_PORT=$PORT PIER_LOG_LEVEL=warn \
    "$1" >"$2.log" 2>&1 &
  PIER_PID=$!
  for _ in $(seq 1 150); do
    curl -ksf "$BASE/health" >/dev/null && break
    sleep 0.2
  done
  curl -ksf "$BASE/health" >/dev/null || { echo "pier did not start"; cat "$2.log"; exit 1; }
  curl -ksf -X POST "$BASE/api/v1/auth/setup" -H 'Content-Type: application/json' \
    -d "{\"username\":\"$ADMIN\",\"email\":\"bench@example.com\",\"password\":\"$PASSWORD\"}" >/dev/null
  : >"$JAR"
  curl -ksf -c "$JAR" -X POST "$BASE/api/v1/auth/login" -H 'Content-Type: application/json' \
    -d "{\"username\":\"$ADMIN\",\"password\":\"$PASSWORD\"}" >/dev/null
}

stop_pier() {
  kill "$PIER_PID" 2>/dev/null || true
  wait "$PIER_PID" 2>/dev/null || true
}
