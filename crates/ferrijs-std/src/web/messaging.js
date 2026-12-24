export default function messaging({ Event, EventTarget, DOMException, structuredClone, setTimeout, queueMicrotask }) {
  const tag = (constructor) =>
    Object.defineProperty(constructor.prototype, Symbol.toStringTag, { value: constructor.name, configurable: true });

  class ErrorEvent extends Event {
    #init;
    constructor(type, init = {}) {
      super(type, init ?? {});
      const { message = "", filename = "", lineno = 0, colno = 0, error } = init ?? {};
      this.#init = { message: `${message}`, filename: `${filename}`, lineno: lineno >>> 0, colno: colno >>> 0, error };
    }
    get message() { return this.#init.message; }
    get filename() { return this.#init.filename; }
    get lineno() { return this.#init.lineno; }
    get colno() { return this.#init.colno; }
    get error() { return this.#init.error; }
  }

  class PromiseRejectionEvent extends Event {
    #promise;
    #reason;
    constructor(type, init) {
      if (init?.promise === undefined) {
        throw new TypeError("PromiseRejectionEvent: the 'promise' member of the init dictionary is required");
      }
      super(type, init);
      this.#promise = init.promise;
      this.#reason = init.reason;
    }
    get promise() { return this.#promise; }
    get reason() { return this.#reason; }
  }

  class MessageEvent extends Event {
    #init;
    constructor(type, init = {}) {
      super(type, init ?? {});
      const { data = null, origin = "", lastEventId = "", source = null, ports = [] } = init ?? {};
      this.#init = {
        data,
        origin: `${origin}`,
        lastEventId: `${lastEventId}`,
        source,
        ports: Object.freeze([...ports]),
      };
    }
    get data() { return this.#init.data; }
    get origin() { return this.#init.origin; }
    get lastEventId() { return this.#init.lastEventId; }
    get source() { return this.#init.source; }
    get ports() { return this.#init.ports; }
  }

  // A message is a task of its own, after every microtask already queued. A
  // realm built without timers has only the microtask queue.
  const task = setTimeout ? (run) => setTimeout(run, 0) : queueMicrotask;
  const uncloneable = (what) => new DOMException(`${what} could not be transferred`, "DataCloneError");
  const illegal = Symbol("illegal constructor");

  class MessagePort extends EventTarget {
    #peer = null;
    #queue = [];
    #started = false;
    #handlers = { message: null, messageerror: null, close: null };

    constructor(key) {
      if (key !== illegal) throw new TypeError("Illegal constructor");
      super();
      for (const type of Object.keys(this.#handlers)) {
        this.addEventListener(type, (event) => this.#handlers[type]?.call(this, event));
      }
    }

    static entangle() {
      const [a, b] = [new MessagePort(illegal), new MessagePort(illegal)];
      a.#peer = b;
      b.#peer = a;
      return [a, b];
    }

    postMessage(message, options) {
      if (arguments.length === 0) throw new TypeError("postMessage requires a message");
      const transfer = [...(Array.isArray(options) ? options : options?.transfer ?? [])];
      if (new Set(transfer).size !== transfer.length) throw uncloneable("a value listed twice");
      for (const item of transfer) {
        if (!(item instanceof ArrayBuffer) || item.detached) throw uncloneable("a value that is not a live ArrayBuffer");
      }
      const data = structuredClone(message);
      for (const buffer of transfer) buffer.transfer();
      const peer = this.#peer;
      if (!peer) return;
      peer.#queue.push(data);
      if (peer.#started) task(() => peer.#deliver());
    }

    #deliver() {
      if (this.#queue.length === 0) return;
      this.dispatchEvent(new MessageEvent("message", { data: this.#queue.shift() }));
    }

    start() {
      if (this.#started) return;
      this.#started = true;
      for (const _ of this.#queue) task(() => this.#deliver());
    }

    close() {
      const peer = this.#peer;
      if (!peer) return;
      this.#peer = null;
      peer.#peer = null;
      this.#queue.length = 0;
      task(() => peer.dispatchEvent(new Event("close")));
    }

    #handler(type, value) {
      this.#handlers[type] = typeof value === "function" ? value : null;
    }

    get onmessage() { return this.#handlers.message; }
    set onmessage(value) {
      this.#handler("message", value);
      this.start();
    }
    get onmessageerror() { return this.#handlers.messageerror; }
    set onmessageerror(value) { this.#handler("messageerror", value); }
    get onclose() { return this.#handlers.close; }
    set onclose(value) { this.#handler("close", value); }
  }
  const { entangle } = MessagePort;
  delete MessagePort.entangle;

  class MessageChannel {
    #ports = entangle();
    get port1() { return this.#ports[0]; }
    get port2() { return this.#ports[1]; }
  }

  const classes = { ErrorEvent, MessageChannel, MessageEvent, MessagePort, PromiseRejectionEvent };
  Object.values(classes).forEach(tag);
  return classes;
}
