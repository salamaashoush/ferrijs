//! Moving a terminal's cursor: the functions, and `Readline` of the promises.

use std::fmt::Write as _;

use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{Class, Ctx, JsLifetime, Object, Promise, Result, Value};

use crate::node::net::args::invoke;
use crate::node::{check, coded};
use crate::uncaught::tick;
use crate::utils::native::{Call, Native, apply, methods};
use crate::utils::raw::{Engine, Ref};

const LINE_BEFORE: &str = "\x1b[1K";
const LINE_AFTER: &str = "\x1b[0K";
const LINE: &str = "\x1b[2K";
const SCREEN_BELOW: &str = "\x1b[0J";

const LEAST: f64 = -9_007_199_254_740_991.0;

fn text<'js>(ctx: &Ctx<'js>, text: &str) -> Result<Value<'js>> {
  rquickjs::String::from_str(ctx.clone(), text).map(rquickjs::String::into_value)
}

/// Where columns and rows are counted from 0, and the terminal counts from 1.
fn to(x: f64, y: Option<f64>) -> String {
  match y {
    Some(y) => format!("\x1b[{};{}H", y + 1.0, x + 1.0),
    None => format!("\x1b[{}G", x + 1.0),
  }
}

fn by(dx: f64, dy: f64) -> String {
  let mut data = String::new();
  for (count, back, forth) in [(dx, 'D', 'C'), (dy, 'A', 'B')] {
    if count < 0.0 {
      let _ = write!(data, "\x1b[{}{back}", -count);
    } else if count > 0.0 {
      let _ = write!(data, "\x1b[{count}{forth}");
    }
  }
  data
}

fn line(direction: f64) -> &'static str {
  if direction < 0.0 {
    LINE_BEFORE
  } else if direction > 0.0 {
    LINE_AFTER
  } else {
    LINE
  }
}

/// `stream.write(data, callback)`, or only the callback where there is nothing to do.
fn send<'js>(call: &Call<'_, 'js>, data: Option<&str>, callback: Value<'js>) -> Result<Value<'js>> {
  let (ctx, stream) = (call.ctx(), call.arg(0));
  if let Some(data) = data
    && let Some(stream) = stream.as_object()
  {
    return invoke(stream, "write", &[text(ctx, data)?, callback]);
  }
  if callback.is_function() {
    let null = Engine::new(ctx).null();
    tick(
      ctx,
      |ctx, args| {
        let nothing = Value::new_undefined(ctx.clone());
        apply(&args[0].to_value(ctx), &nothing, &[args[1].to_value(ctx)]).map(drop)
      },
      &[Ref::of(&callback), null.by_ref()],
    )?;
  }
  call.answer(true)
}

fn callback<'js>(call: &Call<'_, 'js>, index: usize) -> Result<Value<'js>> {
  let callback = call.arg(index);
  if !callback.is_undefined() {
    check::function(call.ctx(), &callback, "callback")?;
  }
  Ok(callback)
}

fn not_nan(ctx: &Ctx<'_>, name: &str, value: &Value<'_>) -> Result<Option<f64>> {
  match value.as_number() {
    Some(number) if number.is_nan() => Err(check::invalid_value(ctx, "TypeError", name, value, "is invalid")),
    number => Ok(number),
  }
}

const FUNCTIONS: &[(&str, i32, Native)] = &[
  ("clearLine", 3, |call| {
    let callback = callback(&call, 2)?;
    send(&call, Some(line(call.arg(1).as_number().unwrap_or_default())), callback)
  }),
  ("clearScreenDown", 2, |call| {
    let callback = callback(&call, 1)?;
    send(&call, Some(SCREEN_BELOW), callback)
  }),
  ("cursorTo", 4, |call| {
    let ctx = call.ctx();
    let mut callback = callback(&call, 3)?;
    let mut y = call.arg(2);
    if y.is_function() {
      callback = y;
      y = Value::new_undefined(ctx.clone());
    }
    let (x, y) = (not_nan(ctx, "x", &call.arg(1))?, not_nan(ctx, "y", &y)?);
    match (x, y) {
      (Some(x), y) => send(&call, Some(&to(x, y)), callback),
      (None, Some(_)) if call.arg(0).is_object() => {
        let message = "Cannot set cursor row without setting its column";
        Err(coded(ctx, "TypeError", "ERR_INVALID_CURSOR_POS", message))
      },
      (None, _) => send(&call, None, callback),
    }
  }),
  ("moveCursor", 4, |call| {
    let callback = callback(&call, 3)?;
    let [dx, dy] = [1, 2].map(|index| call.arg(index).as_number().unwrap_or_default());
    let data = by(dx, dy);
    send(&call, Some(data.as_str()).filter(|data| !data.is_empty()), callback)
  }),
];

/// `Readline` of `node:readline/promises`: gathers what to do until `commit`.
#[derive(Trace, JsLifetime)]
#[rquickjs::class(rename = "Readline")]
struct Readline<'js> {
  stream: Object<'js>,
  is_eager: bool,
  waiting: String,
}

type This1<'js> = This<Class<'js, Readline<'js>>>;

impl<'js> Readline<'js> {
  fn add(this: This1<'js>, data: &str) -> Result<Class<'js, Self>> {
    let mut own = this.0.borrow_mut();
    if own.is_eager {
      let ctx = this.0.ctx();
      let data = text(ctx, data)?;
      tick(
        ctx,
        |ctx, args| invoke(&args[0].to_value(ctx).get()?, "write", &[args[1].to_value(ctx)]).map(drop),
        &[Ref::of(own.stream.as_value()), Ref::of(&data)],
      )?;
    } else {
      own.waiting.push_str(data);
    }
    drop(own);
    Ok(this.0)
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Readline<'js> {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'js>, stream: Value<'js>, options: Opt<Value<'js>>) -> Result<Self> {
    if !crate::node::streams::can_write(&ctx, &stream)? {
      return Err(check::invalid_type(&ctx, "stream", "an instance of Writable", &stream));
    }
    let mut is_eager = false;
    if let Some(options) = options.0.as_ref().and_then(Value::as_object) {
      let given: Value<'js> = options.get("autoCommit")?;
      if !given.is_undefined() && !given.is_null() {
        is_eager = check::boolean(&ctx, &given, "options.autoCommit")?;
      }
    }
    Ok(Self {
      stream: stream.get()?,
      is_eager,
      waiting: String::new(),
    })
  }

  fn cursor_to(this: This1<'js>, ctx: Ctx<'js>, x: Opt<Value<'js>>, y: Opt<Value<'js>>) -> Result<Class<'js, Self>> {
    let given = |value: Opt<Value<'js>>| value.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    let x = check::integer(&ctx, &given(x), "x", LEAST)?;
    let y = given(y);
    let y = if y.is_undefined() || y.is_null() {
      None
    } else {
      Some(check::integer(&ctx, &y, "y", LEAST)?)
    };
    Self::add(this, &to(x, y))
  }

  fn move_cursor(this: This1<'js>, ctx: Ctx<'js>, dx: Value<'js>, dy: Value<'js>) -> Result<Class<'js, Self>> {
    if !check::truthy(&dx)? && !check::truthy(&dy)? {
      return Ok(this.0);
    }
    let dx = check::integer(&ctx, &dx, "dx", LEAST)?;
    let dy = check::integer(&ctx, &dy, "dy", LEAST)?;
    Self::add(this, &by(dx, dy))
  }

  fn clear_line(this: This1<'js>, ctx: Ctx<'js>, dir: Opt<Value<'js>>) -> Result<Class<'js, Self>> {
    let dir = dir.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    check::integer(&ctx, &dir, "dir", LEAST)?;
    let direction = check::between(&ctx, &dir, "dir", -1.0, 1.0)?;
    Self::add(this, line(direction))
  }

  fn clear_screen_down(this: This1<'js>) -> Result<Class<'js, Self>> {
    Self::add(this, SCREEN_BELOW)
  }

  fn commit(this: This1<'js>, ctx: Ctx<'js>) -> Result<Promise<'js>> {
    let (promise, resolve, _) = Promise::new(&ctx)?;
    let (stream, waiting) = {
      let mut own = this.0.borrow_mut();
      (own.stream.clone(), std::mem::take(&mut own.waiting))
    };
    invoke(&stream, "write", &[text(&ctx, &waiting)?, resolve.into_value()])?;
    Ok(promise)
  }

  fn rollback(this: This1<'js>) -> Class<'js, Self> {
    this.0.borrow_mut().waiting.clear();
    this.0
  }
}

pub(super) fn define(module: &Object<'_>, promises: &Object<'_>) -> Result<()> {
  methods(module, true, FUNCTIONS)?;
  Class::<Readline<'_>>::define(promises)
}
