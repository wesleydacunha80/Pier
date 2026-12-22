// One real deploy through a running Pier: a git repository whose compose build
// prints 4000 lines over about a minute. Reports what the Pier process wrote
// to disk while it ran. Appends a line to disk.jsonl.
import { request } from 'playwright';
import fs from 'node:fs';
import { execSync } from 'node:child_process';

const { BASE, ADMIN, PASSWORD, VERSION, PIER_PID, DATA, OUT, RUN } = process.env;
const sleep = ms => new Promise(r => setTimeout(r, ms));
const io = () => Object.fromEntries(fs.readFileSync(`/proc/${PIER_PID}/io`, 'utf8').trim().split('\n').map(l => l.split(': ')));
const size = f => { try { return fs.statSync(f).size; } catch { return 0; } };

// The repository. Its content differs per run, so no run builds from the
// cache of the one before.
const repo = fs.mkdtempSync('/tmp/bench-repo-');
fs.writeFileSync(repo + '/Dockerfile', `FROM alpine:3.20
ENV RUN=${RUN}
RUN i=0; while [ $i -lt 4000 ]; do echo "step $i: compiling module $i of the application, as a build tool would say"; i=$((i+1)); if [ $((i % 50)) -eq 0 ]; then sleep 0.7; fi; done
CMD ["sleep", "infinity"]
`);
fs.writeFileSync(repo + '/docker-compose.yml', 'services:\n  web:\n    build: .\n');
execSync('git init -q -b main && git add -A && git -c user.name=bench -c user.email=bench@example.com commit -q -m bench', { cwd: repo });

const api = await request.newContext({ baseURL: BASE, ignoreHTTPSErrors: true });
const must = async (res, what) => {
  if (!res.ok()) throw new Error(`${what}: ${res.status()} ${await res.text()}`);
  return res.json().catch(() => ({}));
};
await must(await api.post('/api/v1/auth/login', { data: { username: ADMIN, password: PASSWORD } }), 'login');
const project = await must(await api.post('/api/v1/projects', { data: { name: 'bench-' + RUN } }), 'project');
const service = await must(await api.post('/api/v1/resources', {
  data: {
    catalog_id: 'git-public', name: 'bench-' + RUN, project_id: project.id,
    config: { git_url: 'file://' + repo, branch: 'main', build_pack: 'compose', compose_path: '/docker-compose.yml' },
  },
}), 'service');

const before = io();
const started = Date.now();
await must(await api.post(`/api/v1/resources/${service.id}/deploy`, { data: {} }), 'deploy');
let deployment = null;
for (;;) {
  await sleep(1000);
  const list = await must(await api.get(`/api/v1/resources/${service.id}/deployments`), 'deployments');
  deployment = (Array.isArray(list) ? list : list.deployments || [])[0];
  if (deployment && !['pending', 'running', 'building', 'deploying', 'queued'].includes(deployment.status)) break;
  if (Date.now() - started > 600000) throw new Error('deploy did not finish: ' + JSON.stringify(deployment));
}
const seconds = Math.round((Date.now() - started) / 1000);
await sleep(3000);
const after = io();
const sql = q => execSync(`sqlite3 -readonly "${DATA}/pier.db" "${q}"`).toString().trim();

const run = {
  version: VERSION,
  status: deployment.status,
  seconds,
  log_bytes: Number(sql('SELECT length(build_log) FROM deployments ORDER BY started_at DESC LIMIT 1')),
  log_lines: Number(sql("SELECT length(build_log) - length(replace(build_log, char(10), '')) FROM deployments ORDER BY started_at DESC LIMIT 1")),
  written_bytes: Number(after.write_bytes) - Number(before.write_bytes),
  write_calls: Number(after.syscw) - Number(before.syscw),
  db_bytes: size(DATA + '/pier.db'),
  wal_bytes: size(DATA + '/pier.db-wal'),
};
fs.appendFileSync(OUT + '/disk.jsonl', JSON.stringify(run) + '\n');
console.log(JSON.stringify(run));
if (run.status !== 'success' && run.status !== 'succeeded') {
  console.log(sql('SELECT substr(build_log, -1500) FROM deployments ORDER BY started_at DESC LIMIT 1'));
}
await api.dispose();
