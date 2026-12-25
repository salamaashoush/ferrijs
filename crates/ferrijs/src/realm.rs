//! What a realm looks like before any script runs: which globals exist,
//! and whether the language's own escape hatches are open.
//!
//! `QuickJS` picks its intrinsics at context creation, but the one that
//! matters most for a sandbox -- `eval` -- cannot be dropped there
//! without also losing the host's ability to evaluate source (every
//! `ctx.eval` and every module declaration goes through the same
//! internal). So the lockdown happens after the realm is built: the
//! constructors that compile source at runtime are replaced with ones
//! that throw, and the replacement covers every path to them, since
//! `Function.prototype.constructor` is reachable from any function and
//! the async and generator constructors are separate objects.

use ferrijs_std::utils::native::{Call, Native, class, constructible, native};
use ferrijs_std::utils::raw::Ref;
use rand::RngExt as _;
use rquickjs::{Ctx, Function, IntoJs as _, Object, Value, function::Constructor, object::Property};

/// How the realm is shaped after the extensions install.
// Four independent boolean toggles; turning each into a two-variant enum
// would add caller boilerplate without ruling out any invalid state.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub struct RealmOptions {
  /// Whether `eval`, `new Function` and the async / generator function
  /// constructors compile source. Off, each throws an `EvalError`;
  /// modules and the host's own evaluation are unaffected.
  pub eval: bool,
  /// Freeze the standard intrinsics (`Object.prototype`,
  /// `Array.prototype`, ...) so a script cannot change what another
  /// script in the same realm sees. Off by default: it breaks code that
  /// patches a prototype, which some libraries do on load.
  pub freeze_intrinsics: bool,
  /// Globals to delete after everything installed, by name: a host that
  /// wants no `fetch`, or no `WeakRef`, names it here rather than
  /// re-implementing the install that added it.
  pub remove_globals: Vec<String>,
  /// The globals there are beside those of the language itself (`Object`, `Map`,
  /// `Math`, ...), by name. Every other one is deleted after everything installed,
  /// so that one a later version adds is not there until a host names it.
  ///
  /// `None` leaves all there are. `Some(vec![])` leaves the language alone.
  pub only_globals: Option<Vec<String>>,
  /// Quantise every clock a script can read (`Date.now()`, `new Date()`,
  /// `performance.now()`, `process.hrtime()`) to this resolution. A
  /// high-resolution clock is the instrument of a timing side channel;
  /// coarsening it is what browsers and workerd do for code they do not
  /// trust. `None` leaves the clocks precise.
  pub clock_resolution: Option<std::time::Duration>,
  /// Install the heavier standard-library globals (the streams, `Buffer`,
  /// `crypto`, `URL`, the text codecs, `performance`, `FormData`) on
  /// first read instead of at build: see [`ferrijs_std::init_lazy`]. A
  /// realm that runs one short script pays only for what it touches.
  ///
  /// Off, everything installs at build, before any script runs. The
  /// difference a script can see: until first read, each such global is
  /// an accessor rather than a data property, and an install that runs
  /// late sees whatever the script did to the realm by then.
  pub lazy_globals: bool,
  /// Hold a `QuickJS` small-block arena (4 KiB) open wherever the realm is
  /// seen to build and free the same one over and over, whichever of its own
  /// objects or a host's bindings brought that about. At most 256 KiB a realm,
  /// and nothing where it does not happen. Turn off where the least memory
  /// matters more than the time of a repeated run.
  pub pin_arenas: bool,
}

impl RealmOptions {
  /// Minimal-footprint realm configuration (`lazy_globals: true`,
  /// `pin_arenas: false`) for high-density micro-realms.
  #[must_use]
  pub fn minimal() -> Self {
    Self {
      lazy_globals: true,
      pin_arenas: false,
      ..Self::default()
    }
  }
}

impl Default for RealmOptions {
  fn default() -> Self {
    Self {
      eval: true,
      freeze_intrinsics: false,
      remove_globals: Vec::new(),
      only_globals: None,
      clock_resolution: None,
      lazy_globals: true,
      pin_arenas: true,
    }
  }
}

/// Replace `Math.random`, which the engine seeds from the microsecond
/// clock as it makes the realm: realms made in the same microsecond, as
/// a test runner's workers starting together are, draw the same numbers.
/// The replacement draws from the thread's generator, which the
/// operating system seeds. Runs first, so every install sees it.
///
/// # Errors
///
/// Propagates the property write.
pub fn seed_random(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  let math: Object<'_> = ctx.globals().get("Math")?;
  let random = Function::new(ctx.clone(), || rand::rng().random::<f64>())?.with_name("random")?;
  math.prop("random", Property::from(random).writable().configurable())
}

/// Give `Date` the host's wall clock. QuickJS reads it on Windows through
/// `GetSystemTime`, which moves in 15.6 ms steps, so `Date.now()` lagged
/// the time a host-side value (a response's `startTime`) was stamped
/// with; Node's is exact to the millisecond. Elsewhere QuickJS already
/// asks `gettimeofday`, and this does nothing.
///
/// # Errors
///
/// Propagates the install.
pub fn precise_date(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  if !cfg!(windows) {
    return Ok(());
  }
  let now = native(ctx, "now", 0, &[], |call| {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    call.answer(now.map_or(0.0, |since| (since.as_secs_f64() * 1000.0).floor()))
  })?;
  replace_date(ctx, now.into_value())
}

/// `Date` replaced by a constructor that reads "now" from `now` and shares the
/// real prototype, so that a `Date` the host makes (a file's `mtime`) is still
/// an instance of it.
fn replace_date<'js>(ctx: &Ctx<'js>, now: Value<'js>) -> rquickjs::Result<()> {
  let real: Object<'js> = ctx.globals().get("Date")?;
  let prototype: Object<'js> = real.get("prototype")?;
  let held = [real.clone().into_value(), now.clone()];
  let date = class(ctx, "Date", 7, &prototype, &held, |call| {
    const REAL: usize = 1;
    const NOW: usize = 2;
    let of_now = || call.held_ref(NOW).call(call.engine().undefined().by_ref(), &[]);
    if call.this_ref().is_undefined() || !call.this_ref().is_function() {
      let made = call.held_ref(REAL).construct(&[of_now()?.by_ref()])?;
      let text = made.by_ref().get(call.engine().key("toString")?.id())?;
      return Ok(call.give(text.by_ref().call(made.by_ref(), &[])?));
    }
    let made = if call.count() == 0 {
      call
        .held_ref(REAL)
        .construct_as(call.this_ref(), &[of_now()?.by_ref()])?
    } else {
      call.held_ref(REAL).construct_as(call.this_ref(), &call.refs(0))?
    };
    Ok(call.give(made))
  })?;
  for (name, value) in [("now", now), ("parse", real.get("parse")?), ("UTC", real.get("UTC")?)] {
    date.prop(name, hidden(value))?;
  }
  prototype.prop("constructor", hidden(date.clone()))?;
  ctx.globals().prop("Date", hidden(date))
}

/// A property as the language's own are: there, but not listed.
fn hidden<T>(value: T) -> Property<T> {
  Property::from(value).writable().configurable()
}

/// Apply the lockdown. Runs last at realm creation, after every
/// extension, so nothing installed afterwards can undo it.
///
/// # Errors
///
/// Propagates the property writes.
pub fn lockdown(ctx: &Ctx<'_>, options: &RealmOptions) -> rquickjs::Result<()> {
  if let Some(resolution) = options.clock_resolution {
    tame_clocks(ctx, resolution.as_secs_f64() * 1000.0)?;
  }
  if !options.eval {
    refuse_eval(ctx)?;
  }
  for name in &options.remove_globals {
    let globals = ctx.globals();
    if globals.contains_key(name.as_str())? {
      globals.remove(name.as_str())?;
    }
  }
  if options.freeze_intrinsics {
    freeze_intrinsics(ctx)?;
  }
  Ok(())
}

/// The names on the global object.
pub(crate) fn own_names(ctx: &Ctx<'_>) -> rquickjs::Result<Vec<String>> {
  let all = rquickjs::Filter::new().string();
  ctx.globals().own_keys::<String>(all).collect()
}

/// Delete each global that is neither one of `language` nor of `only`.
pub(crate) fn keep_only(ctx: &Ctx<'_>, language: &[String], only: &[String]) -> rquickjs::Result<()> {
  // The engine has it, and the language does not.
  const OF_THE_WEB: &str = "queueMicrotask";
  for name in own_names(ctx)? {
    let is_kept = only.contains(&name) || (language.contains(&name) && name != OF_THE_WEB);
    if !is_kept {
      ctx.globals().remove(name.as_str())?;
    }
  }
  Ok(())
}

/// The prototypes of the functions that no name in the language leads to: only
/// syntax makes one, so one of each is made with it.
fn unnamed_kinds<'js>(ctx: &Ctx<'js>) -> rquickjs::Result<[Object<'js>; 3]> {
  let made: Vec<Object<'js>> = ctx.eval("[async function () {}, function* () {}, async function* () {}]")?;
  let mut kinds = made.iter().filter_map(Object::get_prototype);
  match (kinds.next(), kinds.next(), kinds.next()) {
    (Some(asynchronous), Some(generator), Some(both)) => Ok([asynchronous, generator, both]),
    _ => Err(rquickjs::Error::Unknown),
  }
}

/// Replace every runtime compiler with a thrower. `Function` itself is
/// replaced on the global and as `Function.prototype.constructor` (the
/// route from any existing function), and the three constructors that
/// are only reachable through a prototype get the same treatment.
fn refuse_eval(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  const REFUSE: Native = |call| {
    let what: String = call.held_as(0)?;
    let message = format!("{what} is not available: this realm was created without eval");
    let class: Constructor<'_> = call.ctx().globals().get("EvalError")?;
    let error: Value<'_> = class.construct((message,))?;
    Err(call.ctx().throw(error))
  };
  let globals = ctx.globals();
  let of_functions: Object<'_> = globals.get::<_, Object<'_>>("Function")?.get("prototype")?;
  let [asynchronous, generator, both] = unnamed_kinds(ctx)?;
  for (name, prototype) in [
    ("Function", &of_functions),
    ("AsyncFunction", &asynchronous),
    ("GeneratorFunction", &generator),
    ("AsyncGeneratorFunction", &both),
  ] {
    let refuse = native(ctx, name, 0, &[name.into_js(ctx)?], REFUSE)?;
    constructible(&refuse);
    refuse.prop("prototype", Property::from(prototype.clone()).writable())?;
    prototype.prop("constructor", hidden(refuse.clone()))?;
    if name == "Function" {
      globals.prop("Function", hidden(refuse))?;
    }
  }
  let refuse = native(ctx, "eval", 0, &["eval".into_js(ctx)?], REFUSE)?;
  globals.prop("eval", hidden(refuse))
}

/// `ms`, in whole multiples of the resolution.
fn floored(ms: f64, resolution: f64) -> f64 {
  (ms / resolution).floor() * resolution
}

/// `owner.now`, by way of `floor`.
fn tamed<'js>(owner: &Object<'js>, resolution: &Value<'js>, floor: Native) -> rquickjs::Result<Function<'js>> {
  let held = [owner.get("now")?, owner.clone().into_value(), resolution.clone()];
  native(owner.ctx(), "now", 0, &held, floor)
}

/// `process.hrtime.bigint()` in multiples of the resolution: whole nanoseconds, of
/// which there are fewer than 2^63 for 292 years. The function holds the clock and
/// the resolution.
fn tamed_nanos(call: &Call<'_, '_>) -> rquickjs::Result<i64> {
  let now = call.held_ref(0).call(call.engine().undefined().by_ref(), &[])?;
  let now = now.into_value(call.ctx());
  let now = now.into_big_int().ok_or(rquickjs::Error::Unknown)?.to_i64()?;
  #[allow(clippy::cast_possible_truncation)] // A resolution past 292 years stops the clock.
  let step = ((call.held_as::<f64>(1)? * 1e6).round() as i64).max(1);
  Ok(now - now % step)
}

/// Replace every clock with one that answers in multiples of the resolution, in
/// milliseconds: `Date`, `performance.now` and `process.hrtime`.
fn tame_clocks(ctx: &Ctx<'_>, resolution: f64) -> rquickjs::Result<()> {
  // The clock, what it is called on and the resolution.
  const FLOORED: Native = |call| {
    let now = call.held_ref(0).call(call.held_ref(1), &[])?;
    let now = now.by_ref().as_number().unwrap_or(f64::NAN);
    call.answer(floored(now, call.held_as(2)?))
  };
  let globals = ctx.globals();
  let resolution = Value::new_number(ctx.clone(), resolution);
  let date: Object<'_> = globals.get("Date")?;
  replace_date(ctx, tamed(&date, &resolution, FLOORED)?.into_value())?;
  let performance: Value<'_> = globals.get("performance")?;
  if let Some(performance) = performance.as_object()
    && performance.get::<_, Value<'_>>("now")?.is_function()
  {
    performance.prop("now", hidden(tamed(performance, &resolution, FLOORED)?))?;
  }
  let process: Value<'_> = globals.get("process")?;
  let Some(process) = process.as_object() else {
    return Ok(());
  };
  let real: Value<'_> = process.get("hrtime")?;
  if !real.is_function() {
    return Ok(());
  }
  let held = [real.get::<Object<'_>>()?.get("bigint")?, resolution.clone()];
  let tamed = native(ctx, "hrtime", 1, &held, |call| {
    const SECOND: i64 = 1_000_000_000;
    let now = tamed_nanos(&call)?;
    let (mut seconds, mut nanos) = (now / SECOND, now % SECOND);
    let before: Value<'_> = call.arg(0);
    if let Some(before) = before.as_array() {
      seconds -= before.get::<i64>(0)?;
      nanos -= before.get::<i64>(1)?;
      if nanos < 0 {
        seconds -= 1;
        nanos += SECOND;
      }
    }
    call.answer(vec![seconds, nanos])
  })?;
  let whole = native(ctx, "bigint", 0, &held, |call| {
    let now = tamed_nanos(&call)?;
    call.answer(rquickjs::BigInt::from_i64(call.ctx().clone(), now)?)
  })?;
  tamed.set("bigint", whole)?;
  process.prop("hrtime", hidden(tamed))
}

/// Deep-freeze the intrinsics a program can reach from `globalThis`
/// without naming a host global. The walk is by value, not by name, so
/// it covers the prototypes behind the constructors too.
fn freeze_intrinsics(ctx: &Ctx<'_>) -> rquickjs::Result<()> {
  const ROOTS: &[&str] = &[
    "Object",
    "Function",
    "Array",
    "Number",
    "Boolean",
    "String",
    "Symbol",
    "Date",
    "Promise",
    "RegExp",
    "Error",
    "EvalError",
    "RangeError",
    "ReferenceError",
    "SyntaxError",
    "TypeError",
    "URIError",
    "JSON",
    "Math",
    "Reflect",
    "Map",
    "Set",
    "WeakMap",
    "WeakSet",
    "ArrayBuffer",
    "DataView",
    "Int8Array",
    "Uint8Array",
    "Uint8ClampedArray",
    "Int16Array",
    "Uint16Array",
    "Int32Array",
    "Uint32Array",
    "Float32Array",
    "Float64Array",
    "BigInt",
    "BigInt64Array",
    "BigUint64Array",
  ];
  let globals = ctx.globals();
  let mut left: Vec<Value<'_>> = Vec::with_capacity(256);
  for name in ROOTS {
    left.push(globals.get(*name)?);
  }
  left.extend(unnamed_kinds(ctx)?.map(Object::into_value));
  let list = rquickjs::Array::new(ctx.clone())?;
  let values: Function<'_> = list.as_object().get(rquickjs::atom::PredefinedAtom::SymbolIterator)?;
  let iterator: Object<'_> = values.call((rquickjs::function::This(list),))?;
  left.extend(iterator.get_prototype().map(Object::into_value));

  let object: Object<'_> = globals.get("Object")?;
  let (freeze, describe): (Function<'_>, Function<'_>) =
    (object.get("freeze")?, object.get("getOwnPropertyDescriptor")?);
  let mut seen = std::collections::HashSet::new();
  while let Some(value) = left.pop() {
    let Some(object) = value.as_object() else { continue };
    if !seen.insert(Ref::of(&value).address()) {
      continue;
    }
    freeze.call::<_, ()>((value.clone(),))?;
    for name in object.own_keys::<rquickjs::Atom<'_>>(rquickjs::Filter::new().string().symbol()) {
      let own: Option<Object<'_>> = describe.call((value.clone(), name?.to_value()?))?;
      for part in ["value", "get", "set"] {
        if let Some(own) = &own {
          left.push(own.get(part)?);
        }
      }
    }
    left.extend(object.get_prototype().map(Object::into_value));
  }
  Ok(())
}

/// Whether `globalThis` has a property called `name`.
pub fn has_global(ctx: &Ctx<'_>, name: &str) -> bool {
  ctx.globals().get::<_, Value<'_>>(name).is_ok_and(|v| !v.is_undefined())
}

/// `globalThis` as an object, for callers that want to inspect it.
#[must_use]
pub fn globals<'js>(ctx: &Ctx<'js>) -> Object<'js> {
  ctx.globals()
}
