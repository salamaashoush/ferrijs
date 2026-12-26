//! Messages from one realm to another, and the ends of a channel they go over.
//!
//! A message holds no value of either realm: it is bytes, and beside them what bytes
//! cannot be, each of which a thread may give to another.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Waker};

use rquickjs::{ArrayBuffer, Class, Ctx, Error, JsLifetime, Object, Result, Value};
use rustc_hash::FxHashMap;

use super::shared::Memory;
use super::wire::{self, ReadHost, Unread, WriteHost, Written};
use super::{clone, messaging};
use crate::buffer::{Blob, File};
use crate::exceptions::DOMException;
use crate::node::worker_threads::{Mark, Marked};
use crate::utils::loose::{self, LARGE, Loose};
use crate::utils::raw::Ref;
use crate::utils::weight;

/// An object of this runtime's, by what it takes to make another.
#[derive(Clone)]
enum Thing {
  Blob(Arc<[u8]>, String),
  File(Arc<[u8]>, String, String, i64),
  Exception(String, String),
  #[cfg(feature = "crypto")]
  Key(crate::node::crypto::AnyKey),
}

/// What waits to be read counts, for as long as it does.
struct Queued(Arc<AtomicUsize>, usize);

impl Drop for Queued {
  fn drop(&mut self) {
    self.0.fetch_sub(self.1, Ordering::Relaxed);
  }
}

#[derive(Default)]
pub(crate) struct Message {
  bytes: Vec<u8>,
  /// Buffers that were given away, or are large, and how far each may grow.
  buffers: Vec<(Loose, Option<usize>)>,
  shared: Vec<Memory>,
  things: Vec<Thing>,
  ports: Vec<End>,
  /// Whether any object is in it twice.
  repeats: bool,
  size: usize,
  queued: Option<Queued>,
}

impl Message {
  /// Another for one more to hear, of a message that nothing was given away with.
  fn copy(&mut self) -> Self {
    let queued = self.queued.as_ref().map(|queued| {
      queued.0.fetch_add(queued.1, Ordering::Relaxed);
      Queued(Arc::clone(&queued.0), queued.1)
    });
    Self {
      bytes: self.bytes.clone(),
      buffers: self
        .buffers
        .iter_mut()
        .map(|(bytes, limit)| (Loose::Copied(bytes.as_mut().to_vec()), *limit))
        .collect(),
      shared: self.shared.clone(),
      things: self.things.clone(),
      ports: Vec::new(),
      repeats: self.repeats,
      size: self.size,
      queued,
    }
  }
}

impl Thing {
  fn weight(&self) -> usize {
    match self {
      Self::Blob(bytes, _) | Self::File(bytes, ..) => bytes.len(),
      _ => 0,
    }
  }
}

/// What came and was not read yet.
#[derive(Default)]
struct Inbox {
  queue: VecDeque<Message>,
  /// Nothing more will come.
  is_over: bool,
  waker: Option<Waker>,
}

type Shared = Arc<Mutex<Inbox>>;

fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
  shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Change an inbox, and wake whoever reads it once the lock is let go of.
fn tell(inbox: &Shared, change: impl FnOnce(&mut Inbox)) {
  let waker = {
    let mut inbox = lock(inbox);
    change(&mut inbox);
    inbox.waker.take()
  };
  if let Some(waker) = waker {
    waker.wake();
  }
}

/// Whom an end posts to.
enum To {
  /// The other end of a channel.
  One(Shared),
  /// Everybody else in a room, by the number of this one.
  Room(Arc<Room>, u64),
}

/// The ends of every `BroadcastChannel` of one name.
struct Room {
  members: Mutex<Vec<(u64, Shared)>>,
}

/// One end of a channel, which any thread may have.
pub(crate) struct End {
  own: Shared,
  to: To,
  /// What came and was taken from `own` at once, before more is asked for there.
  ready: RefCell<VecDeque<Message>>,
}

impl End {
  pub fn pair(family: &Family) -> (Self, Self) {
    let (one, other) = (Shared::default(), Shared::default());
    family.know(&one);
    family.know(&other);
    let end = |own: &Shared, to: &Shared| Self {
      own: Arc::clone(own),
      to: To::One(Arc::clone(to)),
      ready: RefCell::default(),
    };
    (end(&one, &other), end(&other, &one))
  }

  /// Whether `other` is the other end of the same channel.
  fn is_peer(&self, other: &Self) -> bool {
    matches!(&self.to, To::One(to) if Arc::ptr_eq(to, &other.own))
  }

  pub fn post(&self, mut message: Message) {
    match &self.to {
      To::One(to) => {
        // One posted to itself would keep itself for ever.
        if message.ports.iter().any(|port| self.is_peer(port)) {
          return;
        }
        // What nobody will read goes once the lock is let go of.
        let mut message = Some(message);
        tell(to, |inbox| {
          if !inbox.is_over {
            inbox.queue.extend(message.take());
          }
        });
      },
      To::Room(room, own) => {
        let members: Vec<Shared> = lock(&room.members)
          .iter()
          .filter(|(number, _)| number != own)
          .map(|(_, inbox)| Arc::clone(inbox))
          .collect();
        for member in members {
          let copy = message.copy();
          tell(&member, |inbox| inbox.queue.push_back(copy));
        }
      },
    }
  }

  pub fn take(&self) -> Option<Message> {
    let mut ready = self.ready.borrow_mut();
    if ready.is_empty() {
      std::mem::swap(&mut *ready, &mut lock(&self.own).queue);
    }
    ready.pop_front()
  }

  /// Whether nothing is there and nothing more will come.
  pub fn is_over(&self) -> bool {
    if !self.ready.borrow().is_empty() {
      return false;
    }
    let own = lock(&self.own);
    own.is_over && own.queue.is_empty()
  }

  /// Wait for a message, when `reads`, or for the end.
  pub fn poll(&self, cx: &mut Context<'_>, reads: bool) -> Poll<()> {
    if !self.ready.borrow().is_empty() {
      if reads {
        return Poll::Ready(());
      }
      // The end is not to be told of before what came first.
      lock(&self.own).waker = Some(cx.waker().clone());
      return Poll::Pending;
    }
    let mut own = lock(&self.own);
    if (reads && !own.queue.is_empty()) || (own.is_over && own.queue.is_empty()) {
      return Poll::Ready(());
    }
    own.waker = Some(cx.waker().clone());
    Poll::Pending
  }
}

impl Drop for End {
  fn drop(&mut self) {
    match &self.to {
      To::One(to) => tell(to, |inbox| inbox.is_over = true),
      To::Room(room, own) => lock(&room.members).retain(|(number, _)| number != own),
    }
    let queue = {
      let mut own = lock(&self.own);
      own.is_over = true;
      std::mem::take(&mut own.queue)
    };
    empty(self.ready.take());
    empty(queue);
  }
}

/// Let go of messages. A port in one has messages of its own with ports in them, and how
/// deep that goes is up to a script, so they are taken out here and not each by the last.
fn empty(queue: VecDeque<Message>) {
  let mut left = vec![queue];
  while let Some(queue) = left.pop() {
    for message in &queue {
      for port in &message.ports {
        let waiting = std::mem::take(&mut lock(&port.own).queue);
        left.extend(
          [port.ready.take(), waiting]
            .into_iter()
            .filter(|inside| !inside.is_empty()),
        );
      }
    }
  }
}

/// Realms that may hear of each other: one, and the workers it started, and theirs.
#[derive(Default)]
pub(crate) struct Family {
  rooms: Mutex<FxHashMap<String, Weak<Room>>>,
  /// Every inbox there is, so that ports which wait in each other go in the end.
  inboxes: Mutex<Vec<Weak<Mutex<Inbox>>>>,
  queued: Arc<AtomicUsize>,
  next: AtomicU64,
  threads: AtomicU32,
}

impl Drop for Family {
  fn drop(&mut self) {
    let inboxes = std::mem::take(&mut *lock(&self.inboxes));
    for inbox in inboxes.iter().filter_map(Weak::upgrade) {
      let queue = std::mem::take(&mut lock(&inbox).queue);
      empty(queue);
    }
  }
}

impl Family {
  fn know(&self, inbox: &Shared) {
    let mut inboxes = lock(&self.inboxes);
    if inboxes.len() == inboxes.capacity() {
      inboxes.retain(|inbox| inbox.strong_count() > 0);
    }
    inboxes.push(Arc::downgrade(inbox));
  }

  /// The number of one more worker, of which the first is 1.
  pub fn next_thread(&self) -> u32 {
    self.threads.fetch_add(1, Ordering::Relaxed) + 1
  }

  /// An end in the room of this name.
  pub fn join(&self, name: &str) -> End {
    let number = self.next.fetch_add(1, Ordering::Relaxed);
    let room = {
      let mut rooms = lock(&self.rooms);
      rooms.retain(|_, room| room.strong_count() > 0);
      let known = rooms.get(name).and_then(Weak::upgrade);
      known.unwrap_or_else(|| {
        let room = Arc::new(Room {
          members: Mutex::default(),
        });
        rooms.insert(name.to_owned(), Arc::downgrade(&room));
        room
      })
    };
    let own = Shared::default();
    self.know(&own);
    lock(&room.members).push((number, Arc::clone(&own)));
    End {
      own,
      to: To::Room(room, number),
      ready: RefCell::default(),
    }
  }
}

struct FamilyUd(Arc<Family>);

// SAFETY: holds no value of a script's.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for FamilyUd {
  type Changed<'to> = FamilyUd;
}

/// The realm's own family, which it has with it when it was started by another.
pub(crate) fn family(ctx: &Ctx<'_>) -> Arc<Family> {
  if let Some(family) = ctx.userdata::<FamilyUd>() {
    return Arc::clone(&family.0);
  }
  let family = Arc::new(Family::default());
  adopt(ctx, Arc::clone(&family));
  family
}

pub(crate) fn adopt(ctx: &Ctx<'_>, family: Arc<Family>) {
  crate::utils::userdata::keep(ctx, FamilyUd(family));
}

/// What is given away with a message.
#[derive(Default)]
pub(crate) struct Given<'js> {
  pub buffers: Vec<Object<'js>>,
  pub ports: Vec<Object<'js>>,
}

const PORT: u64 = 0;
const THING: u64 = 1;
const PLAIN: u64 = 2;

struct Outgoing<'a, 'js> {
  message: Message,
  given: &'a Given<'js>,
  uncloneable: Option<Marked<'js>>,
  /// What was made to be sent in place of something else.
  kept: Vec<Value<'js>>,
}

fn thing_of<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<Thing>> {
  if let Ok(file) = Class::<File<'js>>::from_value(value) {
    let file = file.borrow();
    let blob = file.get_blob();
    return Ok(Some(Thing::File(
      blob.as_bytes().into(),
      blob.mime_type(),
      file.name(),
      file.last_modified(),
    )));
  }
  if let Ok(blob) = Class::<Blob<'js>>::from_value(value) {
    let blob = blob.borrow();
    return Ok(Some(Thing::Blob(blob.as_bytes().into(), blob.mime_type())));
  }
  if let Ok(error) = Class::<DOMException>::from_value(value) {
    let error = error.borrow();
    return Ok(Some(Thing::Exception(
      error.message().to_owned(),
      error.name().to_owned(),
    )));
  }
  #[cfg(feature = "crypto")]
  if let Some(key) = crate::node::crypto::any_key(value) {
    return Ok(Some(Thing::Key(key)));
  }
  let _ = ctx;
  Ok(None)
}

impl Thing {
  fn value<'js>(self, ctx: &Ctx<'js>) -> Result<Value<'js>> {
    match self {
      Self::Blob(bytes, kind) => {
        weight::check_room(ctx, bytes.len())?;
        let blob = Blob::from_bytes(ctx, bytes.to_vec(), Some(kind))?;
        Ok(Class::instance(ctx.clone(), blob)?.into_value())
      },
      Self::File(bytes, kind, name, modified) => {
        weight::check_room(ctx, bytes.len())?;
        crate::lazy::ensure(ctx, "File")?;
        let mut file = File::from_bytes(ctx, bytes.to_vec(), name, Some(kind))?;
        file.set_last_modified(modified);
        Ok(Class::instance(ctx.clone(), file)?.into_value())
      },
      Self::Exception(message, name) => {
        let class: rquickjs::function::Constructor<'js> = ctx.globals().get("DOMException")?;
        class.construct((message, name))
      },
      #[cfg(feature = "crypto")]
      Self::Key(key) => key.value(ctx),
    }
  }
}

impl<'js> WriteHost<'js> for Outgoing<'_, 'js> {
  fn is_host(&mut self, value: &Value<'js>) -> Result<bool> {
    match &self.uncloneable {
      Some(marked) if marked.has(value)? => Err(clone::unsupported(value.ctx(), "clone")),
      _ => Ok(false),
    }
  }

  fn write(&mut self, ctx: &Ctx<'js>, to: &mut Written, value: &Value<'js>) -> Result<()> {
    self.is_host(value)?;
    if messaging::is_port(value)? {
      let at = self.given.ports.iter().position(|port| port.as_value() == value);
      let Some(at) = at else {
        let message = "Object that needs transfer was found in message but not listed in transferList";
        return Err(clone::data_clone(ctx, message.to_owned()));
      };
      to.number(ctx, PORT)?;
      return to.number(ctx, at as u64);
    }
    if let Some(thing) = thing_of(ctx, value)? {
      to.number(ctx, THING)?;
      to.number(ctx, self.message.things.len() as u64)?;
      self.message.size += thing.weight();
      self.message.things.push(thing);
      return Ok(());
    }
    if !crate::node::environment::is_one(value) {
      let message = format!("{} could not be cloned.", wire::shown(ctx, value));
      return Err(self.refuse(ctx, message));
    }
    to.number(ctx, PLAIN)?;
    let (from, copy) = (value.get::<Object<'js>>()?, Object::new(ctx.clone())?);
    for entry in from.props::<Value<'js>, Value<'js>>() {
      let (name, value) = entry?;
      copy.set(name, value)?;
    }
    let mut kept = Vec::new();
    let written = wire::write(ctx, to, copy.as_value(), self, &mut kept);
    self.kept.extend(kept.into_iter().map(|object| object.into_value(ctx)));
    written
  }

  fn shared(&mut self, ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Option<u32>> {
    self.message.shared.push(Memory::of(ctx, value)?);
    Ok(u32::try_from(self.message.shared.len() - 1).ok())
  }

  /// A large one is copied once this way, straight into the memory that the other side
  /// has it in.
  fn beside(&mut self, ctx: &Ctx<'js>, value: &Value<'js>, length: usize) -> Result<Option<u32>> {
    if length < LARGE {
      return Ok(None);
    }
    let number = self.given.buffers.len() + self.message.buffers.len();
    self.message.size += length;
    self.message.buffers.push((copied(ctx, value.get()?)?, None));
    Ok(u32::try_from(number).ok())
  }

  fn refuse(&mut self, ctx: &Ctx<'js>, message: String) -> Error {
    clone::data_clone(ctx, message)
  }
}

fn copied<'js>(ctx: &Ctx<'js>, buffer: Object<'js>) -> Result<Loose> {
  let buffer = ArrayBuffer::from_object(buffer).ok_or(Error::Unknown)?;
  weight::check_room(ctx, buffer.len())?;
  // SAFETY: the memory of a live buffer, which nothing touches before it is copied.
  #[allow(unsafe_code)]
  let bytes = unsafe { buffer.as_bytes() }.unwrap_or_default();
  Ok(Loose::Copied(bytes.to_vec()))
}

/// Make a message of `value`. What is `given` with it is gone from here afterwards.
pub(crate) fn message<'js>(ctx: &Ctx<'js>, value: &Value<'js>, given: &Given<'js>) -> Result<Message> {
  let mut to = Written::near();
  for (number, buffer) in (0..).zip(&given.buffers) {
    to.transfers
      .insert(Ref::of(buffer.as_value()).address() as usize, number);
  }
  let mut host = Outgoing {
    message: Message::default(),
    given,
    uncloneable: Marked::of(ctx, Mark::Uncloneable),
    kept: Vec::new(),
  };
  if host.uncloneable.is_some() {
    wire::write(ctx, &mut to, value, &mut host, &mut Vec::new())?;
  } else {
    wire::write_near(ctx, &mut to, value, &mut host)?;
  }
  let mut message = host.message;
  message.repeats = to.has_repeats;
  message.bytes = to.bytes;
  let given_size: usize = given
    .buffers
    .iter()
    .map(|buffer| buffer.get::<_, usize>("byteLength"))
    .sum::<Result<_>>()?;
  let size = size_of::<Message>() + message.bytes.len() + message.size + given_size;
  let queued = &family(ctx).queued;
  let before = queued.fetch_add(size, Ordering::Relaxed);
  message.queued = Some(Queued(Arc::clone(queued), size));
  weight::check_queued(ctx, before.saturating_add(size))?;
  // Those that were given go by the first numbers. What cannot be moved is copied before
  // any is, since there may be no room for it.
  let beside = std::mem::take(&mut message.buffers);
  let mut copies = Vec::with_capacity(given.buffers.len());
  for buffer in &given.buffers {
    let limit = if buffer.get("resizable")? {
      Some(buffer.get("maxByteLength")?)
    } else {
      None
    };
    let copy = if loose::can_move(ctx, buffer)? {
      None
    } else {
      Some(copied(ctx, buffer.clone())?)
    };
    copies.push((copy, limit));
  }
  for (buffer, (copy, limit)) in given.buffers.iter().zip(copies) {
    let bytes = match copy {
      Some(copy) => {
        messaging::give_up(buffer)?;
        copy
      },
      None => loose::take(ctx, buffer)?.ok_or(Error::Unknown)?,
    };
    message.buffers.push((bytes, limit));
  }
  message.buffers.extend(beside);
  for port in &given.ports {
    message.ports.extend(messaging::detach(port)?);
  }
  Ok(message)
}

struct Incoming<'js> {
  buffers: Vec<Option<(Loose, Option<usize>)>>,
  shared: Vec<Memory>,
  things: Vec<Option<Thing>>,
  ports: Vec<Object<'js>>,
  objects: Value<'js>,
}

impl<'js> ReadHost<'js> for Incoming<'js> {
  fn read(&mut self, ctx: &Ctx<'js>, from: &mut Unread) -> Result<Value<'js>> {
    let what = from.number().ok_or(Error::Unknown)?;
    if what == PLAIN {
      let objects = self.objects.clone();
      return wire::read(ctx, from, &objects, self);
    }
    let at = from.small().ok_or(Error::Unknown)? as usize;
    if what == PORT {
      let port = self.ports.get(at).ok_or(Error::Unknown)?;
      return Ok(port.clone().into_value());
    }
    let thing = self.things.get_mut(at).and_then(Option::take);
    thing.ok_or(Error::Unknown)?.value(ctx)
  }

  fn shared(&mut self, ctx: &Ctx<'js>, number: u32) -> Result<Option<Value<'js>>> {
    let memory = self.shared.get(number as usize);
    memory.map(|memory| memory.value(ctx)).transpose()
  }

  fn transferred(&mut self, ctx: &Ctx<'js>, number: u32) -> Result<Option<Value<'js>>> {
    let buffer = self.buffers.get_mut(number as usize).and_then(Option::take);
    let Some((mut bytes, limit)) = buffer else {
      return Ok(None);
    };
    if let Some(limit) = limit {
      return wire::growing(ctx, bytes.as_mut(), limit).map(Some);
    }
    Ok(Some(weight::buffer(ctx, bytes)?.into_value()))
  }
}

impl Message {
  /// The value in this realm, and the ports that came with it.
  pub fn open<'js>(self, ctx: &Ctx<'js>) -> Result<(Value<'js>, Vec<Object<'js>>)> {
    let ports = self.ports.into_iter().map(|end| messaging::port_over(ctx, end));
    let objects = if self.repeats {
      rquickjs::Array::new(ctx.clone())?.into_value()
    } else {
      super::common::nothing(ctx)
    };
    let mut host = Incoming {
      buffers: self.buffers.into_iter().map(Some).collect(),
      shared: self.shared,
      things: self.things.into_iter().map(Some).collect(),
      ports: ports.collect::<Result<_>>()?,
      objects: objects.clone(),
    };
    let mut from = Unread::near(self.bytes, self.repeats);
    let value = wire::read(ctx, &mut from, &objects, &mut host)?;
    Ok((value, host.ports))
  }
}
