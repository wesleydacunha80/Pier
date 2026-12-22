// One run of one version: what the Pier process costs idle, and with one
// dashboard tab open in Chromium. Appends a line to runs.jsonl.
import { chromium } from 'playwright';
import fs from 'node:fs';

const { BASE, ADMIN, PASSWORD, VERSION, PIER_PID, DOCKERD_PID, TICK, OUT } = process.env;
const sleep = ms => new Promise(r => setTimeout(r, ms));
// user + system CPU time so far, in ms. Fields 14 and 15, counted after the
// command name, which is the one field that may hold spaces.
const cpu = pid => {
  const f = fs.readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ').pop().split(' ');
  return Math.round((Number(f[11]) + Number(f[12])) * 1000 / Number(TICK));
};
const rss = pid => Number(/VmRSS:\s+(\d+)/.exec(fs.readFileSync(`/proc/${pid}/status`, 'utf8'))[1]);

const run = { version: VERSION };
let c = cpu(PIER_PID), d = cpu(DOCKERD_PID);
await sleep(90000);
run.idle_cpu = cpu(PIER_PID) - c;
run.idle_dockerd = cpu(DOCKERD_PID) - d;
run.idle_rss = rss(PIER_PID);

const browser = await chromium.launch();
const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1360, height: 900 } });
const login = await context.request.post(BASE + '/api/v1/auth/login', { data: { username: ADMIN, password: PASSWORD } });
if (!login.ok()) throw new Error('login: ' + login.status());
const page = await context.newPage();

// Bytes as they came over the wire, headers included, from any host (the old
// version takes a script from a CDN), and what was asked of Pier's API.
const net = await context.newCDPSession(page);
await net.send('Network.enable');
let requests = 0, bytes = 0, asked = {};
net.on('Network.requestWillBeSent', e => {
  requests++;
  if (e.request.url.startsWith(BASE + '/api/')) {
    const path = e.request.url.slice(BASE.length);
    asked[path] = (asked[path] || 0) + 1;
  }
});
net.on('Network.loadingFinished', e => { bytes += e.encodedDataLength; });
net.on('Network.webSocketFrameReceived', e => { bytes += e.response.payloadData.length; });

await page.goto(BASE + '/', { waitUntil: 'load' });
await sleep(4000);
run.visit_requests = requests;
run.visit_bytes = bytes;

requests = 0; bytes = 0; asked = {};
c = cpu(PIER_PID); d = cpu(DOCKERD_PID);
await sleep(180000);
run.tab_cpu = cpu(PIER_PID) - c;
run.tab_dockerd = cpu(DOCKERD_PID) - d;
run.tab_requests = requests;
run.tab_bytes = bytes;
run.tab_rss = rss(PIER_PID);
run.asked = asked;

await browser.close();
fs.appendFileSync(OUT + '/runs.jsonl', JSON.stringify(run) + '\n');
console.log(JSON.stringify(run));
