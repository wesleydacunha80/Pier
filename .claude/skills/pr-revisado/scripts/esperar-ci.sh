#!/usr/bin/env bash
# Espera os workflows do GitHub de um commit e mostra só o que falhou.
# Rode em segundo plano. Uso: esperar-ci.sh <sha completo>
# Última linha: CI OK | CI FALHOU | SEM CI | CI DEMOROU | CI NÃO LIDO
source "$(dirname "${BASH_SOURCE[0]}")/comum.sh"
sha=${1:?informe o commit}
inicio=$SECONDS; erros=0
while :; do
  if ! runs=$(set -o pipefail; gh_ run list -R "$REPO" --commit "$sha" --limit 50 --json databaseId,status,conclusion,workflowName \
      --jq '.[]|[.databaseId,.status,(.conclusion|if .=="" then "-" else . end),.workflowName]|@tsv'); then
    erros=$((erros + 1))
    [ "$erros" -ge 5 ] && { echo "CI NÃO LIDO"; exit 1; }
    sleep 15; continue
  fi
  erros=0
  passou=$((SECONDS - inicio))
  if [ -z "$runs" ]; then
    [ "$passou" -ge 90 ] && { echo "SEM CI"; exit 0; }
  elif ! cut -f2 <<<"$runs" | grep -qv '^completed$'; then
    break
  fi
  [ "$passou" -ge 2700 ] && { echo "$runs"; echo "CI DEMOROU"; exit 1; }
  sleep 15
done
falhou=0
while IFS=$'\t' read -r id _ fim nome; do
  echo "$nome: $fim"
  case $fim in success|skipped|neutral) ;; *)
    falhou=1
    gh_ run view "$id" -R "$REPO" --log-failed 2>&1 | cut -f3- | sed -E 's/^[0-9T:.-]+Z //' |
      grep -vE '^test .* ok$|^ *(Compiling|Checking|Downloaded|Downloading) ' | tail -80 ;;
  esac
done <<<"$runs"
[ "$falhou" = 0 ] && echo "CI OK" || { echo "CI FALHOU"; exit 1; }
