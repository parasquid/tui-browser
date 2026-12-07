import { createServer } from 'node:http';
import { EventEmitter } from 'node:events';
import { once } from 'node:events';

const MODES = new Set(['plain', 'matching-css', 'print-css', 'image']);
const GATE_NAMES = ['tail', 'matching-css', 'print-css', 'image'];

function makeGate() {
  let open = false;
  let resolve;
  const released = new Promise((done) => { resolve = done; });
  return {
    get open() { return open; },
    release() {
      if (!open) {
        open = true;
        resolve();
      }
      return released;
    },
    released,
  };
}

function sendJson(response, value, status = 200) {
  response.writeHead(status, {
    'content-type': 'application/json; charset=utf-8',
    'cache-control': 'no-store',
  });
  response.end(JSON.stringify(value));
}

export async function startFixtureServer({ port = 0 } = {}) {
  const boot = process.hrtime.bigint();
  const runs = new Map();
  const changes = new EventEmitter();

  function getRun(id) {
    if (!id || id.length > 100) throw new Error('A short run id is required');
    let run = runs.get(id);
    if (!run) {
      run = {
        id,
        mode: null,
        events: [],
        gates: new Map(GATE_NAMES.map((name) => [name, makeGate()])),
      };
      runs.set(id, run);
    }
    return run;
  }

  function record(run, type, extra = {}) {
    const event = {
      type,
      atMs: Number(process.hrtime.bigint() - boot) / 1e6,
      ...extra,
    };
    run.events.push(event);
    changes.emit(run.id, event);
    return event;
  }

  function findEvent(run, type, gate) {
    return run.events.find((event) => event.type === type && (gate === undefined || event.gate === gate));
  }

  function snapshot(run) {
    return {
      id: run.id,
      mode: run.mode,
      gates: Object.fromEntries([...run.gates].map(([name, gate]) => {
        const held = findEvent(run, 'gate-held', name);
        const released = findEvent(run, 'gate-released', name);
        return [name, { open: gate.open, held: Boolean(held), released: Boolean(released), heldAtMs: held?.atMs ?? null, releasedAtMs: released?.atMs ?? null }];
      })),
      events: run.events,
    };
  }

  function waitForEvent(run, type, gate) {
    const found = findEvent(run, type, gate);
    if (found) return Promise.resolve(found);
    return new Promise((resolve) => {
      const listener = (event) => {
        if (event.type === type && (gate === undefined || event.gate === gate)) {
          changes.off(run.id, listener);
          resolve(event);
        }
      };
      changes.on(run.id, listener);
    });
  }

  const server = createServer(async (request, response) => {
    try {
      const url = new URL(request.url ?? '/', 'http://127.0.0.1');
      const pathname = url.pathname;

      if (pathname === '/health') {
        return sendJson(response, { ok: true });
      }
      if (pathname === '/control/state') {
        return sendJson(response, snapshot(getRun(url.searchParams.get('run'))));
      }
      if (pathname === '/control/wait') {
        const run = getRun(url.searchParams.get('run'));
        const type = url.searchParams.get('event');
        const gate = url.searchParams.get('gate') ?? undefined;
        if (!type) return sendJson(response, { error: 'event is required' }, 400);
        await waitForEvent(run, type, gate);
        return sendJson(response, snapshot(run));
      }
      if (pathname === '/control/release' && request.method === 'POST') {
        const run = getRun(url.searchParams.get('run'));
        const gateName = url.searchParams.get('gate');
        const gate = run.gates.get(gateName);
        if (!gate) return sendJson(response, { error: 'unknown gate' }, 404);
        record(run, 'gate-released', { gate: gateName });
        gate.release();
        return sendJson(response, snapshot(run));
      }
      if (pathname.startsWith('/case/')) {
        const mode = pathname.slice('/case/'.length);
        if (!MODES.has(mode)) return sendJson(response, { error: 'unknown mode' }, 404);
        const run = getRun(url.searchParams.get('run'));
        run.mode = mode;
        record(run, 'document-request', { mode });
        const encodedRun = encodeURIComponent(run.id);
        const stylesheet = mode === 'matching-css'
          ? `<link rel="stylesheet" href="/gate/matching.css?run=${encodedRun}">`
          : mode === 'print-css'
            ? `<link rel="stylesheet" media="print" href="/gate/print.css?run=${encodedRun}">`
            : '';
        const image = mode === 'image'
          ? `<img id="held-image" alt="Held local image" src="/gate/image.svg?run=${encodedRun}">`
          : '';
        const prefix = `<!doctype html><html><head><meta charset="utf-8"><title>Progressive loading ${mode}</title><style>html,body{margin:0;min-height:100%;background:#fff;color:#141e28;font:18px/1.5 Arial,sans-serif}main{padding:28px}#early-link{color:rgb(10,80,200)}</style>${stylesheet}</head><body><main><h1 id="early-heading">Progressive loading before the tail</h1><p id="early-paragraph">This paragraph arrived as a complete node before the streamed tail.</p><a id="early-link" href="/destination?from=early&amp;run=${encodedRun}">Open the early destination</a>${image}`;
        response.writeHead(200, {
          'content-type': 'text/html; charset=utf-8',
          'cache-control': 'no-store',
          'x-content-type-options': 'nosniff',
        });
        response.flushHeaders();
        response.write(prefix);
        record(run, 'prefix-sent', { mode });
        record(run, 'gate-held', { gate: 'tail' });
        await run.gates.get('tail').released;
        if (response.destroyed) return;
        response.write('<p id="tail-paragraph">The held tail is now available.</p></main></body></html>');
        record(run, 'tail-sent');
        response.end();
        return;
      }
      if (pathname === '/gate/matching.css') {
        const run = getRun(url.searchParams.get('run'));
        record(run, 'gate-held', { gate: 'matching-css' });
        await run.gates.get('matching-css').released;
        if (response.destroyed) return;
        record(run, 'matching-css-sent');
        const importUrl = `/assets/discovered.css?run=${encodeURIComponent(run.id)}`;
        response.writeHead(200, {
          'content-type': 'text/css; charset=utf-8',
          'cache-control': 'no-store',
        });
        response.end(`@import url("${importUrl}");\nbody{background:rgb(255,238,238)}\n#early-paragraph{color:rgb(192,0,0)}`);
        return;
      }
      if (pathname === '/gate/print.css') {
        const run = getRun(url.searchParams.get('run'));
        record(run, 'gate-held', { gate: 'print-css' });
        await run.gates.get('print-css').released;
        if (response.destroyed) return;
        record(run, 'print-css-sent');
        response.writeHead(200, {
          'content-type': 'text/css; charset=utf-8',
          'cache-control': 'no-store',
        });
        response.end('@media print{#early-paragraph{color:rgb(0,140,0)}}');
        return;
      }
      if (pathname === '/gate/image.svg') {
        const run = getRun(url.searchParams.get('run'));
        record(run, 'gate-held', { gate: 'image' });
        await run.gates.get('image').released;
        if (response.destroyed) return;
        record(run, 'image-sent');
        const svg = '<svg xmlns="http://www.w3.org/2000/svg" width="48" height="32"><rect width="48" height="32" fill="#284d76"/><circle cx="24" cy="16" r="8" fill="#f5c542"/></svg>';
        response.writeHead(200, {
          'content-type': 'image/svg+xml',
          'content-length': Buffer.byteLength(svg),
          'cache-control': 'no-store',
        });
        response.end(svg);
        return;
      }
      if (pathname === '/assets/discovered.css') {
        const run = getRun(url.searchParams.get('run'));
        record(run, 'css-discovered-request');
        response.writeHead(200, {
          'content-type': 'text/css; charset=utf-8',
          'cache-control': 'no-store',
        });
        response.end('#early-paragraph{font-weight:700}#early-link{text-decoration-thickness:3px}');
        return;
      }
      if (pathname === '/destination') {
        const run = getRun(url.searchParams.get('run'));
        record(run, 'destination-request');
        response.writeHead(200, {
          'content-type': 'text/html; charset=utf-8',
          'cache-control': 'no-store',
        });
        response.end('<!doctype html><html><head><meta charset="utf-8"><title>Destination reached</title></head><body><p id="destination">The early link destination loaded.</p></body></html>');
        return;
      }
      return sendJson(response, { error: 'not found' }, 404);
    } catch (error) {
      if (!response.headersSent) {
        sendJson(response, { error: error instanceof Error ? error.message : String(error) }, 500);
      } else {
        response.destroy(error instanceof Error ? error : undefined);
      }
    }
  });

  server.listen(port, '127.0.0.1');
  await once(server, 'listening');
  const address = server.address();
  const baseUrl = `http://127.0.0.1:${address.port}`;

  return {
    url: baseUrl,
    async state(runId) {
      const response = await fetch(`${baseUrl}/control/state?run=${encodeURIComponent(runId)}`);
      if (!response.ok) throw new Error(`state request failed: ${response.status}`);
      return response.json();
    },
    async waitFor(runId, event, gate) {
      const query = new URLSearchParams({ run: runId, event });
      if (gate) query.set('gate', gate);
      const response = await fetch(`${baseUrl}/control/wait?${query}`);
      if (!response.ok) throw new Error(`event wait failed: ${response.status}`);
      return response.json();
    },
    async release(runId, gate) {
      const response = await fetch(`${baseUrl}/control/release?run=${encodeURIComponent(runId)}&gate=${encodeURIComponent(gate)}`, { method: 'POST' });
      if (!response.ok) throw new Error(`gate release failed: ${response.status}`);
      return response.json();
    },
    async close() {
      for (const run of runs.values()) {
        for (const gate of run.gates.values()) gate.release();
      }
      server.closeAllConnections();
      await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
      changes.removeAllListeners();
    },
  };
}
