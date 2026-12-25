#![allow(clippy::expect_used)]
//! `URL` and `URLSearchParams` in what the web platform tests do not look at.

use ferrijs::{RunOptions, Runtime};
use serde_json::{Value, json};

async fn run(source: &str) -> Value {
  let realm = Runtime::builder().build().await.expect("runtime");
  let run = realm
    .eval_module_source("entry.mjs", source, &[], RunOptions::default())
    .await;
  run.result.unwrap_or_else(|error| panic!("{error}\n{:?}", error.stack))
}

#[tokio::test]
async fn setting_one_name_leaves_the_pairs_of_others_alone() {
  let out = run(
    "const params = new URLSearchParams('x=1&x=1&a=2&a=3&b=4'); params.set('a', '9');
     const url = new URL('https://example.com/?x=1&x=1&a=2'); url.searchParams.set('a', '3');
     export default [params.toString(), url.search];",
  )
  .await;
  assert_eq!(out, json!(["x=1&x=1&a=9&b=4", "?x=1&x=1&a=3"]));
}

#[tokio::test]
async fn a_url_and_its_params_follow_each_other() {
  let out = run(
    "const url = new URL('https://example.com/p?a=1#h'); const params = url.searchParams, out = [];
     params.append('b', 'c d'); out.push(url.href);
     url.search = '?z=26'; out.push([...params], params === url.searchParams);
     params.append('y', '25'); url.hash = 'k'; out.push(url.href);
     url.href = 'https://example.org/?q=1'; out.push(params.get('q'));
     params.delete('q'); out.push(url.href, params.size);
     export default out;",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "https://example.com/p?a=1&b=c+d#h",
      [["z", "26"]],
      true,
      "https://example.com/p?z=26&y=25#k",
      "1",
      "https://example.org/",
      0
    ])
  );
}

#[tokio::test]
async fn an_iterator_sees_the_list_as_it_is_and_makes_results_when_asked() {
  let out = run(
    "const params = new URLSearchParams('a=1&b=2&c=3'), seen = [];
     for (const [name] of params) { seen.push(name); if (name === 'a') params.delete('b') }
     const keys = params.keys();
     export default [seen, keys.next(), [...keys], keys.next().done, Object.prototype.toString.call(keys)];",
  )
  .await;
  let tag = "[object URLSearchParams Iterator]";
  assert_eq!(
    out,
    json!([["a", "c"], { "value": "a", "done": false }, ["c"], true, tag])
  );
}

#[tokio::test]
async fn what_is_wrong_is_said_as_in_node() {
  let out = run(
    "import { fileURLToPath, pathToFileURL } from 'node:url';
     const code = (body) => { try { return body() } catch (error) { return error.code ?? error.name } };
     const { append } = URLSearchParams.prototype;
     export default [() => new URL(), () => new URL('no'), () => new URL('/x', 'no'), () => URL.parse('no'),
       () => append.call({}, 'a', 'b'), () => new URLSearchParams('').append('a'),
       () => new URLSearchParams([['a']]), () => fileURLToPath('https://example.com/'),
       () => fileURLToPath('file://host/x'), () => fileURLToPath('file:///a%2Fb'), () => fileURLToPath(5),
       () => { for (const pair of { __proto__: new URLSearchParams('a=1') }) return pair },
       () => fileURLToPath('file:///C:/a%20b', { windows: true }), () => pathToFileURL('/a b/../c#d').href.replace(/^file:[/]{3}[A-Z]:/, 'file://'),
       () => fileURLToPath('file:///a', { windows: true })].map(code);",
  )
  .await;
  assert_eq!(
    out,
    json!([
      "ERR_MISSING_ARGS",
      "ERR_INVALID_URL",
      "ERR_INVALID_URL",
      null,
      "ERR_INVALID_THIS",
      "ERR_MISSING_ARGS",
      "ERR_INVALID_TUPLE",
      "ERR_INVALID_URL_SCHEME",
      if cfg!(windows) {
        "\\\\host\\x"
      } else {
        "ERR_INVALID_FILE_URL_HOST"
      },
      "ERR_INVALID_FILE_URL_PATH",
      "ERR_INVALID_ARG_TYPE",
      "ERR_INVALID_THIS",
      "C:\\a b",
      "file:///c%23d",
      "ERR_INVALID_FILE_URL_PATH"
    ])
  );
}
