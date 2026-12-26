//! The memory of an `ArrayBuffer`, moved from one realm to another where it is.
//!
//! The engine can take the memory of a buffer away, but only to free it. Whose memory it
//! is decides how that is kept from happening: what Rust gave the engine is told to stay
//! as it is let go of, and what the engine allocated is held back by the realm's
//! allocator, which hears of every block that is freed.
//!
//! The engine does not say whose it is. It is seen from what the buffer would be freed
//! with, at a place that is looked for once a realm, in buffers that are known.

#![allow(unsafe_code)]

use std::any::Any;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

use rquickjs::{ArrayBuffer, Ctx, Error, JsLifetime, Object, Result, qjs};

use super::weight;

/// From how many bytes on it pays to move a buffer.
pub(crate) const LARGE: usize = 16 * 1024;

/// What the engine has before a block of its own.
const HEADER: usize = 8;

/// A realm's allocator, as far as it lets go of blocks.
#[derive(Clone)]
pub struct Blocks {
  /// The block that is not to be freed when the engine next says so. The allocator puts
  /// null here as it leaves it be.
  pub parting: Arc<AtomicPtr<u8>>,
  /// Frees a block that was left be, on any thread, whether or not the realm is still there.
  pub free: unsafe fn(*mut u8),
}

// SAFETY: holds no value of a script's.
unsafe impl JsLifetime<'_> for Blocks {
  type Changed<'to> = Blocks;
}

/// Bytes that belong to no realm.
pub(crate) enum Loose {
  Copied(Vec<u8>),
  /// What Rust had given to the engine.
  Given(Box<dyn AsMut<[u8]> + Send>),
  Engine(Block),
}

pub(crate) struct Block {
  start: *mut u8,
  length: usize,
  free: unsafe fn(*mut u8),
}

// SAFETY: nobody else has the block, and any thread may free it.
unsafe impl Send for Block {}

impl Drop for Block {
  fn drop(&mut self) {
    // SAFETY: the allocator's block starts before the engine's header, and is freed once.
    unsafe { (self.free)(self.start.sub(HEADER)) }
  }
}

impl Default for Loose {
  fn default() -> Self {
    Self::Copied(Vec::new())
  }
}

impl AsMut<[u8]> for Loose {
  fn as_mut(&mut self) -> &mut [u8] {
    match self {
      Self::Copied(bytes) => bytes,
      Self::Given(bytes) => (**bytes).as_mut(),
      // SAFETY: the memory of what was a buffer of that length.
      Self::Engine(block) => unsafe { std::slice::from_raw_parts_mut(block.start, block.length) },
    }
  }
}

impl Loose {
  pub fn of<T: AsMut<[u8]> + Send + 'static>(bytes: T) -> Self {
    let mut bytes = Some(bytes);
    if let Some(known) = (&mut bytes as &mut dyn Any).downcast_mut::<Option<Self>>() {
      return known.take().unwrap_or_default();
    }
    bytes.map_or_else(Self::default, |bytes| Self::Given(Box::new(bytes)))
  }
}

/// Where in the engine's record of a buffer its free function is and what that is given,
/// in words, and which function the engine has for its own.
#[derive(Clone, Copy)]
struct Places {
  free: usize,
  owner: usize,
  engine: usize,
}

struct Known(Option<Places>);

// SAFETY: numbers.
unsafe impl JsLifetime<'_> for Known {
  type Changed<'to> = Known;
}

/// The engine's record of a buffer, and how many words of it there are.
///
/// # Safety
///
/// `value` is a live `ArrayBuffer`.
unsafe fn record(ctx: &Ctx<'_>, value: qjs::JSValue) -> (*const usize, usize) {
  unsafe {
    let record = qjs::JS_GetOpaque(value, qjs::JS_GetClassID(value));
    if record.is_null() {
      return (std::ptr::null(), 0);
    }
    let size = qjs::js_malloc_usable_size(ctx.as_raw().as_ptr(), record);
    (record.cast(), size as usize / size_of::<usize>())
  }
}

fn look(ctx: &Ctx<'_>) -> Result<Option<Places>> {
  let (ours, owner) = weight::owned(ctx, vec![0_u8])?;
  let theirs = ArrayBuffer::new_copy(ctx.clone(), [0_u8])?;
  // SAFETY: two live buffers, whose records are read no further than they go.
  unsafe {
    let (record, words) = record(ctx, ours.as_value().as_raw());
    let find = |wanted: usize| {
      let mut found = (0..words).filter(|at| record.add(*at).read() == wanted);
      found.next().filter(|_| found.next().is_none())
    };
    let (Some(free), Some(owner)) = (find(weight::free as *const () as usize), find(owner as usize)) else {
      return Ok(None);
    };
    let (record, words) = self::record(ctx, theirs.as_value().as_raw());
    Ok((free < words).then(|| Places {
      free,
      owner,
      engine: record.add(free).read(),
    }))
  }
}

fn places(ctx: &Ctx<'_>) -> Result<Option<Places>> {
  if let Some(known) = ctx.userdata::<Known>() {
    return Ok(known.0);
  }
  let places = look(ctx)?;
  super::userdata::keep(ctx, Known(places));
  Ok(places)
}

/// Whose the memory of a buffer is.
enum Whose {
  /// Rust's, with what it is freed with.
  Ours(*mut c_void),
  Engine(Blocks),
}

/// The memory of `buffer` and whose that is, if it can be moved.
fn whose(ctx: &Ctx<'_>, buffer: &Object<'_>) -> Result<Option<(NonNull<[u8]>, Whose)>> {
  let raw = buffer.as_value().as_raw();
  let Some(memory) = ArrayBuffer::from_object(buffer.clone()).and_then(|buffer| buffer.as_raw()) else {
    return Ok(None);
  };
  // SAFETY: a live buffer, of which a mark is read.
  let is_fixed = unsafe { qjs::JS_IsImmutableArrayBuffer(raw) } > 0;
  if memory.len() < LARGE || is_fixed || buffer.get("resizable")? {
    return Ok(None);
  }
  let Some(places) = places(ctx)? else { return Ok(None) };
  // SAFETY: a live buffer, whose record has these places as those of `look` had.
  let (free, owner) = unsafe {
    let (record, words) = record(ctx, raw);
    if places.free.max(places.owner) >= words {
      return Ok(None);
    }
    (record.add(places.free).read(), record.add(places.owner).read())
  };
  let whose = if free == weight::free as *const () as usize {
    Some(Whose::Ours(owner as *mut c_void))
  } else if free == places.engine {
    ctx
      .userdata::<Blocks>()
      .map(|blocks| Whose::Engine(Blocks::clone(&blocks)))
  } else {
    None
  };
  Ok(whose.map(|whose| (memory, whose)))
}

/// Whether [`take`] has an answer for `buffer`.
pub(crate) fn can_move(ctx: &Ctx<'_>, buffer: &Object<'_>) -> Result<bool> {
  Ok(whose(ctx, buffer)?.is_some())
}

/// Take the memory of `buffer`, which is left detached. `None` where it cannot be moved,
/// and then nothing has changed.
pub(crate) fn take(ctx: &Ctx<'_>, buffer: &Object<'_>) -> Result<Option<Loose>> {
  let Some((memory, whose)) = whose(ctx, buffer)? else {
    return Ok(None);
  };
  let raw = buffer.as_value().as_raw();
  // SAFETY: a live buffer, which lets go of its memory here.
  let detach = || unsafe { qjs::JS_DetachArrayBuffer(ctx.as_raw().as_ptr(), raw) };
  match whose {
    // SAFETY: what the buffer is freed with, as was just read.
    Whose::Ours(owner) => Ok(Some(unsafe { weight::part(owner, detach) })),
    Whose::Engine(blocks) => {
      let start = memory.cast::<u8>().as_ptr();
      // SAFETY: the engine has its header before every block.
      let block = unsafe { start.sub(HEADER) };
      blocks.parting.store(block, Ordering::Relaxed);
      detach();
      if !blocks.parting.swap(std::ptr::null_mut(), Ordering::Relaxed).is_null() {
        return Err(Error::Unknown);
      }
      Ok(Some(Loose::Engine(Block {
        start,
        length: memory.len(),
        free: blocks.free,
      })))
    },
  }
}
