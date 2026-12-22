#!/usr/bin/env bash
# measure.sh <dir with pier-old and pier-new> <output dir>
#
# Each version is run twice, old new new old, so that neither always goes
# first. A run is: a fresh Pier, 90s idle, one dashboard tab open in Chromium
# for three minutes, then one deploy with a long build log (disk.mjs). The browser makes the requests, so they are the
# ones that version's own pages make, over connections it keeps open.
set -euo pipefail
BIN="$1"; OUT="$2"; mkdir -p "$OUT"
HERE="$(dirname "$0")"
. "$HERE/lib.sh"

# Warm-up, thrown away: the first Pier on a machine pulls and starts the proxy,
# which would otherwise be charged to whichever version runs first.
warm="$(mktemp -d)"
start_pier "$BIN/pier-old" "$warm"
sleep 60
stop_pier

: >"$OUT/runs.jsonl"
: >"$OUT/disk.jsonl"
for v in old new new old; do
  data="$(mktemp -d)"
  # The arena cap is part of the change: the systemd unit and the image of the
  # new version set it.
  if [ "$v" = new ]; then export MALLOC_ARENA_MAX=2; else unset MALLOC_ARENA_MAX; fi
  start_pier "$BIN/pier-$v" "$data"
  sleep 30 # boot work (proxy, catalog, first samples) is over
  BASE="$BASE" ADMIN="$ADMIN" PASSWORD="$PASSWORD" VERSION="$v" \
    PIER_PID="$PIER_PID" DOCKERD_PID="$(pidof dockerd | awk '{ print $1 }')" \
    TICK="$(getconf CLK_TCK)" OUT="$OUT" node "$HERE/bench.mjs"
  n=$((${n:-0} + 1))
  BASE="$BASE" ADMIN="$ADMIN" PASSWORD="$PASSWORD" VERSION="$v" RUN="$v$n" \
    PIER_PID="$PIER_PID" DATA="$data" OUT="$OUT" node "$HERE/disk.mjs"
  stop_pier
done
unset MALLOC_ARENA_MAX
node "$HERE/report.mjs" "$OUT" "$(du -k "$BIN/pier-old" | cut -f1)" "$(du -k "$BIN/pier-new" | cut -f1)"
