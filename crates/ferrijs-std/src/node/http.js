// `node:http`: the classes a script meets. Bytes are `http_wire.rs`'s, and
// sockets the realm's `node:net`: what a socket may reach is decided
// there, for a request as for any other connection.
export default function load({ net, stream, events, Buffer, native }) {
  const { Readable } = stream;
  const { HttpReader, HttpHeaders, METHODS, gather, frame, checkName, checkValue, STATUS_CODES, hears } = native;
  const { EventEmitter } = events;
  const MAX_HEADER = 16 * 1024;
  const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  const BAD_VALUE = /[^\t\x20-\x7e\x80-\xff]/;
  const [HEAD, BODY, END, TAKEN_OVER, FAULT] = [1, 2, 3, 4, 5];
  const EMPTY = Buffer.alloc(0);
  const LAST_CHUNK = Buffer.from("0\r\n\r\n");

  function coded(Base, code, message) {
    const error = new Base(message);
    error.code = code;
    return error;
  }
  const hangUp = () => coded(Error, "ECONNRESET", "socket hang up");
  const inherit = (child, parent) => {
    Object.setPrototypeOf(child.prototype, parent.prototype);
    Object.setPrototypeOf(child, parent);
  };

  const validateHeaderName = (name, label) => void checkName(name, label);
  const validateHeaderValue = (name, value) => void checkValue(name, value);

  const faulty = ([code, reason], chunk) =>
    Object.assign(coded(Error, code, `Parse Error: ${reason}`), { reason, rawPacket: chunk });

  // ---- messages

  // A server's connection as its messages have it, held by `http_server.rs`:
  // as much of a socket as they use. The socket itself is made for whoever
  // asks for one.
  function Link() {}
  Object.assign(Link.prototype, {
    connecting: false,
    readable: true,
    writableLength: 0,
    writableEnded: false,
    writableCorked: 0,
    writableHighWaterMark: 65536,
    readableHighWaterMark: 65536,
    _bytesDispatched: 0,
    _real: null,
    _paused: false,
    _active() {},
    cork() {},
    uncork() {},
    write(bytes, callback) {
      this._handle.write(bytes, callback ?? (() => {}));
      return false;
    },
    pause() {
      this._paused = true;
      this._handle.read(false);
    },
    resume() {
      this._paused = false;
      this._handle.read(true);
    },
    isPaused() {
      return this._paused;
    },
    destroy(error) {
      if (this._real) this._real.destroy(error);
      else this._handle.close();
    },
    setTimeout(ms, message) {
      const socket = real(this);
      (this._timed ??= new Set()).add(message);
      socket.setTimeout(ms);
    },
  });
  Object.defineProperties(Link.prototype, {
    destroyed: { get() { return native.standing(this)[2]; } },
    writable: { get() { return !native.standing(this)[2]; } },
    _idle: { get() { return native.standing(this)[0]; } },
    _requests: { get() { return Number(native.standing(this)[1]); } },
  });
  function real(link) {
    if (link._real) return link._real;
    const server = link._server;
    const socket = (link._real = server._socket({ handle: link._handle, allowHalfOpen: true }));
    link._hears = hears(socket);
    socket._names = link._handle.names();
    if (link._over) socket.destroy();
    else socket.server = socket._server = server;
    socket.on("error", () => {});
    socket.on("timeout", () => {
      let heard = false;
      for (const message of link._timed ?? []) if (!message.writableFinished) heard = message.emit("timeout", socket) || heard;
      heard = server.emit("timeout", socket) || heard;
      if (!heard && socket.listenerCount("timeout") === 1) socket.destroy();
    });
    return socket;
  }
  const settle = (response) => {
    response.destroyed = response._closed = true;
    if (response._events !== undefined) queueMicrotask(() => response.emit("close"));
    native.settle(response._socket, response.shouldKeepAlive);
  };
  const FIELDS = {
    socket: {
      configurable: true,
      enumerable: true,
      get() {
        const socket = this._socket;
        return socket instanceof Link ? real(socket) : socket;
      },
      set(value) {
        this._socket = value;
      },
    },
    _fields: {
      configurable: true,
      get() {
        return (this._own ??= new HttpHeaders());
      },
    },
  };

  const STARTED = Symbol("started");
  // A stream only once something asks for what a stream does: most requests
  // have no body, and their handlers never look.
  function start(message) {
    if (message[STARTED]) return;
    message[STARTED] = true;
    const { _events, _eventsCount, _early } = message;
    Readable.call(message, { autoDestroy: true, highWaterMark: message._socket?.readableHighWaterMark });
    if (_eventsCount) {
      message._events = _events;
      message._eventsCount = _eventsCount;
    }
    message._early = null;
    if (_early) for (const part of _early) message.push(part);
    if (message.complete) message.push(null);
  }

  function IncomingMessage(socket) {
    if (!(this instanceof IncomingMessage)) return new IncomingMessage(socket);
    this._socket = socket;
    this.url = "";
    this.method = null;
    this.complete = false;
  }
  inherit(IncomingMessage, Readable);
  // On the prototype, so that a message starts as few properties as it can.
  Object.assign(IncomingMessage.prototype, {
    httpVersionMajor: 1,
    httpVersionMinor: 1,
    httpVersion: "1.1",
    joinDuplicateHeaders: false,
    aborted: false,
    upgrade: false,
    statusCode: null,
    statusMessage: null,
    _consumed: false,
    _socket: null,
    complete: false,
    rawTrailers: Object.freeze([]),
    shouldKeepAlive: true,
    _dumped: false,
    _early: null,
  });
  for (const name of ["on", "addListener", "once", "prependListener", "prependOnceListener", "read", "pipe", "pause", "resume", "setEncoding", "unshift", "push", "wrap", "iterator", Symbol.asyncIterator, "map", "filter", "forEach", "toArray", "some", "find", "every", "flatMap", "drop", "take", "reduce", "compose"]) {
    const own = Readable.prototype[name];
    if (typeof own !== "function") continue;
    IncomingMessage.prototype[name] = function (...args) {
      start(this);
      return Reflect.apply(own, this, args);
    };
  }
  for (const name of ["_readableState", "readable", "readableEnded", "readableFlowing", "readableLength", "readableHighWaterMark", "readableObjectMode", "readableEncoding", "readableAborted", "readableDidRead", "destroyed", "closed", "errored"]) {
    const own = Object.getOwnPropertyDescriptor(Readable.prototype, name);
    Object.defineProperty(IncomingMessage.prototype, name, {
      configurable: true,
      get() {
        start(this);
        return own?.get ? own.get.call(this) : this[name];
      },
      set(value) {
        // The stream puts its own state here as it starts.
        if (own?.set) own.set.call(this, value);
        else Object.defineProperty(this, name, { value, writable: true, configurable: true, enumerable: true });
      },
    });
  }

  function distinct(raw) {
    const headers = { __proto__: null };
    for (let i = 0; i < raw.length; i += 2) (headers[raw[i].toLowerCase()] ??= []).push(raw[i + 1]);
    return headers;
  }
  for (const [name, raw, make] of [
    ["headers", null, (message) => (native.isNative(message) ? native.headers(message) : gather(message.rawHeaders, message.joinDuplicateHeaders))],
    ["trailers", "rawTrailers", (message, raw) => gather(raw, message.joinDuplicateHeaders)],
    ["headersDistinct", "rawHeaders", (_, list) => distinct(list)],
    ["trailersDistinct", "rawTrailers", (_, list) => distinct(list)],
  ]) {
    const kept = Symbol(name);
    Object.defineProperty(IncomingMessage.prototype, name, {
      configurable: true,
      enumerable: true,
      get() {
        return (this[kept] ??= make(this, raw && this[raw]));
      },
      set(value) {
        this[kept] = value;
      },
    });
  }
  const RAW = Symbol("rawHeaders");
  Object.defineProperties(IncomingMessage.prototype, {
    ...FIELDS,
    rawHeaders: {
      configurable: true,
      enumerable: true,
      get() {
        return (this[RAW] ??= native.isNative(this) ? native.rawHeaders(this) : []);
      },
      set(value) {
        this[RAW] = value;
      },
    },
  });
  Object.defineProperty(IncomingMessage.prototype, "connection", {
    configurable: true,
    get() {
      return this.socket;
    },
    set(value) {
      this.socket = value;
    },
  });
  Object.assign(IncomingMessage.prototype, {
    _read() {
      this._consumed = true;
      if (this._socket?.readable && this._socket.isPaused?.()) this._socket.resume();
    },
    destroy(error) {
      if (!this[STARTED]) {
        // Nobody has looked at it, so there is nobody to tell.
        if (this.complete && !error) return this;
        start(this);
      }
      return Readable.prototype.destroy.call(this, error);
    },
    _destroy(error, callback) {
      if (!this.readableEnded || !this.complete) {
        this.aborted = true;
        this.emit("aborted");
      }
      if (this._socket && !this._socket.destroyed && this.aborted) this._socket.destroy(error);
      if (!error && !this.complete) error = coded(Error, "ECONNRESET", "aborted");
      // Without a listener it would end the program, and the script may have
      // no interest in a body it never read.
      if (error && this.listenerCount("error") === 0) error = null;
      queueMicrotask(() => callback(error));
    },
    // Let what nobody will read go by.
    _dump() {
      if (this._dumped) return;
      this._dumped = true;
      if (this[STARTED]) this.resume();
      else this._early = null;
    },
    setTimeout(ms, callback) {
      if (callback) this.on("timeout", callback);
      this._socket.setTimeout(ms, this);
      return this;
    },
  });

  function begin(message, head) {
    if (head.minor !== 1) {
      message.httpVersionMinor = head.minor;
      message.httpVersion = `1.${head.minor}`;
    }
    message.rawHeaders = head.raw;
    if (head.upgrade) message.upgrade = true;
    message.shouldKeepAlive = head.keepAlive;
    return message;
  }
  function take(message, part) {
    if (message._dumped) return;
    if (message[STARTED]) {
      if (!message.push(part)) message._socket?.pause();
      return;
    }
    // Kept for whoever asks, up to what a stream would hold back at.
    (message._early ??= []).push(part);
    message._earlySize = (message._earlySize ?? 0) + part.length;
    if (message._earlySize >= 65536) message._socket?.pause();
  }
  function finished(message, trailers) {
    if (trailers) message.rawTrailers = trailers;
    message.complete = true;
    if (message[STARTED]) message.push(null);
    const socket = message._socket;
    if (socket?.isPaused()) socket.resume();
  }

  // Not a `Writable`: a message is mostly one `end(body)`, which goes out with
  // its head in a single write.
  function OutgoingMessage() {
    this._socket = null;
  }
  inherit(OutgoingMessage, stream.Stream);
  Object.assign(OutgoingMessage.prototype, {
    _own: undefined,
    _header: null,
    _headerSent: false,
    finished: false,
    destroyed: false,
    sendDate: false,
    shouldKeepAlive: true,
    useChunkedEncodingByDefault: true,
    chunkedEncoding: false,
    strictContentLength: false,
    writable: true,
    writableFinished: false,
    writableCorked: 0,
    errored: null,
    _hasBody: true,
    _trailer: "",
    _waiting: null,
    _sent: 0,
    _pending: 0,
    _contentLength: undefined,
    _announced: undefined,
    _needsDrain: false,
    _onDone: null,
    _keepAliveTimeout: 0,
    _endsWithSocket: false,
  });

  const once = (message, action) => {
    if (message._header !== null) {
      throw coded(Error, "ERR_HTTP_HEADERS_SENT", `Cannot ${action} headers after they are sent to the client`);
    }
  };
  const mustName = (name) => {
    if (typeof name !== "string") throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "name" argument must be of type string.');
    return name;
  };
  // A string in the encoding asked for, or the bytes of a view.
  function content(chunk, encoding) {
    if (typeof chunk === "string") {
      return encoding === undefined || encoding === null || encoding === "utf8" || encoding === "utf-8" ? chunk : Buffer.from(chunk, encoding);
    }
    if (ArrayBuffer.isView(chunk)) return chunk;
    throw coded(
      TypeError,
      "ERR_INVALID_ARG_TYPE",
      `The "chunk" argument must be of type string or an instance of Buffer or Uint8Array. Received ${chunk === null ? "null" : typeof chunk}`,
    );
  }
  const sizeOf = (chunk) => (typeof chunk === "string" ? Buffer.byteLength(chunk) : chunk.byteLength);

  Object.assign(OutgoingMessage.prototype, {
    setHeader: native.setHeader,
    setHeaders(headers) {
      once(this, "set");
      if (typeof headers?.[Symbol.iterator] !== "function" || Array.isArray(headers)) {
        throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "headers" argument must be an instance of Headers or Map.');
      }
      const cookies = [];
      for (const [name, value] of headers) {
        if (name === "set-cookie") cookies.push(...[value].flat());
        else this.setHeader(name, value);
      }
      if (cookies.length) this.setHeader("set-cookie", cookies);
      return this;
    },
    appendHeader(name, value) {
      const known = this.getHeader(name);
      return this.setHeader(name, known === undefined ? value : [known, value].flat());
    },
    getHeader(name) {
      return this._fields.get(mustName(name));
    },
    getHeaderNames() {
      return this._fields.names(false);
    },
    getRawHeaderNames() {
      return this._fields.names(true);
    },
    getHeaders() {
      const headers = { __proto__: null };
      for (const name of this._fields.names(false)) headers[name] = this._fields.get(name);
      return headers;
    },
    hasHeader(name) {
      return this._fields.has(mustName(name));
    },
    removeHeader(name) {
      once(this, "remove");
      this._fields.remove(mustName(name));
      if (name.toLowerCase() === "date") this.sendDate = false;
    },
    addTrailers(trailers) {
      for (const [name, value] of Array.isArray(trailers) ? trailers : Object.entries(trailers)) {
        this._trailer += `${checkName(name, "Trailer name")}: ${checkValue(name, value)}\r\n`;
      }
    },
    flushHeaders() {
      if (this._header === null) this._implicitHeader();
      this._sendHead();
    },
    // Settle the head, with all of the content behind it where that is known.
    _storeHeader(firstLine) {
      const whole = this._whole;
      const [bytes, chunked, keepAlive, upgrades, announced] = this._fields.render(
        firstLine,
        {
          body: this._hasBody,
          length: this._contentLength,
          chunks: this.useChunkedEncodingByDefault,
          date: this.sendDate,
          keepAlive: this.shouldKeepAlive,
          idle: this._keepAliveTimeout || this._socket?._idles || 0,
          closes: this._endsWithSocket === true,
        },
        whole,
      );
      this.chunkedEncoding = chunked;
      this.shouldKeepAlive = keepAlive;
      this._upgrades = upgrades;
      this._announced = announced;
      this._header = bytes;
      this._complete = whole !== undefined;
    },
    _sendHead(callback) {
      if (this._headerSent) return;
      this._headerSent = true;
      this._raw(this._header, callback);
    },
    // To the socket, or kept until there is one to send on. Answers whether
    // there is room for more.
    _raw(bytes, callback) {
      const socket = this._socket;
      if (socket === null || this._waiting !== null) {
        (this._waiting ??= []).push([bytes, callback]);
        return false;
      }
      if (socket.destroyed) {
        callback?.(null);
        return false;
      }
      // Past the stream's own bookkeeping when there is nothing in it.
      const handle = socket._handle;
      if (handle && !socket.connecting && socket.writableLength === 0 && !socket.writableEnded && socket.writableCorked === 0) {
        const sent = handle.tryWrite(bytes);
        socket._bytesDispatched += sent;
        if (sent === bytes.length) {
          socket._active();
          callback?.(null);
          return true;
        }
        if (sent > 0) bytes = bytes.subarray(sent);
      }
      return socket.write(bytes, callback);
    },
    _flush() {
      const waiting = this._waiting;
      this._waiting = null;
      if (waiting) for (const [bytes, callback] of waiting) this._raw(bytes, callback);
      if (this._needsDrain && !this.finished) {
        this._needsDrain = false;
        this.emit("drain");
      }
    },
    write(chunk, encoding, callback) {
      if (typeof encoding === "function") [encoding, callback] = [undefined, encoding];
      chunk = content(chunk, encoding);
      const refused = this.finished
        ? coded(Error, "ERR_STREAM_WRITE_AFTER_END", "write after end")
        : this.destroyed
          ? coded(Error, "ERR_STREAM_DESTROYED", "Cannot call write after a stream was destroyed")
          : null;
      if (refused) {
        queueMicrotask(() => {
          callback?.(refused);
          if (this.finished) this.emit("error", refused);
        });
        return false;
      }
      if (this._header === null) this._implicitHeader();
      this._sendHead();
      const size = sizeOf(chunk);
      if (!this._hasBody || size === 0) {
        if (callback) queueMicrotask(() => callback(null));
        return true;
      }
      this._sent += size;
      if (this.strictContentLength && this._announced !== undefined && this._sent > Number(this._announced)) throw this._mismatch();
      this._pending += size;
      const room = this._raw(this.chunkedEncoding ? frame(chunk) : typeof chunk === "string" ? Buffer.from(chunk) : chunk, (error) => {
        this._pending -= size;
        if (callback) queueMicrotask(() => callback(error));
        if (this._needsDrain && this._pending === 0 && !this.finished) {
          this._needsDrain = false;
          queueMicrotask(() => this.emit("drain"));
        }
      });
      if (!room) this._needsDrain = true;
      return room;
    },
    _mismatch() {
      return coded(
        Error,
        "ERR_HTTP_CONTENT_LENGTH_MISMATCH",
        `Response body's content-length of ${this._sent} byte(s) does not match the content-length of ${this._announced} byte(s) set in header`,
      );
    },
    end: native.end,
    _end(chunk, encoding, callback) {
      if (typeof chunk === "function") [chunk, encoding, callback] = [undefined, undefined, chunk];
      else if (typeof encoding === "function") [encoding, callback] = [undefined, encoding];
      if (this.finished) {
        if (callback) {
          if (this.writableFinished) queueMicrotask(() => callback(coded(Error, "ERR_STREAM_ALREADY_FINISHED", "Cannot call end after a stream was finished")));
          else this.once("finish", callback);
        }
        return this;
      }
      if (callback) this.once("finish", callback);
      const done = () => this._done();
      if (this._header === null) {
        // All of it is here, so its length can be said and it goes at once.
        const whole = chunk == null ? EMPTY : content(chunk, encoding);
        this._sent = sizeOf(whole);
        if (this._contentLength === undefined) this._contentLength = this._sent;
        if (!this._trailer) this._whole = whole;
        this._implicitHeader();
        this._whole = undefined;
        if (this._complete) {
          if (this.strictContentLength && this._announced !== undefined && this._hasBody && this._sent !== Number(this._announced)) throw this._mismatch();
          this.finished = true;
          this._sendHead(done);
          return this;
        }
        this._sent = 0;
      }
      if (chunk != null && sizeOf(content(chunk, encoding)) > 0) this.write(chunk, encoding);
      this.finished = true;
      this._sendHead();
      if (this.strictContentLength && this._announced !== undefined && this._hasBody && this._sent !== Number(this._announced)) throw this._mismatch();
      if (this._hasBody && this.chunkedEncoding) {
        this._raw(this._trailer ? Buffer.from(`0\r\n${this._trailer}\r\n`, "latin1") : LAST_CHUNK, done);
      } else this._raw(EMPTY, done);
      return this;
    },
    _done() {
      if (this.writableFinished) return;
      this.writableFinished = true;
      // One turn for both, and none of it where nobody listens.
      queueMicrotask(() => {
        if (this._events !== undefined) this.emit("finish");
        if (this._onDone !== null) this._onDone();
        else if (this._socket instanceof Link) settle(this);
      });
    },
    cork() {
      this.writableCorked++;
      this._socket?.cork();
    },
    uncork() {
      if (this.writableCorked > 0) this.writableCorked--;
      this._socket?.uncork();
    },
    pipe() {
      this.emit("error", coded(Error, "ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable"));
    },
    _implicitHeader() {
      throw coded(Error, "ERR_METHOD_NOT_IMPLEMENTED", "The _implicitHeader() method is not implemented");
    },
    setTimeout(ms, callback) {
      if (callback) this.on("timeout", callback);
      if (this._socket) this._socket.setTimeout(ms, this);
      else this.once("socket", (socket) => socket.setTimeout(ms));
      return this;
    },
    destroy(error) {
      if (this.destroyed) return this;
      this.destroyed = true;
      this.errored = error ?? null;
      if (this._socket) this._socket.destroy(error);
      else this.once("socket", (socket) => socket.destroy(error));
      return this;
    },
    [Symbol.asyncDispose]() {
      this.destroy();
      return Promise.resolve();
    },
  });
  Object.defineProperties(OutgoingMessage.prototype, {
    writableEnded: { configurable: true, get() { return this.finished; } },
    writableLength: { configurable: true, get() { return this._pending; } },
    writableHighWaterMark: { configurable: true, get() { return this._socket?.writableHighWaterMark ?? 65536; } },
    writableObjectMode: { configurable: true, get() { return false; } },
    writableNeedDrain: { configurable: true, get() { return !this.destroyed && !this.finished && this._needsDrain; } },
    closed: { configurable: true, get() { return this._closed === true; } },
    headersSent: { configurable: true, enumerable: true, get() { return this._header !== null; } },
    connection: { configurable: true, get() { return this.socket; }, set(value) { this.socket = value; } },
    ...FIELDS,
    _headers: { configurable: true, get() { return this.getHeaders(); } },
  });

  // ---- the server

  function ServerResponse(request, options) {
    if (!(this instanceof ServerResponse)) return new ServerResponse(request, options);
    this._socket = null;
    this.req = request;
    if (request.method === "HEAD") this._hasBody = false;
    if (request.httpVersionMinor === 0) {
      this.useChunkedEncodingByDefault = false;
      this.shouldKeepAlive = false;
    }
    if (options?.strictContentLength) this.strictContentLength = true;
  }
  inherit(ServerResponse, OutgoingMessage);
  Object.assign(ServerResponse.prototype, {
    sendDate: true,
    _endsWithSocket: true,
    statusCode: 200,
    statusMessage: undefined,
    writeHead(status, reason, headers) {
      once(this, "write");
      if (typeof reason !== "string") [reason, headers] = [undefined, reason ?? headers];
      const code = status | 0;
      if (code < 100 || code > 999) throw coded(RangeError, "ERR_HTTP_INVALID_STATUS_CODE", `Invalid status code: ${status}`);
      this.statusCode = code;
      this.statusMessage = reason ?? (this.statusMessage || STATUS_CODES[code] || "unknown");
      if (reason !== undefined && BAD_VALUE.test(this.statusMessage)) throw coded(TypeError, "ERR_INVALID_CHAR", "Invalid character in statusMessage");
      if (Array.isArray(headers)) {
        const pairs = Array.isArray(headers[0]) ? headers : headers.flatMap((name, i) => (i % 2 ? [] : [[name, headers[i + 1]]]));
        for (const [name] of pairs) this._fields.remove(String(name));
        for (const [name, value] of pairs) this.appendHeader(name, value);
      } else if (headers) for (const name of Object.keys(headers)) if (headers[name] !== undefined) this.setHeader(name, headers[name]);
      if (code === 204 || code === 304 || code < 200) {
        this._hasBody = false;
        this._contentLength = undefined;
      }
      this._storeHeader(`HTTP/1.1 ${code} ${this.statusMessage}\r\n`);
      return this;
    },
    writeHeader(...args) {
      return this.writeHead(...args);
    },
    _implicitHeader() {
      this.writeHead(this.statusCode);
    },
    _information(line, headers, callback) {
      let text = `HTTP/1.1 ${line}\r\n`;
      for (const [name, value] of Object.entries(headers ?? {})) {
        for (const one of [value].flat()) {
          text += `${checkName(name, "Header name")}: ${checkValue(name, one)}\r\n`;
        }
      }
      this._raw(Buffer.from(`${text}\r\n`, "latin1"), callback);
    },
    writeContinue(callback) {
      this._continued = true;
      this._information("100 Continue", undefined, callback);
    },
    writeProcessing(callback) {
      this._information("102 Processing", undefined, callback);
    },
    writeEarlyHints({ link, ...rest }, callback) {
      this._information("103 Early Hints", { Link: [link].flat().join(", "), ...rest }, callback);
    },
    writeInformation(status, headers, callback) {
      this._information(`${status} ${STATUS_CODES[status] ?? "unknown"}`, headers, callback);
    },
    assignSocket(socket) {
      this._socket = socket;
      if (this._events !== undefined) this.emit("socket", socket);
      if (this._waiting !== null || this._needsDrain) this._flush();
    },
    detachSocket() {
      this._socket = null;
    },
  });

  native.ownHead(ServerResponse.prototype.writeHead);

  const isUsual = (server) =>
    !server.timeout &&
    !server.maxRequestsPerSocket &&
    server.maxConnections === undefined &&
    server._IncomingMessage === IncomingMessage &&
    server._ServerResponse === ServerResponse &&
    server.requireHostHeader &&
    !server.joinDuplicateHeaders &&
    !server.strictContentLength &&
    server.listenerCount("connection") === 1 &&
    server.listenerCount("timeout") === 0;

  // The client went, or what it sent made no sense: nobody will be answered.
  function leave(request, response) {
    if (request && (request._events !== undefined || !request.complete)) request.destroy(coded(Error, "ECONNRESET", "aborted"));
    if (response && !response.writableFinished) {
      response.destroyed = response._closed = true;
      if (response._events !== undefined) response.emit("close");
    }
  }

  const makePlan = (server) => ({
    server,
    link: Link.prototype,
    message: IncomingMessage.prototype,
    response: ServerResponse.prototype,
    most: server.maxHeaderSize || MAX_HEADER,
    open(link) {
      link._server = server;
      link._idles = server.keepAliveTimeout;
      server._sockets.add(link);
    },
    hand(link, late) {
      server._sockets.delete(link);
      const { refuse } = serve(server, real(link));
      if (late) refuse(coded(Error, "ERR_HTTP_REQUEST_TIMEOUT", "Request timeout"));
      return link._hears;
    },
    take,
    finished,
    dump: (request) => request._dump(),
    fault(link, about, request, response) {
      const { refuse } = serve(server, real(link));
      refuse(faulty(about), response?._headerSent);
      leave(request, response);
    },
    gone(link, request, response, error) {
      if (error && server.listenerCount("clientError") > 0) server.emit("clientError", error, real(link));
      leave(request, response);
    },
    over(link) {
      link._over = true;
      server._sockets.delete(link);
      if (link._real) return void link._real.destroy();
      server._connections--;
      server._closeIfDone();
    },
  });

  function serve(server, socket) {
    // A request that comes before the last is answered waits its turn.
    const queue = [];
    let request = null;
    let last = false;
    server._sockets.add(socket);
    socket._requests = 0;
    if (server.timeout) socket.setTimeout(server.timeout);

    const idle = () => {
      if (!server.keepAliveTimeout) return;
      socket._idle = true;
      if (socket.timeout !== server.keepAliveTimeout) socket.setTimeout(server.keepAliveTimeout);
    };
    const next = () => {
      const response = queue[0];
      if (response && response._socket === null) response.assignSocket(socket);
    };
    const refuse = (error, begun = queue[0]?._headerSent) => {
      error.rawPacket ??= undefined;
      if (!server.emit("clientError", error, socket)) {
        if (socket.writable && !begun) {
          const status = error.code === "HPE_HEADER_OVERFLOW" ? 431 : error.code === "ERR_HTTP_REQUEST_TIMEOUT" ? 408 : 400;
          socket.write(`HTTP/1.1 ${status} ${STATUS_CODES[status]}\r\nConnection: close\r\n\r\n`);
        }
        socket.destroy();
      }
    };
    let late = server.headersTimeout
      ? setTimeout(() => refuse(coded(Error, "ERR_HTTP_REQUEST_TIMEOUT", "Request timeout")), server.headersTimeout).unref()
      : undefined;

    const parser = new HttpReader(true, server.maxHeaderSize || MAX_HEADER);
    const on = {
      head(head) {
        if (late !== undefined) {
          clearTimeout(late);
          late = undefined;
        }
        socket._idle = false;
        // The idle clock runs on; it is looked at when it goes off.
        if (socket.timeout !== server.timeout && server.timeout) socket.setTimeout(server.timeout);
        request = begin(new server._IncomingMessage(socket), head);
        request.method = head.method;
        request.url = head.url;
        request.joinDuplicateHeaders = server.joinDuplicateHeaders;
        if (head.upgrade) {
          if (head.method === "CONNECT" || server.listenerCount("upgrade") > 0) return;
          // Nobody here speaks the other protocol, so it stays this one.
          request.upgrade = false;
        }
        answer(request, head);
      },
    };

    function answer(request, head) {
      const response = new server._ServerResponse(request, server);
      if (!head.keepAlive || last) response.shouldKeepAlive = false;
      response._keepAliveTimeout = server.keepAliveTimeout;
      socket._requests++;
      if (server.maxRequestsPerSocket && socket._requests >= server.maxRequestsPerSocket) response.shouldKeepAlive = false;
      queue.push(response);
      next();
      response._onDone = () => {
        queue.shift();
        response.detachSocket(socket);
        if (!request._consumed) request._dump();
        response.destroyed = response._closed = true;
        if (response._events !== undefined) queueMicrotask(() => response.emit("close"));
        if (response._upgrades && response.statusCode === 101) return;
        if (!response.shouldKeepAlive || !server.listening) {
          last = true;
          socket.destroySoon();
        } else if (queue.length === 0) idle();
        else next();
      };
      if (!head.host && head.minor === 1 && server.requireHostHeader) {
        response.writeHead(400, ["Connection", "close"]);
        return void response.end();
      }
      const expects = head.expect;
      if (expects !== undefined && head.minor === 1) {
        if (/(?:^|\W)100-continue(?:$|\W)/i.test(expects)) {
          if (server.emit("checkContinue", request, response)) return;
          response.writeContinue();
        } else if (server.emit("checkExpectation", request, response)) return;
        else {
          response.writeHead(417);
          return void response.end();
        }
      }
      server.emit("request", request, response);
    }

    const data = (chunk) => {
      const heard = parser.feed(chunk);
      for (let i = 0; i < heard.length; i += 2) {
        const about = heard[i + 1];
        switch (heard[i]) {
          case HEAD:
            on.head(about);
            break;
          case BODY:
            take(request, about);
            break;
          case END:
            finished(request, about);
            break;
          case TAKEN_OVER: {
            if (!request.upgrade) return data(about);
            release();
            socket.setTimeout(0);
            if (!server.emit(request.method === "CONNECT" ? "connect" : "upgrade", request, socket, about)) socket.destroy();
            return;
          }
          case FAULT:
            release();
            refuse(faulty(about, chunk));
        }
      }
    };
    const end = () => {
      if (parser.finish() !== 0) return refuse(coded(Error, "HPE_INVALID_EOF_STATE", "Parse Error: Invalid EOF state"));
      // Node takes a client that has finished sending for one that left.
      last = true;
      socket.end();
    };
    const fail = (error) => {
      if (!server.emit("clientError", error, socket)) socket.destroy(error);
    };
    const timeout = () => {
      if (socket._idle) return socket.destroy();
      // The clock of an idle spell that a request has ended since.
      if (!server.timeout && socket.timeout === server.keepAliveTimeout) return;
      const heard = [request?.emit("timeout", socket), queue[0]?.emit("timeout", socket), server.emit("timeout", socket)];
      if (!heard.includes(true)) socket.destroy();
    };
    const release = () => {
      clearTimeout(late);
      socket._tap = null;
      socket.off("end", end).off("error", fail).off("timeout", timeout).off("close", close);
      server._sockets.delete(socket);
    };
    const close = () => {
      clearTimeout(late);
      server._sockets.delete(socket);
      if (request && !request.complete) request.destroy(coded(Error, "ECONNRESET", "aborted"));
      for (const response of queue.splice(0)) {
        response.destroyed = response._closed = true;
        response.emit("close");
      }
    };
    socket._tap = data;
    socket.on("end", end).on("error", fail).on("timeout", timeout).on("close", close);
    socket.resume();
    return { refuse };
  }

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    if (typeof options === "function") [options, listener] = [{}, options];
    options = { ...options };
    this._configure(options);
    net.Server.call(this, { allowHalfOpen: true, noDelay: options.noDelay ?? true, keepAlive: options.keepAlive });
    if (listener) this.on("request", listener);
    this.on("connection", (socket) => serve(this, socket));
  }
  inherit(Server, net.Server);
  const serving = {
    // Shared with `node:https`, whose server is not one of these.
    _configure(options) {
      this._sockets = new Set();
      this._IncomingMessage = options.IncomingMessage || IncomingMessage;
      this._ServerResponse = options.ServerResponse || ServerResponse;
      this.timeout = 0;
      this.keepAliveTimeout = options.keepAliveTimeout ?? 65000;
      this.headersTimeout = options.headersTimeout ?? 60000;
      this.requestTimeout = options.requestTimeout ?? 300000;
      this.maxHeadersCount = null;
      this.maxRequestsPerSocket = 0;
      this.maxHeaderSize = options.maxHeaderSize;
      this.requireHostHeader = options.requireHostHeader ?? true;
      this.joinDuplicateHeaders = Boolean(options.joinDuplicateHeaders);
      this.strictContentLength = Boolean(options.strictContentLength);
    },
    setTimeout(ms, callback) {
      if (typeof ms === "function") [ms, callback] = [undefined, ms];
      if (ms !== undefined) this.timeout = ms;
      if (callback) this.on("timeout", callback);
      return this;
    },
    closeAllConnections() {
      for (const socket of this._sockets) socket.destroy();
    },
    closeIdleConnections() {
      for (const socket of this._sockets) if (socket._idle || socket._requests === 0) socket.destroy();
    },
    close(callback) {
      net.Server.prototype.close.call(this, callback);
      this.closeIdleConnections();
      return this;
    },
  };
  Object.assign(Server.prototype, serving, {
    _accept(handle) {
      if (!isUsual(this)) return net.Server.prototype._accept.call(this, handle);
      this._connections++;
      const { noDelay, keepAlive, keepAliveInitialDelay } = this._options;
      if (noDelay) handle.setNoDelay(true);
      if (keepAlive) handle.setKeepAlive(true, Number(keepAliveInitialDelay) || 0);
      return makePlan(this);
    },
  });

  // ---- the client

  function Agent(options) {
    if (!(this instanceof Agent)) return new Agent(options);
    EventEmitter.call(this);
    this.options = { __proto__: null, noDelay: true, path: null, ...options };
    this.requests = { __proto__: null };
    this.sockets = { __proto__: null };
    this.freeSockets = { __proto__: null };
    this.keepAliveMsecs = this.options.keepAliveMsecs || 1000;
    this.keepAlive = this.options.keepAlive || false;
    this.maxSockets = this.options.maxSockets || Infinity;
    this.maxFreeSockets = this.options.maxFreeSockets || 256;
    this.maxTotalSockets = this.options.maxTotalSockets || Infinity;
    this.scheduling = this.options.scheduling || "lifo";
    this.totalSocketCount = 0;
    this.on("free", (socket, options) => this._release(socket, options));
  }
  inherit(Agent, EventEmitter);
  Agent.defaultMaxSockets = Infinity;
  const pull = (lists, name, entry) => {
    const at = lists[name]?.indexOf(entry) ?? -1;
    if (at < 0) return false;
    lists[name].splice(at, 1);
    if (lists[name].length === 0) delete lists[name];
    return true;
  };
  Object.assign(Agent.prototype, {
    defaultPort: 80,
    protocol: "http:",
    createConnection: net.createConnection,
    getName({ host = "localhost", port = "", localAddress = "", family, socketPath } = {}) {
      return `${host}:${port}:${localAddress}${family === 4 || family === 6 ? `:${family}` : ""}${socketPath ? `:${socketPath}` : ""}`;
    },
    addRequest(request, options, port, localAddress) {
      if (typeof options === "string") options = { host: options, port, localAddress };
      options = { ...options, ...this.options };
      if (options.socketPath) options.path = options.socketPath;
      const name = this.getName(options);
      let socket;
      while ((socket = this.scheduling === "fifo" ? this.freeSockets[name]?.shift() : this.freeSockets[name]?.pop())) {
        if (this.freeSockets[name].length === 0) delete this.freeSockets[name];
        if (!socket.destroyed && socket.writable) break;
      }
      if (socket) {
        this.reuseSocket(socket, request);
        (this.sockets[name] ??= []).push(socket);
        return request.onSocket(socket);
      }
      if ((this.sockets[name]?.length ?? 0) < this.maxSockets && this.totalSocketCount < this.maxTotalSockets) {
        this._open(request, options, name);
      } else {
        request._wanted = options;
        (this.requests[name] ??= []).push(request);
      }
    },
    _open(request, options, name) {
      this.createSocket(request, options, (error, socket) => {
        if (error) return request.onSocket(null, error);
        if (request.destroyed) return socket.destroy();
        request.onSocket(socket);
      });
    },
    createSocket(request, options, callback) {
      options = { ...options, ...this.options };
      if (options.socketPath) options.path = options.socketPath;
      const name = this.getName(options);
      let answered = false;
      const created = (error, socket) => {
        if (answered) return;
        answered = true;
        if (error) return callback(error);
        (this.sockets[name] ??= []).push(socket);
        this.totalSocketCount++;
        socket._agentName = name;
        socket.on("free", () => this.emit("free", socket, options));
        socket.on("close", () => this.removeSocket(socket, options));
        socket.on("timeout", () => {
          if (this.freeSockets[name]?.includes(socket)) socket.destroy();
        });
        callback(null, socket);
      };
      const socket = this.createConnection(options, created);
      if (socket) created(null, socket);
    },
    _release(socket, options) {
      const name = this.getName(options);
      const waiting = this.requests[name]?.shift();
      if (this.requests[name]?.length === 0) delete this.requests[name];
      if (waiting && socket.writable) {
        this.reuseSocket(socket, waiting);
        return waiting.onSocket(socket);
      }
      const free = (this.freeSockets[name] ??= []);
      if (!this.keepAlive || !socket.writable || free.length >= this.maxFreeSockets || !this.keepSocketAlive(socket)) {
        if (free.length === 0) delete this.freeSockets[name];
        return socket.destroy();
      }
      pull(this.sockets, name, socket);
      free.push(socket);
    },
    keepSocketAlive(socket) {
      socket.setKeepAlive(true, this.keepAliveMsecs);
      socket.unref();
      if (this.options.timeout) socket.setTimeout(this.options.timeout);
      return true;
    },
    reuseSocket(socket, request) {
      request.reusedSocket = true;
      socket.ref();
    },
    removeSocket(socket, options) {
      const name = this.getName(options);
      if (pull(this.sockets, name, socket) || pull(this.freeSockets, name, socket)) this.totalSocketCount--;
      const waiting = this.requests[name]?.shift();
      if (this.requests[name]?.length === 0) delete this.requests[name];
      if (waiting) this._open(waiting, waiting._wanted, name);
    },
    destroy() {
      for (const lists of [this.freeSockets, this.sockets]) {
        for (const list of Object.values(lists)) for (const socket of [...list]) socket.destroy();
      }
    },
  });

  function urlOptions(url) {
    const strip = (host) => (host.startsWith("[") ? host.slice(1, -1) : host);
    const options = {
      protocol: url.protocol,
      hostname: strip(url.hostname),
      path: `${url.pathname || ""}${url.search || ""}`,
      href: url.href,
    };
    if (url.port !== "") options.port = Number(url.port);
    if (url.username || url.password) options.auth = `${decodeURIComponent(url.username)}:${decodeURIComponent(url.password)}`;
    return options;
  }

  function ClientRequest(input, options, callback) {
    if (!(this instanceof ClientRequest)) return new ClientRequest(input, options, callback);
    OutgoingMessage.call(this);
    if (typeof input === "string") input = urlOptions(new URL(input));
    else if (input instanceof URL) input = urlOptions(input);
    else [input, options, callback] = [{}, input, options];
    if (typeof options === "function") [options, callback] = [{}, options];
    options = { ...input, ...options };

    let { agent } = options;
    const fallback = options._defaultAgent || globalAgent;
    if (agent === false) agent = new fallback.constructor();
    else if (agent == null) agent = typeof options.createConnection === "function" ? undefined : fallback;
    else if (typeof agent.addRequest !== "function") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "options.agent" property must be one of Agent-like Object, undefined, or false.');
    }
    const protocol = options.protocol || (agent ?? fallback).protocol;
    const expected = (agent ?? fallback).protocol || "http:";
    if (protocol !== expected) {
      throw coded(TypeError, "ERR_INVALID_PROTOCOL", `Protocol "${protocol}" not supported. Expected "${expected}"`);
    }
    // One that is not a path would write lines of its own into the head.
    if (options.path && /[^\x21-\xff]/.test(String(options.path))) {
      throw coded(TypeError, "ERR_UNESCAPED_CHARACTERS", "Request path contains unescaped characters");
    }
    for (const name of ["hostname", "host"]) {
      if (options[name] != null && typeof options[name] !== "string") {
        throw coded(TypeError, "ERR_INVALID_ARG_TYPE", `The "options.${name}" property must be of type string or one of undefined or null.`);
      }
    }
    if (options.method != null && typeof options.method !== "string") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "options.method" property must be of type string.');
    }
    const method = (this.method = (options.method || "GET").toUpperCase());
    if (!TOKEN.test(method)) throw coded(TypeError, "ERR_INVALID_HTTP_TOKEN", `Method must be a valid HTTP token ["${method}"]`);
    const defaultPort = options.defaultPort || agent?.defaultPort || fallback.defaultPort;
    const port = (options.port = options.port || defaultPort || 80);
    const host = (options.host = options.hostname || options.host || "localhost");
    this.agent = agent;
    this.path = options.path || "/";
    this.host = host;
    this.protocol = protocol;
    this.aborted = false;
    this.res = null;
    this.reusedSocket = false;
    this.maxHeaderSize = options.maxHeaderSize;
    this.joinDuplicateHeaders = Boolean(options.joinDuplicateHeaders);
    this.shouldKeepAlive = Boolean(agent?.keepAlive);
    this.useChunkedEncodingByDefault = !["GET", "HEAD", "DELETE", "OPTIONS", "TRACE", "CONNECT"].includes(method);
    if (callback) this.once("response", callback);

    if (Array.isArray(options.headers)) {
      const flat = options.headers;
      if (Array.isArray(flat[0])) for (const [name, value] of flat) this.appendHeader(name, value);
      else for (let i = 0; i < flat.length; i += 2) this.appendHeader(flat[i], flat[i + 1]);
    } else if (options.headers) {
      for (const name of Object.keys(options.headers)) this.setHeader(name, options.headers[name]);
    }
    if (!this.hasHeader("host") && options.setHost !== false && options.setDefaultHeaders !== false) {
      const named = host.includes(":") && !host.startsWith("[") ? `[${host}]` : host;
      this.setHeader("Host", Number(port) === Number(defaultPort) ? named : `${named}:${port}`);
    }
    if (options.auth && !this.hasHeader("authorization")) {
      this.setHeader("Authorization", `Basic ${Buffer.from(options.auth).toString("base64")}`);
    }
    if (options.timeout !== undefined) {
      this.timeout = Number(options.timeout);
      this.once("socket", (socket) => socket.setTimeout(this.timeout));
    }
    const { signal } = options;
    if (signal) {
      const abort = () => {
        const error = new Error("The operation was aborted", { cause: signal.reason });
        error.name = "AbortError";
        error.code = "ABORT_ERR";
        this.destroy(error);
      };
      if (signal.aborted) queueMicrotask(abort);
      else {
        signal.addEventListener("abort", abort, { once: true });
        this.once("close", () => signal.removeEventListener("abort", abort));
      }
    }
    if (this.hasHeader("expect")) this.flushHeaders();
    if (agent) agent.addRequest(this, options);
    else {
      this.shouldKeepAlive = false;
      const connected = (error, socket) => {
        if (this._given) return;
        this._given = true;
        this.onSocket(socket, error);
      };
      const socket = (options.createConnection || net.createConnection)(options, connected);
      if (socket) connected(null, socket);
    }
  }
  inherit(ClientRequest, OutgoingMessage);

  function converse(request, socket) {
    let response = null;
    let took = false;
    const over = () => {
      took = true;
      socket._tap = null;
      socket.off("end", end).off("error", fail).off("close", close).off("timeout", timeout);
      if (request.timeout !== undefined) socket.setTimeout(0);
    };
    // Both halves are done: the connection can serve another request.
    const settle = () => {
      if (took || !response?.complete || !request.writableFinished) return;
      over();
      const reusable = request.shouldKeepAlive && response.shouldKeepAlive && !request._closes;
      if (reusable && socket.writable) queueMicrotask(() => socket.emit("free"));
      else socket.destroySoon();
      closed(request);
    };
    const parser = new HttpReader(false, request.maxHeaderSize || MAX_HEADER);
    parser.expect(request.method);
    const on = {
      head(head) {
        if (head.status < 200 && head.status !== 101) {
          if (head.status === 100) request.emit("continue");
          request.emit("information", {
            statusCode: head.status,
            statusMessage: head.reason,
            httpVersion: `1.${head.minor}`,
            httpVersionMajor: 1,
            httpVersionMinor: head.minor,
            headers: gather(head.raw, false),
            rawHeaders: head.raw,
          });
          interim = true;
          return;
        }
        response = begin(new IncomingMessage(socket), head);
        response.statusCode = head.status;
        response.statusMessage = head.reason;
        response.req = request;
        response.joinDuplicateHeaders = request.joinDuplicateHeaders;
        request.res = response;
        if (head.closes) request._closes = true;
        if (head.upgrade || request.method === "CONNECT") return;
        if (request.aborted || !request.emit("response", response)) response._dump();
      },
      end(trailers) {
        if (interim) {
          interim = false;
          return;
        }
        const message = response;
        finished(message, trailers);
        // The reader gets its `end` before the connection moves on.
        if (message.readableEnded) settle();
        else message.once("end", settle);
      },
    };
    let interim = false;
    const takeOver = (rest) => {
      over();
      const name = request.method === "CONNECT" ? "connect" : "upgrade";
      response.complete = true;
      if (request.listenerCount(name) > 0) {
        request._upgraded = true;
        socket._agentName = undefined;
        request.agent?.removeSocket?.(socket, { ...request.agent.options, host: request.host, port: socket.remotePort });
        request.emit(name, response, socket, rest);
      } else {
        socket.destroy();
        if (name === "upgrade") request.emit("error", hangUp());
      }
      closed(request);
    };

    const data = (chunk) => {
      const heard = parser.feed(chunk);
      for (let i = 0; i < heard.length; i += 2) {
        const about = heard[i + 1];
        switch (heard[i]) {
          case HEAD:
            on.head(about);
            // Whatever a proxy says after agreeing belongs to the tunnel.
            if (request.method === "CONNECT" && !interim) {
              const parts = [];
              for (i += 2; i < heard.length; i += 2) if (heard[i] === BODY || heard[i] === TAKEN_OVER) parts.push(heard[i + 1]);
              return takeOver(Buffer.concat(parts));
            }
            break;
          case BODY:
            take(response, about);
            break;
          case END:
            on.end(about);
            break;
          case TAKEN_OVER:
            return takeOver(about);
          case FAULT: {
            over();
            socket.destroy();
            request.emit("error", faulty(about, chunk));
            closed(request);
          }
        }
      }
    };
    const end = () => {
      if (!response) return fail(hangUp());
      const left = parser.finish();
      if (left === 1) on.end();
      else if (left === 2) socket.destroy();
    };
    const fail = (error) => {
      over();
      socket.on("error", () => {});
      socket.destroy();
      if (response && !response.complete) response.destroy(error);
      else if (!response) request.emit("error", error);
      closed(request);
    };
    const close = () => {
      if (took) return;
      if (response) {
        if (parser.finish() === 1) on.end();
        if (!response.complete) response.destroy(coded(Error, "ECONNRESET", "aborted"));
        over();
        closed(request);
      } else fail(request._reason ?? hangUp());
    };
    const timeout = () => {
      if (!request.emit("timeout") && !response) return;
      response?.emit("timeout");
    };
    socket._tap = data;
    socket.on("end", end).on("error", fail).on("close", close).on("timeout", timeout);
    socket.resume();
    request.once("finish", settle);
  }
  const closed = (request) => {
    if (request._closed) return;
    request._closed = true;
    queueMicrotask(() => {
      request.destroyed = true;
      request.emit("close");
    });
  };

  Object.assign(ClientRequest.prototype, {
    _implicitHeader() {
      if (this._header) throw coded(Error, "ERR_HTTP_HEADERS_SENT", "Cannot render headers after they are sent to the client");
      // A body nobody announced, on a method that seldom has one.
      if (this._contentLength === 0 && !this.useChunkedEncodingByDefault) {
        this._contentLength = undefined;
        this._hasBody = false;
        this._whole = this._whole && EMPTY;
      }
      this._storeHeader(`${this.method} ${this.path} HTTP/1.1\r\n`);
      this._hasBody = true;
    },
    onSocket(socket, error) {
      queueMicrotask(() => {
        if (this.destroyed || this._reason) {
          if (socket) {
            socket.on("error", () => {});
            socket.destroy();
          }
          if (this._reason && !this._closed) {
            if (this._reason !== true) this.emit("error", this._reason);
            closed(this);
          }
          return;
        }
        if (error) {
          this.emit("error", error);
          return closed(this);
        }
        this.socket = socket;
        converse(this, socket);
        this.emit("socket", socket);
        this._flush();
      });
    },
    destroy(error) {
      if (this.destroyed || this._reason) return this;
      this._reason = error ?? (this.res ? true : hangUp());
      this.res?._dump();
      if (this.socket) this.socket.destroy(this._reason === true ? undefined : this._reason);
      else if (!this.agent || !this._wanted) {
        // The connection is still being made: `onSocket` finds the reason.
      } else {
        for (const name of Object.keys(this.agent.requests)) pull(this.agent.requests, name, this);
        this.onSocket(null);
      }
      return this;
    },
    abort() {
      if (this.aborted) return;
      this.aborted = true;
      queueMicrotask(() => this.emit("abort"));
      this.destroy();
    },
    setNoDelay(on) {
      this._onSocket((socket) => socket.setNoDelay(on));
    },
    setSocketKeepAlive(on, delay) {
      this._onSocket((socket) => socket.setKeepAlive(on, delay));
    },
    setTimeout(ms, callback) {
      this.timeout = ms;
      if (callback) this.once("timeout", callback);
      this._onSocket((socket) => socket.setTimeout(ms));
      return this;
    },
    clearTimeout(callback) {
      return this.setTimeout(0, callback);
    },
    _onSocket(use) {
      if (this.socket) use(this.socket);
      else this.once("socket", use);
    },
  });

  // `node:https`: the same messages, over sockets that `node:tls` made.
  function https(tls) {
    function SecureAgent(options) {
      if (!(this instanceof SecureAgent)) return new SecureAgent(options);
      Agent.call(this, options);
      this.maxCachedSessions = this.options.maxCachedSessions ?? 100;
    }
    inherit(SecureAgent, Agent);
    // Everything that decides whom a connection trusts, and as whom it speaks:
    // two requests that differ in any of it must not share one.
    const IDENTITY = [
      "ca", "cert", "key", "servername", "rejectUnauthorized", "minVersion", "maxVersion", "ALPNProtocols", "secureContext",
      "checkServerIdentity",
    ];
    const numbers = new WeakMap();
    let last = 0;
    const text = (value) => {
      if (value === undefined || value === null) return "";
      if (Array.isArray(value)) return JSON.stringify(value.map(text));
      if (ArrayBuffer.isView(value)) return Buffer.from(value.buffer, value.byteOffset, value.byteLength).toString("latin1");
      if (typeof value !== "object" && typeof value !== "function") return JSON.stringify(value);
      if (!numbers.has(value)) numbers.set(value, ++last);
      return `#${numbers.get(value)}`;
    };
    Object.assign(SecureAgent.prototype, {
      defaultPort: 443,
      protocol: "https:",
      getName(options = {}) {
        return `${Agent.prototype.getName.call(this, options)}:${IDENTITY.map((name) => text(options[name])).join(":")}`;
      },
      createConnection(...args) {
        const options = args[0] !== null && typeof args[0] === "object" ? { ...args[0] } : { port: args[0], host: args[1], ...args[2] };
        options.servername ??= net.isIP(options.host) ? "" : options.host;
        return tls.connect(options);
      },
    });

    function SecureServer(options, listener) {
      if (!(this instanceof SecureServer)) return new SecureServer(options, listener);
      if (typeof options === "function") [options, listener] = [{}, options];
      options = { ALPNProtocols: ["http/1.1"], ...options, allowHalfOpen: true };
      this._configure(options);
      tls.Server.call(this, options);
      if (listener) this.on("request", listener);
      this.on("secureConnection", (socket) => serve(this, socket));
      this.on("tlsClientError", (error, socket) => {
        if (!this.emit("clientError", error, socket)) socket.destroy(error);
      });
    }
    inherit(SecureServer, tls.Server);
    Object.assign(SecureServer.prototype, serving);

    let globalAgent = new SecureAgent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });
    const request = (...args) => {
      let options = {};
      if (typeof args[0] === "string") options = urlOptions(new URL(args.shift()));
      else if (args[0] instanceof URL) options = urlOptions(args.shift());
      if (args[0] && typeof args[0] !== "function") Object.assign(options, args.shift());
      return new ClientRequest({ ...options, _defaultAgent: globalAgent }, args[0]);
    };
    return {
      Agent: SecureAgent,
      Server: SecureServer,
      createServer: (options, listener) => new SecureServer(options, listener),
      request,
      get(...args) {
        const sent = request(...args);
        sent.end();
        return sent;
      },
      get globalAgent() {
        return globalAgent;
      },
      set globalAgent(agent) {
        globalAgent = agent;
      },
    };
  }

  let globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });
  const request = (...args) => new ClientRequest(...args);
  const module = {
    Agent,
    ClientRequest,
    IncomingMessage,
    METHODS,
    OutgoingMessage,
    STATUS_CODES,
    Server,
    ServerResponse,
    createServer: (options, listener) => new Server(options, listener),
    request,
    get(...args) {
      const sent = request(...args);
      sent.end();
      return sent;
    },
    get globalAgent() {
      return globalAgent;
    },
    set globalAgent(agent) {
      globalAgent = agent;
    },
    get maxHeaderSize() {
      return MAX_HEADER;
    },
    setMaxIdleHTTPParsers() {},
    validateHeaderName,
    validateHeaderValue,
  };
  return [module, https];
}
