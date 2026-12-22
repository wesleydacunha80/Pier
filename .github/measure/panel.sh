#!/usr/bin/env bash
# panel.sh <pier binary> <output dir>: the panel of a running Pier, opened in
# Chromium against its real API.
set -euo pipefail
OUT="$2"; mkdir -p "$OUT"
. "$(dirname "$0")/lib.sh"
data="$(mktemp -d)"
start_pier "$1" "$data"
sleep 10
status=0
BASE="$BASE" ADMIN="$ADMIN" PASSWORD="$PASSWORD" OUT="$OUT" node "$(dirname "$0")/panel.mjs" || status=$?
stop_pier
exit $status
