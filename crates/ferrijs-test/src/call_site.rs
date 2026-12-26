//! Where in the user's source a call was written.
//!
//! Positions arrive as coordinates in the bundle `QuickJS` actually ran,
//! and are mapped back through that bundle's source map
//! (`ferrijs::source_map`, one registry per realm) before anyone sees
//! them.

use rquickjs::function::{FromParam, ParamRequirement, ParamsAccessor};

/// The whole calling stack, in bundled coordinates, captured at the
/// boundary.
///
/// A parameter type because an `Async` binding body first runs when the VM
/// executor polls it, by which time the frames a boxed `test.step` has to
/// name are gone. Taking it as a parameter runs the capture synchronously,
/// on the calling stack.
pub struct CallFrames(pub Vec<(String, u32, u32)>);

impl<'js> FromParam<'js> for CallFrames {
  fn param_requirement() -> ParamRequirement {
    ParamRequirement::none()
  }

  fn from_param<'a>(params: &mut ParamsAccessor<'a, 'js>) -> rquickjs::Result<Self> {
    Ok(Self(capture_frames(params.ctx())))
  }
}

pub use ferrijs::source_map::register_bundle;

pub(crate) use ferrijs::source_map::{capture_frame, capture_frames};

#[cfg(test)]
mod tests {
  use ferrijs::source_map::parse_js_frames;

  #[test]
  fn skips_the_capture_frame_and_reads_the_caller() {
    // The `eval_script` frame is the capture itself and `native` is the
    // binding it was called from; the caller is the first module frame.
    let stack = "Error\n    at eval_script:1:4\n    at register (native)\n    at tests.js:42:7\n    at tests.js:1:1";
    let (file, line, col) = parse_js_frames(stack).into_iter().next().expect("a module frame");
    assert_eq!((file.as_str(), line, col), ("tests.js", 42, 7));
  }

  #[test]
  fn every_module_frame_is_kept_for_a_boxed_step() {
    let stack = "Error\n    at eval_script:1:4\n    at step (native)\n    at helpers.ts:9:5\n    at spec.ts:15:3\n    at spec.ts:40:1";
    let frames = parse_js_frames(stack);
    assert_eq!(
      frames.iter().map(|(f, l, _)| (f.as_str(), *l)).collect::<Vec<_>>(),
      vec![("helpers.ts", 9), ("spec.ts", 15), ("spec.ts", 40)]
    );
  }
}
