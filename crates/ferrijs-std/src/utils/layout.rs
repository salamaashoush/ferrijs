//! Objects of one layout made without the engine working the layout out for each.
//!
//! The engine finds a layout again only while an object has it. An object that is given
//! its members one by one goes through a layout for each of them, and those in between
//! are gone once the last object has moved on, so the next one makes them anew. An
//! object that stays at each step leaves the next to find them all.

#![allow(unsafe_code)]

use rquickjs::qjs;

/// Beyond it the steps cost more to make than a list mostly gets back.
const MOST: usize = 24;

/// How many layouts are held at a time: a document has few that repeat.
const LAYOUTS: usize = 8;

/// The steps on the way to one layout.
struct Held {
  /// All names but the last, which the last step has, so they stay what they are.
  names: Vec<qjs::JSAtom>,
  steps: Vec<qjs::JSValue>,
}

/// Layouts that are held for as long as this lives.
pub struct Layouts {
  ctx: *mut qjs::JSContext,
  held: Vec<Held>,
}

impl Drop for Layouts {
  fn drop(&mut self) {
    for step in self.held.drain(..).flat_map(|held| held.steps) {
      // SAFETY: objects of ours, of the context that `new` was given.
      unsafe { qjs::JS_FreeValue(self.ctx, step) };
    }
  }
}

impl Layouts {
  /// # Safety
  ///
  /// `ctx` is live, held by this thread and outlives the answer.
  #[must_use]
  pub const unsafe fn new(ctx: *mut qjs::JSContext) -> Self {
    Self { ctx, held: Vec::new() }
  }

  /// Whether it pays to hold the layout of so many members for so many objects yet to be
  /// made. Holding it costs what one and a half objects a member get back.
  #[must_use]
  pub const fn pays(&self, members: usize, objects: usize) -> bool {
    members > 1 && members <= MOST && objects >= members * 2 && self.held.len() < LAYOUTS
  }

  /// Hold the layout of a plain object with these members, put in this order.
  ///
  /// Where the engine has no room for it, it is not held, which only makes the objects
  /// slower to build.
  ///
  /// # Safety
  ///
  /// The names are live ones of the context.
  pub unsafe fn hold(&mut self, names: &[qjs::JSAtom]) {
    let Some((_, names)) = names.split_last() else { return };
    if self.held.iter().any(|held| held.names == names) {
      return;
    }
    let mut steps = Vec::with_capacity(names.len());
    let is_held = (1..=names.len()).all(|count| {
      let step = unsafe { qjs::JS_NewObject(self.ctx) };
      if unsafe { qjs::JS_IsException(step) } {
        return false;
      }
      steps.push(step);
      let flags = qjs::JS_PROP_C_W_E.cast_signed();
      names[..count]
        .iter()
        .all(|name| unsafe { qjs::JS_DefinePropertyValue(self.ctx, step, *name, qjs::JS_NULL, flags) } >= 0)
    });
    if is_held {
      let names = names.to_vec();
      self.held.push(Held { names, steps });
      return;
    }
    for step in steps {
      unsafe { qjs::JS_FreeValue(self.ctx, step) };
    }
    unsafe { qjs::JS_FreeValue(self.ctx, qjs::JS_GetException(self.ctx)) };
  }
}
