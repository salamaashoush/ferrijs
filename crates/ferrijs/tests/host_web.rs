#![allow(clippy::expect_used)]
#![cfg(feature = "fetch")]
//! What a host that serves requests does with the objects of the web: it hands a
//! script a `Request` and sends what the script answers with.

use ferrijs::js::{Ctx, Function, Object, Opt, Result, Value};
use ferrijs::web::{
  Body, Content, MultipartField, MultipartValue, Request, Response, define_classes, event, extend_response, form,
  form_fields, header_pairs, is_prevented,
};
use ferrijs::{FnExtension, RunOptions, Runtime};
use serde_json::json;

fn text(content: Content<'_>) -> String {
  match content {
    Content::Bytes(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
    Content::Stream(_) => "a stream".to_owned(),
  }
}

/// What came of a body, with its stream read to its end.
async fn sent<'js>(ctx: Ctx<'js>, value: Value<'js>) -> Result<Vec<Option<String>>> {
  if let Some(answer) = Response::take(&ctx, &value)? {
    let headers: Vec<String> = answer
      .headers
      .iter()
      .map(|(name, value)| format!("{name}: {value}"))
      .collect();
    let body = match answer.content {
      Some(Content::Stream(stream)) => String::from_utf8_lossy(&stream.read_to_end(1000).await?).into_owned(),
      Some(bytes) => text(bytes),
      None => String::new(),
    };
    let first = format!("{} {}", answer.status, answer.status_text);
    return Ok(vec![Some(first), Some(headers.join("; ")), Some(body)]);
  }
  Ok(match Body::of(&ctx, &value)? {
    None => vec![None],
    Some(body) => vec![body.content_type.clone(), Some(text(body.content))],
  })
}

fn install(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  let request = Request {
    method: "POST".into(),
    url: "http://acme.example/things?a=1".into(),
    headers: vec![
      ("content-type".into(), "application/json".into()),
      ("x-id".into(), "7".into()),
    ],
    body: r#"{"n":1}"#.into(),
  };
  globals.set("received", request)?;
  globals.set("sent", Function::new(ctx.clone(), ferrijs::js::Async(sent))?)?;
  globals.set(
    "pairs",
    Function::new(ctx.clone(), |ctx, value| header_pairs(&ctx, &value).map(flat))?,
  )?;
  let field = MultipartField {
    name: "note".into(),
    value: MultipartValue::Text("hi".into()),
  };
  globals.set("made", form(ctx, &[field])?)?;
  let names = |value: Value<'_>| form_fields(&value).map(|all| all.into_iter().map(|one| one.name).collect::<Vec<_>>());
  globals.set("names", Function::new(ctx.clone(), names)?)
}

fn flat(pairs: Vec<(String, String)>) -> Vec<Vec<String>> {
  pairs.into_iter().map(|(name, value)| vec![name, value]).collect()
}

async fn run(builder: ferrijs::Builder, source: &str) -> serde_json::Value {
  let realm = builder
    .extension(FnExtension::new("server", install))
    .build()
    .await
    .expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_received_request_is_one_like_any_other() {
  let source = "const copy = received.clone();
    return [typeof fetch, received.method, received.url, received.headers.get('X-Id'), (await received.json()).n,
      received.bodyUsed, await copy.text(), Object.prototype.toString.call(received)]";
  let expected = |fetch: &str| {
    json!([
      fetch,
      "POST",
      "http://acme.example/things?a=1",
      "7",
      1,
      true,
      "{\"n\":1}",
      "[object Request]"
    ])
  };
  assert_eq!(run(Runtime::builder(), source).await, expected("function"));
  // A realm that may not send any still answers them.
  assert_eq!(
    run(Runtime::builder().without_fetch(), source).await,
    expected("undefined")
  );
}

#[tokio::test]
async fn what_a_script_answers_is_taken_apart() {
  let out = run(
    Runtime::builder(),
    "const answer = new Response('made', { status: 201, statusText: 'Made', headers: { 'X-A': 'b' } });
     answer.headers.append('set-cookie', 'a=1'); answer.headers.append('set-cookie', 'b=2');
     const chunks = new ReadableStream({ start(to) { to.enqueue('one '); to.enqueue(new Uint8Array([50])); to.close() } });
     const wrong = new ReadableStream({ start(to) { to.enqueue(5); to.close() } });
     const long = new ReadableStream({ start(to) { to.enqueue('x'.repeat(1001)); to.close() } });
     const said = async (value) => { try { return await sent(value) } catch (error) { return error.message } };
     return [await said(answer), await said(answer), await said(new Response(chunks)), await said(new Response(wrong)),
       await said(new Response(long)), await said('plain'), await said({ a: 1 }), await said(undefined),
       await said(new Blob(['b'], { type: 'text/x' })), await said(new URLSearchParams('q=1')), await said(chunks.tee)]
       .map((one) => one)",
  )
  .await;
  let headers = "x-a: b; content-type: text/plain;charset=UTF-8; set-cookie: a=1; set-cookie: b=2";
  assert_eq!(out[0], json!(["201 Made", headers, "made"]));
  assert!(
    out[1].as_str().is_some_and(|said| said.contains("already")),
    "{}",
    out[1]
  );
  assert_eq!(out[2], json!(["200 ", "", "one 2"]));
  let refused = "a chunk of a body must be a string, an ArrayBuffer or a view of one";
  assert_eq!(out[3], json!(refused));
  assert_eq!(out[4], json!("body exceeded 1000 bytes"));
  assert_eq!(out[5], json!(["text/plain;charset=UTF-8", "plain"]));
  assert_eq!(out[6], json!(["application/json", "{\"a\":1}"]));
  assert_eq!(out[7], json!([null]));
  assert_eq!(out[8], json!(["text/x", "b"]));
  assert_eq!(out[9][1], json!("q=1"));
}

#[tokio::test]
async fn headers_and_forms_go_both_ways() {
  let out = run(
    Runtime::builder(),
    "const refused = (value) => { try { return pairs(value) } catch (error) { return error.name } };
     const form = new FormData(); form.append('a', '1'); form.append('f', new Blob(['x']), 'x.txt');
     return [pairs({ 'X-A': '1' }), pairs([['b', '2']]), pairs(new Headers({ C: '3' })), refused({ 'a b': '1' }),
       made.get('note'), made instanceof FormData, names(form), names({}) ?? null]",
  )
  .await;
  assert_eq!(
    out,
    json!([
      [["x-a", "1"]],
      [["b", "2"]],
      [["c", "3"]],
      "TypeError",
      "hi",
      true,
      ["a", "f"],
      null
    ])
  );
}

fn html<'js>(ctx: &Ctx<'js>, body: String, init: Opt<Value<'js>>) -> Result<Value<'js>> {
  let answer = Response::new(ctx, init.0, Some("text/html"), Some(Content::Bytes(body.into())))?;
  answer.into_js_as(ctx, "PageResponse")
}

fn install_page(ctx: &Ctx<'_>) -> Result<()> {
  install(ctx)?;
  define_classes(ctx)?;
  let class = extend_response(ctx, "PageResponse")?;
  class.set(
    "html",
    Function::new(ctx.clone(), |ctx, body, init| html(&ctx, body, init))?,
  )?;
  ctx.globals().set("PageResponse", class)
}

#[tokio::test]
async fn a_host_has_a_response_of_its_own_kind() {
  let realm = Runtime::builder()
    .without_fetch()
    .extension(FnExtension::new("pages", install_page))
    .build()
    .await
    .expect("a realm");
  let source = "
    const kind = (body) => { try { return body() } catch (error) { return error.name } };
    const page = PageResponse.html('<p>', { status: 201, headers: { a: '1' } });
    const made = new PageResponse('x', { status: 202 });
    class Own extends PageResponse { get twice() { return this.status * 2 } }
    return [typeof fetch, page instanceof PageResponse, page instanceof Response, page.constructor === PageResponse,
      page.status, [...page.headers], await page.text(), made instanceof PageResponse, made.status, new Own('').twice,
      PageResponse.json({}) instanceof Response, kind(() => PageResponse('x')),
      kind(() => PageResponse.html('', { status: 99 })), await sent(made), new Request('http://acme.example/').url]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("runs"),
    json!([
      "undefined",
      true,
      true,
      true,
      201,
      [["a", "1"], ["content-type", "text/html"]],
      "<p>",
      true,
      202,
      400,
      true,
      "TypeError",
      "RangeError",
      ["202 ", "content-type: text/plain;charset=UTF-8", "x"],
      "http://acme.example/"
    ])
  );
}

#[tokio::test]
async fn an_answer_is_shared_and_a_listener_prevents() {
  fn install<'js>(ctx: &Ctx<'js>) -> Result<()> {
    let globals = ctx.globals();
    let shared = |ctx: Ctx<'js>, value: Value<'js>| {
      Response::share(&ctx, &value).map(|one| one.and_then(|one| one.content).map(text))
    };
    globals.set("shared", Function::new(ctx.clone(), shared)?)?;
    let tell = |ctx: Ctx<'js>, class: String, listener: Function<'js>| {
      let init = Object::new(ctx.clone())?;
      init.set("cancelable", true)?;
      init.set("data", "hi")?;
      init.set("code", 1001)?;
      let event = event(&ctx, &class, "told", init)?;
      listener.call::<_, ()>((event.clone(),))?;
      Ok::<_, ferrijs::js::Error>(is_prevented(&event))
    };
    globals.set("tell", Function::new(ctx.clone(), tell)?)
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("sharing", install))
    .build()
    .await
    .expect("a realm");
  let source = "
    const kept = Response.json(1); const first = shared(kept); const again = shared(kept);
    const read = new Response('a'); await read.text();
    const refused = (() => { try { return shared(read) } catch (error) { return error.name } })();
    let seen; const see = (event) => { seen = [event.constructor.name, event.type, event.data ?? event.code] };
    const out = [first, again, kept.bodyUsed, refused, shared(new Response(null)), shared(1)];
    out.push(tell('MessageEvent', see), seen, tell('CloseEvent', (event) => { see(event); event.preventDefault() }), seen);
    const close = new CloseEvent('close', { code: 65537, wasClean: 1 });
    return [...out, [close.code, close.wasClean, close.reason, close instanceof Event, Object.keys(CloseEvent.prototype)]]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("runs"),
    json!([
      "1",
      "1",
      false,
      "TypeError",
      null,
      null,
      false,
      ["MessageEvent", "told", "hi"],
      true,
      ["CloseEvent", "told", 1001],
      [1, true, "", true, ["wasClean", "code", "reason"]]
    ])
  );
}
