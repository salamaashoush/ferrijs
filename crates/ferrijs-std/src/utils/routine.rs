//! Rust `async` blocks that run on the engine's own microtasks.
//!
//! A future spawned on the realm is polled by its loop, so everything it waits
//! for costs a trip there and back, and comes after microtasks that were queued
//! later. One of these is resumed by the promise it waits for, inside that
//! promise's own job, exactly where an `async` function written in JavaScript
//! would be.
//!
//! What a block holds is not known to the collector. The realm therefore owns
//! every block that has not finished, and drops them as it ends.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};

use rquickjs::{Class, Ctx, JsLifetime, Result, Value};

use super::native::{caught, native_raw};
use super::raw::{Engine, Ref};

type Block<'js> = Pin<Box<dyn Future<Output = ()> + 'js>>;

struct Routines<'js> {
  waiting: RefCell<HashMap<u32, Block<'js>>>,
  next: Cell<u32>,
  /// The one that is running.
  current: Cell<u32>,
}

#[derive(Clone)]
struct Loaded<'js>(Rc<Routines<'js>>);

// SAFETY: the blocks hold values of the context the userdata is stored on;
// `Changed` only renames that lifetime.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Loaded<'js> {
  type Changed<'to> = Loaded<'to>;
}

fn routines<'js>(ctx: &Ctx<'js>) -> Rc<Routines<'js>> {
  if let Some(loaded) = ctx.userdata::<Loaded<'js>>() {
    return Rc::clone(&loaded.0);
  }
  let made = Rc::new(Routines {
    waiting: RefCell::default(),
    next: Cell::new(1),
    current: Cell::new(0),
  });
  crate::utils::userdata::keep(ctx, Loaded(Rc::clone(&made)));
  made
}

/// Let go of every block that waits, for the end of the realm.
pub(crate) fn stop<'js>(ctx: &Ctx<'js>) {
  let loaded = ctx.userdata::<Loaded<'js>>().map(|loaded| Rc::clone(&loaded.0));
  if let Some(routines) = loaded {
    let waiting = routines.waiting.take();
    drop(waiting);
  }
}

/// Run a block up to where it first waits, and from there on as what it waits
/// for settles.
pub fn start<'js>(ctx: &Ctx<'js>, block: impl Future<Output = ()> + 'js) {
  let routines = routines(ctx);
  let id = routines.next.get();
  routines.next.set(id.wrapping_add(1).max(1));
  advance(&routines, id, Box::pin(block));
}

fn advance<'js>(routines: &Routines<'js>, id: u32, mut block: Block<'js>) {
  let outer = routines.current.replace(id);
  let polled = block.as_mut().poll(&mut Context::from_waker(Waker::noop()));
  routines.current.set(outer);
  if polled.is_pending() {
    routines.waiting.borrow_mut().insert(id, block);
  }
}

fn resume(ctx: &Ctx<'_>, id: u32) {
  let routines = routines(ctx);
  let block = routines.waiting.borrow_mut().remove(&id);
  if let Some(block) = block {
    advance(&routines, id, block);
  }
}

/// A promise for what a block comes to.
pub fn promise<'js>(ctx: &Ctx<'js>, block: impl Future<Output = Result<Value<'js>>> + 'js) -> Result<Value<'js>> {
  let (promise, resolve, reject) = rquickjs::Promise::new(ctx)?;
  let settled = ctx.clone();
  start(ctx, async move {
    let told = match block.await {
      Ok(value) => resolve.call::<_, ()>((value,)),
      Err(error) => caught(&settled, error).and_then(|error| reject.call::<_, ()>((error,))),
    };
    if let Err(error) = told {
      crate::uncaught::report_error(&settled, &error);
    }
  });
  Ok(promise.into_value())
}

/// What a promise came to, once it has.
type Outcome<'js> = Rc<RefCell<Option<std::result::Result<Value<'js>, Value<'js>>>>>;

/// Where the functions given to `then` leave it: one entry for each that has
/// not been called.
struct Awaited<'js> {
  open: RefCell<HashMap<u32, Outcome<'js>>>,
  next: Cell<u32>,
}

#[derive(Clone)]
struct Waits<'js>(Rc<Awaited<'js>>);

// SAFETY: as for `Loaded`.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Waits<'js> {
  type Changed<'to> = Waits<'to>;
}

fn waits<'js>(ctx: &Ctx<'js>) -> Rc<Awaited<'js>> {
  if let Some(waits) = ctx.userdata::<Waits<'js>>() {
    return Rc::clone(&waits.0);
  }
  let made = Rc::new(Awaited {
    open: RefCell::default(),
    next: Cell::new(1),
  });
  crate::utils::userdata::keep(ctx, Waits(Rc::clone(&made)));
  made
}

/// `await value`.
pub async fn settle<'js>(value: Value<'js>) -> Result<Value<'js>> {
  let ctx = value.ctx().clone();
  let outcome: Outcome<'js> = Rc::default();
  listen(&ctx, &value, &outcome)?;
  drop(value);
  let settled = std::future::poll_fn(|_| match outcome.borrow_mut().take() {
    Some(settled) => Poll::Ready(settled),
    None => Poll::Pending,
  })
  .await;
  settled.map_err(|error| ctx.throw(error))
}

fn listen<'js>(ctx: &Ctx<'js>, value: &Value<'js>, outcome: &Outcome<'js>) -> Result<()> {
  let engine = Engine::new(ctx);
  let given = Ref::of(value);
  // One of the engine's is waited for as it is; anything else becomes one.
  let promise = if given.is_promise() {
    given.to_own()
  } else {
    engine.settled(given, true)?
  };
  let waits = waits(ctx);
  let id = waits.next.get();
  waits.next.set(id.wrapping_add(1));
  waits.open.borrow_mut().insert(id, Rc::clone(outcome));
  let routine = engine.number(routines(ctx).current.get().into());
  let id = engine.number(id.into());
  let held = [id.by_ref(), routine.by_ref()];
  let kept = native_raw(engine, c"", 1, &held, |call| tell(&call, true))?;
  let broken = native_raw(engine, c"", 1, &held, |call| tell(&call, false))?;
  // Through the script's `then` when there is a context to carry: that is what
  // carries it.
  if crate::node::async_context::frame(ctx).is_undefined() {
    promise.by_ref().then(kept.by_ref(), broken.by_ref())?;
  } else {
    let promise: rquickjs::Object<'js> = promise.into_value(ctx).get()?;
    let then: Value<'js> = promise.get("then")?;
    Ref::of(&then).call(Ref::of(promise.as_value()), &[kept.by_ref(), broken.by_ref()])?;
  }
  Ok(())
}

fn tell<'js>(call: &super::native::Call<'_, 'js>, kept: bool) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (id, routine): (u32, u32) = (call.held_as(0)?, call.held_as(1)?);
  let outcome = waits(ctx).open.borrow_mut().remove(&id);
  if let Some(outcome) = outcome {
    let value = call.arg(0);
    *outcome.borrow_mut() = Some(if kept { Ok(value) } else { Err(value) });
    resume(ctx, routine);
  }
  call.undefined()
}

/// Something one block waits for and another part sets off.
#[derive(Clone, Default)]
pub struct Bell(Rc<(Cell<bool>, Cell<u32>)>);

impl Bell {
  /// Wait until it rings, or go on if it has rung since the last time.
  pub async fn wait(&self, ctx: &Ctx<'_>) {
    self.0.1.set(routines(ctx).current.get());
    std::future::poll_fn(|_| {
      if self.0.0.replace(false) {
        Poll::Ready(())
      } else {
        Poll::Pending
      }
    })
    .await;
    self.0.1.set(0);
  }

  /// Ring it. Who waits goes on in a microtask of its own.
  pub fn ring(&self, ctx: &Ctx<'_>) -> Result<()> {
    self.0.0.set(true);
    let waiting = self.0.1.get();
    if waiting == 0 {
      return Ok(());
    }
    let engine = Engine::new(ctx);
    crate::uncaught::tick(
      ctx,
      |ctx, args| {
        resume(ctx, args[0].int().cast_unsigned());
        Ok(())
      },
      &[engine.int(waiting.cast_signed()).by_ref()],
    )
  }

  /// Go on with who waits right away.
  fn ring_now(&self, ctx: &Ctx<'_>) {
    self.0.0.set(true);
    let waiting = self.0.1.get();
    if waiting != 0 {
      resume(ctx, waiting);
    }
  }
}

/// What was asked of a [`generator`].
enum Asked<'js> {
  Next,
  Return(Value<'js>),
  Throw(Value<'js>),
}

struct Request<'js> {
  asked: Asked<'js>,
  resolve: rquickjs::Function<'js>,
  reject: rquickjs::Function<'js>,
}

struct Generating<'js> {
  requests: RefCell<std::collections::VecDeque<Request<'js>>>,
  bell: Bell,
  over: Cell<bool>,
}

/// The inside of a generator, with which its block gives values.
#[derive(Clone)]
pub struct Yield<'js>(Rc<Generating<'js>>);

/// The outside asked for no more.
pub struct Ended;

impl<'js> Yield<'js> {
  /// Give a value to who asked for one, and wait to be asked again.
  pub async fn give(&self, ctx: &Ctx<'js>, value: Value<'js>) -> std::result::Result<(), Ended> {
    self.answer(ctx, value, false);
    self.asked(ctx).await
  }

  fn answer(&self, ctx: &Ctx<'js>, value: Value<'js>, done: bool) {
    let request = self.0.requests.borrow_mut().pop_front();
    if let Some(request) = request {
      let told = step(ctx, value, done).and_then(|step| request.resolve.call::<_, ()>((step,)));
      if let Err(error) = told {
        crate::uncaught::report_error(ctx, &error);
      }
    }
  }

  async fn asked(&self, ctx: &Ctx<'js>) -> std::result::Result<(), Ended> {
    loop {
      match self.0.requests.borrow().front().map(|request| &request.asked) {
        Some(Asked::Next) => return Ok(()),
        Some(_) => return Err(Ended),
        None => {},
      }
      self.0.bell.wait(ctx).await;
    }
  }

  /// The block is done: settle whatever was asked, and all that is asked from
  /// now on.
  fn end(&self, ctx: &Ctx<'js>, failed: Option<Value<'js>>) {
    self.0.over.set(true);
    let mut failed = failed;
    loop {
      let request = self.0.requests.borrow_mut().pop_front();
      let Some(request) = request else {
        return;
      };
      let nothing = Value::new_undefined(ctx.clone());
      let told = match (request.asked, failed.take()) {
        (Asked::Next, Some(error)) | (Asked::Throw(error), _) => request.reject.call::<_, ()>((error,)),
        (Asked::Return(value), _) => step(ctx, value, true).and_then(|step| request.resolve.call::<_, ()>((step,))),
        (Asked::Next, None) => step(ctx, nothing, true).and_then(|step| request.resolve.call::<_, ()>((step,))),
      };
      if let Err(error) = told {
        crate::uncaught::report_error(ctx, &error);
      }
    }
  }
}

/// `{ value, done }`
pub fn step<'js>(ctx: &Ctx<'js>, value: Value<'js>, done: bool) -> Result<Value<'js>> {
  let step = rquickjs::Object::new(ctx.clone())?;
  step.set("value", value)?;
  step.set("done", done)?;
  Ok(step.into_value())
}

/// An asynchronous generator, whose block runs once it is first asked. `Ended`
/// from [`Yield::give`] is to be passed on, after what a `finally` would do.
pub fn generator<'js, F, B>(ctx: &Ctx<'js>, block: F) -> Result<Value<'js>>
where
  F: FnOnce(Yield<'js>) -> B + 'js,
  B: Future<Output = Result<()>> + 'js,
{
  let inside = Yield(Rc::new(Generating {
    requests: RefCell::default(),
    bell: Bell::default(),
    over: Cell::new(false),
  }));
  let outside = Class::instance(ctx.clone(), Generator { inside: inside.clone() })?;
  let within = ctx.clone();
  start(ctx, async move {
    if inside.asked(&within).await.is_err() {
      inside.end(&within, None);
      return;
    }
    let ended = block(inside.clone()).await;
    let failed = ended.err().and_then(|error| caught(&within, error).ok());
    inside.end(&within, failed);
  });
  let generator = rquickjs::Object::new(ctx.clone())?;
  let held = [outside.into_value()];
  for (name, body) in GENERATOR {
    generator.set(*name, super::native::native(ctx, name, 1, &held, *body)?)?;
  }
  generator.set(
    rquickjs::atom::PredefinedAtom::SymbolAsyncIterator,
    super::native::native(ctx, "[Symbol.asyncIterator]", 0, &[], |call| Ok(call.this()))?,
  )?;
  Ok(generator.into_value())
}

const GENERATOR: &[(&str, super::native::Native)] = &[
  ("next", |call| request(&call, Asked::Next)),
  ("return", |call| {
    let value = call.arg(0);
    request(&call, Asked::Return(value))
  }),
  ("throw", |call| {
    let value = call.arg(0);
    request(&call, Asked::Throw(value))
  }),
];

/// The outside of a generator, for its methods to hold. The block is the
/// realm's, so there is nothing here for the collector to follow.
#[rquickjs::class]
struct Generator<'js> {
  inside: Yield<'js>,
}

impl<'js> rquickjs::class::Trace<'js> for Generator<'js> {
  fn trace<'a>(&self, _tracer: rquickjs::class::Tracer<'a, 'js>) {}
}

// SAFETY: as for `Loaded`.
#[allow(unsafe_code)]
unsafe impl<'js> JsLifetime<'js> for Generator<'js> {
  type Changed<'to> = Generator<'to>;
}

fn request<'js>(call: &super::native::Call<'_, 'js>, asked: Asked<'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let generator: Class<'js, Generator<'js>> = call.held_as(0)?;
  let inside = generator.borrow().inside.clone();
  let (promise, resolve, reject) = rquickjs::Promise::new(ctx)?;
  inside
    .0
    .requests
    .borrow_mut()
    .push_back(Request { asked, resolve, reject });
  if inside.0.over.get() {
    inside.end(ctx, None);
  } else {
    inside.0.bell.ring_now(ctx);
  }
  Ok(promise.into_value())
}
