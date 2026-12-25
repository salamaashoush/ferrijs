//! `exec`, `execFile` and `fork`: `spawn` with what comes of it gathered.

use rquickjs::class::Trace;
use rquickjs::function::This;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use super::child::spawn;
use super::{signal, spec, stdio};
use crate::node::net::args::{invoke, is};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::{Call, Native, apply, caught, native, spread};
use crate::utils::raw::{Engine, Ref};

/// `(file[, args][, options][, callback])`
pub(super) struct Given<'js> {
  pub file: Value<'js>,
  /// A list, or `undefined`.
  pub args: Value<'js>,
  pub options: Object<'js>,
  pub callback: Option<Function<'js>>,
}

impl<'js> Given<'js> {
  pub fn read(ctx: &Ctx<'js>, given: &[Value<'js>]) -> Result<Self> {
    let undefined = Value::new_undefined(ctx.clone());
    let at = |index: usize| given.get(index).unwrap_or(&undefined).clone();
    let (file, mut args, mut options, mut callback) = (at(0), at(1), at(2), at(3));
    if args.is_function() {
      callback = std::mem::replace(&mut args, undefined.clone());
      options = undefined.clone();
    } else if args.is_object() && !args.is_array() {
      callback = options;
      options = std::mem::replace(&mut args, undefined.clone());
    }
    if options.is_function() {
      callback = std::mem::replace(&mut options, undefined.clone());
    }
    let options = if options.is_undefined() || options.is_null() {
      Object::new(ctx.clone())?
    } else {
      check::object(ctx, &options, "options")?;
      spread(ctx, &options)?
    };
    let callback = if callback.is_undefined() || callback.is_null() {
      None
    } else {
      check::function(ctx, &callback, "callback")?;
      callback.into_function()
    };
    Ok(Self {
      file,
      args,
      options,
      callback,
    })
  }
}

/// The options of a command, which a shell reads.
pub(super) fn in_shell<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<Object<'js>> {
  let options = spread(ctx, given)?;
  if !options.get::<_, Value<'js>>("shell")?.is_string() {
    options.set("shell", true)?;
  }
  Ok(options)
}

/// What came of one of its streams, and how much that is.
#[derive(Trace, JsLifetime, Default)]
struct Said<'js> {
  parts: Vec<Value<'js>>,
  size: usize,
}

/// A program whose output is gathered until it has ended.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Gathering<'js> {
  child: Object<'js>,
  callback: Option<Function<'js>>,
  kill_signal: Value<'js>,
  /// What the chunks are read as, or nothing for their bytes.
  encoding: Option<Value<'js>>,
  stdout: Said<'js>,
  stderr: Said<'js>,
  most: Option<usize>,
  failure: Option<Value<'js>>,
  command: String,
  killed: bool,
  over: bool,
  timer: Option<Value<'js>>,
}

impl<'js> Gathering<'js> {
  fn said(&mut self, at: usize) -> &mut Said<'js> {
    if at == 0 { &mut self.stdout } else { &mut self.stderr }
  }
}

type Own<'js> = Class<'js, Gathering<'js>>;

fn gathering<'js>(call: &Call<'_, 'js>) -> Result<Own<'js>> {
  call.held_as(0)
}

const NAMES: [&str; 2] = ["stdout", "stderr"];

/// Stop reading and make the program end. What goes wrong with that is what
/// went wrong.
fn kill<'js>(ctx: &Ctx<'js>, own: &Own<'js>) -> Result<bool> {
  let child = own.borrow().child.clone();
  for name in NAMES {
    let stream: Value<'js> = child.get(name)?;
    if let Some(stream) = stream.as_object() {
      invoke(stream, "destroy", &[])?;
    }
  }
  own.borrow_mut().killed = true;
  let signal = own.borrow().kill_signal.clone();
  match invoke(&child, "kill", &[signal]) {
    Ok(sent) => check::truthy(&sent),
    Err(error) => {
      let error = caught(ctx, error)?;
      own.borrow_mut().failure = Some(error);
      finish(ctx, own, None)?;
      Ok(false)
    },
  }
}

/// One more chunk of what it writes to `at`.
fn gather<'js>(call: &Call<'_, 'js>, at: usize) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let own = gathering(call)?;
  let chunk = call.arg(0);
  let Some(most) = own.borrow().most else {
    own.borrow_mut().said(at).parts.push(chunk);
    return call.undefined();
  };
  let stream: Object<'js> = own.borrow().child.get(NAMES[at])?;
  let encoding: Value<'js> = stream.get("readableEncoding")?;
  let length = if chunk.is_string() {
    let buffer: Object<'js> = ctx.globals().get("Buffer")?;
    let length = invoke(&buffer, "byteLength", &[chunk.clone(), encoding])?;
    crate::node::check::int(&length).and_then(|length| usize::try_from(length).ok())
  } else {
    Ref::of(&chunk).bytes().map(<[u8]>::len)
  };
  let length = length.unwrap_or(0);
  let before = own.borrow_mut().said(at).size;
  own.borrow_mut().said(at).size = before + length;
  if before + length <= most {
    own.borrow_mut().said(at).parts.push(chunk);
    return call.undefined();
  }
  let room = most.saturating_sub(before);
  let whole: Object<'js> = if chunk.is_string() {
    apply(&ctx.globals().get("Object")?, &call.undefined()?, &[chunk])?.get()?
  } else {
    chunk.get()?
  };
  let kept = invoke(&whole, "slice", &[0.into_js(ctx)?, room.into_js(ctx)?])?;
  own.borrow_mut().said(at).parts.push(kept);
  let message = format!("{} maxBuffer length exceeded", NAMES[at]);
  let thrown = coded(ctx, "RangeError", "ERR_CHILD_PROCESS_STDIO_MAXBUFFER", &message);
  let error = caught(ctx, thrown)?;
  own.borrow_mut().failure = Some(error);
  kill(ctx, &own)?;
  call.undefined()
}

/// All it wrote to `at`, as one.
fn joined<'js>(ctx: &Ctx<'js>, own: &Own<'js>, at: usize) -> Result<Value<'js>> {
  let (said, mut as_text, child) = {
    let mut own = own.borrow_mut();
    (
      std::mem::take(&mut own.said(at).parts),
      own.encoding.is_some(),
      own.child.clone(),
    )
  };
  if !as_text && let Some(stream) = child.get::<_, Value<'js>>(NAMES[at])?.as_object() {
    as_text = is(stream, "readableEncoding")?;
  }
  let list = said.into_js(ctx)?;
  if as_text {
    let list: Object<'js> = list.get()?;
    return invoke(
      &list,
      "join",
      &[rquickjs::String::from_str(ctx.clone(), "")?.into_value()],
    );
  }
  let buffer: Object<'js> = ctx.globals().get("Buffer")?;
  invoke(&buffer, "concat", &[list])
}

/// Call back, once. `ended` is what `close` came with.
fn finish<'js>(ctx: &Ctx<'js>, own: &Own<'js>, ended: Option<[Value<'js>; 2]>) -> Result<()> {
  if std::mem::replace(&mut own.borrow_mut().over, true) {
    return Ok(());
  }
  let timer = own.borrow_mut().timer.take();
  if let Some(timer) = timer {
    let clear: Function<'js> = ctx.globals().get("clearTimeout")?;
    clear.call::<_, ()>((timer,))?;
  }
  let Some(callback) = own.borrow_mut().callback.take() else {
    return Ok(());
  };
  let (stdout, stderr) = (joined(ctx, own, 0)?, joined(ctx, own, 1)?);
  let failure = own.borrow().failure.clone();
  let went_well = match &ended {
    Some([code, signal]) => crate::node::check::int(code) == Some(0) && signal.is_null(),
    None => false,
  };
  let undefined = Value::new_undefined(ctx.clone());
  if failure.is_none() && went_well {
    let null = Value::new_null(ctx.clone());
    return apply(callback.as_value(), &undefined, &[null, stdout, stderr]).map(drop);
  }
  let child = own.borrow().child.clone();
  let command = own.borrow().command.clone();
  let error: Object<'js> = if let Some(failure) = failure {
    failure.get()?
  } else {
    let shown = match stderr.as_object() {
      Some(stderr) => text_of(&invoke(stderr, "toString", &[])?)?,
      None => text_of(&stderr)?,
    };
    let class: rquickjs::function::Constructor<'js> = ctx.globals().get("Error")?;
    let error: Object<'js> = class.construct((format!("Command failed: {command}\n{shown}"),))?;
    let [code, signal] = ended.unwrap_or([undefined.clone(), undefined.clone()]);
    match crate::node::check::int(&code).filter(|code| *code < 0) {
      Some(code) => {
        let name = crate::node::system_error::known(code).map_or("UNKNOWN", |(name, _)| name);
        error.set("code", name)?;
      },
      None => error.set("code", code)?,
    }
    let killed = is(&child, "killed")? || own.borrow().killed;
    error.set("killed", killed)?;
    error.set("signal", signal)?;
    error
  };
  error.set("cmd", command)?;
  error.set("timedOut", child.get::<_, Value<'js>>("timedOut")?)?;
  apply(callback.as_value(), &undefined, &[error.into_value(), stdout, stderr]).map(drop)
}

/// The options of these that are `spawn`'s as well.
const PASSED_ON: &[&str] = &[
  "cwd",
  "env",
  "gid",
  "shell",
  "signal",
  "uid",
  "windowsHide",
  "windowsVerbatimArguments",
  "argv0",
];

fn exec_given<'js>(ctx: &Ctx<'js>, given: Given<'js>) -> Result<Value<'js>> {
  let Given {
    file,
    args,
    options,
    callback,
  } = given;
  let read = |name: &str| options.get::<_, Value<'js>>(name);
  let timeout = read("timeout")?;
  let timeout = if timeout.is_undefined() || timeout.is_null() {
    0.0
  } else {
    check::integer(ctx, &timeout, "timeout", 0.0)?
  };
  let most = spec::most(ctx, &options)?;
  let number = signal::to_kill(ctx, &read("killSignal")?)?.unwrap_or(signal::TERMINATE);
  let mut encoding = read("encoding")?;
  if !options.contains_key("encoding")? {
    encoding = rquickjs::String::from_str(ctx.clone(), "utf8")?.into_value();
  }
  let buffer: Object<'js> = ctx.globals().get("Buffer")?;
  let is_known = encoding.is_string()
    && text_of(&encoding)? != "buffer"
    && check::truthy(&invoke(&buffer, "isEncoding", std::slice::from_ref(&encoding))?)?;

  let passed = Object::new(ctx.clone())?;
  for name in PASSED_ON {
    let value = read(name)?;
    // Those two are read as flags, for which `null` is off.
    let is_off = name.starts_with("windows") && value.is_null();
    if !value.is_undefined() && !is_off {
      passed.set(*name, value)?;
    }
  }
  let child = spawn(ctx, &file, &args, passed.as_value())?;
  let mut words = vec![text_of(&file)?];
  for arg in args.as_array().map(Array::iter::<Value<'js>>).into_iter().flatten() {
    words.push(text_of(&arg?)?);
  }
  let own = Class::instance(
    ctx.clone(),
    Gathering {
      child: child.clone(),
      callback,
      kill_signal: Value::new_int(ctx.clone(), number),
      encoding: is_known.then(|| encoding.clone()),
      stdout: Said::default(),
      stderr: Said::default(),
      most,
      failure: None,
      command: words.join(" "),
      killed: false,
      over: false,
      timer: None,
    },
  )?;
  let held = [own.clone().into_value()];
  if timeout > 0.0 {
    let late = native(ctx, "delayedKill", 0, &held, |call| {
      let own = gathering(&call)?;
      own.borrow_mut().timer = None;
      let killed = kill(call.ctx(), &own)?;
      let child = own.borrow().child.clone();
      child.set("timedOut", killed)?;
      call.undefined()
    })?;
    let set: Function<'js> = ctx.globals().get("setTimeout")?;
    let timer: Value<'js> = set.call((late, timeout))?;
    own.borrow_mut().timer = Some(timer);
  }
  let hear = |of: &Object<'js>, event: &str, body: Native| -> Result<()> {
    let on: Function<'js> = of.get("on")?;
    let listener = native(ctx, "", 2, &held, body)?;
    on.call::<_, Value<'js>>((This(of.clone()), event, listener)).map(drop)
  };
  for (at, name) in NAMES.into_iter().enumerate() {
    let stream: Value<'js> = child.get(name)?;
    let Some(stream) = stream.as_object() else { continue };
    if is_known {
      invoke(stream, "setEncoding", std::slice::from_ref(&encoding))?;
    }
    let body: Native = if at == 0 {
      |call| gather(&call, 0)
    } else {
      |call| gather(&call, 1)
    };
    hear(stream, "data", body)?;
  }
  hear(&child, "close", |call| {
    finish(call.ctx(), &gathering(&call)?, Some([call.arg(0), call.arg(1)]))?;
    call.undefined()
  })?;
  hear(&child, "error", |call| {
    let own = gathering(&call)?;
    own.borrow_mut().failure = Some(call.arg(0));
    let child = own.borrow().child.clone();
    for name in NAMES {
      let stream: Value<'_> = child.get(name)?;
      if let Some(stream) = stream.as_object() {
        invoke(stream, "destroy", &[])?;
      }
    }
    finish(call.ctx(), &own, None)?;
    call.undefined()
  })?;
  Ok(child.into_value())
}

const EXEC_FILE: Native = |call| exec_given(call.ctx(), Given::read(call.ctx(), &call.args(0))?);

fn command_given<'js>(ctx: &Ctx<'js>, args: &[Value<'js>]) -> Result<Given<'js>> {
  let undefined = Value::new_undefined(ctx.clone());
  let at = |index: usize| args.get(index).unwrap_or(&undefined).clone();
  let (command, mut options, mut callback) = (at(0), at(1), at(2));
  check::string(ctx, &command, "command")?;
  spec::whole(ctx, &command, "command")?;
  if options.is_function() {
    callback = std::mem::replace(&mut options, undefined.clone());
  }
  let callback = if callback.is_undefined() || callback.is_null() {
    None
  } else {
    check::function(ctx, &callback, "callback")?;
    callback.into_function()
  };
  Ok(Given {
    file: command,
    args: undefined,
    options: in_shell(ctx, &options)?,
    callback,
  })
}

const EXEC: Native = |call| exec_given(call.ctx(), command_given(call.ctx(), &call.args(0))?);

/// What `util.promisify` makes of either, whose function is held: a promise of
/// `{ stdout, stderr }` that has the child on it.
const LATER: Native = |call| {
  let ctx = call.ctx();
  let (promise, resolve, reject) = Engine::new(ctx).promise()?;
  let held = [resolve.into_value(ctx), reject.into_value(ctx)];
  let done = native(ctx, "", 3, &held, |call| {
    let (error, stdout, stderr) = (call.arg(0), call.arg(1), call.arg(2));
    let (settle, with) = match error.as_object() {
      Some(error) => (1, error.clone()),
      None => (0, Object::new(call.ctx().clone())?),
    };
    with.set("stdout", stdout)?;
    with.set("stderr", stderr)?;
    apply(&call.held(settle), &call.undefined()?, &[with.into_value()])
  })?;
  let mut args = call.args(0);
  args.push(done.into_value());
  let child = apply(&call.held(0), &call.undefined()?, &args)?;
  let promise: Object<'_> = promise.into_value(ctx).get()?;
  promise.set("child", child)?;
  Ok(promise.into_value())
};

/// `fork(module[, args][, options])`
const FORK: Native = |call| {
  let ctx = call.ctx();
  let module = crate::fs::path_of(ctx, &call.arg(0), "modulePath")?;
  let (mut args, mut options) = (call.arg(1), call.arg(2));
  if args.is_object() && !args.is_array() {
    options = std::mem::replace(&mut args, call.undefined()?);
  } else if !args.is_array() && !args.is_undefined() && !args.is_null() {
    return Err(check::invalid_type(ctx, "args", "an instance of Array", &args));
  }
  if !options.is_undefined() && !options.is_null() {
    check::object(ctx, &options, "options")?;
  }
  let options = spread(ctx, &options)?;
  options.set("shell", false)?;
  let process = crate::node::process::process_object(ctx)?;
  let mut program: Value<'_> = options.get("execPath")?;
  if check::truthy(&program)? {
    spec::whole(ctx, &program, "options.execPath")?;
  } else {
    program = process.get("execPath")?;
  }
  let mut before: Value<'_> = options.get("execArgv")?;
  if !check::truthy(&before)? {
    before = process.get("execArgv")?;
  }
  let all = Array::new(ctx.clone())?;
  for (at, arg) in before
    .as_array()
    .map(Array::iter::<Value<'_>>)
    .into_iter()
    .flatten()
    .enumerate()
  {
    let arg = arg?;
    spec::whole(ctx, &arg, &format!("options.execArgv[{at}]"))?;
    all.set(all.len(), arg)?;
  }
  all.set(all.len(), module.to_string_lossy().into_owned())?;
  for arg in args.as_array().map(Array::iter::<Value<'_>>).into_iter().flatten() {
    all.set(all.len(), arg?)?;
  }
  let silent = is(&options, "silent")?;
  options.set("stdio", stdio::with_channel(ctx, &options.get("stdio")?, silent)?)?;
  spawn(ctx, &program, all.as_value(), options.as_value()).map(Object::into_value)
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, exports: &Object<'js>) -> Result<()> {
  let custom = rquickjs::Symbol::new_global(ctx.clone(), "nodejs.util.promisify.custom")?;
  for (name, length, body) in [("exec", 3, EXEC), ("execFile", 4, EXEC_FILE)] {
    let function = native(ctx, name, length, &[], body)?;
    let later = native(ctx, name, 0, &[function.clone().into_value()], LATER)?;
    function.prop(custom.clone(), Property::from(later))?;
    exports.set(name, function)?;
  }
  exports.set("fork", native(ctx, "fork", 1, &[], FORK)?)
}
