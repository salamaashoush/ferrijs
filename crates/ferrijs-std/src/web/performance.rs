//! `performance`: High Resolution Time, User Timing and the Performance Timeline, with
//! the answers of Node 27.
//!
//! `now()` reads a monotonic [`Instant`], never the wall clock, which can go backwards
//! while something is measured. The wall clock is in `timeOrigin` alone.
//! [`monotonic_base`] is also what `process.hrtime` counts from, so the two can be
//! compared.
//!
//! [`PerformanceObserver`](super::performance_observer) hears of marks and measures.
//! There is no resource timing, and no `nodeTiming` or `eventLoopUtilization`. As in
//! Node nothing is evicted: a program that marks in a loop has to call `clearMarks`.

use std::time::Instant;

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{Class, Coerced, Ctx, FromJs as _, JsLifetime, Object, Result, Value};

use super::performance_observer;
use crate::exceptions::{DOMException, DOMExceptionName};
use crate::node::{check, coded};
use crate::stream_web::show;

/// Monotonic base for `performance.now()`, and the wall-clock instant it
/// corresponds to (`performance.timeOrigin`). Both are fixed at first
/// use, which is process start for any real session.
static PROCESS_START: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
static TIME_ORIGIN: std::sync::LazyLock<f64> = std::sync::LazyLock::new(|| {
  // Touch the monotonic base first so the two are taken together.
  let _ = *PROCESS_START;
  std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
});

/// The process-wide monotonic origin. `process.hrtime` counts from this
/// too, so a script can line its readings up against `performance.now()`.
#[must_use]
pub fn monotonic_base() -> Instant {
  *PROCESS_START
}

/// `performance.now()` in fractional milliseconds.
#[must_use]
pub fn now_ms() -> f64 {
  PROCESS_START.elapsed().as_secs_f64() * 1000.0
}

/// `performance.timeOrigin`: Unix-epoch milliseconds at the monotonic
/// base.
#[must_use]
pub fn time_origin_ms() -> f64 {
  *TIME_ORIGIN
}

pub(super) const MARK: &str = "mark";
pub(super) const MEASURE: &str = "measure";

/// What `util.inspect` shows of an entry.
const SHOWN: &[&str] = &["name", "entryType", "startTime", "duration", "detail"];

fn illegal(ctx: &Ctx<'_>) -> rquickjs::Error {
  coded(ctx, "TypeError", "ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor")
}

/// A time of the script's, which cannot be before the origin.
fn timestamp(ctx: &Ctx<'_>, time: f64) -> Result<f64> {
  if time < 0.0 {
    let message = format!("{time} is not a valid timestamp");
    return Err(coded(ctx, "TypeError", "ERR_PERFORMANCE_INVALID_TIMESTAMP", &message));
  }
  Ok(time)
}

fn is_given(value: &Value<'_>) -> bool {
  !value.is_undefined() && !value.is_null()
}

/// What the script attached, as it was then.
fn detail<'js>(ctx: &Ctx<'js>, given: Option<Value<'js>>) -> Result<Value<'js>> {
  match given.filter(is_given) {
    Some(given) => super::clone::clone(ctx, &given),
    None => Ok(Value::new_null(ctx.clone())),
  }
}

/// `${value}`, of an argument that has to be there.
fn text_of<'js>(ctx: &Ctx<'js>, value: Opt<Value<'js>>, name: &str) -> Result<String> {
  match value.0 {
    Some(value) => Ok(Coerced::<String>::from_js(ctx, value)?.0),
    None => Err(check::missing(ctx, &[name])),
  }
}

/// What every entry tells.
#[derive(Clone, Trace, JsLifetime)]
struct Facts {
  #[qjs(skip_trace)]
  name: String,
  #[qjs(skip_trace)]
  kind: &'static str,
  #[qjs(skip_trace)]
  start: f64,
  #[qjs(skip_trace)]
  duration: f64,
}

impl Facts {
  fn to_json<'js>(&self, ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let json = Object::new(ctx.clone())?;
    json.set("name", self.name.as_str())?;
    json.set("entryType", self.kind)?;
    json.set("startTime", self.start)?;
    json.set("duration", self.duration)?;
    Ok(json)
  }
}

/// What marks and measures inherit from. There is none that is only this.
#[derive(Trace, JsLifetime)]
#[rquickjs::class]
pub struct PerformanceEntry {
  facts: Facts,
}

#[rquickjs::methods]
impl PerformanceEntry {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'_>) -> Result<Self> {
    Err(illegal(&ctx))
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "PerformanceEntry"
  }
}

macro_rules! entry {
  ($name:ident, $text:literal, $new:item) => {
    #[derive(Trace, JsLifetime)]
    #[rquickjs::class]
    pub struct $name<'js> {
      facts: Facts,
      detail: Value<'js>,
    }

    #[rquickjs::methods(rename_all = "camelCase")]
    impl<'js> $name<'js> {
      #[qjs(constructor)]
      $new

      #[qjs(get, enumerable, configurable)]
      fn name(&self) -> String {
        self.facts.name.clone()
      }

      #[qjs(get, enumerable, configurable)]
      fn entry_type(&self) -> &'static str {
        self.facts.kind
      }

      #[qjs(get, enumerable, configurable)]
      fn start_time(&self) -> f64 {
        self.facts.start
      }

      #[qjs(get, enumerable, configurable)]
      fn duration(&self) -> f64 {
        self.facts.duration
      }

      #[qjs(get, enumerable, configurable)]
      fn detail(&self) -> Value<'js> {
        self.detail.clone()
      }

      #[qjs(rename = "toJSON")]
      fn to_json(&self, ctx: Ctx<'js>) -> Result<Object<'js>> {
        let json = self.facts.to_json(&ctx)?;
        json.set("detail", self.detail.clone())?;
        Ok(json)
      }

      #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
      fn to_string_tag() -> &'static str {
        $text
      }
    }
  };
}

entry!(
  PerformanceMark,
  "PerformanceMark",
  /// One made so is on no timeline: `performance.mark` puts it there.
  fn new(ctx: Ctx<'js>, name: Opt<Value<'js>>, options: Opt<Value<'js>>) -> Result<Self> {
    let name = text_of(&ctx, name, "name")?;
    let options = match options.0.filter(is_given) {
      Some(options) => Some(check::object(&ctx, &options, "options")?),
      None => None,
    };
    let (mut start, mut attached) = (now_ms(), None);
    if let Some(options) = options {
      let given: Value<'js> = options.get("startTime")?;
      if is_given(&given) {
        let Some(given) = given.as_number() else {
          return Err(check::invalid_type(&ctx, "startTime", "of type number", &given));
        };
        start = timestamp(&ctx, given)?;
      }
      attached = Some(options.get("detail")?);
    }
    let facts = Facts {
      name,
      kind: MARK,
      start,
      duration: 0.0,
    };
    Ok(Self {
      facts,
      detail: detail(&ctx, attached)?,
    })
  }
);

entry!(
  PerformanceMeasure,
  "PerformanceMeasure",
  /// Only `performance.measure` makes one.
  fn new(ctx: Ctx<'js>) -> Result<Self> {
    Err(illegal(&ctx))
  }
);

/// An entry on a timeline, with what it is looked for by.
#[derive(Clone, Trace, JsLifetime)]
pub(super) struct Buffered<'js> {
  facts: Facts,
  pub(super) value: Value<'js>,
}

impl Buffered<'_> {
  pub(super) fn kind(&self) -> &'static str {
    self.facts.kind
  }

  pub(super) fn name(&self) -> &str {
    &self.facts.name
  }

  pub(super) fn start(&self) -> f64 {
    self.facts.start
  }
}

/// Those of `entries` that are wanted, by the time they began. Entries of the same time
/// stay in the order in which they were made.
pub(super) fn chosen<'js>(entries: &[Buffered<'js>], is_wanted: impl Fn(&Buffered<'js>) -> bool) -> Vec<Value<'js>> {
  let mut wanted: Vec<_> = entries.iter().filter(|entry| is_wanted(entry)).collect();
  wanted.sort_by(|a, b| a.start().total_cmp(&b.start()));
  wanted.into_iter().map(|entry| entry.value.clone()).collect()
}

/// The entries of a kind that `performance` has.
pub(super) fn recorded<'js>(ctx: &Ctx<'js>, kind: &str) -> Result<Vec<Buffered<'js>>> {
  let performance: Class<'js, Performance<'js>> = ctx.globals().get("performance")?;
  let own = performance.borrow();
  Ok(
    own
      .entries
      .iter()
      .filter(|entry| entry.kind() == kind)
      .cloned()
      .collect(),
  )
}

#[derive(Default, Trace, JsLifetime)]
#[rquickjs::class]
pub struct Performance<'js> {
  entries: Vec<Buffered<'js>>,
}

type Itself<'js> = This<Class<'js, Performance<'js>>>;

fn no_such_mark(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  let message = format!("The \"{name}\" performance mark has not been set");
  let error = DOMException::new_with_name(ctx, DOMExceptionName::SyntaxError, message);
  match error.and_then(|error| Class::instance(ctx.clone(), error)) {
    Ok(error) => ctx.throw(error.into_value()),
    Err(error) => error,
  }
}

impl<'js> Performance<'js> {
  fn record(this: &Itself<'js>, facts: Facts, value: Value<'js>) -> Value<'js> {
    let entry = Buffered { facts, value };
    performance_observer::enqueue(value_ctx(&entry), &entry);
    let value = entry.value.clone();
    this.0.borrow_mut().entries.push(entry);
    value
  }

  /// A time, or that of the last mark with this name.
  fn time_of(this: &Itself<'js>, value: Value<'js>) -> Result<f64> {
    let ctx = this.0.ctx();
    if let Some(time) = value.as_number() {
      return timestamp(ctx, time);
    }
    let name = Coerced::<String>::from_js(ctx, value)?.0;
    let own = this.0.borrow();
    let mark = own
      .entries
      .iter()
      .rev()
      .find(|entry| entry.kind() == MARK && entry.name() == name);
    mark.map(Buffered::start).ok_or_else(|| no_such_mark(ctx, &name))
  }

  fn clear(&mut self, ctx: &Ctx<'js>, kind: &str, name: Opt<Value<'js>>) -> Result<()> {
    let name = match name.0.filter(|name| !name.is_undefined()) {
      Some(name) => Some(Coerced::<String>::from_js(ctx, name)?.0),
      None => None,
    };
    let is_cleared =
      |entry: &Buffered<'js>| entry.kind() == kind && name.as_ref().is_none_or(|name| entry.name() == name);
    self.entries.retain(|entry| !is_cleared(entry));
    Ok(())
  }
}

fn value_ctx<'a, 'js>(entry: &'a Buffered<'js>) -> &'a Ctx<'js> {
  entry.value.ctx()
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> Performance<'js> {
  #[qjs(constructor)]
  fn new(ctx: Ctx<'js>) -> Result<Self> {
    Err(illegal(&ctx))
  }

  /// Unix-epoch milliseconds the monotonic readings are relative to.
  #[qjs(get)]
  fn time_origin(&self) -> f64 {
    time_origin_ms()
  }

  /// Monotonic milliseconds since `timeOrigin`.
  fn now(&self) -> f64 {
    now_ms()
  }

  #[qjs(rename = "toJSON")]
  fn to_json(&self, ctx: Ctx<'js>) -> Result<Object<'js>> {
    let json = Object::new(ctx)?;
    json.set("timeOrigin", time_origin_ms())?;
    Ok(json)
  }

  /// `mark(name, { detail?, startTime? })`
  fn mark(this: Itself<'js>, ctx: Ctx<'js>, name: Opt<Value<'js>>, options: Opt<Value<'js>>) -> Result<Value<'js>> {
    let mark = PerformanceMark::new(ctx.clone(), name, options)?;
    let facts = mark.facts.clone();
    let value = Class::instance(ctx, mark)?.into_value();
    Ok(Self::record(&this, facts, value))
  }

  /// `measure(name, startMarkOrOptions?, endMark?)`, where the options have two of
  /// `start`, `end` and `duration` at most.
  fn measure(
    this: Itself<'js>,
    ctx: Ctx<'js>,
    name: Opt<Value<'js>>,
    from: Opt<Value<'js>>,
    to: Opt<Value<'js>>,
  ) -> Result<Value<'js>> {
    let name = name.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
    check::string(&ctx, &name, "name")?;
    let refused = |message: &str| coded(&ctx, "TypeError", "ERR_PERFORMANCE_MEASURE_INVALID_OPTIONS", message);
    let to = to.0.filter(|to| !to.is_undefined());
    let (mut start, mut end, mut duration, mut attached) = (None, None, None, None);
    match from.0.filter(is_given) {
      Some(from) if from.is_string() => start = Some(from),
      Some(from) => {
        if let Some(options) = from.as_object().filter(|_| !from.is_function()) {
          let given = |name: &str| -> Result<Option<Value<'js>>> {
            Ok(Some(options.get::<_, Value<'js>>(name)?).filter(|value| !value.is_undefined()))
          };
          (start, end, attached) = (given("start")?, given("end")?, given("detail")?);
          if start.is_some() || end.is_some() {
            duration = given("duration")?;
            if to.is_some() {
              return Err(refused("endMark must not be specified"));
            }
            if start.is_some() && end.is_some() && duration.is_some() {
              let message = "Must not have options.start, options.end, and options.duration specified";
              return Err(refused(message));
            }
          }
        }
      },
      None => {},
    }
    let time = |value: Option<Value<'js>>| value.map(|value| Self::time_of(&this, value)).transpose();
    let end = time(to.or(end))?;
    let (start, duration) = (time(start)?, time(duration)?);
    let end = end.unwrap_or_else(|| match (start, duration) {
      (Some(start), Some(duration)) => start + duration,
      _ => now_ms(),
    });
    let start = start.unwrap_or_else(|| duration.map_or(0.0, |duration| end - duration));
    let facts = Facts {
      name: name.get()?,
      kind: MEASURE,
      start,
      duration: end - start,
    };
    let detail = detail(&ctx, attached)?;
    let measure = PerformanceMeasure {
      facts: facts.clone(),
      detail,
    };
    let value = Class::instance(ctx, measure)?.into_value();
    Ok(Self::record(&this, facts, value))
  }

  /// Drop every mark, or every mark with `name`.
  fn clear_marks(&mut self, ctx: Ctx<'js>, name: Opt<Value<'js>>) -> Result<()> {
    self.clear(&ctx, MARK, name)
  }

  /// Drop every measure, or every measure with `name`.
  fn clear_measures(&mut self, ctx: Ctx<'js>, name: Opt<Value<'js>>) -> Result<()> {
    self.clear(&ctx, MEASURE, name)
  }

  fn get_entries(&self) -> Vec<Value<'js>> {
    chosen(&self.entries, |_| true)
  }

  fn get_entries_by_name(
    this: Itself<'js>,
    ctx: Ctx<'js>,
    name: Opt<Value<'js>>,
    kind: Opt<Value<'js>>,
  ) -> Result<Vec<Value<'js>>> {
    let name = text_of(&ctx, name, "name")?;
    let kind = match kind.0.filter(|kind| !kind.is_undefined()) {
      Some(kind) => Some(Coerced::<String>::from_js(&ctx, kind)?.0),
      None => None,
    };
    let is_of = |entry: &Buffered<'js>| kind.as_ref().is_none_or(|kind| entry.kind() == kind);
    Ok(chosen(&this.0.borrow().entries, |entry| {
      entry.name() == name && is_of(entry)
    }))
  }

  fn get_entries_by_type(this: Itself<'js>, ctx: Ctx<'js>, kind: Opt<Value<'js>>) -> Result<Vec<Value<'js>>> {
    let kind = text_of(&ctx, kind, "type")?;
    Ok(chosen(&this.0.borrow().entries, |entry| entry.kind() == kind))
  }

  #[qjs(prop, rename = PredefinedAtom::SymbolToStringTag, configurable)]
  fn to_string_tag() -> &'static str {
    "Performance"
  }
}

/// Define the classes and install the `performance` instance.
///
/// # Errors
///
/// Propagates the class definitions and the global write.
pub fn init(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  Class::<PerformanceEntry>::define(&globals)?;
  Class::<PerformanceMark<'_>>::define(&globals)?;
  Class::<PerformanceMeasure<'_>>::define(&globals)?;
  Class::<Performance<'_>>::define(&globals)?;
  performance_observer::define(&globals)?;
  let entry = Class::<PerformanceEntry>::prototype(ctx)?;
  for prototype in [
    Class::<PerformanceMark<'_>>::prototype(ctx)?,
    Class::<PerformanceMeasure<'_>>::prototype(ctx)?,
  ]
  .into_iter()
  .flatten()
  {
    prototype.set_prototype(entry.as_ref())?;
  }
  show::wrapper::<PerformanceMark<'_>>(ctx, |call| show::members(&call, "PerformanceMark", SHOWN))?;
  show::wrapper::<PerformanceMeasure<'_>>(ctx, |call| show::members(&call, "PerformanceMeasure", SHOWN))?;
  globals.set("performance", Class::instance(ctx.clone(), Performance::default())?)
}
