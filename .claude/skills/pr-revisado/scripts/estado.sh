#!/usr/bin/env bash
# Retrato do repositório para o começo da skill. Sempre sai com 0: uma falha aqui
# impediria a skill de abrir.
source "$(dirname "${BASH_SOURCE[0]}")/comum.sh"
echo "gh: ${GH:-NÃO ENCONTRADO}"
echo "repositório: ${REPO:-SEM ORIGIN}"
git fetch -q origin "$BASE" 2>&1 | tail -1
b=$(git branch --show-current)
echo "branch: ${b:-(HEAD solta)}"
echo "commits fora de origin/$BASE: $(git rev-list --count "origin/$BASE..HEAD" 2>/dev/null); origin/$BASE à frente: $(git rev-list --count "HEAD..origin/$BASE" 2>/dev/null)"
git log --format='  %h %s' "origin/$BASE..HEAD" 2>/dev/null | head -15
echo "alterações sem commit (?? = arquivo novo):"
git status --short | head -40
[ -n "$GH" ] && [ -n "$b" ] && [ "$b" != "$BASE" ] && {
  echo "PR aberto desta branch:"
  gh_ pr list -R "$REPO" --head "$b" --state open --json number,url --jq '.[]|"  #\(.number) \(.url)"' 2>&1 | head -3
}
git worktree list | tail -n +2 | sed 's/^/outra pasta de trabalho: /'
exit 0
