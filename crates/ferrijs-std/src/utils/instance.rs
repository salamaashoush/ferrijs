//! Whether an object is one of a Rust class.

use rquickjs::class::JsClass;
use rquickjs::{Class, Value, qjs};

/// `value` as an instance of `C`.
///
/// `Class::from_object` answers the same, but for anything else has the engine
/// make a `TypeError`, message and all, which it then drops. That is no way to
/// ask on a path where the answer is mostly no: a plain object, which is most of
/// them, is known by its class number alone.
#[allow(unsafe_code)]
#[must_use]
pub fn instance<'js, C: JsClass<'js>>(value: &Value<'js>) -> Option<Class<'js, C>> {
  /// `JS_CLASS_OBJECT`, "must be first" in the engine's own list.
  const PLAIN: qjs::JSClassID = 1;
  let object = value.as_object()?;
  // SAFETY: a live object, of which one number is read.
  if unsafe { qjs::JS_GetClassID(value.as_raw()) } == PLAIN {
    return None;
  }
  Class::from_object(object)
}

#[cfg(test)]
mod tests {
  use rquickjs::{Context, Runtime, Value};

  use super::instance;
  use crate::url::url_class::URL;

  #[test]
  fn an_instance_is_told_from_a_plain_object_and_one_that_inherits() {
    let context = Context::full(&Runtime::new().expect("a runtime")).expect("a context");
    context.with(|ctx| {
      crate::url::init(&ctx).expect("the classes");
      let is = |source: &str| {
        let value: Value<'_> = ctx.eval(source).expect("a value");
        instance::<URL<'_>>(&value).is_some()
      };
      assert!(is("new URL('http://acme.example/')"));
      assert!(!is("({})"));
      assert!(!is("Object.create(URL.prototype)"));
      assert!(!is("[]"));
      assert!(!is("1"));
    });
  }
}
