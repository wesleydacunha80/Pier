---
name: pr-revisado
description: Abre um pull request com o trabalho atual, manda um subagente revisar, outro corrigir o que for falha, repete até não sobrar nada e mescla na main.
argument-hint: "[o que entra no PR, ou número de um PR já aberto] [sem merge]"
disable-model-invocation: true
shell: bash
---

# PR revisado, corrigido e mesclado

Pedido: $ARGUMENTS

Estado do repositório agora:

!`bash "${CLAUDE_SKILL_DIR}/scripts/estado.sh"`

Você coordena; quem revisa e quem corrige são subagentes, para que a revisão não herde as suas conclusões e os diffs não encham esta conversa. Chamar esta skill autoriza commit, push da branch, PR e merge **deste** trabalho, e nada além dele. Se o pedido disser "sem merge", pare no passo 5.

Os scripts ficam em `${CLAUDE_SKILL_DIR}/scripts`. Use o caminho do `gh` mostrado acima e **sempre** `-R <repositório>`: este repositório é um fork e, sem isso, o PR iria para o projeto original.

## 1. Preparar a branch

- Se o pedido é o número de um PR: confira que ele está aberto e vai para a `main`, vá para a branch dele e pule para o passo 3.
- Estando na `main` ou em HEAD solta, crie uma branch com nome curto a partir de onde está. Evite o prefixo `teste-`, que faz o CI gerar também o binário ARM e demora mais; use-o só se o usuário quiser testar num servidor.
- Inclua só os arquivos deste trabalho, um por um (`git add <arquivo>`), nunca `git add -A` nem `git add .`. Arquivo novo: olhe o que é antes. Não inclua `.env`, chaves, dumps nem qualquer coisa com segredo. Alteração que não parece deste trabalho pode ser de outra sessão: deixe onde está e avise.
- Sem nada para enviar, diga isso e pare.
- Se a `main` do GitHub está à frente, junte-a à branch (`git merge origin/main`) e resolva os conflitos preservando os dois lados.
- Mudança visível para quem usa: linha em `CHANGELOG.md`, em `## [Unreleased]`. Texto novo na tela: os 8 arquivos de `crates/pier-core/locales/`. Só mude o número da versão se o usuário pediu para lançar.

## 2. Abrir o PR

Commit, push da branch (nunca com force) e `gh pr create -R <repositório> --base main --head <branch>`, com o que muda, por quê e como foi testado. Já existindo PR aberto da branch, use-o.

## 3. Revisar e testar ao mesmo tempo

Na mesma mensagem, para um não esperar o outro:

- Em segundo plano, `esperar-ci.sh <sha completo>`: formatação, clippy e testes rodam no GitHub a cada push fora da `main`. Se houver `cargo` nesta máquina, rode `cargo fmt --all` antes do commit.
- `preparar-diff.sh` e, com o caminho que ele mostrar, o subagente `pr-revisor`. Passe só: caminho do diff, commit, objetivo da mudança em uma ou duas frases. Não passe suas suspeitas nem sua opinião.
- Diff com mais de umas 2.500 linhas: até 3 `pr-revisor` em paralelo, cada um com uma lista de arquivos por área; todos recebem o diff inteiro para consultar.

Não acompanhe por consulta repetida: você é avisado quando cada um termina.

## 4. Corrigir até não sobrar falha

Falha = achado do revisor ou teste que não passou. Enquanto houver:

1. Mande **todas** de uma vez a um `pr-corretor`, com o texto do revisor sem resumir e o log do que falhou. Ele confirma cada uma antes de mexer e pode contestar com prova. Não edite os mesmos arquivos enquanto ele trabalha.
2. Leia `git diff`: só pode haver o que as falhas pedem. Desfaça o que sobrar, só se foi ele quem mudou. Commit e push.
3. Repita os testes e, ao mesmo tempo, rode `preparar-diff.sh <commit da revisão anterior>` e mande o resultado ao **mesmo** revisor com `SendMessage` (ele já conhece o código): conferir as correções, julgar as contestações e procurar falha nova no que mudou. Sem `SendMessage`, abra um `pr-revisor` novo com os achados anteriores.

Se a mesma falha voltar depois de uma correção, chame o próximo `pr-corretor` com `model: opus`. Depois de 4 rodadas, ou se a falha depende de uma decisão do usuário, pare **sem mesclar** e explique o que falta.

Não vale para terminar: apagar ou afrouxar teste, desligar regra de lint, ignorar erro, mudar o CI para passar.

## 5. Conferir

Só siga com tudo isto valendo para o **mesmo commit**, o último: revisor respondeu `SEM FALHAS`, o CI terminou em `CI OK` (`SEM CI` não serve aqui), e `conferir-merge.sh <PR> <commit>` respondeu `PRONTO`. Se ele disser que a `main` andou, junte-a à branch e volte ao passo 3 com o diff desde o commit já revisado.

## 6. Mesclar

Rode, tal como está, o comando que `conferir-merge.sh` mostrou. Ele só mescla se o PR ainda estiver no commit revisado.

O modo automático pode bloquear o merge de um PR que nenhuma pessoa aprovou. Se bloquear, **não tente outro caminho** (outro comando, push direto na `main`, aprovar o próprio PR): diga que está tudo pronto, dê o link do PR e o comando num bloco `powershell` (com `& ` antes do caminho do `gh`) e pergunte se o usuário quer mesclar.

Depois do merge: `git fetch`; se a pasta estiver limpa e a `main` não estiver aberta em outra pasta de trabalho, `git switch main && git pull --ff-only`. Entrar na `main` publica o build `latest`, que os painéis deste fork oferecem para instalar, e uma versão nova se o número mudou: acompanhe com `esperar-ci.sh <commit do merge>` em segundo plano e avise se falhar.

## Resposta final

Curta: link do PR, o que entrou, falhas achadas e corrigidas, contestações aceitas, o que foi testado e o que não foi, e se mesclou. Não diga que passou algo que não rodou.
