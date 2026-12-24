// The algorithms of Node's lib/querystring.js, over the engine's own
// `encodeURIComponent`, which leaves the same characters bare.
export default function querystring(unescapeBuffer) {
  const escape = (value) => encodeURIComponent(typeof value === "object" ? String(value) : value + "");

  const unescape = (text, decodeSpaces) => {
    try {
      return decodeURIComponent(text);
    } catch {
      return exports.unescapeBuffer(text, decodeSpaces).toString();
    }
  };

  const primitive = (value) => {
    if (typeof value === "string") return value;
    if (typeof value === "number") return Number.isFinite(value) ? "" + value : "";
    if (typeof value === "bigint" || typeof value === "boolean") return "" + value;
    return "";
  };

  function stringify(object, separator, equals, options) {
    if (object === null || typeof object !== "object") return "";
    separator ||= "&";
    equals ||= "=";
    const encode = typeof options?.encodeURIComponent === "function" ? options.encodeURIComponent : exports.escape;
    const fields = [];
    for (const key of Object.keys(object)) {
      const value = object[key];
      const prefix = encode(primitive(key)) + equals;
      for (const item of Array.isArray(value) ? value : [value]) fields.push(prefix + encode(primitive(item)));
    }
    return fields.join(separator);
  }

  function parse(text, separator, equals, options) {
    const out = Object.create(null);
    if (typeof text !== "string" || text.length === 0) return out;
    separator = separator ? separator + "" : "&";
    equals = equals ? equals + "" : "=";
    let left = typeof options?.maxKeys === "number" ? options.maxKeys : 1000;
    if (left <= 0) left = Infinity;
    const custom = typeof options?.decodeURIComponent === "function" ? options.decodeURIComponent : exports.unescape;
    const decode = (part) => {
      if (custom === unescape && !part.includes("%")) return part;
      try {
        return custom(part);
      } catch {
        return exports.unescape(part, true);
      }
    };
    const plus = custom === unescape ? " " : "%20";
    for (const field of text.split(separator)) {
      if (left-- === 0) break;
      if (field === "") continue;
      const at = field.indexOf(equals);
      const key = decode((at < 0 ? field : field.slice(0, at)).replaceAll("+", plus));
      const value = at < 0 ? "" : decode(field.slice(at + equals.length).replaceAll("+", plus));
      if (!(key in out)) out[key] = value;
      else if (Array.isArray(out[key])) out[key].push(value);
      else out[key] = [out[key], value];
    }
    return out;
  }

  const exports = { unescapeBuffer, unescape, escape, stringify, encode: stringify, parse, decode: parse };
  return exports;
}
