//! The objects of the web platform, for a host that is given one or makes one.
//!
//! A script passes a body as a string, a `Blob`, a form, a stream and more.
//! [`Body::of`] tells them apart, so that a host need not know their classes.

use rquickjs::{Class, Ctx, IntoJs, Result, Value};

pub use ferrijs_fetch::{MultipartField, MultipartValue, multipart_boundary, serialize_multipart};
pub use ferrijs_std::stream_web::{Feed, Pulled, ReadableStream, Reader, Source, Transformer, transform_stream};

use crate::fetch::body_init::{BodySource, extract_body};
use crate::fetch::multipart::{form_data_from_fields, form_data_to_fields};
use crate::fetch::{FetchRequestJs, FetchResponseJs, HeadersJs};
use ferrijs_std::utils::instance::instance;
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
  Bytes(Vec<u8>),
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
  pub body: Vec<u8>,
}

impl<'js> IntoJs<'js> for Request {
  /// A `Request` like any that a script makes, whether the realm has `fetch` or not.
  fn into_js(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    crate::lazy::ensure(ctx, "Request")?;
    let request = FetchRequestJs::received(self.method, self.url, self.headers, self.body);
    Ok(Class::instance(ctx.clone(), request)?.into_value())
  }
}

/// What a script answered a request with.
pub struct Response<'js> {
  /// 0 for `Response.error()`, which stands for a connection that failed.
  pub status: u16,
  pub status_text: String,
  /// With one entry for each `set-cookie`.
  pub headers: Vec<(String, String)>,
  pub content: Content<'js>,
}

impl<'js> Response<'js> {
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
    let (status, status_text, headers, content) = response.borrow_mut().take_apart(ctx)?;
    Ok(Some(Self {
      status,
      status_text,
      headers,
      content,
    }))
  }
}

/// The headers in a value a script passed for them: a `Headers`, an array of pairs,
/// or an object. Names are in lower case.
///
/// # Errors
///
/// A `TypeError` for a name or a value that no header may have.
pub fn header_pairs<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Vec<(String, String)>> {
  crate::fetch::pairs_of(ctx, value)
}

/// A `Headers` with these.
///
/// # Errors
///
/// When the engine is out of memory.
pub fn headers<'js>(ctx: &Ctx<'js>, pairs: Vec<(String, String)>) -> Result<Value<'js>> {
  crate::lazy::ensure(ctx, "Headers")?;
  Ok(Class::instance(ctx.clone(), HeadersJs::of(pairs))?.into_value())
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
