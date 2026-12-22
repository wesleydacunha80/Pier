#!/usr/bin/env bash
# Grava num arquivo o diff que o revisor vai ler, para ele não precisar de Bash e
# para o diff não passar pela conversa principal.
# Uso: preparar-diff.sh [commit-inicial]   (sem argumento: tudo desde a main)
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/comum.sh"
# O pathspec "." do diff vale a partir da pasta atual.
cd "$(git rev-parse --show-toplevel)"
git fetch -q origin "$BASE"
de=${1:-$(git merge-base "origin/$BASE" HEAD)}
ate=$(git rev-parse HEAD)
mkdir -p "$TRABALHO"
arq="$TRABALHO/diff-$(git rev-parse --short "$de")-$(git rev-parse --short "$ate").patch"
git diff -U8 "$de" "$ate" -- . ':(exclude,glob)**/*.lock' ':(exclude,glob)**/package-lock.json' > "$arq"
echo "arquivo: $(cygpath -m "$arq" 2>/dev/null || echo "$arq")"
echo "commit revisado: $ate"
echo "linhas do diff: $(wc -l < "$arq")"
git diff --stat=120 "$de" "$ate"
