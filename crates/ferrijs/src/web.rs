//! The objects of the web platform, for a host that is given one or makes one.
//!
//! A script passes a body as a string, a `Blob`, a form, a stream and more.
//! [`Body::of`] tells them apart, so that a host need not know their classes.

use rquickjs::function::Constructor;
use rquickjs::{Class, Ctx, IntoJs, Object, Result, Value};

/// Put `Headers`, `Request` and `Response` on `globalThis` where there is no `fetch`.
pub use crate::fetch::define_classes;
pub use ferrijs_fetch::{MultipartField, MultipartValue, multipart_boundary, serialize_multipart};
pub use ferrijs_std::node::host_streams::web_readable as readable;
pub use ferrijs_std::stream_web::{Feed, Pulled, ReadableStream, Reader, Source, Transformer, transform_stream};

use crate::fetch::body_init::{BodySource, extract_body};
use crate::fetch::multipart::{form_data_from_fields, form_data_to_fields};
use crate::fetch::{
  self, FetchRequestJs, FetchResponseJs, HeadersJs, Init, Parts, Taken, combined, json_bytes, list_of,
};
use crate::host::{self, Saved};
use ferrijs_std::utils::instance::instance;
use ferrijs_std::utils::native;
use ferrijs_std::web::form_data::FormDataJs;

/// What a script passed for the body of a request or a response.
pub struct Body<'js> {
  pub content: Content<'js>,
  /// The type it implies, for where none was given.
  pub content_type: Option<String>,
  /// Whether that type is to replace one that was given: a form's names the
  /// boundary between its parts, without which nothing can read them.
  pub is_form: bool,
}

pub enum Content<'js> {
  Bytes(bytes::Bytes),
  /// Not read from yet.
  Stream(ReadableStream<'js>),
}

impl<'js> Body<'js> {
  /// Read a value as `fetch` reads its `body`: a string, `ArrayBuffer` or view of
  /// one, `Blob`, `File`, `FormData`, `URLSearchParams` or `ReadableStream`, or any
  /// other object as JSON. `None` for `undefined` and `null`.
  ///
  /// # Errors
  ///
  /// What converting the value throws.
  pub fn of(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Self>> {
    let body = extract_body(ctx, value)?;
    Ok(body.map(|body| Self {
      content: match body.source {
        BodySource::Bytes(bytes) => Content::Bytes(bytes),
        BodySource::Stream(stream) => Content::Stream(stream),
      },
      content_type: body.content_type,
      is_form: body.forced,
    }))
  }
}

/// A request that reached the host, for a script to answer.
#[derive(Debug, Clone, Default)]
pub struct Request {
  pub method: String,
  pub url: String,
  pub headers: Vec<(String, String)>,
  pub body: bytes::Bytes,
}

impl<'js> IntoJs<'js> for Request {
  /// A `Request` like any that a script makes, whether the realm has `fetch` or not.
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    fetch::ready(ctx)?;
    let request = FetchRequestJs::received(self.method, self.url, self.headers, self.body);
    Ok(Class::instance(ctx.clone(), request)?.into_value())
  }
}

/// What a script answered a request with, or one that a function of the host makes for
/// it.
pub struct Response<'js> {
  /// 0 for `Response.error()`, which stands for a connection that failed.
  pub status: u16,
  pub status_text: String,
  /// With one entry for each `set-cookie`.
  pub headers: Vec<(String, String)>,
  /// `None` where there is no body, which is not the same as an empty one.
  pub content: Option<Content<'js>>,
}

impl<'js> Response<'js> {
  /// One with this content, and for the rest what `init` says, which is what a script
  /// passes `new Response` after the body. `content_type` is for one that names none.
  ///
  /// # Errors
  ///
  /// What `new Response` throws for the same `init`.
  pub fn new(
    ctx: &Ctx<'js>,
    init: Option<Value<'js>>,
    content_type: Option<&str>,
    content: Option<Content<'js>>,
  ) -> Result<Self> {
    let mut init = Init::read(ctx, init)?;
    if let Some(content_type) = content_type {
      init.headers.set_if_absent("content-type", content_type);
    }
    Ok(Self {
      status: init.status,
      status_text: init.status_text,
      headers: init.headers.into_pairs(),
      content,
    })
  }

  /// `Response.json(value, init)`.
  ///
  /// # Errors
  ///
  /// The same, and for a value that JSON has no text for.
  pub fn json(ctx: &Ctx<'js>, value: Value<'js>, init: Option<Value<'js>>) -> Result<Self> {
    let bytes = json_bytes(ctx, value)?;
    Self::new(ctx, init, Some("application/json"), Some(Content::Bytes(bytes)))
  }

  /// Take a `Response` apart, or `None` if `value` is not one. Its body is used after
  /// that, as by `text()`.
  ///
  /// # Errors
  ///
  /// When the body was used already.
  pub fn take(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Self>> {
    let Some(response) = instance::<FetchResponseJs<'js>>(value) else {
      return Ok(None);
    };
    let parts = response.borrow_mut().take_apart(ctx)?;
    Self::of_parts(ctx, parts).map(Some)
  }

  /// The same for one that may be answered with again, as a script does that keeps it
  /// in a constant: what is in memory of its body stays unused. A stream can only be
  /// read once, and is taken.
  ///
  /// # Errors
  ///
  /// When the body was used already.
  pub fn share(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Self>> {
    let Some(response) = instance::<FetchResponseJs<'js>>(value) else {
      return Ok(None);
    };
    let parts = response.borrow_mut().share(ctx)?;
    Self::of_parts(ctx, parts).map(Some)
  }

  fn of_parts(ctx: &Ctx<'js>, (status, status_text, headers, body): Parts<'js>) -> Result<Self> {
    let content = match body {
      None => None,
      Some(Taken::Bytes(bytes)) => Some(Content::Bytes(bytes)),
      Some(Taken::Stream(stream)) => Some(Content::Stream(stream)),
      Some(Taken::Net(net)) => Some(Content::Stream(crate::fetch::streams::from_net(ctx, net)?)),
    };
    Ok(Self {
      status,
      status_text,
      headers,
      content,
    })
  }

  fn into_class(self) -> FetchResponseJs<'js> {
    let body = match self.content {
      None => fetch::Body::default(),
      Some(Content::Bytes(bytes)) => fetch::Body::of_bytes(bytes),
      Some(Content::Stream(stream)) => fetch::Body::of_stream(stream),
    };
    FetchResponseJs::given(self.status, self.status_text, self.headers, body)
  }

  /// The object of it, of a class that [`extend_response`] made. Any other name is
  /// that of a plain `Response`.
  ///
  /// # Errors
  ///
  /// When the engine is out of memory.
  pub fn into_js_as(self, ctx: &Ctx<'js>, class: &str) -> Result<Value<'js>> {
    let prototype = host::with(ctx, |classes: &mut Extended| {
      classes
        .0
        .iter()
        .find(|(name, _)| *name == class)
        .map(|(_, one)| one.clone())
    });
    match prototype.flatten() {
      Some(prototype) => Ok(Class::instance_proto(self.into_class(), prototype.restore(ctx)?)?.into_value()),
      None => self.into_js(ctx),
    }
  }
}

impl<'js> IntoJs<'js> for Response<'js> {
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    fetch::ready(ctx)?;
    Ok(Class::instance(ctx.clone(), self.into_class())?.into_value())
  }
}

/// The prototypes of the classes that extend `Response`.
#[derive(Default)]
struct Extended(Vec<(&'static str, Saved<Object<'static>>)>);

/// Make a class as `class Name extends Response {}` does, for a host whose scripts have
/// more ways to make an answer. Add those to the class this answers with, as functions
/// that return [`Response::into_js_as`]. The class is not put on `globalThis`.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn extend_response<'js>(ctx: &Ctx<'js>, name: &'static str) -> Result<Object<'js>> {
  let base: Object<'js> = fetch::constructor::<FetchResponseJs<'js>>(ctx)?.get()?;
  let inherited: Object<'js> = base.get("prototype")?;
  let prototype = Object::new(ctx.clone())?;
  prototype.set_prototype(Some(&inherited))?;
  let held = [base.clone().into_value(), name.into_js(ctx)?];
  let class = native::class(ctx, name, 0, &prototype, &held, |call| {
    let name: std::string::String = call.held_as(2)?;
    Ok(call.construct(&call.held(1), &name)?.into_value())
  })?;
  let class: Object<'js> = class.into_value().get()?;
  class.set_prototype(Some(&base))?;
  let prototype = Saved::save(ctx, prototype);
  host::with_or_default(ctx, |classes: &mut Extended| {
    classes.0.retain(|(known, _)| *known != name);
    classes.0.push((name, prototype));
  });
  Ok(class)
}

/// The status in the second argument of `Response.redirect`: 302 for `undefined`.
///
/// # Errors
///
/// A `RangeError` for one that does not redirect.
pub fn redirect_status(ctx: &Ctx<'_>, status: &Value<'_>) -> Result<u16> {
  fetch::redirect_status(ctx, status)
}

/// The headers in a value a script passed for them: a `Headers`, an array of pairs,
/// or an object. Names are in lower case.
///
/// # Errors
///
/// A `TypeError` for a name or a value that no header may have.
pub fn header_pairs<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Vec<(String, String)>> {
  list_of(ctx, value).map(ferrijs_fetch::Headers::into_pairs)
}

/// A `Headers` with these.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn headers<'js>(ctx: &Ctx<'js>, pairs: Vec<(String, String)>) -> Result<Value<'js>> {
  fetch::ready(ctx)?;
  Ok(Class::instance(ctx.clone(), HeadersJs::of(combined(pairs), false))?.into_value())
}

/// The parts of a `FormData`, or `None` if `value` is not one.
#[must_use]
pub fn form_fields(value: &Value<'_>) -> Option<Vec<MultipartField>> {
  let form = instance::<FormDataJs>(value)?;
  let fields = form_data_to_fields(&form.borrow());
  Some(fields)
}

/// A `FormData` with these parts.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn form<'js>(ctx: &Ctx<'js>, fields: &[MultipartField]) -> Result<Value<'js>> {
  // Its methods are there once the global is.
  crate::lazy::ensure(ctx, "FormData")?;
  Ok(Class::instance(ctx.clone(), form_data_from_fields(fields))?.into_value())
}

/// An event, to call a script's listeners with: `new MessageEvent("message", { data })`
/// where `class` is `MessageEvent`. `cancelable` in `init` lets a listener prevent what
/// comes after, for which ask [`is_prevented`].
///
/// # Errors
///
/// When the realm has no such class, or what it throws for `init`.
pub fn event<'js>(ctx: &Ctx<'js>, class: &str, kind: &str, init: Object<'js>) -> Result<Object<'js>> {
  let class: Constructor<'js> = ctx.globals().get(class)?;
  class.construct((kind, init))
}

/// Whether a listener called `preventDefault()`.
#[must_use]
pub fn is_prevented(event: &Object<'_>) -> bool {
  event.get("defaultPrevented").unwrap_or(false)
}
