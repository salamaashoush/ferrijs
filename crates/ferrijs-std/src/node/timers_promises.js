// `node:timers/promises`, over the realm's own timers.
export default function load() {
  const { setTimeout, clearTimeout, setInterval, clearInterval, setImmediate, clearImmediate } = globalThis;

  function invalid(name, expected, value) {
    const error = new TypeError(`The "${name}" property must be ${expected}. Received ${value === null ? "null" : typeof value}`);
    error.code = "ERR_INVALID_ARG_TYPE";
    return error;
  }

  function check(options) {
    if (options === null || typeof options !== "object") {
      const error = new TypeError('The "options" argument must be of type object.');
      error.code = "ERR_INVALID_ARG_TYPE";
      throw error;
    }
    const { signal, ref = true } = options;
    if (signal !== undefined && (signal === null || typeof signal !== "object" || !("aborted" in signal))) {
      throw invalid("options.signal", "an instance of AbortSignal", signal);
    }
    if (typeof ref !== "boolean") throw invalid("options.ref", "of type boolean", ref);
    return { signal, ref };
  }

  function aborted(signal) {
    const error = new Error("The operation was aborted", { cause: signal.reason });
    error.name = "AbortError";
    error.code = "ABORT_ERR";
    return error;
  }

  async function wait(arm, clear, options) {
    const { signal, ref } = check(options);
    if (signal?.aborted) throw aborted(signal);
    return new Promise((resolve, reject) => {
      const stop = () => {
        clear(timer);
        reject(aborted(signal));
      };
      const timer = arm((value) => {
        signal?.removeEventListener("abort", stop);
        resolve(value);
      });
      if (!ref) timer.unref();
      signal?.addEventListener("abort", stop, { once: true });
    });
  }

  const promises = {
    setTimeout: (delay, value, options = {}) => wait((done) => setTimeout(done, delay, value), clearTimeout, options),
    setImmediate: (value, options = {}) => wait((done) => setImmediate(done, value), clearImmediate, options),
    async *setInterval(delay, value, options = {}) {
      const { signal, ref } = check(options);
      if (signal?.aborted) throw aborted(signal);
      // Ticks nobody has taken yet, so a slow consumer misses none.
      let due = 0;
      let wake;
      const tick = () => {
        due++;
        wake?.();
      };
      const stop = () => wake?.();
      const timer = setInterval(tick, delay);
      if (!ref) timer.unref();
      signal?.addEventListener("abort", stop, { once: true });
      try {
        while (!signal?.aborted) {
          if (due === 0) await new Promise((resolve) => (wake = resolve));
          for (; due > 0; due--) yield value;
        }
        throw aborted(signal);
      } finally {
        clearInterval(timer);
        signal?.removeEventListener("abort", stop);
      }
    },
  };
  promises.scheduler = {
    wait: (delay, options) => promises.setTimeout(delay, undefined, options),
    yield: () => promises.setImmediate(),
  };
  for (const name of ["setTimeout", "setImmediate", "setInterval"]) {
    Object.defineProperty(promises[name], "name", { value: name, configurable: true });
  }
  return promises;
}
