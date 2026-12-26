//! What a test written in Rust fails with, whichever way it says so.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "a test says so by failing")]

use std::error::Error;
use std::fmt;

use ferrijs_test_runner::model::{Context, IntoTestResult, TestFailure};
use ferrijs_test_runner::reporter::{Product, set_product};

/// An error of a host that knows its class.
#[derive(Debug)]
struct Closed;

impl fmt::Display for Closed {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("the page is gone")
  }
}

impl Error for Closed {}

fn product() {
  set_product(Product {
    is_own_source: |file| file.contains("somebody-elses"),
    describe_error: |error| {
      error.downcast_ref::<Closed>().map(|closed| TestFailure {
        name: Some("TargetClosedError".into()),
        stack: None,
        ..TestFailure::msg(closed)
      })
    },
    ..Product::default()
  });
}

/// The line `failure` names, which is to be one of this file.
fn line(failure: &TestFailure) -> u32 {
  let stack = failure.stack.as_deref().expect("a line");
  assert!(stack.starts_with("at ") && stack.contains("failures.rs:"), "{stack}");
  stack
    .split("failures.rs:")
    .nth(1)
    .unwrap()
    .split(':')
    .next()
    .unwrap()
    .parse()
    .unwrap()
}

#[test]
fn every_way_to_fail_names_the_line_it_happened_at() {
  product();
  let here = line!();
  let failures = [
    TestFailure::msg("no"),
    (|| -> Result<(), TestFailure> { Ok("x".parse::<u8>().map(|_| ())?) })().unwrap_err(),
    "x".parse::<u8>().context("count").unwrap_err(),
    "x".parse::<u8>().with_context(|| "count").unwrap_err(),
    None::<u8>.context("nothing").unwrap_err(),
    None::<u8>.with_context(|| "nothing").unwrap_err(),
    (|| -> Result<(), TestFailure> { Err(Closed)? })().unwrap_err(),
    Err::<(), _>(Closed).into_test_result().unwrap_err(),
    Err::<(), _>("text").into_test_result().unwrap_err(),
  ];
  let lines: Vec<u32> = failures.iter().map(|failure| line(failure) - here).collect();
  assert_eq!(lines, [2, 3, 4, 5, 6, 7, 8, 9, 10]);
  assert_eq!(failures[2].message, "count: invalid digit found in string");
}

#[test]
fn a_host_describes_its_errors_however_they_come() {
  product();
  let returned: [Result<(), TestFailure>; 4] = [
    Err::<(), _>(Closed).into_test_result(),
    Err::<(), Box<dyn Error>>(Closed.into()).into_test_result(),
    Err::<(), Box<dyn Error + Send + Sync>>(Closed.into()).into_test_result(),
    Err(TestFailure::from(Closed)),
  ];
  for failure in returned.map(Result::unwrap_err) {
    assert_eq!(failure.headline(), "TargetClosedError: the page is gone");
    assert!(line(&failure) > 0);
  }
}

#[test]
fn other_errors_keep_what_they_say() {
  product();
  ().into_test_result().unwrap();
  Ok::<(), String>(()).into_test_result().unwrap();
  let mut kept = TestFailure::msg("kept");
  kept.diff = Some("diff".into());
  let kept = Err::<(), _>(kept).into_test_result().unwrap_err();
  assert_eq!(kept.diff.as_deref(), Some("diff"));
  let text = Err::<(), String>("a text".into()).into_test_result().unwrap_err();
  assert_eq!((text.name.as_deref(), text.message.as_str()), (None, "a text"));
}
