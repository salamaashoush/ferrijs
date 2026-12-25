//! What a child has for its descriptors.

use rquickjs::{Array, Class, Ctx, Object, Result, Value};

use crate::node::net::Handle;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::raw::Ref;

/// A descriptor to give away.
#[cfg(unix)]
pub(crate) type Descriptor = std::os::fd::OwnedFd;
#[cfg(not(unix))]
pub(crate) type Descriptor = std::process::Stdio;

/// What a child is started with for it.
#[cfg(unix)]
pub(super) fn given(descriptor: Descriptor) -> std::process::Stdio {
  descriptor.into()
}

#[cfg(not(unix))]
pub(super) fn given(descriptor: Descriptor) -> std::process::Stdio {
  descriptor
}

pub(super) enum Slot<'js> {
  Pipe,
  /// The channel messages go over.
  Channel,
  Ignore,
  /// This process's own of that number.
  Inherit(i32),
  /// A copy of a file or a socket of the script's, and that socket.
  Other(Descriptor, Option<Object<'js>>),
  /// What a program that is waited for is to read.
  Input(Vec<u8>),
}

fn words<'js>(ctx: &Ctx<'js>, value: &Value<'js>) -> Result<Vec<Value<'js>>> {
  if let Some(list) = value.as_array() {
    return list.iter().collect();
  }
  let word = if value.is_string() {
    text_of(value)?
  } else {
    String::new()
  };
  match word.as_str() {
    "ignore" | "pipe" | "overlapped" => Ok(vec![value.clone(); 3]),
    "inherit" => Ok((0..3).map(|fd| Value::new_int(ctx.clone(), fd)).collect()),
    _ => Err(check::invalid_value(ctx, "TypeError", "stdio", value, "is invalid")),
  }
}

/// A list where `fork` finds none, with its channel at the end.
pub(super) fn with_channel<'js>(ctx: &Ctx<'js>, value: &Value<'js>, silent: bool) -> Result<Array<'js>> {
  let list = Array::new(ctx.clone())?;
  if let Some(given) = value.as_array() {
    let mut has = false;
    for (at, item) in given.iter::<Value<'js>>().enumerate() {
      let item = item?;
      has |= item.is_string() && text_of(&item)? == "ipc";
      list.set(at, item)?;
    }
    if !has {
      let message = "Forked processes must have an IPC channel, missing value 'ipc' in options.stdio";
      return Err(coded(ctx, "Error", "ERR_CHILD_PROCESS_IPC_REQUIRED", message));
    }
    return Ok(list);
  }
  let word = if value.is_string() {
    value.clone()
  } else {
    let word = if silent { "pipe" } else { "inherit" };
    rquickjs::String::from_str(ctx.clone(), word)?.into_value()
  };
  for (at, item) in words(ctx, &word)?.into_iter().enumerate() {
    list.set(at, item)?;
  }
  list.set(3, "ipc")?;
  Ok(list)
}

/// A descriptor by its number: one of the three every process has, or a file of
/// this realm's. The host's own others are nobody's to give away.
fn numbered<'js>(ctx: &Ctx<'js>, fd: i32) -> Result<Slot<'js>> {
  if (0..3).contains(&fd) {
    return Ok(Slot::Inherit(fd));
  }
  let copied = crate::fs::file_of(ctx, fd).and_then(|file| file.try_clone().ok());
  let Some(file) = copied else {
    let error = std::io::Error::from_raw_os_error(libc::EBADF);
    return Err(crate::node::system_error::throw_call(ctx, &error, "spawn"));
  };
  Ok(Slot::Other(file.into(), None))
}

fn socket<'js>(ctx: &Ctx<'js>, stream: &Object<'js>) -> Result<Option<Slot<'js>>> {
  for name in ["_handle", "handle"] {
    let handle: Value<'js> = stream.get(name)?;
    if let Ok(handle) = Class::<Handle<'js>>::from_value(&handle) {
      return match handle.borrow().share() {
        Ok(shared) => Ok(Some(Slot::Other(shared, Some(stream.clone())))),
        Err(error) => Err(crate::node::system_error::throw_call(ctx, &error, "spawn")),
      };
    }
  }
  Ok(None)
}

/// Read `stdio`. A program that is waited for has no channel, and may be given
/// what it is to read.
pub(super) fn read<'js>(ctx: &Ctx<'js>, value: &Value<'js>, sync: bool) -> Result<Vec<Slot<'js>>> {
  let mut slots: Vec<Slot<'js>> = Vec::new();
  let mut list = if check::truthy(value)? {
    words(ctx, value)?
  } else {
    Vec::new()
  };
  while list.len() < 3 {
    list.push(Value::new_undefined(ctx.clone()));
  }
  let mut channels = 0;
  for (at, item) in list.into_iter().enumerate() {
    if item.is_undefined() || item.is_null() {
      slots.push(if at < 3 { Slot::Pipe } else { Slot::Ignore });
      continue;
    }
    if let Some(fd) = item.as_number() {
      #[allow(clippy::cast_possible_truncation)] // It saturates.
      slots.push(if fd < 0.0 {
        Slot::Pipe
      } else {
        numbered(ctx, fd as i32)?
      });
      continue;
    }
    let word = if item.is_string() {
      text_of(&item)?
    } else {
      String::new()
    };
    match word.as_str() {
      "ignore" => slots.push(Slot::Ignore),
      "pipe" | "overlapped" => slots.push(Slot::Pipe),
      "inherit" => slots.push(match i32::try_from(at) {
        Ok(fd) if fd < 3 => Slot::Inherit(fd),
        _ => Slot::Ignore,
      }),
      "ipc" => {
        channels += 1;
        if sync {
          let message = "IPC cannot be used with synchronous forks";
          return Err(coded(ctx, "Error", "ERR_IPC_SYNC_FORK", message));
        }
        if channels > 1 {
          let message = "Child process can have only one IPC pipe";
          return Err(coded(ctx, "Error", "ERR_IPC_ONE_PIPE", message));
        }
        slots.push(Slot::Channel);
      },
      _ => {
        if let Some(bytes) = Ref::of(&item).bytes()
          && sync
        {
          slots.push(Slot::Input(bytes.to_vec()));
          continue;
        }
        let Some(object) = item.as_object() else {
          if sync && item.is_string() {
            slots.push(Slot::Input(word.into_bytes()));
            continue;
          }
          return Err(check::invalid_value(ctx, "TypeError", "stdio", &item, "is invalid"));
        };
        let fd: Value<'js> = object.get("fd")?;
        if let Some(slot) = socket(ctx, object)? {
          slots.push(slot);
        } else if let Some(fd) = crate::node::check::int(&fd) {
          slots.push(numbered(ctx, fd)?);
        } else {
          return Err(check::invalid_value(ctx, "TypeError", "stdio", &item, "is invalid"));
        }
      },
    }
  }
  Ok(slots)
}

/// One of this process's own.
#[cfg(unix)]
pub(super) fn own(fd: i32) -> std::io::Result<Descriptor> {
  use std::os::fd::BorrowedFd;

  // SAFETY: one of the three a process starts with, which is borrowed for as
  // long as copying it takes.
  #[allow(unsafe_code)]
  let own = unsafe { BorrowedFd::borrow_raw(fd) };
  own.try_clone_to_owned()
}
#[cfg(not(unix))]
#[allow(clippy::unnecessary_wraps)] // As elsewhere, where it may fail.
pub(super) fn own(_fd: i32) -> std::io::Result<Descriptor> {
  Ok(Descriptor::inherit())
}
