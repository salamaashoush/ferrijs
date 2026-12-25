#![allow(clippy::expect_used)]
//! `Buffer`, `StringDecoder`, `TextDecoder` and `TextEncoder`, held to the answers of Node 27, errors and their texts
//! included.

use ferrijs::{RunOptions, Runtime};
use serde_json::Value;

async fn eval(source: &str) -> Value {
  let realm = Runtime::builder().build().await.expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

/// The answers are in a file for their number, one a line.
fn assert_answers(ours: &Value, theirs: &str) {
  let theirs: Value = serde_json::from_str(theirs).expect("the answers");
  let (ours, theirs) = (ours.as_array().expect("a list"), theirs.as_array().expect("a list"));
  for (index, (ours, theirs)) in ours.iter().zip(theirs).enumerate() {
    assert_eq!(ours, theirs, "answer {index}");
  }
  assert_eq!(ours.len(), theirs.len());
}

#[tokio::test]
async fn a_buffer_answers_as_in_node() {
  let ours = eval(include_str!("buffer/answers.js")).await;
  assert_answers(&ours, include_str!("buffer/answers.node27.json"));
}

#[tokio::test]
async fn text_comes_out_of_pieces() {
  let ours = eval(include_str!("buffer/decoder.js")).await;
  assert_answers(&ours, include_str!("buffer/decoder.node27.json"));
}

#[tokio::test]
async fn text_is_encoded_and_decoded_as_in_node() {
  let ours = eval(include_str!("buffer/text.js")).await;
  assert_answers(&ours, include_str!("buffer/text.node27.json"));
}
