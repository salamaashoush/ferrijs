#![cfg(feature = "net")]
#![allow(clippy::expect_used, clippy::panic)]
//! `AsyncLocalStorage` past every kind of `await`, held to what Node 27 answers.

use std::time::Duration;

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn eval(source: &str) -> Value {
  let permissions = Permissions::none().allow_net(["127.0.0.1"]).expect("rule");
  let realm = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("a realm");
  let options = RunOptions {
    timeout: Some(Duration::from_secs(30)),
    ..RunOptions::default()
  };
  let run = realm.eval_script(source, &[], options).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

fn theirs(text: &str) -> Value {
  serde_json::from_str(text).expect("the answers")
}

#[tokio::test]
async fn a_store_lasts_past_an_await_and_no_longer() {
  let ours = eval(include_str!("fixtures/async_stores.js")).await;
  assert_eq!(ours, theirs(include_str!("fixtures/async_stores.node.json")));
}

/// Thirty scopes at once, over promises that they share: how often one saw the store of
/// another, or one without any saw some.
#[tokio::test]
async fn no_scope_sees_the_store_of_another() {
  let ours = eval(include_str!("fixtures/async_scopes.js")).await;
  assert_eq!(ours, json!([0, 0, true]));
}

/// Nor does following them change when anything runs, or what is known of a promise.
#[tokio::test]
async fn promises_are_the_same_with_stores_as_without() {
  let ours = eval(include_str!("fixtures/async_order.js")).await;
  assert_eq!(ours, theirs(include_str!("fixtures/async_order.node.json")));
}
