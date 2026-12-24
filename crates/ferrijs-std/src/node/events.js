// Adapted from Node.js v27 lib/events.js.
//
// Copyright Node.js contributors. All rights reserved.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to
// deal in the Software without restriction, including without limitation the
// rights to use, copy, modify, merge, publish, distribute, sublicense, and/or
// sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
// FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS
// IN THE SOFTWARE.

export default function load({ inspect, DOMException }) {
  const kCapture = Symbol("kCapture");
  const kErrorMonitor = Symbol("events.errorMonitor");
  const kRejection = Symbol.for("nodejs.rejection");
  const apply = Reflect.apply;
  let defaultMaxListeners = 10;

  function coded(Base, code, message) {
    const error = new Base(message);
    error.code = code;
    return error;
  }

  function checkListener(listener) {
    if (typeof listener !== "function") {
      const received = listener == null ? ` ${listener}` : ` type ${typeof listener} (${inspect(listener)})`;
      throw coded(
        TypeError,
        "ERR_INVALID_ARG_TYPE",
        `The "listener" argument must be of type function. Received${received}`,
      );
    }
  }

  function checkNumber(value, name) {
    if (typeof value !== "number") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", `The "${name}" argument must be of type number`);
    }
    if (value < 0 || Number.isNaN(value)) {
      throw coded(
        RangeError,
        "ERR_OUT_OF_RANGE",
        `The value of "${name}" is out of range. It must be >= 0. Received ${value}`,
      );
    }
  }

  function checkSignal(signal) {
    if (signal !== undefined && (signal === null || typeof signal !== "object" || !("aborted" in signal))) {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "options.signal" property must be an instance of AbortSignal');
    }
  }

  function abortError(signal) {
    const error = new Error("The operation was aborted", { cause: signal?.reason });
    error.name = "AbortError";
    error.code = "ABORT_ERR";
    return error;
  }

  function EventEmitter(options) {
    EventEmitter.init.call(this, options);
  }

  EventEmitter.prototype._events = undefined;
  EventEmitter.prototype._eventsCount = 0;
  EventEmitter.prototype._maxListeners = undefined;
  Object.defineProperty(EventEmitter.prototype, kCapture, { value: false, writable: true });

  EventEmitter.init = function (options) {
    if (this._events === undefined || this._events === Object.getPrototypeOf(this)._events) {
      this._events = { __proto__: null };
      this._eventsCount = 0;
    }
    this._maxListeners = this._maxListeners || undefined;
    if (options?.captureRejections) this[kCapture] = true;
  };

  function takeRejection(emitter, promise, type, args) {
    promise.then(undefined, (error) => {
      if (typeof emitter[kRejection] === "function") {
        emitter[kRejection](error, type, ...args);
        return;
      }
      const previous = emitter[kCapture];
      try {
        emitter[kCapture] = false;
        emitter.emit("error", error);
      } finally {
        emitter[kCapture] = previous;
      }
    });
  }

  EventEmitter.prototype.setMaxListeners = function setMaxListeners(n) {
    checkNumber(n, "setMaxListeners");
    this._maxListeners = n;
    return this;
  };

  const maxListeners = (emitter) => (emitter._maxListeners === undefined ? defaultMaxListeners : emitter._maxListeners);

  EventEmitter.prototype.getMaxListeners = function getMaxListeners() {
    return maxListeners(this);
  };

  EventEmitter.prototype.emit = function emit(type, ...args) {
    const events = this._events;
    if (type === "error") {
      if (events !== undefined && events[kErrorMonitor] !== undefined) this.emit(kErrorMonitor, ...args);
      if (events === undefined || events.error === undefined) {
        const error = args[0];
        if (error instanceof Error) throw error;
        let shown;
        try {
          shown = inspect(error);
        } catch {
          shown = error;
        }
        const unhandled = coded(Error, "ERR_UNHANDLED_ERROR", `Unhandled error. (${shown})`);
        unhandled.context = error;
        throw unhandled;
      }
    } else if (events === undefined) {
      return false;
    }
    const handler = events[type];
    if (handler === undefined) return false;
    if (typeof handler === "function") {
      const result = apply(handler, this, args);
      if (result != null && this[kCapture] && typeof result.then === "function") takeRejection(this, result, type, args);
      return true;
    }
    for (const listener of handler.slice()) {
      const result = apply(listener, this, args);
      if (result != null && this[kCapture] && typeof result.then === "function") takeRejection(this, result, type, args);
    }
    return true;
  };

  function add(target, type, listener, prepend) {
    checkListener(listener);
    let events = target._events;
    if (events === undefined) {
      events = target._events = { __proto__: null };
      target._eventsCount = 0;
    } else if (events.newListener !== undefined) {
      target.emit("newListener", type, listener.listener ?? listener);
      events = target._events;
    }
    let existing = events[type];
    if (existing === undefined) {
      events[type] = listener;
      ++target._eventsCount;
      return target;
    }
    if (typeof existing === "function") {
      existing = events[type] = prepend ? [listener, existing] : [existing, listener];
    } else if (prepend) {
      existing.unshift(listener);
    } else {
      existing.push(listener);
    }
    const most = maxListeners(target);
    if (most > 0 && existing.length > most && !existing.warned) {
      existing.warned = true;
      const warning = new Error(
        `Possible EventEmitter memory leak detected. ${existing.length} ${String(type)} listeners added to ` +
          `${inspect(target, { depth: -1 })}. MaxListeners is ${most}. Use emitter.setMaxListeners() to increase limit`,
      );
      warning.name = "MaxListenersExceededWarning";
      warning.emitter = target;
      warning.type = type;
      warning.count = existing.length;
      globalThis.process?.emitWarning?.(warning);
    }
    return target;
  }

  EventEmitter.prototype.addListener = function addListener(type, listener) {
    return add(this, type, listener, false);
  };
  EventEmitter.prototype.on = EventEmitter.prototype.addListener;
  EventEmitter.prototype.prependListener = function prependListener(type, listener) {
    return add(this, type, listener, true);
  };

  function onceWrapper(target, type, listener) {
    const state = { fired: false };
    const wrapped = function (...args) {
      if (state.fired) return undefined;
      target.removeListener(type, wrapped);
      state.fired = true;
      return apply(listener, target, args);
    };
    wrapped.listener = listener;
    return wrapped;
  }

  EventEmitter.prototype.once = function once(type, listener) {
    checkListener(listener);
    return this.on(type, onceWrapper(this, type, listener));
  };
  EventEmitter.prototype.prependOnceListener = function prependOnceListener(type, listener) {
    checkListener(listener);
    return this.prependListener(type, onceWrapper(this, type, listener));
  };

  EventEmitter.prototype.removeListener = function removeListener(type, listener) {
    checkListener(listener);
    const events = this._events;
    const list = events?.[type];
    if (list === undefined) return this;
    if (list === listener || list.listener === listener) {
      if (--this._eventsCount === 0) this._events = { __proto__: null };
      else delete events[type];
      if (events.removeListener) this.emit("removeListener", type, list.listener || listener);
      return this;
    }
    if (typeof list === "function") return this;
    const at = list.findLastIndex((found) => found === listener || found.listener === listener);
    if (at < 0) return this;
    // A new array, so an emit already walking the old one is not disturbed.
    const rest = list.toSpliced(at, 1);
    rest.warned = list.warned;
    events[type] = rest.length === 1 ? rest[0] : rest;
    if (events.removeListener !== undefined) this.emit("removeListener", type, listener);
    return this;
  };
  EventEmitter.prototype.off = EventEmitter.prototype.removeListener;

  EventEmitter.prototype.removeAllListeners = function removeAllListeners(type) {
    const events = this._events;
    if (events === undefined) return this;
    if (events.removeListener === undefined) {
      if (arguments.length === 0) {
        this._events = { __proto__: null };
        this._eventsCount = 0;
      } else if (events[type] !== undefined) {
        if (--this._eventsCount === 0) this._events = { __proto__: null };
        else delete events[type];
      }
      return this;
    }
    if (arguments.length === 0) {
      for (const key of Reflect.ownKeys(events)) if (key !== "removeListener") this.removeAllListeners(key);
      this.removeAllListeners("removeListener");
      this._events = { __proto__: null };
      this._eventsCount = 0;
      return this;
    }
    const listeners = events[type];
    if (typeof listeners === "function") this.removeListener(type, listeners);
    else if (listeners !== undefined) for (const listener of listeners.toReversed()) this.removeListener(type, listener);
    return this;
  };

  function listenersOf(target, type, unwrap) {
    const found = target._events?.[type];
    if (found === undefined) return [];
    const list = typeof found === "function" ? [found] : found.slice();
    return unwrap ? list.map((listener) => listener.listener || listener) : list;
  }

  EventEmitter.prototype.listeners = function listeners(type) {
    return listenersOf(this, type, true);
  };
  EventEmitter.prototype.rawListeners = function rawListeners(type) {
    return listenersOf(this, type, false);
  };
  EventEmitter.prototype.listenerCount = function listenerCount(type, listener) {
    const all = listenersOf(this, type, false);
    return listener == null ? all.length : all.filter((l) => l === listener || l.listener === listener).length;
  };
  EventEmitter.prototype.eventNames = function eventNames() {
    return this._eventsCount > 0 ? Reflect.ownKeys(this._events) : [];
  };

  const isEmitter = (value) => typeof value?.on === "function";
  const isTarget = (value) => typeof value?.addEventListener === "function";

  function listen(emitter, name, listener, flags) {
    if (isEmitter(emitter)) emitter[flags?.once ? "once" : "on"](name, listener);
    else if (isTarget(emitter)) emitter.addEventListener(name, listener, flags);
    else throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "emitter" argument must be an instance of EventEmitter');
  }
  function unlisten(emitter, name, listener) {
    if (typeof emitter.removeListener === "function") emitter.removeListener(name, listener);
    else emitter.removeEventListener(name, listener);
  }

  function addAbortListener(signal, listener) {
    if (signal === undefined) throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "signal" argument must be an instance of AbortSignal');
    checkSignal(signal);
    checkListener(listener);
    let remove;
    if (signal.aborted) queueMicrotask(() => listener());
    else {
      signal.addEventListener("abort", listener, { once: true });
      remove = () => signal.removeEventListener("abort", listener);
    }
    return { [Symbol.dispose]: () => remove?.() };
  }

  async function once(emitter, name, options = {}) {
    if (options === null || typeof options !== "object") {
      throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "options" argument must be of type object');
    }
    const { signal } = options;
    checkSignal(signal);
    if (signal?.aborted) throw abortError(signal);
    return new Promise((resolve, reject) => {
      const done = () => {
        unlisten(emitter, name, resolver);
        if (isEmitter(emitter)) emitter.removeListener("error", failed);
        signal?.removeEventListener("abort", aborted);
      };
      const failed = (error) => {
        done();
        reject(error);
      };
      const resolver = (...args) => {
        done();
        resolve(args);
      };
      const aborted = () => failed(abortError(signal));
      listen(emitter, name, resolver, { once: true });
      if (name !== "error" && isEmitter(emitter)) emitter.once("error", failed);
      signal?.addEventListener("abort", aborted, { once: true });
    });
  }

  function on(emitter, name, options = {}) {
    const { signal, close = [] } = options;
    checkSignal(signal);
    if (signal?.aborted) throw abortError(signal);
    const values = [];
    const waiting = [];
    let failure = null;
    let finished = false;
    const stop = () => {
      if (finished) return Promise.resolve({ value: undefined, done: true });
      finished = true;
      unlisten(emitter, name, take);
      if (isEmitter(emitter)) emitter.removeListener("error", fail);
      for (const end of close) unlisten(emitter, end, stop);
      signal?.removeEventListener("abort", aborted);
      for (const { resolve } of waiting.splice(0)) resolve({ value: undefined, done: true });
      return Promise.resolve({ value: undefined, done: true });
    };
    const take = (...args) => {
      const next = waiting.shift();
      if (next) next.resolve({ value: args, done: false });
      else values.push(args);
    };
    const fail = (error) => {
      const next = waiting.shift();
      if (next) next.reject(error);
      else failure = error;
      stop();
    };
    const aborted = () => fail(abortError(signal));
    listen(emitter, name, take);
    if (name !== "error" && isEmitter(emitter)) emitter.on("error", fail);
    for (const end of close) listen(emitter, end, stop);
    signal?.addEventListener("abort", aborted, { once: true });
    return {
      next() {
        if (values.length) return Promise.resolve({ value: values.shift(), done: false });
        if (failure) {
          const error = failure;
          failure = null;
          return Promise.reject(error);
        }
        if (finished) return Promise.resolve({ value: undefined, done: true });
        return new Promise((resolve, reject) => waiting.push({ resolve, reject }));
      },
      return: stop,
      throw(error) {
        if (!(error instanceof Error)) {
          throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "EventEmitter.AsyncIterator" property must be an instance of Error');
        }
        fail(error);
      },
      [Symbol.asyncIterator]() {
        return this;
      },
      [Symbol.asyncDispose]: stop,
    };
  }

  function getEventListeners(target, type) {
    if (typeof target?.listeners === "function") return target.listeners(type);
    if (isTarget(target)) return [];
    throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "emitter" argument must be an instance of EventEmitter or EventTarget');
  }

  function setMaxListeners(n = defaultMaxListeners, ...targets) {
    checkNumber(n, "setMaxListeners");
    if (targets.length === 0) defaultMaxListeners = n;
    for (const target of targets) {
      if (typeof target?.setMaxListeners === "function") target.setMaxListeners(n);
      else if (!isTarget(target)) {
        throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "eventTargets" argument must be an instance of EventEmitter or EventTarget');
      }
    }
  }

  function getMaxListeners(target) {
    if (typeof target?.getMaxListeners === "function") return target.getMaxListeners();
    if (isTarget(target)) return defaultMaxListeners;
    throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "emitter" argument must be an instance of EventEmitter or EventTarget');
  }

  function listenerCount(target, type) {
    if (typeof target?.listenerCount === "function") return target.listenerCount(type);
    return getEventListeners(target, type).length;
  }

  Object.defineProperties(EventEmitter, {
    defaultMaxListeners: {
      enumerable: true,
      get: () => defaultMaxListeners,
      set(n) {
        checkNumber(n, "defaultMaxListeners");
        defaultMaxListeners = n;
      },
    },
    captureRejections: {
      enumerable: true,
      get: () => EventEmitter.prototype[kCapture],
      set(value) {
        if (typeof value !== "boolean") {
          throw coded(TypeError, "ERR_INVALID_ARG_TYPE", 'The "EventEmitter.captureRejections" property must be of type boolean');
        }
        EventEmitter.prototype[kCapture] = value;
      },
    },
  });
  // Node's `module.exports` for this module is the class, with the rest on it.
  return Object.assign(EventEmitter, {
    once,
    on,
    getEventListeners,
    getMaxListeners,
    setMaxListeners,
    listenerCount,
    addAbortListener,
    EventEmitter,
    usingDomains: false,
    captureRejectionSymbol: kRejection,
    errorMonitor: kErrorMonitor,
  });
}
