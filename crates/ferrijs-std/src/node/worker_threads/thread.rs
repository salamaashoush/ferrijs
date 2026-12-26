//! `Worker`: a realm of its own on a thread of its own, which the host starts.
//!
//! What goes between the two is not JavaScript's: the order that a worker is started by,
//! and what it tells of itself. The host makes a realm out of the first with no more
//! authority than the one that asked, and does the second as it goes.

use std::cell::RefCell;
use std::path::PathBuf;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use rquickjs::atom::PredefinedAtom;
use rquickjs::class::{Trace, Tracer};
use rquickjs::function::{Constructor, This};
use rquickjs::object::Property;
use rquickjs::{Class, Ctx, Function, IntoJs as _, JsLifetime, Object, Result, Value};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::buffer::Buffer;
use crate::events::extended::hidden;
use crate::node::net::args::{emit, invoke};
use crate::node::render::text_of;
use crate::node::util::types::{Class as Kind, class_of};
use crate::node::{check, coded, unavailable};
use crate::uncaught::tick;
use crate::utils::native::{Call, Native, caught, class, getter, methods, native};
use crate::utils::raw::Ref;
use crate::web::messaging::{self, State};
use crate::web::post::{self, End, Family, Message};
use crate::web::shared::Halts;

/// What a worker runs.
pub enum Entry {
  File(PathBuf),
  /// Source, as a `CommonJS` file has it.
  Script(String),
  /// Source, as an ES module has it.
  Module(String),
}

/// What it takes to start a worker.
pub struct Order {
  pub entry: Entry,
  /// `process.argv` after the file.
  pub argv: Vec<String>,
  /// All of `process.env`.
  pub env: Vec<(String, String)>,
  pub exec_argv: Option<Vec<String>>,
  /// How much memory and stack it asks to have at most, in bytes.
  pub memory: Option<usize>,
  pub stack: Option<usize>,
  /// Whether what it writes to its output and to its error output goes to
  /// [`Events::output`], and not where the realm that asked writes.
  pub captures: [bool; 2],
  /// What it reads as its input.
  pub input: Option<Input>,
  pub name: String,
  /// For its realm, before any script runs there.
  pub seed: Seed,
  pub events: Events,
}

/// A host that lets a realm have workers.
pub trait Threads: Send + Sync {
  /// Start one. What it is told of goes to [`Order::events`], and the last of that is
  /// [`Events::exit`].
  ///
  /// # Errors
  ///
  /// Why there can be no more.
  fn start(&self, order: Order) -> std::result::Result<Arc<dyn Running>, String>;
}

/// A worker that was started.
pub trait Running: Send + Sync {
  /// End it, whatever it is at.
  fn stop(&self);
}

struct ThreadsUd(Arc<dyn Threads>);

// SAFETY: holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for ThreadsUd {
  type Changed<'to> = ThreadsUd;
}

/// Let the realm have workers.
pub fn allow(ctx: &Ctx<'_>, threads: Arc<dyn Threads>) {
  crate::utils::userdata::keep(ctx, ThreadsUd(threads));
}

enum Happened {
  Online,
  Output(usize, Vec<u8>),
  /// Something was thrown, as a message of it.
  Threw(Message),
  /// The same, where there is nothing to send.
  Failed(Failure),
  Exited(i32),
}

struct Failure {
  name: String,
  message: String,
  stack: Option<String>,
  code: Option<&'static str>,
}

/// What a worker tells of itself, from its own thread.
#[derive(Clone)]
pub struct Events {
  tell: UnboundedSender<Happened>,
  /// Whether it told of an error. There is one at most.
  has_failed: Arc<AtomicBool>,
}

impl Events {
  /// It is about to run its script.
  pub fn online(&self) {
    let _ = self.tell.send(Happened::Online);
  }

  /// It wrote to its output, 1, or to its error output, 2.
  pub fn output(&self, to: i32, bytes: &[u8]) {
    let _ = self.tell.send(Happened::Output(usize::from(to == 2), bytes.to_vec()));
  }

  /// It could not run, or failed in a way that no script threw. Told of an error already,
  /// this is no news.
  pub fn failed(&self, name: &str, message: &str, stack: Option<String>, code: Option<&'static str>) {
    if !self.has_failed.swap(true, Ordering::Relaxed) {
      let _ = self.tell.send(Happened::Failed(Failure {
        name: name.to_owned(),
        message: message.to_owned(),
        stack,
        code,
      }));
    }
  }

  /// It is over.
  pub fn exit(&self, code: i32) {
    let _ = self.tell.send(Happened::Exited(code));
  }
}

/// What the realm of a worker knows from the start.
pub struct Seed {
  id: u32,
  name: String,
  limits: Limits,
  data: Message,
  environment: Message,
  port: End,
  family: Arc<Family>,
  events: Events,
}

/// As a script names them, in MiB.
#[derive(Clone, Copy, Default)]
struct Limits([Option<f64>; 4]);

const LIMITS: [&str; 4] = [
  "maxYoungGenerationSizeMb",
  "maxOldGenerationSizeMb",
  "codeRangeSizeMb",
  "stackSizeMb",
];
const OLD: usize = 1;
const STACK: usize = 3;

impl Limits {
  fn value<'js>(self, ctx: &Ctx<'js>) -> Result<Object<'js>> {
    let limits = Object::new(ctx.clone())?;
    for (name, limit) in LIMITS.into_iter().zip(self.0) {
      limits.set(name, limit.unwrap_or(-1.0))?;
    }
    Ok(limits)
  }

  fn bytes(self, at: usize) -> Option<usize> {
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)] // More than there is stays that.
    self.0[at].map(|limit| (limit.max(0.0) * 1024.0 * 1024.0) as usize)
  }
}

struct Seeded {
  id: u32,
  name: String,
  limits: Limits,
  /// Until the module is loaded.
  rest: RefCell<Option<(Message, Message, End)>>,
  events: Events,
}

struct SeededUd(Rc<Seeded>);

// SAFETY: holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for SeededUd {
  type Changed<'to> = SeededUd;
}

fn seeded(ctx: &Ctx<'_>) -> Option<Rc<Seeded>> {
  ctx.userdata::<SeededUd>().map(|seeded| Rc::clone(&seeded.0))
}

impl Seed {
  /// Make the realm that of the worker. Nothing is to have run in it.
  pub fn install(self, ctx: &Ctx<'_>) {
    post::adopt(ctx, self.family);
    let seeded = Seeded {
      id: self.id,
      name: self.name,
      limits: self.limits,
      rest: RefCell::new(Some((self.data, self.environment, self.port))),
      events: self.events,
    };
    crate::utils::userdata::keep(ctx, SeededUd(Rc::new(seeded)));
  }
}

/// Fill in what a worker finds in the module. `environment` is a `Map`.
pub(super) fn describe<'js>(exports: &Object<'js>, environment: &Object<'js>) -> Result<()> {
  let ctx = exports.ctx();
  let Some(seeded) = seeded(ctx) else {
    return Ok(());
  };
  exports.set("isMainThread", false)?;
  exports.set("threadId", seeded.id)?;
  exports.set("threadName", seeded.name.as_str())?;
  exports.set("resourceLimits", seeded.limits.value(ctx)?)?;
  let rest = seeded.rest.borrow_mut().take();
  if let Some((data, shared, port)) = rest {
    exports.set("workerData", data.open(ctx)?.0)?;
    exports.set("parentPort", messaging::port_over(ctx, port)?)?;
    let set: Function<'js> = environment.get("set")?;
    for pair in shared.open(ctx)?.0.get::<Vec<Vec<Value<'js>>>>()? {
      if let [key, value] = &pair[..] {
        set.call::<_, ()>((This(environment.clone()), key.clone(), value.clone()))?;
      }
    }
  }
  Ok(())
}

/// Tell whoever started this worker what it threw. In any other realm it does nothing.
pub fn tell_error(thrown: &Value<'_>) {
  let ctx = thrown.ctx();
  let Some(seeded) = seeded(ctx) else { return };
  let halts = ctx.userdata::<Halts>().map(|halts| halts.clone());
  // One that ends because it is to, or because it has no memory left, threw nothing.
  let is_ending = crate::node::process::is_exiting(ctx) || halts.is_some_and(|halts| (halts.0)());
  if is_ending || is_no_memory(thrown) || seeded.events.has_failed.load(Ordering::Relaxed) {
    return;
  }
  match packed(ctx, thrown) {
    Ok(message) => {
      seeded.events.has_failed.store(true, Ordering::Relaxed);
      let _ = seeded.events.tell.send(Happened::Threw(message));
    },
    Err(error) => {
      let _ = caught(ctx, error);
      let mut shown = String::new();
      let inspector = crate::node::inspect::Inspector::verbatim(false);
      if inspector.value(&mut shown, thrown, 0).is_err() {
        ctx.catch();
      }
      seeded.events.failed("Error", &shown, None, None);
    },
  }
}

fn is_no_memory(thrown: &Value<'_>) -> bool {
  let text = |name: PredefinedAtom| thrown.as_object()?.get::<_, String>(name).ok();
  text(PredefinedAtom::Name).as_deref() == Some("InternalError")
    && text(PredefinedAtom::Message).as_deref() == Some("out of memory")
}

/// An error with what the format leaves out of it: a `code`, say, and a name of its own.
fn packed<'js>(ctx: &Ctx<'js>, thrown: &Value<'js>) -> Result<Message> {
  let pack = Object::new(ctx.clone())?;
  pack.set("thrown", thrown.clone())?;
  if class_of(ctx, thrown.as_raw()) == Kind::Error {
    let (error, more) = (thrown.get::<Object<'js>>()?, Object::new(ctx.clone())?);
    let name: Value<'js> = error.get(PredefinedAtom::Name)?;
    if name.is_string() {
      more.set("name", name)?;
    }
    for entry in error.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      match crate::web::clone::clone(ctx, &value) {
        Ok(value) => more.set(name, value)?,
        Err(_) => drop(ctx.catch()),
      }
    }
    pack.set("more", more)?;
  }
  post::message(ctx, pack.as_value(), &post::Given::default())
}

fn unpacked<'js>(ctx: &Ctx<'js>, message: Message) -> Result<Value<'js>> {
  let pack: Object<'js> = message.open(ctx)?.0.get()?;
  let thrown: Value<'js> = pack.get("thrown")?;
  if let (Some(error), Some(more)) = (thrown.as_object(), pack.get::<_, Option<Object<'js>>>("more")?) {
    for entry in more.props::<String, Value<'js>>() {
      let (name, value) = entry?;
      if name == "name" {
        if error.get::<_, Value<'js>>("name")? != value {
          error.prop("name", Property::from(value).writable().configurable())?;
        }
      } else {
        error.set(name, value)?;
      }
    }
  }
  Ok(thrown)
}

/// What a worker reads as its input: whatever the other side writes.
pub struct Input {
  parts: UnboundedReceiver<Vec<u8>>,
  part: Vec<u8>,
  at: usize,
}

impl tokio::io::AsyncRead for Input {
  fn poll_read(
    mut self: Pin<&mut Self>,
    cx: &mut Context<'_>,
    into: &mut tokio::io::ReadBuf<'_>,
  ) -> Poll<std::io::Result<()>> {
    while self.at == self.part.len() {
      match std::task::ready!(self.parts.poll_recv(cx)) {
        Some(part) => (self.part, self.at) = (part, 0),
        None => return Poll::Ready(Ok(())),
      }
    }
    let end = self.part.len().min(self.at + into.remaining());
    into.put_slice(&self.part[self.at..end]);
    self.at = end;
    Poll::Ready(Ok(()))
  }
}

/// What a `Worker` is over.
#[rquickjs::class]
#[derive(JsLifetime)]
struct Thread<'js> {
  /// Until it is over.
  running: Option<Arc<dyn Running>>,
  port: Option<Rc<End>>,
  state: Rc<State>,
  id: u32,
  name: String,
  limits: Limits,
  /// Its output, its error output and its input, where there is one.
  streams: Vec<Option<Object<'js>>>,
}

// SAFETY: numbers and nothing else.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for Limits {
  type Changed<'to> = Limits;
}

impl<'js> Trace<'js> for Thread<'js> {
  fn trace<'a>(&self, tracer: Tracer<'a, 'js>) {
    for stream in self.streams.iter().flatten() {
      stream.trace(tracer);
    }
  }
}

impl Drop for Thread<'_> {
  fn drop(&mut self) {
    // The realm that started it is gone, and what a worker is for with it.
    if let Some(running) = &self.running {
      running.stop();
    }
  }
}

type Own<'js> = Class<'js, Thread<'js>>;

const THREAD: &str = "ferrijs.thread";

fn thread<'js>(worker: &Object<'js>) -> Result<Own<'js>> {
  let ctx = worker.ctx();
  worker
    .get::<_, Option<Own<'js>>>(hidden(ctx, THREAD)?)?
    .ok_or_else(|| check::invalid_this(ctx, "Worker"))
}

fn own<'js>(call: &Call<'_, 'js>) -> Result<Own<'js>> {
  match call.this().as_object() {
    Some(worker) => thread(worker),
    None => Err(check::invalid_this(call.ctx(), "Worker")),
  }
}

/// What the first argument of `new Worker` is.
fn entry<'js>(ctx: &Ctx<'js>, file: &Value<'js>, options: &Object<'js>) -> Result<Entry> {
  let eval: Value<'js> = options.get("eval")?;
  if check::truthy(&eval)? {
    if !file.is_string() {
      let reason = "must be false when 'filename' is not a string";
      return Err(check::invalid_value(ctx, "TypeError", "options.eval", &eval, reason));
    }
    return Ok(Entry::Script(text_of(file)?));
  }
  let href = match file.as_object() {
    Some(url) => Some(url.get::<_, Value<'js>>("href")?).filter(Value::is_string),
    None => None,
  };
  if let Some(href) = href {
    let href = text_of(&href)?;
    let url = url::Url::parse(&href).ok();
    if let Some(url) = url.as_ref().filter(|url| url.scheme() == "data") {
      return Ok(Entry::Module(data(ctx, url)?));
    }
    let path = url.filter(|url| url.scheme() == "file");
    let path = path.and_then(|url| url.to_file_path().ok());
    return path.map(Entry::File).ok_or_else(|| {
      coded(
        ctx,
        "TypeError",
        "ERR_INVALID_URL_SCHEME",
        "The URL must be of scheme file",
      )
    });
  }
  if !file.is_string() {
    let expected = "of type string or an instance of URL";
    return Err(check::invalid_type(ctx, "filename", expected, file));
  }
  let name = text_of(file)?;
  let path = PathBuf::from(&name);
  if path.is_absolute() {
    return Ok(Entry::File(path));
  }
  if !["./", "../", ".\\", "..\\"].iter().any(|start| name.starts_with(start)) {
    let hint = if name.starts_with("file://") {
      " Wrap file:// URLs with `new URL`."
    } else if name.starts_with("data:text/javascript") {
      " Wrap data: URLs with `new URL`."
    } else {
      ""
    };
    let message = format!(
      "The worker script or module filename must be an absolute path or a relative path starting with './' or '../'.{hint} Received \"{name}\""
    );
    return Err(coded(ctx, "TypeError", "ERR_WORKER_PATH", &message));
  }
  Ok(Entry::File(
    PathBuf::from(crate::node::path::cwd(ctx).as_ref()).join(path),
  ))
}

/// The source in a `data:` URL.
fn data(ctx: &Ctx<'_>, url: &url::Url) -> Result<String> {
  let wrong = || coded(ctx, "TypeError", "ERR_INVALID_URL", "Invalid URL");
  let (head, body) = url.path().split_once(',').ok_or_else(wrong)?;
  let mut body: Vec<u8> = percent_encoding::percent_decode_str(body).collect();
  if head.ends_with(";base64") {
    body = crate::buffer::coding::from_base64(&body);
  }
  Ok(String::from_utf8_lossy(&body).into_owned())
}

fn texts<'js>(ctx: &Ctx<'js>, options: &Object<'js>, name: &str) -> Result<Option<Vec<String>>> {
  let list: Value<'js> = options.get(name)?;
  if !check::truthy(&list)? {
    return Ok(None);
  }
  let Some(list) = list.as_array() else {
    let name = format!("options.{name}");
    return Err(check::invalid_type(ctx, &name, "an instance of Array", &list));
  };
  let texts = list.iter::<Value<'js>>().map(|text| text_of(&text?));
  texts.collect::<Result<_>>().map(Some)
}

/// `options.env`, or a copy of this realm's own.
fn variables<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<(String, String)>> {
  let env: Value<'js> = options.get("env")?;
  let from = if env.is_undefined() || env.is_null() || env.is_symbol() {
    let process: Value<'js> = ctx.globals().get("process")?;
    match process.as_object() {
      Some(process) => process.get("env")?,
      None => return Ok(Vec::new()),
    }
  } else {
    env
  };
  let Some(from) = from.as_object() else {
    let expected = "of type object or one of undefined, null, or worker_threads.SHARE_ENV";
    return Err(check::invalid_type(ctx, "options.env", expected, &from));
  };
  let entries = from.props::<String, Value<'js>>().map(|entry| {
    let (name, value) = entry?;
    Ok((name, text_of(&value)?))
  });
  entries.collect()
}

fn make<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  call.needs_new("Worker")?;
  let worker = call.construct(&call.held(1), "Worker")?;
  let given = call.arg(1);
  let options = match given.as_object() {
    Some(options) => options.clone(),
    None => Object::new(ctx.clone())?,
  };
  let exec_argv = texts(ctx, &options, "execArgv")?;
  let argv = texts(ctx, &options, "argv")?.unwrap_or_default();
  let entry = entry(ctx, &call.arg(0), &options)?;
  let env = variables(ctx, &options)?;
  let name: Value<'js> = options.get("name")?;
  let name = if check::truthy(&name)? {
    check::string(ctx, &name, "options.name")?;
    text_of(&name)?.trim().to_owned()
  } else {
    "WorkerThread".to_owned()
  };
  let mut limits = Limits::default();
  if let Some(asked) = options.get::<_, Value<'js>>("resourceLimits")?.as_object() {
    for (name, limit) in LIMITS.into_iter().zip(&mut limits.0) {
      *limit = asked.get::<_, Value<'js>>(name)?.as_number();
    }
    limits.0[OLD] = limits.0[OLD].map(|limit| limit.max(2.0));
  }
  let flag = |name: &str| check::truthy(&options.get(name)?);
  let captures = [flag("stdout")?, flag("stderr")?];

  let given = Object::new(ctx.clone())?;
  given.set("transfer", options.get::<_, Value<'js>>("transferList")?)?;
  let given = messaging::given(ctx, given.as_value())?;
  let data = post::message(ctx, &options.get("workerData")?, &given)?;
  let shared: Function<'js> = ctx.globals().get::<_, Object<'js>>("Array")?.get("from")?;
  let shared: Value<'js> = shared.call((call.held(2),))?;
  let environment = post::message(ctx, &shared, &post::Given::default())?;

  let Some(threads) = ctx.userdata::<ThreadsUd>().map(|threads| Arc::clone(&threads.0)) else {
    return Err(unavailable(ctx, "Worker"));
  };
  let family = post::family(ctx);
  let (port, theirs) = End::pair(&family);
  let (tell, events) = unbounded_channel();
  let (feed, input) = if flag("stdin")? {
    let (feed, parts) = unbounded_channel();
    let input = Input {
      parts,
      part: Vec::new(),
      at: 0,
    };
    (Some(feed), Some(input))
  } else {
    (None, None)
  };
  let id = family.next_thread();
  let events_of = Events {
    tell,
    has_failed: Arc::default(),
  };
  let order = Order {
    entry,
    argv,
    env,
    exec_argv,
    memory: limits.bytes(OLD),
    stack: limits.bytes(STACK),
    captures,
    input,
    name: name.clone(),
    seed: Seed {
      id,
      name: name.clone(),
      limits,
      data,
      environment,
      port: theirs,
      family,
      events: events_of.clone(),
    },
    events: events_of,
  };
  let running = threads.start(order).map_err(|why| {
    coded(
      ctx,
      "Error",
      "ERR_WORKER_INIT_FAILED",
      &format!("Worker initialization failure: {why}"),
    )
  })?;

  let mut streams = vec![None, None, None];
  for (stream, is_captured) in streams.iter_mut().zip(captures) {
    if is_captured {
      *stream = Some(output(ctx)?);
    }
  }
  if let Some(feed) = feed {
    streams[2] = Some(typing(ctx, feed)?);
  }
  let port = Rc::new(port);
  let state = Rc::new(State::default());
  let own = Class::instance(
    ctx.clone(),
    Thread {
      running: Some(running),
      port: Some(Rc::clone(&port)),
      state: Rc::clone(&state),
      id,
      name,
      limits,
      streams,
    },
  )?;
  worker.prop(hidden(ctx, THREAD)?, Property::from(own.clone()))?;
  // Its messages wait until somebody listens to them, as those of a port do.
  let on: Function<'js> = worker.get("on")?;
  for (event, body) in [("newListener", LISTENED), ("removeListener", LEFT)] {
    let listener = native(ctx, "", 1, &[worker.clone().into_value()], body)?;
    on.call::<_, Value<'js>>((This(worker.clone()), event, listener))?;
  }
  state.refer(ctx, true);
  crate::background::spawn(ctx, watch(ctx.clone(), worker.clone(), own, events, port));
  tick(
    ctx,
    |ctx, args| {
      let process: Value<'_> = ctx.globals().get("process")?;
      match process.as_object() {
        Some(process) => emit(process, ("worker", args[0].to_value(ctx))),
        None => Ok(()),
      }
    },
    &[Ref::of(worker.as_value())],
  )?;
  call.answer(worker)
}

const LISTENED: Native = |call| {
  let name = call.arg(0);
  if name.is_string() && text_of(&name)? == "message" {
    thread(&call.held_as(0)?)?.borrow().state.listen(true);
  }
  call.undefined()
};

const LEFT: Native = |call| {
  let (worker, name): (Object<'_>, _) = (call.held_as(0)?, call.arg(0));
  if name.is_string() && text_of(&name)? == "message" {
    let count: f64 = invoke(&worker, "listenerCount", &[name])?.get()?;
    thread(&worker)?.borrow().state.listen(count > 0.0);
  }
  call.undefined()
};

/// A stream of what a worker writes.
fn output<'js>(ctx: &Ctx<'js>) -> Result<Object<'js>> {
  let options = Object::new(ctx.clone())?;
  options.set("read", native(ctx, "read", 0, &[], |call| call.undefined())?)?;
  let class: Constructor<'js> = crate::node::stream::stream_namespace(ctx)?.get("Readable")?;
  class.construct((options,))
}

/// A stream that a worker reads as its input.
fn typing<'js>(ctx: &Ctx<'js>, feed: UnboundedSender<Vec<u8>>) -> Result<Object<'js>> {
  let options = Object::new(ctx.clone())?;
  let feed = Rc::new(RefCell::new(Some(feed)));
  let end = Rc::clone(&feed);
  options.set(
    "write",
    Function::new(
      ctx.clone(),
      move |ctx: Ctx<'js>, chunk: Value<'js>, _: Value<'js>, done: Function<'js>| {
        let bytes = crate::node::bytes::buffer_source_bytes(&ctx, &chunk)?;
        if let Some(feed) = &*feed.borrow() {
          let _ = feed.send(bytes);
        }
        done.call::<_, ()>(())
      },
    )?,
  )?;
  options.set(
    "final",
    Function::new(ctx.clone(), move |done: Function<'js>| {
      end.borrow_mut().take();
      done.call::<_, ()>(())
    })?,
  )?;
  let class: Constructor<'js> = crate::node::stream::stream_namespace(ctx)?.get("Writable")?;
  class.construct((options,))
}

/// Tell the script of all that the worker does, until it is over.
async fn watch<'js>(
  ctx: Ctx<'js>,
  worker: Object<'js>,
  own: Own<'js>,
  mut events: UnboundedReceiver<Happened>,
  port: Rc<End>,
) {
  enum Next {
    Event(Option<Happened>),
    Message,
  }
  let state = Rc::clone(&own.borrow().state);
  let mut run = 0;
  loop {
    let next = {
      let mut changed = std::pin::pin!(state.changed());
      std::future::poll_fn(|cx| {
        if let Poll::Ready(event) = events.poll_recv(cx) {
          return Poll::Ready(Some(Next::Event(event)));
        }
        if state.listens() && !port.is_over() && port.poll(cx, true).is_ready() {
          return Poll::Ready(Some(Next::Message));
        }
        changed.as_mut().poll(cx).map(|()| None)
      })
      .await
    };
    let Some(next) = next else { continue };
    crate::background::turn(&ctx).await;
    let told = match next {
      Next::Message => match port.take() {
        Some(message) => tell_message(&ctx, &worker, message),
        None => Ok(()),
      },
      Next::Event(None | Some(Happened::Exited(_))) => {
        let code = match next {
          Next::Event(Some(Happened::Exited(code))) => code,
          _ => 1,
        };
        rest(&ctx, &worker, &state, &port);
        over(&own);
        if let Err(error) = left(&ctx, &worker, &own, code) {
          crate::uncaught::report_error(&ctx, &error);
        }
        crate::uncaught::drain(&ctx);
        return;
      },
      Next::Event(Some(event)) => {
        if !matches!(event, Happened::Output(..) | Happened::Online) {
          rest(&ctx, &worker, &state, &port);
        }
        tell(&ctx, &worker, &own, event)
      },
    };
    if let Err(error) = told {
      crate::uncaught::report_error(&ctx, &error);
    }
    crate::uncaught::drain(&ctx);
    run += 1;
    if run % 256 == 0 {
      tokio::task::yield_now().await;
    }
  }
}

/// Tell of the messages that came before something else.
fn rest<'js>(ctx: &Ctx<'js>, worker: &Object<'js>, state: &State, port: &End) {
  while state.listens()
    && let Some(message) = port.take()
  {
    if let Err(error) = tell_message(ctx, worker, message) {
      crate::uncaught::report_error(ctx, &error);
    }
    crate::uncaught::drain(ctx);
  }
}

fn tell_message<'js>(ctx: &Ctx<'js>, worker: &Object<'js>, message: Message) -> Result<()> {
  match message.open(ctx) {
    Ok((value, _)) => emit(worker, ("message", value)),
    Err(error) => emit(worker, ("messageerror", caught(ctx, error)?)),
  }
}

fn tell<'js>(ctx: &Ctx<'js>, worker: &Object<'js>, own: &Own<'js>, event: Happened) -> Result<()> {
  match event {
    Happened::Online => emit(worker, ("online",)),
    Happened::Output(which, bytes) => {
      let stream = own.borrow().streams[which].clone();
      match stream {
        Some(stream) => invoke(&stream, "push", &[Buffer(bytes).into_js(ctx)?]).map(drop),
        None => Ok(()),
      }
    },
    Happened::Threw(message) => emit(worker, ("error", unpacked(ctx, message)?)),
    Happened::Failed(failure) => {
      let known = ["TypeError", "RangeError", "SyntaxError", "ReferenceError"];
      let class = known
        .into_iter()
        .find(|known| *known == failure.name)
        .unwrap_or("Error");
      let class: Constructor<'js> = ctx.globals().get(class)?;
      let error: Object<'js> = class.construct((failure.message,))?;
      if let Some(code) = failure.code {
        error.set("code", code)?;
      }
      if let Some(stack) = failure.stack {
        error.prop("stack", Property::from(stack).writable().configurable())?;
      }
      emit(worker, ("error", error))
    },
    Happened::Exited(_) => Ok(()),
  }
}

/// It is not there any more.
fn over(own: &Own<'_>) {
  let state = {
    let mut own = own.borrow_mut();
    own.running = None;
    own.port = None;
    Rc::clone(&own.state)
  };
  state.finish();
}

fn left<'js>(ctx: &Ctx<'js>, worker: &Object<'js>, own: &Own<'js>, code: i32) -> Result<()> {
  let streams = own.borrow().streams.clone();
  for stream in streams.iter().take(2).flatten() {
    invoke(stream, "push", &[Value::new_null(ctx.clone())])?;
  }
  for event in ["message", "messageerror"] {
    invoke(worker, "removeAllListeners", &[event.into_js(ctx)?])?;
  }
  emit(worker, ("exit", code))?;
  invoke(worker, "removeAllListeners", &[]).map(drop)
}

const METHODS: &[(&str, i32, Native)] = &[
  ("postMessage", 2, |call| {
    let own = own(&call)?;
    if own.borrow().port.is_none() {
      return call.undefined();
    }
    let given = messaging::given(call.ctx(), &call.arg(1))?;
    let message = post::message(call.ctx(), &call.arg(0), &given)?;
    let port = own.borrow().port.clone();
    if let Some(port) = port {
      port.post(message);
    }
    call.undefined()
  }),
  ("terminate", 0, |call| {
    let (ctx, own) = (call.ctx(), own(&call)?);
    let (promise, done, _) = ctx.promise()?;
    let running = own.borrow().running.clone();
    let Some(running) = running else {
      done.call::<_, ()>(())?;
      return call.answer(promise);
    };
    own.borrow().state.refer(ctx, true);
    let worker: Object<'_> = call.this().get()?;
    crate::node::net::args::once(&worker, "exit", done)?;
    running.stop();
    call.answer(promise)
  }),
  ("ref", 0, |call| {
    own(&call)?.borrow().state.refer(call.ctx(), true);
    call.undefined()
  }),
  ("unref", 0, |call| {
    own(&call)?.borrow().state.refer(call.ctx(), false);
    call.undefined()
  }),
  ("getHeapSnapshot", 1, |call| {
    Err(unavailable(call.ctx(), "worker.getHeapSnapshot"))
  }),
];

/// One of the streams, or what stands for one that there is not.
fn stream<'js>(call: &Call<'_, 'js>, which: usize) -> Result<Value<'js>> {
  let own = own(call)?;
  if let Some(stream) = &own.borrow().streams[which] {
    return call.answer(stream.clone());
  }
  if which == 2 {
    return Ok(Value::new_null(call.ctx().clone()));
  }
  // What it writes is written already, by the worker itself.
  let stream = output(call.ctx())?;
  if own.borrow().running.is_none() {
    invoke(&stream, "push", &[Value::new_null(call.ctx().clone())])?;
  }
  own.borrow_mut().streams[which] = Some(stream.clone());
  call.answer(stream)
}

/// The class, over the `Map` of what `setEnvironmentData` was told.
pub(super) fn define<'js>(ctx: &Ctx<'js>, environment: &Object<'js>) -> Result<Function<'js>> {
  let events = crate::node::events::namespace(ctx)?;
  let emitter: Object<'js> = events.get("EventEmitter")?;
  let base: Object<'js> = emitter.get(PredefinedAtom::Prototype)?;
  let prototype = Object::new_proto(ctx.clone(), Some(&base))?;
  methods(&prototype, false, METHODS)?;
  let symbols: Object<'js> = ctx.globals().get("Symbol")?;
  let dispose: Value<'js> = symbols.get("asyncDispose")?;
  if dispose.is_symbol() {
    let terminate: Value<'js> = prototype.get("terminate")?;
    let dispose = rquickjs::Atom::from_value(ctx.clone(), &dispose)?;
    prototype.prop(dispose, Property::from(terminate).writable().configurable())?;
  }
  getter(&prototype, false, "threadId", |call| {
    let own = own(&call)?;
    let own = own.borrow();
    let id = own.running.as_ref().map_or(-1.0, |_| f64::from(own.id));
    call.answer(id)
  })?;
  getter(&prototype, false, "threadName", |call| {
    let own = own(&call)?;
    let own = own.borrow();
    match own.running {
      Some(_) => call.answer(own.name.as_str()),
      None => Ok(Value::new_null(call.ctx().clone())),
    }
  })?;
  getter(&prototype, false, "resourceLimits", |call| {
    let own = own(&call)?;
    let limits = own.borrow().running.as_ref().map(|_| own.borrow().limits);
    match limits {
      Some(limits) => call.answer(limits.value(call.ctx())?),
      None => call.answer(Object::new(call.ctx().clone())?),
    }
  })?;
  getter(&prototype, false, "stdout", |call| stream(&call, 0))?;
  getter(&prototype, false, "stderr", |call| stream(&call, 1))?;
  getter(&prototype, false, "stdin", |call| stream(&call, 2))?;
  let held = [emitter.clone().into_value(), environment.clone().into_value()];
  let worker = class(ctx, "Worker", 1, &prototype, &held, make)?;
  worker.set_prototype(Some(&emitter))?;
  Ok(worker)
}

/// What a worker reads, for the realm it is the input of.
#[derive(Clone)]
pub struct OwnInput(Arc<Mutex<Option<Input>>>);

impl OwnInput {
  #[must_use]
  pub fn new(input: Input) -> Self {
    Self(Arc::new(Mutex::new(Some(input))))
  }

  pub(crate) fn take(&self) -> Option<Input> {
    self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
  }
}
