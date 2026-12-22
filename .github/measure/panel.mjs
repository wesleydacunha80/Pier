// Opens every page of the panel in Chromium, signed in, against the Pier that
// panel.sh started. Fails on a page that does not load, a script error, or a
// request of the panel's own that the server refuses.
import { chromium } from 'playwright';
import fs from 'node:fs';

const { BASE, ADMIN, PASSWORD, OUT } = process.env;
const pages = ['/', '/projects', '/servers', '/sources', '/s3', '/registries', '/packages', '/domains',
  '/proxy', '/networks', '/team', '/tasks', '/schedules', '/backups', '/settings', '/logs', '/updates',
  '/notifications', '/audit', '/containers', '/images', '/canvas', '/resources/new', '/account/security'];

const browser = await chromium.launch();
const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1360, height: 900 } });
const login = await context.request.post(BASE + '/api/v1/auth/login', { data: { username: ADMIN, password: PASSWORD } });
if (!login.ok()) throw new Error('login: ' + login.status());

const page = await context.newPage();
let problems = [], transferred = 0, sockets = [];
page.on('pageerror', e => problems.push('script error: ' + e.message));
page.on('console', m => { if (m.type() === 'error') problems.push('console: ' + m.text()); });
page.on('response', r => {
  const url = r.url();
  if (url.startsWith(BASE) && r.status() >= 400) problems.push(r.status() + ' ' + url.slice(BASE.length));
});
page.on('websocket', ws => sockets.push(ws.url().replace(/^wss:\/\/[^/]+/, '')));

const lines = ['## The panel in Chromium, against the running Pier', '', '```'];
let failed = 0;
for (const path of pages) {
  problems = [];
  const res = await page.goto(BASE + path, { waitUntil: 'load' });
  await page.waitForTimeout(2500); // the page's first round of requests
  const ok = res.status() === 200 && problems.length === 0;
  if (!ok) failed++;
  lines.push((ok ? 'ok   ' : 'FAIL ') + path.padEnd(22) + res.status() + (problems.length ? '  ' + problems.join(' | ') : ''));
}

// The dashboard: live numbers from the real API, the event sockets, the charts.
sockets = [];
await page.goto(BASE + '/', { waitUntil: 'load' });
await page.waitForTimeout(6000);
const dash = await page.evaluate(() => {
  const d = Alpine.$data(document.querySelector('[x-data="dashboardData()"]'));
  const b = Alpine.$data(document.querySelector('[x-data="globalDeployBadge()"]'));
  return {
    hostname: d.metrics.hostname, cpu: d.metrics.cpu_usage, memory: d.metrics.memory_percent,
    containers: d.docker.containers, docker: d.docker.version,
    dockerSocketUp: d._live, deploySocketUp: b._live,
    yAxis: d.yTicks(1), xAxis: d.xTicks(1), charts: document.querySelectorAll('.dash-plot svg').length,
    activeNav: document.querySelector('.nav-link[aria-current]')?.textContent.trim(),
    stylesheet: [...document.styleSheets].some(s => s.href && s.href.includes('tailwind.css?v=')),
  };
});
const checks = {
  'host metrics shown': !!dash.hostname && Number(dash.memory) > 0,
  'Docker figures shown': Number(dash.containers) >= 6 && !!dash.docker,
  'deploy socket up (no polling)': dash.deploySocketUp === true,
  'Docker event socket up': dash.dockerSocketUp === true,
  // A Pier this young has a point or two of history: the charts are there,
  // what they show after a day is not checked here.
  'the three charts are drawn': dash.charts === 3 && dash.yAxis.length === 3,
  'sidebar marks the current page': !!dash.activeNav,
  'versioned stylesheet loaded': dash.stylesheet,
};
lines.push('');
for (const [name, ok] of Object.entries(checks)) { if (!ok) failed++; lines.push((ok ? 'ok   ' : 'FAIL ') + name); }
lines.push('', 'dashboard: ' + JSON.stringify(dash), 'sockets opened: ' + sockets.join(', '));

// What one visible minute on the dashboard asks the server for.
const asked = {};
page.on('request', r => { const u = r.url(); if (u.startsWith(BASE + '/api/')) { const k = u.slice(BASE.length); asked[k] = (asked[k] || 0) + 1; } });
await page.waitForTimeout(60000);
lines.push('requests in one minute on the dashboard: ' + JSON.stringify(asked));
await page.screenshot({ path: OUT + '/dashboard.png', fullPage: true });
lines.push('```');
fs.writeFileSync(OUT + '/2-panel.txt', lines.join('\n') + '\n');
console.log(lines.join('\n'));
await browser.close();
process.exit(failed ? 1 : 0);
