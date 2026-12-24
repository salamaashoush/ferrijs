// `node:async_hooks`. A frame is a map from each storage to its store, never
// changed once made, so holding one is all it takes to come back to it.
export default function load(native) {
  let following = false;

  // Until a store is set there is nothing to carry, and `then` is left alone.
  function follow() {
    if (following) return;
    following = true;
    const { prototype } = Promise;
    const { then } = prototype;
    const carry = (callback, frame) =>
      typeof callback !== "function"
        ? callback
        : function (value) {
            const outer = native.set(frame);
            try {
              return Reflect.apply(callback, this, [value]);
            } finally {
              native.set(outer);
            }
          };
    const carried = {
      then(fulfilled, rejected) {
        const frame = native.get();
        if (frame === undefined) return Reflect.apply(then, this, [fulfilled, rejected]);
        return Reflect.apply(then, this, [carry(fulfilled, frame), carry(rejected, frame)]);
      },
    }.then;
    // A realm with frozen intrinsics keeps its own, and carries less.
    if (Object.getOwnPropertyDescriptor(prototype, "then")?.configurable) {
      Object.defineProperty(prototype, "then", { value: carried, writable: true, configurable: true });
    }
  }

  const inside = (frame, run, self, args) => {
    const outer = native.set(frame);
    try {
      return Reflect.apply(run, self, args);
    } finally {
      native.set(outer);
    }
  };
  const mustRun = (run, name) => {
    if (typeof run === "function") return;
    const error = new TypeError(`The "${name}" argument must be of type function. Received ${run === null ? "null" : typeof run}`);
    error.code = "ERR_INVALID_ARG_TYPE";
    throw error;
  };

  let lastId = 1;
  class AsyncResource {
    #frame = native.get();
    #id = ++lastId;
    #trigger;
    constructor(type, options) {
      if (typeof type !== "string") {
        const error = new TypeError(`The "type" argument must be of type string. Received ${typeof type}`);
        error.code = "ERR_INVALID_ARG_TYPE";
        throw error;
      }
      this.#trigger = (typeof options === "number" ? options : options?.triggerAsyncId) ?? 1;
    }
    runInAsyncScope(run, self, ...args) {
      return inside(this.#frame, run, self, args);
    }
    emitDestroy() {
      return this;
    }
    asyncId() {
      return this.#id;
    }
    triggerAsyncId() {
      return this.#trigger;
    }
    bind(run, self) {
      mustRun(run, "fn");
      const resource = this;
      const bound = function (...args) {
        return resource.runInAsyncScope(run, self === undefined ? this : self, ...args);
      };
      return Object.defineProperty(bound, "length", { value: run.length, configurable: true });
    }
    static bind(run, type, self) {
      return new AsyncResource(type || run?.name || "bound-anonymous-fn").bind(run, self);
    }
  }

  class AsyncLocalStorage {
    #name;
    #fallback;
    constructor({ name, defaultValue } = {}) {
      this.#name = name === undefined ? "" : String(name);
      this.#fallback = defaultValue;
    }
    get name() {
      return this.#name;
    }
    #with(store) {
      follow();
      return new Map(native.get()).set(this, store);
    }
    run(store, run, ...args) {
      return inside(this.#with(store), run, null, args);
    }
    exit(run, ...args) {
      return this.run(undefined, run, ...args);
    }
    // For as long as what is running now does, and what it starts.
    enterWith(store) {
      native.set(this.#with(store));
    }
    getStore() {
      const frame = native.get();
      return frame?.has(this) ? frame.get(this) : this.#fallback;
    }
    disable() {
      const frame = native.get();
      if (!frame?.has(this)) return;
      const without = new Map(frame);
      without.delete(this);
      native.set(without.size ? without : undefined);
    }
    withScope(store) {
      const outer = native.set(this.#with(store));
      return { [Symbol.dispose]: () => void native.set(outer) };
    }
    static bind(run) {
      return AsyncResource.bind(run);
    }
    static snapshot() {
      return AsyncResource.bind((run, ...args) => run(...args));
    }
  }

  return {
    AsyncLocalStorage,
    AsyncResource,
    asyncWrapProviders: Object.freeze({ __proto__: null }),
    // Nothing here reports a resource being made, so a hook is never called.
    createHook() {
      const hook = { enable: () => hook, disable: () => hook };
      return hook;
    },
    executionAsyncId: () => 1,
    executionAsyncResource: () => ({}),
    triggerAsyncId: () => 0,
  };
}
