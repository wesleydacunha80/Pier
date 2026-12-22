// Runs the real server over stdio with the official MCP client, against a fake
// Pier that applies the same role checks as crates/pier-core/src/auth/rbac.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';

const USERS = {
  'tok-owner': { id: 'u1', username: 'dona', global_role: 'owner', roles: {} },
  'tok-editor': { id: 'u2', username: 'edita', global_role: 'user', roles: { p1: 'editor', p2: 'viewer' } },
  'tok-viewer': { id: 'u3', username: 'olha', global_role: 'user', roles: { p1: 'viewer' } },
};
const RANK = { viewer: 1, editor: 2, admin: 3 };
const SERVICES = [
  { id: 's1', project_id: 'p1', name: 'site', icon: 'x' },
  { id: 's2', project_id: 'p2', name: 'loja', icon: 'x' },
];

let http;
let url;
let calls;
let env;
const clients = [];

before(async () => {
  http = createServer(async (req, res) => {
    let raw = '';
    for await (const chunk of req) raw += chunk;
    const body = raw ? JSON.parse(raw) : undefined;
    const send = (status, data) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(data));
    };
    const { pathname, searchParams } = new URL(req.url, url);
    const path = pathname.replace('/api/v1', '');
    calls.push({ method: req.method, path, body, query: Object.fromEntries(searchParams) });

    const user = USERS[req.headers.authorization?.replace('Bearer ', '')];
    if (!user) return send(401, { error: 'Não autorizado' });
    const isAdmin = user.global_role !== 'user';
    const can = (project, min) => isAdmin || RANK[user.roles[project]] >= RANK[min];
    const sees = (project) => can(project, 'viewer');

    if (path === '/account/me') return send(200, { ...user, email: 'segredo@exemplo.com' });
    if (path === '/projects') return send(200, ['p1', 'p2'].filter(sees).map((id) => ({ id, name: id })));
    if (path === '/resources') return send(200, SERVICES.filter((s) => sees(s.project_id)));
    if (path === '/containers') {
      if (!isAdmin) return send(403, { error: 'requer admin' });
      return send(200, [
        { name: 'pier-site', labels: {} },
        { name: 'outro', labels: { 'pier.service.id': 's2' } },
      ]);
    }
    let m = path.match(/^\/projects\/(\w+)\/members$/);
    if (m) {
      return send(200, Object.values(USERS).filter((u) => u.roles[m[1]])
        .map((u) => ({ user_id: u.id, project_role: u.roles[m[1]] })));
    }
    m = path.match(/^\/(?:resources|services)\/(\w+)(?:\/(.+))?$/);
    const service = m && SERVICES.find((s) => s.id === m[1]);
    if (!service) return send(404, { error: 'não encontrado' });
    const needs = req.method === 'GET' && m[2] !== 'env' ? 'viewer' : 'editor';
    if (!can(service.project_id, needs)) return send(403, { error: `requer ${needs}` });
    if (m[2] === 'env') {
      if (req.method === 'PUT') {
        env = body.env;
        return send(200, { ok: true });
      }
      // Slow to answer, so that two changes at once would read the same map.
      const stored = env;
      await new Promise((r) => setTimeout(r, 50));
      return send(200, stored);
    }
    if (m[2]?.startsWith('deployments/')) return send(200, { status: 'failed', build_log: 'a'.repeat(2000) + 'FIM' });
    return send(200, {
      ...service,
      container_name: `pier-${service.name}`,
      compose_content: 'POSTGRES_PASSWORD: "abc123"',
      cluster_config_json: null,
      ok: true,
    });
  });
  await new Promise((r) => http.listen(0, '127.0.0.1', r));
  url = `http://127.0.0.1:${http.address().port}`;
});

after(async () => {
  await Promise.all(clients.map((c) => c.close()));
  http.close();
});

async function connect(token, extra = {}) {
  calls = [];
  env = { SENHA: 'abc123', MODO: 'prod', version: '16' };
  const client = new Client({ name: 'teste', version: '1' });
  await client.connect(
    new StdioClientTransport({
      command: process.execPath,
      args: [fileURLToPath(new URL('index.js', import.meta.url))],
      env: { PIER_URL: url, PIER_TOKEN: token, ...extra },
      stderr: 'ignore',
    }),
  );
  clients.push(client);
  return {
    client,
    names: async () => (await client.listTools()).tools.map((t) => t.name),
    call: async (name, args = {}) => {
      const r = await client.callTool({ name, arguments: args });
      return { error: r.isError ?? false, text: r.content[0].text };
    },
  };
}

test('viewer: só ferramentas de consulta', async () => {
  const names = await (await connect('tok-viewer')).names();
  assert.ok(names.includes('pier_list_services'));
  for (const n of ['pier_service_action', 'pier_get_env', 'pier_db_run_sql', 'pier_container_logs']) {
    assert.ok(!names.includes(n), n);
  }
});

test('viewer: ferramenta fora do perfil é recusada sem chegar ao Pier', async () => {
  const s = await connect('tok-viewer');
  const before = calls.length;
  const r = await s.call('pier_service_action', { service_id: 's1', action: 'stop' }).catch((e) => ({ error: true, text: e.message }));
  assert.equal(r.error, true);
  assert.equal(calls.length, before);
});

test('editor: altera no projeto em que é editor, e o Pier barra no outro', async () => {
  const s = await connect('tok-editor');
  assert.ok(!(await s.names()).includes('pier_create_project'));
  assert.equal((await s.call('pier_service_action', { service_id: 's1', action: 'restart' })).error, false);
  const denied = await s.call('pier_service_action', { service_id: 's2', action: 'restart' });
  assert.equal(denied.error, true);
  assert.match(denied.text, /Seu perfil no Pier não permite/);
});

test('owner: vê as ferramentas de administrador', async () => {
  const s = await connect('tok-owner');
  const names = await s.names();
  assert.ok(names.includes('pier_container_logs') && names.includes('pier_create_project'));
  const r = await s.call('pier_list_containers', { service_id: 's1' });
  assert.deepEqual(JSON.parse(r.text), [{ name: 'pier-site' }]);
});

test('whoami mostra os papéis, sem e-mail, e acompanha mudança de perfil', async () => {
  const s = await connect('tok-viewer');
  const r = await s.call('pier_whoami');
  assert.deepEqual(JSON.parse(r.text).projects, [{ id: 'p1', name: 'p1', role: 'viewer' }]);
  assert.doesNotMatch(r.text, /segredo@/);
  USERS['tok-viewer'].roles.p1 = 'editor';
  try {
    await s.call('pier_whoami');
    assert.ok((await s.names()).includes('pier_service_action'));
  } finally {
    USERS['tok-viewer'].roles.p1 = 'viewer';
  }
});

test('modo somente leitura esconde escrita até do owner', async () => {
  const { tools } = await (await connect('tok-owner', { PIER_READ_ONLY: '1' })).client.listTools();
  assert.ok(tools.length > 10);
  assert.ok(tools.every((t) => t.annotations.readOnlyHint));
});

test('variáveis: valores ocultos, e alterar mantém as outras', async () => {
  const s = await connect('tok-editor');
  assert.doesNotMatch((await s.call('pier_get_env', { service_id: 's1' })).text, /abc123/);
  assert.match((await s.call('pier_get_env', { service_id: 's1', reveal: true })).text, /abc123/);
  const r = await s.call('pier_update_env', { service_id: 's1', set: { NOVA: '1' }, remove: ['MODO'] });
  assert.equal(r.error, false);
  assert.deepEqual(env, { SENHA: 'abc123', version: '16', NOVA: '1' });
  assert.equal((await s.call('pier_update_env', { service_id: 's1', remove: ['version'] })).error, true);
});

test('serviço: compose oculto, e reveal exige editor', async () => {
  const viewer = await connect('tok-viewer');
  const hidden = await viewer.call('pier_get_service', { service_id: 's1' });
  assert.doesNotMatch(hidden.text, /abc123/);
  assert.equal(JSON.parse(hidden.text).compose_content, '(oculto)');
  assert.equal(JSON.parse(hidden.text).cluster_config_json, null);
  const denied = await viewer.call('pier_get_service', { service_id: 's1', reveal: true });
  assert.equal(denied.error, true);
  assert.doesNotMatch(denied.text, /abc123/);

  const editor = await connect('tok-editor');
  assert.match((await editor.call('pier_get_service', { service_id: 's1', reveal: true })).text, /POSTGRES_PASSWORD/);
});

test('variáveis: duas alterações ao mesmo tempo ficam ambas', async () => {
  const s = await connect('tok-editor');
  const results = await Promise.all([
    s.call('pier_update_env', { service_id: 's1', set: { A: '1' } }),
    s.call('pier_update_env', { service_id: 's1', set: { B: '2' } }),
  ]);
  assert.ok(results.every((r) => !r.error));
  assert.deepEqual(env, { SENHA: 'abc123', MODO: 'prod', version: '16', A: '1', B: '2' });
});

test('log de build traz o final', async () => {
  const r = await (await connect('tok-viewer')).call('pier_get_deployment', {
    service_id: 's1', deployment_id: 'd1', log_chars: 500,
  });
  const log = JSON.parse(r.text).build_log;
  assert.ok(log.endsWith('FIM') && log.includes('omitidos'));
});

test('id malicioso não muda a rota', async () => {
  const s = await connect('tok-owner');
  const before = calls.length;
  assert.equal((await s.call('pier_get_service', { service_id: '..' })).error, true);
  assert.equal(calls.length, before);
  await s.call('pier_get_service', { service_id: '../users?x=1' });
  assert.equal(calls.at(-1).path, '/resources/..%2Fusers%3Fx%3D1');
});

test('token inválido: explica o motivo e não mostra ferramentas de escrita', async () => {
  const s = await connect('tok-errado');
  assert.ok(!(await s.names()).includes('pier_service_action'));
  const r = await s.call('pier_list_services');
  assert.equal(r.error, true);
  assert.match(r.text, /recusou o token/);
  assert.doesNotMatch(r.text, /tok-errado/);
});
