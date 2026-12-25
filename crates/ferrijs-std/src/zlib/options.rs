//! What a stream or a call is asked for, checked in Node's order.

use rquickjs::{Ctx, Object, Result, Value};

use super::engine::{Family, Mode, Setup};
use crate::node::{check, coded};
use crate::utils::bytes::ObjectBytes;

/// As much as a `Buffer` holds here.
const MOST: usize = i32::MAX as usize;
pub(super) const CHUNK: usize = 16 * 1024;

pub(super) struct Options {
  pub setup: Setup,
  pub chunk: usize,
  pub flush: i32,
  pub finish: i32,
  pub most: usize,
  pub info: bool,
}

pub(super) fn buffer_too_large(ctx: &Ctx<'_>, most: usize) -> rquickjs::Error {
  let message = format!("Cannot create a Buffer larger than {most} bytes");
  coded(ctx, "RangeError", "ERR_BUFFER_TOO_LARGE", &message)
}

/// A number, or `None` for what stands for no answer.
fn finite<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Option<f64>> {
  if value.is_undefined() {
    return Ok(None);
  }
  let Some(number) = value.as_number() else {
    return Err(check::invalid_type(ctx, name, "of type number", value));
  };
  if number.is_nan() {
    return Ok(None);
  }
  if number.is_infinite() {
    return Err(check::out_of_range(ctx, name, "a finite number", value));
  }
  Ok(Some(number))
}

pub(super) fn within<'js>(
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  name: &str,
  [least, most]: [f64; 2],
  usual: f64,
) -> Result<f64> {
  match finite(ctx, value, name)? {
    None => Ok(usual),
    Some(number) if number < least || number > most => {
      let range = format!(">= {least} and <= {most}");
      Err(check::out_of_range(ctx, name, &range, value))
    },
    Some(number) => Ok(number),
  }
}

#[allow(clippy::cast_possible_truncation)] // Within bounds.
pub(super) fn small<'js>(
  ctx: &Ctx<'js>,
  value: &Value<'js>,
  name: &str,
  [least, most]: [i32; 2],
  usual: i32,
) -> Result<i32> {
  let bounds = [f64::from(least), f64::from(most)];
  Ok(within(ctx, value, name, bounds, f64::from(usual))? as i32)
}

fn dictionary<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<u8>> {
  let given: Value<'js> = options.get("dictionary")?;
  if given.is_undefined() {
    return Ok(Vec::new());
  }
  let bytes = given
    .as_object()
    .map(ObjectBytes::from_array_buffer)
    .transpose()?
    .flatten();
  let Some(bytes) = bytes else {
    let expected = "an instance of Buffer, TypedArray, DataView, or ArrayBuffer";
    return Err(check::invalid_type(ctx, "options.dictionary", expected, &given));
  };
  Ok(bytes.as_bytes(ctx)?.to_vec())
}

/// The parameters of brotli or zstd, which are numbered up to `most`.
#[cfg(any(feature = "brotli", feature = "zstd"))]
fn params<'js>(
  ctx: &Ctx<'js>,
  options: &Object<'js>,
  most: f64,
  (code, kind): (&str, &str),
) -> Result<Vec<(u32, u32)>> {
  let given: Value<'js> = options.get("params")?;
  let mut found: Vec<(u32, u32)> = Vec::new();
  let Some(given) = given.as_object() else {
    return Ok(found);
  };
  for pair in given.props::<String, Value<'js>>() {
    let (name, value) = pair?;
    let number = name.trim().parse::<f64>().unwrap_or(f64::NAN);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
    let known = (number >= 0.0 && number <= most).then_some(number as u32);
    let Some(known) = known.filter(|known| !found.iter().any(|(one, _)| one == known)) else {
      let message = format!("{name} is not a valid {kind} parameter");
      return Err(coded(ctx, "RangeError", code, &message));
    };
    let value = match (value.as_number(), value.as_bool()) {
      // As it goes into an array of 32-bit numbers.
      #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
      (Some(number), _) => number as i64 as u32,
      (_, Some(on)) => u32::from(on),
      _ => {
        return Err(check::invalid_type(
          ctx,
          "options.params[key]",
          "of type number",
          &value,
        ));
      },
    };
    found.push((known, value));
  }
  // Which is how one that is left out is told.
  found.retain(|(_, value)| *value != u32::MAX);
  Ok(found)
}

impl Options {
  pub fn read<'js>(ctx: &Ctx<'js>, given: &Value<'js>, mode: Mode) -> Result<Self> {
    let family = mode.family();
    let [flush, finish, _] = family.flushes();
    let mut asked = Self {
      setup: Setup::new(mode),
      chunk: CHUNK,
      flush,
      finish,
      most: MOST,
      info: false,
    };
    let Some(options) = given.as_object() else {
      return Ok(asked);
    };
    match family {
      Family::Zlib => asked.zlib(ctx, options, mode)?,
      #[cfg(feature = "brotli")]
      Family::Brotli => {
        let known = ("ERR_BROTLI_INVALID_PARAM", "Brotli");
        asked.setup.params = params(ctx, options, 8.0, known)?;
        asked.setup.dictionary = dictionary(ctx, options)?;
      },
      #[cfg(feature = "zstd")]
      Family::Zstd => {
        let most = if mode == Mode::ZstdCompress { 402.0 } else { 100.0 };
        asked.setup.params = params(ctx, options, most, ("ERR_ZSTD_INVALID_PARAM", "zstd"))?;
        asked.setup.dictionary = dictionary(ctx, options)?;
        let size: Value<'js> = options.get("pledgedSrcSize")?;
        if !size.is_undefined() && mode == Mode::ZstdCompress {
          let most = 9_007_199_254_740_991.0;
          #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // Within bounds.
          let size = check::between(ctx, &size, "options.pledgedSrcSize", 0.0, most)? as u64;
          asked.setup.size = Some(size);
        }
      },
    }
    asked.shared(ctx, options, family)?;
    Ok(asked)
  }

  fn zlib<'js>(&mut self, ctx: &Ctx<'js>, options: &Object<'js>, mode: Mode) -> Result<()> {
    let window: Value<'js> = options.get("windowBits")?;
    let is_open = matches!(mode, Mode::Inflate | Mode::Gunzip | Mode::Unzip);
    let is_left_out = window.is_undefined() || window.is_null() || window.as_number() == Some(0.0);
    self.setup.window = if is_open && is_left_out {
      0
    } else {
      let least = if mode == Mode::Gzip { 9 } else { 8 };
      small(ctx, &window, "options.windowBits", [least, 15], 15)?
    };
    self.setup.level = small(ctx, &options.get("level")?, "options.level", [-1, 9], -1)?;
    self.setup.memory = small(ctx, &options.get("memLevel")?, "options.memLevel", [1, 9], 8)?;
    self.setup.strategy = small(ctx, &options.get("strategy")?, "options.strategy", [0, 4], 0)?;
    self.setup.dictionary = dictionary(ctx, options)?;
    Ok(())
  }

  fn shared<'js>(&mut self, ctx: &Ctx<'js>, options: &Object<'js>, family: Family) -> Result<()> {
    let chunk: Value<'js> = options.get("chunkSize")?;
    if let Some(size) = finite(ctx, &chunk, "options.chunkSize")? {
      if size < 64.0 {
        return Err(check::out_of_range(ctx, "options.chunkSize", ">= 64", &chunk));
      }
      #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss
      )]
      if size > MOST as f64 {
        return Err(check::out_of_range(ctx, "size", &format!(">= 0 && <= {MOST}"), &chunk));
      }
      self.chunk = size as usize;
    }
    let bounds = [0, family.last_flush()];
    self.flush = small(ctx, &options.get("flush")?, "options.flush", bounds, self.flush)?;
    self.finish = small(
      ctx,
      &options.get("finishFlush")?,
      "options.finishFlush",
      bounds,
      self.finish,
    )?;
    #[allow(
      clippy::cast_possible_truncation,
      clippy::cast_sign_loss,
      clippy::cast_precision_loss
    )] // Within bounds.
    let most = within(
      ctx,
      &options.get("maxOutputLength")?,
      "options.maxOutputLength",
      [1.0, 9_007_199_254_740_991.0],
      MOST as f64,
    )? as usize;
    self.most = most.min(MOST);
    let strict: Value<'js> = options.get("rejectGarbageAfterEnd")?;
    if !strict.is_undefined() {
      self.setup.strict = check::boolean(ctx, &strict, "options.rejectGarbageAfterEnd")?;
    }
    self.info = check::truthy(&options.get("info")?)?;
    Ok(())
  }
}
