use rquickjs::function::{FromParam, ParamRequirement, ParamsAccessor};
use rquickjs::{FromJs, Result};

/// An optional argument as JavaScript has them: `undefined` is the same as
/// nothing. rquickjs's own `Opt` converts whatever was passed, so a wrapper
/// that hands its arguments on fails for the ones it was not given.
pub struct Given<T>(pub Option<T>);

impl<'js, T: FromJs<'js>> FromParam<'js> for Given<T> {
  fn param_requirement() -> ParamRequirement {
    ParamRequirement::optional()
  }

  fn from_param<'a>(params: &mut ParamsAccessor<'a, 'js>) -> Result<Self> {
    if params.is_empty() {
      return Ok(Self(None));
    }
    let ctx = params.ctx().clone();
    let value = params.arg();
    if value.is_undefined() {
      return Ok(Self(None));
    }
    T::from_js(&ctx, value).map(|value| Self(Some(value)))
  }
}
