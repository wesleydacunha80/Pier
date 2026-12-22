#!/usr/bin/env bash
# measure.sh <dir with pier-old and pier-new> <output dir>
#
# For each version: memory and CPU of an idle Pier, then of a Pier with one
# dashboard tab open for three minutes (the requests that tab makes, at the
# pace its own script makes them), then the bytes of a first visit.
set -euo pipefail
BIN="$1"; OUT="$2"; mkdir -p "$OUT"
. "$(dirname "$0")/lib.sh"

TICK=$(getconf CLK_TCK)
cpu_ms() { # <pid>: user+system CPU time so far, in ms
  awk -v t="$TICK" '{ printf "%d", ($14 + $15) * 1000 / t }' "/proc/$1/stat"
}
rss_kb() { awk '/^VmRSS/ { print $2 }' "/proc/$1/status"; }
DOCKERD=$(pidof dockerd | awk '{ print $1 }')

BYTES=0; REQUESTS=0
get() { # <path>: as a browser asks, counting what comes over the wire
  local n
  n=$(curl -ks -b "$JAR" -H 'Accept-Encoding: gzip, deflate, br' -o /dev/null -w '%{size_download}' "$BASE$1")
  BYTES=$((BYTES + n)); REQUESTS=$((REQUESTS + 1))
}

# One dashboard tab, visible, nothing deploying, for <ticks> rounds of 5s.
tab() { # <old|new> <ticks>
  local i
  for i in $(seq 0 $(($2 - 1))); do
    if [ "$1" = old ]; then
      # base.html: the badge. dashboard.html: metrics and Docker, every round.
      get /api/v1/resources; get /api/v1/system/metrics; get /api/v1/system/docker
    else
      # The badge and Docker wait for the server to say something changed;
      # what is left is a look a minute and one every five.
      get /api/v1/system/metrics
      [ $((i % 12)) -eq 0 ] && get /api/v1/resources
      [ $((i % 60)) -eq 0 ] && get /api/v1/system/docker
    fi
    [ $((i % 12)) -eq 0 ] && get /api/v1/system/metrics/history
    sleep 5
  done
}

first_visit() { # <old|new>: the dashboard and what its <head> pulls in
  local html
  html=$(curl -ks -b "$JAR" --compressed "$BASE/")
  get /
  for f in $(printf '%s' "$html" | grep -o '/static/[A-Za-z0-9._/-]*\(css\|js\|woff2\)[^"]*' | sort -u); do
    get "$f"
  done
  get /static/fonts/allerta-stencil.woff2
}

report() { printf '%-44s %12s %12s\n' "$1" "$2" "$3" >>"$OUT/1-measure.txt"; }
declare -A R

# Warm-up, thrown away: the first Pier on a machine pulls and starts the proxy,
# which would otherwise be charged to whichever version runs first.
warm="$(mktemp -d)"
start_pier "$BIN/pier-old" "$warm"
sleep 60
stop_pier

for v in old new; do
  data="$(mktemp -d)"
  start_pier "$BIN/pier-$v" "$data"
  sleep 30 # boot work (proxy, catalog, first samples) is over

  c0=$(cpu_ms "$PIER_PID"); d0=$(cpu_ms "$DOCKERD")
  sleep 120
  R[$v.idle_cpu]=$(( $(cpu_ms "$PIER_PID") - c0 ))
  R[$v.idle_dockerd]=$(( $(cpu_ms "$DOCKERD") - d0 ))
  R[$v.idle_rss]=$(rss_kb "$PIER_PID")

  if [ "$v" = new ]; then
    # The tab's event socket: keeps the deploy watcher awake, as a real tab does.
    curl -ksN -b "$JAR" "$BASE/api/v1/events/deploys/sse" >/dev/null &
    SSE=$!
  fi
  BYTES=0; REQUESTS=0
  c0=$(cpu_ms "$PIER_PID"); d0=$(cpu_ms "$DOCKERD")
  tab "$v" 36
  R[$v.tab_cpu]=$(( $(cpu_ms "$PIER_PID") - c0 ))
  R[$v.tab_dockerd]=$(( $(cpu_ms "$DOCKERD") - d0 ))
  R[$v.tab_rss]=$(rss_kb "$PIER_PID")
  R[$v.tab_bytes]=$BYTES; R[$v.tab_requests]=$REQUESTS
  [ "$v" = new ] && kill "$SSE" 2>/dev/null || true

  BYTES=0; REQUESTS=0
  first_visit "$v"
  R[$v.visit_bytes]=$BYTES; R[$v.visit_requests]=$REQUESTS

  stop_pier
  R[$v.db_kb]=$(du -sk "$data" | awk '{ print $1 }')
  R[$v.bin_kb]=$(du -k "$BIN/pier-$v" | awk '{ print $1 }')
done

{
  echo '## Pier before and after, on this runner'
  echo
  echo '```'
} >"$OUT/1-measure.txt"
report '' before after
report 'idle 120s: pier CPU (ms)' "${R[old.idle_cpu]}" "${R[new.idle_cpu]}"
report 'idle 120s: dockerd CPU (ms)' "${R[old.idle_dockerd]}" "${R[new.idle_dockerd]}"
report 'idle: pier resident memory (kB)' "${R[old.idle_rss]}" "${R[new.idle_rss]}"
report 'one tab 180s: requests' "${R[old.tab_requests]}" "${R[new.tab_requests]}"
report 'one tab 180s: bytes received' "${R[old.tab_bytes]}" "${R[new.tab_bytes]}"
report 'one tab 180s: pier CPU (ms)' "${R[old.tab_cpu]}" "${R[new.tab_cpu]}"
report 'one tab 180s: dockerd CPU (ms)' "${R[old.tab_dockerd]}" "${R[new.tab_dockerd]}"
report 'after the tab: pier resident memory (kB)' "${R[old.tab_rss]}" "${R[new.tab_rss]}"
report 'first visit: requests' "${R[old.visit_requests]}" "${R[new.visit_requests]}"
report 'first visit: bytes received' "${R[old.visit_bytes]}" "${R[new.visit_bytes]}"
report 'data dir after the run (kB)' "${R[old.db_kb]}" "${R[new.db_kb]}"
report 'binary (kB)' "${R[old.bin_kb]}" "${R[new.bin_kb]}"
echo '```' >>"$OUT/1-measure.txt"
cat "$OUT/1-measure.txt"
