//! `URLPattern` (<https://urlpattern.spec.whatwg.org/>).
//!
//! The `urlpattern` crate parses and canonicalises; the matching runs on the
//! realm's own `RegExp`, since a pattern's custom groups
//! are `ECMAScript` regular expressions and the crate's engine is not one.

use rquickjs::class::Trace;
use rquickjs::function::Constructor;
use rquickjs::object::Property;
use rquickjs::{Array, Class, Ctx, Exception, JsLifetime, Object, Result, Value};
use urlpattern::quirks::{self, EcmaRegexp, StringOrInit, UrlPatternInit};
use urlpattern::regexp::RegExp;
use urlpattern::{RegexSyntax, UrlPatternOptions};

use crate::events::extended::{hidden, tag};
use crate::node::check::truthy;
use crate::node::render::text_of;
use crate::utils::native::{Call, Native, apply, class, getter, methods};

const COMPONENTS: [&str; 8] = [
  "protocol", "username", "password", "hostname", "port", "pathname", "search", "hash",
];

/// A pattern as an instance keeps it.
#[rquickjs::class]
#[derive(Trace, JsLifetime)]
struct Compiled<'js> {
  /// Each component's pattern, expression and the names of its groups.
  components: Vec<Component<'js>>,
  #[qjs(skip_trace)]
  has_groups: bool,
}

#[derive(Trace, JsLifetime, Clone)]
struct Component<'js> {
  #[qjs(skip_trace)]
  pattern: String,
  regexp: Object<'js>,
  #[qjs(skip_trace)]
  groups: Vec<String>,
}

/// The source of a component's expression, left for the realm to compile.
struct Source(String);

impl RegExp for Source {
  fn syntax() -> RegexSyntax {
    RegexSyntax::EcmaScript
  }

  fn parse(pattern: &str, _flags: &str, _force_eval: bool) -> std::result::Result<Self, ()> {
    Ok(Self(pattern.to_owned()))
  }

  /// Asked only while parsing, whether the protocol can be a special scheme
  /// (which decides how the path is encoded).
  fn matches<'a>(&self, text: &'a str) -> Option<Vec<Option<&'a str>>> {
    EcmaRegexp::parse(&self.0, "", false).ok()?.matches(text)
  }

  fn pattern_string(&self) -> &str {
    &self.0
  }
}

/// The `(USVString or URLPatternInit)` of the specification, and the same for a
/// result to show.
fn to_input<'js>(ctx: &Ctx<'js>, given: &Value<'js>) -> Result<(StringOrInit<'static>, Value<'js>)> {
  let shown = Object::new(ctx.clone())?;
  let mut init = UrlPatternInit::default();
  if let Some(given) = given.as_object() {
    for name in COMPONENTS.into_iter().chain(["baseURL"]) {
      let value: Value<'js> = given.get(name)?;
      if value.is_undefined() {
        continue;
      }
      let value = text_of(&value)?;
      shown.set(name, value.as_str())?;
      let place = match name {
        "protocol" => &mut init.protocol,
        "username" => &mut init.username,
        "password" => &mut init.password,
        "hostname" => &mut init.hostname,
        "port" => &mut init.port,
        "pathname" => &mut init.pathname,
        "search" => &mut init.search,
        "hash" => &mut init.hash,
        _ => &mut init.base_url,
      };
      *place = Some(value);
    }
  } else if !given.is_undefined() && !given.is_null() {
    let text = text_of(given)?;
    let shown = rquickjs::String::from_str(ctx.clone(), &text)?.into_value();
    return Ok((StringOrInit::String(text.into()), shown));
  }
  Ok((StringOrInit::Init(init), shown.into_value()))
}

fn invalid(ctx: &Ctx<'_>, error: &urlpattern::Error) -> rquickjs::Error {
  Exception::throw_type(ctx, &format!("Invalid URLPattern: {error}"))
}

/// The specification compiles with `v`. quickjs-ng refuses a literal `-`
/// outside a class under that flag, which hostnames are full of, and what it
/// refuses for that reason means the same under `u`.
fn compile<'js>(ctx: &Ctx<'js>, source: &str, ignore_case: bool) -> Result<Object<'js>> {
  let class: Constructor<'js> = ctx.globals().get("RegExp")?;
  let case = if ignore_case { "i" } else { "" };
  if let Ok(made) = class.construct((source, format!("{case}v"))) {
    return Ok(made);
  }
  let _ = ctx.catch();
  class.construct((source, format!("{case}u")))
}

fn make<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let made = if call.this_ref().is_function() {
    call.made(&call.held_as(0)?)?
  } else {
    None
  };
  let Some(made) = made else {
    return Err(Exception::throw_type(ctx, "Constructor URLPattern requires 'new'"));
  };
  let (mut base, mut options) = (None, call.arg(1));
  if options.is_undefined() {
    options = call.arg(2);
  } else if !options.is_object() && !options.is_null() {
    base = Some(text_of(&options)?);
    options = call.arg(2);
  }
  let ignore_case = match options.as_object() {
    Some(options) => truthy(&options.get("ignoreCase")?)?,
    None => false,
  };
  let options = UrlPatternOptions {
    ignore_case,
    regex_syntax: RegexSyntax::EcmaScript,
  };
  let (input, _) = to_input(ctx, &call.arg(0))?;
  let pattern = quirks::process_construct_pattern_input(input, base.as_deref())
    .and_then(|init| quirks::parse_pattern::<Source>(init, options))
    .map_err(|error| invalid(ctx, &error))?;
  let has_groups = pattern.has_regexp_groups;
  let parts = [
    pattern.protocol,
    pattern.username,
    pattern.password,
    pattern.hostname,
    pattern.port,
    pattern.pathname,
    pattern.search,
    pattern.hash,
  ];
  let mut components = Vec::with_capacity(parts.len());
  for (name, part) in COMPONENTS.iter().zip(parts) {
    let regexp = compile(ctx, &part.regexp_string, ignore_case).or_else(|error| {
      let cause = crate::utils::native::caught(ctx, error)?;
      let options = Object::new(ctx.clone())?;
      options.set("cause", cause)?;
      let class: Constructor<'js> = ctx.globals().get("TypeError")?;
      let message = format!("Invalid {name} pattern '{}'", part.pattern_string);
      Err(ctx.throw(class.construct((message, options))?))
    })?;
    components.push(Component {
      pattern: part.pattern_string,
      regexp,
      groups: part.group_name_list,
    });
  }
  let compiled = Class::instance(ctx.clone(), Compiled { components, has_groups })?;
  made.prop(hidden(ctx, PATTERN)?, Property::from(compiled))?;
  call.answer(made)
}

const PATTERN: &str = "ferrijs.urlPattern";

fn compiled<'js>(call: &Call<'_, 'js>) -> Result<Class<'js, Compiled<'js>>> {
  let known = match call.this().as_object() {
    Some(this) => this.get::<_, Option<Class<'js, Compiled<'js>>>>(hidden(call.ctx(), PATTERN)?)?,
    None => None,
  };
  known.ok_or_else(|| Exception::throw_type(call.ctx(), "Illegal invocation"))
}

/// `exec`: each component's text and groups, or `None` where one differs.
fn matched<'js>(call: &Call<'_, 'js>) -> Result<Option<Object<'js>>> {
  let ctx = call.ctx();
  let components = compiled(call)?.borrow().components.clone();
  let (input, shown) = to_input(ctx, &call.arg(0))?;
  let base = call.arg(1);
  let base = if base.is_undefined() {
    None
  } else {
    Some(text_of(&base)?)
  };
  let processed = quirks::process_match_input(input, base.as_deref()).map_err(|error| invalid(ctx, &error))?;
  let Some(found) = processed.and_then(|(input, _)| quirks::parse_match_input(input)) else {
    return Ok(None);
  };
  let texts = [
    found.protocol,
    found.username,
    found.password,
    found.hostname,
    found.port,
    found.pathname,
    found.search,
    found.hash,
  ];
  let inputs = Array::new(ctx.clone())?;
  inputs.set(0, shown)?;
  if let Some(base) = base {
    inputs.set(1, base)?;
  }
  let result = Object::new(ctx.clone())?;
  result.set("inputs", inputs)?;
  for ((name, component), text) in COMPONENTS.iter().zip(&components).zip(texts) {
    let subject = rquickjs::String::from_str(ctx.clone(), &text)?.into_value();
    let exec: Value<'js> = component.regexp.get("exec")?;
    let found = apply(&exec, component.regexp.as_value(), std::slice::from_ref(&subject))?;
    let Some(found) = found.as_object() else {
      return Ok(None);
    };
    let groups = Object::new(ctx.clone())?;
    for (at, group) in component.groups.iter().enumerate() {
      groups.set(group.as_str(), found.get::<_, Value<'js>>((at + 1).to_string())?)?;
    }
    let part = Object::new(ctx.clone())?;
    part.set("input", subject)?;
    part.set("groups", groups)?;
    result.set(*name, part)?;
  }
  Ok(Some(result))
}

fn pattern<'js>(call: &Call<'_, 'js>, at: usize) -> Result<Value<'js>> {
  let compiled = compiled(call)?;
  let compiled = compiled.borrow();
  call.answer(compiled.components[at].pattern.as_str())
}

const GETTERS: [Native; COMPONENTS.len()] = [
  |call| pattern(&call, 0),
  |call| pattern(&call, 1),
  |call| pattern(&call, 2),
  |call| pattern(&call, 3),
  |call| pattern(&call, 4),
  |call| pattern(&call, 5),
  |call| pattern(&call, 6),
  |call| pattern(&call, 7),
];

/// # Errors
///
/// Propagates the global write.
pub fn install(ctx: &Ctx<'_>) -> Result<()> {
  let prototype = Object::new(ctx.clone())?;
  let made = class(ctx, "URLPattern", 0, &prototype, &[], make)?;
  for (name, read) in COMPONENTS.iter().zip(GETTERS) {
    getter(&prototype, true, name, read)?;
  }
  getter(&prototype, true, "hasRegExpGroups", |call| {
    let has = compiled(&call)?.borrow().has_groups;
    call.answer(has)
  })?;
  methods(
    &prototype,
    true,
    &[
      ("test", 0, |call| call.answer(matched(&call)?.is_some())),
      ("exec", 0, |call| match matched(&call)? {
        Some(result) => call.answer(result),
        None => call.answer(rquickjs::Null),
      }),
    ],
  )?;
  tag(&prototype, "URLPattern")?;
  ctx
    .globals()
    .prop("URLPattern", Property::from(made).writable().configurable())
}
