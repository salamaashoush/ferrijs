// `node:tls`, over the realm's `node:net` and rustls (`tls.rs`).
export default function load({ net, inner, Buffer }) {
  const { adopt, coded, normalize } = inner;
  const CONTEXT = ["ca", "cert", "key", "minVersion", "maxVersion"];
  const CIPHERS = [
    "tls_aes_256_gcm_sha384", "tls_aes_128_gcm_sha256", "tls_chacha20_poly1305_sha256", "ecdhe-ecdsa-aes256-gcm-sha384",
    "ecdhe-ecdsa-aes128-gcm-sha256", "ecdhe-ecdsa-chacha20-poly1305", "ecdhe-rsa-aes256-gcm-sha384", "ecdhe-rsa-aes128-gcm-sha256",
    "ecdhe-rsa-chacha20-poly1305",
  ];

  function SecureContext(options) {
    if (!(this instanceof SecureContext)) return new SecureContext(options);
    Object.defineProperty(this, "_options", { value: { ...options } });
    this.context = {};
  }
  const createSecureContext = (options) => new SecureContext(options);

  // What the native side reads of the options and the context beside them.
  function wanted(options) {
    if (options.pfx || options.secureContext?._options?.pfx) {
      throw coded(Error, "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "The feature tls options.pfx is unavailable on the current platform");
    }
    const from = { ...options.secureContext?._options, ...options };
    const native = {};
    for (const name of CONTEXT) if (from[name] != null) native[name] = from[name];
    if (native.key && !ArrayBuffer.isView(native.key) && typeof native.key === "object") {
      native.key = [native.key].flat().map((key) => key.pem ?? key);
    }
    const alpn = options.ALPNProtocols;
    if (Array.isArray(alpn)) native.ALPNProtocols = alpn.map((name) => (typeof name === "string" ? name : Buffer.from(name).toString()));
    else if (ArrayBuffer.isView(alpn)) {
      native.ALPNProtocols = [];
      const bytes = Buffer.from(alpn);
      for (let at = 0; at < bytes.length; at += bytes[at] + 1) native.ALPNProtocols.push(bytes.toString("latin1", at + 1, at + 1 + bytes[at]));
    }
    if (options.rejectUnauthorized === false) native.rejectUnauthorized = false;
    return native;
  }

  // ---- certificates

  const OIDS = {
    "2.5.4.3": "CN", "2.5.4.6": "C", "2.5.4.7": "L", "2.5.4.8": "ST", "2.5.4.10": "O", "2.5.4.11": "OU", "2.5.4.5": "serialNumber",
    "1.2.840.113549.1.9.1": "emailAddress", "0.9.2342.19200300.100.1.25": "DC",
  };

  function items(bytes) {
    const found = [];
    for (let at = 0; at < bytes.length; ) {
      const tag = bytes[at++];
      let length = bytes[at++];
      if (length > 0x7f) {
        let count = length & 0x7f;
        length = 0;
        while (count-- > 0) length = length * 256 + bytes[at++];
      }
      found.push({ tag, bytes: bytes.subarray(at, at + length) });
      at += length;
    }
    return found;
  }
  function oid(bytes) {
    const parts = [Math.min(2, Math.floor(bytes[0] / 40))];
    parts.push(bytes[0] - parts[0] * 40);
    let value = 0;
    for (const byte of bytes.subarray(1)) {
      value = value * 128 + (byte & 0x7f);
      if (byte < 0x80) {
        parts.push(value);
        value = 0;
      }
    }
    return parts.join(".");
  }
  function named(bytes) {
    const name = { __proto__: null };
    for (const set of items(bytes)) {
      for (const pair of items(set.bytes)) {
        const [kind, value] = items(pair.bytes);
        const key = OIDS[oid(kind.bytes)] ?? oid(kind.bytes);
        const text = value.tag === 0x1e ? Buffer.from(value.bytes).swap16().toString("utf16le") : Buffer.from(value.bytes).toString();
        name[key] = key in name ? [name[key], text].flat() : text;
      }
    }
    return name;
  }
  function time({ tag, bytes }) {
    const text = Buffer.from(bytes).toString("latin1");
    const [, year, month, day, hour, minute, second] = /^(\d{2,4})(\d\d)(\d\d)(\d\d)(\d\d)(\d\d)Z$/.exec(text) ?? [];
    const full = tag === 0x17 ? (Number(year) < 50 ? 2000 : 1900) + Number(year) : Number(year);
    const months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    return `${months[month - 1]} ${String(Number(day)).padStart(2)} ${hour}:${minute}:${second} ${full} GMT`;
  }
  function altnames(bytes) {
    return items(items(bytes)[0].bytes)
      .map(({ tag, bytes: value }) => {
        const text = Buffer.from(value).toString("latin1");
        // One with a separator in it could pass for two.
        const shown = /[,"'\\\0]/.test(text) ? JSON.stringify(text) : text;
        if (tag === 0x82) return `DNS:${shown}`;
        if (tag === 0x81) return `email:${shown}`;
        if (tag === 0x86) return `URI:${shown}`;
        if (tag !== 0x87) return undefined;
        if (value.length === 4) return `IP Address:${[...value].join(".")}`;
        return `IP Address:${Array.from({ length: 8 }, (_, i) => ((value[i * 2] << 8) | value[i * 2 + 1]).toString(16).toUpperCase()).join(":")}`;
      })
      .filter(Boolean)
      .join(", ");
  }
  const colons = (hex) => hex.toUpperCase().match(/../g).join(":");
  function certificate(raw) {
    const parts = items(items(items(raw)[0].bytes)[0].bytes).filter(({ tag }) => tag !== 0x81 && tag !== 0x82);
    const at = parts[0].tag === 0xa0 ? 1 : 0;
    const [serial, , issuer, validity, subject] = parts.slice(at);
    const [from, to] = items(validity.bytes);
    const found = { subject: named(subject.bytes), issuer: named(issuer.bytes) };
    const extensions = parts.find(({ tag }) => tag === 0xa3);
    found.ca = false;
    for (const { bytes } of extensions ? items(items(extensions.bytes)[0].bytes) : []) {
      const fields = items(bytes);
      const id = oid(fields[0].bytes);
      const value = fields.at(-1).bytes;
      if (id === "2.5.29.17") found.subjectaltname = altnames(value);
      else if (id === "2.5.29.19") found.ca = items(items(value)[0].bytes)[0]?.bytes[0] === 0xff;
    }
    found.valid_from = time(from);
    found.valid_to = time(to);
    const crypto = globalThis.process?.getBuiltinModule?.("crypto");
    if (crypto) {
      const print = (name) => colons(crypto.createHash(name).update(raw).digest("hex"));
      Object.assign(found, { fingerprint: print("sha1"), fingerprint256: print("sha256"), fingerprint512: print("sha512") });
    }
    found.serialNumber = Buffer.from(serial.bytes).toString("hex").toUpperCase().replace(/^00(?=..)/, "");
    found.raw = raw;
    return found;
  }

  const plain = (host) => host.toLowerCase().replace(/\.$/, "");
  function matches(host, pattern) {
    const [labels, wanted] = [plain(host).split("."), plain(pattern).split(".")];
    if (labels.length !== wanted.length || wanted.includes("") || !/^[\x21-\x7e]+$/.test(pattern)) return false;
    // Only a whole first label may be a wildcard, and never right above the top.
    return wanted.every((label, i) => label === labels[i] || (i === 0 && label === "*" && wanted.length > 2));
  }
  function checkServerIdentity(host, cert) {
    host = String(host);
    const names = [];
    const addresses = [];
    for (const name of cert.subjectaltname ? cert.subjectaltname.match(/[^,"]*(?:"(?:[^"\\]|\\.)*"[^,"]*)*/g).filter(Boolean) : []) {
      const text = name.trim();
      if (text.startsWith("DNS:")) names.push(text[4] === '"' ? JSON.parse(text.slice(4)) : text.slice(4));
      else if (text.startsWith("IP Address:")) addresses.push(text.slice(11));
    }
    let reason;
    const same = (address) => {
      const list = new net.BlockList();
      const family = net.isIP(address) === 6 ? "ipv6" : "ipv4";
      list.addAddress(address, family);
      return list.check(host, net.isIP(host) === 6 ? "ipv6" : "ipv4");
    };
    if (net.isIP(host)) {
      if (!addresses.some((address) => net.isIP(address) && same(address))) reason = `IP: ${host} is not in the cert's list: ${addresses.join(", ")}`;
    } else if (names.length || cert.subject?.CN) {
      // The subject counts only where there are no names, as in Node.
      const own = names.length ? names : [cert.subject.CN].flat();
      if (!own.some((pattern) => matches(host, pattern))) {
        reason = names.length ? `Host: ${host}. is not in the cert's altnames: ${cert.subjectaltname}` : `Host: ${host}. is not cert's CN: ${own}`;
      }
    } else reason = "Cert does not contain a DNS name";
    if (!reason) return undefined;
    const error = coded(Error, "ERR_TLS_CERT_ALTNAME_INVALID", `Hostname/IP does not match certificate's altnames: ${reason}`);
    return Object.assign(error, { reason, host, cert });
  }

  // ---- sockets

  function TLSSocket(socket, options) {
    if (!(this instanceof TLSSocket)) return new TLSSocket(socket, options);
    options = { ...options };
    this._tls = options;
    this.encrypted = true;
    this.authorized = false;
    this.authorizationError = null;
    this.alpnProtocol = null;
    this.servername = null;
    this.secureConnecting = true;
    this._secure = (handle) => {
      const native = wanted(options);
      if (options.isServer) Object.assign(native, { isServer: true, requestCert: Boolean(options.requestCert) });
      else {
        native.host = options.host || this._host || "localhost";
        if (options.servername) native.servername = options.servername;
        native.anyName = typeof options.checkServerIdentity === "function";
      }
      handle.secure(native);
    };
    net.Socket.call(this, { handle: options.handle, allowHalfOpen: options.allowHalfOpen, highWaterMark: options.highWaterMark, signal: options.signal });
    if (socket) take(this, socket);
  }
  Object.setPrototypeOf(TLSSocket.prototype, net.Socket.prototype);
  Object.setPrototypeOf(TLSSocket, net.Socket);

  // Carry on where a plain socket is: the connection changes hands, and what
  // was the socket is left with nothing to say.
  function take(self, socket) {
    if (!(socket instanceof net.Socket)) {
      throw coded(Error, "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "TLS over a stream that is not a net.Socket is unavailable on the current platform");
    }
    self._parent = socket;
    self.connecting = true;
    self._host ??= socket._host;
    const over = () => {
      const { _handle: handle, _owner: owner } = socket;
      if (!handle || self.destroyed) return self.destroy(socket.destroyed ? coded(Error, "ECONNRESET", "socket hang up") : undefined);
      handle.read(false);
      self._names = handle.names();
      owner.socket = self;
      self._owner = owner;
      socket._handle = null;
      self.connecting = false;
      try {
        adopt(self, handle);
      } catch (error) {
        return self.destroy(error);
      }
      self.emit("connect");
      self.read(0);
    };
    if (socket.connecting) socket.once("connect", over);
    else over();
    socket.on("error", (error) => self.destroy(error));
    socket.once("close", () => !self._handle && self.destroy());
    self.once("close", () => socket.destroy());
  }

  Object.assign(TLSSocket.prototype, {
    _secured(how) {
      this.secureConnecting = false;
      this._how = how;
      this.alpnProtocol = how.alpn ?? false;
      this.servername = this._tls.isServer ? (how.servername ?? false) : this._tls.servername || null;
      this.authorized = how.authorized;
      let { problem } = how;
      const { checkServerIdentity: check } = this._tls;
      if (!problem && !this._tls.isServer && typeof check === "function") {
        problem = check(this._tls.servername || this._tls.host || this._host, this.getPeerCertificate(true));
        if (problem) this.authorized = false;
      }
      if (problem) {
        this.authorizationError = problem.code || problem.message;
        if (this._tls.rejectUnauthorized !== false) return this.destroy(problem);
      }
      this.emit("secure");
      if (!this._tls.isServer) this.emit("secureConnect");
      if (!this.destroyed) this.read(0);
    },
    getPeerCertificate(detailed) {
      const [first, ...rest] = this._how?.certificates ?? [];
      if (!first) return this.destroyed ? null : {};
      const found = certificate(first);
      if (detailed) {
        let below = found;
        for (const raw of rest) below = below.issuerCertificate = certificate(raw);
        below.issuerCertificate ??= below;
      }
      return found;
    },
    getProtocol() {
      return this._how?.protocol ?? null;
    },
    getCipher() {
      const name = this._how?.cipher;
      return name ? { name, standardName: name, version: this._how.protocol } : {};
    },
    getSession: () => undefined,
    getTLSTicket: () => undefined,
    isSessionReused: () => false,
    getEphemeralKeyInfo: () => ({}),
    getFinished: () => undefined,
    getPeerFinished: () => undefined,
    setMaxSendFragment: () => true,
    setServername(name) {
      this._tls.servername = name;
    },
    setSession() {},
    disableRenegotiation() {},
    enableTrace() {},
  });

  function connect(...args) {
    let [options, callback] = normalize(args);
    // `connect(port, host, options, callback)`
    for (const arg of args) if (arg !== null && typeof arg === "object" && arg !== args[0]) options = { ...options, ...arg };
    options = { rejectUnauthorized: true, ...options };
    const socket = new TLSSocket(options.socket, { ...options, handle: undefined, isServer: false });
    if (callback) socket.once("secureConnect", callback);
    if (options.timeout && options.socket) socket.setTimeout(options.timeout);
    if (!options.socket) socket.connect(options);
    return socket;
  }

  function Server(options, listener) {
    if (!(this instanceof Server)) return new Server(options, listener);
    if (typeof options === "function") [options, listener] = [{}, options];
    net.Server.call(this, options);
    this._tls = { ...options };
    if (listener) this.on("secureConnection", listener);
  }
  Object.setPrototypeOf(Server.prototype, net.Server.prototype);
  Object.setPrototypeOf(Server, net.Server);
  Object.assign(Server.prototype, {
    _socket(options) {
      return new TLSSocket(null, { ...this._tls, ...options, isServer: true });
    },
    _arrived(socket) {
      const late = setTimeout(
        () => socket.destroy(coded(Error, "ERR_TLS_HANDSHAKE_TIMEOUT", "TLS handshake timeout")),
        this._tls.handshakeTimeout ?? 120000,
      ).unref();
      let secure = false;
      // Stays on after the handshake: a client may refuse the certificate
      // once this side is done with it, which is no reason for a server
      // whose script has no listener to end.
      socket.on("error", (error) => {
        clearTimeout(late);
        if (!secure) this.emit("tlsClientError", error, socket);
      });
      socket.once("close", () => clearTimeout(late));
      socket.once("secure", () => {
        clearTimeout(late);
        secure = true;
        this.emit("secureConnection", socket);
      });
    },
    setSecureContext(options) {
      Object.assign(this._tls, options);
    },
    getTicketKeys: () => Buffer.alloc(48),
    setTicketKeys() {},
  });

  return {
    DEFAULT_CIPHERS: CIPHERS.join(":").toUpperCase(),
    DEFAULT_ECDH_CURVE: "auto",
    DEFAULT_MAX_VERSION: "TLSv1.3",
    DEFAULT_MIN_VERSION: "TLSv1.2",
    SecureContext,
    Server,
    TLSSocket,
    checkServerIdentity,
    connect,
    createSecureContext,
    createServer: (options, listener) => new Server(options, listener),
    getCiphers: () => [...CIPHERS],
    // The system keeps its own and does not list them.
    rootCertificates: Object.freeze([]),
  };
}
