//! `URL`, after the [URL Standard](https://url.spec.whatwg.org/).

use std::cell::RefCell;
use std::rc::Rc;

use rquickjs::class::Trace;
use rquickjs::function::Opt;
use rquickjs::{Class, Ctx, FromJs, JsLifetime, Object, Result, Value, atom::PredefinedAtom};
use url::{Url, quirks};

use super::url_search_params::{Query, URLSearchParams};
use crate::node::{check, make_error};
use crate::utils::webidl::text;

/// See the [module](self).
#[derive(JsLifetime)]
#[rquickjs::class]
pub struct URL<'js> {
  query: Rc<Query>,
  /// Made when it is first read.
  params: RefCell<Option<Class<'js, URLSearchParams>>>,
}

impl<'js> Trace<'js> for URL<'js> {
  fn trace<'a>(&self, tracer: rquickjs::class::Tracer<'a, 'js>) {
    if let Ok(params) = self.params.try_borrow() {
      params.trace(tracer);
    }
  }
}

/// An argument that is made text of, whatever it is.
pub struct Text(String);

impl<'js> FromJs<'js> for Text {
  fn from_js(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Self> {
    text(ctx, &value).map(Self)
  }
}

type Shown<'js> = Result<rquickjs::String<'js>>;

#[rquickjs::methods(rename_all = "camelCase")]
impl<'js> URL<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>) -> Result<Self> {
    let (input, base) = given(&ctx, input, base)?;
    match parsed(&input, base.as_deref()) {
      Some(url) => Ok(Self::of(url)),
      None => Err(invalid(&ctx, &input, base.as_deref())),
    }
  }

  #[qjs(static)]
  pub fn can_parse(ctx: Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>) -> Result<bool> {
    let (input, base) = given(&ctx, input, base)?;
    Ok(parsed(&input, base.as_deref()).is_some())
  }

  #[qjs(static)]
  pub fn parse(ctx: Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>) -> Result<Value<'js>> {
    let (input, base) = given(&ctx, input, base)?;
    match parsed(&input, base.as_deref()) {
      Some(url) => Ok(Class::instance(ctx, Self::of(url))?.into_value()),
      None => Ok(Value::new_null(ctx)),
    }
  }

  #[qjs(get)]
  pub fn hash(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::hash)
  }

  #[qjs(set, rename = "hash")]
  pub fn set_hash(&self, hash: Text) {
    self.change(|url| quirks::set_hash(url, &hash.0));
  }

  #[qjs(get)]
  pub fn host(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::host)
  }

  #[qjs(set, rename = "host")]
  pub fn set_host(&self, host: Text) {
    self.change(|url| {
      let _ = quirks::set_host(url, &host.0);
    });
  }

  #[qjs(get)]
  pub fn hostname(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::hostname)
  }

  #[qjs(set, rename = "hostname")]
  pub fn set_hostname(&self, hostname: Text) {
    self.change(|url| {
      let _ = quirks::set_hostname(url, &hostname.0);
      super::strip_path_sentinel(url);
    });
  }

  #[qjs(get)]
  pub fn href(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::href)
  }

  #[qjs(set, rename = "href")]
  pub fn set_href(&self, ctx: Ctx<'js>, href: Text) -> Result<()> {
    let Some(new) = parsed(&href.0, None) else {
      return Err(invalid(&ctx, &href.0, None));
    };
    self.query.change_url(true, |url| *url = new);
    Ok(())
  }

  #[qjs(get)]
  #[must_use]
  pub fn origin(&self) -> String {
    self.read(|url| {
      // Of one within another only the web's own are told, which the `url` crate
      // does of any.
      if url.scheme() == "blob" {
        return match Url::parse(url.path()) {
          Ok(inner) if matches!(inner.scheme(), "http" | "https") => quirks::origin(&inner),
          _ => "null".into(),
        };
      }
      quirks::origin(url)
    })
  }

  #[qjs(get)]
  pub fn password(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::password)
  }

  #[qjs(set, rename = "password")]
  pub fn set_password(&self, password: Text) {
    self.change(|url| {
      let _ = quirks::set_password(url, &password.0);
    });
  }

  #[qjs(get)]
  pub fn pathname(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::pathname)
  }

  #[qjs(set, rename = "pathname")]
  pub fn set_pathname(&self, pathname: Text) {
    self.change(|url| {
      quirks::set_pathname(url, &pathname.0);
      if pathname.0.is_empty() {
        super::erase_empty_host_path(url);
      }
    });
  }

  #[qjs(get)]
  pub fn port(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::port)
  }

  #[qjs(set, rename = "port")]
  pub fn set_port(&self, port: Text) {
    // Those are not looked at, and what is nothing without them is no port: the one
    // there is stays, where nothing at all takes it away.
    let kept: String = port.0.chars().filter(|c| !matches!(c, '\t' | '\n' | '\r')).collect();
    if kept.is_empty() && !port.0.is_empty() {
      return;
    }
    self.change(|url| {
      let _ = quirks::set_port(url, &kept);
    });
  }

  #[qjs(get)]
  pub fn protocol(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::protocol)
  }

  #[qjs(set, rename = "protocol")]
  pub fn set_protocol(&self, protocol: Text) {
    self.change(|url| {
      let _ = quirks::set_protocol(url, &protocol.0);
    });
  }

  #[qjs(get)]
  pub fn search(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::search)
  }

  #[qjs(set, rename = "search")]
  pub fn set_search(&self, search: Text) {
    self.query.change_url(true, |url| quirks::set_search(url, &search.0));
  }

  #[qjs(get)]
  pub fn search_params(&self, ctx: Ctx<'js>) -> Result<Class<'js, URLSearchParams>> {
    if let Some(params) = &*self.params.borrow() {
      return Ok(params.clone());
    }
    let params = Class::instance(ctx, URLSearchParams::of(&self.query))?;
    self.params.replace(Some(params.clone()));
    Ok(params)
  }

  #[qjs(get)]
  pub fn username(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.part(ctx, quirks::username)
  }

  #[qjs(set, rename = "username")]
  pub fn set_username(&self, username: Text) {
    self.change(|url| {
      let _ = quirks::set_username(url, &username.0);
    });
  }

  #[qjs(rename = PredefinedAtom::ToJSON)]
  pub fn to_json(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.href(ctx)
  }

  #[qjs(rename = "toString")]
  pub fn shown(&self, ctx: Ctx<'js>) -> Shown<'js> {
    self.href(ctx)
  }
}

impl URL<'_> {
  #[must_use]
  pub fn of(url: Url) -> Self {
    Self {
      query: Rc::new(Query::of_url(url)),
      params: RefCell::new(None),
    }
  }

  /// Whether some text is one.
  #[must_use]
  pub fn is_valid(input: &str) -> bool {
    Url::parse(input).is_ok()
  }

  /// Read it, with its query as `searchParams` has it by now.
  ///
  /// # Panics
  ///
  /// Never: the list of a `URL` has one.
  #[allow(clippy::expect_used)] // As above.
  pub fn read<T>(&self, body: impl FnOnce(&Url) -> T) -> T {
    body(&self.query.url().expect("a URL"))
  }

  fn change(&self, body: impl FnOnce(&mut Url)) {
    self.query.change_url(false, body);
  }
}

impl<'js> URL<'js> {
  fn part(&self, ctx: Ctx<'js>, part: fn(&Url) -> &str) -> Shown<'js> {
    self.read(|url| rquickjs::String::from_str(ctx, part(url)))
  }
}

fn given<'js>(ctx: &Ctx<'js>, input: Opt<Value<'js>>, base: Opt<Value<'js>>) -> Result<(String, Option<String>)> {
  let Some(input) = input.0 else {
    return Err(check::missing(ctx, &["url"]));
  };
  let input = text(ctx, &input)?;
  let base = base.0.filter(|base| !base.is_undefined());
  Ok((input, base.map(|base| text(ctx, &base)).transpose()?))
}

/// What the parser is given, with what the `url` crate has otherwise put right.
fn parsed(input: &str, base: Option<&str>) -> Option<Url> {
  let mut url = match base {
    None => Url::parse(input).ok()?,
    Some(base) => {
      let base = super::preserve_file_url_host(base, Url::parse(base).ok()?);
      let mut url = base.join(input).ok()?;
      super::restore_file_url_host(&base, &mut url);
      url
    },
  };
  super::normalize_windows_drive_letter(&mut url);
  super::convert_trailing_space(&mut url);
  Some(url)
}

/// `ERR_INVALID_URL`, with what was given.
pub(super) fn invalid(ctx: &Ctx<'_>, input: &str, base: Option<&str>) -> rquickjs::Error {
  let made = make_error(ctx, "TypeError", Some("ERR_INVALID_URL"), "Invalid URL").and_then(|error| {
    let object: Object<'_> = error.get()?;
    object.set("input", input)?;
    if let Some(base) = base {
      object.set("base", base)?;
    }
    Ok(error)
  });
  match made {
    Ok(error) => ctx.throw(error),
    Err(error) => error,
  }
}
