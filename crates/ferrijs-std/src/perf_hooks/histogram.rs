//! `createHistogram`: how often values of each size were recorded, to so many figures.
//!
//! The sizes are those of `HdrHistogram`, which Node has, so that a percentile comes out
//! the same. Only the ones that were recorded take any room.

use std::collections::BTreeMap;

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::{Class, Ctx, JsLifetime, Object, Result, Value};

use crate::node::{check, coded};
use crate::utils::native::{Call, Native, class, getter, methods};

const SAFE: f64 = 9_007_199_254_740_991.0;

struct Sizes {
  /// The smallest step, as a power of two.
  unit: u32,
  /// Half as many steps as there are to each power of two, as one itself.
  half: u32,
  highest: u64,
}

impl Sizes {
  fn new(lowest: u64, highest: u64, figures: u32) -> Self {
    let steps = 2 * 10_u64.pow(figures);
    Self {
      unit: lowest.ilog2(),
      half: steps.next_power_of_two().ilog2().max(1) - 1,
      highest,
    }
  }

  /// Which power of two `value` is of.
  fn power(&self, value: u64) -> u32 {
    let mask = ((2_u64 << self.half) - 1) << self.unit;
    64 - (value | mask).leading_zeros() - self.unit - (self.half + 1)
  }

  /// The least value that is as good as this one, and how many there are from it on.
  fn equal(&self, value: u64) -> (u64, u64) {
    let shift = self.power(value) + self.unit;
    (value >> shift << shift, 1 << shift)
  }
}

#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Histogram {
  #[qjs(skip_trace)]
  sizes: Sizes,
  /// How many there are, by the least value as good as theirs.
  #[qjs(skip_trace)]
  counts: BTreeMap<u64, u64>,
  total: u64,
  min: u64,
  max: u64,
  exceeds: u64,
  /// When `recordDelta` was last called.
  #[qjs(skip_trace)]
  since: Option<std::time::Instant>,
}

// SAFETY: numbers and nothing else.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Sizes {
  type Changed<'to> = Sizes;
}

#[allow(clippy::cast_precision_loss)] // As Node has them, which are doubles too.
impl Histogram {
  fn new(sizes: Sizes) -> Self {
    Self {
      sizes,
      counts: BTreeMap::new(),
      total: 0,
      min: u64::MAX,
      max: 0,
      exceeds: 0,
      since: None,
    }
  }

  fn record(&mut self, value: u64, count: u64) {
    if value > self.sizes.highest {
      self.exceeds += count;
      return;
    }
    *self.counts.entry(self.sizes.equal(value).0).or_default() += count;
    self.total += count;
    self.min = self.min.min(value);
    self.max = self.max.max(value);
  }

  fn least(&self) -> f64 {
    if self.total == 0 {
      i64::MAX as f64
    } else {
      self.sizes.equal(self.min).0 as f64
    }
  }

  fn most(&self) -> u64 {
    if self.max == 0 {
      return 0;
    }
    let (start, size) = self.sizes.equal(self.max);
    start + size - 1
  }

  /// The middle of each size, and how many are of it.
  fn middles(&self) -> impl Iterator<Item = (f64, f64)> {
    self.counts.iter().map(|(value, count)| {
      let (start, size) = self.sizes.equal(*value);
      ((start + size / 2) as f64, *count as f64)
    })
  }

  fn mean(&self) -> f64 {
    self.middles().map(|(value, count)| value * count).sum::<f64>() / self.total as f64
  }

  fn deviation(&self) -> f64 {
    let mean = self.mean();
    let squares = self.middles().map(|(value, count)| (value - mean).powi(2) * count);
    (squares.sum::<f64>() / self.total as f64).sqrt()
  }

  fn percentile(&self, percentile: f64) -> u64 {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // At most the total.
    let wanted = ((percentile / 100.0 * self.total as f64 + 0.5) as u64).max(1);
    let mut seen = 0;
    for (value, count) in &self.counts {
      seen += count;
      if seen >= wanted {
        let (start, size) = self.sizes.equal(*value);
        return if percentile == 0.0 { start } else { start + size - 1 };
      }
    }
    0
  }

  /// Percentiles half as far from the last each time, with the value of each.
  fn percentiles(&self) -> Vec<(f64, u64)> {
    let (mut found, mut next, mut seen, mut last) = (Vec::new(), 0.0_f64, 0, 0);
    for (value, count) in &self.counts {
      seen += count;
      last = *value;
      let here = 100.0 * seen as f64 / self.total as f64;
      while next <= here {
        found.push((next, *value));
        if seen == self.total {
          break;
        }
        #[allow(clippy::cast_possible_truncation)] // A small whole number.
        let halves = (100.0 / (100.0 - next)).log2() as i32 + 1;
        next += 100.0 / 2.0_f64.powi(halves);
      }
    }
    found.push((100.0, last));
    found
  }
}

type Own<'js> = Class<'js, Histogram>;

fn own<'js>(call: &Call<'_, 'js>) -> Result<Own<'js>> {
  Class::from_value(&call.this()).map_err(|_| check::invalid_this(call.ctx(), "Histogram"))
}

fn big<'js>(ctx: &Ctx<'js>, number: u64) -> Result<Value<'js>> {
  Ok(rquickjs::BigInt::from_u64(ctx.clone(), number)?.into_value())
}

fn percentiles<'js>(call: &Call<'_, 'js>, is_big: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let map: Object<'js> = ctx.globals().get::<_, Constructor<'js>>("Map")?.construct(())?;
  let set: rquickjs::Function<'js> = map.get("set")?;
  let found = own(call)?.borrow().percentiles();
  for (percentile, value) in found {
    #[allow(clippy::cast_precision_loss)]
    let value = if is_big {
      big(ctx, value)?
    } else {
      call.answer(value as f64)?
    };
    set.call::<_, ()>((rquickjs::function::This(map.clone()), percentile, value))?;
  }
  call.answer(map)
}

fn percentile(call: &Call<'_, '_>) -> Result<u64> {
  let own = own(call)?;
  let percentile = call.arg(0);
  let number = check::number(call.ctx(), &percentile, "percentile", 0.0)?;
  if number.is_nan() || number == 0.0 || number > 100.0 {
    return Err(check::out_of_range(
      call.ctx(),
      "percentile",
      "> 0 && <= 100",
      &percentile,
    ));
  }
  let value = own.borrow().percentile(number);
  Ok(value)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("record", 1, |call| {
    let own = own(&call)?;
    let value = call.arg(0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and not below zero.
    let value = if value.is_big_int() {
      crate::node::render::text_of(&value)?.parse().unwrap_or(u64::MAX)
    } else {
      check::integer(call.ctx(), &value, "val", 0.0)? as u64
    };
    own.borrow_mut().record(value, 1);
    call.undefined()
  }),
  ("recordDelta", 0, |call| {
    let own = own(&call)?;
    let now = std::time::Instant::now();
    let since = own.borrow_mut().since.replace(now);
    if let Some(since) = since {
      let passed = u64::try_from(now.duration_since(since).as_nanos()).unwrap_or(u64::MAX);
      own.borrow_mut().record(passed, 1);
    }
    call.undefined()
  }),
  ("add", 1, |call| {
    let own = own(&call)?;
    let other = call.arg(0);
    let Ok(other) = Own::from_value(&other) else {
      return Err(check::invalid_type(
        call.ctx(),
        "other",
        "an instance of RecordableHistogram",
        &other,
      ));
    };
    let (counts, exceeds) = (other.borrow().counts.clone(), other.borrow().exceeds);
    let mut own = own.borrow_mut();
    for (value, count) in counts {
      own.record(value, count);
    }
    own.exceeds += exceeds;
    call.undefined()
  }),
  ("reset", 0, |call| {
    let own = own(&call)?;
    let mut own = own.borrow_mut();
    own.counts.clear();
    (own.total, own.min, own.max, own.exceeds) = (0, u64::MAX, 0, 0);
    call.undefined()
  }),
  ("percentile", 1, |call| {
    #[allow(clippy::cast_precision_loss)]
    call.answer(percentile(&call)? as f64)
  }),
  ("percentileBigInt", 1, |call| big(call.ctx(), percentile(&call)?)),
  ("toJSON", 0, |call| {
    let shown = Object::new(call.ctx().clone())?;
    let this: Object<'_> = call.this().get()?;
    for name in ["count", "min", "max", "mean", "exceeds", "stddev"] {
      shown.set(name, this.get::<_, Value<'_>>(name)?)?;
    }
    let percentiles = Object::new(call.ctx().clone())?;
    #[allow(clippy::cast_precision_loss)]
    for (percentile, value) in own(&call)?.borrow().percentiles() {
      percentiles.set(percentile.to_string(), value as f64)?;
    }
    shown.set("percentiles", percentiles)?;
    call.answer(shown)
  }),
];

#[allow(clippy::cast_precision_loss)] // As Node has them, which are doubles too.
const GETTERS: &[(&str, Native)] = &[
  ("count", |call| {
    let count = own(&call)?.borrow().total;
    call.answer(count as f64)
  }),
  ("countBigInt", |call| {
    let count = own(&call)?.borrow().total;
    big(call.ctx(), count)
  }),
  ("min", |call| {
    let min = own(&call)?.borrow().least();
    call.answer(min)
  }),
  ("max", |call| {
    let max = own(&call)?.borrow().most();
    call.answer(max as f64)
  }),
  ("maxBigInt", |call| {
    let max = own(&call)?.borrow().most();
    big(call.ctx(), max)
  }),
  ("mean", |call| {
    let mean = own(&call)?.borrow().mean();
    call.answer(mean)
  }),
  ("stddev", |call| {
    let deviation = own(&call)?.borrow().deviation();
    call.answer(deviation)
  }),
  ("exceeds", |call| {
    let exceeds = own(&call)?.borrow().exceeds;
    call.answer(exceeds as f64)
  }),
  ("percentiles", |call| percentiles(&call, false)),
  ("percentilesBigInt", |call| percentiles(&call, true)),
];

/// `createHistogram([options])`, over the prototype.
pub(super) fn create<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let options = check::options(ctx, &call.arg(0), "options")?;
  let read = |name: &str, least: f64, other: f64| {
    let given = match &options {
      Some(options) => options.get::<_, Value<'js>>(name)?,
      None => call.undefined()?,
    };
    if given.is_undefined() {
      return Ok(other);
    }
    if given.is_big_int() {
      return Ok(crate::node::render::text_of(&given)?.parse().unwrap_or(SAFE));
    }
    check::integer(ctx, &given, &format!("options.{name}"), least)
  };
  let lowest = read("lowest", 1.0, 1.0)?;
  let highest = read("highest", 2.0 * lowest, SAFE)?;
  let figures = read("figures", 1.0, 3.0)?;
  if figures > 5.0 {
    let given = call.answer(figures)?;
    return Err(check::out_of_range(ctx, "options.figures", ">= 1 && <= 5", &given));
  }
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and in bounds.
  let sizes = Sizes::new(lowest as u64, highest as u64, figures as u32);
  let prototype: Object<'js> = call.held_as(0)?;
  Ok(Class::instance_proto(Histogram::new(sizes), prototype)?.into_value())
}

/// The prototype of what [`create`] makes.
pub(super) fn prototype<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let prototype = Object::new(ctx.clone())?;
  methods(&prototype, false, METHODS)?;
  for (name, body) in GETTERS {
    getter(&prototype, false, name, *body)?;
  }
  let constructor = class(ctx, "RecordableHistogram", 0, &prototype, &[], |call| {
    Err(coded(
      call.ctx(),
      "TypeError",
      "ERR_ILLEGAL_CONSTRUCTOR",
      "Illegal constructor",
    ))
  })?;
  drop(constructor);
  Ok(prototype)
}
