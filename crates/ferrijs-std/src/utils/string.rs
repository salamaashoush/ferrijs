use rquickjs::{Coerced, Value};

#[must_use]
pub fn get_coerced_string(value: &Value<'_>) -> Option<String> {
  if let Ok(val) = value.get::<Coerced<String>>() {
    return Some(val.0);
  }
  None
}

#[must_use]
pub fn get_coerced_defined_string(value: Option<&Value<'_>>) -> Option<String> {
  if let Some(value) = value
    && !value.is_undefined()
  {
    return get_coerced_string(value);
  }
  None
}
