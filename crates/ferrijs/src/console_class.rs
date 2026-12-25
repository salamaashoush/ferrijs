//! `console.Console`: a console over streams of the script's own.
//!
//! Each has a console of ours that collects what it would write, and passes that on to
//! the streams as soon as the call is done.

use std::sync::{Arc, Mutex, PoisonError};

use ferrijs_std::node::{check, throw_error};
use ferrijs_std::utils::instance::instance;
use ferrijs_std::utils::native::{Call, Native, accessor, apply, caught, class, native};
use rquickjs::class::Trace;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, JsLifetime, Object, Result, Symbol, Value};

use crate::console::{ConsoleCapture, ConsoleSink};
use crate::console_fmt::{ConsoleSlot, console_over, emit};
use crate::result::{ConsoleEntry, ConsoleLevel};

const METHODS: &[&str] = &[
  "log",
  "info",
  "debug",
  "warn",
  "error",
  "dir",
  "time",
  "timeEnd",
  "timeLog",
  "trace",
  "assert",
  "clear",
  "count",
  "countReset",
  "group",
  "groupEnd",
  "table",
  "dirxml",
  "groupCollapsed",
];

const MOST_INDENTATION: f64 = 1000.0;

/// What a console wrote, until its streams have it.
#[derive(Debug, Default)]
struct Lines {
  waiting: Mutex<Vec<(bool, String)>>,
  /// Whether what goes to each stream is in colour, and whether the first can be cleared.
  is_styled: [bool; 2],
  can_clear: bool,
}

fn is_error(level: ConsoleLevel) -> bool {
  matches!(level, ConsoleLevel::Warn | ConsoleLevel::Error | ConsoleLevel::Trace)
}

impl Lines {
  fn add(&self, to_error: bool, text: String) {
    let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
    waiting.push((to_error, text));
  }

  fn take(&self) -> Vec<(bool, String)> {
    std::mem::take(&mut *self.waiting.lock().unwrap_or_else(PoisonError::into_inner))
  }
}

impl ConsoleSink for Lines {
  fn emit(&self, entry: &ConsoleEntry) {
    self.add(is_error(entry.level), format!("{}\n", entry.message));
  }

  fn styled_for(&self, level: ConsoleLevel) -> bool {
    self.is_styled[usize::from(is_error(level))]
  }

  fn clear(&self) {
    if self.can_clear {
      self.add(false, "\x1b[1;1H\x1b[0J".to_owned());
    }
  }
}

/// What makes an object a console, and what it has if a script made it.
#[derive(Trace)]
#[rquickjs::class]
struct Own<'js> {
  #[qjs(skip_trace)]
  lines: Arc<Lines>,
  made: Option<Made<'js>>,
}

/// What the script made.
#[derive(Clone, Trace)]
struct Made<'js> {
  /// Its methods write to `lines`, through `slot`.
  console: Object<'js>,
  #[qjs(skip_trace)]
  slot: Arc<ConsoleSlot>,
  /// `util.inspect`'s options for what goes to each stream.
  options: (Object<'js>, Object<'js>),
}

// SAFETY: every value in it belongs to the context of the class it is in; `Changed` only
// renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Own<'js> {
  type Changed<'to> = Own<'to>;
}

fn mark<'js>(ctx: &Ctx<'js>) -> Result<Symbol<'js>> {
  Symbol::new_global(ctx.clone(), "ferrijs.console")
}

fn put<'js>(object: &Object<'js>, own: Own<'js>) -> Result<()> {
  let ctx = object.ctx();
  object.prop(mark(ctx)?, Property::from(Class::instance(ctx.clone(), own)?))
}

fn method<'js>(object: &Object<'js>, name: &str) -> Result<Option<Value<'js>>> {
  Ok(Some(object.get::<_, Value<'js>>(name)?).filter(Value::is_function))
}

fn is_true(value: &Value<'_>) -> Result<bool> {
  Ok(value.get::<rquickjs::Coerced<bool>>()?.0)
}

/// Write to a stream that may fail now or later, and in neither case let the script know
/// unless it asked for that.
fn write(stream: &Object<'_>, text: &str, ignores_errors: bool) -> Result<()> {
  let ctx = stream.ctx();
  let Some(write) = method(stream, "write")? else {
    return Ok(());
  };
  let text = rquickjs::String::from_str(ctx.clone(), text)?.into_value();
  if !ignores_errors {
    return apply(&write, stream.as_value(), &[text]).map(drop);
  }
  let deaf = native(ctx, "noop", 0, &[], |call| call.undefined())?.into_value();
  let error = rquickjs::String::from_str(ctx.clone(), "error")?.into_value();
  listen(stream, &error, &deaf)?;
  let failed = native(
    ctx,
    "",
    1,
    &[stream.clone().into_value(), error.clone(), deaf.clone()],
    |call| {
      if call.arg(0).is_object() {
        listen(&call.held_as(0)?, &call.held(1), &call.held(2))?;
      }
      call.undefined()
    },
  )?;
  let written = apply(&write, stream.as_value(), &[text, failed.into_value()]);
  if let Err(error) = written {
    caught(ctx, error)?;
  }
  if let Some(remove) = method(stream, "removeListener")? {
    apply(&remove, stream.as_value(), &[error, deaf])?;
  }
  Ok(())
}

/// Hear of the next error where nobody else does, which would end the script.
fn listen<'js>(stream: &Object<'js>, error: &Value<'js>, deaf: &Value<'js>) -> Result<()> {
  let (Some(count), Some(once)) = (method(stream, "listenerCount")?, method(stream, "once")?) else {
    return Ok(());
  };
  let heard = apply(&count, stream.as_value(), std::slice::from_ref(error))?;
  if heard.as_number() == Some(0.0) {
    apply(&once, stream.as_value(), &[error.clone(), deaf.clone()])?;
  }
  Ok(())
}

/// The level of a method that writes its arguments as one line, or begins a group so.
fn level_of(name: &str) -> Option<ConsoleLevel> {
  match name {
    "log" | "dirxml" | "group" | "groupCollapsed" => Some(ConsoleLevel::Log),
    "info" => Some(ConsoleLevel::Info),
    "debug" => Some(ConsoleLevel::Debug),
    "warn" => Some(ConsoleLevel::Warn),
    "error" => Some(ConsoleLevel::Error),
    _ => None,
  }
}

/// A method of the prototype. It holds its name.
const METHOD: Native = |call| {
  let ctx = call.ctx();
  let illegal = || rquickjs::Exception::throw_type(ctx, "Illegal invocation");
  let this = call.this();
  let this = this.as_object().ok_or_else(illegal)?;
  let own: Value<'_> = this.get(mark(ctx)?)?;
  let own = instance::<Own<'_>>(&own).ok_or_else(illegal)?;
  let lines = Arc::clone(&own.borrow().lines);
  // The realm's own console has these methods itself.
  let made = own.borrow().made.clone().ok_or_else(illegal)?;
  let name: String = call.held_as(0)?;
  let mut answer = call.undefined()?;
  if let Some(level) = level_of(&name) {
    if call.count() > 0 || !name.starts_with("group") {
      // The text as the script has it, with its own colours: this is no output of the
      // host's.
      let format: Function<'_> = ferrijs_std::node::util::util_object(ctx)?.get("formatWithOptions")?;
      let (for_out, for_error) = &made.options;
      let options = if is_error(level) { for_error } else { for_out };
      let mut args = vec![options.clone().into_value()];
      args.extend(call.args(0));
      let text: String = apply(format.as_value(), &call.undefined()?, &args)?.get()?;
      emit(&made.slot, level, text);
    }
    if name.starts_with("group") {
      apply(&made.console.get("group")?, made.console.as_value(), &[])?;
    }
  } else {
    answer = apply(&made.console.get(name)?, made.console.as_value(), &call.args(0))?;
  }
  let ignores_errors = is_true(&this.get("_ignoreErrors")?)?;
  for (to_error, text) in lines.take() {
    let stream: Value<'_> = this.get(if to_error { "_stderr" } else { "_stdout" })?;
    if let Some(stream) = stream.as_object() {
      write(stream, &text, ignores_errors)?;
    }
  }
  Ok(answer)
};

/// The stream of an option, which has to have a `write`.
fn stream<'js>(ctx: &Ctx<'js>, given: &Value<'js>, name: &str) -> Result<Object<'js>> {
  if let Some(stream) = given.as_object()
    && method(stream, "write")?.is_some()
  {
    return Ok(stream.clone());
  }
  let message = format!("Console expects a writable stream instance for {name}");
  Err(throw_error(
    ctx,
    "TypeError",
    Some("ERR_CONSOLE_WRITABLE_STREAM"),
    &message,
  ))
}

/// `util.inspect`'s options for what goes to `stream`, which say whether it is coloured.
fn inspect_options<'js>(
  stream: &Object<'js>,
  coloring: &Value<'js>,
  given: &Value<'js>,
) -> Result<(Object<'js>, bool)> {
  let ctx = stream.ctx();
  let options = Object::new(ctx.clone())?;
  let mut given = given.clone();
  if let Some(map) = given.as_object()
    && let Some(get) = method(map, "get")?
  {
    // One set of them for each stream.
    given = apply(&get, map.as_value(), &[stream.clone().into_value()])?;
  }
  if let Some(given) = given.as_object() {
    for entry in given.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      options.set(name, value)?;
    }
  }
  let colors: Value<'js> = options.get("colors")?;
  if !colors.is_undefined() && !coloring.is_undefined() {
    let message = "Option \"options.inspectOptions.color\" cannot be used in combination with option \"colorMode\"";
    return Err(throw_error(
      ctx,
      "TypeError",
      Some("ERR_INCOMPATIBLE_OPTION_PAIR"),
      message,
    ));
  }
  let is_styled = if !colors.is_undefined() {
    is_true(&colors)?
  } else if let Some(coloring) = coloring.as_bool() {
    coloring
  } else {
    is_true(&stream.get("isTTY")?)?
  };
  options.set("colors", is_styled)?;
  Ok((options, is_styled))
}

/// `new Console(options)` or `new Console(stdout, stderr, ignoreErrors)`.
fn make<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let prototype: Object<'js> = call.held_as(0)?;
  if !call.is_new()? {
    let class: rquickjs::function::Constructor<'js> = prototype.get("constructor")?;
    return class.construct((call.arg(0), call.arg(1), call.arg(2)));
  }
  let Some(made) = call.made(&prototype)? else {
    return call.undefined();
  };
  let options = call.arg(0);
  let options = match options.as_object() {
    Some(options) if method(options, "write")?.is_none() => options.clone(),
    _ => {
      let given = Object::new(ctx.clone())?;
      for (index, name) in ["stdout", "stderr", "ignoreErrors"].iter().enumerate() {
        given.set(*name, call.arg(index))?;
      }
      given
    },
  };
  let out = options.get("stdout")?;
  let mut error: Value<'js> = options.get("stderr")?;
  if error.is_undefined() {
    error = Value::clone(&out);
  }
  let (out, error) = (stream(ctx, &out, "stdout")?, stream(ctx, &error, "stderr")?);
  let coloring: Value<'js> = options.get("colorMode")?;
  let is_auto = coloring.is_undefined()
    || coloring
      .as_string()
      .is_some_and(|text| text.to_string().is_ok_and(|text| text == "auto"));
  if !is_auto && !coloring.is_bool() {
    let reason = "must be one of: 'auto', true, false";
    return Err(check::invalid_value(ctx, "TypeError", "colorMode", &coloring, reason));
  }
  let inspect: Value<'js> = options.get("inspectOptions")?;
  if !inspect.is_undefined() && (!inspect.is_object() || inspect.is_array()) {
    return Err(check::invalid_type(
      ctx,
      "options.inspectOptions",
      "of type object",
      &inspect,
    ));
  }
  let mut indentation = 2;
  let given: Value<'js> = options.get("groupIndentation")?;
  if !given.is_undefined() {
    let Some(width) = given.as_number() else {
      return Err(check::invalid_type(ctx, "groupIndentation", "of type number", &given));
    };
    let is_whole = width.fract() == 0.0;
    if !is_whole || !(0.0..=MOST_INDENTATION).contains(&width) {
      let range = if is_whole { ">= 0 && <= 1000" } else { "an integer" };
      return Err(check::out_of_range(ctx, "groupIndentation", range, &given));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    let width = width as usize;
    indentation = width;
  }
  let (for_out, styles_out) = inspect_options(&out, &coloring, &inspect)?;
  let (for_error, styles_error) = inspect_options(&error, &coloring, &inspect)?;
  let lines = Arc::new(Lines {
    waiting: Mutex::default(),
    is_styled: [styles_out, styles_error],
    can_clear: is_true(&out.get("isTTY")?)?,
  });
  let sink: Arc<dyn ConsoleSink> = Arc::clone(&lines) as _;
  let capture = ConsoleCapture::new(0, 0, 0).with_sink(sink);
  let slot = Arc::new(ConsoleSlot::new(Arc::new(capture)).indented_by(indentation));
  let console = console_over(ctx, &slot)?;
  let own = Made {
    console,
    slot,
    options: (for_out, for_error),
  };
  put(&made, Own { lines, made: Some(own) })?;
  let tag = Property::from("console").configurable();
  made.prop(rquickjs::atom::PredefinedAtom::SymbolToStringTag, tag)?;
  let ignores: Value<'js> = options.get("ignoreErrors")?;
  let ignores = ignores.is_undefined() || is_true(&ignores)?;
  let hidden = |name: &str, value: Value<'js>| made.prop(name, Property::from(value).writable().configurable());
  hidden("_stdout", out.into_value())?;
  hidden("_stderr", error.into_value())?;
  hidden("_ignoreErrors", Value::new_bool(ctx.clone(), ignores))?;
  for name in METHODS {
    // Its own, so that it can be passed on without the console it is of.
    let method: Value<'js> = made.get(*name)?;
    let bound = native(ctx, name, 0, &[method, made.clone().into_value()], |call| {
      apply(&call.held(0), &call.held(1), &call.args(0))
    })?;
    made.set(*name, bound)?;
  }
  Ok(made.into_value())
}

fn define<'js>(ctx: &Ctx<'js>) -> Result<Function<'js>> {
  let prototype = Object::new(ctx.clone())?;
  for name in METHODS {
    let held = [rquickjs::String::from_str(ctx.clone(), name)?.into_value()];
    prototype.set(*name, native(ctx, name, 0, &held, METHOD)?)?;
  }
  let made = class(ctx, "Console", 1, &prototype, &[], make)?;
  // The realm's console is one too, though this did not make it.
  let is_one = native(ctx, "[Symbol.hasInstance]", 1, &[], |call: Call<'_, '_>| {
    let is_one = match call.arg(0).as_object() {
      Some(object) => object.contains_key(mark(call.ctx())?)?,
      None => false,
    };
    call.answer(is_one)
  })?;
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  made.prop(symbols.get::<_, Value<'js>>("hasInstance")?, Property::from(is_one))?;
  Ok(made)
}

/// Let the realm's console have the class, which is made when it is first asked for.
pub(crate) fn offer(console: &Object<'_>) -> Result<()> {
  put(
    console,
    Own {
      lines: Arc::default(),
      made: None,
    },
  )?;
  let read: Native = |call| {
    let class = define(call.ctx())?.into_value();
    settle(&call, class.clone())?;
    Ok(class)
  };
  accessor(
    console,
    true,
    "Console",
    &[],
    read,
    Some(|call| {
      settle(&call, call.arg(0))?;
      call.undefined()
    }),
  )
}

/// Have the class as a plain property from now on.
fn settle<'js>(call: &Call<'_, 'js>, class: Value<'js>) -> Result<()> {
  match call.this().as_object() {
    Some(console) => console.prop("Console", Property::from(class).writable().enumerable().configurable()),
    None => Ok(()),
  }
}
