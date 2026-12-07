import { createServer as createHttpServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { WebSocket, WebSocketServer } from 'ws';

const fixtureDir = path.dirname(fileURLToPath(import.meta.url));
const pages = new Map([
  ['/', 'index.html'],
  ['/index.html', 'index.html'],
  ['/leave', 'leave.html'],
  ['/leave.html', 'leave.html'],
]);

export async function createChatServer({ port = 4173, observe = () => {} } = {}) {
  const httpServer = createHttpServer(async (request, response) => {
    const pathname = new URL(request.url, 'http://127.0.0.1').pathname;
    const page = request.method === 'GET' ? pages.get(pathname) : undefined;
    if (!page) {
      response.writeHead(404, { 'content-type': 'text/plain; charset=utf-8' });
      response.end('Not found');
      return;
    }

    try {
      const html = await readFile(path.join(fixtureDir, page));
      response.writeHead(200, {
        'cache-control': 'no-store',
        'content-length': html.length,
        'content-type': 'text/html; charset=utf-8',
      });
      response.end(html);
    } catch {
      response.writeHead(500, { 'content-type': 'text/plain; charset=utf-8' });
      response.end('Page unavailable');
    }
  });
  const webSockets = new WebSocketServer({ noServer: true });
  let nextClientId = 1;

  httpServer.on('upgrade', (request, socket, head) => {
    if (new URL(request.url, 'http://127.0.0.1').pathname !== '/ws') {
      socket.destroy();
      return;
    }
    webSockets.handleUpgrade(request, socket, head, (client) => {
      webSockets.emit('connection', client, request);
    });
  });

  webSockets.on('connection', (client) => {
    const clientId = nextClientId++;
    observe({ type: 'arrival', clientId });
    client.on('message', (payload, isBinary) => {
      if (isBinary) return;
      let message;
      try {
        message = JSON.parse(payload.toString());
      } catch {
        return;
      }
      if (typeof message.text !== 'string' || message.text.length === 0 || message.text.length > 1000) return;

      const broadcast = JSON.stringify({ clientId, text: message.text });
      for (const recipient of webSockets.clients) {
        if (recipient.readyState === WebSocket.OPEN) recipient.send(broadcast);
      }
    });
    client.on('close', (code) => {
      observe({ type: 'disconnect', clientId, code });
    });
  });

  await new Promise((resolve, reject) => {
    httpServer.once('error', reject);
    httpServer.listen(port, '127.0.0.1', resolve);
  });
  const address = httpServer.address();

  return {
    url: `http://127.0.0.1:${address.port}/`,
    async close() {
      for (const client of webSockets.clients) client.close(1001, 'Server shutting down');
      await new Promise((resolve) => webSockets.close(resolve));
      await new Promise((resolve, reject) => {
        httpServer.close((error) => error ? reject(error) : resolve());
      });
    },
  };
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  const port = Number(process.env.PORT ?? 4173);
  if (!Number.isInteger(port) || port < 0 || port > 65535) throw new Error('PORT must be an integer between 0 and 65535');
  const chat = await createChatServer({
    port,
    observe: (event) => console.log(JSON.stringify(event)),
  });
  console.log(JSON.stringify({ type: 'listening', url: chat.url }));
  let closing = false;
  const stop = async () => {
    if (closing) return;
    closing = true;
    await chat.close();
  };
  process.once('SIGINT', stop);
  process.once('SIGTERM', stop);
}
