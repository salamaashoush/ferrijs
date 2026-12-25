#![allow(clippy::expect_used)]
#![cfg(unix)]
//! `fs.glob` and `path.matchesGlob` held to Node: each line of the fixture says what a
//! pattern finds in a small tree, in order, or whether it matches. Recorded in
//! Node 27 with:
//!
//! ```sh
//! node --input-type=module -e "import r from './glob.mjs'; console.log(JSON.stringify(r))" > glob.node.json
//! ```

use ferrijs::{Permissions, RunOptions, Runtime};
use serde_json::{Value, json};

async fn run(permissions: Permissions, source: &str) -> Value {
  let realm = Runtime::builder()
    .permissions(permissions)
    .build()
    .await
    .expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack))
}

#[tokio::test]
async fn patterns_find_and_match_what_they_do_in_node() {
  let ours = run(Permissions::all(), include_str!("fixtures/glob.mjs")).await;
  let node: Value = serde_json::from_str(include_str!("fixtures/glob.node.json")).expect("json");
  let (ours, node) = (ours.as_array().expect("lines"), node.as_array().expect("lines"));
  assert_eq!(ours.len(), node.len());
  for (ours, node) in ours.iter().zip(node) {
    assert_eq!(ours, node);
  }
}

/// Node lets `**/*` find by its second part what a function has excluded, below the
/// first level only, where `**` and `**/*.txt` do not. Here none of them does.
#[tokio::test]
async fn what_a_function_excludes_is_left_out_at_every_level() {
  let dir = tempfile::tempdir().expect("dir");
  let root = dir.path().canonicalize().expect("path");
  std::fs::create_dir_all(root.join("in")).expect("mkdir");
  for file in ["in/a.txt", "in/b.txt", "b.txt"] {
    std::fs::write(root.join(file), "").expect("write");
  }
  let source = format!(
    "import fs from 'node:fs';
     const exclude = (name) => name === 'b.txt';
     export default ['**', '**/*', '**/*.txt'].map((one) => fs.globSync(one, {{ cwd: {root:?}, exclude }}));"
  );
  let expected = json!([[".", "in", "in/a.txt"], ["in", "in/a.txt"], ["in/a.txt"]]);
  assert_eq!(run(Permissions::all(), &source).await, expected);
}

#[tokio::test]
async fn what_may_not_be_read_is_not_found() {
  let dir = tempfile::tempdir().expect("dir");
  let root = dir.path().canonicalize().expect("path");
  std::fs::create_dir_all(root.join("open/in")).expect("mkdir");
  std::fs::create_dir_all(root.join("shut")).expect("mkdir");
  for file in ["open/in/a.txt", "shut/b.txt", "c.txt"] {
    std::fs::write(root.join(file), "").expect("write");
  }
  let source = format!(
    "import fs from 'node:fs'; const cwd = {root:?}, all = [];
     for await (const one of fs.promises.glob('**/*.txt', {{ cwd }})) all.push(one);
     const callback = await new Promise((done) => fs.glob('**/*.txt', {{ cwd }}, (_, found) => done(found)));
     export default [fs.globSync('**/*.txt', {{ cwd }}), all, callback,
       fs.globSync('**/*.txt', {{ cwd: cwd + '/open' }}), fs.globSync('shut/b.txt', {{ cwd }})];",
  );
  let permissions = Permissions::none().allow_read([root.join("open")]);
  assert_eq!(run(permissions, &source).await, json!([[], [], [], ["in/a.txt"], []]));
}
