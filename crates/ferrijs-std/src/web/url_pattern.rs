//! `URLPattern` (<https://urlpattern.spec.whatwg.org/>).
//!
//! The `urlpattern` crate parses and canonicalises; the matching runs on the
//! realm's own `RegExp` (`url_pattern.js`), since a pattern's custom groups
//! are `ECMAScript` regular expressions and the crate's engine is not one.

use rquickjs::function::Func;
use rquickjs::object::Property;
use rquickjs::{Array, Ctx, Exception, Function, Object, Result, Value};
use urlpattern::quirks::{self, EcmaRegexp, StringOrInit, UrlPatternInit};
use urlpattern::regexp::RegExp;
use urlpattern::{RegexSyntax, UrlPatternOptions};

use crate::node::bundled::Bundled;

static URL_PATTERN: Bundled = Bundled::new("ferrijs:url_pattern", include_str!("url_pattern.js"));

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

fn to_input(value: &Value<'_>) -> Result<StringOrInit<'static>> {
  let Some(init) = value.as_object() else {
    return Ok(StringOrInit::String(value.get::<String>()?.into()));
  };
  Ok(StringOrInit::Init(UrlPatternInit {
    protocol: init.get("protocol")?,
    username: init.get("username")?,
    password: init.get("password")?,
    hostname: init.get("hostname")?,
    port: init.get("port")?,
    pathname: init.get("pathname")?,
    search: init.get("search")?,
    hash: init.get("hash")?,
    base_url: init.get("baseURL")?,
  }))
}

fn invalid(ctx: &Ctx<'_>, error: &urlpattern::Error) -> rquickjs::Error {
  Exception::throw_type(ctx, &format!("Invalid URLPattern: {error}"))
}

fn parse<'js>(ctx: Ctx<'js>, input: Value<'js>, base: Option<String>, ignore_case: bool) -> Result<Object<'js>> {
  let options = UrlPatternOptions {
    ignore_case,
    regex_syntax: RegexSyntax::EcmaScript,
  };
  let pattern = quirks::process_construct_pattern_input(to_input(&input)?, base.as_deref())
    .and_then(|init| quirks::parse_pattern::<Source>(init, options))
    .map_err(|error| invalid(&ctx, &error))?;
  let components = Array::new(ctx.clone())?;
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
  for (index, part) in parts.into_iter().enumerate() {
    let component = Array::new(ctx.clone())?;
    component.set(0, part.pattern_string)?;
    component.set(1, part.regexp_string)?;
    component.set(2, part.group_name_list)?;
    components.set(index, component)?;
  }
  let out = Object::new(ctx)?;
  out.set("components", components)?;
  out.set("hasRegExpGroups", pattern.has_regexp_groups)?;
  Ok(out)
}

/// The components `input` is matched by, or `None` when it is no URL.
fn match_input<'js>(ctx: Ctx<'js>, input: Value<'js>, base: Option<String>) -> Result<Option<Vec<String>>> {
  let processed =
    quirks::process_match_input(to_input(&input)?, base.as_deref()).map_err(|error| invalid(&ctx, &error))?;
  Ok(
    processed
      .and_then(|(input, _)| quirks::parse_match_input(input))
      .map(|m| {
        vec![
          m.protocol, m.username, m.password, m.hostname, m.port, m.pathname, m.search, m.hash,
        ]
      }),
  )
}

/// # Errors
///
/// Propagates the module's evaluation and the global write.
pub fn install(ctx: &Ctx<'_>) -> Result<()> {
  let factory: Function<'_> = URL_PATTERN.evaluate(ctx)?.get()?;
  let class: Value<'_> = factory.call((Func::from(parse), Func::from(match_input)))?;
  ctx
    .globals()
    .prop("URLPattern", Property::from(class).writable().configurable())
}
