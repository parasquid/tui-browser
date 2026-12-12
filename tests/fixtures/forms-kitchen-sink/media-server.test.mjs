import assert from 'node:assert/strict';
import { once } from 'node:events';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
import { readFile } from 'node:fs/promises';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const fixtureDir = dirname(fileURLToPath(import.meta.url));
const repoRoot = resolve(fixtureDir, '..', '..', '..');
const serverPath = resolve(fixtureDir, 'server.mjs');
const webmPath = resolve(fixtureDir, 'video-vp9-testsrc2.webm');
const delay = (milliseconds) => new Promise((resolveDelay) => setTimeout(resolveDelay, milliseconds));

async function startServer(t) {
  const child = spawn(process.execPath, [serverPath], {
    cwd: repoRoot,
    env: {
      ...process.env,
      PORT: '0',
      MEDIA_STALL_MS: '300',
      MEDIA_RANGE_STALL_MS: '300',
      MEDIA_TIMING: '0',
    },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const lines = createInterface({ input: child.stdout });
  const started = new Promise((resolveStart, rejectStart) => {
    lines.once('line', (line) => {
      const match = line.match(/http:\/\/127\.0\.0\.1:(\d+)\//);
      if (match) resolveStart(`http://127.0.0.1:${match[1]}`);
      else rejectStart(new Error(`unexpected server startup line: ${line}`));
    });
    child.once('error', rejectStart);
    child.once('exit', (code) => rejectStart(new Error(`server exited before start (${code})`)));
  });
  t.after(() => {
    child.kill('SIGTERM');
    lines.close();
  });
  return started;
}

test('HTTP media routes stream before EOF, recover after a stall, and expose byte ranges', async (t) => {
  const origin = await startServer(t);
  const fixture = await readFile(webmPath);
  const page = await fetch(`${origin}/`);
  const html = await page.text();
  for (const route of ['progressive', 'chunked', 'range', 'sequential']) {
    assert.match(html, new RegExp(`\\?media=${route}#kitchen-video`));
  }

  const redirect = await fetch(`${origin}/media/redirect.webm`, { redirect: 'manual' });
  assert.equal(redirect.status, 302);
  assert.equal(redirect.headers.get('location'), 'http://example.test/external-video.webm');

  const progressive = await fetch(`${origin}/media/progressive.webm`);
  assert.equal(progressive.status, 200);
  assert.equal(Number(progressive.headers.get('content-length')), fixture.length);
  const progressiveReader = progressive.body.getReader();
  const first = await progressiveReader.read();
  assert.ok(first.value.length > 0);
  let recovered = false;
  const next = progressiveReader.read().then((value) => {
    recovered = true;
    return value;
  });
  await delay(80);
  assert.equal(recovered, false, 'the server should hold the body open during its deliberate stall');
  const second = await next;
  assert.ok(second.value?.length > 0, 'body delivery should resume after the stall');
  let received = first.value.length + second.value.length;
  while (true) {
    const chunk = await progressiveReader.read();
    if (chunk.done) break;
    received += chunk.value.length;
  }
  assert.equal(received, fixture.length);

  const chunked = await fetch(`${origin}/media/chunked.webm`);
  assert.equal(chunked.status, 200);
  assert.equal(chunked.headers.get('content-length'), null);
  const chunkedReader = chunked.body.getReader();
  assert.ok((await chunkedReader.read()).value.length > 0);
  assert.ok((await chunkedReader.read()).value.length > 0, 'unknown-length stream must recover after its stall');

  const start = 1234;
  const end = 9876;
  const ranged = await fetch(`${origin}/media/range.webm`, {
    headers: { range: `bytes=${start}-${end}` },
  });
  assert.equal(ranged.status, 206);
  assert.equal(ranged.headers.get('content-range'), `bytes ${start}-${end}/${fixture.length}`);
  assert.deepEqual(Buffer.from(await ranged.arrayBuffer()), fixture.subarray(start, end + 1));

  const sequential = await fetch(`${origin}/media/sequential.webm`, {
    headers: { range: `bytes=${start}-${end}` },
  });
  assert.equal(sequential.status, 200);
  assert.equal(sequential.headers.get('accept-ranges'), null);
  assert.deepEqual(Buffer.from(await sequential.arrayBuffer()), fixture);
});
