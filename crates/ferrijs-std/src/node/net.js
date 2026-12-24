// `node:net`, over the realm's own sockets (`net.rs`).
export default function load(native, { stream, events, Buffer }) {
  const { Duplex } = stream;
  const { EventEmitter } = events;
  let autoSelectFamily = true;
  let autoSelectFamilyAttemptTimeout = 500;

  function coded(Base, code, message) {
    const error = new Base(message);
    error.code = code;
    return error;
  }

  const isIP = (text) => native.isIP(text);

  function checkPort(port) {
    const number = typeof port === "string" && port.trim() !== "" ? Number(port) : port;
    if (typeof number !== "number" || !Number.isInteger(number) || number < 0 || number > 65535) {
      const shown = typeof port === "string" ? `type string ('${port}')` : `type ${typeof port} (${String(port)})`;
      throw coded(RangeError, "ERR_SOCKET_BAD_PORT", `Port should be >= 0 and < 65536. Received ${shown}.`);
    }
    return number;
  }

  // `(options | port [, host] | path [, callback])`
  function normalize(args) {
    if (Array.isArray(args[0]) && args.length === 1) args = args[0];
    const callback = typeof args.at(-1) === "function" ? args.at(-1) : null;
    const [first, second] = args;
    let options = {};
    if (first !== null && typeof first === "object") options = { ...first };
    else if (typeof first === "string" && !(Number(first) >= 0)) options.path = first;
    else {
      if (typeof first !== "function") options.port = first;
      if (typeof second === "string") options.host = second;
      else if (typeof second === "number") options.backlog = second;
      if (typeof args[2] === "number") options.backlog = args[2];
    }
    return [options, callback];
  }

  function noPipes(path) {
    return coded(
      Error,
      "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
      `The feature net.connect({ path }) is unavailable on the current platform: ${path}`,
    );
  }

  function Socket(options) {
    if (!(this instanceof Socket)) return new Socket(options);
    options = typeof options === "number" ? { fd: options } : { ...options };
    Duplex.call(this, {
      ...options,
      allowHalfOpen: Boolean(options.allowHalfOpen),
      autoDestroy: true,
      emitClose: false,
      decodeStrings: true,
      objectMode: false,
    });
    this.connecting = false;
    this.timeout = 0;
    this.server = this._server = null;
    this._hadError = false;
    this._handle = null;
    this._bytesDispatched = 0;
    this.bytesRead = 0;
    this._unreferenced = false;
    this._tap = null;
    this._settings = [];
    if (options.handle) adopt(this, options.handle);
    const { signal } = options;
    if (signal) {
      const abort = () => {
        const error = new Error("The operation was aborted", { cause: signal.reason ?? null });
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
  }
  Object.setPrototypeOf(Socket.prototype, Duplex.prototype);
  Object.setPrototypeOf(Socket, Duplex);

  function adopt(socket, handle) {
    socket._handle = handle;
    // Before anything is written, so that all of it goes in TLS.
    try {
      socket._secure?.(handle);
    } catch (error) {
      // Not left dialling behind a socket nobody was given.
      socket._handle = null;
      handle.close();
      throw error;
    }
    if (socket._unreferenced) handle.unref();
    for (const [name, args] of socket._settings.splice(0)) handle[name](...args);
  }

  // The listener follows the handle when a TLS socket takes it over.
  function hears(first) {
    const owner = { socket: first };
    first._owner = owner;
    return (name, detail) => {
      const { socket } = owner;
      if (socket.destroyed) return;
      socket._active();
      switch (name) {
        case "connect":
          socket.connecting = false;
          socket.emit("connect");
          socket.emit("ready");
          if (!socket.destroyed) socket.read(0);
          break;
        case "data":
          socket.bytesRead += detail.length;
          // `node:http` reads for itself, past what a stream does for others.
          if (socket._tap && socket.readableLength === 0) socket._tap(detail);
          else if (!socket.push(detail)) socket._handle?.read(false);
          break;
        case "end":
          socket.push(null);
          socket.read(0);
          break;
        case "secure":
          socket._secured(detail);
          break;
        case "error":
          socket.connecting = false;
          socket.destroy(detail);
      }
    };
  }

  // Runs once there is a connection, which may be now.
  function connected(socket, run, failed) {
    if (!socket.connecting) return run();
    const close = () => failed(coded(Error, "ERR_SOCKET_CLOSED_BEFORE_CONNECTION", "Socket closed before the connection was established"));
    socket.once("connect", () => {
      socket.off("close", close);
      run();
    });
    socket.once("close", close);
  }

  Object.assign(Socket.prototype, {
    connect(...args) {
      const [options, callback] = normalize(args);
      if (options.path) throw noPipes(options.path);
      if (options.port === undefined) {
        throw coded(TypeError, "ERR_MISSING_ARGS", 'The "options" or "port" or "path" argument must be specified');
      }
      const port = checkPort(options.port);
      const host = options.host || "localhost";
      if (callback) this.once("connect", callback);
      if (this.destroyed) this._undestroy?.();
      this.connecting = true;
      this._host = host;
      this._active();
      if (options.noDelay) this.setNoDelay(true);
      if (options.keepAlive) this.setKeepAlive(true, options.keepAliveInitialDelay);
      if (options.timeout) this.setTimeout(options.timeout);
      const dial = (address) => {
        if (this.destroyed || !this.connecting) return;
        const wanted = { host, port, address, family: options.family === "IPv6" ? 6 : options.family === "IPv4" ? 4 : options.family };
        if (options.localAddress) wanted.localAddress = options.localAddress;
        if (options.localPort) wanted.localPort = options.localPort;
        adopt(this, native.connect(wanted, hears(this)));
      };
      if (typeof options.lookup === "function" && !isIP(host)) {
        options.lookup(host, { family: options.family, hints: options.hints ?? 0, all: false }, (error, address) => {
          if (error) return void this.destroy(error);
          if (Array.isArray(address)) address = address[0]?.address;
          this.emit("lookup", null, address, isIP(address), host);
          try {
            if (!isIP(address)) throw coded(TypeError, "ERR_INVALID_IP_ADDRESS", `Invalid IP address: ${address}`);
            dial(address);
          } catch (failure) {
            this.destroy(failure);
          }
        });
      } else dial();
      return this;
    },
    _read() {
      // The stream asks once and waits, so a read that comes early is kept.
      if (this.connecting) this.once("connect", () => this._read());
      else this._handle?.read(true);
    },
    _write(chunk, encoding, callback) {
      connected(
        this,
        () => {
          if (!this._handle) return callback(coded(Error, "ERR_SOCKET_CLOSED", "Socket is closed"));
          this._bytesDispatched += chunk.length;
          const sent = this._handle.tryWrite(chunk);
          if (sent === chunk.length) {
            this._active();
            return callback();
          }
          if (sent > 0) chunk = chunk.subarray(sent);
          this._handle.write(chunk, (error) => {
            this._active();
            callback(error);
          });
        },
        callback,
      );
    },
    _writev(chunks, callback) {
      this._write(Buffer.concat(chunks.map(({ chunk }) => chunk)), "buffer", callback);
    },
    _final(callback) {
      connected(this, () => (this._handle && !this._handle.tryFinish() ? this._handle.finish((error) => callback(error?.code === "ENOTCONN" ? null : error)) : callback()), callback);
    },
    _destroy(error, callback) {
      this.connecting = false;
      clearTimeout(this._timer);
      if (this._handle) {
        this._names ??= this._handle.names();
        this._handle.close();
      }
      this._handle = null;
      callback(error);
      queueMicrotask(() => this.emit("close", Boolean(error)));
      if (this._server) {
        this._server._connections--;
        this._server._closeIfDone();
        this._server = null;
      }
    },
    destroy(error, callback) {
      // A `for await` over the socket that reached its end is no abort, though
      // it gets here before the other half has been ended.
      if (error?.code === "ABORT_ERR" && error.cause === undefined && this.readableEnded && !this.allowHalfOpen) error = null;
      return Duplex.prototype.destroy.call(this, error, callback);
    },
    destroySoon() {
      if (this.writable) this.end();
      if (this.writableFinished) this.destroy();
      else this.once("finish", this.destroy);
    },
    resetAndDestroy() {
      return this.destroy();
    },
    // Only noted: moving a timer for every packet costs more than looking at
    // the time when it goes off.
    _active() {
      if (this._timer !== undefined) this._last = performance.now();
    },
    setTimeout(ms, callback) {
      if (typeof ms !== "number" || !(ms >= 0)) {
        throw coded(typeof ms === "number" ? RangeError : TypeError, typeof ms === "number" ? "ERR_OUT_OF_RANGE" : "ERR_INVALID_ARG_TYPE", 'The "msecs" argument must be a non-negative number');
      }
      this.timeout = ms;
      clearTimeout(this._timer);
      this._timer = undefined;
      if (ms === 0) {
        if (callback) this.removeListener("timeout", callback);
        return this;
      }
      if (callback) this.once("timeout", callback);
      this._last = performance.now();
      const expired = () => {
        const left = this._last + ms - performance.now();
        this._timer = setTimeout(expired, left > 1 ? left : ms).unref();
        if (left > 1) return;
        this._last = performance.now();
        this.emit("timeout");
      };
      if (!this.destroyed) this._timer = setTimeout(expired, ms).unref();
      return this;
    },
    _set(name, ...args) {
      if (this._handle) this._handle[name](...args);
      else this._settings.push([name, args]);
      return this;
    },
    setNoDelay(on) {
      return this._set("setNoDelay", on === undefined ? true : Boolean(on));
    },
    setKeepAlive(on, delay) {
      return this._set("setKeepAlive", Boolean(on), Number(delay) || 0);
    },
    ref() {
      this._unreferenced = false;
      this._handle?.ref();
      return this;
    },
    unref() {
      this._unreferenced = true;
      this._handle?.unref();
      return this;
    },
    address() {
      return this._name(0) ?? {};
    },
    _name(which) {
      this._names ??= this._handle?.names() ?? undefined;
      return this._names?.[which];
    },
  });

  const getters = {
    pending: (s) => !s._handle || s.connecting,
    readyState(s) {
      if (s.connecting) return "opening";
      if (s.readable && s.writable) return "open";
      return s.readable ? "readOnly" : s.writable ? "writeOnly" : "closed";
    },
    bufferSize: (s) => (s._handle ? s.writableLength : undefined),
    bytesWritten: (s) => s._bytesDispatched + (s.connecting ? s.writableLength : 0),
    remoteAddress: (s) => s._name(1)?.address,
    remoteFamily: (s) => s._name(1)?.family,
    remotePort: (s) => s._name(1)?.port,
    localAddress: (s) => s._name(0)?.address,
    localFamily: (s) => s._name(0)?.family,
    localPort: (s) => s._name(0)?.port,
  };
  for (const [name, read] of Object.entries(getters)) {
    Object.defineProperty(Socket.prototype, name, {
      configurable: true,
      enumerable: true,
      get() {
        return read(this);
      },
    });
  }

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    EventEmitter.call(this);
    if (typeof options === "function") [options, listener] = [{}, options];
    this._options = { ...options };
    if (listener) this.on("connection", listener);
    this._handle = null;
    this._connections = 0;
    this._unreferenced = false;
    this.maxConnections = undefined;
  }
  Object.setPrototypeOf(Server.prototype, EventEmitter.prototype);
  Object.setPrototypeOf(Server, EventEmitter);

  Object.assign(Server.prototype, {
    listen(...args) {
      const [options, callback] = normalize(args);
      if (this._handle) {
        throw coded(Error, "ERR_SERVER_ALREADY_LISTEN", "Listen method has been called more than once without closing.");
      }
      if (options.path) throw noPipes(options.path);
      const port = options.port == null ? 0 : checkPort(options.port);
      if (callback) this.once("listening", callback);
      const open = (host) => {
        this._handle = native.listen(host, port, options.backlog ?? 511, (_, handle) => this._accept(handle));
        if (this._unreferenced) this._handle.unref();
        queueMicrotask(() => this._handle && this.emit("listening"));
      };
      const attempt = (...hosts) => {
        for (const [index, host] of hosts.entries()) {
          try {
            return open(host);
          } catch (error) {
            // What the grant refuses is the caller's mistake, not the network's.
            if (error.code === "ERR_ACCESS_DENIED") throw error;
            if (index === hosts.length - 1) queueMicrotask(() => this.emit("error", error));
          }
        }
      };
      // Every interface: IPv6's own takes IPv4 as well, where there is one.
      if (!options.host) attempt("::", "0.0.0.0");
      else if (isIP(options.host)) attempt(options.host);
      else {
        native.lookup(options.host, (error, found) => (error ? this.emit("error", error) : attempt(found[0].address)));
      }
      return this;
    },
    _accept(handle) {
      if (this.maxConnections !== undefined && this._connections >= this.maxConnections) {
        handle.close();
        const [local, remote] = handle.names() ?? [{}, {}];
        this.emit("drop", {
          localAddress: local.address,
          localPort: local.port,
          localFamily: local.family,
          remoteAddress: remote.address,
          remotePort: remote.port,
          remoteFamily: remote.family,
        });
        return null;
      }
      const { allowHalfOpen, pauseOnConnect, noDelay, keepAlive, keepAliveInitialDelay, highWaterMark } = this._options;
      const socket = this._socket({ handle, allowHalfOpen, highWaterMark });
      if (noDelay) socket.setNoDelay(true);
      if (keepAlive) socket.setKeepAlive(true, keepAliveInitialDelay);
      this._connections++;
      socket.server = socket._server = this;
      queueMicrotask(() => {
        if (!pauseOnConnect) socket.read(0);
        this._arrived(socket);
      });
      return hears(socket);
    },
    _socket: (options) => new Socket(options),
    _arrived(socket) {
      this.emit("connection", socket);
    },
    address() {
      return this._handle?.name ? { ...this._handle.name } : null;
    },
    getConnections(callback) {
      queueMicrotask(() => callback(null, this._connections));
      return this;
    },
    close(callback) {
      if (typeof callback === "function") {
        if (this._handle) this.once("close", callback);
        else this.once("close", () => callback(coded(Error, "ERR_SERVER_NOT_RUNNING", "Server is not running.")));
      }
      this._handle?.close();
      this._handle = null;
      this._closeIfDone();
      return this;
    },
    _closeIfDone() {
      if (this._handle || this._connections > 0) return;
      queueMicrotask(() => !this._handle && this.emit("close"));
    },
    ref() {
      this._unreferenced = false;
      this._handle?.ref();
      return this;
    },
    unref() {
      this._unreferenced = true;
      this._handle?.unref();
      return this;
    },
    [Symbol.asyncDispose]() {
      return new Promise((resolve, reject) => this.close((error) => (error ? reject(error) : resolve())));
    },
  });
  Object.defineProperty(Server.prototype, "listening", {
    configurable: true,
    enumerable: true,
    get() {
      return Boolean(this._handle);
    },
  });

  // ---- addresses

  const toBits = (address) => {
    if (isIP(address) === 4) return address.split(".").reduce((bits, part) => (bits << 8n) | BigInt(part), 0n);
    const tail = /^(.*:)(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(address);
    if (tail) address = tail[1] + ((tail[2] << 8) | tail[3]).toString(16) + ":" + ((tail[4] << 8) | tail[5]).toString(16);
    const [head, rest] = address.split("%")[0].split("::");
    const parts = (text) => (text ? text.split(":") : []);
    const groups = rest === undefined ? parts(head) : [...parts(head), ...Array(8 - parts(head).length - parts(rest).length).fill("0"), ...parts(rest)];
    return groups.reduce((bits, group) => (bits << 16n) | BigInt(parseInt(group, 16)), 0n);
  };
  const familyOf = (family) => {
    const name = String(family).toLowerCase();
    if (name !== "ipv4" && name !== "ipv6") throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'family' is invalid. Received '${family}'`);
    return name;
  };
  function checked(address, family) {
    if (address instanceof SocketAddress) return [address.address, address.family];
    family = familyOf(family);
    if (isIP(address) !== (family === "ipv4" ? 4 : 6)) throw coded(TypeError, "ERR_INVALID_ADDRESS", "Invalid address");
    return [address, family];
  }

  class SocketAddress {
    #is;
    constructor({ address, family = "ipv4", port = 0, flowlabel = 0 } = {}) {
      family = familyOf(family);
      [address] = checked(address ?? (family === "ipv4" ? "127.0.0.1" : "::"), family);
      this.#is = { address, family, port: checkPort(port), flowlabel };
    }
    get address() {
      return this.#is.address;
    }
    get family() {
      return this.#is.family;
    }
    get port() {
      return this.#is.port;
    }
    get flowlabel() {
      return this.#is.flowlabel;
    }
    toJSON() {
      return { ...this.#is };
    }
    static isSocketAddress(value) {
      return value instanceof SocketAddress;
    }
  }

  class BlockList {
    #rules = [];
    addAddress(address, family = "ipv4") {
      [address, family] = checked(address, family);
      const bits = toBits(address);
      this.#rules.unshift({ family, from: bits, to: bits, text: `Address: ${family === "ipv4" ? "IPv4" : "IPv6"} ${address}` });
    }
    addRange(start, end, family = "ipv4") {
      [start, family] = checked(start, family);
      [end] = checked(end, family);
      const [from, to] = [toBits(start), toBits(end)];
      if (from > to) throw coded(TypeError, "ERR_INVALID_ARG_VALUE", "The argument 'start' must come before end");
      this.#rules.unshift({ family, from, to, text: `Range: ${family === "ipv4" ? "IPv4" : "IPv6"} ${start}-${end}` });
    }
    addSubnet(network, prefix, family = "ipv4") {
      [network, family] = checked(network, family);
      const size = family === "ipv4" ? 32 : 128;
      if (!Number.isInteger(prefix) || prefix < 0 || prefix > size) {
        throw coded(RangeError, "ERR_OUT_OF_RANGE", `The value of "prefix" is out of range. It must be >= 0 && <= ${size}. Received ${prefix}`);
      }
      const free = BigInt(size - prefix);
      const from = (toBits(network) >> free) << free;
      this.#rules.unshift({
        family,
        from,
        to: from | ((1n << free) - 1n),
        text: `Subnet: ${family === "ipv4" ? "IPv4" : "IPv6"} ${network}/${prefix}`,
      });
    }
    check(address, family = "ipv4") {
      try {
        [address, family] = checked(address, family);
      } catch {
        return false;
      }
      let bits = toBits(address);
      // An IPv4 address written as an IPv6 one is the same address.
      const mapped = family === "ipv6" && bits >> 32n === 0xffffn ? bits & 0xffffffffn : undefined;
      return this.#rules.some(
        (rule) =>
          (rule.family === family && bits >= rule.from && bits <= rule.to) ||
          (mapped !== undefined && rule.family === "ipv4" && mapped >= rule.from && mapped <= rule.to),
      );
    }
    get rules() {
      return this.#rules.map(({ text }) => text);
    }
    static isBlockList(value) {
      return value instanceof BlockList;
    }
  }

  const connect = (...args) => {
    const [options, callback] = normalize(args);
    return new Socket(options).connect(options, callback);
  };
  const module = {
    BlockList,
    Server,
    Socket,
    SocketAddress,
    Stream: Socket,
    connect,
    createConnection: connect,
    createServer: (options, listener) => new Server(options, listener),
    getDefaultAutoSelectFamily: () => autoSelectFamily,
    setDefaultAutoSelectFamily(value) {
      autoSelectFamily = Boolean(value);
    },
    getDefaultAutoSelectFamilyAttemptTimeout: () => autoSelectFamilyAttemptTimeout,
    setDefaultAutoSelectFamilyAttemptTimeout(value) {
      autoSelectFamilyAttemptTimeout = Math.max(10, Number(value));
    },
    isIP,
    isIPv4: (text) => isIP(text) === 4,
    isIPv6: (text) => isIP(text) === 6,
  };
  return [module, { adopt, coded, normalize, hears }];
}
