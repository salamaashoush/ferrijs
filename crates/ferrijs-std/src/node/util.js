// Adapted from Node.js v27 lib/util.js, lib/internal/util/inspect.js and
// lib/internal/util/parse_args.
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

export default function extend(util, { errorNames, timers }) {
const { inspect, types } = util;

function coded(Base, code, message) {
  const error = new Base(message);
  error.code = code;
  return error;
}
const wrongType = (name, type, value) => coded(
  TypeError, 'ERR_INVALID_ARG_TYPE',
  `The "${name}" ${name.includes('.') ? 'property' : 'argument'} must be ${type}. Received ${received(value)}`);
function received(value) {
  if (value == null) return String(value);
  if (typeof value === 'function') return `function ${value.name}`;
  if (typeof value === 'object') {
    return value.constructor?.name ? `an instance of ${value.constructor.name}` : inspect(value, { depth: -1 });
  }
  const shown = inspect(value);
  return `type ${typeof value} (${shown.length > 28 ? `${shown.slice(0, 25)}...` : shown})`;
}
const typed = (type) => (value, name) => {
  if (typeof value !== type) throw wrongType(name, `of type ${type}`, value);
};
const validateString = typed('string');
const validateBoolean = typed('boolean');
const validateFunction = typed('function');
const validateArray = (value, name) => {
  if (!Array.isArray(value)) throw wrongType(name, 'an instance of Array', value);
};
const validateObject = (value, name) => {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) throw wrongType(name, 'of type object', value);
};
const each = (validate) => (value, name) => {
  validateArray(value, name);
  value.forEach((item, i) => validate(item, `${name}[${i}]`));
};
const validateStringArray = each(validateString);
const validateBooleanArray = each(validateBoolean);
const validateUnion = (value, name, union) => {
  if (!union.includes(value)) throw wrongType(name, `('${union.join('|')}')`, value);
};

// ---- colours

const defaultFG = 39;
const defaultBG = 49;
inspect.colors = {
  __proto__: null,
  reset: [0, 0],
  bold: [1, 22],
  dim: [2, 22], // Alias: faint
  italic: [3, 23],
  underline: [4, 24],
  blink: [5, 25],
  // Swap foreground and background colors
  inverse: [7, 27], // Alias: swapcolors, swapColors
  hidden: [8, 28], // Alias: conceal
  strikethrough: [9, 29], // Alias: strikeThrough, crossedout, crossedOut
  doubleunderline: [21, 24], // Alias: doubleUnderline
  black: [30, defaultFG],
  red: [31, defaultFG],
  green: [32, defaultFG],
  yellow: [33, defaultFG],
  blue: [34, defaultFG],
  magenta: [35, defaultFG],
  cyan: [36, defaultFG],
  white: [37, defaultFG],
  bgBlack: [40, defaultBG],
  bgRed: [41, defaultBG],
  bgGreen: [42, defaultBG],
  bgYellow: [43, defaultBG],
  bgBlue: [44, defaultBG],
  bgMagenta: [45, defaultBG],
  bgCyan: [46, defaultBG],
  bgWhite: [47, defaultBG],
  framed: [51, 54],
  overlined: [53, 55],
  gray: [90, defaultFG], // Alias: grey, blackBright
  redBright: [91, defaultFG],
  greenBright: [92, defaultFG],
  yellowBright: [93, defaultFG],
  blueBright: [94, defaultFG],
  magentaBright: [95, defaultFG],
  cyanBright: [96, defaultFG],
  whiteBright: [97, defaultFG],
  bgGray: [100, defaultBG], // Alias: bgGrey, bgBlackBright
  bgRedBright: [101, defaultBG],
  bgGreenBright: [102, defaultBG],
  bgYellowBright: [103, defaultBG],
  bgBlueBright: [104, defaultBG],
  bgMagentaBright: [105, defaultBG],
  bgCyanBright: [106, defaultBG],
  bgWhiteBright: [107, defaultBG],
};

function defineColorAlias(target, alias) {
  Object.defineProperty(inspect.colors, alias, {
    __proto__: null,
    get() {
      return this[target];
    },
    set(value) {
      this[target] = value;
    },
    configurable: true,
    enumerable: false,
  });
}

defineColorAlias('gray', 'grey');
defineColorAlias('gray', 'blackBright');
defineColorAlias('bgGray', 'bgGrey');
defineColorAlias('bgGray', 'bgBlackBright');
defineColorAlias('dim', 'faint');
defineColorAlias('strikethrough', 'crossedout');
defineColorAlias('strikethrough', 'strikeThrough');
defineColorAlias('strikethrough', 'crossedOut');
defineColorAlias('hidden', 'conceal');
defineColorAlias('inverse', 'swapColors');
defineColorAlias('inverse', 'swapcolors');
defineColorAlias('doubleunderline', 'doubleUnderline');
inspect.styles = Object.assign({ __proto__: null }, {
  special: 'cyan', number: 'yellow', bigint: 'yellow', boolean: 'yellow', undefined: 'grey', null: 'bold',
  string: 'green', symbol: 'green', date: 'magenta', regexp: 'red', module: 'underline',
});
inspect.defaultOptions = {
  showHidden: false, depth: 2, colors: false, customInspect: true, showProxy: false, maxArrayLength: 100,
  maxStringLength: 10000, breakLength: 128, compact: 3, sorted: false, getters: false, numericSeparator: false,
};

const ansi = new RegExp(
  '(?:\\u001B\\][\\s\\S]*?(?:\\u0007|\\u001B\\u005C|\\u009C))' +
  '|[\\u001B\\u009B][[\\]()#;?]*' +
  '(?:\\d{1,4}(?:[;:]\\d{0,4})*)?' +
  '[\\dA-PR-TZcf-nq-uy=><~]', 'g',
);
function stripVTControlCharacters(str) {
  validateString(str, 'str');
  return str.includes('\u001B') || str.includes('\u009B') ? str.replace(ansi, '') : str;
}

const hexColor = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/;
function shouldColorize(stream) {
  const env = globalThis.process?.env ?? {};
  if (env.FORCE_COLOR !== undefined) return !['0', 'false'].includes(env.FORCE_COLOR);
  return Boolean(stream?.isTTY) && !env.NO_COLOR && env.TERM !== 'dumb';
}
function styleText(format, text, options) {
  validateString(text, 'text');
  if (options !== undefined) validateObject(options, 'options');
  const validateStream = options?.validateStream ?? true;
  validateBoolean(validateStream, 'options.validateStream');
  let skip = false;
  if (validateStream) {
    const stream = options?.stream ?? globalThis.process?.stdout;
    if (typeof stream?.write !== 'function' && typeof stream?.pipe !== 'function' &&
        typeof stream?.getReader !== 'function' && typeof stream?.getWriter !== 'function') {
      throw wrongType('stream', 'an instance of ReadableStream, WritableStream, or Stream', stream);
    }
    skip = !shouldColorize(stream);
  }
  let open = '';
  let close = '';
  let body = text;
  for (const key of Array.isArray(format) ? format : [format]) {
    if (key === 'none') continue;
    let codes = inspect.colors[key];
    if (typeof key === 'string' && key[0] === '#') {
      if (!hexColor.test(key)) {
        throw coded(TypeError, 'ERR_INVALID_ARG_VALUE',
                    `The argument 'format' must be a valid hex color (#RGB or #RRGGBB). Received ${inspect(key)}`);
      }
      const hex = key.length === 4 ? [...key.slice(1)].map((c) => c + c).join('') : key.slice(1);
      codes = [`38;2;${[0, 2, 4].map((at) => parseInt(hex.slice(at, at + 2), 16)).join(';')}`, defaultFG];
    }
    if (!codes) {
      throw coded(TypeError, 'ERR_INVALID_ARG_VALUE',
                  `The argument 'format' must be one of: ${Object.getOwnPropertyNames(inspect.colors)
                    .map((name) => inspect(name)).join(', ')}. Received ${inspect(key)}`);
    }
    if (skip) continue;
    const start = `\u001B[${codes[0]}m`;
    const end = `\u001B[${codes[1]}m`;
    open += start;
    close = end + close;
    // A nested style that ends would end this one as well, so it starts again.
    // Bold and dim share a code: there the end has to stand.
    const again = codes[1] === 22 ? end + start : start;
    body = body.split(end).join(again);
  }
  return open + body + close;
}

// ---- parseArgs

function unknownOption(option, allowPositionals) {
  const hint = allowPositionals && option.startsWith('-') ?
    `. To specify a positional argument starting with a '-', place it at the end of the command after '--', as in '-- "${option}"` :
    '';
  return coded(TypeError, 'ERR_PARSE_ARGS_UNKNOWN_OPTION', `Unknown option '${option}'${hint}`);
}

function objectGetOwn(obj, prop) {
  if (Object.hasOwn(obj, prop))
    return obj[prop];
}

function optionsGetOwn(options, longOption, prop) {
  if (Object.hasOwn(options, longOption))
    return objectGetOwn(options[longOption], prop);
}

function isOptionValue(value) {
  if (value == null) return false;

  // Open Group Utility Conventions are that an option-argument
  // is the argument after the option, and may start with a dash.
  return true; // greedy!
}

function isOptionLikeValue(value) {
  if (value == null) return false;

  return value.length > 1 && value.charAt(0) === '-';
}

function isLoneShortOption(arg) {
  return arg.length === 2 &&
    arg.charAt(0) === '-' &&
    arg.charAt(1) !== '-';
}

function isLoneLongOption(arg) {
  return arg.length > 2 &&
    arg.startsWith('--') &&
    !arg.includes('=', 3);
}

function isLongOptionAndValue(arg) {
  return arg.length > 2 &&
    arg.startsWith('--') &&
    arg.includes('=', 3);
}

function isShortOptionGroup(arg, options) {
  if (arg.length <= 2) return false;
  if (arg.charAt(0) !== '-') return false;
  if (arg.charAt(1) === '-') return false;

  const firstShort = arg.charAt(1);
  const longOption = findLongOptionForShort(firstShort, options);
  return optionsGetOwn(options, longOption, 'type') !== 'string';
}

function isShortOptionAndValue(arg, options) {
  validateObject(options, 'options');

  if (arg.length <= 2) return false;
  if (arg.charAt(0) !== '-') return false;
  if (arg.charAt(1) === '-') return false;

  const shortOption = arg.charAt(1);
  const longOption = findLongOptionForShort(shortOption, options);
  return optionsGetOwn(options, longOption, 'type') === 'string';
}

function findLongOptionForShort(shortOption, options) {
  validateObject(options, 'options');
  const longOptionEntry = Object.entries(options).find(({ 1: optionConfig }) => objectGetOwn(optionConfig, 'short') === shortOption,);
  return longOptionEntry?.[0] ?? shortOption;
}

function useDefaultValueOption(longOption, optionConfig, values) {
  return objectGetOwn(optionConfig, 'default') !== undefined &&
    values[longOption] === undefined;
}

function checkOptionLikeValue(token) {
  if (!token.inlineValue && isOptionLikeValue(token.value)) {
    // Only show short example if user used short option.
    const example = token.rawName.startsWith('--') ?
      `'${token.rawName}=-XYZ'` :
      `'--${token.name}=-XYZ' or '${token.rawName}-XYZ'`;
    const errorMessage = `Option '${token.rawName}' argument is ambiguous.
Did you forget to specify the option argument for '${token.rawName}'?
To specify an option argument starting with a dash use ${example}.`;
    throw coded(TypeError, "ERR_PARSE_ARGS_INVALID_OPTION_VALUE", errorMessage);
  }
}

function checkOptionUsage(config, token) {
  let tokenName = token.name;
  if (!Object.hasOwn(config.options, tokenName)) {
    // Check for negated boolean option.
    if (config.allowNegative && tokenName.startsWith('no-')) {
      tokenName = tokenName.slice(3);
      if (!Object.hasOwn(config.options, tokenName) || optionsGetOwn(config.options, tokenName, 'type') !== 'boolean') {
        throw unknownOption(token.rawName, config.allowPositionals);
      }
    } else {
      throw unknownOption(token.rawName, config.allowPositionals);
    }
  }

  const short = optionsGetOwn(config.options, tokenName, 'short');
  const shortAndLong = `${short ? `-${short}, ` : ''}--${tokenName}`;
  const type = optionsGetOwn(config.options, tokenName, 'type');
  if (type === 'string' && typeof token.value !== 'string') {
    throw coded(TypeError, "ERR_PARSE_ARGS_INVALID_OPTION_VALUE", `Option '${shortAndLong} <value>' argument missing`);
  }
  // (Idiomatic test for undefined||null, expecting undefined.)
  if (type === 'boolean' && token.value != null) {
    throw coded(TypeError, "ERR_PARSE_ARGS_INVALID_OPTION_VALUE", `Option '${shortAndLong}' does not take an argument`);
  }
}


function storeOption(token, options, values, allowNegative) {
  let longOption = token.name;
  let optionValue = token.value;
  if (longOption === '__proto__') {
    return; // No. Just no.
  }

  if (allowNegative && longOption.startsWith('no-') && optionValue === undefined) {
    // Boolean option negation: --no-foo
    longOption = longOption.slice(3);
    token.name = longOption;
    optionValue = false;
  }

  // We store based on the option value rather than option type,
  // preserving the users intent for author to deal with.
  const newValue = optionValue ?? true;
  if (optionsGetOwn(options, longOption, 'multiple')) {
    // Always store value in array, including for boolean.
    // values[longOption] starts out not present,
    // first value is added as new array [newValue],
    // subsequent values are pushed to existing array.
    // (note: values has null prototype, so simpler usage)
    if (values[longOption]) {
      values[longOption].push(newValue);
    } else {
      values[longOption] = [newValue];
    }
  } else {
    values[longOption] = newValue;
  }
}

function storeDefaultOption(longOption, optionValue, values) {
  if (longOption === '__proto__') {
    return; // No. Just no.
  }

  values[longOption] = optionValue;
}

function argsToTokens(args, options) {
  const tokens = [];
  let index = -1;
  let groupCount = 0;

  const remainingArgs = args.slice();
  while (remainingArgs.length > 0) {
    const arg = remainingArgs.shift();
    const nextArg = remainingArgs[0];
    if (groupCount > 0)
      groupCount--;
    else
      index++;

    // Check if `arg` is an options terminator.
    // Guideline 10 in https://pubs.opengroup.org/onlinepubs/9699919799/basedefs/V1_chap12.html
    if (arg === '--') {
      // Everything after a bare '--' is considered a positional argument.
      tokens.push({ kind: 'option-terminator', index });
      tokens.push(...remainingArgs.map((arg) => {
          return { kind: 'positional', index: ++index, value: arg };
        }),);
      break; // Finished processing args, leave while loop.
    }

    if (isLoneShortOption(arg)) {
      // e.g. '-f'
      const shortOption = arg.charAt(1);
      const longOption = findLongOptionForShort(shortOption, options);
      let value;
      let inlineValue;
      if (optionsGetOwn(options, longOption, 'type') === 'string' &&
          isOptionValue(nextArg)) {
        // e.g. '-f', 'bar'
        value = remainingArgs.shift();
        inlineValue = false;
      }
      tokens.push({ kind: 'option', name: longOption, rawName: arg,
          index, value, inlineValue });
      if (value != null) ++index;
      continue;
    }

    if (isShortOptionGroup(arg, options)) {
      // Expand -fXzy to -f -X -z -y
      const expanded = [];
      for (let index = 1; index < arg.length; index++) {
        const shortOption = arg.charAt(index);
        const longOption = findLongOptionForShort(shortOption, options);
        if (optionsGetOwn(options, longOption, 'type') !== 'string' ||
          index === arg.length - 1) {
          // Boolean option, or last short in group. Well formed.
          expanded.push(`-${shortOption}`);
        } else {
          // String option in middle. Yuck.
          // Expand -abfFILE to -a -b -fFILE
          expanded.push(`-${arg.slice(index)}`);
          break; // finished short group
        }
      }
      remainingArgs.unshift(...expanded);
      groupCount = expanded.length;
      continue;
    }

    if (isShortOptionAndValue(arg, options)) {
      // e.g. -fFILE
      const shortOption = arg.charAt(1);
      const longOption = findLongOptionForShort(shortOption, options);
      const value = arg.slice(2);
      tokens.push({ kind: 'option', name: longOption, rawName: `-${shortOption}`,
          index, value, inlineValue: true });
      continue;
    }

    if (isLoneLongOption(arg)) {
      // e.g. '--foo'
      const longOption = arg.slice(2);
      let value;
      let inlineValue;
      if (optionsGetOwn(options, longOption, 'type') === 'string' &&
          isOptionValue(nextArg)) {
        // e.g. '--foo', 'bar'
        value = remainingArgs.shift();
        inlineValue = false;
      }
      tokens.push({ kind: 'option', name: longOption, rawName: arg,
          index, value, inlineValue });
      if (value != null) ++index;
      continue;
    }

    if (isLongOptionAndValue(arg)) {
      // e.g. --foo=bar
      const equalIndex = arg.indexOf('=');
      const longOption = arg.slice(2, equalIndex);
      const value = arg.slice(equalIndex + 1);
      tokens.push({ kind: 'option', name: longOption, rawName: `--${longOption}`,
          index, value, inlineValue: true });
      continue;
    }

    tokens.push({ kind: 'positional', index, value: arg });
  }
  return tokens;
}

const parseArgs = (config = {}) => {
  const args = objectGetOwn(config, 'args') ?? (globalThis.process?.argv ?? []).slice(2);
  const strict = objectGetOwn(config, 'strict') ?? true;
  const allowPositionals = objectGetOwn(config, 'allowPositionals') ?? !strict;
  const returnTokens = objectGetOwn(config, 'tokens') ?? false;
  const allowNegative = objectGetOwn(config, 'allowNegative') ?? false;
  const options = objectGetOwn(config, 'options') ?? { __proto__: null };
  // Bundle these up for passing to strict-mode checks.
  const parseConfig = { args, strict, options, allowPositionals, allowNegative };

  // Validate input configuration.
  validateArray(args, 'args');
  validateBoolean(strict, 'strict');
  validateBoolean(allowPositionals, 'allowPositionals');
  validateBoolean(returnTokens, 'tokens');
  validateBoolean(allowNegative, 'allowNegative');
  validateObject(options, 'options');
  Object.entries(options).forEach(({ 0: longOption, 1: optionConfig }) => {
      validateObject(optionConfig, `options.${longOption}`);

      // type is required
      const optionType = objectGetOwn(optionConfig, 'type');
      validateUnion(optionType, `options.${longOption}.type`, ['string', 'boolean']);

      if (Object.hasOwn(optionConfig, 'short')) {
        const shortOption = optionConfig.short;
        validateString(shortOption, `options.${longOption}.short`);
        if (shortOption.length !== 1) {
          throw coded(TypeError, "ERR_INVALID_ARG_VALUE", `The property \'options.${longOption}.short\' must be a single character. Received ${inspect(shortOption)}`);
        }
      }

      const multipleOption = objectGetOwn(optionConfig, 'multiple');
      if (Object.hasOwn(optionConfig, 'multiple')) {
        validateBoolean(multipleOption, `options.${longOption}.multiple`);
      }

      const defaultValue = objectGetOwn(optionConfig, 'default');
      if (defaultValue !== undefined) {
        let validator;
        switch (optionType) {
          case 'string':
            validator = multipleOption ? validateStringArray : validateString;
            break;

          case 'boolean':
            validator = multipleOption ? validateBooleanArray : validateBoolean;
            break;
        }
        validator(defaultValue, `options.${longOption}.default`);
      }
    },);

  // Phase 1: identify tokens
  const tokens = argsToTokens(args, options);

  // Phase 2: process tokens into parsed option values and positionals
  const result = {
    values: { __proto__: null },
    positionals: [],
  };
  if (returnTokens) {
    result.tokens = tokens;
  }
  tokens.forEach((token) => {
    if (token.kind === 'option') {
      if (strict) {
        checkOptionUsage(parseConfig, token);
        checkOptionLikeValue(token);
      }
      storeOption(token, options, result.values, parseConfig.allowNegative);
    } else if (token.kind === 'positional') {
      if (!allowPositionals) {
        throw coded(TypeError, "ERR_PARSE_ARGS_UNEXPECTED_POSITIONAL", `Unexpected argument '${token.value}'. This command does not take positional arguments`);
      }
      result.positionals.push(token.value);
    }
  });

  // Phase 3: fill in default values for missing args
  Object.entries(options).forEach(({ 0: longOption,
                                                   1: optionConfig }) => {
    const mustSetDefault = useDefaultValueOption(longOption,
                                                 optionConfig,
                                                 result.values);
    if (mustSetDefault) {
      storeDefaultOption(longOption,
                         objectGetOwn(optionConfig, 'default'),
                         result.values);
    }
  });


  return result;
};

// ---- debuglog

let enabledSets;
function debuglog(set, callback) {
  set = String(set).toUpperCase();
  const isEnabled = () => {
    if (enabledSets === undefined) {
      const wanted = globalThis.process?.env?.NODE_DEBUG;
      enabledSets = wanted ?
        new RegExp(`^(?:${wanted.replace(/[|\\{}()[\]^$+?.]/g, '\\$&').replaceAll('*', '.*').replaceAll(',', '|')})$`, 'i') :
        null;
    }
    return enabledSets !== null && enabledSets.test(set);
  };
  let told = false;
  const debug = (...args) => {
    if (typeof callback === 'function' && !told) {
      told = true;
      callback(debug);
    }
    if (isEnabled()) process.stderr.write(`${set} ${process.pid}: ${util.format(...args)}\n`);
  };
  Object.defineProperty(debug, 'enabled', { get: isEnabled, configurable: true, enumerable: true });
  return debug;
}

// ---- the rest

function deprecate(fn, message, code) {
  validateFunction(fn, 'fn');
  let warned = false;
  function deprecated(...args) {
    if (!warned) {
      warned = true;
      process.emitWarning(message, 'DeprecationWarning', code, deprecated);
    }
    return new.target ? Reflect.construct(fn, args, new.target) : Reflect.apply(fn, this, args);
  }
  Object.setPrototypeOf(deprecated, fn);
  if (fn.prototype) deprecated.prototype = fn.prototype;
  return deprecated;
}

const custom = Symbol.for('nodejs.util.promisify.custom');
const copyShape = (to, from) => {
  Object.setPrototypeOf(to, Object.getPrototypeOf(from));
  return Object.defineProperties(to, Object.getOwnPropertyDescriptors(from));
};

function promisify(original) {
  validateFunction(original, 'original');
  // Node keeps these two on the timers themselves.
  if (original === globalThis.setTimeout) return timers().setTimeout;
  if (original === globalThis.setImmediate) return timers().setImmediate;
  // `__promisify__` is the older spelling some libraries still set.
  const own = original[custom] ?? original.__promisify__;
  if (own) {
    validateFunction(own, 'util.promisify.custom');
    return Object.defineProperty(own, custom, { value: own, configurable: true });
  }
  function promisified(...args) {
    return new Promise((resolve, reject) => {
      const returned = Reflect.apply(original, this, [...args, (error, value) => (error ? reject(error) : resolve(value))]);
      // A function that answers a promise as well may only ever fail through it.
      if (types.isPromise(returned)) returned.catch(reject);
    });
  }
  Object.defineProperty(promisified, custom, { value: promisified, configurable: true });
  return copyShape(promisified, original);
}
promisify.custom = custom;

function callbackify(original) {
  validateFunction(original, 'original');
  function callbackified(...args) {
    const callback = args.pop();
    validateFunction(callback, 'last argument');
    const settle = (...result) => queueMicrotask(() => Reflect.apply(callback, this, result));
    Reflect.apply(original, this, args).then((value) => settle(null, value), (reason) => {
      if (reason) return settle(reason);
      const error = coded(Error, 'ERR_FALSY_VALUE_REJECTION', 'Promise was rejected with falsy value');
      error.reason = reason;
      settle(error);
    });
  }
  const shape = Object.getOwnPropertyDescriptors(original);
  if (typeof shape.length?.value === 'number') shape.length.value++;
  if (typeof shape.name?.value === 'string') shape.name.value += 'Callbackified';
  return Object.defineProperties(callbackified, shape);
}

function inherits(ctor, superCtor) {
  if (ctor == null) throw wrongType('ctor', 'of type function', ctor);
  if (superCtor == null) throw wrongType('superCtor', 'of type function', superCtor);
  if (superCtor.prototype === undefined) throw wrongType('superCtor.prototype', 'of type object', superCtor.prototype);
  Object.defineProperty(ctor, 'super_', { value: superCtor, writable: true, configurable: true });
  Object.setPrototypeOf(ctor.prototype, superCtor.prototype);
}

function parseEnv(content) {
  validateString(content, 'content');
  const parsed = {};
  const line = /^[ \t]*(?:export[ \t]+)?([^\s=#]+)[ \t]*=[ \t]*(?:"([^"]*)"|'([^']*)'|`([^`]*)`|([^\n#]*))?[^\n]*$/gm;
  for (const [, name, double, single, tick, bare] of content.replace(/\r\n?/g, '\n').matchAll(line)) {
    parsed[name] = double !== undefined ? double.replaceAll('\\n', '\n') : single ?? tick ?? (bare ?? '').trim();
  }
  return parsed;
}

function getCallSites(count = 10, options) {
  if (typeof count === 'object') count = 10;
  if (typeof count !== 'number') throw wrongType('frameCount', 'of type number', count);
  if (count < 1 || count > 200) {
    throw coded(RangeError, 'ERR_OUT_OF_RANGE', `The value of "frameCount" is out of range. It must be >= 1 && <= 200. Received ${count}`);
  }
  const { prepareStackTrace, stackTraceLimit } = Error;
  try {
    Error.stackTraceLimit = count + 1;
    Error.prepareStackTrace = (_, sites) => sites;
    const holder = {};
    Error.captureStackTrace(holder, getCallSites);
    return holder.stack.slice(0, count).map((site) => ({
      functionName: site.getFunctionName() ?? '',
      scriptId: '0',
      scriptName: site.getFileName() ?? '',
      lineNumber: site.getLineNumber(),
      columnNumber: site.getColumnNumber(),
      column: site.getColumnNumber(),
    }));
  } finally {
    Error.prepareStackTrace = prepareStackTrace;
    Error.stackTraceLimit = stackTraceLimit;
  }
}

async function aborted(signal, resource) {
  if (signal === null || typeof signal !== 'object' || !('aborted' in signal)) {
    throw wrongType('signal', 'an instance of AbortSignal', signal);
  }
  validateObject(resource, 'resource');
  if (signal.aborted) return;
  await new Promise((resolve) => signal.addEventListener('abort', () => resolve(), { once: true }));
}

types.isExternal = () => false;
types.isCryptoKey = (value) => typeof CryptoKey === 'function' && value instanceof CryptoKey;

return Object.assign(util, {
  aborted,
  callbackify,
  debug: debuglog,
  debuglog,
  deprecate,
  getCallSites,
  getSystemErrorMap: () => new Map(errorNames),
  getSystemErrorMessage(number) {
    return new Map(errorNames).get(systemError(number))?.[1];
  },
  getSystemErrorName(number) {
    return new Map(errorNames).get(systemError(number))?.[0] ?? `Unknown system error ${number}`;
  },
  inherits,
  isArray: Array.isArray,
  parseArgs,
  parseEnv,
  promisify,
  stripVTControlCharacters,
  styleText,
  toUSVString: (value) => String(value).toWellFormed(),
});

function systemError(number) {
  if (typeof number !== 'number') throw wrongType('err', 'of type number', number);
  if (number >= 0 || !Number.isSafeInteger(number)) {
    throw coded(RangeError, 'ERR_OUT_OF_RANGE', `The value of "err" is out of range. It must be a negative integer. Received ${number}`);
  }
  return number;
}
}
