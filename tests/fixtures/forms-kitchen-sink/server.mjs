import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const fixtureRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const host = '127.0.0.1';
const port = Number(process.env.PORT ?? 4173);
const mediaPath = join(fixtureRoot, 'forms-kitchen-sink', 'video-vp9-testsrc2.webm');
const mediaRoutes = new Set(['progressive', 'chunked', 'range', 'sequential']);
const progressiveStallMs = Number(process.env.MEDIA_STALL_MS ?? 5000);
const rangeStallMs = Number(process.env.MEDIA_RANGE_STALL_MS ?? 6000);
const rangeSeekStallMs = Number(process.env.MEDIA_RANGE_SEEK_STALL_MS ?? 0);
const firstChunkBytes = Math.max(1024, Number(process.env.MEDIA_FIRST_BYTES ?? 48 * 1024));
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

const sleep = (milliseconds) => new Promise((resolveSleep) => setTimeout(resolveSleep, milliseconds));

function mediaTiming(route, status, offset, event) {
  if (process.env.MEDIA_TIMING === '1') {
    console.log(`media route=${route} status=${status} offset=${offset} event=${event}`);
  }
}

async function streamBody(response, body, {
  chunked = false,
  stallAfterFirstMs = 0,
  route = 'unknown',
  status = 200,
  baseOffset = 0,
} = {}) {
  const chunkSize = 16 * 1024;
  for (let offset = 0, index = 0; offset < body.length; index += 1) {
    if (response.destroyed) return;
    const size = index === 0 ? firstChunkBytes : chunkSize;
    const chunk = body.subarray(offset, Math.min(body.length, offset + size));
    response.write(chunk);
    if (index === 0) mediaTiming(route, status, baseOffset + offset, 'first_chunk');
    if (index === 0 && stallAfterFirstMs > 0) {
      mediaTiming(route, status, baseOffset + offset + chunk.length, 'stall');
      await sleep(stallAfterFirstMs);
      mediaTiming(route, status, baseOffset + offset + chunk.length, 'recovered');
    }
    else if (chunked) await sleep(25);
    offset += chunk.length;
  }
  if (!response.destroyed) {
    response.end();
    mediaTiming(route, status, baseOffset + body.length, 'finish');
  }
}

const server = createServer(async (request, response) => {
  const url = new URL(request.url ?? '/', `http://${host}`);

  if (request.method === 'GET' && url.pathname === '/media/redirect.webm') {
    response.writeHead(302, {
      'cache-control': 'no-store',
      location: 'http://example.test/external-video.webm',
    });
    response.end();
    return;
  }

  if (request.method === 'GET' && url.pathname.startsWith('/media/')) {
    const kind = url.pathname.slice('/media/'.length).replace(/\.webm$/, '');
    if (!mediaRoutes.has(kind) || !url.pathname.endsWith('.webm')) {
      sendHtml(response, '<h1>Media route not found</h1>', 404);
      return;
    }
    try {
      const body = await readFile(mediaPath);
      const contentType = 'video/webm';
      if (kind === 'range') {
        const header = request.headers.range;
        if (header) {
          const match = header.match(/^bytes=(\d+)-(\d*)$/);
          if (!match) {
            response.writeHead(416, { 'content-range': `bytes */${body.length}` });
            response.end();
            return;
          }
          const start = Number(match[1]);
          const requestedEnd = match[2] ? Number(match[2]) : body.length - 1;
          if (start >= body.length || requestedEnd < start) {
            response.writeHead(416, { 'content-range': `bytes */${body.length}` });
            response.end();
            return;
          }
          const end = Math.min(requestedEnd, body.length - 1);
          const partial = body.subarray(start, end + 1);
          response.writeHead(206, {
            'accept-ranges': 'bytes',
            'cache-control': 'no-store',
            'content-length': partial.length,
            'content-range': `bytes ${start}-${end}/${body.length}`,
            'content-type': contentType,
          });
          response.flushHeaders();
          await streamBody(response, partial, {
            route: kind,
            status: 206,
            baseOffset: start,
            stallAfterFirstMs: start === 0 ? rangeStallMs : rangeSeekStallMs,
          });
          return;
        }
        response.writeHead(200, {
          'accept-ranges': 'bytes',
          'cache-control': 'no-store',
          'content-length': body.length,
          'content-type': contentType,
        });
        await streamBody(response, body, {
          chunked: true,
          route: kind,
          status: 200,
          stallAfterFirstMs: rangeStallMs,
        });
        return;
      }

      const headers = {
        'cache-control': 'no-store',
        'content-type': contentType,
      };
      if (kind !== 'chunked') headers['content-length'] = body.length;
      response.writeHead(200, headers);
      if (kind === 'progressive') {
        await streamBody(response, body, {
          route: kind,
          status: 200,
          stallAfterFirstMs: progressiveStallMs,
        });
      } else if (kind === 'chunked') {
        await streamBody(response, body, {
          chunked: true,
          route: kind,
          status: 200,
          stallAfterFirstMs: progressiveStallMs,
        });
      } else {
        await streamBody(response, body, {
          chunked: true,
          route: kind,
          status: 200,
          stallAfterFirstMs: 100,
        });
      }
    } catch {
      if (!response.headersSent) sendHtml(response, '<h1>Media file unavailable</h1>', 500);
      else response.destroy();
    }
    return;
  }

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
        let body = await readFile(join(fixtureRoot, route[0]));
        if (route[0] === 'forms-kitchen-sink.html') {
          const media = url.searchParams.get('media');
          if (mediaRoutes.has(media)) {
            body = Buffer.from(body.toString('utf8').replace(
              'src="forms-kitchen-sink/video-vp9-testsrc2.webm"',
              `src="/media/${media}.webm"`,
            ));
          }
        }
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
