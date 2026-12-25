//! `Interface`: lines out of a stream, and questions.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, JsLifetime, Object, Promise, Result, Value};

use crate::events::event_target::follow_abort;
use crate::node::net::args::{invoke, is, made, this};
use crate::node::{check, coded};
use crate::uncaught::tick;
use crate::utils::instance::instance;
use crate::utils::native::{Call, Native, apply, caught, class, getter, methods, native};
use crate::utils::raw::{Engine, Ref};

/// Where an interface keeps its [`Reading`], under the name Node has for its decoder.
const READING: &str = "_decoder";
const CALLBACK: &str = "_questionCallback";
const PROMPT: &str = "_prompt";
const OLD_PROMPT: &str = "_oldPrompt";
const ITERATOR: &str = "_lineObjectStream";

/// The shortest time in milliseconds for a `\n` after a `\r` to be of the same line.
const LEAST_DELAY: f64 = 100.0;

/// What has come of a line that has yet to end.
#[derive(Default, Trace, JsLifetime)]
#[rquickjs::class]
struct Reading {
  /// The bytes of a character that is not all there.
  #[qjs(skip_trace)]
  carried: RefCell<Vec<u8>>,
  #[qjs(skip_trace)]
  begun: RefCell<String>,
  /// When a chunk last ended with `\r`.
  #[qjs(skip_trace)]
  returned: Cell<Option<Instant>>,
}

/// How many bytes at the end are of a character that goes on.
fn unfinished(bytes: &[u8]) -> usize {
  for (index, byte) in bytes.iter().rev().take(3).enumerate() {
    let wanted = match byte {
      0x80..=0xBF => continue,
      0xC2..=0xDF => 2,
      0xE0..=0xEF => 3,
      0xF0..=0xF4 => 4,
      _ => 1,
    };
    return if wanted > index + 1 { index + 1 } else { 0 };
  }
  0
}

impl Reading {
  fn decode<'a>(&self, bytes: &'a [u8]) -> Cow<'a, str> {
    let mut carried = self.carried.borrow_mut();
    if carried.is_empty() {
      let (whole, rest) = bytes.split_at(bytes.len() - unfinished(bytes));
      carried.extend_from_slice(rest);
      return String::from_utf8_lossy(whole);
    }
    carried.extend_from_slice(bytes);
    let whole = carried.len() - unfinished(&carried);
    let text = String::from_utf8_lossy(&carried[..whole]).into_owned();
    carried.drain(..whole);
    Cow::Owned(text)
  }
}

/// Where the next line ends and where the one after it begins. A line ends as in Node:
/// with `\n`, `\r\n`, `\r`, or one of Unicode's two separators.
fn line_end(text: &str) -> Option<(usize, usize)> {
  let bytes = text.as_bytes();
  let mut from = 0;
  loop {
    let at = from + memchr::memchr3(b'\n', b'\r', 0xE2, &bytes[from..])?;
    match &bytes[at..] {
      [b'\n', ..] => return Some((at, at + 1)),
      [b'\r', b'\n', ..] => return Some((at, at + 2)),
      [b'\r', ..] => return Some((at, at + 1)),
      [0xE2, 0x80, 0xA8 | 0xA9, ..] => return Some((at, at + 3)),
      _ => from = at + 1,
    }
  }
}

fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  rquickjs::String::from_str(ctx.clone(), text).map(rquickjs::String::into_value)
}

fn nothing<'js>(ctx: &Ctx<'js>) -> Value<'js> {
  Value::new_undefined(ctx.clone())
}

fn set_hidden<'js>(own: &Object<'js>, name: &str, value: Value<'js>) -> Result<()> {
  own.prop(name, Property::from(value).writable().configurable())
}

fn closed(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "Error", "ERR_USE_AFTER_CLOSE", "readline was closed")
}

fn open<'js>(call: &Call<'_, 'js>) -> Result<Object<'js>> {
  let own = this(call)?;
  if is(&own, "closed")? {
    return Err(closed(call.ctx()));
  }
  Ok(own)
}

fn emit<'js>(own: &Object<'js>, name: &str, args: &[Value<'js>]) -> Result<Value<'js>> {
  let mut all = vec![text(own.ctx(), name)?];
  all.extend_from_slice(args);
  invoke(own, "emit", &all)
}

/// Each line, to who asked a question or else to who listens. Either may have changed
/// with the line before.
fn tell<'js>(own: &Object<'js>, lines: &[Value<'js>]) -> Result<()> {
  let ctx = own.ctx();
  let engine = Engine::new(ctx);
  let (asked, send) = (engine.key(CALLBACK)?, engine.key("emit")?);
  let kind = text(ctx, "line")?;
  let this = Ref::of(own.as_value());
  for line in lines {
    let callback = this.get(asked.id())?;
    if callback.by_ref().is_function() {
      forget_question(own)?;
      callback.by_ref().call(engine.undefined().by_ref(), &[Ref::of(line)])?;
    } else {
      this
        .get(send.id())?
        .by_ref()
        .call(this, &[Ref::of(&kind), Ref::of(line)])?;
    }
  }
  Ok(())
}

fn forget_question(own: &Object<'_>) -> Result<()> {
  set_hidden(own, CALLBACK, Value::new_null(own.ctx().clone()))?;
  invoke(own, "setPrompt", &[own.get(OLD_PROMPT)?]).map(drop)
}

/// What was read or written: every line of it that ends is told of, and the rest waits.
fn take<'js>(own: &Object<'js>, chunk: &Value<'js>) -> Result<()> {
  let ctx = own.ctx();
  if chunk.is_undefined() {
    return Ok(());
  }
  let reading: Value<'js> = own.get(READING)?;
  let Some(reading) = instance::<Reading>(&reading) else {
    return Err(rquickjs::Exception::throw_type(ctx, "Illegal invocation"));
  };
  let bytes;
  let decoded = if let Some(chunk) = chunk.as_string() {
    Cow::Owned(chunk.to_string()?)
  } else if Ref::of(chunk).bytes().is_some() {
    bytes = crate::node::bytes::buffer_source_bytes(ctx, chunk)?;
    reading.borrow().decode(&bytes)
  } else {
    let expected = "an instance of ArrayBuffer, Buffer, TypedArray, or DataView";
    return Err(check::invalid_type(ctx, "buf", expected, chunk));
  };
  let mut left: &str = &decoded;
  if let Some(returned) = reading.borrow().returned.take() {
    let delay: f64 = own.get("crlfDelay")?;
    let is_same = Duration::try_from_secs_f64(delay / 1000.0).map_or(true, |delay| returned.elapsed() <= delay);
    if is_same {
      left = left.strip_prefix('\n').unwrap_or(left);
    }
  }
  let mut lines = Vec::new();
  if let Some((end, next)) = line_end(left) {
    if left.ends_with('\r') {
      reading.borrow().returned.set(Some(Instant::now()));
    }
    let mut first = std::mem::take(&mut *reading.borrow().begun.borrow_mut());
    first.push_str(&left[..end]);
    lines.push(text(ctx, &first)?);
    left = &left[next..];
    while let Some((end, next)) = line_end(left) {
      lines.push(text(ctx, &left[..end])?);
      left = &left[next..];
    }
  }
  // Before anyone hears of a line: a listener may write.
  reading.borrow().begun.borrow_mut().push_str(left);
  tell(own, &lines)
}

const PAUSE: Native = |call| {
  let own = open(&call)?;
  if is(&own, "paused")? {
    return call.undefined();
  }
  invoke(&own.get("input")?, "pause", &[])?;
  own.set("paused", true)?;
  emit(&own, "pause", &[])?;
  Ok(own.into_value())
};

const RESUME: Native = |call| {
  let own = open(&call)?;
  if !is(&own, "paused")? {
    return call.undefined();
  }
  invoke(&own.get("input")?, "resume", &[])?;
  own.set("paused", false)?;
  emit(&own, "resume", &[])?;
  Ok(own.into_value())
};

const CLOSE: Native = |call| {
  let own = this(&call)?;
  if !is(&own, "closed")? {
    invoke(&own, "pause", &[])?;
    own.set("closed", true)?;
    emit(&own, "close", &[])?;
  }
  call.undefined()
};

fn write_out<'js>(own: &Object<'js>, what: Value<'js>) -> Result<()> {
  check::string(own.ctx(), &what, "stringToWrite")?;
  let output: Value<'js> = own.get("output")?;
  match output.as_object() {
    Some(output) => invoke(output, "write", &[what]).map(drop),
    None => Ok(()),
  }
}

fn prompt(own: &Object<'_>) -> Result<()> {
  if is(own, "paused")? {
    invoke(own, "resume", &[])?;
  }
  write_out(own, own.get(PROMPT)?)
}

fn ask<'js>(own: &Object<'js>, query: Value<'js>, callback: Value<'js>) -> Result<()> {
  if is(own, "closed")? {
    return Err(closed(own.ctx()));
  }
  if !is(own, CALLBACK)? {
    set_hidden(own, OLD_PROMPT, own.get(PROMPT)?)?;
    invoke(own, "setPrompt", &[query])?;
    set_hidden(own, CALLBACK, callback)?;
  }
  invoke(own, "prompt", &[]).map(drop)
}

fn cancel_question(own: &Object<'_>) -> Result<()> {
  if is(own, CALLBACK)? {
    forget_question(own)?;
    write_out(own, text(own.ctx(), "\r\n")?)?;
  }
  Ok(())
}

/// The signal of a question, `Err` where it need not be asked any more.
fn question_signal<'js>(ctx: &Ctx<'js>, options: &Value<'js>) -> Result<Option<Object<'js>>> {
  let Some(options) = options.as_object() else {
    return Ok(None);
  };
  let signal: Value<'js> = options.get("signal")?;
  if !check::truthy(&signal)? {
    return Ok(None);
  }
  check::abort_signal(ctx, &signal, "options.signal")
}

/// `callback` for an answer, which first stops waiting for `signal`; `aborted` is what
/// waits.
fn until_aborted<'js>(signal: Object<'js>, aborted: Value<'js>, callback: Value<'js>) -> Result<Value<'js>> {
  let ctx = signal.ctx().clone();
  follow_abort(&signal, &aborted, true)?;
  let held = [signal.into_value(), aborted, callback];
  let answered = native(&ctx, "", 1, &held, |call| {
    follow_abort(&call.held_as(0)?, &call.held(1), false)?;
    apply(&call.held(2), &nothing(call.ctx()), &[call.arg(0)])
  })?;
  Ok(answered.into_value())
}

const QUESTION: Native = |call| {
  let (ctx, own) = (call.ctx(), this(&call)?);
  let (query, mut options, mut callback) = (call.arg(0), call.arg(1), call.arg(2));
  if options.is_function() {
    callback = options;
    options = nothing(ctx);
  }
  let signal = question_signal(ctx, &options)?;
  if check::is_aborted(signal.as_ref())? || !callback.is_function() {
    return call.undefined();
  }
  if let Some(signal) = signal {
    let aborted = native(ctx, "", 0, &[own.clone().into_value()], |call| {
      cancel_question(&call.held_as(0)?)?;
      call.undefined()
    })?;
    callback = until_aborted(signal, aborted.into_value(), callback)?;
  }
  ask(&own, query, callback)?;
  call.undefined()
};

/// `question` that answers with a promise, for `util.promisify` and `readline/promises`.
const PROMISED_QUESTION: Native = |call| {
  let (ctx, own) = (call.ctx(), this(&call)?);
  let (promise, resolve, reject) = Promise::new(ctx)?;
  let ask = || {
    let mut answered = resolve.into_value();
    if let Some(signal) = question_signal(ctx, &call.arg(1))? {
      if check::is_aborted(Some(&signal))? {
        return Err(ctx.throw(check::abort_error(ctx, Some(&signal))?));
      }
      let held = [
        own.clone().into_value(),
        signal.clone().into_value(),
        reject.clone().into_value(),
      ];
      let aborted = native(ctx, "", 0, &held, |call| {
        cancel_question(&call.held_as(0)?)?;
        let error = check::abort_error(call.ctx(), call.held(1).as_object())?;
        apply(&call.held(2), &nothing(call.ctx()), &[error])
      })?;
      answered = until_aborted(signal, aborted.into_value(), answered)?;
    }
    ask(&own, call.arg(0), answered)
  };
  if let Err(error) = ask() {
    reject.call::<_, ()>((caught(ctx, error)?,))?;
  }
  Ok(promise.into_value())
};

const METHODS: &[(&str, i32, Native)] = &[
  ("setPrompt", 1, |call| {
    set_hidden(&this(&call)?, PROMPT, call.arg(0))?;
    call.undefined()
  }),
  ("getPrompt", 0, |call| this(&call)?.get(PROMPT)),
  ("prompt", 1, |call| {
    prompt(&open(&call)?)?;
    call.undefined()
  }),
  ("close", 0, CLOSE),
  ("pause", 0, PAUSE),
  ("resume", 0, RESUME),
  ("write", 2, |call| {
    let own = open(&call)?;
    if is(&own, "paused")? {
      invoke(&own, "resume", &[])?;
    }
    take(&own, &call.arg(0))?;
    call.undefined()
  }),
];

const ITERATE: Native = |call| {
  let (ctx, own) = (call.ctx(), this(&call)?);
  let known: Value<'_> = own.get(ITERATOR)?;
  if !known.is_undefined() {
    return Ok(known);
  }
  let options = Object::new(ctx.clone())?;
  options.set("close", vec!["close"])?;
  options.set("highWaterMark", 1024)?;
  let lines =
    crate::node::events::waiting::iterate(ctx, own.clone().into_value(), text(ctx, "line")?, Some(options), true)?;
  set_hidden(&own, ITERATOR, lines.clone())?;
  Ok(lines)
};

/// The options, whichever way they were passed.
struct Asked<'js> {
  input: Value<'js>,
  output: Value<'js>,
  completer: Value<'js>,
  rest: Option<Object<'js>>,
}

fn asked<'js>(call: &Call<'_, 'js>) -> Result<Asked<'js>> {
  let first = call.arg(0);
  if let Some(options) = first.as_object() {
    let input: Value<'js> = options.get("input")?;
    if check::truthy(&input)? {
      return Ok(Asked {
        input,
        output: options.get("output")?,
        completer: options.get("completer")?,
        rest: Some(options.clone()),
      });
    }
  }
  Ok(Asked {
    input: first,
    output: call.arg(1),
    completer: call.arg(2),
    rest: None,
  })
}

/// `Interface(...)`: what it holds is its prototype and `EventEmitter`.
const INTERFACE: Native = |call| {
  let ctx = call.ctx();
  let prototype: Object<'_> = call.held_as(0)?;
  let Some(own) = made(&call, &prototype)? else {
    let class: Constructor<'_> = prototype.get("constructor")?;
    return class.construct((call.arg(0), call.arg(1), call.arg(2), call.arg(3)));
  };
  apply(&call.held(1), own.as_value(), &[])?;
  let asked = asked(&call)?;
  let of = |name: &str| match &asked.rest {
    Some(options) => options.get::<_, Value<'_>>(name),
    None => Ok(nothing(ctx)),
  };
  let invalid = |name: &str, value: &Value<'_>| Err(check::invalid_value(ctx, "TypeError", name, value, "is invalid"));

  let mut tab_size = 8.0;
  let given = of("tabSize")?;
  if !given.is_undefined() {
    tab_size = check::between(ctx, &given, "tabSize", 1.0, f64::from(u32::MAX))?;
  }
  let mut escape = 500.0;
  let given = of("escapeCodeTimeout")?;
  if !given.is_undefined() {
    escape = match given.as_number().filter(|number| number.is_finite()) {
      Some(number) => number,
      None => return invalid("input.escapeCodeTimeout", &Value::new_int(ctx.clone(), 500)),
    };
  }
  let signal = of("signal")?;
  let signal = if check::truthy(&signal)? {
    check::abort_signal(ctx, &signal, "options.signal")?
  } else {
    None
  };
  let history = of("history")?;
  let history = if history.is_undefined() {
    Array::new(ctx.clone())?.into_value()
  } else if history.is_array() {
    history
  } else {
    return Err(check::invalid_type(ctx, "history", "an instance of Array", &history));
  };
  let given = of("historySize")?;
  let history_size = if given.is_undefined() {
    30.0
  } else {
    check::number(ctx, &given, "size", 0.0)?
  };
  if !asked.completer.is_undefined() && !asked.completer.is_function() {
    return invalid("completer", &asked.completer);
  }
  let delay = of("crlfDelay")?.as_number().unwrap_or_default().max(LEAST_DELAY);
  let mut prompt = of("prompt")?;
  if prompt.is_undefined() {
    prompt = text(ctx, "> ")?;
  }

  own.set("isCompletionEnabled", true)?;
  own.set("escapeCodeTimeout", escape)?;
  own.set("tabSize", tab_size)?;
  own.set("history", history)?;
  own.set("historyIndex", -1)?;
  own.set("historySize", history_size)?;
  own.set("line", "")?;
  own.set("output", asked.output)?;
  own.set("input", asked.input.clone())?;
  own.set("crlfDelay", delay)?;
  own.set("completer", asked.completer)?;
  own.set("terminal", false)?;
  let reading = Class::instance(ctx.clone(), Reading::default())?;
  set_hidden(&own, READING, reading.into_value())?;
  set_hidden(&own, CALLBACK, Value::new_null(ctx.clone()))?;
  invoke(&own, "setPrompt", &[prompt])?;
  let Some(input) = asked.input.as_object() else {
    return Err(check::invalid_type(
      ctx,
      "input",
      "an instance of Readable",
      &asked.input,
    ));
  };
  listen(ctx, &own, input)?;
  if let Some(signal) = signal {
    close_with(ctx, &own, &signal)?;
  }
  invoke(input, "resume", &[])?;
  Ok(own.into_value())
};

fn listen<'js>(ctx: &Ctx<'js>, own: &Object<'js>, input: &Object<'js>) -> Result<()> {
  let itself = [own.clone().into_value()];
  let make = |body: Native| Ok::<_, rquickjs::Error>(native(ctx, "", 1, &itself, body)?.into_value());
  let failed = make(|call| emit(&call.held_as(0)?, "error", &[call.arg(0)]))?;
  let data = make(|call| {
    take(&call.held_as(0)?, &call.arg(0))?;
    call.undefined()
  })?;
  let end = make(|call| {
    let own: Object<'_> = call.held_as(0)?;
    if let Some(reading) = instance::<Reading>(&own.get(READING)?) {
      // The last line need not end.
      let begun = reading.borrow().begun.borrow().clone();
      if !begun.is_empty() {
        emit(&own, "line", &[text(call.ctx(), &begun)?])?;
      }
    }
    invoke(&own, "close", &[])
  })?;
  let mut held = vec![input.clone().into_value()];
  for (name, listener) in [("error", failed), ("data", data), ("end", end)] {
    invoke(input, "on", &[text(ctx, name)?, listener.clone()])?;
    held.push(listener);
  }
  let stop = native(ctx, "", 0, &held, |call| {
    let input: Object<'_> = call.held_as(0)?;
    for (name, index) in [("data", 2), ("error", 1), ("end", 3)] {
      invoke(&input, "removeListener", &[text(call.ctx(), name)?, call.held(index)])?;
    }
    call.undefined()
  })?;
  invoke(own, "once", &[text(ctx, "close")?, stop.into_value()]).map(drop)
}

/// Close it when `signal` is aborted.
fn close_with<'js>(ctx: &Ctx<'js>, own: &Object<'js>, signal: &Object<'js>) -> Result<()> {
  if check::is_aborted(Some(signal))? {
    return tick(
      ctx,
      |ctx, args| invoke(&args[0].to_value(ctx).get()?, "close", &[]).map(drop),
      &[Ref::of(own.as_value())],
    );
  }
  let close = native(ctx, "", 0, &[own.clone().into_value()], |call| {
    invoke(&call.held_as(0)?, "close", &[])
  })?
  .into_value();
  follow_abort(signal, &close, true)?;
  let done = native(ctx, "", 0, &[signal.clone().into_value(), close], |call| {
    follow_abort(&call.held_as(0)?, &call.held(1), false)?;
    call.undefined()
  })?;
  invoke(own, "once", &[text(ctx, "close")?, done.into_value()]).map(drop)
}

const CREATE: Native = |call| {
  let class: Constructor<'_> = call.held_as(0)?;
  class.construct((call.arg(0), call.arg(1), call.arg(2), call.arg(3)))
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, module: &Object<'js>, promises: &Object<'js>) -> Result<()> {
  let emitter = crate::modules::events_namespace(ctx)?;
  let base = Object::new_proto(ctx.clone(), Some(&emitter.get("prototype")?))?;
  methods(&base, false, METHODS)?;
  getter(&base, false, "columns", |call| {
    let output: Value<'_> = this(&call)?.get("output")?;
    let columns = match output.as_object() {
      Some(output) => output.get::<_, Value<'_>>("columns")?.as_number(),
      None => None,
    };
    call.answer(columns.filter(|columns| *columns > 0.0).unwrap_or(f64::INFINITY))
  })?;
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  let iterate = native(ctx, "[Symbol.asyncIterator]", 0, &[], ITERATE)?;
  base.prop(
    symbols.get::<_, Value<'js>>("asyncIterator")?,
    Property::from(iterate).writable().configurable(),
  )?;
  let dispose: Value<'js> = symbols.get("dispose")?;
  if dispose.is_symbol() {
    let close = native(ctx, "[Symbol.dispose]", 0, &[], CLOSE)?;
    base.prop(dispose, Property::from(close).writable().configurable())?;
  }

  for (exports, question) in [(module, QUESTION), (promises, PROMISED_QUESTION)] {
    let prototype = Object::new_proto(ctx.clone(), Some(&base))?;
    let question = native(ctx, "question", 2, &[], question)?;
    if std::ptr::eq(exports, module) {
      let custom = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.promisify.custom")?;
      question.set(custom, native(ctx, "question", 2, &[], PROMISED_QUESTION)?)?;
    }
    prototype.prop("question", Property::from(question).writable().configurable())?;
    let made: Function<'js> = class(
      ctx,
      "Interface",
      4,
      &prototype,
      &[emitter.clone().into_value()],
      INTERFACE,
    )?;
    made.set_prototype(Some(&emitter))?;
    exports.set("Interface", made.clone())?;
    let create = native(ctx, "createInterface", 4, &[made.into_value()], CREATE)?;
    exports.set("createInterface", create)?;
  }
  Ok(())
}
