import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { existsSync, readdirSync } from 'node:fs';
import { createRequire } from 'node:module';
import { mkdir, writeFile } from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { startFixtureServer } from '../server.mjs';

function loadChromium() {
  const candidates = [
    process.env.PROGRESSIVE_PLAYWRIGHT_PACKAGE,
    fileURLToPath(new URL('../../todomvc-react/package.json', import.meta.url)),
  ].filter(Boolean);
  let lastError;
  for (const packageJson of candidates) {
    try {
      return createRequire(packageJson)('playwright').chromium;
    } catch (error) {
      lastError = error;
    }
  }
  throw new Error(`Playwright is not available from the TodoMVC fixture or PROGRESSIVE_PLAYWRIGHT_PACKAGE: ${lastError}`);
}

function resolveChromiumExecutable(chromium) {
  const configured = [
    process.env.PROGRESSIVE_CHROMIUM,
    process.env.CHROME_BIN,
    process.env.CHROME_PATH,
    chromium.executablePath(),
  ].filter(Boolean);
  const direct = configured.find((candidate) => existsSync(candidate));
  if (direct) return direct;

  const roots = [
    process.env.PLAYWRIGHT_BROWSERS_PATH && process.env.PLAYWRIGHT_BROWSERS_PATH !== '0' ? process.env.PLAYWRIGHT_BROWSERS_PATH : null,
    process.env.XDG_CACHE_HOME ? path.join(process.env.XDG_CACHE_HOME, 'ms-playwright') : null,
    path.join(os.homedir(), '.cache', 'ms-playwright'),
  ].filter(Boolean);
  for (const root of new Set(roots)) {
    let browsers;
    try {
      browsers = readdirSync(root, { withFileTypes: true })
        .filter((entry) => entry.isDirectory() && entry.name.startsWith('chromium-'))
        .sort((left, right) => right.name.localeCompare(left.name, undefined, { numeric: true }));
    } catch {
      continue;
    }
    for (const browser of browsers) {
      for (const relative of ['chrome-linux64/chrome', 'chrome-linux/chrome']) {
        const candidate = path.join(root, browser.name, relative);
        if (existsSync(candidate)) return candidate;
      }
    }
  }
  throw new Error('No Chromium executable found in the configured path or Playwright browser cache');
}

const chromium = loadChromium();
function viewportDimension(name, fallback) {
  const value = Number(process.env[name] ?? fallback);
  if (!Number.isSafeInteger(value) || value < 1) throw new Error(`${name} must be a positive integer`);
  return value;
}
const viewport = {
  width: viewportDimension('PROGRESSIVE_VIEWPORT_WIDTH', 1016),
  height: viewportDimension('PROGRESSIVE_VIEWPORT_HEIGHT', 760),
};
const evidenceDir = path.resolve(process.env.PROGRESSIVE_EVIDENCE_DIR ?? path.join(os.tmpdir(), 'tui-browser-paintordering-evidence'));
const evidence = {
  viewport,
  browser: null,
  clockBasis: {
    page: 'performance.now() and PerformanceEntry startTime in milliseconds from this navigation performance.timeOrigin',
    fixtureServer: 'process.hrtime elapsed milliseconds from server start; separate clock domain from page timings',
  },
  scenarios: [],
  interactions: [],
};
let fixture;
let browser;
let nextRun = 0;

const observeInPage = () => {
  const trace = { timeOrigin: performance.timeOrigin, events: [] };
  window.__progressiveTrace = trace;
  const record = (name, atMs, detail = {}) => trace.events.push({ name, atMs, ...detail });
  const recordedNodes = new Set();
  const recordNode = (name) => {
    if (!recordedNodes.has(name)) {
      recordedNodes.add(name);
      record(name, performance.now());
    }
  };
  try {
    new PerformanceObserver((list) => {
      for (const entry of list.getEntries()) record(entry.name, entry.startTime, { entryType: entry.entryType });
    }).observe({ type: 'paint', buffered: true });
  } catch (error) {
    record('paint-observer-unavailable', performance.now(), { message: String(error) });
  }
  const visit = (node) => {
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    if (node.id === 'early-heading') recordNode('early-heading-parsed');
    if (node.id === 'early-paragraph') recordNode('early-paragraph-parsed');
    if (node.id === 'early-link') recordNode('early-link-parsed');
    if (node.querySelectorAll) {
      if (node.querySelector('#early-heading')) recordNode('early-heading-parsed');
      if (node.querySelector('#early-paragraph')) recordNode('early-paragraph-parsed');
      if (node.querySelector('#early-link')) recordNode('early-link-parsed');
    }
  };
  new MutationObserver((records) => {
    for (const mutation of records) for (const node of mutation.addedNodes) visit(node);
  }).observe(document, { childList: true, subtree: true });
};

async function waitForServer(runId, event, gate) {
  let timeout;
  try {
    return await Promise.race([
      fixture.waitFor(runId, event, gate),
      new Promise((_, reject) => {
        timeout = setTimeout(() => reject(new Error(`timed out waiting for ${event}${gate ? ` (${gate})` : ''} in ${runId}`)), 15000);
      }),
    ]);
  } finally {
    clearTimeout(timeout);
  }
}

async function markInPage(page, name, detail = {}) {
  return page.evaluate(({ name, detail }) => {
    const atMs = performance.now();
    window.__progressiveTrace?.events.push({ name, atMs, ...detail });
    return atMs;
  }, { name, detail });
}

async function waitForFirstContentfulPaint(page) {
  await page.waitForFunction(() => performance.getEntriesByType('paint').some((entry) => entry.name === 'first-contentful-paint'), null, { timeout: 15000 });
}

async function captureChromiumPixels(page, screenshot) {
  await page.screenshot({ path: screenshot, timeout: 5000 });
}

async function browserSnapshot(page) {
  return page.evaluate(() => {
    const getRect = (element) => {
      if (!element) return null;
      const rect = element.getBoundingClientRect();
      return { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
    };
    const nav = performance.getEntriesByType('navigation')[0];
    const paints = performance.getEntriesByType('paint').map((entry) => ({ name: entry.name, atMs: entry.startTime }));
    const resources = performance.getEntriesByType('resource')
      .filter((entry) => /matching\.css|print\.css|image\.svg|discovered\.css/.test(entry.name))
      .map((entry) => ({
        name: new URL(entry.name).pathname,
        fetchStartMs: entry.fetchStart,
        requestStartMs: entry.requestStart,
        responseStartMs: entry.responseStart,
        responseEndMs: entry.responseEnd,
        durationMs: entry.duration,
      }));
    const heading = document.querySelector('#early-heading');
    const paragraph = document.querySelector('#early-paragraph');
    const link = document.querySelector('#early-link');
    const image = document.querySelector('#held-image');
    const computed = paragraph ? getComputedStyle(paragraph) : null;
    return {
      url: location.href,
      title: document.title,
      performanceTimeOriginEpochMs: performance.timeOrigin,
      document: nav ? {
        startMs: nav.startTime,
        responseStartMs: nav.responseStart,
        responseEndMs: nav.responseEnd,
        domInteractiveMs: nav.domInteractive,
        domContentLoadedMs: nav.domContentLoadedEventEnd,
        loadEventEndMs: nav.loadEventEnd,
      } : null,
      nowMs: performance.now(),
      paintEntries: paints,
      firstContentfulPaintMs: paints.find((entry) => entry.name === 'first-contentful-paint')?.atMs ?? null,
      earlyHeading: heading ? {
        connected: heading.isConnected,
        visibleByLayout: heading.getClientRects().length > 0,
        rect: getRect(heading),
        text: heading.textContent,
      } : null,
      earlyParagraph: paragraph ? {
        connected: paragraph.isConnected,
        visibleByLayout: paragraph.getClientRects().length > 0,
        rect: getRect(paragraph),
        color: computed.color,
        text: paragraph.textContent,
      } : null,
      link: link ? { href: link.href, text: link.textContent, rect: getRect(link) } : null,
      image: image ? { complete: image.complete, naturalWidth: image.naturalWidth, naturalHeight: image.naturalHeight, rect: getRect(image) } : null,
      tailPresent: Boolean(document.querySelector('#tail-paragraph')),
      bodyBackground: getComputedStyle(document.body).backgroundColor,
      timeline: window.__progressiveTrace?.events ?? [],
      resources,
    };
  });
}

async function openCase(mode) {
  const runId = `${mode}-${++nextRun}`;
  const page = await browser.newPage({ viewport });
  await page.addInitScript(observeInPage);
  const responsePromise = page.goto(`${fixture.url}/case/${mode}?run=${encodeURIComponent(runId)}`, {
    waitUntil: 'load',
    timeout: 0,
  });
  responsePromise.catch(() => {});
  await page.waitForSelector('#early-heading', { state: 'attached' });
  await page.waitForSelector('#early-paragraph', { state: 'attached' });
  await page.waitForSelector('#early-link', { state: 'attached' });
  await waitForServer(runId, 'gate-held', 'tail');
  return { runId, page, responsePromise };
}

async function captureHeld(mode, session) {
  // Playwright screenshot capture waits while the matching head stylesheet remains held.
  // The FCP entry and DOM sample record that held state without releasing the gate.
  const heldAtMs = await markInPage(session.page, 'held-gates-confirmed', { mode });
  const screenshot = mode === 'matching-css' ? null : path.join(evidenceDir, `${session.runId}-held.png`);
  if (screenshot) {
    await waitForFirstContentfulPaint(session.page);
    await captureChromiumPixels(session.page, screenshot);
  }
  const dom = await browserSnapshot(session.page);
  const server = await fixture.state(session.runId);
  return { mode, heldAtMs, screenshot, dom, server };
}

async function finishCase(mode, session, resourceGate) {
  if (resourceGate) {
    await markInPage(session.page, `gate-release-request:${resourceGate}`);
    await fixture.release(session.runId, resourceGate);
  }
  let renderedBeforeTail = null;
  if (mode === 'matching-css') {
    await waitForServer(session.runId, 'css-discovered-request');
    await session.page.waitForFunction(() => {
      const paints = performance.getEntriesByType('paint');
      const discovered = performance.getEntriesByType('resource').find((entry) => entry.name.includes('/assets/discovered.css'));
      return paints.some((entry) => entry.name === 'first-contentful-paint') && discovered?.responseEnd > 0;
    }, null, { timeout: 15000 });
    const screenshot = path.join(evidenceDir, `${session.runId}-css-before-tail.png`);
    await captureChromiumPixels(session.page, screenshot);
    renderedBeforeTail = {
      screenshot,
      dom: await browserSnapshot(session.page),
      server: await fixture.state(session.runId),
    };
  }
  await markInPage(session.page, 'gate-release-request:tail');
  await fixture.release(session.runId, 'tail');
  await session.responsePromise;
  await session.page.waitForSelector('#tail-paragraph', { state: 'attached' });
  const screenshot = path.join(evidenceDir, `${session.runId}-final.png`);
  await captureChromiumPixels(session.page, screenshot);
  const dom = await browserSnapshot(session.page);
  const server = await fixture.state(session.runId);
  await session.page.close();
  return { renderedBeforeTail, screenshot, dom, server };
}

before(async () => {
  await mkdir(evidenceDir, { recursive: true });
  fixture = await startFixtureServer();
  const executablePath = resolveChromiumExecutable(chromium);
  browser = await chromium.launch({ headless: true, executablePath, args: ['--no-sandbox'] });
  evidence.browser = { name: 'Playwright Chromium', executablePath, version: browser.version() };
});

after(async () => {
  if (browser) await browser.close();
  if (fixture) await fixture.close();
  await mkdir(evidenceDir, { recursive: true });
  await writeFile(path.join(evidenceDir, 'observations.json'), `${JSON.stringify(evidence, null, 2)}\n`);
  console.log(`progressive-loading evidence: ${path.join(evidenceDir, 'observations.json')}`);
});

test('fixture server starts on loopback and exposes a health response', async () => {
  const response = await fetch(`${fixture.url}/health`);
  assert.equal(response.status, 200);
  assert.deepEqual(await response.json(), { ok: true });
});

test('uses the requested comparable viewport dimensions', () => {
  const expected = {
    width: Number(process.env.PROGRESSIVE_VIEWPORT_WIDTH ?? 1016),
    height: Number(process.env.PROGRESSIVE_VIEWPORT_HEIGHT ?? 760),
  };
  assert.deepEqual(viewport, expected);
});

function assertEarlyContent(snapshot) {
  assert.equal(snapshot.earlyHeading?.text, 'Progressive loading before the tail');
  assert.equal(snapshot.earlyHeading?.connected, true);
  assert.equal(snapshot.earlyParagraph?.connected, true);
  assert.equal(snapshot.link?.text, 'Open the early destination');
  assert.deepEqual(
    snapshot.timeline.filter((event) => ['early-heading-parsed', 'early-paragraph-parsed', 'early-link-parsed'].includes(event.name)).map((event) => event.name),
    ['early-heading-parsed', 'early-paragraph-parsed', 'early-link-parsed'],
  );
}

test('early streamed chunk exposes a complete heading, paragraph, and link', async () => {
  const session = await openCase('plain');
  const held = await captureHeld('plain', session);
  assertEarlyContent(held.dom);
  assert.equal(held.server.gates.tail.held, true);
  const final = await finishCase('plain', session);
  assert.equal(final.dom.earlyHeading.text, 'Progressive loading before the tail');
});

test('matching head stylesheet holds first paint while early DOM nodes exist', async () => {
  const session = await openCase('matching-css');
  await waitForServer(session.runId, 'gate-held', 'matching-css');
  const held = await captureHeld('matching-css', session);
  assertEarlyContent(held.dom);
  assert.equal(held.dom.earlyParagraph.connected, true);
  assert.equal(held.dom.link.text, 'Open the early destination');
  assert.equal(held.dom.firstContentfulPaintMs, null);
  assert.equal(held.server.gates.tail.open, false);
  assert.equal(held.server.gates.tail.held, true);
  assert.equal(held.server.gates['matching-css'].open, false);
  assert.equal(held.server.gates['matching-css'].held, true);

  const final = await finishCase('matching-css', session, 'matching-css');
  assert.ok(final.renderedBeforeTail.dom.firstContentfulPaintMs !== null, 'FCP should occur after the matching stylesheet is released while the tail stays held');
  assert.equal(final.renderedBeforeTail.server.gates.tail.open, false);
  assert.equal(final.renderedBeforeTail.server.gates['matching-css'].open, true);
  assert.equal(final.dom.earlyParagraph.color, 'rgb(192, 0, 0)');
  assert.equal(final.dom.bodyBackground, 'rgb(255, 238, 238)');
  assert.equal(final.dom.tailPresent, true);
  assert.ok(final.server.events.some((event) => event.type === 'css-discovered-request'));
  const matchingCss = final.dom.resources.find((entry) => entry.name === '/gate/matching.css');
  const discoveredCss = final.dom.resources.find((entry) => entry.name === '/assets/discovered.css');
  assert.ok(discoveredCss);
  assert.ok(matchingCss.responseEndMs <= discoveredCss.fetchStartMs);
  assert.ok(discoveredCss.responseEndMs <= final.renderedBeforeTail.dom.firstContentfulPaintMs);
  evidence.scenarios.push({ mode: 'matching-css', held, final });
});

test('nonmatching print stylesheet allows first content paint while held', async () => {
  const session = await openCase('print-css');
  await waitForServer(session.runId, 'gate-held', 'print-css');
  const held = await captureHeld('print-css', session);
  assertEarlyContent(held.dom);
  assert.equal(held.dom.earlyParagraph.connected, true);
  assert.ok(held.dom.firstContentfulPaintMs !== null, 'screen FCP should precede release of a print-only stylesheet');
  assert.equal(held.server.gates.tail.open, false);
  assert.equal(held.server.gates.tail.held, true);
  assert.equal(held.server.gates['print-css'].open, false);
  assert.equal(held.server.gates['print-css'].held, true);

  const final = await finishCase('print-css', session, 'print-css');
  const printCss = final.dom.resources.find((entry) => entry.name === '/gate/print.css');
  assert.ok(held.dom.firstContentfulPaintMs < printCss.responseStartMs);
  assert.equal(final.dom.earlyParagraph.color, 'rgb(20, 30, 40)');
  assert.equal(final.dom.bodyBackground, 'rgb(255, 255, 255)');
  assert.equal(final.dom.tailPresent, true);
  assert.equal(new URL(final.dom.link.href).pathname, '/destination');
  evidence.scenarios.push({ mode: 'print-css', held, final });
});

test('held image does not prevent first content paint and loads after its gate opens', async () => {
  const session = await openCase('image');
  await waitForServer(session.runId, 'gate-held', 'image');
  const held = await captureHeld('image', session);
  assertEarlyContent(held.dom);
  assert.equal(held.dom.earlyParagraph.connected, true);
  assert.ok(held.dom.firstContentfulPaintMs !== null, 'text FCP should precede release of the image');
  assert.equal(held.dom.image.naturalWidth, 0);
  assert.equal(held.server.gates.tail.open, false);
  assert.equal(held.server.gates.tail.held, true);
  assert.equal(held.server.gates.image.open, false);
  assert.equal(held.server.gates.image.held, true);

  const final = await finishCase('image', session, 'image');
  const imageResource = final.dom.resources.find((entry) => entry.name === '/gate/image.svg');
  assert.ok(held.dom.firstContentfulPaintMs < imageResource.responseStartMs);
  assert.equal(final.dom.image.naturalWidth, 48);
  assert.equal(final.dom.image.naturalHeight, 32);
  assert.equal(final.dom.tailPresent, true);
  evidence.scenarios.push({ mode: 'image', held, final });
});

test('plain stream reaches a stable final page and preserves its normal link destination', async () => {
  const session = await openCase('plain');
  const held = await captureHeld('plain', session);
  assertEarlyContent(held.dom);
  assert.ok(held.dom.firstContentfulPaintMs !== null);
  const final = await finishCase('plain', session);
  assert.equal(final.dom.tailPresent, true);
  assert.equal(final.dom.earlyParagraph.text, 'This paragraph arrived as a complete node before the streamed tail.');
  assert.equal(new URL(final.dom.link.href).pathname, '/destination');
  evidence.scenarios.push({ mode: 'plain', held, final });
});

test('clicking the early normal link reaches its destination on a separate held-tail run', async () => {
  const session = await openCase('plain');
  await waitForServer(session.runId, 'gate-held', 'tail');
  const held = await captureHeld('plain', session);
  assertEarlyContent(held.dom);
  assert.ok(held.dom.firstContentfulPaintMs !== null);
  const clickAtMs = await markInPage(session.page, 'early-link-click');
  const target = await session.page.locator('#early-link').getAttribute('href');
  await Promise.all([
    session.page.waitForURL((url) => url.pathname === '/destination', { waitUntil: 'load' }),
    session.page.locator('#early-link').click(),
  ]);
  await session.page.waitForSelector('#destination', { state: 'attached' });
  const destination = await session.page.evaluate(() => ({
    url: location.href,
    title: document.title,
    text: document.querySelector('#destination')?.textContent,
    navigation: (() => {
      const nav = performance.getEntriesByType('navigation')[0];
      return nav ? { responseStartMs: nav.responseStart, loadEventEndMs: nav.loadEventEnd } : null;
    })(),
    firstContentfulPaintMs: performance.getEntriesByType('paint').find((entry) => entry.name === 'first-contentful-paint')?.startTime ?? null,
  }));
  const screenshot = path.join(evidenceDir, `${session.runId}-destination.png`);
  await captureChromiumPixels(session.page, screenshot);
  assert.equal(new URL(target, fixture.url).pathname, '/destination');
  assert.ok(destination.url.startsWith(`${fixture.url}/destination?from=early&run=`));
  assert.equal(destination.title, 'Destination reached');
  assert.equal(destination.text, 'The early link destination loaded.');
  const server = await fixture.state(session.runId);
  evidence.interactions.push({ mode: 'early-link', runId: session.runId, held, clickAtMs, target, destination, server, screenshot });
  await fixture.release(session.runId, 'tail');
  await session.page.close();
});
