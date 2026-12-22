#!/usr/bin/env bash
# retention.sh <new pier binary> <output dir>
#
# The daily sweep, on a running Pier. A database is given 300 finished
# deployments from four months ago with a 200 kB log each, and 20 from today.
# Pier is then left running: its first sweep comes an hour after start.
set -euo pipefail
OUT="$2"; mkdir -p "$OUT"
PORT=18444
. "$(dirname "$0")/lib.sh"
data="$(mktemp -d)"
db="$data/pier.db"

# Once, for the schema.
start_pier "$1" "$data"
stop_pier

sqlite3 "$db" <<'SQL'
INSERT INTO deployments (id, service_id, status, build_log, started_at, finished_at)
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
SELECT 'old-' || i, 'none', 'success', hex(randomblob(100000)),
       datetime('now', '-120 days'), datetime('now', '-120 days', '+2 minutes') FROM n;
INSERT INTO deployments (id, service_id, status, build_log, started_at, finished_at)
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20)
SELECT 'new-' || i, 'none', 'success', hex(randomblob(100000)),
       datetime('now', '-1 hour'), datetime('now', '-58 minutes') FROM n;
SQL

state() { # what the database holds, read without touching it
  sqlite3 -readonly "$db" "SELECT
    (SELECT count(*) FROM deployments),
    (SELECT count(*) FROM deployments WHERE build_log != ''),
    (SELECT coalesce(sum(length(build_log)), 0) FROM deployments),
    (SELECT page_count * page_size FROM pragma_page_count(), pragma_page_size()),
    (SELECT freelist_count * page_size FROM pragma_freelist_count(), pragma_page_size())"
}
before="$(state)"

# Not start_pier: the admin of the first start is already there.
PIER_DATA_DIR="$data" PIER_HOST=127.0.0.1 PIER_PORT=$PORT PIER_LOG_LEVEL=info MALLOC_ARENA_MAX=2 \
  "$1" >"$data.log" 2>&1 &
pid=$!
sleep 3690
after="$(state)"
kill "$pid" 2>/dev/null || true
wait "$pid" 2>/dev/null || true

{
  echo '## The daily sweep on a running Pier (first run an hour after start)'
  echo
  echo '```'
  echo 'deployments | with a log | bytes of log | database file | free inside it, for reuse'
  echo "before  $before"
  echo "after   $after"
  grep -h 'history retention' "$data.log" || echo '(no "history retention" line in the log)'
  echo '```'
  echo 'The file itself does not shrink: SQLite keeps freed pages and fills them before growing again.'
} >"$OUT/3-retention.txt"
cat "$OUT/3-retention.txt"
