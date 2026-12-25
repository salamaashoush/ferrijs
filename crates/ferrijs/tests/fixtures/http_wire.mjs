// What `node:http` puts on the wire and in which order it says so. Run by
// `node_http.rs`, which compares with `http_wire.node.json`, recorded from Node 27.
import http from 'node:http';
import net from 'node:net';
import { once } from 'node:events';

const seen = {};
const serve = async (heard, options = {}) => {
  const server = http.createServer(options, heard).listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server;
};
const plain = (text) => text.replace(/Date: .*?\r\n/g, 'Date: now\r\n').split('\r\n');
const send = (server, ...parts) => new Promise((resolve) => {
  const socket = net.connect(server.address().port, '127.0.0.1');
  let all = '';
  socket.setEncoding('latin1').on('data', (part) => (all += part)).on('close', () => resolve(plain(all))).on('error', () => {});
  parts.forEach((part) => socket.write(part));
});
const get = (path, more = '') => `GET ${path} HTTP/1.1\r\nHost: acme\r\n${more}\r\n`;
const LAST = 'Connection: close\r\n';

const ANSWERS = {
  text: (_, res) => res.end('hello'),
  empty: (_, res) => res.end(),
  buffer: (_, res) => res.end(Buffer.from('bytes')),
  latin: (_, res) => res.end('é', 'latin1'),
  hex: (_, res) => res.end('616263', 'hex'),
  chunks: (_, res) => { res.write('one'); res.write('two'); res.end('three'); },
  later: (_, res) => { res.write('one'); setTimeout(() => res.end('two'), 5); },
  sized: (_, res) => { res.setHeader('Content-Length', 6); res.write('one'); res.end('two'); },
  status: (_, res) => { res.writeHead(418, 'Short and stout', { 'X-A': ['1', '2'], 'x-b': 3 }); res.end('tea'); },
  merged: (_, res) => { res.setHeader('X-A', 'set'); res.setHeader('x-c', 'kept'); res.writeHead(200, { 'x-a': 'written' }); res.end('m'); },
  pairs: (_, res) => { res.writeHead(200, ['X-A', '1', 'X-A', '2']); res.end('p'); },
  numbered: (_, res) => { res.setHeader('x', '1'); res.setHeader('10', 'a'); res.setHeader('2', 'b'); res.end('n'); },
  nothing: (_, res) => { res.statusCode = 204; res.end('ignored'); },
  unchanged: (_, res) => { res.statusCode = 304; res.end(); },
  trailers: (_, res) => { res.setHeader('Trailer', 'X-T'); res.write('a'); res.addTrailers({ 'X-T': 'end' }); res.end(); },
  removed: (_, res) => { res.removeHeader('Date'); res.removeHeader('Connection'); res.end('r'); },
  hints: (_, res) => { res.writeEarlyHints({ link: '</a.css>; rel=preload' }); res.end('h'); },
  cork: (_, res) => { res.cork(); res.write('a'); res.write('b'); res.uncork(); res.end('c'); },
  spy: (_, res) => { const { write } = res.socket; let sizes = 0; res.socket.write = function (...args) { sizes++; return write.apply(this, args); }; res.end('s'); seen.spied = sizes > 0; },
};
const server = await serve((req, res) => ANSWERS[req.url.slice(1)](req, res));
for (const name of Object.keys(ANSWERS)) seen[name] = await send(server, get(`/${name}`, LAST));
seen.kept = await send(server, get('/text') + get('/sized') + get('/nothing') + get('/text', LAST));
seen.old = await send(server, 'GET /text HTTP/1.0\r\n\r\n');
seen.oldChunks = await send(server, 'GET /chunks HTTP/1.0\r\n\r\n');
seen.head = await send(server, `HEAD /text HTTP/1.1\r\nHost: acme\r\n${LAST}\r\n`);
seen.noHost = await send(server, 'GET /text HTTP/1.1\r\n\r\n');
seen.badMethod = await send(server, 'FETCH / HTTP/1.1\r\n\r\n');
seen.badExpect = await send(server, get('/text', `Expect: tea\r\n${LAST}`));
seen.goOn = await send(server, `POST /text HTTP/1.1\r\nHost: acme\r\nExpect: 100-continue\r\nContent-Length: 1\r\n${LAST}\r\nx`);
server.close();

// Both of two requests sent at once are heard before either is answered, and are
// answered in the order they came in.
{
  const waiting = [];
  const server = await serve((req, res) => {
    waiting.push([req.url, res]);
    if (waiting.length === 2) for (const [url, res] of waiting.reverse()) res.end(url);
  });
  seen.pipelined = await send(server, get('/1') + get('/2', LAST));
  server.close();
}

// The order things are said in.
{
  const said = [];
  const server = await serve((req, res) => {
    for (const event of ['end', 'close']) req.on(event, () => said.push(`request ${event}`));
    for (const event of ['prefinish', 'finish', 'close']) res.on(event, () => said.push(`answer ${event}`));
    req.resume();
    res.write('a', () => said.push('written'));
    res.end('b', () => said.push('ended'));
  });
  await new Promise((resolve) => {
    const req = http.request({ port: server.address().port, host: '127.0.0.1', method: 'POST', agent: false }, (res) => {
      said.push('response');
      res.resume().on('end', () => said.push('response end')).on('close', () => said.push('response close'));
    });
    for (const event of ['socket', 'finish']) req.on(event, () => said.push(`client ${event}`));
    req.on('close', () => setTimeout(resolve, 20)).end('body');
  });
  // Between the two ends there is no telling which comes first.
  seen.client = said.filter((one) => /client|response/.test(one));
  seen.server = said.filter((one) => /request |answer|written|ended/.test(one));
  server.close();
}

// The agent's books, and what a request is told when it fails.
{
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
  const server = await serve((_, res) => setTimeout(() => res.end('ok'), 2));
  const { port } = server.address();
  const count = (lists) => Object.values(lists).map((list) => list.length);
  const ask = () => new Promise((resolve) => http.get({ port, host: '127.0.0.1', agent }, (res) => res.resume().on('end', resolve)));
  const both = [ask(), ask()];
  await new Promise(setImmediate);
  seen.agentBusy = [count(agent.sockets), count(agent.requests), count(agent.freeSockets), agent.totalSocketCount];
  await Promise.all(both);
  await new Promise((resolve) => setTimeout(resolve, 5));
  seen.agentIdle = [count(agent.sockets), count(agent.requests), count(agent.freeSockets), agent.totalSocketCount];
  seen.agentName = agent.getName({ host: 'acme', port: 80, family: 6, localAddress: '::1' });
  agent.destroy();
  server.close();
}
const failure = (run) => { try { run(); return null; } catch (error) { return [error.name, error.code, error.message]; } };
const message = () => new http.OutgoingMessage();
seen.failures = [
  () => message().setHeader('a b', 1), () => message().setHeader('a'), () => message().setHeader('a', 'b\r\nc: d'), () => message().setHeader('a', ['b', '\n']),
  () => message().appendHeader('a', '\0'), () => message().write('x'), () => message().addTrailers({ 'a b': 1 }), () => message().getHeader(1),
  () => http.request({ method: 'A B' }), () => http.request({ path: '/a b' }), () => http.request({ protocol: 'ftp:' }), () => http.request({ hostname: 1 }),
  () => http.request({ agent: {} }), () => new http.Agent({ scheduling: 'x' }), () => http.createServer({ headersTimeout: 2, requestTimeout: 1 }),
  () => http.createServer({ requireHostHeader: 1 }), () => http.validateHeaderName(''), () => http.validateHeaderValue('a', undefined),
  () => new http.ServerResponse({ method: 'GET', httpVersionMajor: 1, httpVersionMinor: 1 }).writeHead(99),
].map(failure);

export default seen;
