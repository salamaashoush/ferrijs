// The members of `process` that are more than a value, on the emitter
// `process.rs` made.
export default function complete(process, { uptime, memoryUsage, stream, Buffer }) {
  // Written to the console rather than to a descriptor: what a script prints
  // is its host's to route. A final newline is the console's own to add.
  function output(level, fd) {
    const target = Object.create(process);
    // An emitter of its own, not one that shares the listeners of `process`.
    Object.setPrototypeOf(target, Object.getPrototypeOf(process));
    return Object.assign(target, {
      fd,
      isTTY: false,
      writable: true,
      writableLength: 0,
      write(chunk, encoding, callback) {
        if (typeof encoding === "function") callback = encoding;
        if (typeof chunk !== "string") {
          if (!ArrayBuffer.isView(chunk)) {
            const error = new TypeError(
              'The "chunk" argument must be of type string or an instance of Buffer, TypedArray, or DataView.',
            );
            error.code = "ERR_INVALID_ARG_TYPE";
            throw error;
          }
          chunk = Buffer().from(chunk.buffer, chunk.byteOffset, chunk.byteLength).toString();
        }
        globalThis.console[level](chunk.endsWith("\n") ? chunk.slice(0, -1) : chunk);
        if (typeof callback === "function") queueMicrotask(() => callback(null));
        return true;
      },
      end(chunk, encoding, callback) {
        if (typeof chunk === "function") [chunk, callback] = [undefined, chunk];
        else if (typeof encoding === "function") callback = encoding;
        if (chunk != null) this.write(chunk);
        if (typeof callback === "function") queueMicrotask(callback);
        return this;
      },
      cork() {},
      uncork() {},
      getColorDepth: () => 1,
      hasColors: () => false,
    });
  }

  function emitWarning(warning, type, code) {
    let detail;
    if (type !== null && typeof type === "object") ({ type, code, detail } = type);
    else if (typeof type === "function") type = undefined;
    if (typeof code === "function") code = undefined;
    if (typeof warning === "string") {
      const message = warning;
      warning = new Error(message);
      warning.name = type || "Warning";
      if (code !== undefined) warning.code = code;
      if (detail !== undefined) warning.detail = detail;
    } else if (!(warning instanceof Error)) {
      const error = new TypeError('The "warning" argument must be of type string or an instance of Error.');
      error.code = "ERR_INVALID_ARG_TYPE";
      throw error;
    }
    if (warning.name === "DeprecationWarning") {
      if (process.noDeprecation) return;
      if (process.throwDeprecation) throw warning;
    }
    queueMicrotask(() => {
      const tag = warning.code ? `[${warning.code}] ` : "";
      globalThis.console?.warn(`${tag}${warning.name}: ${warning.message}${warning.detail ? `\n${warning.detail}` : ""}`);
      process.emit("warning", warning);
    });
  }

  memoryUsage.rss = () => memoryUsage().rss;
  Object.assign(process, {
    title: process.argv0,
    execPath: process.argv0,
    execArgv: [],
    exitCode: undefined,
    config: { target_defaults: {}, variables: {} },
    features: { inspector: false, debug: false, uv: false, ipv6: true, require_module: true, typescript: "strip" },
    stdout: output("log", 1),
    stderr: output("error", 2),
    emitWarning,
    memoryUsage,
    uptime,
    // The real one can only be read by changing it, for every thread of the
    // host. This is what nearly every system has.
    umask: () => 0o022,
  });

  // Nothing is ever typed at an embedded script: a stream that has ended.
  let stdin;
  Object.defineProperty(process, "stdin", {
    configurable: true,
    enumerable: true,
    get() {
      stdin ??= Object.assign(
        new (stream().Readable)({
          read() {
            this.push(null);
          },
        }),
        { fd: 0, isTTY: false },
      );
      return stdin;
    },
  });
}
