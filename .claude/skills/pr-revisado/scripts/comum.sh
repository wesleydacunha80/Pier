# Funções comuns; use com `source`. Nada aqui altera o repositório.
BASE=main
GH=$(command -v gh || true)
if [ -z "$GH" ]; then
  # winget instala o gh fora do PATH do Git Bash.
  for g in "${LOCALAPPDATA:-}"/Microsoft/WinGet/Packages/GitHub.cli_*/bin/gh.exe "${PROGRAMFILES:-}/GitHub CLI/gh.exe"; do
    [ -f "$g" ] && GH=$(cygpath -m "$g" 2>/dev/null || echo "$g") && break
  done
fi
# Caminho no formato C:/.../gh.exe, que serve no Bash e no PowerShell.
if [ -n "$GH" ] && command -v cygpath >/dev/null; then
  [ -f "$GH.exe" ] && GH="$GH.exe"
  GH=$(cygpath -m "$GH")
fi
# O repositório é sempre o `origin`. Num fork, o gh sem -R abriria o PR no projeto original.
REPO=$(git remote get-url origin 2>/dev/null | sed -E 's#^(https://([^@/]*@)?github\.com/|git@github\.com:)##; s#\.git$##')
TRABALHO="$(git rev-parse --absolute-git-dir 2>/dev/null)/pr-revisado"
gh_() { "$GH" "$@" | tr -d '\r'; }
