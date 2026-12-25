#![allow(clippy::expect_used)]
//! Classes as a host writes them, with nothing named but `ferrijs`.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use ferrijs::js::{
  Bytes, CallSignal, CallSite, CallStack, Class, Coerced, Ctx, Error, Function, Opt, Options, Result, This, Value,
};
use ferrijs::{FnExtension, RunOptions, Runtime};
use serde_json::json;

/// Something of the host's own, which knows nothing of scripts.
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

#[ferrijs::mixin]
impl Named {
  /// Written once, for every class that has a `name` and a `log`.
  pub fn full_name(&self) -> String {
    format!("the {}", self.name)
  }

  #[js(get)]
  pub fn name_length(&self) -> usize {
    self.name.len()
  }
}

mod shared {
  #[ferrijs::mixin]
  impl Closing {
    pub async fn close_after(&self, ms: u32) -> u32 {
      tokio::time::sleep(std::time::Duration::from_millis(ms.into())).await;
      self.log.0.lock().expect("a log").push(format!("closed {}", self.name));
      ms
    }
  }
}

#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct WaitOptions {
  ms: u32,
  note_text: String,
}

#[ferrijs::class]
pub struct PageJs<'js> {
  name: String,
  log: Arc<Log>,
  on_close: RefCell<Option<Function<'js>>>,
  last: Option<Value<'js>>,
}

#[ferrijs::methods(with(Named, shared::Closing))]
impl<'js> PageJs<'js> {
  #[js(constructor)]
  pub fn new(name: String, last: Opt<Value<'js>>) -> Self {
    Self {
      name,
      log: Arc::default(),
      on_close: RefCell::new(None),
      last: last.0,
    }
  }

  #[js(get)]
  pub fn last(&self) -> Option<Value<'js>> {
    self.last.clone()
  }

  pub fn on_close(&self, listener: Function<'js>) {
    self.on_close.replace(Some(listener));
  }

  pub fn close_now(this: This<Class<'js, Self>>) -> Result<Value<'js>> {
    let listener = this.borrow().on_close.borrow().clone();
    listener.ok_or(Error::Unknown)?.call((this.0.clone(),))
  }

  /// Ends when it is told to, and not before.
  pub async fn wait_long(&self, options: Options<'js, WaitOptions>) -> Result<String> {
    let WaitOptions { ms, note_text } = options.value;
    let wait = async {
      tokio::time::sleep(std::time::Duration::from_millis(ms.into())).await;
      Ok(note_text)
    };
    options.signal.race(wait).await
  }

  pub async fn where_from(&self, site: CallSite, stack: CallStack, tag: String) -> String {
    // What asked has been left by now.
    tokio::task::yield_now().await;
    let at = site.position().expect("a place");
    format!("{tag} {}:{} {}", at.file, at.line, stack.0.len())
  }

  pub fn reversed(&self, bytes: Bytes) -> Bytes {
    Bytes(bytes.0.into_iter().rev().collect())
  }

  #[js(static, rename = "of")]
  pub fn made_of(name: String) -> Self {
    Self::new(name, Opt(None))
  }
}

#[ferrijs::class(rename = "Pane")]
pub struct Frame {
  name: &'static str,
  log: Arc<Log>,
}

#[ferrijs::methods(with(shared::Closing), with(Named))]
impl Frame {}

#[ferrijs::class]
pub enum Shape<'js> {
  Empty,
  Tagged(Value<'js>, u8),
  Named { label: Value<'js>, size: usize },
}

#[ferrijs::methods]
impl<'js> Shape<'js> {
  pub fn describe(&self) -> Option<Value<'js>> {
    match self {
      Self::Empty => None,
      Self::Tagged(value, count) => (*count > 0).then(|| value.clone()),
      Self::Named { label, size } => (*size > 0).then(|| label.clone()),
    }
  }
}

fn install(ctx: &Ctx<'_>) -> Result<()> {
  let globals = ctx.globals();
  Class::<PageJs<'_>>::define(&globals)?;
  let frame = Frame {
    name: "frame",
    log: Arc::default(),
  };
  globals.set("frame", Class::instance(ctx.clone(), frame)?)?;
  globals.set("empty", Class::instance(ctx.clone(), Shape::Empty)?)?;
  globals.set(
    "tagged",
    Function::new(ctx.clone(), |ctx, value| {
      shape(&ctx, |value| Shape::Tagged(value, 1), value)
    })?,
  )?;
  globals.set(
    "labelled",
    Function::new(ctx.clone(), |ctx, value| {
      shape(&ctx, |label| Shape::Named { label, size: 1 }, value)
    })?,
  )
}

fn shape<'js>(ctx: &Ctx<'js>, make: fn(Value<'js>) -> Shape<'js>, value: Value<'js>) -> Result<Class<'js, Shape<'js>>> {
  Class::instance(ctx.clone(), make(value))
}

async fn eval(source: &str) -> serde_json::Value {
  let realm = Runtime::builder()
    .extension(FnExtension::new("classes", install))
    .build()
    .await
    .expect("a realm");
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  run.result.unwrap_or_else(|error| panic!("{error}"))
}

#[tokio::test]
async fn a_class_has_its_own_methods_and_those_of_its_mixins() {
  let out = eval(
    "const page = new Page('main', { a: 1 });
     let heard; page.onClose((closed) => { heard = closed === page; return 'bye' });
     return [page.fullName(), page.nameLength, page.last.a, page.closeNow(), heard,
       await page.closeAfter(1), Page.of('other').fullName(), Page.name,
       frame.fullName(), await frame.closeAfter(2), frame.constructor?.name ?? null];",
  )
  .await;
  let expected = json!([
    "the main",
    4,
    1,
    "bye",
    true,
    1,
    "the other",
    "Page",
    "the frame",
    2,
    "Object"
  ]);
  assert_eq!(out, expected);
}

#[tokio::test]
async fn what_a_class_holds_is_found_by_the_collector() {
  // Each holds itself by way of a closure or a field, so that only the collector can
  // free it. A realm that could not would fail as it ends.
  let out = eval(
    "for (let i = 0; i < 2000; i++) {
       const page = new Page('x', {}); page.last.page = page; page.onClose(() => page);
       const value = {}; value.shape = i % 2 ? tagged(value) : labelled(value);
       if (value.shape.describe() !== value) return 'another';
     }
     return empty.describe() ?? 'none';",
  )
  .await;
  assert_eq!(out, json!("none"));
}

#[tokio::test]
async fn options_are_read_into_a_type_and_carry_the_signal() {
  let out = eval(
    "const page = new Page('p'), said = async (promise) => {
       try { return await promise } catch (error) { return [error.name, error.message, error.cause?.message ?? error.cause] } };
     const stop = new AbortController(), began = Date.now();
     const waiting = said(page.waitLong({ ms: 60000, signal: stop.signal }));
     setTimeout(() => stop.abort(new Error('no longer')), 5);
     const stopped = await waiting;
     return [await said(page.waitLong({ ms: 1, noteText: 'done' })), await said(page.waitLong()), stopped,
       Date.now() - began < 5000, await said(page.waitLong({ signal: AbortSignal.abort('early') })),
       await said((async () => page.waitLong({ signal: {} }))()), await said((async () => page.waitLong(5))()),
       await said((async () => page.waitLong({ ms: 'x' }))()).then((error) => error[0])];",
  )
  .await;
  let aborted = "The operation was aborted";
  assert_eq!(
    out,
    json!([
      "done",
      "",
      ["AbortError", aborted, "no longer"],
      true,
      ["AbortError", aborted, "early"],
      [
        "TypeError",
        "The \"options.signal\" property must be an instance of AbortSignal. Received an instance of Object",
        null
      ],
      ["TypeError", "options must be an object", null],
      "TypeError"
    ])
  );
}

#[tokio::test]
async fn bytes_and_the_place_of_a_call_are_parameters() {
  let realm = Runtime::builder()
    .extension(FnExtension::new("classes", install))
    .build()
    .await
    .expect("a realm");
  let source = "const page = new Page('p');
    const inner = () => page.whereFrom('at');
    const view = new DataView(new Uint8Array([9, 1, 2, 3, 9]).buffer, 1, 3);
    const back = page.reversed(view);
    export default [await inner(), back instanceof Uint8Array, [...back], [...page.reversed(Buffer.from('ab'))]];";
  let run = realm
    .eval_module_source("place.mjs", source, &[], RunOptions::default())
    .await;
  let out = run.result.unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(out, json!(["at place.mjs:2 2", true, [3, 2, 1], [98, 97]]));
}

/// Adds what it declares, and says in `built` when each is made.
struct Declares {
  name: &'static str,
  requires: Vec<&'static str>,
}

impl ferrijs::Extension for Declares {
  fn name(&self) -> &str {
    self.name
  }

  fn requires(&self) -> &[&str] {
    &self.requires
  }

  fn globals(&self, globals: &mut ferrijs::Globals) {
    let name = self.name;
    globals.add(name, move |ctx| {
      ferrijs::host::with(ctx, |built: &mut Vec<&'static str>| built.push(name));
      ferrijs::js::IntoJs::into_js(name, ctx)
    });
    if name == "base" {
      globals.class::<Frame>();
    }
  }

  fn install(&self, ctx: &Ctx<'_>) -> Result<()> {
    ferrijs::host::with_or_default(ctx, |_: &mut Vec<&'static str>| ());
    let order: Option<String> = ctx.globals().get("order")?;
    let order = order.map_or_else(String::new, |order| order + " ") + self.name;
    ctx.globals().set("order", order)?;
    let built = Function::new(ctx.clone(), |ctx: Ctx<'_>| {
      ferrijs::host::get::<Vec<&'static str>>(&ctx)
    })?;
    ctx.globals().set("built", built)
  }
}

fn declares(name: &'static str, requires: &[&'static str]) -> Declares {
  Declares {
    name,
    requires: requires.to_vec(),
  }
}

#[tokio::test]
async fn extensions_come_after_what_they_require_and_are_made_when_read() {
  let realm = Runtime::builder()
    .extension(declares("top", &["middle", "base"]))
    .extension(declares("alone", &[]))
    .extension(declares("middle", &["base"]))
    .extension(declares("base", &[]))
    .build()
    .await
    .expect("a realm");
  let run = realm.eval_script(
    "const before = built(); return [order, before, middle, middle, built(), 'top' in globalThis]",
    &[],
    RunOptions::default(),
  );
  let out = run.await.result.unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(
    out,
    json!(["alone base middle top", [], "middle", "middle", ["middle"], true])
  );
}

#[tokio::test]
async fn a_realm_without_what_an_extension_requires_is_not_built() {
  let failed = |builder: ferrijs::Builder| async {
    match builder.build().await {
      Ok(_) => panic!("a realm was built"),
      Err(error) => error.message,
    }
  };
  let missing = Runtime::builder().extension(declares("top", &["base"]));
  assert_eq!(
    failed(missing).await,
    "extension `top` requires `base`, which was not added"
  );
  let round = Runtime::builder()
    .extension(declares("one", &["other"]))
    .extension(declares("other", &["one"]));
  let expected = "extension `one` requires `other`, which requires it in turn";
  assert_eq!(failed(round).await, expected);
}

#[tokio::test]
async fn only_the_globals_that_are_named_are_there() {
  let realm = Runtime::builder()
    .extension(declares("acme", &[]))
    .realm(ferrijs::RealmOptions {
      only_globals: Some(vec!["acme".into(), "setTimeout".into()]),
      ..ferrijs::RealmOptions::default()
    })
    .build()
    .await
    .expect("a realm");
  let source = "return [acme, typeof setTimeout, typeof Map, typeof Promise, ['order', 'fetch', 'process', 'Buffer',
    'console', 'require', 'URL', 'queueMicrotask', 'structuredClone'].filter((name) => name in globalThis)]";
  for _ in 0..2 {
    let run = realm.eval_script(source, &[], RunOptions::default()).await;
    let out = run.result.unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(out, json!(["acme", "function", "function", "function", []]));
  }
}

/// `frame(id)`, counting how often one is made.
fn install_frames<'js>(ctx: &Ctx<'js>, count: &Arc<std::sync::atomic::AtomicUsize>) -> Result<()> {
  let count = Arc::clone(count);
  let frame = Function::new(ctx.clone(), move |ctx: Ctx<'js>, id: u32| {
    ferrijs::host::object_for(&ctx, id, || {
      count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      Ok(Frame {
        name: "same",
        log: Arc::default(),
      })
    })
  })?;
  ctx.globals().set("frame", frame)
}

#[tokio::test]
async fn a_key_has_one_object_for_as_long_as_a_script_holds_it() {
  let made = Arc::new(std::sync::atomic::AtomicUsize::new(0));
  let count = Arc::clone(&made);
  let install = move |ctx: &Ctx<'_>| install_frames(ctx, &count);
  let realm = Runtime::builder()
    .extension(FnExtension::new("frames", install))
    .build()
    .await
    .expect("a realm");
  let source = "const one = frame(1); one.mark = 7;
    return [frame(1) === one, frame(1).mark, frame(2) === one, frame(1).fullName()]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  let out = run.result.unwrap_or_else(|error| panic!("{error}"));
  assert_eq!(out, json!([true, 7, false, "the same"]));
  // Nothing of the first run holds them any more.
  let run = realm
    .eval_script("return frame(1).mark ?? 'new'", &[], RunOptions::default())
    .await;
  assert_eq!(run.result.expect("runs"), json!("new"));
  assert_eq!(made.load(std::sync::atomic::Ordering::Relaxed), 3);
}

/// What a method keeps, which the realm has nothing of before the first call.
#[derive(Default)]
struct Seen(usize);

struct Last(usize);

#[ferrijs::class]
struct Waiter {}

#[ferrijs::methods]
impl Waiter {
  /// It parses its options itself, which still have the signal in them.
  pub async fn wait(&self, _text: Coerced<String>, options: Opt<Value<'_>>, signal: CallSignal<'_>) -> Result<bool> {
    let has_it = match options.0.as_ref().and_then(Value::as_object) {
      Some(options) => options.contains_key("signal")?,
      None => false,
    };
    let done = async {
      tokio::time::sleep(std::time::Duration::from_millis(5)).await;
      Ok(has_it)
    };
    signal.0.race(done).await
  }

  pub fn ignores(&self, _options: Value<'_>) {}

  pub fn count(&self, ctx: Ctx<'_>) -> usize {
    ferrijs::host::with_or_default(&ctx, |seen: &mut Seen| {
      // Another type in the middle of this one.
      ferrijs::host::set(&ctx, Last(seen.0));
      seen.0 += 1;
      seen.0
    })
  }

  pub fn is_given(&self, signal: CallSignal<'_>) -> bool {
    signal.0.ctx().is_some()
  }
}

#[tokio::test]
async fn a_call_knows_the_signal_it_was_given() {
  fn install(ctx: &Ctx<'_>) -> Result<()> {
    let waiter = Class::instance(ctx.clone(), Waiter {})?;
    CallSignal::prepare::<Waiter>(ctx)?;
    ctx.globals().set("waiter", waiter)
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("waiter", install))
    .build()
    .await
    .expect("a realm");
  let source = "
    const said = (promise) => promise.catch((error) => [error.name, error.cause]);
    const signal = AbortSignal.abort('early'), live = new AbortController();
    const late = said(waiter.wait('', { signal: live.signal })); live.abort('late');
    // Reading the first argument makes a call of its own, before this one has its signal.
    const nested = { toString() { seen.push(waiter.isGiven({ a: 1 }), waiter.isGiven({ signal })); return ''; } }, seen = [];
    const outer = said(waiter.wait(nested, { signal }));
    waiter.ignores({ signal });
    return [await waiter.wait('', {}), await waiter.wait('', { signal: new AbortController().signal }),
      await waiter.wait('', { signal: 'text' }), await late, await outer, seen, waiter.isGiven(),
      waiter.isGiven({ signal }, null, 'x'), waiter.wait.name, waiter.wait.length, Object.keys(waiter)]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(
    run.result.expect("runs"),
    json!([
      false,
      true,
      true,
      ["AbortError", "late"],
      ["AbortError", "early"],
      [false, true],
      false,
      true,
      "wait",
      1,
      []
    ])
  );
}

#[tokio::test]
async fn a_method_that_looks_for_a_signal_can_keep_state() {
  fn install(ctx: &Ctx<'_>) -> Result<()> {
    let waiter = Class::instance(ctx.clone(), Waiter {})?;
    CallSignal::prepare::<Waiter>(ctx)?;
    let last = |ctx: Ctx<'_>| ferrijs::host::take::<Last>(&ctx).map(|last| last.0);
    ctx.globals().set("last", Function::new(ctx.clone(), last)?)?;
    ctx.globals().set("waiter", waiter)
  }

  let realm = Runtime::builder()
    .extension(FnExtension::new("waiter", install))
    .build()
    .await
    .expect("a realm");
  let source = "return [waiter.count(), waiter.count(), waiter.count(), last(), last() ?? null]";
  let run = realm.eval_script(source, &[], RunOptions::default()).await;
  assert_eq!(run.result.expect("runs"), json!([1, 2, 3, 2, null]));
}
