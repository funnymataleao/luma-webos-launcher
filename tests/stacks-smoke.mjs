// Run after the desktop build and asset generation, like weather-smoke.mjs.
import assert from 'node:assert/strict';
import { execFile } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs/promises';
import http from 'node:http';
import path from 'node:path';
import { promisify } from 'node:util';

const root = path.resolve(import.meta.dirname, '..');
const binary = path.resolve(root, process.env.CARGO_TARGET_DIR ?? 'target', 'debug/luma');
const temp = await fs.mkdtemp(path.join(root, '.build/stacks-smoke-'));
const requests = [];
const server = http.createServer((req, res) => {
  const route = new URL(req.url, 'http://127.0.0.1').pathname;
  if (route !== '/Items/Latest') {
    res.writeHead(404).end(); // No artwork needed to show the row.
    return;
  }
  requests.push(route);
  res.writeHead(200, { 'Content-Type': 'application/json' });
  res.end(JSON.stringify([{ Id: 'stack-test-film', Type: 'Movie', Name: 'Test film' }]));
});

try {
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  const preferences = path.join(temp, 'preferences.json');
  const dump = path.join(temp, 'state.json');
  const name = 'Saved movie row';
  await fs.writeFile(
    preferences,
    JSON.stringify({
      jellyfin: {
        server: `http://127.0.0.1:${server.address().port}`,
        user_id: 'test',
        token: 'test',
      },
      stacks: [{ source: 'jellyfin', collection: 'latest', show: true, name }],
    }),
  );
  await promisify(execFile)(
    binary,
    ['--preferences', preferences, '--frames', '90', '--dump-state', dump],
    { cwd: root, timeout: 120000 },
  );
  const state = JSON.parse(await fs.readFile(dump, 'utf8'));
  assert.deepEqual(requests, ['/Items/Latest'], 'fetch the saved collection once on cold start');
  assert.ok(state.ui_text.includes(name), 'show the saved row without opening Settings');
} finally {
  server.close();
  await fs.rm(temp, { recursive: true, force: true });
}
