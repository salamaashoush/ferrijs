//! Memory whose size a script chose.

use rquickjs::{Ctx, Result};

use crate::node::coded;

/// What an `ArrayBuffer` holds at most.
const MAX_BYTES: usize = i32::MAX as usize;

/// `length` zeroed bytes, or the `RangeError` a length beyond reach gets.
///
/// Rust aborts the process when an allocation fails, so a length that comes from a script is
/// checked here before anything is allocated for it.
pub fn zeroed(ctx: &Ctx<'_>, name: &str, length: usize) -> Result<Vec<u8>> {
  if length > MAX_BYTES {
    return Err(coded(
      ctx,
      "RangeError",
      "ERR_OUT_OF_RANGE",
      &format!("The value of \"{name}\" is out of range. It must be >= 0 && <= {MAX_BYTES}. Received {length}"),
    ));
  }
  super::weight::check_room(ctx, length)?;
  Ok(vec![0; length])
}
