//! `util.debuglog`: a log that `NODE_DEBUG` turns on.

use rquickjs::{Ctx, JsLifetime, Object, Result, Value};

use super::style::should_colorize;
use super::wrap::{text, warn};
use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::{Call, accessor, apply, native};

/// The sections `NODE_DEBUG` names, in upper case, as it was at first.
#[derive(JsLifetime)]
struct Wanted(Vec<String>);

/// Whether `name` is what `pattern` says, in which `*` is any text.
fn matches(pattern: &str, name: &str) -> bool {
  let mut parts = pattern.split('*');
  let first = parts.next().unwrap_or_default();
  let Some(mut rest) = name.strip_prefix(first) else {
    return false;
  };
  let mut parts = parts.peekable();
  if parts.peek().is_none() {
    return rest.is_empty();
  }
  while let Some(part) = parts.next() {
    if parts.peek().is_none() {
      return rest.ends_with(part);
    }
    match rest.find(part) {
      Some(at) => rest = &rest[at + part.len()..],
      None => return false,
    }
  }
  true
}

fn is_wanted(ctx: &Ctx<'_>, section: &str) -> Result<bool> {
  if ctx.userdata::<Wanted>().is_none() {
    let process = crate::node::process::process_object(ctx)?;
    let mut wanted = Vec::new();
    if let Some(env) = process.get::<_, Option<Object<'_>>>("env")? {
      let named: Value<'_> = env.get("NODE_DEBUG")?;
      if check::truthy(&named)? {
        wanted = text_of(&named)?.to_uppercase().split(',').map(str::to_owned).collect();
      }
    }
    crate::utils::userdata::keep(ctx, Wanted(wanted));
  }
  let wanted = ctx.userdata::<Wanted>();
  Ok(wanted.is_some_and(|wanted| wanted.0.iter().any(|pattern| matches(pattern, section))))
}

fn is_enabled<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let section = text_of(&call.held(0))?;
  call.answer(is_wanted(call.ctx(), &section)?)
}

/// Write one line of a section that is on.
fn write<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let section = text_of(&call.held(0))?;
  if !is_wanted(ctx, &section)? {
    return call.undefined();
  }
  let process = crate::node::process::process_object(ctx)?;
  let stderr: Object<'js> = process.get("stderr")?;
  let colors = should_colorize(ctx, stderr.as_value())?;
  let pid: Value<'js> = process.get("pid")?;
  let pid = text_of(&pid)?;
  let pid = if colors {
    format!("\u{1b}[33m{pid}\u{1b}[39m")
  } else {
    pid
  };
  let message = super::format_args(&call.args(0), colors)?;
  let line = text(ctx, &format!("{section} {pid}: {message}\n"))?;
  let write: Value<'js> = stderr.get("write")?;
  apply(&write, stderr.as_value(), &[line])?;
  call.undefined()
}

const SECTION: usize = 0;
const CALLBACK: usize = 1;
/// Undefined until it is first used, then whether it is on.
const STATE: usize = 2;
const WRITE: usize = 3;

fn log<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let state = call.held_ref(STATE);
  if state.is_undefined() {
    let section = text_of(&call.held(SECTION))?;
    let on = is_wanted(ctx, &section)?;
    call.hold(STATE, Value::new_bool(ctx.clone(), on));
    if on && matches!(section.as_str(), "HTTP" | "HTTP2") {
      let message = format!(
        "Setting the NODE_DEBUG environment variable to '{}' can expose sensitive data (such as passwords, tokens and \
         authentication headers) in the resulting log.",
        section.to_lowercase()
      );
      warn(ctx, &[text(ctx, &message)?])?;
    }
    if call.held_ref(CALLBACK).is_function() {
      let undefined = call.engine().undefined();
      call
        .held_ref(CALLBACK)
        .call(undefined.by_ref(), &[call.held_ref(WRITE)])?;
    }
  }
  if call.held_ref(STATE).is_true() {
    let undefined = call.engine().undefined();
    call.pass_on(call.held_ref(WRITE), undefined.by_ref(), 0)?;
  }
  call.undefined()
}

pub(super) fn debuglog<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let section = text(ctx, &text_of(&call.arg(0))?.to_uppercase())?;
  let writes = native(ctx, "debug", 0, std::slice::from_ref(&section), write)?;
  let held = [
    section.clone(),
    call.arg(1),
    Value::new_undefined(ctx.clone()),
    writes.clone().into_value(),
  ];
  let logger = native(ctx, "logger", 0, &held, log)?;
  for function in [&writes, &logger] {
    accessor(
      function,
      true,
      "enabled",
      std::slice::from_ref(&section),
      is_enabled,
      None,
    )?;
  }
  call.answer(logger)
}

#[cfg(test)]
mod tests {
  use super::matches;

  #[test]
  fn a_star_is_any_text() {
    for (pattern, name, is) in [
      ("NET", "NET", true),
      ("NET", "NETS", false),
      ("*", "HTTP", true),
      ("HTTP*", "HTTP2", true),
      ("*TP*2", "HTTP2", true),
      ("*TP*3", "HTTP2", false),
      ("A*A", "A", false),
    ] {
      assert_eq!(matches(pattern, name), is, "{pattern} against {name}");
    }
  }
}
