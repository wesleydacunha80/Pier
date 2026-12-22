//! What an AI client can do in Pier. Each tool is one or two calls to Pier's
//! own API made as the connected user.
//!
//! There is deliberately no tool to delete services, projects or backups, to
//! restore a backup, or to manage people and tokens.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use axum::http::Method;
use serde_json::{json, Map, Value};

use super::server::{Caller, Level};
use crate::auth::rbac::membership;

const MAX_TEXT: usize = 60_000;

pub struct Tool {
    pub name: &'static str,
    title: &'static str,
    description: &'static str,
    /// The lowest level that is offered the tool.
    needs: Level,
    /// Changes something in Pier.
    pub write: bool,
    /// Can interrupt a service or lose data.
    destructive: bool,
    properties: Value,
    required: &'static [&'static str],
}

impl Tool {
    pub fn offered_to(&self, caller: &Caller) -> bool {
        caller.level >= self.needs && !(self.write && caller.read_only)
    }

    pub fn describe(&self) -> Value {
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": self.properties,
                "required": self.required,
                "additionalProperties": false,
            },
            "annotations": {
                "title": self.title,
                "readOnlyHint": !self.write,
                "destructiveHint": self.destructive,
                "openWorldHint": true,
            },
        })
    }
}

// ── Definitions ─────────────────────────────────────────────────────

fn text(description: &str) -> Value {
    json!({ "type": "string", "description": description })
}

fn number(description: &str, min: i64, max: i64, default: i64) -> Value {
    json!({
        "type": "integer",
        "description": description,
        "minimum": min,
        "maximum": max,
        "default": default,
    })
}

fn flag(description: &str, default: bool) -> Value {
    json!({ "type": "boolean", "description": description, "default": default })
}

fn text_map(description: &str) -> Value {
    json!({
        "type": "object",
        "description": description,
        "additionalProperties": { "type": "string" },
    })
}

fn service_id() -> Value {
    text("Id do serviço (de pier_list_services)")
}

fn project_id() -> Value {
    text("Id do projeto (de pier_list_projects)")
}

fn database() -> Value {
    text("Nome do banco; omita para usar o padrão do serviço")
}

fn schema() -> Value {
    text("Schema da tabela; em MySQL é o nome do banco")
}

fn tool(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    properties: Value,
    required: &'static [&'static str],
) -> Tool {
    Tool {
        name,
        title,
        description,
        needs: Level::Viewer,
        write: false,
        destructive: false,
        properties,
        required,
    }
}

impl Tool {
    fn needs(mut self, level: Level) -> Self {
        self.needs = level;
        self
    }

    fn writes(mut self) -> Self {
        self.write = true;
        self
    }

    fn destructive(mut self) -> Self {
        self.write = true;
        self.destructive = true;
        self
    }
}

pub fn all() -> Vec<Tool> {
    vec![
        tool(
            "pier_whoami",
            "Ver meu perfil no Pier",
            "Mostra quem conectou, o papel global e o papel em cada projeto.",
            json!({}),
            &[],
        ),
        tool(
            "pier_list_projects",
            "Listar projetos",
            "Lista os projetos que o perfil pode ver.",
            json!({}),
            &[],
        ),
        tool(
            "pier_get_project",
            "Ver projeto",
            "Detalhes de um projeto e o estado dos seus serviços.",
            json!({ "project_id": project_id() }),
            &["project_id"],
        ),
        tool(
            "pier_list_services",
            "Listar serviços",
            "Lista aplicações, bancos e stacks com id, estado e domínio. live_problem indica contêiner reiniciando ou parado.",
            json!({
                "project_id": project_id(),
                "search": text("Trecho do nome, imagem ou domínio"),
            }),
            &[],
        ),
        tool(
            "pier_get_service",
            "Ver serviço",
            "Detalhes de um serviço: imagem, portas, compose, contêiner, rede e opções de deploy. O compose e a configuração de cluster podem ter senhas e vêm ocultos; reveal traz os reais: só use se a pessoa pedir. reveal exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "reveal": flag("Trazer os valores reais", false),
            }),
            &["service_id"],
        ),
        tool(
            "pier_service_action",
            "Iniciar, parar, reiniciar ou reimplantar serviço",
            "Executa uma ação no serviço. stop tira o serviço do ar; restart e redeploy podem causar uma breve indisponibilidade. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "action": { "type": "string", "enum": ["start", "stop", "restart", "redeploy"] },
            }),
            &["service_id", "action"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_create_service",
            "Criar serviço",
            "Cria e publica um serviço a partir de um modelo do catálogo. Veja antes os campos do modelo com pier_get_template. Exige editor no projeto; sem project_id, só admin global.",
            json!({
                "template_id": text("Id do modelo, por exemplo postgresql, docker-compose ou git-public"),
                "name": text("Nome do serviço"),
                "project_id": project_id(),
                "config": text_map("Valores dos campos do modelo, por chave"),
            }),
            &["template_id", "name"],
        )
        .needs(Level::Editor)
        .writes(),
        tool(
            "pier_create_project",
            "Criar projeto",
            "Cria um projeto vazio. Só owner ou admin global.",
            json!({
                "name": text("Nome do projeto"),
                "description": text("Descrição do projeto"),
            }),
            &["name"],
        )
        .needs(Level::Admin)
        .writes(),
        tool(
            "pier_list_templates",
            "Listar modelos do catálogo",
            "Lista os modelos que podem virar serviço (bancos, aplicações, Git, compose).",
            json!({
                "search": text("Trecho do nome"),
                "category": text("Categoria do catálogo"),
            }),
            &[],
        ),
        tool(
            "pier_get_template",
            "Ver modelo do catálogo",
            "Campos, versões e portas de um modelo, para preencher config em pier_create_service.",
            json!({ "template_id": text("Id do modelo (de pier_list_templates)") }),
            &["template_id"],
        ),
        tool(
            "pier_deploy",
            "Publicar do Git",
            "Inicia um deploy de um serviço ligado ao Git e devolve o deployment_id. Para serviço sem Git use pier_service_action com redeploy. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "branch": text("Padrão: a branch configurada no serviço"),
                "message": text("Descrição que aparece no histórico"),
            }),
            &["service_id"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_list_deployments",
            "Ver histórico de deploys",
            "Últimos deploys do Git de um serviço, do mais novo ao mais antigo.",
            json!({
                "service_id": service_id(),
                "limit": number("Quantos trazer", 1, 50, 10),
            }),
            &["service_id"],
        ),
        tool(
            "pier_get_deployment",
            "Ver deploy e log de build",
            "Estado de um deploy e o final do log de build. Use para acompanhar ou investigar uma falha.",
            json!({
                "service_id": service_id(),
                "deployment_id": text("Id do deploy"),
                "log_chars": number("Quanto do final do log trazer", 500, 50_000, 15_000),
            }),
            &["service_id", "deployment_id"],
        ),
        tool(
            "pier_get_operation_logs",
            "Ver log das operações do serviço",
            "Saída das últimas operações (criar, iniciar, reiniciar, reimplantar), inclusive de serviços sem Git.",
            json!({
                "service_id": service_id(),
                "limit": number("Quantas trazer", 1, 20, 3),
            }),
            &["service_id"],
        ),
        tool(
            "pier_cancel_deployment",
            "Cancelar deploy",
            "Marca como cancelado um deploy em andamento. Exige editor no projeto.",
            json!({ "service_id": service_id(), "deployment_id": text("Id do deploy") }),
            &["service_id", "deployment_id"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_rollback",
            "Voltar à versão anterior",
            "Troca a versão no ar pela anterior. Exige editor no projeto.",
            json!({ "service_id": service_id() }),
            &["service_id"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_get_env",
            "Ver variáveis de ambiente",
            "Lista as variáveis do serviço. Os valores vêm ocultos; reveal traz os reais, que podem ser senhas: só use se a pessoa pedir. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "reveal": flag("Trazer os valores reais", false),
            }),
            &["service_id"],
        )
        .needs(Level::Editor),
        tool(
            "pier_update_env",
            "Alterar variáveis de ambiente",
            "Define ou remove só as variáveis informadas e mantém as outras. Só valem no contêiner após reimplantar: passe redeploy para fazer isso já. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "set": text_map("Variáveis a criar ou alterar"),
                "remove": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Nomes a remover",
                },
                "redeploy": flag("Reimplantar em seguida", false),
            }),
            &["service_id"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_list_domains",
            "Listar domínios",
            "Domínios com estado do SSL e do DNS.",
            json!({ "service_id": service_id() }),
            &[],
        ),
        tool(
            "pier_add_domain",
            "Adicionar domínio",
            "Cadastra um domínio no serviço, ainda inativo. Ative com pier_set_domain_active quando o DNS apontar para o servidor. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "domain": text("Por exemplo app.exemplo.com ou app.exemplo.com/api"),
                "compose_service": text("Em stacks compose, qual serviço recebe o tráfego"),
            }),
            &["service_id", "domain"],
        )
        .needs(Level::Editor)
        .writes(),
        tool(
            "pier_set_domain_active",
            "Ativar ou desativar domínio",
            "Ativar publica a rota e pede o certificado SSL; desativar tira o domínio do ar. Exige editor no projeto.",
            json!({
                "domain_id": text("Id de pier_list_domains"),
                "active": { "type": "boolean" },
            }),
            &["domain_id", "active"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_list_backups",
            "Listar backups",
            "Backups feitos e agendamentos de um serviço.",
            json!({ "service_id": service_id() }),
            &["service_id"],
        ),
        tool(
            "pier_trigger_backup",
            "Fazer backup agora",
            "Inicia um backup do banco. O serviço precisa ter um agendamento configurado. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "database_name": text("Omita para o servidor inteiro"),
            }),
            &["service_id"],
        )
        .needs(Level::Editor)
        .writes(),
        tool(
            "pier_db_list_tables",
            "Listar bancos e tabelas",
            "Bancos do serviço e tabelas do banco escolhido. PostgreSQL, MySQL e MariaDB.",
            json!({ "service_id": service_id(), "database": database() }),
            &["service_id"],
        ),
        tool(
            "pier_db_describe_table",
            "Ver estrutura da tabela",
            "Colunas, chave primária e índices.",
            json!({
                "service_id": service_id(),
                "database": database(),
                "schema": schema(),
                "table": text("Nome da tabela"),
            }),
            &["service_id", "schema", "table"],
        ),
        tool(
            "pier_db_read_rows",
            "Ler linhas da tabela",
            "Lê linhas de uma tabela, com paginação e ordenação.",
            json!({
                "service_id": service_id(),
                "database": database(),
                "schema": schema(),
                "table": text("Nome da tabela"),
                "limit": number("Quantas linhas", 1, 200, 50),
                "offset": number("Quantas linhas pular", 0, i64::from(i32::MAX), 0),
                "sort": text("Coluna para ordenar"),
                "dir": { "type": "string", "enum": ["asc", "desc"] },
            }),
            &["service_id", "schema", "table"],
        ),
        tool(
            "pier_db_run_sql",
            "Executar SQL",
            "Executa uma instrução SQL, inclusive de escrita, sem desfazer. O Pier registra quem executou. Confirme com a pessoa antes de alterar dados. Exige editor no projeto.",
            json!({
                "service_id": service_id(),
                "database": database(),
                "sql": text("A instrução SQL"),
            }),
            &["service_id", "sql"],
        )
        .needs(Level::Editor)
        .destructive(),
        tool(
            "pier_server_status",
            "Ver servidores e uso de recursos",
            "Servidores cadastrados e CPU, memória e disco do servidor principal.",
            json!({}),
            &[],
        ),
        tool(
            "pier_list_containers",
            "Listar contêineres",
            "Contêineres Docker do servidor principal. Só owner ou admin global.",
            json!({
                "service_id": service_id(),
                "all": flag("Inclui os parados", true),
            }),
            &[],
        )
        .needs(Level::Admin),
        tool(
            "pier_container_logs",
            "Ver log do contêiner",
            "Últimas linhas do log da aplicação em execução. Só owner ou admin global.",
            json!({
                "container": text("Nome ou id (de pier_list_containers, ou container_name de pier_get_service)"),
                "lines": number("Quantas linhas", 1, 2000, 200),
            }),
            &["container"],
        )
        .needs(Level::Admin),
    ]
}

// ── Arguments ───────────────────────────────────────────────────────

/// The arguments of a call. Empty text counts as not given.
pub struct Args<'a>(pub &'a Value);

impl Args<'_> {
    fn opt(&self, key: &str) -> Option<&str> {
        self.0[key].as_str().filter(|s| !s.is_empty())
    }

    fn str(&self, key: &str) -> Result<&str, String> {
        self.opt(key)
            .ok_or_else(|| format!("Falta o parâmetro {key} (texto)."))
    }

    fn int(&self, key: &str, min: i64, max: i64, default: i64) -> Result<i64, String> {
        let value = &self.0[key];
        if value.is_null() {
            return Ok(default);
        }
        value
            .as_i64()
            .filter(|n| (min..=max).contains(n))
            .ok_or_else(|| format!("{key} precisa ser um número inteiro de {min} a {max}."))
    }

    fn bool(&self, key: &str, default: bool) -> Result<bool, String> {
        match &self.0[key] {
            Value::Null => Ok(default),
            Value::Bool(b) => Ok(*b),
            _ => Err(format!("{key} precisa ser true ou false.")),
        }
    }

    fn map(&self, key: &str) -> Result<BTreeMap<String, String>, String> {
        let bad = || format!("{key} precisa ser um objeto com valores de texto.");
        match &self.0[key] {
            Value::Null => Ok(BTreeMap::new()),
            Value::Object(o) => o
                .iter()
                .map(|(k, v)| match v {
                    Value::String(s) => Ok((k.clone(), s.clone())),
                    Value::Number(_) | Value::Bool(_) => Ok((k.clone(), v.to_string())),
                    _ => Err(bad()),
                })
                .collect(),
            _ => Err(bad()),
        }
    }

    fn list(&self, key: &str) -> Result<Vec<String>, String> {
        let bad = || format!("{key} precisa ser uma lista de textos.");
        match &self.0[key] {
            Value::Null => Ok(Vec::new()),
            Value::Array(items) => items
                .iter()
                .map(|v| v.as_str().map(str::to_string).ok_or_else(bad))
                .collect(),
            _ => Err(bad()),
        }
    }

    /// The given text arguments as query parameters.
    fn query<'k>(&self, keys: &[&'k str]) -> Vec<(&'k str, String)> {
        keys.iter()
            .filter_map(|k| Some((*k, self.opt(k)?.to_string())))
            .collect()
    }
}

/// A path from its segments, each escaped so that an id can never change the
/// route.
fn route(segments: &[&str]) -> Result<String, String> {
    let mut path = String::new();
    for s in segments {
        if matches!(*s, "" | "." | "..") {
            return Err(format!("Identificador inválido: \"{s}\""));
        }
        path.push('/');
        path.push_str(&urlencoding::encode(s));
    }
    Ok(path)
}

// ── Calls ───────────────────────────────────────────────────────────

pub async fn call(c: &Caller, name: &str, a: Args<'_>) -> Result<Value, String> {
    match name {
        "pier_whoami" => whoami(c).await,
        "pier_list_projects" => c.get("/projects").await,
        "pier_get_project" => c.get(&route(&["projects", a.str("project_id")?])?).await,
        "pier_list_services" => list_services(c, &a).await,
        "pier_get_service" => get_service(c, &a).await,
        "pier_service_action" => {
            let action = a.str("action")?;
            if !["start", "stop", "restart", "redeploy"].contains(&action) {
                return Err("action precisa ser start, stop, restart ou redeploy.".into());
            }
            let path = route(&["resources", a.str("service_id")?, action])?;
            c.api(Method::POST, &path, &[], None).await
        }
        "pier_create_service" => {
            let body = json!({
                "catalog_id": a.str("template_id")?,
                "name": a.str("name")?,
                "project_id": a.opt("project_id"),
                "config": a.map("config")?,
            });
            c.post("/resources", body).await
        }
        "pier_create_project" => {
            let body = json!({
                "name": a.str("name")?,
                "description": a.opt("description").unwrap_or(""),
            });
            c.post("/projects", body).await
        }
        "pier_list_templates" => {
            let query = a.query(&["search", "category"]);
            let found = c.api(Method::GET, "/catalog", &query, None).await?;
            Ok(items(found)
                .map(|t| {
                    json!({
                        "id": t["id"],
                        "name": t["name"],
                        "description": t["description"],
                        "category": t["category"],
                    })
                })
                .collect())
        }
        "pier_get_template" => c.get(&route(&["catalog", a.str("template_id")?])?).await,
        "pier_deploy" => {
            let path = route(&["services", a.str("service_id")?, "deploy"])?;
            let mut body = Map::new();
            for (key, value) in a.query(&["branch", "message"]) {
                body.insert(key.to_string(), value.into());
            }
            c.post(&path, body.into()).await
        }
        "pier_list_deployments" => {
            let limit = a.int("limit", 1, 50, 10)? as usize;
            let path = route(&["resources", a.str("service_id")?, "deployments"])?;
            Ok(items(c.get(&path).await?).take(limit).collect())
        }
        "pier_get_deployment" => {
            let max = a.int("log_chars", 500, 50_000, 15_000)? as usize;
            let mut deployment = c.get(&deployment_path(&a)?).await?;
            shorten(&mut deployment, "build_log", max);
            Ok(deployment)
        }
        "pier_get_operation_logs" => {
            let limit = a.int("limit", 1, 20, 3)? as usize;
            let path = route(&["resources", a.str("service_id")?, "deployment-logs"])?;
            Ok(items(c.get(&path).await?)
                .take(limit)
                .map(|mut log| {
                    shorten(&mut log, "output", 40_000 / limit);
                    log
                })
                .collect())
        }
        "pier_cancel_deployment" => {
            let path = format!("{}/cancel", deployment_path(&a)?);
            c.api(Method::POST, &path, &[], None).await
        }
        "pier_rollback" => {
            let path = route(&["resources", a.str("service_id")?, "rollback"])?;
            c.api(Method::POST, &path, &[], None).await
        }
        "pier_get_env" => get_env(c, &a).await,
        "pier_update_env" => update_env(c, &a).await,
        "pier_list_domains" => {
            let service = a.opt("service_id");
            Ok(items(c.get("/domains").await?)
                .filter(|d| service.is_none() || d["service_id"].as_str() == service)
                .collect())
        }
        "pier_add_domain" => {
            let body = json!({
                "service_id": a.str("service_id")?,
                "domain": a.str("domain")?,
                "compose_service": a.opt("compose_service"),
            });
            c.post("/domains", body).await
        }
        "pier_set_domain_active" => {
            let Value::Bool(active) = a.0["active"] else {
                return Err("active precisa ser true ou false.".into());
            };
            let action = if active { "activate" } else { "deactivate" };
            let path = route(&["domains", a.str("domain_id")?, action])?;
            c.api(Method::POST, &path, &[], None).await
        }
        "pier_list_backups" => {
            let id = a.str("service_id")?;
            let backups = c.get(&route(&["resources", id, "backups"])?).await?;
            let schedules = c
                .get(&route(&["resources", id, "backup-schedules"])?)
                .await?;
            Ok(json!({ "backups": backups, "schedules": schedules }))
        }
        "pier_trigger_backup" => {
            let path = route(&["resources", a.str("service_id")?, "backups", "trigger"])?;
            let query = a.query(&["database_name"]);
            c.api(Method::POST, &path, &query, None).await
        }
        "pier_db_list_tables" => {
            let id = a.str("service_id")?;
            let databases = c
                .get(&route(&["resources", id, "db-browser", "databases"])?)
                .await?;
            let path = route(&["resources", id, "db-browser", "objects"])?;
            let query = a.query(&["database"]);
            let mut out = c.api(Method::GET, &path, &query, None).await?;
            if let Some(o) = out.as_object_mut() {
                o.insert("engine".into(), databases["engine"].clone());
                o.insert("databases".into(), databases["databases"].clone());
            }
            Ok(out)
        }
        "pier_db_describe_table" => {
            let path = route(&["resources", a.str("service_id")?, "db-browser", "structure"])?;
            let query = a.query(&["database", "schema", "table"]);
            c.api(Method::GET, &path, &query, None).await
        }
        "pier_db_read_rows" => {
            let path = route(&["resources", a.str("service_id")?, "db-browser", "rows"])?;
            let mut query = a.query(&["database", "schema", "table", "sort", "dir"]);
            query.push(("limit", a.int("limit", 1, 200, 50)?.to_string()));
            let offset = a.int("offset", 0, i64::from(i32::MAX), 0)?;
            query.push(("offset", offset.to_string()));
            c.api(Method::GET, &path, &query, None).await
        }
        "pier_db_run_sql" => {
            let path = route(&["resources", a.str("service_id")?, "db-browser", "query"])?;
            let body = json!({ "database": a.opt("database"), "sql": a.str("sql")? });
            c.post(&path, body).await
        }
        "pier_server_status" => {
            let servers = c.get("/servers").await?;
            let metrics = c.get("/system/metrics").await?;
            Ok(json!({ "servers": servers, "main_server_metrics": metrics }))
        }
        "pier_list_containers" => list_containers(c, &a).await,
        "pier_container_logs" => {
            let path = route(&["containers", a.str("container")?, "logs"])?;
            let query = [
                ("tail", a.int("lines", 1, 2000, 200)?.to_string()),
                ("timestamps", "true".to_string()),
            ];
            let log = c.api(Method::GET, &path, &query, None).await?;
            let lines: Vec<String> = items(log)
                .map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_string))
                .collect();
            Ok(match lines.join("\n") {
                l if l.is_empty() => "(sem linhas de log)".into(),
                l => tail(&l, MAX_TEXT - 200).into(),
            })
        }
        _ => Err("Ferramenta desconhecida.".into()),
    }
}

async fn whoami(c: &Caller) -> Result<Value, String> {
    let projects = c.get("/projects").await?;
    let roles: BTreeMap<String, String> = {
        let db = c.state.db.lock().map_err(|_| "Erro interno do Pier")?;
        membership::list_for_user(&db, &c.user.id)
            .map_err(|_| "Erro interno do Pier")?
            .into_iter()
            .map(|m| (m.project_id, m.role.as_str().to_string()))
            .collect()
    };
    let projects: Value = items(projects)
        .map(|p| {
            let role = if c.level == Level::Admin {
                "admin"
            } else {
                p["id"]
                    .as_str()
                    .and_then(|id| roles.get(id))
                    .map_or("viewer", String::as_str)
            };
            json!({ "id": p["id"], "name": p["name"], "role": role })
        })
        .collect();
    Ok(json!({
        "username": c.user.username,
        "global_role": c.user.global_role.as_str(),
        "projects": projects,
        "read_only_connection": c.read_only,
    }))
}

async fn list_services(c: &Caller, a: &Args<'_>) -> Result<Value, String> {
    let project = a.opt("project_id");
    let term = a.opt("search").map(str::to_lowercase);
    Ok(items(c.get("/resources").await?)
        .filter(|s| project.is_none() || s["project_id"].as_str() == project)
        .filter(|s| {
            term.as_ref().is_none_or(|t| {
                ["name", "image", "primary_domain"]
                    .iter()
                    .filter_map(|k| s[*k].as_str())
                    .any(|v| v.to_lowercase().contains(t))
            })
        })
        .map(|s| without(s, "icon"))
        .collect())
}

/// Whether the real values were asked for, which a read-only connection is
/// never given.
fn reveal(c: &Caller, a: &Args<'_>) -> Result<bool, String> {
    let reveal = a.bool("reveal", false)?;
    if reveal && c.read_only {
        return Err("Esta conexão é só para consulta e não mostra senhas.".into());
    }
    Ok(reveal)
}

async fn get_service(c: &Caller, a: &Args<'_>) -> Result<Value, String> {
    let id = a.str("service_id")?;
    let reveal = reveal(c, a)?;
    let mut service = c.get(&route(&["resources", id])?).await?;
    if reveal {
        // Same requirement as pier_get_env: Pier refuses this below editor.
        c.get(&route(&["resources", id, "env"])?).await?;
        return Ok(service);
    }
    for key in ["compose_content", "cluster_config_json"] {
        if service[key].as_str().is_some_and(|s| !s.is_empty()) {
            service[key] = "(oculto)".into();
        }
    }
    // An address may carry a token: https://user:token@host/repo
    if service["git_repo_url"]
        .as_str()
        .is_some_and(|url| url.contains("://") && url.contains('@'))
    {
        service["git_repo_url"] = "(oculto)".into();
    }
    Ok(service)
}

/// A lock of its own for each service, so that two changes to the same
/// variables wait for each other instead of one undoing the other.
fn env_lock(service: &str) -> Arc<tokio::sync::Mutex<()>> {
    type Locks = HashMap<String, Arc<tokio::sync::Mutex<()>>>;
    static LOCKS: LazyLock<Mutex<Locks>> = LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(service.to_string()).or_default().clone()
}

async fn get_env(c: &Caller, a: &Args<'_>) -> Result<Value, String> {
    let reveal = reveal(c, a)?;
    let mut env = c
        .get(&route(&["resources", a.str("service_id")?, "env"])?)
        .await?;
    if !reveal {
        if let Some(vars) = env.as_object_mut() {
            for value in vars.values_mut().filter(|v| v.as_str() != Some("")) {
                *value = "(oculto)".into();
            }
        }
    }
    Ok(env)
}

async fn update_env(c: &Caller, a: &Args<'_>) -> Result<Value, String> {
    let set = a.map("set")?;
    let remove = a.list("remove")?;
    let redeploy = a.bool("redeploy", false)?;
    if set.is_empty() && remove.is_empty() {
        return Err("Informe set ou remove.".into());
    }
    // Pier restores keys with lowercase letters: they are template settings.
    let locked: Vec<&String> = remove
        .iter()
        .filter(|k| k.chars().any(|ch| ch.is_ascii_lowercase()))
        .collect();
    if !locked.is_empty() {
        return Err(format!(
            "O Pier não permite remover campos do modelo (com letras minúsculas): {locked:?}"
        ));
    }
    let id = a.str("service_id")?;
    let path = route(&["resources", id, "env"])?;
    let lock = env_lock(id);
    let _turn = lock.lock().await;
    // The API replaces the whole map, so start from what is stored.
    let mut env = match c.get(&path).await? {
        Value::Object(env) => env,
        _ => return Err("O Pier devolveu uma resposta inesperada.".into()),
    };
    for key in &remove {
        if env.remove(key).is_none() {
            return Err(format!("Variável não encontrada: {key}"));
        }
    }
    let changed: Vec<String> = set.keys().cloned().collect();
    for (key, value) in set {
        env.insert(key, value.into());
    }
    let body = json!({ "env": env, "redeploy": redeploy });
    c.api(Method::PUT, &path, &[], Some(body)).await?;
    Ok(json!({ "ok": true, "changed": changed, "removed": remove, "redeploy": redeploy }))
}

async fn list_containers(c: &Caller, a: &Args<'_>) -> Result<Value, String> {
    let query = [("all", a.bool("all", true)?.to_string())];
    let service = match a.opt("service_id") {
        Some(id) => Some(c.get(&route(&["resources", id])?).await?),
        None => None,
    };
    let containers = c.api(Method::GET, "/containers", &query, None).await?;
    Ok(items(containers)
        .filter(|found| {
            let Some(service) = &service else {
                return true;
            };
            // Catalog services carry no pier.service.id label; match by name.
            match found["labels"]["pier.service.id"].as_str() {
                Some(id) => a.opt("service_id") == Some(id),
                None => found["name"].is_string() && found["name"] == service["container_name"],
            }
        })
        .map(|found| without(found, "labels"))
        .collect())
}

fn deployment_path(a: &Args<'_>) -> Result<String, String> {
    route(&[
        "resources",
        a.str("service_id")?,
        "deployments",
        a.str("deployment_id")?,
    ])
}

// ── Answers ─────────────────────────────────────────────────────────

fn items(value: Value) -> std::vec::IntoIter<Value> {
    match value {
        Value::Array(items) => items.into_iter(),
        _ => Vec::new().into_iter(),
    }
}

fn without(mut value: Value, key: &str) -> Value {
    if let Some(o) = value.as_object_mut() {
        o.remove(key);
    }
    value
}

fn shorten(value: &mut Value, key: &str, max: usize) {
    if let Some(s) = value[key].as_str() {
        value[key] = tail(s, max).into();
    }
}

/// The last `max` bytes, cut at a character.
fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!(
        "[... início omitido: {start} bytes ...]\n{}",
        &text[start..]
    )
}

/// A result as the text the AI reads, capped to what it can use.
pub fn render(value: &Value) -> String {
    let mut text = match value {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    if text.len() > MAX_TEXT {
        let mut end = MAX_TEXT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let missing = text.len() - end;
        text.truncate(end);
        text.push_str(&format!(
            "\n[... resposta cortada: faltam {missing} bytes. Use filtros ou limites menores.]"
        ));
    }
    text
}

#[cfg(test)]
mod unit {
    use super::*;

    #[test]
    fn an_id_cannot_change_the_route() {
        assert_eq!(
            route(&["resources", "a/../b?x#y"]).unwrap(),
            "/resources/a%2F..%2Fb%3Fx%23y"
        );
        for bad in ["", ".", ".."] {
            assert!(route(&["resources", bad]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn long_text_is_cut_at_a_character() {
        let text = "é".repeat(100);
        assert!(tail(&text, 51).ends_with(&"é".repeat(25)));
        let long = Value::from("é".repeat(MAX_TEXT));
        assert!(render(&long).contains("resposta cortada"));
    }

    #[test]
    fn required_arguments_exist_and_names_are_unique() {
        let tools = all();
        let mut names: Vec<_> = tools.iter().map(|t| t.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), tools.len());
        for t in &tools {
            for r in t.required {
                assert!(t.properties[*r].is_object(), "{}: {r}", t.name);
            }
            assert!(!t.destructive || t.write, "{}", t.name);
        }
    }
}
