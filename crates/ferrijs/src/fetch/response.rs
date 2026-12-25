//! `Response`, after the Fetch Standard.

use bytes::Bytes;
use ferrijs_fetch::Headers as List;
use ferrijs_fetch::headers::is_valid_value;
use ferrijs_std::utils::native::{Call, Native, getter, methods};
use ferrijs_std::utils::webidl::{byte_string, dictionary, member, text};
use rquickjs::class::Trace;
use rquickjs::function::{Opt, This};
use rquickjs::{Class, Coerced, Ctx, Exception, Null, Result, Value};

use super::body_init::{BodySource, ExtractedBody, apply_content_type, extract_body};
use super::headers::{Held, combined, list_of};
use super::members::{class, constructed, lives, on, tag};
use super::message::{self, Body, Taken, body_members};

/// `Response`.
#[derive(Trace)]
#[rquickjs::class(rename = "Response")]
pub struct FetchResponseJs<'js> {
  #[qjs(skip_trace)]
  status: u16,
  #[qjs(skip_trace)]
  status_text: String,
  #[qjs(skip_trace)]
  url: String,
  headers: Held<'js>,
  body: Body<'js>,
  #[qjs(skip_trace)]
  redirected: bool,
  #[qjs(skip_trace)]
  kind: &'static str,
}

lives!(FetchResponseJs);

/// What a script says of a response beside its body.
pub(crate) struct Init {
  pub status: u16,
  pub status_text: String,
  pub headers: List,
}

impl Init {
  pub fn read<'js>(ctx: &Ctx<'js>, init: Option<Value<'js>>) -> Result<Self> {
    let init = dictionary(ctx, init, "Response constructor")?;
    let headers = match member(init.as_ref(), "headers")? {
      Some(headers) => list_of(ctx, &headers)?,
      None => List::new(),
    };
    let status = match member(init.as_ref(), "status")? {
      Some(status) => number(&status)?,
      None => 200,
    };
    if !(200..=599).contains(&status) {
      let message = "init[\"status\"] must be in the range of 200 to 599, inclusive.";
      return Err(Exception::throw_range(ctx, message));
    }
    let status_text = match member(init.as_ref(), "statusText")? {
      Some(text) => byte_string(ctx, &text)?,
      None => String::new(),
    };
    let is_control = |one: char| one != '\t' && (one < ' ' || one == '\u{7F}');
    if !is_valid_value(&status_text) || status_text.contains(is_control) {
      return Err(Exception::throw_type(ctx, "Invalid statusText"));
    }
    Ok(Self {
      status,
      status_text,
      headers,
    })
  }
}

/// An `unsigned short`, which takes the lowest bits of any number.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // In range after the remainder.
fn number(value: &Value<'_>) -> Result<u16> {
  let number = value.get::<Coerced<f64>>()?.0;
  Ok(if number.is_finite() {
    number.trunc().rem_euclid(65536.0) as u16
  } else {
    0
  })
}

#[rquickjs::methods]
impl<'js> FetchResponseJs<'js> {
  #[qjs(constructor)]
  pub fn new(ctx: Ctx<'js>, this: This<Value<'js>>, body: Opt<Value<'js>>, init: Opt<Value<'js>>) -> Result<Self> {
    constructed(&ctx, &this, "Response")?;
    Self::made(&ctx, body.0.as_ref(), init.0)
  }
}

/// Status, its text, headers and body.
pub(crate) type Parts<'js> = (u16, String, Vec<(String, String)>, Option<Taken<'js>>);

impl<'js> FetchResponseJs<'js> {
  /// What `new Response(body, init)` makes.
  pub(crate) fn made(ctx: &Ctx<'js>, body: Option<&Value<'js>>, init: Option<Value<'js>>) -> Result<Self> {
    let body = match body {
      Some(body) => extract_body(ctx, body)?,
      None => None,
    };
    Self::with(ctx, body, init)
  }

  fn with(ctx: &Ctx<'js>, body: Option<ExtractedBody<'js>>, init: Option<Value<'js>>) -> Result<Self> {
    let mut init = Init::read(ctx, init)?;
    if body.is_some() && matches!(init.status, 204 | 205 | 304) {
      let message = format!("Response constructor: Invalid response status code {}", init.status);
      return Err(Exception::throw_type(ctx, &message));
    }
    apply_content_type(&mut init.headers, body.as_ref());
    Ok(Self {
      status: init.status,
      status_text: init.status_text,
      headers: Held::new(init.headers),
      body: match body.map(|body| body.source) {
        None => Body::default(),
        Some(BodySource::Bytes(bytes)) => Body::of_bytes(bytes),
        Some(BodySource::Stream(stream)) => Body::of_stream(stream),
      },
      ..Self::bare(200, List::new())
    })
  }

  fn bare(status: u16, headers: List) -> Self {
    Self {
      status,
      status_text: String::new(),
      url: String::new(),
      headers: Held::fixed(headers),
      body: Body::default(),
      redirected: false,
      kind: "default",
    }
  }

  /// What `fetch` answers with, whose body is still on its connection.
  pub(super) fn answered(answer: ferrijs_fetch::Response) -> Self {
    // These may have a body only by mistake, and a script sees none.
    let has_body = !matches!(answer.status, 101 | 204 | 205 | 304);
    let stream = || {
      Body::of_net(std::sync::Arc::new(tokio::sync::Mutex::new(Some(
        answer.body.into_stream(),
      ))))
    };
    Self {
      status: answer.status,
      status_text: answer.status_text,
      url: answer.url,
      headers: Held::fixed(combined(answer.headers.into_pairs())),
      body: if has_body { stream() } else { Body::default() },
      redirected: answer.redirected,
      kind: answer.type_.as_str(),
    }
  }

  /// One that the host made.
  pub(crate) fn given(status: u16, status_text: String, headers: Vec<(String, String)>, body: Body<'js>) -> Self {
    Self {
      status_text,
      body,
      headers: Held::new(combined(headers)),
      kind: if status == 0 { "error" } else { "default" },
      ..Self::bare(status, List::new())
    }
  }

  /// Its parts, for a host to send. What is in memory of its body stays, for it to be
  /// sent again.
  pub(crate) fn share(&mut self, ctx: &Ctx<'js>) -> Result<Parts<'js>> {
    let body = if self.body.is_null() {
      None
    } else {
      Some(self.body.share(ctx)?)
    };
    let headers = self.headers.list().into_pairs();
    Ok((self.status, self.status_text.clone(), headers, body))
  }

  /// The same, when nobody has a use for it after that. The body is used then.
  pub(crate) fn take_apart(&mut self, ctx: &Ctx<'js>) -> Result<Parts<'js>> {
    let body = if self.body.is_null() {
      None
    } else {
      Some(self.body.take(ctx)?)
    };
    let text = std::mem::take(&mut self.status_text);
    Ok((self.status, text, self.headers.take().into_pairs(), body))
  }
}

body_members!(FetchResponseJs);

const GETTERS: &[(&str, Native)] = &[
  ("type", |call| {
    call.answer(on::<FetchResponseJs<'_>>(&call)?.borrow().kind)
  }),
  ("url", |call| {
    let response = on::<FetchResponseJs<'_>>(&call)?;
    // Without what is after the `#`, which is the page's own business.
    let response = response.borrow();
    call.answer(response.url.split('#').next())
  }),
  ("redirected", |call| {
    let redirected = on::<FetchResponseJs<'_>>(&call)?.borrow().redirected;
    call.answer(redirected)
  }),
  ("status", |call| {
    let status = on::<FetchResponseJs<'_>>(&call)?.borrow().status;
    call.answer(status)
  }),
  ("ok", |call| {
    let status = on::<FetchResponseJs<'_>>(&call)?.borrow().status;
    call.answer((200..=299).contains(&status))
  }),
  ("statusText", |call| {
    let response = on::<FetchResponseJs<'_>>(&call)?;
    let response = response.borrow();
    call.answer(response.status_text.as_str())
  }),
];

const METHODS: &[(&str, i32, Native)] = &[("clone", 0, |call| {
  let response = on::<FetchResponseJs<'_>>(&call)?;
  let mut response = response.borrow_mut();
  let body = response.body.copy(call.ctx(), "Response")?;
  let copy = FetchResponseJs {
    status: response.status,
    status_text: response.status_text.clone(),
    url: response.url.clone(),
    headers: response.headers.copy(),
    body,
    redirected: response.redirected,
    kind: response.kind,
  };
  drop(response);
  answer(&call, copy)
})];

fn answer<'js>(call: &Call<'_, 'js>, response: FetchResponseJs<'js>) -> Result<Value<'js>> {
  Ok(Class::instance(call.ctx().clone(), response)?.into_value())
}

/// The status a redirect may have.
pub(crate) fn redirect_status(ctx: &Ctx<'_>, status: &Value<'_>) -> Result<u16> {
  let status = if status.is_undefined() { 302 } else { number(status)? };
  if !matches!(status, 301 | 302 | 303 | 307 | 308) {
    return Err(Exception::throw_range(ctx, &format!("Invalid status code {status}")));
  }
  Ok(status)
}

/// What a value is as JSON, which is what a body of it has.
pub(crate) fn json_bytes<'js>(ctx: &Ctx<'js>, value: Value<'js>) -> Result<Bytes> {
  match ferrijs_std::json::stringify(ctx, &value)? {
    Some(text) => Ok(text.into()),
    None => Err(Exception::throw_type(ctx, "Value is not JSON serializable")),
  }
}

const STATICS: &[(&str, i32, Native)] = &[
  ("error", 0, |call| {
    let mut error = FetchResponseJs::bare(0, List::new());
    error.kind = "error";
    answer(&call, error)
  }),
  ("json", 1, |call| {
    super::members::required(&call, "Response.json", 1)?;
    let body = ExtractedBody {
      source: BodySource::Bytes(json_bytes(call.ctx(), call.arg(0))?),
      content_type: Some("application/json".to_owned()),
      forced: false,
    };
    let init = Some(call.arg(1));
    answer(&call, FetchResponseJs::with(call.ctx(), Some(body), init)?)
  }),
  ("redirect", 1, |call| {
    super::members::required(&call, "Response.redirect", 1)?;
    let given = text(call.ctx(), &call.arg(0))?;
    let url = super::request::parsed_url(call.ctx(), &given)?;
    let status = redirect_status(call.ctx(), &call.arg(1))?;
    // The address of a URL has no byte that a header may not.
    let location = vec![("location".to_owned(), url.into())];
    answer(&call, FetchResponseJs::bare(status, List::from_pairs(location)))
  }),
];

pub(super) fn define(ctx: &Ctx<'_>) -> Result<()> {
  let (constructor, prototype) = class::<FetchResponseJs<'_>>(ctx, 0)?;
  methods(&constructor, true, STATICS)?;
  for (name, body) in GETTERS.iter().chain(BODY_GETTERS) {
    getter(&prototype, true, name, *body)?;
  }
  methods(&prototype, true, METHODS)?;
  methods(&prototype, true, BODY_METHODS)?;
  tag(&prototype, "Response")
}
