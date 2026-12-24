export default function urlPattern(parse, matchInput) {
  const COMPONENTS = ["protocol", "username", "password", "hostname", "port", "pathname", "search", "hash"];

  const string = (value) => `${value}`.toWellFormed();

  // The `(USVString or URLPatternInit)` of the specification.
  function toInput(input) {
    if (input === undefined || input === null) return {};
    if (typeof input !== "object" && typeof input !== "function") return string(input);
    const init = {};
    for (const key of [...COMPONENTS, "baseURL"]) {
      const value = input[key];
      if (value !== undefined) init[key] = string(value);
    }
    return init;
  }

  // The specification compiles with `v`. quickjs-ng refuses a literal `-`
  // outside a class under that flag, which hostnames are full of, and what it
  // refuses for that reason means the same under `u`.
  function compile(source, ignoreCase) {
    const flags = ignoreCase ? "i" : "";
    try {
      return new RegExp(source, flags + "v");
    } catch {
      return new RegExp(source, flags + "u");
    }
  }

  class URLPattern {
    #components = {};
    #hasRegExpGroups;

    constructor(input, baseOrOptions, options) {
      let base;
      if (typeof baseOrOptions === "object" || baseOrOptions === undefined) options = baseOrOptions ?? options;
      else base = string(baseOrOptions);
      const ignoreCase = Boolean(options?.ignoreCase);
      const parsed = parse(toInput(input), base, ignoreCase);
      for (const [index, name] of COMPONENTS.entries()) {
        const [pattern, source, groups] = parsed.components[index];
        let regexp;
        try {
          regexp = compile(source, ignoreCase);
        } catch (cause) {
          throw new TypeError(`Invalid ${name} pattern '${pattern}'`, { cause });
        }
        this.#components[name] = { pattern, regexp, groups };
      }
      this.#hasRegExpGroups = parsed.hasRegExpGroups;
    }

    #match(input, base) {
      const given = toInput(input);
      if (base !== undefined) base = string(base);
      const parts = matchInput(given, base);
      if (!parts) return null;
      const result = { inputs: base === undefined ? [given] : [given, base] };
      for (const [index, name] of COMPONENTS.entries()) {
        const { regexp, groups } = this.#components[name];
        const found = regexp.exec(parts[index]);
        if (!found) return null;
        result[name] = {
          input: parts[index],
          groups: Object.fromEntries(groups.map((group, at) => [group, found[at + 1]])),
        };
      }
      return result;
    }

    test(input, baseURL) { return this.#match(input, baseURL) !== null; }
    exec(input, baseURL) { return this.#match(input, baseURL); }

    get protocol() { return this.#components.protocol.pattern; }
    get username() { return this.#components.username.pattern; }
    get password() { return this.#components.password.pattern; }
    get hostname() { return this.#components.hostname.pattern; }
    get port() { return this.#components.port.pattern; }
    get pathname() { return this.#components.pathname.pattern; }
    get search() { return this.#components.search.pattern; }
    get hash() { return this.#components.hash.pattern; }
    get hasRegExpGroups() { return this.#hasRegExpGroups; }
  }
  Object.defineProperty(URLPattern.prototype, Symbol.toStringTag, { value: "URLPattern", configurable: true });
  return URLPattern;
}
