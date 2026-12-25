//! `util.MIMEType` and `util.MIMEParams`, after Node 27's `internal/mime`.

use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{Array, Class, Coerced, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};

use crate::node::coded;

const SPACES: [char; 4] = [' ', '\t', '\n', '\r'];

fn is_token(c: char) -> bool {
  c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

fn is_quotable(c: char) -> bool {
  matches!(c, '\t' | ' '..='~' | '\u{80}'..='\u{ff}')
}

fn invalid(ctx: &Ctx<'_>, what: &str, text: &str, is_valid: fn(char) -> bool) -> rquickjs::Error {
  let mut message = format!("The MIME syntax for a {what} in \"{text}\" is invalid");
  let mut place = 0;
  for c in text.chars() {
    if !is_valid(c) {
      message = format!("{message} at {place}");
      break;
    }
    place += c.len_utf16();
  }
  coded(ctx, "TypeError", "ERR_INVALID_MIME_SYNTAX", &message)
}

fn is_name(text: &str) -> bool {
  !text.is_empty() && text.chars().all(is_token)
}

/// `value` as it is written: in quotes where it must be.
fn encode(value: &str) -> String {
  if is_name(value) {
    return value.to_owned();
  }
  format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

type Pairs = Vec<(String, String)>;

fn read_params(text: &str) -> Pairs {
  let mut pairs: Pairs = Vec::new();
  let mut rest = text;
  while !rest.is_empty() {
    rest = rest.trim_start_matches(SPACES);
    let end = rest.find([';', '=']).unwrap_or(rest.len());
    let name = rest[..end].to_ascii_lowercase();
    let Some(after) = rest[end..].strip_prefix('=') else {
      rest = rest.get(end + 1..).unwrap_or_default();
      continue;
    };
    if after.is_empty() {
      break;
    }
    let value = if let Some(quoted) = after.strip_prefix('"') {
      let mut value = String::new();
      let mut chars = quoted.char_indices();
      let mut ended = quoted.len();
      while let Some((at, c)) = chars.next() {
        match c {
          '"' => {
            ended = at + 1;
            break;
          },
          '\\' => value.push(chars.next().map_or('\\', |(_, c)| c)),
          c => value.push(c),
        }
      }
      let left = &quoted[ended..];
      rest = left.find(';').map_or("", |at| &left[at + 1..]);
      Some(value)
    } else {
      let end = after.find(';').unwrap_or(after.len());
      rest = after.get(end + 1..).unwrap_or_default();
      Some(after[..end].trim_end_matches(SPACES).to_owned()).filter(|value| !value.is_empty())
    };
    if let Some(value) = value.filter(|value| value.chars().all(is_quotable))
      && is_name(&name)
      && !pairs.iter().any(|(known, _)| *known == name)
    {
      pairs.push((name, value));
    }
  }
  pairs
}

#[rquickjs::class]
#[derive(Trace, JsLifetime, Default)]
pub struct MIMEParams {
  #[qjs(skip_trace)]
  pairs: Pairs,
}

fn text(value: &Coerced<String>) -> String {
  value.0.to_ascii_lowercase()
}

impl MIMEParams {
  fn shown(&self) -> String {
    let shown: Vec<_> = self
      .pairs
      .iter()
      .map(|(name, value)| format!("{name}={}", encode(value)))
      .collect();
    shown.join(";")
  }

  /// An iterator over what `item` makes of each.
  fn each<'js>(&self, ctx: &Ctx<'js>, item: impl Fn(&(String, String)) -> Result<Value<'js>>) -> Result<Value<'js>> {
    let list = Array::new(ctx.clone())?;
    for (at, pair) in self.pairs.iter().enumerate() {
      list.set(at, item(pair)?)?;
    }
    let iterate: Function<'js> = list.as_object().get(rquickjs::atom::PredefinedAtom::SymbolIterator)?;
    iterate.call((This(list),))
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl MIMEParams {
  #[qjs(constructor)]
  pub fn new() -> Self {
    Self::default()
  }

  pub fn delete(&mut self, name: Coerced<String>) {
    let name = text(&name);
    self.pairs.retain(|(known, _)| *known != name);
  }

  pub fn get<'js>(&self, ctx: Ctx<'js>, name: Coerced<String>) -> Result<Value<'js>> {
    let name = text(&name);
    let found = self.pairs.iter().find(|(known, _)| *known == name);
    match found {
      Some((_, value)) => value.as_str().into_js(&ctx),
      None => Ok(Value::new_null(ctx)),
    }
  }

  pub fn has(&self, name: Coerced<String>) -> bool {
    let name = text(&name);
    self.pairs.iter().any(|(known, _)| *known == name)
  }

  pub fn set(&mut self, ctx: Ctx<'_>, name: Coerced<String>, value: Coerced<String>) -> Result<()> {
    let name = text(&name);
    if !is_name(&name) {
      return Err(invalid(&ctx, "parameter name", &name, is_token));
    }
    if !value.0.chars().all(is_quotable) {
      return Err(invalid(&ctx, "parameter value", &value.0, is_quotable));
    }
    match self.pairs.iter_mut().find(|(known, _)| *known == name) {
      Some((_, known)) => *known = value.0,
      None => self.pairs.push((name, value.0)),
    }
    Ok(())
  }

  pub fn entries<'js>(&self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    self.each(&ctx, |(name, value)| vec![name.as_str(), value.as_str()].into_js(&ctx))
  }

  pub fn keys<'js>(&self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    self.each(&ctx, |(name, _)| name.as_str().into_js(&ctx))
  }

  pub fn values<'js>(&self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    self.each(&ctx, |(_, value)| value.as_str().into_js(&ctx))
  }

  #[qjs(rename = rquickjs::atom::PredefinedAtom::SymbolIterator)]
  pub fn iterate<'js>(&self, ctx: Ctx<'js>) -> Result<Value<'js>> {
    self.entries(ctx)
  }

  #[allow(clippy::inherent_to_string)] // The method a script calls.
  pub fn to_string(&self) -> String {
    self.shown()
  }

  #[qjs(rename = "toJSON")]
  pub fn to_json(&self) -> String {
    self.shown()
  }
}

#[rquickjs::class]
#[derive(Trace, JsLifetime)]
pub struct MIMEType<'js> {
  #[qjs(skip_trace)]
  kind: String,
  #[qjs(skip_trace)]
  subtype: String,
  params: Class<'js, MIMEParams>,
}

/// The type, the subtype and the text of the parameters, or which of the first
/// two is wrong.
fn split(text: &str) -> std::result::Result<(String, String, &str), (&'static str, &str)> {
  let trimmed = text.trim_matches(SPACES);
  let (kind, rest) = trimmed.split_once('/').ok_or(("type", trimmed))?;
  if !is_name(kind) {
    return Err(("type", kind));
  }
  let (subtype, params) = rest.split_once(';').unwrap_or((rest, ""));
  let subtype = subtype.trim_end_matches(SPACES);
  if !is_name(subtype) {
    return Err(("subtype", subtype));
  }
  Ok((kind.to_ascii_lowercase(), subtype.to_ascii_lowercase(), params))
}

impl<'js> MIMEType<'js> {
  fn read(ctx: &Ctx<'js>, text: &str) -> Result<Self> {
    let (kind, subtype, params) = split(text).map_err(|(what, part)| {
      // The place is counted within the part, and the whole is shown.
      let mut place = 0;
      let mut message = format!("The MIME syntax for a {what} in \"{text}\" is invalid");
      if part.contains(|c| !is_token(c)) && (what == "subtype" || text.contains('/')) {
        place += part
          .chars()
          .take_while(|c| is_token(*c))
          .map(char::len_utf16)
          .sum::<usize>();
        message = format!("{message} at {place}");
      }
      coded(ctx, "TypeError", "ERR_INVALID_MIME_SYNTAX", &message)
    })?;
    let pairs = read_params(params);
    Ok(Self {
      kind,
      subtype,
      params: Class::instance(ctx.clone(), MIMEParams { pairs })?,
    })
  }

  fn shown(&self) -> String {
    let params = self.params.borrow().shown();
    if params.is_empty() {
      return format!("{}/{}", self.kind, self.subtype);
    }
    format!("{}/{};{params}", self.kind, self.subtype)
  }
}

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> MIMEType<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, text: Opt<Coerced<String>>) -> Result<Self> {
    let text = text.0.map_or_else(|| "undefined".to_owned(), |text| text.0);
    Self::read(&ctx, &text)
  }

  #[qjs(static)]
  pub fn parse(ctx: Ctx<'js>, text: Opt<Coerced<String>>) -> Result<Value<'js>> {
    let text = text.0.map_or_else(|| "undefined".to_owned(), |text| text.0);
    if split(&text).is_err() {
      return Ok(Value::new_null(ctx));
    }
    Class::instance(ctx.clone(), Self::read(&ctx, &text)?)?.into_js(&ctx)
  }

  #[qjs(get, rename = "type", configurable)]
  pub fn kind(&self) -> String {
    self.kind.clone()
  }

  #[qjs(set, rename = "type", configurable)]
  pub fn set_kind(&mut self, ctx: Ctx<'js>, value: Coerced<String>) -> Result<()> {
    if !is_name(&value.0) {
      return Err(invalid(&ctx, "type", &value.0, is_token));
    }
    self.kind = text(&value);
    Ok(())
  }

  #[qjs(get, configurable)]
  pub fn subtype(&self) -> String {
    self.subtype.clone()
  }

  #[qjs(set, rename = "subtype", configurable)]
  pub fn set_subtype(&mut self, ctx: Ctx<'js>, value: Coerced<String>) -> Result<()> {
    if !is_name(&value.0) {
      return Err(invalid(&ctx, "subtype", &value.0, is_token));
    }
    self.subtype = text(&value);
    Ok(())
  }

  #[qjs(get, configurable)]
  pub fn essence(&self) -> String {
    format!("{}/{}", self.kind, self.subtype)
  }

  #[qjs(get, configurable)]
  pub fn params(&self) -> Class<'js, MIMEParams> {
    self.params.clone()
  }

  #[allow(clippy::inherent_to_string)] // The method a script calls.
  pub fn to_string(&self) -> String {
    self.shown()
  }

  #[qjs(rename = "toJSON")]
  pub fn to_json(&self) -> String {
    self.shown()
  }
}

pub(super) fn install<'js>(ctx: &Ctx<'js>, util: &Object<'js>) -> Result<()> {
  Class::<MIMEType<'js>>::define(util)?;
  Class::<MIMEParams>::define(util)?;
  let _ = ctx;
  Ok(())
}
