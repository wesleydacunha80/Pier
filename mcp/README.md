# MCP do Pier

Servidor [MCP](https://modelcontextprotocol.io) que conecta o Claude, ou outra IA compatível, ao seu painel Pier.
Com ele a IA consulta projetos, serviços, logs e bancos, publica versões e altera configurações.

Há duas formas de conectar, com as mesmas ferramentas e as mesmas regras de perfil:

| | Conector (dentro do Pier) | Local (esta pasta) |
|---|---|---|
| Onde funciona | claude.ai no navegador, celular, Claude Desktop, Claude Code e outros | Aplicativos do computador onde foi instalado |
| O que cada pessoa faz | Cola um endereço e entra com o usuário do Pier | Instala o Bun e cria um token |
| O painel precisa | Ser acessível pela internet, na porta 443, com domínio e certificado válido | Ser acessível do computador da pessoa |

## Conector

### Ligar (owner ou admin global)

1. Em **Proxy**, configure o domínio da plataforma e confira se o painel abre em `https://seu-dominio`, sem porta.
2. Em **Configurações → Assistentes de IA**, clique em **Ativar** e copie o endereço, como `https://seu-dominio/mcp`.

Vem desativado. Desativar corta o acesso de todas as IAs até ser ativado de novo.

### Conectar (cada pessoa)

1. No Claude, abra **Configurações → Conectores → Adicionar conector personalizado** e cole o endereço. Em planos Team e Enterprise, um proprietário da organização adiciona o conector, e depois cada pessoa clica em **Conectar**.
2. Entre no Pier com o **seu** usuário. A tela mostra o que a IA vai poder fazer e permite limitar a só consulta.
3. Clique em **Permitir**.

No Claude Code: `claude mcp add --transport http pier https://seu-dominio/mcp` e depois `/mcp` para entrar.

### Segurança

- Só permita uma conexão que você mesmo iniciou, e confira o endereço mostrado na tela.
- Cada pessoa vê e desconecta as próprias IAs em **Configurações → Assistentes de IA**. O corte é imediato, assim como o de um usuário desativado.
- Uma conexão sem uso por 30 dias precisa ser autorizada de novo.
- As alterações feitas por IA ficam na auditoria como `mcp.action`, com a ferramenta e o alvo, sem senhas nem SQL.
- O domínio da plataforma publica o painel inteiro, não só o `/mcp`. Para restringir por firewall, os servidores da IA precisam alcançar `/mcp`, `/.well-known/oauth-*`, `/oauth/register` e `/oauth/token`; as outras páginas são abertas pelo navegador da pessoa.

## Regras de perfil

A IA age como **quem conectou**: o usuário que fez login no conector ou, na forma local, o dono do token. Cada pessoa deve usar o próprio acesso.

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

## Local

Roda na sua máquina e fala com a API do Pier, sem mudar nada no servidor. Requer o [Bun](https://bun.sh) 1.2 ou mais novo.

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
Clientes que só aceitam um endereço na web, como o claude.ai no navegador, usam o conector descrito acima.

## Certificado autoassinado

O painel começa com um certificado que o Bun não reconhece. O melhor é usar um domínio com certificado válido.
Se não for possível, copie o certificado do servidor (`/opt/pier/data/tls/cert.pem` na instalação padrão) e acrescente em `env`:

```json
"NODE_EXTRA_CA_CERTS": "C:/caminho/para/cert.pem"
```

Copie só o `cert.pem`, nunca o `key.pem`. O endereço em `PIER_URL` precisa constar no certificado: o domínio do painel ou o IP principal do servidor.

## Testar

`bun test` inicia o servidor com um cliente MCP e um Pier simulado, e confere as regras de perfil.
