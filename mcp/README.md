# MCP do Pier

Servidor [MCP](https://modelcontextprotocol.io) que conecta o Claude, ou outra IA compatível, ao seu painel Pier.
Com ele a IA consulta projetos, serviços, logs e bancos, publica versões e altera configurações.

Ele roda na sua máquina e fala com a API do Pier. Não é preciso instalar nada no servidor.

## Regras de perfil

A IA age como **o dono do token**. Cada pessoa deve usar o próprio token.

| Perfil | O que a IA pode fazer |
|---|---|
| Owner ou admin global | Tudo abaixo, em todos os projetos; criar projetos; ver contêineres e os logs deles |
| Admin ou editor do projeto | Consultar, publicar, reiniciar, reverter, alterar variáveis e domínios, fazer backup, executar SQL |
| Viewer do projeto | Só consultar: serviços, histórico e logs de deploy, domínios, backups, tabelas |
| Sem papel no projeto | O projeto não aparece |

- A IA só recebe as ferramentas que servem para o perfil. Quem é apenas viewer não vê as de alteração.
- A cada chamada, o Pier confere de novo o papel naquele projeto. Quem é editor em um projeto e viewer em outro só altera o primeiro.
- Se o seu perfil mudar, peça à IA para "ver meu perfil no Pier" ou reinicie a conexão.

O MCP não tem ferramentas para excluir serviços, projetos ou backups, restaurar backup, nem gerenciar usuários e tokens. Faça isso no painel. Atenção: um editor ainda pode apagar dados com SQL.

## Instalar

Requer o [Bun](https://bun.sh) 1.2 ou mais novo.

1. Nesta pasta (`mcp/`), rode `bun install`.
2. No painel, com o **seu** usuário, abra **Pacotes → Gerenciar tokens** e crie um token. Ele começa com `pier_npm_` e aparece uma única vez. Trate-o como senha: ele vale para toda a API, com as suas permissões, até ser revogado.
3. Configure o seu cliente, como abaixo.

| Variável | Uso |
|---|---|
| `PIER_URL` | Endereço do painel, por exemplo `https://painel.exemplo.com:8443` |
| `PIER_TOKEN` | O token criado acima |
| `PIER_READ_ONLY` | Opcional. Com `1`, só há ferramentas de consulta, qualquer que seja o perfil |

### Claude Desktop, Cursor e outros clientes com `mcpServers`

No Claude Desktop: **Configurações → Desenvolvedor → Editar configuração**. No Cursor: `~/.cursor/mcp.json`.

```json
{
  "mcpServers": {
    "pier": {
      "command": "bun",
      "args": ["C:/caminho/para/pier/mcp/index.js"],
      "env": {
        "PIER_URL": "https://painel.exemplo.com:8443",
        "PIER_TOKEN": "pier_npm_..."
      }
    }
  }
}
```

Reinicie o aplicativo depois de salvar. Não coloque esse arquivo no Git.

### Claude Code

```bash
claude mcp add pier --scope user -e PIER_URL=https://painel.exemplo.com:8443 -e PIER_TOKEN=pier_npm_... -- bun C:/caminho/para/pier/mcp/index.js
```

### Outras IAs

Serve qualquer cliente que inicie servidores MCP locais (stdio): comando `bun`, argumento o caminho de `index.js`, e as variáveis acima.
Clientes que só aceitam um endereço na web, como o claude.ai e o ChatGPT no navegador, ainda não são atendidos.

## Certificado autoassinado

O painel começa com um certificado que o Bun não reconhece. O melhor é usar um domínio com certificado válido.
Se não for possível, copie o certificado do servidor (`/opt/pier/data/tls/cert.pem` na instalação padrão) e acrescente em `env`:

```json
"NODE_EXTRA_CA_CERTS": "C:/caminho/para/cert.pem"
```

Copie só o `cert.pem`, nunca o `key.pem`. O endereço em `PIER_URL` precisa constar no certificado: o domínio do painel ou o IP principal do servidor.

## Testar

`bun test` inicia o servidor com um cliente MCP e um Pier simulado, e confere as regras de perfil.
