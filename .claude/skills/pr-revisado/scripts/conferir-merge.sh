#!/usr/bin/env bash
# Última conferência antes do merge. Não mescla: diz PRONTO e mostra o comando, ou
# diz o que impede. Uso: conferir-merge.sh <número do PR> <sha revisado e testado>
source "$(dirname "${BASH_SOURCE[0]}")/comum.sh"
pr=${1:?informe o PR}; sha=${2:?informe o commit}
nao() { echo "NÃO MESCLAR: $*"; exit 1; }
git fetch -q origin "$BASE" || nao "não consegui ler a $BASE"
for _ in 1 2 3 4 5 6; do
  dados=$(gh_ pr view "$pr" -R "$REPO" --json state,isDraft,baseRefName,headRefOid,mergeable,reviewDecision \
    --jq '[.state,(.isDraft|tostring),.baseRefName,.headRefOid,.mergeable,(.reviewDecision|if .==null or .=="" then "-" else . end)]|@tsv')
  IFS=$'\t' read -r estado rascunho base cabeca mescla decisao <<<"$dados"
  [ "$mescla" = UNKNOWN ] || break
  sleep 5
done
[ "$estado" = OPEN ] || nao "o PR está ${estado:-ilegível}"
[ "$rascunho" = false ] || nao "o PR é rascunho"
[ "$base" = "$BASE" ] || nao "o PR vai para $base, não para $BASE"
[ "$cabeca" = "$sha" ] || nao "o PR está em $cabeca, mas o revisado foi $sha"
[ "$decisao" != CHANGES_REQUESTED ] || nao "uma pessoa pediu mudanças no PR"
[ "$mescla" = MERGEABLE ] || nao "conflito ou estado desconhecido ($mescla)"
atras=$(git rev-list --count "$sha..origin/$BASE") || nao "não achei o commit $sha aqui"
[ "$atras" = 0 ] || nao "a $BASE recebeu $atras commit(s) depois; junte-a à branch e teste de novo"
echo "PRONTO. Comando:"
echo "\"$GH\" pr merge $pr -R $REPO --merge --match-head-commit $sha --delete-branch"
