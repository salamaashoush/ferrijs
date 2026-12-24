//! `Stream` itself: an emitter that can `pipe`, as streams were at first.

use rquickjs::{Ctx, Function, Object, Result};

use super::{K, with};
use crate::utils::native::{Native, class, methods};
use crate::utils::raw::{Name, Own, Ref};

/// Listen before those that listen already.
pub(super) fn prepend<'js>(k: K<'_, 'js>, stream: Ref<'_, '_>, name: &Name<'js>, listener: Ref<'_, '_>) -> Result<()> {
  let stream = k.here(stream);
  if stream.get(k.s.n.prepend_listener.id())?.by_ref().is_function() {
    stream.invoke(k.s.n.prepend_listener.id(), &[Ref::of(name.value()), listener])?;
    return Ok(());
  }
  let events = stream.get(k.s.n.events.id())?;
  let known = if events.by_ref().is_object() {
    events.by_ref().get(name.id())?
  } else {
    k.engine().undefined()
  };
  if !known.by_ref().is_true() {
    return k.on(stream, name, listener);
  }
  let mut all = vec![listener.to_own()];
  if known.by_ref().is_array() {
    for at in 0..known.by_ref().len()? {
      all.push(known.by_ref().at(at)?);
    }
  } else {
    all.push(known);
  }
  let all: Vec<_> = all.iter().map(Own::by_ref).collect();
  events.by_ref().set(name.id(), k.engine().list(&all)?)
}

const SOURCE: usize = 0;
const DEST: usize = 1;
const LISTENERS: usize = 2;
const ENDED: u32 = 1;

/// The two streams a listener of a pipe is between.
macro_rules! between {
  ($call:ident, $k:ident, |$record:ident, $source:ident, $dest:ident| $body:expr) => {{
    with!($call, $k, {
      let $record = $k.recorded(&$call)?;
      let (source, dest) = (
        $record.slot(SOURCE).get($k.engine()),
        $record.slot(DEST).get($k.engine()),
      );
      let ($source, $dest) = (source.by_ref(), dest.by_ref());
      let _ = ($source, $dest);
      $body
    });
    $call.undefined()
  }};
}

const PIPE: Native = |call| {
  with!(call, k, {
    let (source, dest) = (k.here(call.this_ref()), k.here(call.arg_ref(0)));
    let n = &k.s.n;
    let record = k.record(3)?;
    record.slot(SOURCE).put(source.to_own());
    record.slot(DEST).put(dest.to_own());
    let data = k.over(&record, 1, |call| {
      between!(call, k, |record, source, dest| {
        if dest.get(k.s.n.writable.id())?.by_ref().is_true() {
          let more = dest.invoke(k.s.n.write.id(), &[call.arg_ref(0)])?;
          let waits = more.by_ref().is_bool() && !more.by_ref().is_true();
          if waits && source.get(k.s.n.pause.id())?.by_ref().is_function() {
            source.invoke(k.s.n.pause.id(), &[])?;
          }
        }
      })
    })?;
    let drain = k.over(&record, 0, |call| {
      between!(call, k, |record, source, dest| {
        if source.get(k.s.n.readable.id())?.by_ref().is_true() && source.get(k.s.n.resume.id())?.by_ref().is_function()
        {
          source.invoke(k.s.n.resume.id(), &[])?;
        }
      })
    })?;
    let end = k.over(&record, 0, |call| {
      between!(call, k, |record, source, dest| {
        if !record.mark_once(ENDED) {
          dest.invoke(k.s.n.end.id(), &[])?;
        }
      })
    })?;
    let close = k.over(&record, 0, |call| {
      between!(call, k, |record, source, dest| {
        if !record.mark_once(ENDED) && dest.get(k.s.n.destroy.id())?.by_ref().is_function() {
          dest.invoke(k.s.n.destroy.id(), &[])?;
        }
      })
    })?;
    let error = k.over(&record, 1, |call| {
      between!(call, k, |record, source, dest| {
        clean(k, source, dest, record.slot(LISTENERS).get(k.engine()).by_ref())?;
        let this = k.here(call.this_ref());
        if k.listener_count(this, &k.s.n.error)? == 0 {
          k.emit(this, &k.s.n.error, &[call.arg_ref(0)])?;
        }
      })
    })?;
    let done = k.over(&record, 0, |call| {
      between!(call, k, |record, source, dest| {
        clean(k, source, dest, record.slot(LISTENERS).get(k.engine()).by_ref())?;
      })
    })?;
    let all = [&data, &drain, &end, &close, &error, &done];
    let all = k.engine().list(&all.map(Own::by_ref))?;
    record.slot(LISTENERS).put(all);

    k.on(source, &n.data, data.by_ref())?;
    k.on(dest, &n.drain, drain.by_ref())?;
    // What a process prints to is not ended by what is piped into it.
    let ends = match call.arg(1).as_object() {
      Some(options) => options.get::<_, rquickjs::Value<'_>>(n.end.atom())?.as_bool() != Some(false),
      None => true,
    };
    if ends && !dest.get(n.is_stdio.id())?.by_ref().is_true() {
      k.on(source, &n.end, end.by_ref())?;
      k.on(source, &n.close, close.by_ref())?;
    }
    prepend(k, source, &n.error, error.by_ref())?;
    prepend(k, dest, &n.error, error.by_ref())?;
    k.on(source, &n.end, done.by_ref())?;
    k.on(source, &n.close, done.by_ref())?;
    k.on(dest, &n.close, done.by_ref())?;
    k.emit(dest, &n.pipe, &[source])?;
    Ok(call.arg(0))
  })
};

fn clean(k: K<'_, '_>, source: Ref<'_, '_>, dest: Ref<'_, '_>, listeners: Ref<'_, '_>) -> Result<()> {
  let n = &k.s.n;
  let at = |at: u32| listeners.at(at);
  let (data, drain, end, close, error, done) = (at(0)?, at(1)?, at(2)?, at(3)?, at(4)?, at(5)?);
  for (stream, name, listener) in [
    (source, &n.data, &data),
    (dest, &n.drain, &drain),
    (source, &n.end, &end),
    (source, &n.close, &close),
    (source, &n.error, &error),
    (dest, &n.error, &error),
    (source, &n.end, &done),
    (source, &n.close, &done),
    (dest, &n.close, &done),
  ] {
    k.off(stream, name, listener.by_ref())?;
  }
  Ok(())
}

/// Those every stream has come first, in the order Node's streams have them.
const NAMES: Native = |call| {
  const FIRST: [&str; 8] = [
    "close",
    "error",
    "prefinish",
    "finish",
    "drain",
    "data",
    "end",
    "readable",
  ];
  with!(call, k, {
    let all: Function<'_> = k.s.emitters.prototype.get("eventNames")?;
    let names: Vec<rquickjs::Value<'_>> = all.call((rquickjs::function::This(call.this()),))?;
    let mut placed = Vec::with_capacity(names.len());
    for name in names {
      let text = if name.is_string() {
        crate::node::render::text_of(&name)?
      } else {
        String::new()
      };
      let place = FIRST.iter().position(|first| *first == text).unwrap_or(FIRST.len());
      placed.push((place, name));
    }
    placed.sort_by_key(|(place, _)| *place);
    call.answer(placed.into_iter().map(|(_, name)| name).collect::<Vec<_>>())
  })
};

pub(super) fn define<'js>(ctx: &Ctx<'js>, prototype: &Object<'js>) -> Result<Function<'js>> {
  let class = class(ctx, "Stream", 1, prototype, &[], |call| {
    let made = super::readable::made(&call)?;
    with!(call, k, k.s.emitters.init(&made, &call.arg(0))?);
    call.answer(made)
  })?;
  methods(prototype, true, &[("pipe", 2, PIPE), ("eventNames", 0, NAMES)])?;
  Ok(class)
}

/// Helpers Node leaves on `Stream`, which libraries have come to use.
pub(super) fn define_views(exports: &Object<'_>) -> Result<()> {
  methods(
    exports,
    true,
    &[
      ("_isArrayBufferView", 1, |call| {
        with!(call, k, call.answer(k.view(call.arg_ref(0))?.is_some()))
      }),
      ("_isUint8Array", 1, |call| {
        call.answer(call.arg_ref(0).bytes().is_some())
      }),
      ("_uint8ArrayToBuffer", 1, |call| {
        with!(
          call,
          k,
          match k.view(call.arg_ref(0))? {
            Some(view) => Ok(call.give(view)),
            None => call.undefined(),
          }
        )
      }),
    ],
  )
}
