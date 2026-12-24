// `node:dns`, over the system's lookup and a resolver of our own (`dns.rs`).
export default function load(native, net) {
  let order = "verbatim";
  const custom = Symbol.for("nodejs.util.promisify.custom");

  function coded(Base, code, message) {
    const error = new Base(message);
    error.code = code;
    return error;
  }
  const must = (value, name, type) => {
    if (typeof value !== type) {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", `The "${name}" argument must be of type ${type}. Received ${value === null ? "null" : typeof value}`);
    }
  };
  const arrange = (found, by) => {
    if (by === "verbatim") return found;
    const first = by === "ipv4first" ? 4 : 6;
    return [...found.filter(({ family }) => family === first), ...found.filter(({ family }) => family !== first)];
  };
  const ORDERS = ["ipv4first", "ipv6first", "verbatim"];
  const checkOrder = (name) => {
    if (!ORDERS.includes(name)) throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'dnsOrder' must be one of: 'verbatim', 'ipv4first', 'ipv6first'. Received '${name}'`);
    return name;
  };

  function lookup(hostname, options, callback) {
    if (typeof options === "function") [options, callback] = [{}, options];
    if (hostname) must(hostname, "hostname", "string");
    must(callback, "callback", "function");
    if (typeof options === "number") options = { family: options };
    const { all = false } = options ?? {};
    let { family = 0 } = options ?? {};
    if (family === "IPv4") family = 4;
    if (family === "IPv6") family = 6;
    if (![0, 4, 6].includes(family)) throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The property 'options.family' must be one of: 0, 4, 6. Received ${family}`);
    const by = options?.order ? checkOrder(options.order) : options?.verbatim === false ? "ipv4first" : options?.verbatim ? "verbatim" : order;
    const answer = (found) => (all ? callback(null, found) : callback(null, found[0].address, found[0].family));
    if (!hostname) {
      queueMicrotask(() => (all ? callback(null, []) : callback(null, null, family === 6 ? 6 : 4)));
      return {};
    }
    const known = net.isIP(hostname);
    if (known) {
      queueMicrotask(() => answer([{ address: hostname, family: known }]));
      return {};
    }
    native.lookup(hostname, (error, found) => {
      if (error) return callback(error);
      // The system lists an address once for each kind of socket.
      const seen = new Set();
      found = arrange(found, by).filter((one) => (family === 0 || one.family === family) && !seen.has(one.address) && seen.add(one.address));
      if (found.length) return answer(found);
      callback(Object.assign(coded(Error, "ENOTFOUND", `getaddrinfo ENOTFOUND ${hostname}`), { errno: -3008, syscall: "getaddrinfo", hostname }));
    });
    return {};
  }
  Object.defineProperty(lookup, custom, {
    value: (hostname, options) =>
      new Promise((resolve, reject) =>
        lookup(hostname, options ?? {}, (error, address, family) => (error ? reject(error) : resolve(options?.all ? address : { address, family }))),
      ),
  });

  const reversed = (address) => {
    if (net.isIP(address) === 4) return `${address.split(".").reverse().join(".")}.in-addr.arpa`;
    const tail = /^(.*:)(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(address);
    if (tail) address = `${tail[1]}${((tail[2] << 8) | tail[3]).toString(16)}:${((tail[4] << 8) | tail[5]).toString(16)}`;
    const [head, rest = ""] = address.split("%")[0].split("::");
    const parts = (text) => (text ? text.split(":") : []);
    const [before, after] = [parts(head), parts(rest)];
    const groups = [...before, ...Array(8 - before.length - after.length).fill("0"), ...after];
    return `${groups.map((group) => group.padStart(4, "0")).join("").split("").reverse().join(".")}.ip6.arpa`;
  };

  // `address`, `address:port` or `[address]:port`, as the native side reads it.
  function server(text) {
    must(text, "servers", "string");
    const bracketed = /^\[([^\]]+)\](?::(\d+))?$/.exec(text);
    const [, address, port] = bracketed ?? (net.isIP(text) ? [null, text] : (/^([^:]+):(\d+)$/.exec(text) ?? [null, text]));
    if (!net.isIP(address)) throw coded(TypeError, "ERR_INVALID_IP_ADDRESS", `Invalid IP address: ${address}`);
    return { address, port: Number(port ?? 53) };
  }
  const written = ({ address, port }) => `${net.isIP(address) === 6 ? `[${address}]` : address}:${port}`;

  class Resolver {
    #servers = null;
    #options;
    #cancelled = 0;
    constructor({ timeout = -1, tries = 4 } = {}) {
      this.#options = { timeout: timeout > 0 ? timeout : undefined, tries: Math.min(tries, 10) };
    }
    getServers() {
      if (!this.#servers) return native.servers();
      return this.#servers.map((one) => (one.port === 53 ? one.address : written(one)));
    }
    setServers(servers) {
      if (!Array.isArray(servers)) must(servers, "servers", "Array");
      this.#servers = servers.map(server);
    }
    cancel() {
      this.#cancelled++;
    }
    setLocalAddress() {}
    _ask(name, type, syscall, about, callback) {
      must(name, "name", "string");
      must(callback, "callback", "function");
      const asked = this.#cancelled;
      const failed = (code) => callback(Object.assign(coded(Error, code, `${syscall} ${code} ${about ?? name}`), { errno: undefined, syscall, hostname: about ?? name }));
      const options = { ...this.#options, servers: this.#servers?.map(written) };
      if (about) options.address = about;
      native.resolve(name, type, options, (code, records) => {
        if (asked !== this.#cancelled) return failed("ECANCELLED");
        if (code) return failed(code);
        callback(null, records);
      });
      return {};
    }
    resolve(name, type, callback) {
      if (typeof type === "function") [type, callback] = ["A", type];
      const method = `resolve${type === "A" ? "4" : type === "AAAA" ? "6" : String(type)[0] + String(type).slice(1).toLowerCase()}`;
      if (typeof this[method] !== "function") throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'rrtype' is invalid. Received '${type}'`);
      return this[method](name, callback);
    }
    reverse(address, callback) {
      if (!net.isIP(address)) throw Object.assign(coded(Error, "EINVAL", `getHostByAddr EINVAL ${address}`), { syscall: "getHostByAddr", hostname: address });
      return this._ask(reversed(address), "PTR", "getHostByAddr", address, callback);
    }
  }
  const METHODS = {
    resolve4: ["A", "queryA"], resolve6: ["AAAA", "queryAaaa"], resolveCaa: ["CAA", "queryCaa"], resolveCname: ["CNAME", "queryCname"],
    resolveMx: ["MX", "queryMx"], resolveNaptr: ["NAPTR", "queryNaptr"], resolveNs: ["NS", "queryNs"], resolvePtr: ["PTR", "queryPtr"],
    resolveSoa: ["SOA", "querySoa"], resolveSrv: ["SRV", "querySrv"], resolveTlsa: ["TLSA", "queryTlsa"], resolveTxt: ["TXT", "queryTxt"],
  };
  for (const [method, [type, syscall]] of Object.entries(METHODS)) {
    Resolver.prototype[method] = function (name, options, callback) {
      if (typeof options === "function") [options, callback] = [{}, options];
      return this._ask(name, type, syscall, undefined, callback && ((error, records) => {
        if (error) return callback(error);
        if (type === "SOA") return callback(null, records[0]);
        if ((type === "A" || type === "AAAA") && !options?.ttl) records = records.map(({ address }) => address);
        callback(null, records);
      }));
    };
  }

  const SERVICES = { 21: "ftp", 22: "ssh", 25: "smtp", 53: "domain", 80: "http", 110: "pop3", 143: "imap", 443: "https" };
  function lookupService(address, port, callback) {
    if (!net.isIP(address)) throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The argument 'address' is invalid. Received '${address}'`);
    must(callback, "callback", "function");
    return usual.reverse(address, (error, names) => (error ? callback(error) : callback(null, names[0], SERVICES[port] ?? String(port))));
  }

  const usual = new Resolver();
  const names = ["resolve", "reverse", "getServers", "setServers", ...Object.keys(METHODS)];
  const bound = (of) => Object.fromEntries(names.map((name) => [name, of[name].bind(of)]));
  const later = (call) => (...args) => new Promise((resolve, reject) => call(...args, (error, value) => (error ? reject(error) : resolve(value))));

  class PromisesResolver extends Resolver {}
  for (const name of ["resolve", "reverse", ...Object.keys(METHODS)]) {
    PromisesResolver.prototype[name] = function (...args) {
      return later(Resolver.prototype[name].bind(plain(this)))(...args);
    };
  }
  // `resolve` goes through the other methods, which here answer promises.
  const plain = (resolver) =>
    new Proxy(resolver, {
      get: (target, name) => {
        const value = Resolver.prototype[name];
        return typeof value === "function" ? value.bind(name === "_ask" ? target : plain(target)) : target[name];
      },
    });
  const usualPromises = new PromisesResolver();
  usualPromises._ask = (...args) => usual._ask(...args);

  const setDefaultResultOrder = (name) => void (order = checkOrder(name));
  const getDefaultResultOrder = () => order;
  const CODES = Object.fromEntries(
    "NODATA FORMERR SERVFAIL NOTFOUND NOTIMP REFUSED BADQUERY BADNAME BADFAMILY BADRESP CONNREFUSED TIMEOUT EOF FILE NOMEM DESTRUCTION BADSTR BADFLAGS NONAME BADHINTS NOTINITIALIZED LOADIPHLPAPI ADDRGETNETWORKPARAMS CANCELLED"
      .split(" ")
      .map((name) => [name, `E${name}`]),
  );
  const askLater = Object.fromEntries(
    ["resolve", "reverse", ...Object.keys(METHODS)].map((name) => [name, async (...args) => later(usual[name].bind(usual))(...args)]),
  );
  return {
    ADDRCONFIG: 1024,
    ALL: 256,
    V4MAPPED: 2048,
    ...CODES,
    Resolver,
    lookup,
    lookupService,
    setDefaultResultOrder,
    getDefaultResultOrder,
    ...bound(usual),
    promises: {
      ...CODES,
      Resolver: PromisesResolver,
      lookup: async (hostname, options) => lookup[custom](hostname, options),
      lookupService: async (address, port) =>
        new Promise((resolve, reject) => lookupService(address, port, (error, hostname, service) => (error ? reject(error) : resolve({ hostname, service })))),
      setDefaultResultOrder,
      getDefaultResultOrder,
      getServers: usual.getServers.bind(usual),
      setServers: usual.setServers.bind(usual),
      ...askLater,
    },
  };
}
