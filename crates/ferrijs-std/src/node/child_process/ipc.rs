//! The channel messages go over between a program and one it forked: a line of
//! JSON for each, or with `serialization: 'advanced'` its length and V8's format, as
//! Node has it, so that either end may be Node's.

use rquickjs::class::Trace;
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, IntoJs as _, JsLifetime, Object, Result, Value};

use super::child::channel_closed;
use crate::node::net::args::{emit, invoke, is};
use crate::node::net::{self, Handle, Stream};
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::uncaught::{queue, tick};
use crate::utils::native::{Call, Native, accessor, caught, methods, native};
use crate::utils::raw::Ref;

/// How much may wait to be sent before `send` says so.
const MANY: usize = 128 * 1024;

#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct Channel<'js> {
  handle: Class<'js, Handle<'js>>,
  /// Whether messages are more than JSON holds.
  advanced: bool,
  /// What has come of a message that is not yet whole.
  #[qjs(skip_trace)]
  part: Vec<u8>,
  /// What came while nobody listened.
  waiting: Vec<Value<'js>>,
  /// Whether this is the end of the program that forked.
  is_parent: bool,
  /// How many listen or are being sent: with none, nothing is waited for. A
  /// script that says itself whether it is to be is believed from then on.
  users: usize,
  said: bool,
  sending: usize,
  /// Whether the child has been told that it is closed.
  closed: bool,
}

type Own<'js> = Class<'js, Channel<'js>>;

fn channel_of<'js>(target: &Object<'js>) -> Result<Option<Own<'js>>> {
  let channel: Value<'js> = target.get("_channel")?;
  Ok(Class::from_value(&channel).ok())
}

/// Count who needs the channel, and wait for it as long as anybody does.
fn needed(ctx: &Ctx<'_>, own: &Own<'_>, more: bool) {
  let (before, now, said) = {
    let mut own = own.borrow_mut();
    let before = own.users;
    own.users = if more { before + 1 } else { before.saturating_sub(1) };
    (before, own.users, own.said)
  };
  if said {
    return;
  }
  let handle = own.borrow().handle.clone();
  if before == 0 && now == 1 {
    handle.borrow().hold(ctx);
  } else if before == 1 && now == 0 {
    handle.borrow().let_go();
  }
}

/// Whether a message is between the two runtimes and not the scripts.
fn is_internal(message: &Value<'_>) -> Result<bool> {
  let Some(object) = message.as_object() else {
    return Ok(false);
  };
  let kind: Value<'_> = object.get("cmd")?;
  Ok(
    kind.is_string()
      && text_of(&kind)?
        .strip_prefix("NODE_")
        .is_some_and(|rest| !rest.is_empty()),
  )
}

fn deliver<'js>(target: &Object<'js>, message: Value<'js>) -> Result<()> {
  if is_internal(&message)? {
    return emit(target, ("internalMessage", message));
  }
  let count: f64 = invoke(target, "listenerCount", &["message".into_js(target.ctx())?])?.get()?;
  if count > 0.0 {
    return emit(target, ("message", message, rquickjs::Undefined));
  }
  if let Some(own) = channel_of(target)? {
    own.borrow_mut().waiting.push(message);
  }
  Ok(())
}

/// Take the whole messages out of what came.
fn came<'js>(target: &Object<'js>, own: &Own<'js>, bytes: &[u8]) -> Result<()> {
  let ctx = target.ctx();
  let is_advanced = own.borrow().advanced;
  let whole = {
    let mut own = own.borrow_mut();
    own.part.extend_from_slice(bytes);
    let end = if is_advanced {
      framed(&own.part).last().map_or(0, |(_, end)| end)
    } else {
      own.part.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1)
    };
    if end == 0 {
      return Ok(());
    }
    let rest = own.part.split_off(end);
    std::mem::replace(&mut own.part, rest)
  };
  let tell = |message: Value<'js>| {
    tick(
      ctx,
      |ctx, args| deliver(&args[0].to_value(ctx).get()?, args[1].to_value(ctx)),
      &[Ref::of(target.as_value()), Ref::of(&message)],
    )
  };
  if is_advanced {
    return framed(&whole)
      .try_for_each(|(start, end)| tell(crate::node::v8::serdes::from_message(ctx, &whole[start..end])?));
  }
  for line in whole.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()) {
    tell(crate::json::parse(ctx, line)?)?;
  }
  Ok(())
}

/// Where each message in `bytes` starts and ends that is there whole, by the length of
/// 32 bits before it.
fn framed(bytes: &[u8]) -> impl Iterator<Item = (usize, usize)> {
  let mut at = 0;
  std::iter::from_fn(move || {
    let length = u32::from_be_bytes(*bytes[at..].first_chunk()?) as usize;
    let start = at + 4;
    at = start.checked_add(length).filter(|end| *end <= bytes.len())?;
    Some((start, at))
  })
}

/// The other end has gone, or this one is done with it.
fn gone<'js>(target: &Object<'js>, own: &Own<'js>) -> Result<()> {
  let ctx = target.ctx();
  let is_parent = own.borrow().is_parent;
  own.borrow().handle.borrow().close();
  if is(target, "connected")? {
    target.set("connected", false)?;
    tick(
      ctx,
      |ctx, args| emit(&args[0].to_value(ctx).get()?, ("disconnect",)),
      &[Ref::of(target.as_value())],
    )?;
  }
  target.set("channel", Value::new_null(ctx.clone()))?;
  if is_parent && !std::mem::replace(&mut own.borrow_mut().closed, true) {
    tick(
      ctx,
      |ctx, args| channel_closed(&args[0].to_value(ctx).get()?),
      &[Ref::of(target.as_value())],
    )?;
  }
  Ok(())
}

/// `(message[, handle][, options][, callback])`
fn send<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let target: Object<'js> = call.held_as(0)?;
  let (message, handle) = (call.arg(0), call.arg(1));
  let mut callback = call.undefined()?;
  for at in 1..4 {
    if call.arg_ref(at).is_function() {
      callback = call.arg(at);
      break;
    }
  }
  let options = call.arg(2);
  if !handle.is_function() && !options.is_undefined() && !options.is_function() {
    check::object(ctx, &options, "options")?;
  }
  let fail = |error: Value<'js>| -> Result<()> {
    if let Some(callback) = callback.as_function() {
      return queue(ctx, callback, &[error]);
    }
    tick(
      ctx,
      |ctx, args| emit(&args[0].to_value(ctx).get()?, ("error", args[1].to_value(ctx))),
      &[Ref::of(target.as_value()), Ref::of(&error)],
    )
  };
  let own = channel_of(&target)?.filter(|_| is(&target, "connected").unwrap_or(false));
  let Some(own) = own else {
    let thrown = coded(ctx, "Error", "ERR_IPC_CHANNEL_CLOSED", "Channel closed");
    fail(caught(ctx, thrown)?)?;
    return call.answer(false);
  };
  if message.is_undefined() {
    return Err(check::missing(ctx, &["message"]));
  }
  if !message.is_string()
    && !message.is_number()
    && !message.is_bool()
    && (!message.is_object() || message.is_function())
  {
    let expected = "one of type string, object, number, or boolean";
    if !message.is_null() {
      return Err(check::invalid_type(ctx, "message", expected, &message));
    }
  }
  if check::truthy(&handle)? && !handle.is_function() {
    let message = "This handle type cannot be sent";
    return Err(coded(ctx, "TypeError", "ERR_INVALID_HANDLE_TYPE", message));
  }
  let is_advanced = own.borrow().advanced;
  let mut line = if is_advanced {
    let written = crate::node::v8::serdes::to_message(ctx, &message)?;
    let length = u32::try_from(written.len()).map_err(|_| rquickjs::Error::Unknown)?;
    [&length.to_be_bytes()[..], &written].concat()
  } else {
    let mut line = crate::json::stringify(ctx, &message)?.unwrap_or_else(|| b"null".to_vec());
    line.push(b'\n');
    line
  };
  let channel = own.borrow().handle.clone();
  let sent = channel.borrow().send_now(&line);
  if sent == line.len() {
    if let Some(callback) = callback.as_function() {
      queue(ctx, callback, &[Value::new_null(ctx.clone())])?;
    }
    return call.answer(true);
  }
  let rest = line.split_off(sent);
  let size = rest.len();
  own.borrow_mut().sending += size;
  needed(ctx, &own, true);
  let held = [own.clone().into_value(), callback.clone(), size.into_js(ctx)?];
  let done = native(ctx, "", 1, &held, |call| {
    let own: Own<'_> = call.held_as(0)?;
    own.borrow_mut().sending -= call.held_as::<usize>(2)?;
    needed(call.ctx(), &own, false);
    if call.held_ref(1).is_function() {
      return crate::utils::native::apply(&call.held(1), &call.undefined()?, &[call.arg(0)]);
    }
    call.undefined()
  })?;
  channel.borrow().send(rest, done);
  let waiting = own.borrow().sending;
  call.answer(waiting < MANY)
}

const DISCONNECT: Native = |call| {
  let ctx = call.ctx();
  let target = call.held_as::<Object<'_>>(0)?;
  let own = channel_of(&target)?.filter(|_| is(&target, "connected").unwrap_or(false));
  let Some(own) = own else {
    let thrown = coded(
      ctx,
      "Error",
      "ERR_IPC_DISCONNECTED",
      "IPC channel is already disconnected",
    );
    emit(&target, ("error", caught(ctx, thrown)?))?;
    return call.undefined();
  };
  gone(&target, &own)?;
  call.undefined()
};

/// What `subprocess.channel` is.
fn control<'js>(ctx: &Ctx<'js>, own: &Own<'js>) -> Result<Object<'js>> {
  let emitter: rquickjs::function::Constructor<'js> = crate::modules::events_namespace(ctx)?.get("EventEmitter")?;
  let control: Object<'js> = emitter.construct(())?;
  let hidden = own.clone().into_value();
  control.prop("_own", Property::from(hidden).writable())?;
  methods(
    &control,
    false,
    &[
      ("ref", 0, |call| {
        hold(&call, true)?;
        call.undefined()
      }),
      ("unref", 0, |call| {
        hold(&call, false)?;
        call.undefined()
      }),
      ("hasRef", 0, |call| {
        let own: Own<'_> = call.this().get::<Object<'_>>()?.get("_own")?;
        let has = own.borrow().handle.borrow().has_ref();
        call.answer(has)
      }),
    ],
  )?;
  accessor(&control, true, "fd", &[], |call| call.answer(3), None)?;
  Ok(control)
}

fn hold(call: &Call<'_, '_>, on: bool) -> Result<()> {
  let own: Own<'_> = call.this().get::<Object<'_>>()?.get("_own")?;
  own.borrow_mut().said = true;
  let handle = own.borrow().handle.clone();
  if on {
    handle.borrow().hold(call.ctx());
  } else {
    handle.borrow().let_go();
  }
  Ok(())
}

/// Give `target`, a child or the `process` of one, its end of a channel.
pub(in crate::node) fn open<'js>(target: &Object<'js>, end: Stream, is_parent: bool, advanced: bool) -> Result<()> {
  let ctx = target.ctx();
  net::namespace(ctx)?;
  let hears = native(ctx, "", 2, &[target.clone().into_value()], |call| {
    let target: Object<'_> = call.held_as(0)?;
    let Some(own) = channel_of(&target)? else {
      return call.undefined();
    };
    let detail = call.arg(1);
    match text_of(&call.arg(0))?.as_str() {
      "data" => came(&target, &own, Ref::of(&detail).bytes().unwrap_or_default())?,
      "end" | "error" if is(&target, "connected")? => {
        invoke(&target, "disconnect", &[])?;
      },
      "end" | "error" => gone(&target, &own)?,
      _ => {},
    }
    call.undefined()
  })?;
  let handle = net::over(ctx, end, hears)?;
  // What it says itself is counted: the reading alone is nothing to wait for
  // in the program that was forked, until somebody listens.
  if !is_parent {
    handle.borrow().let_go();
  }
  handle.borrow().read(ctx.clone(), true);
  let own = Class::instance(
    ctx.clone(),
    Channel {
      handle,
      advanced,
      part: Vec::new(),
      waiting: Vec::new(),
      is_parent,
      users: usize::from(is_parent),
      said: false,
      sending: 0,
      closed: false,
    },
  )?;
  target.prop("_channel", Property::from(own.clone()).writable().configurable())?;
  target.set("channel", control(ctx, &own)?)?;
  target.set("connected", true)?;
  let held = [target.clone().into_value()];
  for (name, length, body) in [("send", 4, send as Native), ("disconnect", 0, DISCONNECT)] {
    let method = native(ctx, name, length, &held, body)?;
    target.set(name, method)?;
  }
  // Somebody new may be who the messages waited for.
  let on: rquickjs::Function<'js> = target.get("on")?;
  let listens = |event: &str, body: Native| -> Result<()> {
    let listener = native(ctx, "", 1, &held, body)?;
    on.call::<_, Value<'js>>((rquickjs::function::This(target.clone()), event, listener))
      .map(drop)
  };
  listens("newListener", |call| {
    let target: Object<'_> = call.held_as(0)?;
    let name = call.arg(0);
    let is_ours = name.is_string() && matches!(text_of(&name)?.as_str(), "message" | "disconnect");
    let Some(own) = channel_of(&target)?.filter(|_| is_ours) else {
      return call.undefined();
    };
    if !own.borrow().is_parent {
      needed(call.ctx(), &own, true);
    }
    tick(
      call.ctx(),
      |ctx, args| {
        let target: Object<'_> = args[0].to_value(ctx).get()?;
        let Some(own) = channel_of(&target)? else { return Ok(()) };
        let waiting = std::mem::take(&mut own.borrow_mut().waiting);
        waiting.into_iter().try_for_each(|message| deliver(&target, message))
      },
      &[Ref::of(target.as_value())],
    )?;
    call.undefined()
  })?;
  if !is_parent {
    listens("removeListener", |call| {
      let target: Object<'_> = call.held_as(0)?;
      let name = call.arg(0);
      let is_ours = name.is_string() && matches!(text_of(&name)?.as_str(), "message" | "disconnect");
      if let Some(own) = channel_of(&target)?.filter(|_| is_ours) {
        needed(call.ctx(), &own, false);
      }
      call.undefined()
    })?;
  }
  Ok(())
}
