//! What is said of a value that does not fit, and of where it is. The wording is that of
//! Playwright's validator (`packages/protocol/src/validatorPrimitives.ts`).

#![allow(clippy::unwrap_used, reason = "a test says so by failing")]

use std::collections::BTreeMap;

use rquickjs::{Context, Runtime, Value};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[allow(dead_code, reason = "they are only read into")]
struct Given {
  geolocation: Option<Geolocation>,
  proxy: Option<Proxy>,
  wait_until: Option<WaitUntil>,
  options: Option<Vec<Choice>>,
  headers: Option<BTreeMap<String, String>>,
  delay: Option<u8>,
  strict: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Geolocation {
  latitude: f64,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Proxy {
  server: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WaitUntil {
  Load,
  Commit,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct Choice {
  value: Option<String>,
  index: Option<u32>,
}

fn refused(source: &str) -> (String, String) {
  let context = Context::full(&Runtime::new().unwrap()).unwrap();
  context.with(|ctx| {
    let value: Value<'_> = ctx.eval(format!("({source})")).unwrap();
    let error = ferrijs_serde::from_value::<Given>(value).unwrap_err();
    (error.path(), error.to_string())
  })
}

#[test]
fn what_does_not_fit_is_named_by_the_way_to_it() {
  for (source, path, message) in [
    (
      "{ proxy: { server: 123 } }",
      "proxy.server",
      "expected string, got number",
    ),
    (
      "{ proxy: { server: null } }",
      "proxy.server",
      "expected string, got object",
    ),
    ("{ proxy: 'x' }", "proxy", "expected object, got string"),
    (
      "{ geolocation: { latitude: 'x' } }",
      "geolocation.latitude",
      "expected float, got string",
    ),
    (
      "{ geolocation: {} }",
      "geolocation.latitude",
      "expected a value, got undefined",
    ),
    ("{ options: [{}, null] }", "options[1]", "expected object, got null"),
    ("{ options: [12] }", "options[0]", "expected object, got number"),
    (
      "{ options: [{ value: 12 }] }",
      "options[0].value",
      "expected string, got number",
    ),
    (
      "{ options: [{ index: '1' }] }",
      "options[0].index",
      "expected integer, got string",
    ),
    (
      "{ options: [{ index: 1.5 }] }",
      "options[0].index",
      "expected integer, got float 1.5",
    ),
    ("{ options: {} }", "options", "expected array, got object"),
    ("{ waitUntil: 'later' }", "waitUntil", "expected one of (load|commit)"),
    ("{ waitUntil: 5 }", "waitUntil", "expected one of (load|commit)"),
    (
      "{ headers: { accept: 'x', 'x-count': 1 } }",
      "headers.x-count",
      "expected string, got number",
    ),
    ("{ delay: 300 }", "delay", "expected u8, got 300"),
    ("{ strict: 'yes' }", "strict", "expected boolean, got string"),
    // What a conversion passes over does not put the names out of step.
    (
      "{ a: undefined, b: () => {}, strict: 'yes', c: 1 }",
      "strict",
      "expected boolean, got string",
    ),
  ] {
    assert_eq!(
      refused(source),
      (path.to_owned(), format!("{path}: {message}")),
      "{source}"
    );
  }
}

#[test]
fn the_value_itself_has_no_path() {
  assert_eq!(refused("5"), (String::new(), "expected object, got number".to_owned()));
}
