// The parts of `node:fs` that are other parts put together: every callback
// form, the descriptor calls, the streams, `cp` and `opendir`.
export default function extend(fs, promises, native, { Buffer, stream, process }) {
  const CHUNK = 64 * 1024;

  function coded(Base, code, message) {
    const error = new Base(message);
    error.code = code;
    return error;
  }

  function checkCallback(callback) {
    if (typeof callback !== "function") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "cb" argument must be of type function. Received undefined');
    }
    return callback;
  }

  const checkFd = (fd) => {
    if (typeof fd !== "number") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "fd" argument must be of type number. Received ' + typeof fd);
    }
    return fd;
  };

  // A native function reads an absent argument, not an `undefined` one.
  const present = (args) => {
    let length = args.length;
    while (length > 0 && args[length - 1] == null) length--;
    return length === args.length ? args : args.slice(0, length);
  };
  const lenient = (operation) => (...args) => operation(...present(args));
  for (const target of [fs, promises]) {
    for (const [name, value] of Object.entries(target)) {
      // A class is a function too, and only the native functions need this.
      if (typeof value !== "function" || value.prototype) continue;
      target[name] = Object.defineProperty(lenient(value), "name", { value: name, configurable: true });
    }
  }

  const received = (value) => (value == null ? String(value) : `type ${typeof value} (${String(value)})`);
  const encodingOf = (options) => (typeof options === "string" ? options : options?.encoding);
  const toBytes = (data, encoding) => {
    if (typeof data === "string") return Buffer.from(data, encoding ?? "utf8");
    if (data instanceof Uint8Array) return data;
    if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    if (typeof data === "number" || typeof data === "object") {
      throw coded(
        TypeError,
        "ERR_INVALID_ARG_TYPE",
        'The "data" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received ' + received(data),
      );
    }
    return Buffer.from(String(data));
  };
  const seconds = (time) => (time instanceof Date ? time.getTime() / 1000 : Number(time));

  // ---- descriptors

  fs.openSync = (path, flags = "r", mode) => native.open(path, flags, typeof mode === "string" ? parseInt(mode, 8) : mode);
  fs.closeSync = (fd) => native.close(checkFd(fd));
  fs.fstatSync = (fd, options) => shaped(native.fstat(checkFd(fd)), options);
  fs.ftruncateSync = (fd, length) => native.ftruncate(checkFd(fd), length ?? 0);
  fs.fsyncSync = (fd) => native.fsync(checkFd(fd));
  fs.fdatasyncSync = fs.fsyncSync;
  fs.futimesSync = (fd, accessed, modified) => native.futimes(checkFd(fd), seconds(accessed), seconds(modified));

  function readSync(fd, buffer, offsetOrOptions, length, position) {
    checkFd(fd);
    let offset = offsetOrOptions;
    if (offset !== null && typeof offset === "object") ({ offset, length, position } = offset);
    offset ??= 0;
    const view = toBytes(buffer);
    length ??= view.byteLength - offset;
    if (offset < 0 || length < 0 || offset + length > view.byteLength) {
      throw coded(RangeError, "ERR_OUT_OF_RANGE", `The value of "length" is out of range. Received ${length}`);
    }
    if (length === 0 || fd === 0) return 0;
    const bytes = native.read(fd, length, position == null ? null : Number(position));
    view.set(bytes, offset);
    return bytes.length;
  }
  fs.readSync = readSync;

  function writeSync(fd, data, offsetOrOptions, length, position) {
    checkFd(fd);
    let bytes;
    if (typeof data === "string") {
      // `(fd, string, position, encoding)`
      bytes = Buffer.from(data, length ?? "utf8");
      position = offsetOrOptions;
    } else {
      let offset = offsetOrOptions;
      if (offset !== null && typeof offset === "object") ({ offset, length, position } = offset);
      const view = toBytes(data);
      offset ??= 0;
      bytes = view.subarray(offset, offset + (length ?? view.byteLength - offset));
    }
    // The standard streams are the host's, reached as `process.stdout` is.
    if (fd === 1 || fd === 2) {
      (fd === 1 ? process().stdout : process().stderr).write(Buffer.from(bytes).toString());
      return bytes.length;
    }
    let written = 0;
    while (written < bytes.length) {
      written += native.write(fd, bytes.subarray(written), typeof position === "number" ? position + written : null);
    }
    return written;
  }
  fs.writeSync = writeSync;
  fs.readvSync = (fd, buffers, position) => {
    let total = 0;
    for (const buffer of buffers) {
      const count = readSync(fd, buffer, 0, buffer.byteLength, typeof position === "number" ? position + total : null);
      total += count;
      if (count < buffer.byteLength) break;
    }
    return total;
  };
  fs.writevSync = (fd, buffers, position) => {
    let total = 0;
    for (const buffer of buffers) {
      total += writeSync(fd, buffer, 0, buffer.byteLength, typeof position === "number" ? position + total : null);
    }
    return total;
  };

  function readAll(fd) {
    const chunks = [];
    for (;;) {
      const chunk = native.read(fd, CHUNK, null);
      if (chunk.length === 0) return Buffer.concat(chunks);
      chunks.push(chunk);
    }
  }
  function withFile(path, flags, mode, use) {
    if (typeof path === "number") return use(path);
    const fd = fs.openSync(path, flags, mode);
    try {
      return use(fd);
    } finally {
      native.close(fd);
    }
  }

  // ---- whole files, where an option or a descriptor asks for more than the
  // native functions take

  const simple = {
    readFile: promises.readFile,
    readFileSync: fs.readFileSync,
    writeFile: promises.writeFile,
    writeFileSync: fs.writeFileSync,
  };
  const isUtf8 = (encoding) => encoding == null || encoding === "utf8" || encoding === "utf-8";
  const encoded = (bytes, encoding) => (encoding && encoding !== "buffer" ? bytes.toString(encoding) : bytes);
  const aborted = (options) => {
    const signal = options?.signal;
    if (!signal?.aborted) return;
    const error = new Error("The operation was aborted", { cause: signal.reason });
    error.name = "AbortError";
    error.code = "ABORT_ERR";
    throw error;
  };

  fs.readFileSync = function readFileSync(path, options) {
    const encoding = encodingOf(options);
    if (typeof path === "number" || (options?.flag && options.flag !== "r")) {
      return withFile(path, options?.flag ?? "r", undefined, (fd) => encoded(readAll(fd), encoding));
    }
    return encoding == null || encoding === "buffer" ? simple.readFileSync(path) : simple.readFileSync(path, encoding);
  };
  promises.readFile = async function readFile(path, options) {
    aborted(options);
    if (typeof path?.readFile === "function") return path.readFile(options);
    if (typeof path === "number" || (options?.flag && options.flag !== "r")) return fs.readFileSync(path, options);
    const encoding = encodingOf(options);
    return encoding == null || encoding === "buffer" ? simple.readFile(path) : simple.readFile(path, encoding);
  };

  const plainWrite = (path, options, flag) =>
    typeof path !== "number" && flag === "w" && options?.mode === undefined && isUtf8(encodingOf(options));
  function writeWith(path, data, options, flag) {
    const bytes = toBytes(data, encodingOf(options));
    withFile(path, flag, options?.mode ?? 0o666, (fd) => {
      writeSync(fd, bytes);
      if (options?.flush) native.fsync(fd);
    });
  }
  fs.writeFileSync = function writeFileSync(path, data, options) {
    const flag = options?.flag ?? "w";
    if (plainWrite(path, options, flag)) simple.writeFileSync(path, toBytes(data));
    else writeWith(path, data, options, flag);
  };
  promises.writeFile = async function writeFile(path, data, options) {
    aborted(options);
    if (typeof path?.writeFile === "function") return path.writeFile(data, options);
    if (data !== null && typeof data === "object" && !ArrayBuffer.isView(data)) {
      const parts = [];
      for await (const part of data) parts.push(toBytes(part, encodingOf(options)));
      data = Buffer.concat(parts);
    }
    const flag = options?.flag ?? "w";
    if (plainWrite(path, options, flag)) await simple.writeFile(path, toBytes(data));
    else writeWith(path, data, options, flag);
  };
  fs.appendFileSync = function appendFileSync(path, data, options) {
    writeWith(path, data, options, options?.flag ?? "a");
  };
  promises.appendFile = async function appendFile(path, data, options) {
    if (typeof path?.appendFile === "function") return path.appendFile(data, options);
    writeWith(path, data, options, options?.flag ?? "a");
  };

  // ---- options the native forms do not take

  const BIGINT_FIELDS = ["dev", "ino", "mode", "nlink", "uid", "gid", "rdev", "size", "blksize", "blocks"];
  function shaped(stats, options) {
    if (!options?.bigint) return stats;
    const big = Object.create(Object.getPrototypeOf(stats));
    const define = (name, value) => Object.defineProperty(big, name, { value, enumerable: true, configurable: true });
    for (const name of BIGINT_FIELDS) if (stats[name] !== undefined) define(name, BigInt(stats[name]));
    for (const name of ["atime", "mtime", "ctime", "birthtime"]) {
      const ms = stats[`${name}Ms`];
      define(`${name}Ms`, BigInt(Math.trunc(ms)));
      define(`${name}Ns`, BigInt(Math.trunc(ms * 1000)) * 1000n);
      define(name, stats[name]);
    }
    for (const name of ["isFile", "isDirectory", "isSymbolicLink", "isFIFO", "isSocket", "isBlockDevice", "isCharacterDevice"]) {
      Object.defineProperty(big, name, { value: () => stats[name]() });
    }
    return big;
  }
  for (const name of ["stat", "lstat"]) {
    const sync = fs[`${name}Sync`];
    const later = promises[name];
    fs[`${name}Sync`] = Object.defineProperty(
      (path, options) => {
        try {
          return shaped(sync(path), options);
        } catch (error) {
          if (options?.throwIfNoEntry === false && (error.code === "ENOENT" || error.code === "ENOTDIR")) return undefined;
          throw error;
        }
      },
      "name",
      { value: `${name}Sync` },
    );
    promises[name] = Object.defineProperty(async (path, options) => shaped(await later(path), options), "name", { value: name });
  }
  const mkdirOptions = (options) =>
    options !== null && typeof options === "object"
      ? { ...options, mode: typeof options.mode === "string" ? parseInt(options.mode, 8) : options.mode ?? 0o777 }
      : { mode: typeof options === "string" ? parseInt(options, 8) : options ?? 0o777 };
  // What `recursive` answers: the first directory that was not there.
  function firstMissing(path) {
    let missing;
    let at = String(path?.pathname ?? path);
    while (at && !fs.existsSync(at)) {
      missing = at;
      const parent = at.replace(/[\\/]+[^\\/]*[\\/]*$/, "");
      if (parent === at) break;
      at = parent;
    }
    return missing;
  }
  const makeSync = fs.mkdirSync;
  const make = promises.mkdir;
  fs.mkdirSync = function mkdirSync(path, options) {
    const created = options?.recursive ? firstMissing(path) : undefined;
    makeSync(path, mkdirOptions(options));
    return created;
  };
  promises.mkdir = async function mkdir(path, options) {
    const created = options?.recursive ? firstMissing(path) : undefined;
    await make(path, mkdirOptions(options));
    return created;
  };

  // ---- more path operations

  Object.assign(fs, {
    readlinkSync: (path) => native.readlink(path),
    linkSync: (existing, path) => native.link(existing, path),
    truncateSync: (path, length) =>
      typeof path === "number" ? native.ftruncate(path, length ?? 0) : native.truncate(path, length ?? 0),
    utimesSync: (path, accessed, modified) => native.utimes(path, seconds(accessed), seconds(modified)),
    chownSync: (path, user, group) => native.chown(path, user, group),
  });

  function copyAttributes(from, to, options) {
    if (options.preserveTimestamps) {
      const { atimeMs, mtimeMs } = fs.statSync(from);
      native.utimes(to, atimeMs / 1000, mtimeMs / 1000);
    }
  }
  const join = (base, name) => base.replace(/[\\/]+$/, "") + "/" + name;
  const pathString = (path) => (path instanceof Uint8Array ? Buffer.from(path).toString() : path?.href ? decodeURIComponent(path.pathname) : String(path));

  async function cp(source, destination, options = {}) {
    const from = pathString(source);
    const to = pathString(destination);
    if (options.filter && !(await options.filter(from, to))) return;
    const each = cpOne(from, to, options);
    for (const name of each) await cp(join(from, name), join(to, name), options);
  }
  function cpSync(source, destination, options = {}) {
    const from = pathString(source);
    const to = pathString(destination);
    if (options.filter && !options.filter(from, to)) return;
    for (const name of cpOne(from, to, options)) cpSync(join(from, name), join(to, name), options);
  }
  // Copies what `from` is, and answers the names to go on with when it is a
  // directory.
  function cpOne(from, to, options) {
    const { force = true, errorOnExist = false, dereference = false, recursive = false } = options;
    const stats = dereference ? fs.statSync(from) : fs.lstatSync(from);
    if (stats.isDirectory()) {
      if (!recursive) {
        throw coded(Error, "ERR_FS_EISDIR", `Recursive option not enabled, cannot copy a directory: ${from}`);
      }
      const inside = fs.realpathSync(from);
      fs.mkdirSync(to, { recursive: true });
      if ((fs.realpathSync(to) + "/").startsWith(inside + "/")) {
        throw coded(Error, "ERR_FS_CP_EINVAL", `Cannot copy ${from} to a subdirectory of self ${to}`);
      }
      return fs.readdirSync(from);
    }
    const parent = to.replace(/[\\/]+[^\\/]*$/, "");
    if (parent && parent !== to) fs.mkdirSync(parent, { recursive: true });
    const existing = fs.lstatSync(to, { throwIfNoEntry: false });
    if (existing) {
      if (errorOnExist && !force) throw coded(Error, "ERR_FS_CP_EEXIST", `Target already exists: ${to}`);
      if (!force) return [];
      if (stats.isSymbolicLink() || existing.isSymbolicLink()) fs.unlinkSync(to);
    }
    if (stats.isSymbolicLink()) fs.symlinkSync(native.readlink(from), to);
    else fs.copyFileSync(from, to);
    if (!stats.isSymbolicLink()) copyAttributes(from, to, options);
    return [];
  }
  fs.cpSync = cpSync;
  promises.cp = cp;

  class Dir {
    #entries;
    #closed = false;
    constructor(path, options) {
      this.path = path;
      this.#entries = fs.readdirSync(path, { ...options, withFileTypes: true });
    }
    #open() {
      if (this.#closed) throw coded(Error, "ERR_DIR_CLOSED", "Directory handle was closed");
    }
    readSync() {
      this.#open();
      return this.#entries.shift() ?? null;
    }
    closeSync() {
      this.#open();
      this.#closed = true;
    }
    read(callback) {
      if (callback) return forward(async () => this.readSync(), callback);
      return Promise.resolve().then(() => this.readSync());
    }
    close(callback) {
      if (callback) return forward(async () => this.closeSync(), callback);
      return Promise.resolve().then(() => this.closeSync());
    }
    async *[Symbol.asyncIterator]() {
      try {
        for (let entry; (entry = this.readSync()); ) yield entry;
      } finally {
        if (!this.#closed) this.closeSync();
      }
    }
    async [Symbol.asyncDispose]() {
      if (!this.#closed) this.closeSync();
    }
  }
  fs.Dir = Dir;
  fs.opendirSync = (path, options) => new Dir(pathString(path), options);
  fs.mkdtempDisposableSync = (prefix, options) => {
    const path = fs.mkdtempSync(prefix, options);
    const remove = () => fs.rmSync(path, { recursive: true, force: true });
    return { path, remove, [Symbol.dispose]: remove };
  };

  const unavailable = (name) =>
    Object.defineProperty(
      () => {
        throw coded(TypeError, "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", `The feature ${name} is unavailable on the current platform`);
      },
      "name",
      { value: name },
    );
  fs.watch = unavailable("watch");
  promises.watch = unavailable("watch");

  // Node's fallback for file systems with no notification is to poll, which
  // is all `watchFile` ever does.
  const watched = new Map();
  fs.watchFile = (path, options, listener = options) => {
    const key = pathString(path);
    const now = () => fs.statSync(key, { throwIfNoEntry: false });
    let known = watched.get(key);
    if (!known) {
      known = { listeners: new Set(), last: now() };
      known.timer = setInterval(() => {
        const stats = now();
        if (stats?.mtimeMs === known.last?.mtimeMs && stats?.size === known.last?.size) return;
        const before = known.last;
        known.last = stats;
        for (const heard of [...known.listeners]) heard(stats, before);
      }, options?.interval ?? 5007);
      watched.set(key, known);
    }
    known.listeners.add(checkCallback(listener));
  };
  fs.unwatchFile = (path, listener) => {
    const key = pathString(path);
    const known = watched.get(key);
    if (!known) return;
    if (listener) known.listeners.delete(listener);
    else known.listeners.clear();
    if (known.listeners.size === 0) {
      clearInterval(known.timer);
      watched.delete(key);
    }
  };

  // ---- the promise and callback forms

  for (const name of ["readlink", "link", "truncate", "utimes", "chown", "opendir", "mkdtempDisposable"]) {
    promises[name] ??= Object.defineProperty(async (...args) => fs[`${name}Sync`](...args), "name", { value: name });
  }

  // The callback runs as a job of its own, so what it throws is uncaught
  // rather than a rejection of a promise nobody holds.
  function forward(operation, callback) {
    operation().then(
      (value) => queueMicrotask(() => (value === undefined ? callback(null) : callback(null, value))),
      (error) => queueMicrotask(() => callback(error)),
    );
  }
  for (const [name, operation] of Object.entries(promises)) {
    if (typeof operation !== "function" || name === "open" || name === "watch") continue;
    fs[name] = Object.defineProperty(
      function (...args) {
        const callback = checkCallback(args.pop());
        forward(() => operation(...args), callback);
      },
      "name",
      { value: name },
    );
  }
  for (const name of ["open", "close", "fstat", "ftruncate", "fsync", "fdatasync", "futimes"]) {
    const sync = fs[`${name}Sync`];
    fs[name] = Object.defineProperty(
      function (...args) {
        const callback = name === "close" && args.length < 2 ? () => {} : checkCallback(args.pop());
        forward(async () => sync(...args), callback);
      },
      "name",
      { value: name },
    );
  }
  const promisified = Symbol.for("nodejs.util.promisify.custom");
  for (const [name, count, buffer, sync] of [
    ["read", "bytesRead", "buffer", readSync],
    ["write", "bytesWritten", "buffer", writeSync],
    ["readv", "bytesRead", "buffers", fs.readvSync],
    ["writev", "bytesWritten", "buffers", fs.writevSync],
  ]) {
    fs[name] = Object.defineProperty(
      function (fd, ...args) {
        const callback = checkCallback(args.pop());
        // `read(fd, [options,] callback)` allocates its own.
        if (name === "read" && !ArrayBuffer.isView(args[0])) {
          const { buffer = Buffer.alloc(16384), ...options } = args[0] ?? {};
          args = [buffer, options];
        }
        Promise.resolve()
          .then(() => sync(fd, ...args))
          .then(
            (total) => queueMicrotask(() => callback(null, total, args[0])),
            (error) => queueMicrotask(() => callback(error)),
          );
      },
      "name",
      { value: name },
    );
    fs[name][promisified] = async (...args) => {
      const total = sync(...args);
      return { [count]: total, [buffer]: args[1] };
    };
  }
  fs.exists = (path, callback) => {
    checkCallback(callback);
    queueMicrotask(() => callback(fs.existsSync(path)));
  };
  fs.exists[promisified] = async (path) => fs.existsSync(path);
  fs.realpath.native = fs.realpath;
  fs.realpathSync.native = fs.realpathSync;
  fs.openAsBlob = async (path, options) => new Blob([await promises.readFile(path)], options);

  // ---- streams, over `node:stream`, which loads when the first one is made

  let ready = false;
  function streams() {
    const module = stream();
    if (!ready) {
      ready = true;
      for (const [own, base] of [
        [ReadStream, module.Readable],
        [WriteStream, module.Writable],
      ]) {
        Object.setPrototypeOf(own.prototype, base.prototype);
        Object.setPrototypeOf(own, base);
      }
    }
    return module;
  }

  const streamOptions = (options) => (typeof options === "string" ? { encoding: options } : { ...options });

  // What both kinds do about their descriptor.
  function start(self, path, options, flags) {
    self.path = typeof path === "string" || path instanceof Uint8Array ? path : path == null ? undefined : pathString(path);
    self.fd = options.fd == null ? null : typeof options.fd === "object" ? options.fd.fd : options.fd;
    self.flags = options.flags ?? flags;
    self.mode = options.mode ?? 0o666;
    self.start = options.start;
    self.pos = options.start;
    self.closed_ = false;
  }
  function construct(callback) {
    if (this.fd !== null) return callback();
    let failure = null;
    try {
      this.fd = fs.openSync(this.path, this.flags, this.mode);
    } catch (error) {
      failure = error;
    }
    if (failure) return callback(failure);
    callback();
    this.emit("open", this.fd);
    this.emit("ready");
  }
  function destroy(error, callback) {
    const { fd } = this;
    if (fd === null || this.closed_ || this.autoClose === false) return callback(error);
    this.closed_ = true;
    this.fd = null;
    try {
      native.close(fd);
    } catch (failure) {
      error ??= failure;
    }
    callback(error);
  }

  function ReadStream(path, options) {
    const { Readable } = streams();
    if (!(this instanceof ReadStream)) return new ReadStream(path, options);
    options = streamOptions(options);
    options.highWaterMark ??= CHUNK;
    options.autoDestroy = options.autoClose ?? options.autoDestroy ?? true;
    start(this, path, options, "r");
    this.end = options.end ?? Infinity;
    this.autoClose = options.autoDestroy;
    this.bytesRead = 0;
    if (this.start !== undefined && (typeof this.start !== "number" || this.start < 0)) {
      throw coded(RangeError, "ERR_OUT_OF_RANGE", `The value of "start" is out of range. Received ${this.start}`);
    }
    if (this.start !== undefined && this.start > this.end) {
      throw coded(RangeError, "ERR_OUT_OF_RANGE", `The value of "start" is out of range. It must be <= "end" (here: ${this.end}). Received ${this.start}`);
    }
    Readable.call(this, options);
    if (options.encoding) this.setEncoding(options.encoding);
  }
  ReadStream.prototype._construct = construct;
  ReadStream.prototype._destroy = destroy;
  ReadStream.prototype._read = function (size) {
    const left = this.pos === undefined ? this.end - this.bytesRead + 1 : this.end - this.pos + 1;
    const length = Math.min(left, size);
    if (length <= 0) return void this.push(null);
    let chunk;
    try {
      chunk = native.read(this.fd, length, this.pos ?? null);
    } catch (error) {
      return void this.destroy(error);
    }
    this.bytesRead += chunk.length;
    if (this.pos !== undefined) this.pos += chunk.length;
    this.push(chunk.length > 0 ? chunk : null);
  };
  ReadStream.prototype.close = function (callback) {
    if (callback) this.closed ? queueMicrotask(callback) : this.once("close", callback);
    this.destroy();
  };
  Object.defineProperty(ReadStream.prototype, "pending", {
    configurable: true,
    get() {
      return this.fd === null;
    },
  });

  function WriteStream(path, options) {
    const { Writable } = streams();
    if (!(this instanceof WriteStream)) return new WriteStream(path, options);
    options = streamOptions(options);
    options.decodeStrings = true;
    options.autoDestroy = options.autoClose ?? options.autoDestroy ?? true;
    start(this, path, options, "w");
    this.autoClose = options.autoDestroy;
    this.bytesWritten = 0;
    Writable.call(this, options);
    if (options.encoding) this.setDefaultEncoding(options.encoding);
  }
  WriteStream.prototype._construct = construct;
  WriteStream.prototype._destroy = destroy;
  WriteStream.prototype._write = function (data, encoding, callback) {
    try {
      const written = writeSync(this.fd, data, 0, data.length, this.pos ?? null);
      this.bytesWritten += written;
      if (this.pos !== undefined) this.pos += written;
    } catch (error) {
      return callback(error);
    }
    callback();
  };
  WriteStream.prototype.close = function (callback) {
    if (callback) this.closed ? queueMicrotask(callback) : this.once("close", callback);
    this.end();
  };
  WriteStream.prototype.destroySoon = function () {
    this.end();
  };
  Object.defineProperty(WriteStream.prototype, "pending", {
    configurable: true,
    get() {
      return this.fd === null;
    },
  });

  Object.assign(fs, {
    ReadStream,
    WriteStream,
    FileReadStream: ReadStream,
    FileWriteStream: WriteStream,
    createReadStream: (path, options) => new ReadStream(path, options),
    createWriteStream: (path, options) => new WriteStream(path, options),
  });
}
