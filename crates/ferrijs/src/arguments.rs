//! What `#[ferrijs::methods]` reads the arguments of a call with. Each is read together
//! with its name, so that one which does not fit is told from the others:
//! `value: expected string, got number`.

use std::marker::PhantomData;

use rquickjs::function::{FromParam, Opt, ParamRequirement, Params, ParamsAccessor};
use rquickjs::{Ctx, Error, FromJs, IntoJs, Promise, Result, Value};

use crate::value::type_error;

/// The arguments of a call, read one after the other.
pub struct Arguments<'a, 'js> {
  left: ParamsAccessor<'a, 'js>,
  given: usize,
}

impl<'a, 'js> Arguments<'a, 'js> {
  /// # Errors
  ///
  /// When there are more than a function that says it is exhaustive takes.
  pub fn new(params: Params<'a, 'js>, needs: &ParamRequirement) -> Result<Self> {
    let given = params.len();
    if needs.is_exhaustive() && given > needs.max() {
      let expected = needs.max();
      return Err(Error::TooManyArgs { expected, given });
    }
    Ok(Self {
      left: params.access(),
      given,
    })
  }

  fn next(&mut self) -> Value<'js> {
    if self.left.is_empty() {
      Value::new_undefined(self.left.ctx().clone())
    } else {
      self.left.arg()
    }
  }

  fn read<T: FromJs<'js>>(&mut self, value: Value<'js>, name: &str) -> Result<T> {
    let raw = value.as_raw();
    T::from_js(self.left.ctx(), value).map_err(|error| {
      // SAFETY: an argument belongs to whoever made the call until that returns, and what
      // `value` had was a reference of its own.
      #[allow(unsafe_code)]
      let value = unsafe {
        let ctx = self.left.ctx();
        Value::from_raw(ctx.clone(), rquickjs::qjs::JS_DupValue(ctx.as_raw().as_ptr(), raw))
      };
      self.refuse(error, &value, name, std::any::type_name::<T>())
    })
  }

  #[cold]
  fn refuse(&self, error: Error, value: &Value<'js>, name: &str, ty: &str) -> Error {
    let ctx = self.left.ctx();
    let place = self.given.saturating_sub(self.left.len());
    let name = if name.is_empty() {
      format!("argument {place}")
    } else {
      name.to_owned()
    };
    misfit(ctx, error, value, &name, ty)
  }
}

/// `typeof`, but `null` where an object was asked for, as Playwright has it.
fn kind_of(value: &Value<'_>, expected: &str) -> &'static str {
  match kind_named(value.type_name()) {
    "object" if value.is_null() && expected == "object" => "null",
    kind => kind,
  }
}

/// `typeof` of what the engine's bindings call `name`.
fn kind_named(name: &str) -> &'static str {
  match name {
    "undefined" | "uninitialized" => "undefined",
    "bool" => "boolean",
    "int" | "float" => "number",
    "string" => "string",
    "symbol" => "symbol",
    "big_int" => "bigint",
    "function" | "constructor" => "function",
    _ => "object",
  }
}

/// `ty`, where that is a number, or the float it was read as.
fn innermost_number(ty: &str) -> &str {
  if matches!(shown(ty), "integer") { ty } else { "f64" }
}

/// What a script knows a Rust type by. That of a class is its name.
fn shown(to: &str) -> &str {
  match to {
    "f32" | "f64" | "float" => "float",
    "i8" | "i16" | "i32" | "i64" | "isize" | "u8" | "u16" | "u32" | "u64" | "usize" | "int" => "integer",
    "bool" => "boolean",
    "big_int" => "bigint",
    other => other,
  }
}

/// `error`, which came of reading `value` as a `ty`, as one that says what is wrong with
/// `name`.
///
/// One that something else threw is left as it is, but for a `TypeError` that starts with
/// "expected", which is how a conversion of a host's own says the same.
fn misfit<'js>(ctx: &Ctx<'js>, error: Error, value: &Value<'js>, name: &str, ty: &str) -> Error {
  let (from, to, message) = match error {
    Error::FromJs { from, to, message } => (from, to, message.filter(|message| !message.is_empty())),
    Error::Exception => return named(ctx, value, name),
    other => return other,
  };
  // The bindings read a small integer as a larger type first, and then see that it does
  // not fit, which they say of the larger type.
  if let Some(number) = value.as_number().filter(|_| matches!(from, "i32" | "f64")) {
    return type_error(ctx, format!("{name}: expected {to}, got {number}"));
  }
  // They read a large integer as a float, and say that of one that is no number at all.
  let innermost = ty.trim_end_matches('>').rsplit(['<', ':', ' ']).next().unwrap_or(ty);
  let expected = shown(if to == "f64" { innermost_number(innermost) } else { to });
  let is_itself = from.eq_ignore_ascii_case(value.type_name());
  let (what, got) = if is_itself {
    (String::new(), kind_of(value, expected))
  } else {
    (" in it".to_owned(), kind_named(from))
  };
  let more = message.map_or_default(|message| format!(": {message}"));
  type_error(ctx, format!("{name}: expected {expected}{what}, got {got}{more}"))
}

fn named<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Error {
  let thrown = ctx.catch();
  let message = thrown.as_exception().and_then(|exception| {
    let is_type_error = exception.get::<_, String>("name").is_ok_and(|name| name == "TypeError");
    exception.message().filter(|_| is_type_error)
  });
  match message.filter(|message| message.starts_with("expected ")) {
    Some(message) => type_error(ctx, format!("{name}: {message}, got {}", kind_of(value, ""))),
    None => ctx.throw(thrown),
  }
}

/// A parameter of type `T`. Which of the traits below has its methods is up to what `T` is:
/// the compiler looks through references until one fits, the first of them first.
pub struct Argument<T>(PhantomData<T>);

impl<T> Argument<T> {
  #[must_use]
  #[allow(clippy::new_without_default)]
  pub const fn new() -> Self {
    Self(PhantomData)
  }
}

/// A list, whose items are told apart.
pub trait TakeList<'js, T> {
  fn needs(&self) -> ParamRequirement {
    ParamRequirement::single()
  }

  /// # Errors
  ///
  /// When it is no list, or an item does not fit.
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<Vec<T>>;
}

impl<'js, T: FromJs<'js>> TakeList<'js, T> for &Argument<Vec<T>> {
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<Vec<T>> {
    let value = from.next();
    let list: rquickjs::Array<'js> = from.read(value, name)?;
    let item = |(index, item): (usize, Result<Value<'js>>)| from.read(item?, &format!("{name}[{index}]"));
    list.iter().enumerate().map(item).collect()
  }
}

/// One that may be left out.
pub trait TakeOptional<'js, T> {
  fn needs(&self) -> ParamRequirement {
    ParamRequirement::optional()
  }

  /// # Errors
  ///
  /// When one was given that does not fit.
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<Opt<T>>;
}

impl<'js, T: FromJs<'js>> TakeOptional<'js, T> for &Argument<Opt<T>> {
  #[inline]
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<Opt<T>> {
    if from.left.is_empty() {
      return Ok(Opt(None));
    }
    let value = from.next();
    from.read(value, name).map(|value| Opt(Some(value)))
  }
}

/// Any other value. One that is left out is `undefined`, as it is to a function in a script.
pub trait TakeValue<'js, T> {
  fn needs(&self) -> ParamRequirement {
    ParamRequirement::single()
  }

  /// # Errors
  ///
  /// When it does not fit.
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<T>;
}

impl<'js, T: FromJs<'js>> TakeValue<'js, T> for &&Argument<T> {
  #[inline]
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<T> {
    let value = from.next();
    from.read(value, name)
  }
}

/// What reads the call as it likes: the context, `this`, options, the place of the call.
pub trait TakeParam<'js, T> {
  fn needs(&self) -> ParamRequirement;

  /// # Errors
  ///
  /// Its own.
  fn take(&self, from: &mut Arguments<'_, 'js>, name: &str) -> Result<T>;
}

impl<'js, T: FromParam<'js>> TakeParam<'js, T> for Argument<T> {
  fn needs(&self) -> ParamRequirement {
    T::param_requirement()
  }

  #[inline]
  fn take(&self, from: &mut Arguments<'_, 'js>, _name: &str) -> Result<T> {
    let expected = T::param_requirement().min();
    if from.left.len() < expected {
      let given = from.left.len();
      return Err(Error::MissingArgs { expected, given });
    }
    T::from_param(&mut from.left)
  }
}

/// What an `async` method answers when its arguments do not fit: a promise is rejected
/// with that, as Web IDL has it, and nothing is thrown at the call.
///
/// # Errors
///
/// When what was thrown is not for a script to catch, such as the end of the process.
#[cold]
pub fn rejected<'js>(ctx: &Ctx<'js>, error: Error) -> Result<Value<'js>> {
  if !matches!(error, Error::Exception) {
    let failed = std::future::ready(Err::<(), Error>(error));
    return rquickjs::promise::Promised(failed).into_js(ctx);
  }
  let thrown = ctx.catch();
  // SAFETY: a live value, only looked at.
  #[allow(unsafe_code)]
  let ends_script = unsafe { rquickjs::qjs::JS_IsUncatchableError(thrown.as_raw()) };
  if ends_script {
    return Err(ctx.throw(thrown));
  }
  let (promise, _, reject) = Promise::new(ctx)?;
  reject.call::<_, ()>((thrown,))?;
  Ok(promise.into_value())
}
