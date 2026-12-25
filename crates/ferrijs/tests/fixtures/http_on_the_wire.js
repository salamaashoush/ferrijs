const within = (start) => new Promise((resolve) => start(resolve));
const at = (server) => server.address().port;

const poisoned = () => within((done) => {
  const more = 'HTTP/1.1 200 OK\r\nX-Planted: yes\r\nContent-Length: 0\r\n\r\n';
  let count = 0;
  const server = net.createServer((socket) => {
    const id = ++count;
    socket.on('error', () => {});
    socket.on('data', () => {
      socket.write('HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Id: ' + id + '\r\n\r\nok');
      setImmediate(() => socket.write(more));
    });
  });
  server.listen(0, '127.0.0.1', () => {
    const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
    const seen = [];
    const ask = (left) => http.get({ port: at(server), host: '127.0.0.1', agent }, (answer) => {
      seen.push([answer.headers['x-id'], answer.headers['x-planted'] ?? 'own']);
      answer.resume();
      answer.on('end', () => setTimeout(() => {
        if (left > 0) return ask(left - 1);
        agent.destroy();
        server.close(() => done(seen));
      }, 0));
    });
    ask(2);
  });
});

const wrongAgain = () => within((done) => {
  const seen = [];
  const server = http.createServer();
  let client;
  server.on('clientError', (error, socket) => {
    seen.push([error.code, String(error.rawPacket), socket.listenerCount('error')]);
    if (seen.length < 3) client.write('*');
    else client.end();
  });
  server.listen(0, '127.0.0.1', () => {
    client = net.connect(at(server), '127.0.0.1', () => client.write('*'));
    client.on('close', () => server.close(() => done(seen)));
    client.resume();
  });
});

const reset = () => within((done) => {
  const server = http.createServer((request, response) => {
    response.writeHead(200, { 'Content-Length': 100 });
    response.write('some');
    setTimeout(() => request.socket.resetAndDestroy(), 20);
  });
  server.listen(0, '127.0.0.1', () => {
    const client = net.connect(at(server), '127.0.0.1', () => client.write('GET / HTTP/1.1\r\nHost: a\r\n\r\n'));
    client.resume();
    client.on('end', () => done('ended'));
    client.on('error', (error) => server.close(() => done(error.code)));
  });
});

const nothingYet = () => within((done) => {
  const server = http.createServer();
  server.listen(0, '127.0.0.1', () => {
    server.once('connection', () => {
      server.close(() => done('closed'));
      server.closeIdleConnections();
    });
    net.connect(at(server), '127.0.0.1').on('error', () => {});
  });
});

const slowSecond = () => within((done) => {
  const options = { headersTimeout: 0, requestTimeout: 200, keepAliveTimeout: 0, connectionsCheckingInterval: 50 };
  const server = http.createServer(options, (request, response) => response.end('ok'));
  server.listen(0, '127.0.0.1', () => {
    const client = net.connect(at(server), '127.0.0.1');
    let text = '';
    client.setEncoding('latin1');
    client.on('data', (more) => (text += more));
    client.on('end', () => server.close(() => done(text.match(/HTTP\/1.1 .*/g))));
    client.write('GET / HTTP/1.1\r\nHost: a\r\n\r\nGET / HTTP/1.1\r\nHost: a\r\nConnection: ');
  });
});

return [await poisoned(), await wrongAgain(), await reset(), await nothingYet(), await slowSecond()];
