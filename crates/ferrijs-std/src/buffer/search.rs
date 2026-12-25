//! `indexOf`, `lastIndexOf`, `includes`, `fill`, `compare` and the swaps, after Node 27's
//! `lib/buffer.js` and the search of `node_buffer.cc`.

use memchr::memmem;
use rquickjs::{Object, Result, Value};

use super::coding::{Coding, bytes_of, encoded, memory, place};
use super::numbers::out_of_bounds;
use crate::node::{check, coded};
use crate::utils::chars::Units;
use crate::utils::native::{Call, Native, methods};
use crate::utils::raw::Ref;

const AN_ARRAY: &str = "an instance of Buffer or Uint8Array";

/// The longest that `offset` arguments are checked against.
pub(super) const LONGEST: f64 = 9_007_199_254_740_991.0;

/// Where the bytes of an argument are, which has to have some.
pub(super) fn needed(call: &Call<'_, '_>, value: Ref<'_, '_>, name: &str) -> Result<(*mut u8, usize)> {
  place(value).ok_or_else(|| check::invalid_type(call.ctx(), name, AN_ARRAY, &value.to_value(call.ctx())))
}

/// Where a search begins, or `None` where it cannot find anything.
fn begin(length: usize, offset: f64, needle: usize, is_forward: bool) -> Option<usize> {
  #[allow(clippy::cast_precision_loss)] // Exact for what fits into memory.
  let (length_f, needle_f) = (length as f64, needle as f64);
  let at = if offset < 0.0 {
    // Before the first byte.
    if !is_forward && needle > 0 {
      return None;
    }
    0.0
  } else if offset + needle_f <= length_f {
    offset
  } else if needle == 0 {
    length_f
  } else if is_forward {
    return None;
  } else {
    length_f - 1.0
  };
  #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Whole, and within the bytes.
  (at >= 0.0).then_some(at as usize)
}

/// The first place at `from` or after it, or the last up to it. `unit` is how many bytes
/// go together: a match begins at a whole one.
fn find(hay: &[u8], needle: &[u8], unit: usize, from: usize, is_forward: bool) -> Option<usize> {
  if needle.len() > hay.len() {
    return None;
  }
  let is_whole = |at: &usize| at.is_multiple_of(unit);
  if is_forward {
    let from = from.div_ceil(unit) * unit;
    let mut rest = from;
    loop {
      let at = rest + memmem::find(hay.get(rest..)?, needle)?;
      if is_whole(&at) {
        return Some(at);
      }
      rest = at + 1;
    }
  }
  let mut end = (from + needle.len()).min(hay.len());
  loop {
    let at = memmem::rfind(&hay[..end], needle)?;
    if is_whole(&at) {
      return Some(at);
    }
    end = at + needle.len() - 1;
  }
}

fn search(call: &Call<'_, '_>, is_forward: bool) -> Result<Option<usize>> {
  let ctx = call.ctx();
  let this = needed(call, call.this_ref(), "buffer")?;
  let (value, mut offset, end, mut coding) = (call.arg_ref(0), call.arg_ref(1), call.arg_ref(2), call.arg_ref(3));
  let nothing = call.engine().undefined();
  let mut length = this.1;
  if end.is_string() {
    coding = end;
  } else if !end.is_undefined() {
    let end = end.to_number()?;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Less than the length.
    if end < f64::from(u32::try_from(length).unwrap_or(u32::MAX)) {
      length = end.max(0.0) as usize;
    }
  }
  if offset.is_string() {
    coding = offset;
    offset = nothing.by_ref();
  }
  let offset = if offset.is_undefined() {
    f64::NAN
  } else {
    offset.to_number()?
  };
  #[allow(clippy::cast_precision_loss)]
  let offset = if offset.is_nan() {
    if is_forward { 0.0 } else { this.1 as f64 }
  } else {
    let offset = offset.trunc().clamp(-LONGEST, LONGEST);
    // From the end of the buffer, also where the search ends before.
    if offset < 0.0 { offset + this.1 as f64 } else { offset }
  };
  // Where it is now: what came before may have run a script.
  let hay = |length: usize| {
    let now = place(call.this_ref()).unwrap_or((std::ptr::null_mut(), 0));
    // SAFETY: only looked at, while nothing of a script's runs.
    let all: &[u8] = unsafe { memory(now) };
    &all[..length.min(all.len())]
  };

  if let Some(number) = value.as_number() {
    let hay = hay(length);
    let Some(from) = begin(hay.len(), offset, 1, is_forward).filter(|_| !hay.is_empty()) else {
      return Ok(None);
    };
    let byte = to_byte(number);
    return Ok(if is_forward {
      memchr::memchr(byte, &hay[from..]).map(|at| at + from)
    } else {
      memchr::memrchr(byte, &hay[..=from.min(hay.len() - 1)])
    });
  }

  let find_bytes = |needle: &[u8], unit: usize| {
    let hay = hay(length);
    let hay = &hay[..hay.len() / unit * unit];
    let from = begin(hay.len(), offset, needle.len(), is_forward)?;
    if needle.is_empty() {
      return Some(from);
    }
    find(hay, needle, unit, from, is_forward)
  };
  if value.is_string() {
    let coding = Coding::of(ctx, coding)?;
    let unit = if coding == Coding::Ucs2 { 2 } else { 1 };
    let mut found = None;
    encoded(value, coding, |needle| {
      found = find_bytes(needle, unit);
      Ok(())
    })?;
    return Ok(found);
  }
  let Some(needle) = place(value) else {
    let expected = "one of type number or string or an instance of Buffer or Uint8Array";
    return Err(check::invalid_type(ctx, "value", expected, &value.to_value(ctx)));
  };
  let is_wide = coding.is_string() && Coding::of(ctx, coding).is_ok_and(|coding| coding == Coding::Ucs2);
  // SAFETY: only looked at, while nothing of a script's runs.
  let needle: &[u8] = unsafe { memory(needle) };
  if is_wide && needle.len() < 2 && !needle.is_empty() {
    return Ok(None);
  }
  Ok(find_bytes(needle, if is_wide { 2 } else { 1 }))
}

/// `ToUint8`
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
pub(super) fn to_byte(number: f64) -> u8 {
  if number.is_finite() {
    number.trunc().rem_euclid(256.0) as u8
  } else {
    0
  }
}

/// `Buffer.prototype.fill`, also for `Buffer.alloc`. Its arguments are those after `skip`.
pub(super) fn fill<'js>(call: &Call<'_, 'js>, buffer: &Value<'js>, args: [Ref<'_, '_>; 4]) -> Result<()> {
  let ctx = call.ctx();
  let buffer = Ref::of(buffer);
  let length = needed(call, buffer, "buffer")?.1;
  let [value, offset, end, mut coding] = args;
  let (mut offset, mut end) = (Some(offset), Some(end));
  let mut number = value.as_number().map(to_byte);
  let mut pattern = None;
  let value_of =
    |value: Ref<'_, '_>| check::invalid_value(ctx, "TypeError", "value", &value.to_value(ctx), "is invalid");
  if value.is_string() {
    if let Some(name) = offset.filter(|offset| offset.is_string()) {
      coding = name;
      (offset, end) = (None, None);
    } else if let Some(name) = end.filter(|end| end.is_string()) {
      coding = name;
      end = None;
    }
    if !coding.is_undefined() && !coding.is_string() {
      return Err(check::invalid_type(
        ctx,
        "encoding",
        "of type string",
        &coding.to_value(ctx),
      ));
    }
    let coding = Coding::loosely(ctx, coding)?;
    if value.is_empty_text() {
      number = Some(0);
    } else {
      // One character of these is one byte, the lower one.
      let is_short = coding == Coding::Latin1 && value.len()? == 1;
      if is_short {
        #[allow(clippy::cast_possible_truncation)]
        let byte = Units::of(value)?.all().first().map_or(0, |unit| *unit as u8);
        number = Some(byte);
      } else {
        pattern = Some(bytes_of(&value.to_value(ctx), coding)?);
      }
    }
  }
  let place_of = |value: Option<Ref<'_, '_>>, name: &str, most: f64, other: usize| -> Result<usize> {
    let Some(value) = value.filter(|value| !value.is_undefined()) else {
      return Ok(other);
    };
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within the bounds.
    check::between(ctx, &value.to_value(ctx), name, 0.0, most).map(|at| at as usize)
  };
  let start = place_of(offset, "offset", LONGEST, 0)?;
  #[allow(clippy::cast_precision_loss)]
  let stop = place_of(end, "end", length as f64, length)?;
  if start >= stop {
    return Ok(());
  }
  if number.is_none() && pattern.is_none() {
    if let Some(given) = place(value) {
      // SAFETY: copied at once.
      pattern = Some(unsafe { memory(given) }.to_vec());
    } else {
      number = Some(to_byte(value.to_number()?));
    }
  }
  let now = needed(call, buffer, "buffer")?;
  if stop > now.1 {
    return Err(out_of_bounds(ctx, None));
  }
  // SAFETY: written at once.
  let room = &mut unsafe { memory(now) }[start..stop];
  match (number, pattern) {
    (Some(byte), _) => room.fill(byte),
    (None, Some(pattern)) if !pattern.is_empty() => {
      let mut done = pattern.len().min(room.len());
      room[..done].copy_from_slice(&pattern[..done]);
      // What is there already is copied on, twice as much each time.
      while done < room.len() {
        let more = done.min(room.len() - done);
        room.copy_within(..more, done);
        done += more;
      }
    },
    _ => return Err(value_of(value)),
  }
  Ok(())
}

fn order(a: &[u8], b: &[u8]) -> i32 {
  a.cmp(b) as i32
}

/// `Buffer.compare`
pub(super) const COMPARE: Native = |call| {
  let (one, other) = (
    needed(&call, call.arg_ref(0), "buf1")?,
    needed(&call, call.arg_ref(1), "buf2")?,
  );
  // SAFETY: only looked at, while nothing of a script's runs.
  let ordered = unsafe { order(memory(one), memory(other)) };
  call.answer(ordered)
};

const METHODS: &[(&str, i32, Native)] = &[
  ("indexOf", 4, |call| {
    let found = search(&call, true)?;
    call.answer(found.map_or(-1.0, as_number))
  }),
  ("lastIndexOf", 4, |call| {
    let found = search(&call, false)?;
    call.answer(found.map_or(-1.0, as_number))
  }),
  ("includes", 4, |call| {
    let found = search(&call, true)?;
    call.answer(found.is_some())
  }),
  ("fill", 4, |call| {
    let args = [0, 1, 2, 3].map(|index| call.arg_ref(index));
    fill(&call, &call.this(), args)?;
    Ok(call.this())
  }),
  ("equals", 1, |call| {
    let other = needed(&call, call.arg_ref(0), "otherBuffer")?;
    let this = needed(&call, call.this_ref(), "buffer")?;
    // SAFETY: only looked at, while nothing of a script's runs.
    let is_equal = unsafe { memory(this) == memory(other) };
    call.answer(is_equal)
  }),
  ("compare", 5, |call| {
    let ctx = call.ctx();
    let target = needed(&call, call.arg_ref(0), "target")?;
    let this = needed(&call, call.this_ref(), "buffer")?;
    #[allow(
      clippy::cast_precision_loss,
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss
    )] // Within the bounds.
    let place_of = |index: usize, name: &str, most: Option<usize>, other: usize| -> Result<usize> {
      let value = call.arg_ref(index);
      if value.is_undefined() {
        return Ok(other);
      }
      let most = most.map_or(LONGEST, |most| most as f64);
      check::between(ctx, &value.to_value(ctx), name, 0.0, most).map(|at| at as usize)
    };
    let target_start = place_of(1, "targetStart", None, 0)?;
    let target_end = place_of(2, "targetEnd", Some(target.1), target.1)?;
    let start = place_of(3, "sourceStart", None, 0)?;
    let end = place_of(4, "sourceEnd", Some(this.1), this.1)?;
    if start >= end {
      return call.answer(if target_start >= target_end { 0 } else { -1 });
    }
    if target_start >= target_end {
      return call.answer(1);
    }
    // SAFETY: only looked at, while nothing of a script's runs.
    let ordered = unsafe { order(&memory(this)[start..end], &memory(target)[target_start..target_end]) };
    call.answer(ordered)
  }),
  ("swap16", 0, |call| swap(call, 2)),
  ("swap32", 0, |call| swap(call, 4)),
  ("swap64", 0, |call| swap(call, 8)),
];

#[allow(clippy::cast_precision_loss)] // Exact for what fits into memory.
pub(super) fn as_number(length: usize) -> f64 {
  length as f64
}

fn swap<'js>(call: Call<'_, 'js>, width: usize) -> Result<Value<'js>> {
  let this = needed(&call, call.this_ref(), "buffer")?;
  if !this.1.is_multiple_of(width) {
    let message = format!("Buffer size must be a multiple of {}-bits", width * 8);
    return Err(coded(call.ctx(), "RangeError", "ERR_INVALID_BUFFER_SIZE", &message));
  }
  // SAFETY: changed at once.
  for part in unsafe { memory(this) }.chunks_exact_mut(width) {
    part.reverse();
  }
  Ok(call.this())
}

pub(super) fn install(prototype: &Object<'_>) -> Result<()> {
  methods(prototype, true, METHODS)
}
