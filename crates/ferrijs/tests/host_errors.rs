#![allow(clippy::expect_used, clippy::unwrap_used)]
//! The error API a host writes its bindings with: a failure from
//! rquickjs as a `ScriptError`, a promise from script awaited, and an
//! error thrown into script whole and of the right class.

use ferrijs::js::{Async, Ctx, Function, Value};
use ferrijs::value::{range_error, serde_from_js, serde_to_js, settle, type_error};
use ferrijs::{FnExtension, JsResultExt, Limits, RunOptions, Runtime, ScriptErrorKind, vm_try};

// A native function rquickjs calls receives its context by value.
#[allow(clippy::needless_pass_by_value)]
fn needs_bag<'js>(ctx: Ctx<'js>, bag: Value<'js>) -> ferrijs::js::Result<u32> {
  #[derive(serde::Deserialize)]
  struct Bag {
    count: u32,
  }
  Ok(serde_from_js::<Bag>(&ctx, bag)?.count)
}

#[allow(clippy::needless_pass_by_value)]
fn too_much(ctx: Ctx<'_>) -> ferrijs::js::Result<Value<'_>> {
  serde_to_js(&ctx, &vec!["x".repeat(1000); 100_000])
}

async fn too_much_later(ctx: Ctx<'_>) -> ferrijs::js::Result<Value<'_>> {
  tokio::task::yield_now().await;
  too_much(ctx)
}

async fn realm() -> Runtime {
  realm_within(Limits::default()).await
}

async fn realm_within(limits: Limits) -> Runtime {
  Runtime::builder()
    .limits(limits)
    .extension(FnExtension::new("errors", |ctx: &Ctx<'_>| {
      let globals = ctx.globals();
      globals.set(
        "longTypeError",
        Function::new(ctx.clone(), |ctx: Ctx<'_>| -> ferrijs::js::Result<()> {
          Err(type_error(&ctx, "x".repeat(400)))
        })?,
      )?;
      globals.set(
        "outOfRange",
        Function::new(ctx.clone(), |ctx: Ctx<'_>| -> ferrijs::js::Result<()> {
          Err(range_error(&ctx, "too far"))
        })?,
      )?;
      globals.set("needsBag", Function::new(ctx.clone(), needs_bag)?)?;
      globals.set("tooMuch", Function::new(ctx.clone(), too_much)?)?;
      globals.set("tooMuchLater", Function::new(ctx.clone(), Async(too_much_later))?)?;
      Ok(())
    }))
    .build()
    .await
    .expect("runtime")
}

#[tokio::test]
async fn a_thrown_error_reaches_script_whole_and_of_its_class() {
  let realm = realm().await;
  let run = realm
    .eval_script(
      "const seen = [];
       for (const f of [longTypeError, outOfRange, () => needsBag({ count: 'many' })]) {
         try { f(); } catch (e) { seen.push([e.constructor.name, e instanceof Error, e.message.length, e.message.slice(0, 16)]); }
       }
       return seen;",
      &[],
      RunOptions::default(),
    )
    .await;
  let seen = run.result.unwrap();
  assert_eq!(seen[0], serde_json::json!(["TypeError", true, 400, "xxxxxxxxxxxxxxxx"]));
  assert_eq!(seen[1], serde_json::json!(["RangeError", true, 7, "too far"]));
  assert_eq!(seen[2][0], "TypeError");
  assert_eq!(seen[2][3], "invalid argument");
}

#[tokio::test]
async fn what_is_thrown_while_a_value_is_converted_stays_what_it_is() {
  let realm = realm().await;
  let run = realm
    .eval_script(
      "const mine = new RangeError('mine');
       const seen = [];
       for (const thrown of [mine, 'text', null]) {
         const bag = { get count() { throw thrown; } };
         try { needsBag(bag); } catch (e) { seen.push(e === thrown); }
         try { needsBag(new Proxy({ count: 1 }, { get() { throw thrown; } })); } catch (e) { seen.push(e === thrown); }
       }
       return seen;",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.unwrap(), serde_json::json!(vec![true; 6]));
}

#[tokio::test]
async fn a_value_too_large_for_the_realm_is_told_as_that() {
  let small = Limits {
    memory: 8 * 1024 * 1024,
    ..Limits::default()
  };
  let run = realm_within(small)
    .await
    .eval_script(
      "const seen = [];
       for (const convert of [tooMuch, tooMuchLater]) {
         try { await convert(); } catch (e) { seen.push([e.name, e.message]); }
       }
       return seen;",
      &[],
      RunOptions::default(),
    )
    .await;
  let told = serde_json::json!(["InternalError", "out of memory"]);
  assert_eq!(run.result.unwrap(), serde_json::json!([told, told]));

  let args = vec![serde_json::json!("x".repeat(1000)); 100_000];
  let run = realm_within(small)
    .await
    .eval_script("return 1", &args, RunOptions::default())
    .await;
  let error = run.result.unwrap_err();
  assert_eq!(error.kind, ScriptErrorKind::MemoryLimit, "{error}");
  assert!(error.message.starts_with("args: out of memory"), "{error}");
}

#[tokio::test]
async fn a_failure_from_rquickjs_becomes_a_script_error() {
  let realm = realm().await;
  let vm = realm.handle();
  let value = vm_try!(vm => |ctx| {
    ctx.eval::<i32, _>("20 + 22").or_script_error(&ctx)
  })
  .await
  .unwrap();
  assert_eq!(value, 42);

  let vm = realm.handle();
  let error = vm_try!(vm => |ctx| {
    ctx.eval::<i32, _>("null.property").or_script_error(&ctx)
  })
  .await
  .unwrap_err();
  assert_eq!(error.kind, ScriptErrorKind::Runtime);
  assert_eq!(error.name.as_deref(), Some("TypeError"));
  assert!(error.message.contains("null"), "{}", error.message);
}

#[tokio::test]
async fn settle_awaits_a_promise_and_passes_a_value_through() {
  let realm = realm().await;
  let vm = realm.handle();
  let out = vm_try!(vm => |ctx| {
    let plain = settle(&ctx, ctx.eval::<Value<'_>, _>("7").or_script_error(&ctx)?).await?;
    let later = ctx.eval::<Function<'_>, _>("async () => { await null; return 8 }").or_script_error(&ctx)?;
    let later = settle(&ctx, later.call(()).or_script_error(&ctx)?).await?;
    let early = ctx
      .eval::<Function<'_>, _>("async () => { throw new RangeError('before any await') }")
      .or_script_error(&ctx)?;
    let early = settle(&ctx, early.call(()).or_script_error(&ctx)?).await.unwrap_err();
    Ok::<_, ferrijs::ScriptError>((plain.as_int(), later.as_int(), early.name, early.message))
  })
  .await
  .unwrap();
  assert_eq!(
    out,
    (
      Some(7),
      Some(8),
      Some("RangeError".to_string()),
      "before any await".to_string()
    )
  );
}

#[tokio::test]
async fn fetch_failures_are_the_classes_the_spec_names() {
  let realm = Runtime::builder()
    .permissions(ferrijs::Permissions::none().allow_all_net())
    .build()
    .await
    .expect("runtime");
  let run = realm
    .eval_script(
      "const c = new AbortController(); c.abort();
       const out = [];
       try { await fetch('http://127.0.0.1:1/', { signal: c.signal }); } catch (e) { out.push([e.name, e instanceof DOMException]); }
       try { await fetch('http://127.0.0.1:1/'); } catch (e) { out.push([e.name, e instanceof TypeError]); }
       try { await new Response('not json').json(); } catch (e) { out.push([e.name, e instanceof SyntaxError]); }
       return out;",
      &[],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.unwrap(),
    serde_json::json!([["AbortError", true], ["TypeError", true], ["SyntaxError", true]])
  );
}

#[tokio::test]
async fn bytes_come_out_of_every_byte_shaped_value() {
  let realm = Runtime::builder().build().await.expect("runtime");
  let vm = realm.handle();
  let out = vm_try!(vm => |ctx| {
    let mut seen = Vec::new();
    for source in [
      "new Uint8Array([1, 2, 3])",
      "new Uint8Array([0, 1, 2, 3]).subarray(1)",
      "new Uint8Array([1, 2, 3]).buffer",
      "Buffer.from([1, 2, 3])",
      "new DataView(new Uint8Array([1, 2, 3]).buffer)",
    ] {
      let value: Value<'_> = ctx.eval(source).or_script_error(&ctx)?;
      seen.push(ferrijs::value::buffer_source_bytes(&ctx, &value).or_script_error(&ctx)?);
    }
    let text: Value<'_> = ctx.eval("'AQID'").or_script_error(&ctx)?;
    seen.push(ferrijs::value::value_to_bytes(&ctx, &text, Some("base64")).or_script_error(&ctx)?);
    let refused: Value<'_> = ctx.eval("({})").or_script_error(&ctx)?;
    let refused = ferrijs::value::buffer_source_bytes(&ctx, &refused).or_script_error(&ctx).unwrap_err();
    Ok::<_, ferrijs::ScriptError>((seen, refused.name))
  })
  .await
  .unwrap();
  assert!(out.0.iter().all(|bytes| bytes == &[1, 2, 3]), "{:?}", out.0);
  assert_eq!(out.1.as_deref(), Some("TypeError"));
}

#[tokio::test]
async fn a_failure_of_the_hosts_is_thrown_and_one_of_the_scripts_goes_on() {
  use ferrijs::js::{OrThrow, Pattern, RegExp};

  fn install(ctx: &Ctx<'_>) -> ferrijs::js::Result<()> {
    let globals = ctx.globals();
    let number = |ctx: Ctx<'_>, text: String| text.parse::<u8>().or_type_error(&ctx);
    globals.set("number", Function::new(ctx.clone(), number)?)?;
    let file = |ctx: Ctx<'_>| Err::<(), _>(std::io::Error::other("no such thing")).or_throw(&ctx);
    globals.set("file", Function::new(ctx.clone(), file)?)?;
    let call = |ctx: Ctx<'_>, callback: Function<'_>| callback.call::<_, ()>(()).or_range_error(&ctx);
    globals.set("call", Function::new(ctx.clone(), call)?)?;
    let kind = |pattern: Pattern| match pattern {
      Pattern::Text(text) => format!("text {text}"),
      Pattern::RegExp(RegExp { source, flags }) => format!("source {source} flags {flags}"),
    };
    globals.set("kind", Function::new(ctx.clone(), kind)?)
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("failing", install))
    .build()
    .await
    .expect("runtime");
  let source = "
    const said = (body) => { try { return body() } catch (error) { return error?.name + ': ' + error?.message } };
    return [number('5'), said(() => number('x')), said(() => file()), said(() => call(() => { throw new SyntaxError('own') })),
      kind('a'), kind(/a\\/b/gi), said(() => kind({ source: 'a', flags: '' })), said(() => kind(1))]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("runs"),
    serde_json::json!([
      5,
      "TypeError: invalid digit found in string",
      "Error: no such thing",
      "SyntaxError: own",
      "text a",
      "source a\\/b flags gi",
      "TypeError: expected a string or a RegExp",
      "TypeError: expected a string or a RegExp"
    ])
  );
}

#[tokio::test]
async fn an_error_of_the_hosts_has_a_class() {
  use ferrijs::value::{error_class, named_error, throw_named};

  fn install(ctx: &Ctx<'_>) -> ferrijs::js::Result<()> {
    let globals = ctx.globals();
    globals.set("LateError", error_class(ctx, "LateError")?)?;
    let fail = |ctx: Ctx<'_>, name: String| Err::<(), _>(throw_named(&ctx, &name, "no"));
    globals.set("fail", Function::new(ctx.clone(), fail)?)?;
    globals.set(
      "elsewhere",
      named_error(ctx, "PageError", "there", Some("    at page.js:1:2"))?,
    )
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("named", install))
    .build()
    .await
    .expect("runtime");
  let source = "
    const caught = (name) => { try { fail(name) } catch (error) { return error } };
    const late = caught('LateError'), type = caught('TypeError'), other = caught('OtherError');
    const own = new LateError('mine', { cause: 1 }); class Later extends LateError {}
    return [late instanceof LateError, late.name, String(late), Object.keys(late), typeof late.stack,
      type instanceof TypeError, other.constructor === Error, other.name, Object.keys(other),
      own.message, own.cause, new Later('x') instanceof LateError, LateError.name, LateError.length,
      (() => { try { LateError('x') } catch (error) { return error.name } })(),
      elsewhere instanceof Error, elsewhere.name, elsewhere.message, elsewhere.stack]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("runs"),
    serde_json::json!([
      true,
      "LateError",
      "LateError: no",
      [],
      "string",
      true,
      true,
      "OtherError",
      [],
      "mine",
      1,
      true,
      "LateError",
      1,
      "TypeError",
      true,
      "PageError",
      "there",
      "    at page.js:1:2"
    ])
  );
}

#[tokio::test]
async fn a_pattern_can_be_anywhere_in_what_serde_reads() {
  use ferrijs::js::{Options, Pattern, RegExp};

  #[derive(Debug, Default, serde::Deserialize, serde::Serialize)]
  #[serde(rename_all = "camelCase", default)]
  struct Config {
    test_match: Vec<Pattern>,
    only: Option<RegExp>,
    name: Option<Pattern>,
  }

  fn install(ctx: &Ctx<'_>) -> ferrijs::js::Result<()> {
    fn show(Options { value, .. }: Options<'_, Config>) -> String {
      serde_json::to_string(&value).expect("json")
    }
    ctx.globals().set("show", Function::new(ctx.clone(), show)?)
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("patterns", install))
    .build()
    .await
    .expect("runtime");
  let source = "
    const said = (value) => { try { return show(value) } catch (error) { return error.message } };
    return [said({ testMatch: [/a.b/gi, '*.ts'], only: /x/, name: 'n' }), said({ name: { source: 's' } }),
      said({ only: 'text' }).includes('RegExp'), said({ name: 5 }).includes('string or a RegExp')]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let shown = r#"{"testMatch":[{"source":"a.b","flags":"gi"},"*.ts"],"only":{"source":"x","flags":""},"name":"n"}"#;
  let sparse = r#"{"testMatch":[],"only":null,"name":{"source":"s","flags":""}}"#;
  assert_eq!(
    run.result.expect("runs"),
    serde_json::json!([shown, sparse, true, true])
  );
  let back: Config = serde_json::from_str(shown).expect("reads its own");
  assert_eq!(back.test_match.len(), 2);
}
