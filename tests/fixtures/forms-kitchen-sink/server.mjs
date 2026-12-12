import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const fixtureRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const host = '127.0.0.1';
const port = Number(process.env.PORT ?? 4173);
const staticRoutes = new Map([
  ['/', ['forms-kitchen-sink.html', 'text/html; charset=utf-8']],
  ['/forms-kitchen-sink.html', ['forms-kitchen-sink.html', 'text/html; charset=utf-8']],
  ['/forms-kitchen-sink/more.html', ['forms-kitchen-sink/more.html', 'text/html; charset=utf-8']],
  ['/forms-kitchen-sink/showcase.css', ['forms-kitchen-sink/showcase.css', 'text/css; charset=utf-8']],
  ['/forms-kitchen-sink/diagram.svg', ['forms-kitchen-sink/diagram.svg', 'image/svg+xml']],
  ['/wikipedia/en.wikipedia.org/offline-assets/media-0004.png', [
    'wikipedia/en.wikipedia.org/offline-assets/media-0004.png',
    'image/png',
  ]],
]);

function sendHtml(response, html, status = 200) {
  response.writeHead(status, {
    'cache-control': 'no-store',
    'content-type': 'text/html; charset=utf-8',
  });
  response.end(html);
}

function escapeHtml(value) {
  return value.replace(/[&<>"']/g, (character) => ({
    '&': '&amp;',
    '<': '&lt;',
    '>': '&gt;',
    '"': '&quot;',
    "'": '&#39;',
  })[character]);
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url ?? '/', `http://${host}`);

  if (request.method === 'GET' && url.pathname === '/cookie/set') {
    response.writeHead(302, {
      'cache-control': 'no-store',
      location: '/cookie/check',
      'set-cookie': 'showcase_session=active; Path=/; Max-Age=3600; HttpOnly',
    });
    response.end();
    return;
  }

  if (request.method === 'GET' && url.pathname === '/cookie/check') {
    const hasCookie = (request.headers.cookie ?? '')
      .split(/;\s*/)
      .includes('showcase_session=active');
    const status = hasCookie ? 'Cookie status: present.' : 'Cookie status: absent.';
    sendHtml(response, `<!doctype html><html lang="en"><meta charset="utf-8"><title>Cookie roundtrip</title><body><main><h1>Cookie roundtrip</h1><p>${status}</p><p><a href="/cookie/check">Check again</a></p><p><a href="/cookie/clear">Clear and check</a></p><p><a href="/">Return to showcase</a></p></main></body></html>`);
    return;
  }

  if (request.method === 'GET' && url.pathname === '/cookie/clear') {
    response.writeHead(302, {
      'cache-control': 'no-store',
      location: '/cookie/check',
      'set-cookie': 'showcase_session=; Path=/; Max-Age=0; HttpOnly',
    });
    response.end();
    return;
  }

  if (request.method === 'POST' && url.pathname === '/submit') {
    const chunks = [];
    let size = 0;
    for await (const chunk of request) {
      size += chunk.length;
      if (size > 8192) {
        sendHtml(response, '<h1>Request too large</h1>', 413);
        return;
      }
      chunks.push(chunk);
    }
    const fields = new URLSearchParams(Buffer.concat(chunks).toString('utf8'));
    const note = escapeHtml(fields.get('note') ?? '');
    sendHtml(response, `<!doctype html><html lang="en"><meta charset="utf-8"><title>POST received</title><body><main><h1>POST received</h1><p>Local form submission reached the loopback server.</p><p>Note: ${note}</p><a href="/">Return to showcase</a></main></body></html>`);
    return;
  }

  if (request.method === 'GET' && url.pathname === '/slow') {
    response.writeHead(200, {
      'cache-control': 'no-store',
      'content-type': 'text/html; charset=utf-8',
    });
    response.write('<!doctype html><html lang="en"><meta charset="utf-8"><title>Streamed response</title><body><main><h1>Streamed response</h1><p>First content arrived while the response is still open.</p>');
    setTimeout(() => {
      response.end('<p>The later response chunk arrived after a short delay.</p><p><a href="/">Return to showcase</a></p></main></body></html>');
    }, 700);
    return;
  }

  if (request.method === 'GET') {
    const route = staticRoutes.get(url.pathname);
    if (route) {
      try {
        const body = await readFile(join(fixtureRoot, route[0]));
        response.writeHead(200, {
          'cache-control': 'no-store',
          'content-length': body.length,
          'content-type': route[1],
        });
        response.end(body);
      } catch {
        sendHtml(response, '<h1>Showcase file unavailable</h1>', 500);
      }
      return;
    }
  }

  sendHtml(response, '<h1>Not found</h1>', 404);
});

if (!Number.isInteger(port) || port < 0 || port > 65535) {
  throw new Error('PORT must be an integer between 0 and 65535');
}

server.listen(port, host, () => {
  const address = server.address();
  console.log(`Showcase server listening at http://${host}:${address.port}/`);
});

const stop = () => server.close(() => process.exit(0));
process.once('SIGINT', stop);
process.once('SIGTERM', stop);
