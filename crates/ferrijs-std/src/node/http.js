// `node:http`, over the realm's `node:net`: what a socket may reach is decided
// there, for a request as for any other connection.
export default function load({ net, stream, events, Buffer }) {
  const { Readable, Writable } = stream;
  const { EventEmitter } = events;
  const MAX_HEADER = 16 * 1024;
  const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
  const BAD_VALUE = /[^\t\x20-\x7e\x80-\xff]/;
  const CRLF = Buffer.from("\r\n");

  const METHODS =
    "ACL BIND CHECKOUT CONNECT COPY DELETE GET HEAD LINK LOCK M-SEARCH MERGE MKACTIVITY MKCALENDAR MKCOL MOVE NOTIFY OPTIONS PATCH POST PROPFIND PROPPATCH PURGE PUT QUERY REBIND REPORT SEARCH SOURCE SUBSCRIBE TRACE UNBIND UNLINK UNLOCK UNSUBSCRIBE".split(
      " ",
    );
  const STATUS_CODES = {
    100: "Continue", 101: "Switching Protocols", 102: "Processing", 103: "Early Hints", 200: "OK", 201: "Created",
    202: "Accepted", 203: "Non-Authoritative Information", 204: "No Content", 205: "Reset Content", 206: "Partial Content",
    207: "Multi-Status", 208: "Already Reported", 226: "IM Used", 300: "Multiple Choices", 301: "Moved Permanently",
    302: "Found", 303: "See Other", 304: "Not Modified", 305: "Use Proxy", 307: "Temporary Redirect",
    308: "Permanent Redirect", 400: "Bad Request", 401: "Unauthorized", 402: "Payment Required", 403: "Forbidden",
    404: "Not Found", 405: "Method Not Allowed", 406: "Not Acceptable", 407: "Proxy Authentication Required",
    408: "Request Timeout", 409: "Conflict", 410: "Gone", 411: "Length Required", 412: "Precondition Failed",
    413: "Payload Too Large", 414: "URI Too Long", 415: "Unsupported Media Type", 416: "Range Not Satisfiable",
    417: "Expectation Failed", 418: "I'm a Teapot", 421: "Misdirected Request", 422: "Unprocessable Entity", 423: "Locked",
    424: "Failed Dependency", 425: "Too Early", 426: "Upgrade Required", 428: "Precondition Required",
    429: "Too Many Requests", 431: "Request Header Fields Too Large", 451: "Unavailable For Legal Reasons",
    500: "Internal Server Error", 501: "Not Implemented", 502: "Bad Gateway", 503: "Service Unavailable",
    504: "Gateway Timeout", 505: "HTTP Version Not Supported", 506: "Variant Also Negotiates", 507: "Insufficient Storage",
    508: "Loop Detected", 509: "Bandwidth Limit Exceeded", 510: "Not Extended", 511: "Network Authentication Required",
  };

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

  function validateHeaderName(name, label = "Header name") {
    if (typeof name !== "string" || !TOKEN.test(name)) {
      throw coded(TypeError, "ERR_INVALID_HTTP_TOKEN", `${label} must be a valid HTTP token ["${name}"]`);
    }
  }
  function validateHeaderValue(name, value) {
    if (value === undefined) {
      throw coded(TypeError, "ERR_HTTP_INVALID_HEADER_VALUE", `Invalid value "${value}" for header "${name}"`);
    }
    if (BAD_VALUE.test(value)) throw coded(TypeError, "ERR_INVALID_CHAR", `Invalid character in header content ["${name}"]`);
  }

  // ---- reading messages

  // Takes a connection apart into heads and bodies. Where the two ends could
  // disagree on where a message stops, it is refused rather than guessed at.
  class Parser {
    constructor(request, on) {
      this.request = request;
      this.on = on;
      this.maxHeader = MAX_HEADER;
      this.reset();
      this.held = [];
      this.heldSize = 0;
    }
    reset() {
      this.state = "head";
      this.left = 0;
      this.trailers = null;
    }
    fail(code, reason) {
      const error = coded(Error, code, `Parse Error: ${reason}`);
      error.reason = reason;
      throw error;
    }
    // Takes what has arrived; answers what follows a message that takes the
    // connection over, if one did.
    feed(chunk) {
      if (this.heldSize) {
        this.held.push(chunk);
        chunk = Buffer.concat(this.held);
        this.held = [];
        this.heldSize = 0;
      }
      let at = 0;
      const hold = (limit, code) => {
        const rest = chunk.subarray(at);
        if (rest.length > limit) this.fail(code, code === "HPE_HEADER_OVERFLOW" ? "Header overflow" : "Invalid line");
        if (rest.length) {
          this.held = [rest];
          this.heldSize = rest.length;
        }
      };
      while (at < chunk.length) {
        switch (this.state) {
          case "head": {
            // A client may send empty lines between requests.
            while (this.request && chunk[at] === 13 && chunk[at + 1] === 10) at += 2;
            if (at >= chunk.length) return;
            const end = chunk.indexOf("\r\n\r\n", at, "latin1");
            if (end < 0 || end - at > this.maxHeader) {
              // A line that ends without its carriage return would be waited
              // on for good, and read differently by whatever sent it on.
              const feed = chunk.indexOf(10, at);
              if (feed >= 0 && chunk[feed - 1] !== 13) this.fail("HPE_CR_EXPECTED", "Missing expected CR after header value");
              return hold(this.maxHeader, "HPE_HEADER_OVERFLOW");
            }
            const text = chunk.toString("latin1", at, end);
            at = end + 4;
            const took = this.head(text);
            if (took) return chunk.subarray(at);
            break;
          }
          case "sized": {
            const part = chunk.subarray(at, at + this.left);
            at += part.length;
            this.left -= part.length;
            this.on.body(part);
            if (this.left === 0) this.done();
            break;
          }
          case "rest":
            this.on.body(chunk.subarray(at));
            return;
          case "chunk": {
            const end = chunk.indexOf(CRLF, at);
            if (end < 0) return hold(1024, "HPE_INVALID_CHUNK_SIZE");
            const size = /^([0-9A-Fa-f]{1,13})(?:[ \t]*;[\t\x20-\x7e\x80-\xff]*)?$/.exec(chunk.toString("latin1", at, end));
            if (!size) this.fail("HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
            at = end + 2;
            this.left = parseInt(size[1], 16);
            this.state = this.left ? "data" : "trailers";
            break;
          }
          case "data": {
            if (this.left) {
              const part = chunk.subarray(at, at + this.left);
              at += part.length;
              this.left -= part.length;
              this.on.body(part);
              if (this.left || at >= chunk.length) break;
            }
            if (chunk.length - at < 2) return hold(2, "HPE_STRICT");
            if (chunk[at] !== 13 || chunk[at + 1] !== 10) this.fail("HPE_STRICT", "Expected LF after chunk data");
            at += 2;
            this.state = "chunk";
            break;
          }
          case "trailers": {
            if (chunk[at] === 13 && chunk[at + 1] === 10) {
              at += 2;
              this.done();
              break;
            }
            const end = chunk.indexOf("\r\n\r\n", at, "latin1");
            if (end < 0) return hold(this.maxHeader, "HPE_HEADER_OVERFLOW");
            this.trailers = this.fields(chunk.toString("latin1", at, end).split("\r\n"));
            at = end + 4;
            this.done();
          }
        }
      }
    }
    fields(lines) {
      const raw = [];
      for (const line of lines) {
        const colon = line.indexOf(":");
        const name = line.slice(0, colon);
        // Which refuses a folded line and a space before the colon as well.
        if (colon < 1 || !TOKEN.test(name)) this.fail("HPE_INVALID_HEADER_TOKEN", "Invalid header token");
        const value = line.slice(colon + 1).replace(/^[ \t]+|[ \t]+$/g, "");
        if (BAD_VALUE.test(value)) this.fail("HPE_INVALID_HEADER_TOKEN", "Invalid header value char");
        raw.push(name, value);
      }
      return raw;
    }
    head(text) {
      const lines = text.split("\r\n");
      const first = lines.shift();
      const found = this.request
        ? /^([A-Z-]+) ([\x21-\x7e\x80-\xff]+) HTTP\/(1)\.([01])$/.exec(first)
        : /^HTTP\/(1)\.([01]) ([1-9][0-9]{2})(?: ([\t\x20-\x7e\x80-\xff]*))?$/.exec(first);
      if (!found) {
        if (this.request && !METHODS.includes(first.split(" ")[0])) this.fail("HPE_INVALID_METHOD", "Invalid method encountered");
        this.fail("HPE_INVALID_CONSTANT", this.request ? "Expected HTTP/" : "Expected HTTP/, RTSP/ or ICE/");
      }
      if (this.request && !METHODS.includes(found[1])) this.fail("HPE_INVALID_METHOD", "Invalid method encountered");
      const raw = this.fields(lines);
      const head = this.request
        ? { method: found[1], url: found[2], minor: Number(found[4]), raw }
        : { minor: Number(found[2]), status: Number(found[3]), reason: found[4] ?? "", raw };
      const lengths = [];
      const encodings = [];
      let connection = "";
      let upgrade = false;
      for (let i = 0; i < raw.length; i += 2) {
        const name = raw[i].toLowerCase();
        if (name === "content-length") lengths.push(raw[i + 1]);
        else if (name === "transfer-encoding") encodings.push(raw[i + 1]);
        else if (name === "connection") connection += `,${raw[i + 1].toLowerCase()}`;
        else if (name === "upgrade") upgrade = true;
      }
      const options = connection.split(",").map((option) => option.trim());
      head.keepAlive = head.minor === 1 ? !options.includes("close") : options.includes("keep-alive");
      head.upgrade = head.method === "CONNECT" || (upgrade && options.includes("upgrade") && (this.request || head.status === 101));
      if (lengths.length > 1) this.fail("HPE_UNEXPECTED_CONTENT_LENGTH", "Content-Length already present");
      if (lengths.length && !/^[0-9]{1,15}$/.test(lengths[0])) this.fail("HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length");
      if (lengths.length && encodings.length) {
        this.fail("HPE_INVALID_TRANSFER_ENCODING", "Transfer-Encoding can't be present with Content-Length");
      }
      const codings = encodings.join(",").toLowerCase().split(",").map((coding) => coding.trim());
      const chunked = codings.at(-1) === "chunked";
      if (encodings.length && (codings.slice(0, -1).includes("chunked") || (this.request && !chunked))) {
        this.fail("HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`");
      }
      const { status } = head;
      const bodiless = !this.request && (status < 200 || status === 204 || status === 304);
      const skip = this.on.head(head);
      if (head.upgrade && skip !== "ignore-upgrade") return true;
      if (bodiless || skip === true) this.done();
      else if (chunked) this.state = "chunk";
      else if (lengths.length) {
        this.left = Number(lengths[0]);
        if (this.left) this.state = "sized";
        else this.done();
      } else if (this.request) this.done();
      else {
        // Nothing says where a response ends but the connection closing.
        this.on.closes?.();
        this.state = "rest";
      }
    }
    done() {
      const trailers = this.trailers;
      this.reset();
      this.on.end(trailers ?? []);
    }
    // The other side has finished: whether that leaves a message cut short.
    finish() {
      if (this.state === "rest") {
        this.done();
        return true;
      }
      return this.state === "head" && this.heldSize === 0;
    }
  }

  // ---- messages

  const SINGLE = new Set(
    "age authorization content-length content-type etag expires from host if-modified-since if-unmodified-since last-modified location max-forwards proxy-authorization referer retry-after server user-agent".split(
      " ",
    ),
  );

  function IncomingMessage(socket) {
    if (!(this instanceof IncomingMessage)) return new IncomingMessage(socket);
    Readable.call(this, { autoDestroy: true, highWaterMark: socket?.readableHighWaterMark });
    this.socket = socket;
    this.httpVersionMajor = null;
    this.httpVersionMinor = null;
    this.httpVersion = null;
    this.complete = false;
    this.rawHeaders = [];
    this.rawTrailers = [];
    this.joinDuplicateHeaders = false;
    this.aborted = false;
    this.upgrade = null;
    this.url = "";
    this.method = null;
    this.statusCode = null;
    this.statusMessage = null;
    this._consumed = false;
  }
  inherit(IncomingMessage, Readable);

  function gather(message, raw) {
    const headers = {};
    for (let i = 0; i < raw.length; i += 2) {
      const name = raw[i].toLowerCase();
      const value = raw[i + 1];
      // `__proto__` is a legal header name.
      if (!Object.hasOwn(headers, name)) {
        Object.defineProperty(headers, name, {
          value: name === "set-cookie" ? [value] : value,
          enumerable: true,
          configurable: true,
          writable: true,
        });
      } else if (name === "set-cookie") headers[name].push(value);
      else if (name === "cookie") headers[name] += `; ${value}`;
      else if (message.joinDuplicateHeaders || !SINGLE.has(name)) headers[name] += `, ${value}`;
    }
    return headers;
  }
  function distinct(raw) {
    const headers = { __proto__: null };
    for (let i = 0; i < raw.length; i += 2) (headers[raw[i].toLowerCase()] ??= []).push(raw[i + 1]);
    return headers;
  }
  for (const [name, raw, make] of [
    ["headers", "rawHeaders", gather],
    ["trailers", "rawTrailers", gather],
    ["headersDistinct", "rawHeaders", (_, list) => distinct(list)],
    ["trailersDistinct", "rawTrailers", (_, list) => distinct(list)],
  ]) {
    const kept = Symbol(name);
    Object.defineProperty(IncomingMessage.prototype, name, {
      configurable: true,
      enumerable: true,
      get() {
        return (this[kept] ??= make(this, this[raw]));
      },
      set(value) {
        this[kept] = value;
      },
    });
  }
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
      if (this.socket?.readable && this.socket.isPaused?.()) this.socket.resume();
    },
    _destroy(error, callback) {
      if (!this.readableEnded || !this.complete) {
        this.aborted = true;
        this.emit("aborted");
      }
      if (this.socket && !this.socket.destroyed && this.aborted) this.socket.destroy(error);
      if (!error && !this.complete) error = coded(Error, "ECONNRESET", "aborted");
      // Without a listener it would end the program, and the script may have
      // no interest in a body it never read.
      if (error && this.listenerCount("error") === 0) error = null;
      queueMicrotask(() => callback(error));
    },
    // Let what nobody will read go by.
    _dump() {
      if (!this._dumped) {
        this._dumped = true;
        this.resume();
      }
    },
    setTimeout(ms, callback) {
      if (callback) this.on("timeout", callback);
      this.socket.setTimeout(ms);
      return this;
    },
  });

  function begin(message, head) {
    message.httpVersionMajor = 1;
    message.httpVersionMinor = head.minor;
    message.httpVersion = `1.${head.minor}`;
    message.rawHeaders = head.raw;
    message.upgrade = head.upgrade;
    message.shouldKeepAlive = head.keepAlive;
    return message;
  }
  function take(message, part) {
    if (!message._dumped && !message.push(part)) message.socket?.pause();
  }
  function finished(message, trailers) {
    message.rawTrailers = trailers;
    message.complete = true;
    message.push(null);
    message.socket?.resume?.();
  }

  function OutgoingMessage() {
    Writable.call(this, { decodeStrings: true, autoDestroy: false, emitClose: false });
    this._fields = new Map();
    this._header = null;
    this.finished = false;
    this.sendDate = false;
    this.shouldKeepAlive = true;
    this.useChunkedEncodingByDefault = true;
    this.chunkedEncoding = false;
    this._hasBody = true;
    this._trailer = "";
    this.socket = null;
    this._waiting = [];
    this._sent = 0;
  }
  inherit(OutgoingMessage, Writable);

  let dateText;
  const date = () => {
    if (!dateText) {
      dateText = new Date().toUTCString();
      setTimeout(() => (dateText = undefined), 1000 - (Date.now() % 1000)).unref();
    }
    return dateText;
  };
  const once = (message, action) => {
    if (message._header) {
      throw coded(Error, "ERR_HTTP_HEADERS_SENT", `Cannot ${action} headers after they are sent to the client`);
    }
  };

  Object.assign(OutgoingMessage.prototype, {
    setHeader(name, value) {
      once(this, "set");
      validateHeaderName(name);
      for (const one of Array.isArray(value) ? value : [value]) validateHeaderValue(name, one);
      this._fields.set(name.toLowerCase(), [name, value]);
      return this;
    },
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
      return this.setHeader(this._fields.get(name.toLowerCase())?.[0] ?? name, known === undefined ? value : [known, value].flat());
    },
    getHeader(name) {
      if (typeof name !== "string") throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "name" argument must be of type string.');
      return this._fields.get(name.toLowerCase())?.[1];
    },
    getHeaderNames() {
      return [...this._fields.keys()];
    },
    getRawHeaderNames() {
      return [...this._fields.values()].map(([name]) => name);
    },
    getHeaders() {
      const headers = { __proto__: null };
      for (const [name, [, value]] of this._fields) headers[name] = value;
      return headers;
    },
    hasHeader(name) {
      return this._fields.has(String(name).toLowerCase());
    },
    removeHeader(name) {
      once(this, "remove");
      this._fields.delete(String(name).toLowerCase());
      if (String(name).toLowerCase() === "date") this.sendDate = false;
    },
    addTrailers(trailers) {
      for (const [name, value] of Array.isArray(trailers) ? trailers : Object.entries(trailers)) {
        validateHeaderName(name, "Trailer name");
        validateHeaderValue(name, value);
        this._trailer += `${name}: ${value}\r\n`;
      }
    },
    flushHeaders() {
      if (!this._header) this._implicitHeader();
      this._sendHead();
    },
    // Settle the head: the lines asked for, and those the framing needs.
    _storeHeader(firstLine, extra) {
      let text = firstLine;
      const seen = new Set();
      const values = {};
      const add = (name, value) => {
        const key = name.toLowerCase();
        seen.add(key);
        values[key] = String(Array.isArray(value) ? value.join(", ") : value).toLowerCase();
        for (const one of Array.isArray(value) && key !== "cookie" ? value : [Array.isArray(value) ? value.join("; ") : value]) {
          validateHeaderValue(name, one);
          text += `${name}: ${one}\r\n`;
        }
      };
      for (const [name, value] of extra ?? this._fields.values()) {
        validateHeaderName(name);
        add(name, value);
      }
      if (this.sendDate && !seen.has("date")) add("Date", date());
      const codings = (values["transfer-encoding"] ?? "").split(",").map((coding) => coding.trim());
      this.chunkedEncoding = codings.at(-1) === "chunked";
      if (this.chunkedEncoding && seen.has("content-length")) {
        throw coded(Error, "ERR_HTTP_CONTENT_LENGTH_MISMATCH", "Content-Length and Transfer-Encoding cannot both be set");
      }
      let ends = false;
      let framing;
      if (!this._hasBody) this.chunkedEncoding = false;
      else if (!seen.has("content-length") && !seen.has("transfer-encoding")) {
        if (this._contentLength !== undefined) framing = ["Content-Length", this._contentLength];
        else if (this.useChunkedEncodingByDefault) {
          this.chunkedEncoding = true;
          framing = ["Transfer-Encoding", "chunked"];
        } else if (this._endsWithSocket) ends = true;
      }
      if (seen.has("connection")) {
        const options = values.connection.split(",").map((option) => option.trim());
        if (options.includes("close")) this.shouldKeepAlive = false;
        if (options.includes("upgrade")) this._upgrades = true;
      } else {
        if (ends || !this.shouldKeepAlive) {
          this.shouldKeepAlive = false;
          add("Connection", "close");
        } else {
          add("Connection", "keep-alive");
          if (this._keepAliveTimeout >= 1000 && !seen.has("keep-alive")) {
            add("Keep-Alive", `timeout=${Math.floor(this._keepAliveTimeout / 1000)}`);
          }
        }
      }
      if (framing) add(...framing);
      this._announced = values["content-length"];
      this._header = `${text}\r\n`;
      this._headerSent = false;
    },
    _sendHead() {
      if (!this._header || this._headerSent) return;
      this._headerSent = true;
      this._raw(Buffer.from(this._header, "latin1"));
    },
    // To the socket, or kept until there is one to send on.
    _raw(bytes, callback = () => {}) {
      if (this.socket && !this._blocked) {
        if (this.socket.destroyed || !this.socket.writable) return void callback(this.socket.errored ?? null);
        this.socket.write(bytes, callback);
      } else this._waiting.push([bytes, callback]);
    },
    _flush() {
      this._blocked = false;
      if (!this.socket) return;
      this.socket.cork();
      for (const [bytes, callback] of this._waiting.splice(0)) this._raw(bytes, callback);
      this.socket.uncork();
    },
    _write(chunk, encoding, callback) {
      if (!this._header) this._implicitHeader();
      this._sendHead();
      if (!this._hasBody || chunk.length === 0) return callback();
      this._sent += chunk.length;
      if (this._announced !== undefined && this.strictContentLength && this._sent > Number(this._announced)) {
        return callback(coded(Error, "ERR_HTTP_CONTENT_LENGTH_MISMATCH", `Response body's content-length of ${this._sent} byte(s) does not match the content-length of ${this._announced} byte(s) set in header`));
      }
      if (!this.chunkedEncoding) return this._raw(chunk, callback);
      this._raw(Buffer.concat([Buffer.from(`${chunk.length.toString(16)}\r\n`), chunk, CRLF]), callback);
    },
    end(chunk, encoding, callback) {
      if (typeof chunk === "function") [chunk, encoding, callback] = [undefined, undefined, chunk];
      else if (typeof encoding === "function") [encoding, callback] = [undefined, encoding];
      if (!this._header && !this.writableEnded) {
        // All of it is here, so its length can be said.
        if (this._contentLength === undefined && this.writableLength === 0) {
          this._contentLength = chunk == null ? 0 : typeof chunk === "string" ? Buffer.byteLength(chunk, encoding) : chunk.byteLength;
        }
        this._implicitHeader();
      }
      this.finished = true;
      this.socket?.cork?.();
      Writable.prototype.end.call(this, chunk ?? undefined, encoding, callback);
      this.socket?.uncork?.();
      return this;
    },
    _final(callback) {
      this._sendHead();
      if (this._hasBody && this.chunkedEncoding) this._raw(Buffer.from(`0\r\n${this._trailer}\r\n`, "latin1"), () => callback());
      else this._raw(Buffer.alloc(0), () => callback());
    },
    _implicitHeader() {
      throw coded(Error, "ERR_METHOD_NOT_IMPLEMENTED", "The _implicitHeader() method is not implemented");
    },
    setTimeout(ms, callback) {
      if (callback) this.on("timeout", callback);
      if (this.socket) this.socket.setTimeout(ms);
      else this.once("socket", (socket) => socket.setTimeout(ms));
      return this;
    },
    _destroy(error, callback) {
      this.socket?.destroy(error);
      callback(error);
    },
  });
  Object.defineProperties(OutgoingMessage.prototype, {
    headersSent: { configurable: true, enumerable: true, get() { return Boolean(this._header); } },
    connection: { configurable: true, get() { return this.socket; }, set(value) { this.socket = value; } },
    _headers: { configurable: true, get() { return this.getHeaders(); } },
  });

  // ---- the server

  function ServerResponse(request, options) {
    if (!(this instanceof ServerResponse)) return new ServerResponse(request, options);
    OutgoingMessage.call(this);
    this.req = request;
    this.sendDate = true;
    this._endsWithSocket = true;
    if (request.method === "HEAD") this._hasBody = false;
    if (request.httpVersionMinor === 0) {
      this.useChunkedEncodingByDefault = false;
      this.shouldKeepAlive = false;
    }
    this.strictContentLength = Boolean(options?.strictContentLength);
  }
  inherit(ServerResponse, OutgoingMessage);
  Object.assign(ServerResponse.prototype, {
    statusCode: 200,
    statusMessage: undefined,
    writeHead(status, reason, headers) {
      once(this, "write");
      if (typeof reason !== "string") [reason, headers] = [undefined, reason ?? headers];
      const code = status | 0;
      if (code < 100 || code > 999) throw coded(RangeError, "ERR_HTTP_INVALID_STATUS_CODE", `Invalid status code: ${status}`);
      this.statusCode = code;
      this.statusMessage = reason ?? (this.statusMessage || STATUS_CODES[code] || "unknown");
      if (BAD_VALUE.test(this.statusMessage)) throw coded(TypeError, "ERR_INVALID_CHAR", "Invalid character in statusMessage");
      if (Array.isArray(headers)) {
        const pairs = Array.isArray(headers[0]) ? headers : headers.flatMap((name, i) => (i % 2 ? [] : [[name, headers[i + 1]]]));
        for (const [name] of pairs) this._fields.delete(String(name).toLowerCase());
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
          validateHeaderName(name);
          validateHeaderValue(name, one);
          text += `${name}: ${one}\r\n`;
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
      this.socket = socket;
      this.emit("socket", socket);
      this._flush();
    },
    detachSocket() {
      this.socket = null;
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
      if (server.keepAliveTimeout) {
        socket.setTimeout(server.keepAliveTimeout);
        socket._idle = true;
      }
    };
    const next = () => {
      const response = queue[0];
      if (response && response.socket === null) response.assignSocket(socket);
    };
    const refuse = (error) => {
      error.rawPacket ??= undefined;
      if (!server.emit("clientError", error, socket)) {
        if (socket.writable && !queue[0]?._headerSent) {
          const status = error.code === "HPE_HEADER_OVERFLOW" ? 431 : error.code === "ERR_HTTP_REQUEST_TIMEOUT" ? 408 : 400;
          socket.write(`HTTP/1.1 ${status} ${STATUS_CODES[status]}\r\nConnection: close\r\n\r\n`);
        }
        socket.destroy();
      }
    };
    const late = server.headersTimeout
      ? setTimeout(() => refuse(coded(Error, "ERR_HTTP_REQUEST_TIMEOUT", "Request timeout")), server.headersTimeout).unref()
      : undefined;

    const parser = new Parser(true, {
      head(head) {
        clearTimeout(late);
        socket._idle = false;
        socket.setTimeout(server.timeout);
        request = begin(new server._IncomingMessage(socket), head);
        request.method = head.method;
        request.url = head.url;
        request.joinDuplicateHeaders = server.joinDuplicateHeaders;
        if (head.upgrade) {
          const name = head.method === "CONNECT" ? "connect" : "upgrade";
          if (server.listenerCount(name) > 0) return;
          if (name === "connect") return;
          // Nobody here speaks the other protocol, so it stays this one.
          request.upgrade = head.upgrade = false;
        }
        answer(request, head);
      },
      body: (part) => take(request, part),
      end(trailers) {
        finished(request, trailers);
      },
    });
    parser.maxHeader = server.maxHeaderSize || MAX_HEADER;

    function answer(request, head) {
      const response = new server._ServerResponse(request, { strictContentLength: server.strictContentLength });
      response.shouldKeepAlive = head.keepAlive && !last;
      response._keepAliveTimeout = server.keepAliveTimeout;
      socket._requests++;
      if (server.maxRequestsPerSocket && socket._requests >= server.maxRequestsPerSocket) response.shouldKeepAlive = false;
      queue.push(response);
      next();
      response.once("finish", () => {
        queue.shift();
        response.detachSocket(socket);
        if (!request._consumed) request._dump();
        queueMicrotask(() => {
          response.destroyed = true;
          response.emit("close");
        });
        if (response._upgrades && response.statusCode === 101) return;
        if (!response.shouldKeepAlive || !server.listening) {
          last = true;
          socket.destroySoon();
        } else if (queue.length === 0) idle();
        else next();
      });
      const host = request.headers.host;
      if (host === undefined && head.minor === 1 && server.requireHostHeader) {
        response.writeHead(400, ["Connection", "close"]);
        return void response.end();
      }
      const expects = request.headers.expect;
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
      try {
        const rest = parser.feed(chunk);
        if (rest === undefined) return;
        release();
        const name = request.method === "CONNECT" ? "connect" : "upgrade";
        socket.setTimeout(0);
        if (!server.emit(name, request, socket, rest)) socket.destroy();
      } catch (error) {
        if (!error.code?.startsWith("HPE_")) throw error;
        release();
        error.rawPacket = chunk;
        refuse(error);
      }
    };
    const end = () => {
      if (!parser.finish()) return refuse(coded(Error, "HPE_INVALID_EOF_STATE", "Parse Error: Invalid EOF state"));
      last = true;
      if (queue.length) queue.at(-1).shouldKeepAlive = false;
      else socket.end();
    };
    const fail = (error) => {
      if (!server.emit("clientError", error, socket)) socket.destroy(error);
    };
    const timeout = () => {
      if (socket._idle) return socket.destroy();
      const heard = [request?.emit("timeout", socket), queue[0]?.emit("timeout", socket), server.emit("timeout", socket)];
      if (!heard.includes(true)) socket.destroy();
    };
    const release = () => {
      clearTimeout(late);
      socket.off("data", data).off("end", end).off("error", fail).off("timeout", timeout).off("close", close);
      server._sockets.delete(socket);
    };
    const close = () => {
      clearTimeout(late);
      server._sockets.delete(socket);
      if (request && !request.complete) request.destroy(coded(Error, "ECONNRESET", "aborted"));
      for (const response of queue.splice(0)) {
        response.destroyed = true;
        response.emit("close");
      }
    };
    socket.on("data", data).on("end", end).on("error", fail).on("timeout", timeout).on("close", close);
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
      const { close } = Object.getPrototypeOf(this._base ?? Server.prototype);
      close.call(this, callback);
      this.closeIdleConnections();
      return this;
    },
  };
  Object.assign(Server.prototype, serving);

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
      socket.off("data", data).off("end", end).off("error", fail).off("close", close).off("timeout", timeout);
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
    const parser = new Parser(false, {
      head(head) {
        if (head.status < 200 && head.status !== 101) {
          if (head.status === 100) request.emit("continue");
          request.emit("information", {
            statusCode: head.status,
            statusMessage: head.reason,
            httpVersion: `1.${head.minor}`,
            httpVersionMajor: 1,
            httpVersionMinor: head.minor,
            headers: gather({}, head.raw),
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
        if (request.method === "CONNECT") head.upgrade = true;
        if (head.upgrade) return;
        if (request.aborted || !request.emit("response", response)) response._dump();
        return request.method === "HEAD";
      },
      body: (part) => take(response, part),
      closes: () => (request._closes = true),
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
    });
    let interim = false;
    parser.maxHeader = request.maxHeaderSize || MAX_HEADER;

    const data = (chunk) => {
      try {
        const rest = parser.feed(chunk);
        if (rest === undefined) return;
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
      } catch (error) {
        if (!error.code?.startsWith("HPE_")) throw error;
        error.rawPacket = chunk;
        over();
        socket.destroy();
        request.emit("error", error);
        closed(request);
      }
    };
    const end = () => {
      if (!response || !parser.finish()) {
        if (!response) fail(hangUp());
        else socket.destroy();
      }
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
        parser.finish();
        if (!response.complete) response.destroy(coded(Error, "ECONNRESET", "aborted"));
        over();
        closed(request);
      } else fail(request._reason ?? hangUp());
    };
    const timeout = () => {
      if (!request.emit("timeout") && !response) return;
      response?.emit("timeout");
    };
    socket.on("data", data).on("end", end).on("error", fail).on("close", close).on("timeout", timeout);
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

  let globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });
  const request = (...args) => new ClientRequest(...args);
  return {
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
}
