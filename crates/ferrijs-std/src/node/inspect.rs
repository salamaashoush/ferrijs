//! `util.inspect` / `util.format`: the one value renderer this runtime has.
//!
//! Node renders values the same way in three places — `console.log`,
//! `util.inspect` and `util.format`'s `%o` / `%O` / `%j` specifiers — so
//! there is one implementation, used by the runtime's `console`
//! global and by the `util` module next door. This is the way in to it, and
//! what `format` adds; `render` draws the objects.

use std::borrow::Cow;
use std::fmt::Write as _;

use rquickjs::atom::PredefinedAtom;
use rquickjs::{Ctx, Function, Object, Type, Value, qjs};

use super::render::{Options, Printer, number_text, text_of, with_text};

/// How many columns of a terminal a text takes, without its escape codes.
#[must_use]
pub fn width(text: &str) -> usize {
  super::render::width(text)
}

/// Strip ANSI escape sequences from a string.
///
/// Every string that comes from JS is run through this as it is written, so
/// page content cannot smuggle terminal control codes into the output while
/// the renderer's own styling survives.
#[must_use]
pub fn strip_ansi(input: &str) -> Cow<'_, str> {
  // Almost nothing a script logs contains an escape, and the walk below
  // allocated a `String` and copied it a character at a time regardless.
  // `memchr` over the bytes settles the common case without touching
  // the heap; an escape can only start at an ASCII byte, so scanning
  // bytes cannot split a multi-byte character.
  if !input.as_bytes().contains(&0x1b) {
    return Cow::Borrowed(input);
  }
  let mut out = String::with_capacity(input.len());
  let mut chars = input.chars().peekable();
  while let Some(c) = chars.next() {
    if c == '\x1b' && chars.peek() == Some(&'[') {
      chars.next();
      for nc in chars.by_ref() {
        if ('@'..='~').contains(&nc) {
          break;
        }
      }
    } else {
      out.push(c);
    }
  }
  Cow::Owned(out)
}

/// Nesting depth at which containers render as `[Array]` / `[Object]`, matching
/// `util.inspect`'s `depth: 2` default.
pub const MAX_DEPTH: usize = 2;

/// Renders JS values the way `util.inspect` does, with or without colour.
#[derive(Clone, Copy)]
pub struct Inspector {
  /// Whether rendered values carry SGR colour codes.
  pub styled: bool,
  max_depth: usize,
  /// Whether a string rendered at the top level prints bare. `console.log`
  /// prints its string arguments raw; `util.inspect` (so `dir`, `%o`, `%O`,
  /// table cells) quotes them.
  bare_top_string: bool,
  /// Whether escape sequences in a script's own text are dropped.
  sanitize: bool,
}

impl Inspector {
  /// One for output that reaches a terminal: every string that comes from JS
  /// loses its escape sequences, so page content cannot smuggle control codes
  /// into it while the renderer's own styling survives.
  #[must_use]
  pub fn new(styled: bool) -> Self {
    Self {
      styled,
      max_depth: MAX_DEPTH,
      bare_top_string: true,
      sanitize: true,
    }
  }

  /// One whose result goes back to the script, text and all.
  #[must_use]
  pub fn verbatim(styled: bool) -> Self {
    Self {
      sanitize: false,
      ..Self::new(styled)
    }
  }

  #[must_use]
  pub fn with_depth(self, max_depth: usize) -> Self {
    Self { max_depth, ..self }
  }

  /// Quote strings even at the top level, the way `util.inspect` does.
  #[must_use]
  pub fn quoted(self) -> Self {
    Self {
      bare_top_string: false,
      ..self
    }
  }

  fn options<'js>(self) -> Options<'js> {
    Options {
      depth: self.max_depth,
      colors: self.styled,
      sanitize: self.sanitize,
      ..Options::default()
    }
  }

  fn bare(self, out: &mut String, text: &str) {
    if self.sanitize {
      out.push_str(&strip_ansi(text));
    } else {
      out.push_str(text);
    }
  }

  /// Node's `util.format` core: when the first argument is a string,
  /// `%s` / `%d` / `%i` / `%f` / `%j` / `%o` / `%O` / `%c` / `%%`
  /// consume the following arguments; leftovers are appended
  /// space-separated. Returns how many arguments were consumed
  /// (including the format string itself).
  fn printf(self, out: &mut String, fmt: &str, args: &[Value<'_>]) -> rquickjs::Result<usize> {
    let mut consumed = 0usize;
    let mut chars = fmt.chars().peekable();
    let mut literal = String::new();
    while let Some(c) = chars.next() {
      let spec = chars.peek().copied().filter(|_| c == '%');
      if spec == Some('%') {
        chars.next();
        literal.push('%');
        continue;
      }
      let known = spec.filter(|spec| matches!(spec, 's' | 'd' | 'i' | 'f' | 'j' | 'o' | 'O' | 'c'));
      // More specifiers than arguments: Node leaves them literal.
      let (Some(spec), Some(arg)) = (known, args.get(consumed)) else {
        literal.push(c);
        continue;
      };
      chars.next();
      consumed += 1;
      self.bare(out, &std::mem::take(&mut literal));
      match spec {
        's' => self.as_string(out, arg)?,
        'd' | 'i' | 'f' => out.push_str(&coerce_number(arg, spec)?),
        'j' => self.bare(out, &as_json(arg)?),
        'o' => {
          let options = Options {
            show_hidden: true,
            show_proxy: true,
            depth: 4,
            ..self.options()
          };
          out.push_str(&Printer::new(arg.ctx(), options).print(arg, 0)?);
        },
        'O' => self.quoted().value(out, arg, 0)?,
        // %c consumes a CSS argument and renders nothing in a terminal;
        // the guard above filters everything else out.
        _ => {},
      }
    }
    self.bare(out, &literal);
    Ok(consumed + 1)
  }

  /// `%s`: as `String` makes it, but for an object that has no say in that.
  fn as_string(self, out: &mut String, arg: &Value<'_>) -> rquickjs::Result<()> {
    match arg.as_object() {
      Some(object) if !object.is_function() && has_builtin_to_string(object)? => {
        let options = Options {
          colors: false,
          depth: 0,
          ..self.options()
        };
        out.push_str(&Printer::new(arg.ctx(), options).print(arg, 0)?);
      },
      _ if arg.is_number() => out.push_str(&number_text(arg)?),
      _ if arg.type_of() == Type::BigInt => {
        out.push_str(&text_of(arg)?);
        out.push('n');
      },
      _ => {
        // `String(symbol)` names it, where converting it to one throws.
        let string: Function<'_> = arg.ctx().globals().get("String")?;
        let text: Value<'_> = string.call((arg.clone(),))?;
        self.bare(out, &text_of(&text)?);
      },
    }
    Ok(())
  }

  /// [`args`](Self::args) for the raw `argv[0..argc]` of a native function.
  ///
  /// # Safety
  ///
  /// When `argc > 0`, `argv` must point to `argc` live `JSValue`s belonging to `ctx`.
  #[allow(unsafe_code)]
  pub unsafe fn args_raw(
    self,
    ctx: &Ctx<'_>,
    out: &mut String,
    argv: *const qjs::JSValue,
    argc: usize,
  ) -> rquickjs::Result<()> {
    if argc == 0 || argv.is_null() {
      return Ok(());
    }
    // SAFETY: the caller's promise; each value gets a reference of its own.
    let value = |index: usize| unsafe {
      let raw = *argv.add(index);
      Value::from_raw(ctx.clone(), qjs::JS_DupValue(ctx.as_raw().as_ptr(), raw))
    };
    let first = value(0);
    if argc > 1 && first.is_string() && with_text(&first, |text| text.contains(&b'%'))? {
      let args: Vec<Value<'_>> = (0..argc).map(value).collect();
      return self.args(out, &args);
    }
    self.value(out, &first, 0)?;
    for index in 1..argc {
      out.push(' ');
      // SAFETY: as above. Neither kind holds a reference, so there is none to
      // take for the most common arguments after a label.
      let raw = unsafe { *argv.add(index) };
      match unsafe { qjs::JS_VALUE_GET_NORM_TAG(raw) } {
        qjs::JS_TAG_INT if !self.styled => {
          let _ = write!(out, "{}", unsafe { qjs::JS_VALUE_GET_INT(raw) });
        },
        qjs::JS_TAG_BOOL if !self.styled => {
          out.push_str(if unsafe { qjs::JS_VALUE_GET_BOOL(raw) } {
            "true"
          } else {
            "false"
          });
        },
        _ => self.value(out, &value(index), 0)?,
      }
    }
    Ok(())
  }

  /// Render a whole `console.*` argument list: a leading format string
  /// consumes what it needs, the rest is appended space-separated.
  pub fn args(self, out: &mut String, args: &[Value<'_>]) -> rquickjs::Result<()> {
    let mut start = 0usize;
    if let [first, rest @ ..] = args
      && !rest.is_empty()
      && first.is_string()
    {
      let format = text_of(first)?;
      if format.contains('%') {
        start = self.printf(out, &format, rest)?;
      } else {
        self.bare(out, &format);
        start = 1;
      }
    }
    for (index, value) in args.iter().enumerate().skip(start) {
      if index > 0 {
        out.push(' ');
      }
      self.value(out, value, 0)?;
    }
    Ok(())
  }

  /// Render one value: a string bare unless [`quoted`](Self::quoted),
  /// anything else as `util.inspect` does.
  pub fn value(self, out: &mut String, value: &Value<'_>, depth: usize) -> rquickjs::Result<()> {
    match value.type_of() {
      Type::String if self.bare_top_string && depth == 0 => {
        return with_text(value, |text| self.bare(out, &String::from_utf8_lossy(text)));
      },
      Type::Int if !self.styled => {
        let _ = write!(out, "{}", value.as_int().unwrap_or_default());
        return Ok(());
      },
      Type::Bool if !self.styled => {
        out.push_str(if value.as_bool() == Some(true) { "true" } else { "false" });
        return Ok(());
      },
      _ => {},
    }
    out.push_str(&Printer::new(value.ctx(), self.options()).print(value, depth)?);
    Ok(())
  }
}

/// `%j`: a circular structure makes `JSON.stringify` throw, for which Node
/// prints `[Circular]` rather than letting the console call fail.
fn as_json(arg: &Value<'_>) -> rquickjs::Result<String> {
  match arg.ctx().json_stringify(arg.clone()) {
    Ok(Some(text)) => text.to_string(),
    Ok(None) => Ok("undefined".to_owned()),
    Err(error) => {
      let caught = arg.ctx().catch();
      let circular = caught
        .as_object()
        .and_then(|error| error.get::<_, String>("message").ok())
        .is_some_and(|message| message.contains("circular"));
      if circular {
        return Ok("[Circular]".to_owned());
      }
      if error.is_exception() {
        return Err(arg.ctx().throw(caught));
      }
      Err(error)
    },
  }
}

/// Whether `String(object)` would only say what kind of thing it is, so that
/// inspecting it says more.
fn has_builtin_to_string(object: &Object<'_>) -> rquickjs::Result<bool> {
  const BUILTIN: &[&str] = &[
    "Object",
    "Array",
    "Function",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "Promise",
    "ArrayBuffer",
    "DataView",
    "RegExp",
    "Date",
    "Error",
    "TypeError",
    "RangeError",
    "SyntaxError",
    "ReferenceError",
    "EvalError",
    "URIError",
    "AggregateError",
    "Number",
    "String",
    "Boolean",
    "Symbol",
    "BigInt",
  ];
  let to_string: Value<'_> = object.get(PredefinedAtom::ToString)?;
  let to_primitive: Value<'_> = object.get(PredefinedAtom::SymbolToPrimitive)?;
  if !to_string.is_function() && !to_primitive.is_function() {
    return Ok(true);
  }
  let object_class: Object<'_> = object.ctx().globals().get("Object")?;
  let has_own: Function<'_> = object_class.get("hasOwn")?;
  let mut holder = Some(object.clone());
  while let Some(current) = holder {
    let primitive = rquickjs::Symbol::to_primitive(object.ctx().clone());
    if has_own.call((current.clone(), "toString"))? || has_own.call((current.clone(), primitive))? {
      if current == *object {
        return Ok(false);
      }
      let constructor = super::async_context::constructor_of(&current)?.into_object();
      let name = constructor.map(|constructor| constructor.get::<_, String>(PredefinedAtom::Name));
      return Ok(matches!(name, Some(Ok(name)) if BUILTIN.contains(&name.as_str())));
    }
    holder = current.get_prototype();
  }
  Ok(true)
}

/// Coerce a `%d` / `%i` / `%f` argument the way Node does: `%d` through
/// `Number`, `%i` through `parseInt`, `%f` through `parseFloat` — so a numeric
/// string converts and `'42px'` yields 42 under `%i`. `BigInt` keeps its `n`
/// suffix and Symbol is `NaN`, neither of which the global functions accept.
fn coerce_number(arg: &Value<'_>, spec: char) -> rquickjs::Result<String> {
  match arg.type_of() {
    Type::BigInt if spec != 'f' => return Ok(text_of(arg)? + "n"),
    Type::Symbol => return Ok("NaN".to_string()),
    _ => {},
  }
  let global = match spec {
    'i' => "parseInt",
    'f' => "parseFloat",
    _ => "Number",
  };
  let convert: Function<'_> = arg.ctx().globals().get(global)?;
  let converted: Value<'_> = convert.call((arg.clone(),))?;
  number_text(&converted)
}
