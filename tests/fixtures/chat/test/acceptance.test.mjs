import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { test } from 'node:test';
import { chromium } from 'playwright';

const fixtureDir = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const serverPath = path.join(fixtureDir, 'server.mjs');

function startServer() {
  const child = spawn(process.execPath, [serverPath], {
    cwd: fixtureDir,
    env: { ...process.env, PORT: '0' },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let stdout = '';
  let stderr = '';
  const events = [];
  const waiters = new Set();
  let buffer = '';

  child.stdout.setEncoding('utf8');
  child.stderr.setEncoding('utf8');
  child.stdout.on('data', (chunk) => {
    stdout += chunk;
    buffer += chunk;
    for (;;) {
      const newline = buffer.indexOf('\n');
      if (newline < 0) break;
      const line = buffer.slice(0, newline);
      buffer = buffer.slice(newline + 1);
      try {
        const event = JSON.parse(line);
        events.push(event);
        for (const waiter of waiters) {
          if (waiter.predicate(event)) waiter.resolve(event);
        }
        if (event.type === 'listening') announceReady(event);
      } catch {
        // Preserve unexpected output in stdout for a useful startup error.
      }
    }
  });
  child.stderr.on('data', (chunk) => { stderr += chunk; });

  let resolveReady;
  let rejectReady;
  let ready = false;
  const listening = new Promise((resolve, reject) => {
    resolveReady = resolve;
    rejectReady = reject;
  });
  const timeout = setTimeout(() => {
    if (!ready) rejectReady(new Error(`chat server did not announce readiness; stdout=${stdout}; stderr=${stderr}`));
  }, 5000);
  function announceReady(event) {
    if (ready) return;
    ready = true;
    clearTimeout(timeout);
    resolveReady({
      child,
      url: event.url,
      events,
      waitFor(predicate) {
        const existing = events.find(predicate);
        if (existing) return Promise.resolve(existing);
        return new Promise((resolveEvent, rejectEvent) => {
          const waiter = { predicate, resolve: resolveEvent };
          waiters.add(waiter);
          const timer = setTimeout(() => {
            waiters.delete(waiter);
            rejectEvent(new Error(`timed out waiting for lifecycle event; observed=${JSON.stringify(events)}`));
          }, 5000);
          waiter.resolve = (value) => {
            clearTimeout(timer);
            waiters.delete(waiter);
            resolveEvent(value);
          };
        });
      },
      async stop() {
        if (child.exitCode === null) {
          child.kill('SIGTERM');
          await once(child, 'exit');
        }
      },
    });
  }
  child.on('error', (error) => {
    if (!ready) {
      clearTimeout(timeout);
      rejectReady(error);
    }
  });
  child.on('exit', (code, signal) => {
    if (!ready) {
      clearTimeout(timeout);
      rejectReady(new Error(`chat server exited before readiness (code=${code}, signal=${signal}); stdout=${stdout}; stderr=${stderr}`));
    }
  });
  return listening;
}

async function waitForConnection(page) {
  await page.getByRole('status').filter({ hasText: 'Connected' }).waitFor();
}

async function send(page, text) {
  await page.getByRole('textbox', { name: 'Message' }).fill(text);
  await page.getByRole('button', { name: 'Send' }).click();
}

function renderedMessage(clientId, text) {
  return `Client ${clientId}: ${text}`;
}

async function findRenderedMessage(page, text) {
  const item = page.locator('#messages li').filter({ hasText: text });
  await item.waitFor();
  const rendered = (await item.textContent()).trim();
  const match = /^Client (\d+): /.exec(rendered);
  assert.ok(match, `message should include the server-assigned client label: ${rendered}`);
  return { clientId: Number(match[1]), rendered };
}

test('two chat clients exchange messages, scroll while receiving, and disconnect on navigation', async (t) => {
  const server = await startServer();
  let browser;
  let contextA;
  let contextB;
  t.after(async () => {
    await contextA?.close();
    await contextB?.close();
    await browser?.close();
    await server.stop();
  });

  browser = await chromium.launch({
    headless: true,
    executablePath: process.env.CHROME_BIN || undefined,
  });
  contextA = await browser.newContext({ viewport: { width: 800, height: 600 } });
  contextB = await browser.newContext({ viewport: { width: 800, height: 600 } });
  const pageA = await contextA.newPage();
  const pageB = await contextB.newPage();

  await Promise.all([pageA.goto(server.url), pageB.goto(server.url)]);
  await Promise.all([waitForConnection(pageA), waitForConnection(pageB)]);
  const firstArrival = await server.waitFor((event) => event.type === 'arrival');
  const secondArrival = await server.waitFor((event) => event.type === 'arrival' && event.clientId !== firstArrival.clientId);
  assert.notEqual(firstArrival.clientId, secondArrival.clientId);

  await send(pageA, 'hello from client A');
  const messageA = await findRenderedMessage(pageA, 'hello from client A');
  await Promise.all([
    pageA.getByText(messageA.rendered, { exact: true }).waitFor(),
    pageB.getByText(messageA.rendered, { exact: true }).waitFor(),
  ]);
  await send(pageB, 'reply from client B');
  const messageB = await findRenderedMessage(pageB, 'reply from client B');
  await Promise.all([
    pageA.getByText(messageB.rendered, { exact: true }).waitFor(),
    pageB.getByText(messageB.rendered, { exact: true }).waitFor(),
  ]);

  for (let index = 0; index < 18; index += 1) {
    const message = `delivery ${index}`;
    await send(pageA, message);
    await pageB.getByText(renderedMessage(messageA.clientId, message), { exact: true }).waitFor();
  }
  const messages = pageB.getByRole('list', { name: 'Chat messages' });
  await messages.evaluate((element) => { element.scrollTop = 0; });
  const scrollBefore = await messages.evaluate((element) => element.scrollTop);
  await send(pageA, 'arrived while scrolled');
  await pageB.getByText(renderedMessage(messageA.clientId, 'arrived while scrolled'), { exact: true }).waitFor();
  const { scrollTop: scrollAfter, scrollHeight, clientHeight } = await messages.evaluate((element) => ({
    scrollTop: element.scrollTop,
    scrollHeight: element.scrollHeight,
    clientHeight: element.clientHeight,
  }));
  assert.ok(scrollHeight > clientHeight, 'message panel must have scrollable history');
  assert.equal(scrollBefore, 0, 'reader should be at the top of the history before delivery');
  assert.equal(scrollAfter, 0, 'incoming messages should not pull a reader away from older history');
  if (process.env.CHAT_EVIDENCE_DIR) {
    await pageB.screenshot({ path: path.join(process.env.CHAT_EVIDENCE_DIR, 'live-chat-scrolled.png') });
  }

  await pageB.getByRole('link', { name: 'Leave chat' }).click();
  await pageB.getByRole('heading', { name: 'You left the chat' }).waitFor();
  const disconnected = await server.waitFor((event) => event.type === 'disconnect' && event.clientId === messageB.clientId);
  assert.equal(disconnected.type, 'disconnect');
  if (process.env.CHAT_EVIDENCE_DIR) {
    await pageB.screenshot({ path: path.join(process.env.CHAT_EVIDENCE_DIR, 'chat-navigation-closed.png') });
  }

  await send(pageA, 'client A remains connected');
  await pageA.getByText(renderedMessage(messageA.clientId, 'client A remains connected'), { exact: true }).waitFor();
  t.diagnostic(`lifecycle events: ${JSON.stringify(server.events.filter((event) => event.type !== 'listening'))}`);
  if (process.env.CHAT_EVIDENCE_DIR) {
    await pageA.screenshot({ path: path.join(process.env.CHAT_EVIDENCE_DIR, 'remaining-client-active.png') });
  }
});
