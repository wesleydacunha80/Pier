// report.mjs <output dir> <old binary kB> <new binary kB>: the table.
import fs from 'node:fs';

const [out, oldBin, newBin] = process.argv.slice(2);
const runs = fs.readFileSync(out + '/runs.jsonl', 'utf8').trim().split('\n').map(l => JSON.parse(l));
const of = (v, k) => runs.filter(r => r.version === v).map(r => r[k]);
const rows = [
  ['idle 90s: pier CPU (ms)', 'idle_cpu'],
  ['idle 90s: dockerd CPU (ms)', 'idle_dockerd'],
  ['idle: pier resident memory (kB)', 'idle_rss'],
  ['first visit: requests', 'visit_requests'],
  ['first visit: bytes on the wire', 'visit_bytes'],
  ['one tab 180s: requests', 'tab_requests'],
  ['one tab 180s: bytes on the wire', 'tab_bytes'],
  ['one tab 180s: pier CPU (ms)', 'tab_cpu'],
  ['one tab 180s: dockerd CPU (ms)', 'tab_dockerd'],
  ['after the tab: pier resident memory (kB)', 'tab_rss'],
];
const cell = a => a.join(' / ').padStart(20);
const mean = a => a.reduce((x, y) => x + y, 0) / a.length;
const lines = ['## Pier before and after, on this runner', '',
  'Two runs of each version, in the order old, new, new, old. One dashboard tab in Chromium.', '', '```',
  ''.padEnd(42) + 'before'.padStart(20) + 'after'.padStart(20) + 'change'.padStart(9)];
for (const [label, k] of rows) {
  const a = of('old', k), b = of('new', k);
  const change = mean(a) ? Math.round((mean(b) / mean(a) - 1) * 100) + '%' : '';
  lines.push(label.padEnd(42) + cell(a) + cell(b) + change.padStart(9));
}
lines.push('binary (kB)'.padEnd(42) + cell([oldBin]) + cell([newBin]), '',
  'API requests of the tab in 180s, first run of each:',
  'before  ' + JSON.stringify(runs.find(r => r.version === 'old').asked),
  'after   ' + JSON.stringify(runs.find(r => r.version === 'new').asked), '```', '');
const disk = fs.readFileSync(out + '/disk.jsonl', 'utf8').trim().split('\n').map(l => JSON.parse(l));
const od = (v, k) => disk.filter(r => r.version === v).map(r => r[k]);
lines.push('## One deploy with a 4000-line build log', '', '```',
  ''.padEnd(42) + 'before'.padStart(20) + 'after'.padStart(20) + 'change'.padStart(9));
for (const [label, k] of [['deploy: result', 'status'], ['deploy: seconds', 'seconds'], ['log kept: lines', 'log_lines'],
  ['log kept: bytes', 'log_bytes'], ['pier wrote to disk (bytes)', 'written_bytes'], ['pier write calls', 'write_calls'],
  ['database file after (bytes)', 'db_bytes'], ['write-ahead log after (bytes)', 'wal_bytes']]) {
  const a = od('old', k), b = od('new', k);
  const change = typeof a[0] === 'number' && mean(a) ? Math.round((mean(b) / mean(a) - 1) * 100) + '%' : '';
  lines.push(label.padEnd(42) + cell(a) + cell(b) + change.padStart(9));
}
lines.push('```', '');
fs.writeFileSync(out + '/1-measure.txt', lines.join('\n'));
console.log(lines.join('\n'));
