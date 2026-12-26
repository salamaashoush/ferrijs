//! The `console` global: Node's surface, rendering, and colours.
//!
//! Covers `log`/`info`/`warn`/`error`/`debug`/`trace`, `dir`, `table`,
//! `group`/`groupCollapsed`/`groupEnd`, `count`/`countReset`,
//! `time`/`timeLog`/`timeEnd`, `assert` and `clear`, plus `util.format`
//! specifiers (`%s %d %i %f %j %o %O %c %%`) and a `util.inspect`-shaped value
//! renderer.
//!
//! Values are styled with `util.inspect`'s colours only when the host's
//! [`ConsoleSink`](crate::console::ConsoleSink) reports a terminal; the
//! buffered path renders plain text, so a captured `ScriptResult.console`
//! never carries escape codes.
//!
//! Every string that comes from JS is run through
//! [`crate::console::strip_ansi`] as it is written, so script
//! output cannot smuggle terminal control codes into the output while our
//! own styling survives.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use rquickjs::function::{Func, Rest};
use rquickjs::{Ctx, Object, Value};
use rustc_hash::FxHashMap;

use ferrijs_std::node::inspect::{Inspector, MAX_DEPTH, width};

use crate::console::{ConsoleCapture, strip_ansi};
use crate::result::ConsoleLevel;

/// Per-context console bookkeeping: `group` indentation, `count` tallies and
/// `time` marks. Plain Rust state behind an `Arc` — it holds no JS values, so
/// it cannot form a GC cycle with the closures that capture it.
#[derive(Default)]
struct ConsoleState {
  indent: AtomicUsize,
  /// How wide one step of it is, where that is not Node's usual 2.
  width: Option<usize>,
  counts: Mutex<FxHashMap<String, u64>>,
  timers: Mutex<FxHashMap<String, Instant>>,
  /// Set by `console.count` and `console.time`, the only writers of the
  /// two maps, so a run that used neither resets them without locking.
  used: AtomicBool,
}

impl ConsoleState {}

/// What the realm's one `console` writes to, and the bookkeeping behind
/// it.
///
/// The console object is roughly two dozen native closures and the JS
/// object holding them. Building it costs about as much as a small
/// script, so a realm builds it once and a run only points it at its own
/// buffer: [`retarget`](Self::retarget) swaps the capture and clears the
/// grouping, counter and timer state a previous run may have left open.
pub struct ConsoleSlot {
  capture: RwLock<Arc<ConsoleCapture>>,
  enabled: AtomicBool,
  styled_mask: AtomicU8,
  state: ConsoleState,
}

/// Restores a [`ConsoleSlot`]'s previous capture and enabled flag when a
/// per-run sink override ends.
pub(crate) struct ConsoleOverrideGuard {
  slot: Arc<ConsoleSlot>,
  previous: Arc<ConsoleCapture>,
  was_enabled: bool,
}

impl Drop for ConsoleOverrideGuard {
  fn drop(&mut self) {
    self.slot.restore(Arc::clone(&self.previous), self.was_enabled);
  }
}

fn compute_styled_mask(capture: &ConsoleCapture) -> u8 {
  let mut mask = 0u8;
  for (bit, level) in [
    (0u8, ConsoleLevel::Log),
    (1u8, ConsoleLevel::Info),
    (2u8, ConsoleLevel::Warn),
    (3u8, ConsoleLevel::Error),
    (4u8, ConsoleLevel::Debug),
  ] {
    if capture.styled_for(level) {
      mask |= 1 << bit;
    }
  }
  mask
}

impl ConsoleSlot {
  #[must_use]
  pub fn new(capture: Arc<ConsoleCapture>) -> Self {
    Self::with_enabled(capture, true)
  }

  #[must_use]
  pub(crate) fn with_enabled(capture: Arc<ConsoleCapture>, enabled: bool) -> Self {
    let styled_mask = compute_styled_mask(&capture);
    Self {
      capture: RwLock::new(capture),
      enabled: AtomicBool::new(enabled),
      styled_mask: AtomicU8::new(styled_mask),
      state: ConsoleState::default(),
    }
  }

  /// With groups that are indented by `width`.
  pub(crate) fn indented_by(mut self, width: usize) -> Self {
    self.state.width = Some(width);
    self
  }

  /// Add a line to what is printed now, from any thread.
  pub(crate) fn push(&self, level: ConsoleLevel, message: &str) {
    if self.is_enabled() {
      let capture = self.capture.read().unwrap_or_else(std::sync::PoisonError::into_inner);
      capture.push(level, message);
    }
  }

  #[inline]
  pub(crate) fn is_enabled(&self) -> bool {
    self.enabled.load(Ordering::Relaxed)
  }

  #[inline]
  fn is_styled_idx(&self, idx: usize) -> bool {
    (self.styled_mask.load(Ordering::Relaxed) & (1u8 << (idx & 0x7))) != 0
  }

  fn reset_state(&self) {
    self.state.indent.store(0, Ordering::Relaxed);
    if !self.state.used.load(Ordering::Relaxed) {
      return;
    }
    self.state.used.store(false, Ordering::Relaxed);
    if let Ok(mut counts) = self.state.counts.lock() {
      counts.clear();
    }
    if let Ok(mut timers) = self.state.timers.lock() {
      timers.clear();
    }
  }

  /// Point the console at `capture` for the run that is starting, and
  /// reset what the previous run left behind.
  pub fn retarget(&self, capture: Arc<ConsoleCapture>) {
    self.styled_mask.store(compute_styled_mask(&capture), Ordering::Relaxed);
    if let Ok(mut slot) = self.capture.write() {
      *slot = capture;
    }
    self.reset_state();
  }

  /// Temporarily install a per-run capture (for `RunOptions::console_sink`)
  /// and return a guard that restores the prior capture and enabled flag on
  /// drop.
  pub(crate) fn override_for_run(self: &Arc<Self>, capture: Arc<ConsoleCapture>) -> ConsoleOverrideGuard {
    let was_enabled = self.enabled.swap(true, Ordering::AcqRel);
    self.styled_mask.store(compute_styled_mask(&capture), Ordering::Relaxed);
    let previous = if let Ok(mut slot) = self.capture.write() {
      std::mem::replace(&mut *slot, Arc::clone(&capture))
    } else {
      capture
    };
    self.reset_state();
    ConsoleOverrideGuard {
      slot: Arc::clone(self),
      previous,
      was_enabled,
    }
  }

  fn restore(&self, previous: Arc<ConsoleCapture>, was_enabled: bool) {
    self
      .styled_mask
      .store(compute_styled_mask(&previous), Ordering::Relaxed);
    if let Ok(mut slot) = self.capture.write() {
      *slot = previous;
    }
    self.enabled.store(was_enabled, Ordering::Release);
  }

  /// Acquire a capture for a non-streaming run starting at `started`,
  /// reusing the slot's existing empty capture when no other run holds a
  /// reference to it (avoiding an `Arc<ConsoleCapture>` allocation and
  /// free on every single-flight run).
  pub(crate) fn acquire_for_run(&self, started: Instant, make: impl FnOnce() -> ConsoleCapture) -> Arc<ConsoleCapture> {
    let capture = if let Ok(mut slot) = self.capture.write() {
      if Arc::strong_count(&*slot) == 1 && !slot.has_entries() {
        slot.reset_for_run(started);
        Arc::clone(&*slot)
      } else {
        let fresh = Arc::new(make());
        self.styled_mask.store(compute_styled_mask(&fresh), Ordering::Relaxed);
        *slot = Arc::clone(&fresh);
        fresh
      }
    } else {
      Arc::new(make())
    };
    self.reset_state();
    capture
  }

  fn with_capture<R>(&self, f: impl FnOnce(&ConsoleCapture) -> R) -> Option<R> {
    self.capture.read().ok().map(|c| f(&c))
  }

  fn clear(&self) {
    if !self.is_enabled() {
      return;
    }
    self.with_capture(ConsoleCapture::clear);
  }
}

/// A message as it is written within the groups that are open: each line of it is
/// indented, as in Node.
fn indented(slot: &ConsoleSlot, message: String) -> String {
  let indent = slot.state.indent.load(Ordering::Relaxed);
  if indent == 0 {
    return message;
  }
  let prefix = " ".repeat(indent * slot.state.width.unwrap_or(2));
  let lines = message.split('\n').map(|line| format!("{prefix}{line}"));
  lines.collect::<Vec<_>>().join("\n")
}

/// Push one rendered message.
pub(crate) fn emit(slot: &ConsoleSlot, level: ConsoleLevel, message: String) {
  if slot.is_enabled() {
    let message = indented(slot, message);
    slot.with_capture(|c| c.push(level, message));
  }
}

/// [`emit`], or what a script has in the place of the `write` of `process.stdout`: that
/// is how it reads what it logs.
fn say(ctx: &Ctx<'_>, slot: &ConsoleSlot, level: ConsoleLevel, message: String) -> rquickjs::Result<()> {
  let to_error = matches!(level, ConsoleLevel::Warn | ConsoleLevel::Error | ConsoleLevel::Trace);
  if let Some((stream, write)) = ferrijs_std::node::process::own_write(ctx, to_error)
    && ctx
      .userdata::<ConsoleSlotUd>()
      .is_some_and(|own| std::ptr::eq(&raw const *own.0, slot))
  {
    let line = indented(slot, message) + "\n";
    let Err(error) = write.call::<_, ()>((rquickjs::function::This(stream), line)) else {
      return Ok(());
    };
    let error = ferrijs_std::utils::native::caught(ctx, error)?;
    // Nobody logs to have that throw. A call too many is not the stream's fault, though.
    let message = error
      .as_object()
      .and_then(|error| error.get::<_, String>("message").ok());
    if message.is_some_and(|message| message.contains("call stack size")) {
      return Err(ctx.throw(error));
    }
    return Ok(());
  }
  emit(slot, level, message);
  Ok(())
}

type Label<'js> = rquickjs::function::Opt<Value<'js>>;

/// `label = 'default'`, as text.
fn label_or_default(label: Label<'_>) -> rquickjs::Result<String> {
  match label.0.filter(|label| !label.is_undefined()) {
    Some(label) => Ok(label.get::<rquickjs::Coerced<String>>()?.0),
    None => Ok("default".to_string()),
  }
}

/// Node's `label: 1.234ms` duration rendering.
fn format_duration(elapsed: std::time::Duration) -> String {
  let ms = elapsed.as_secs_f64() * 1000.0;
  if ms >= 1000.0 {
    format!("{:.3}s", ms / 1000.0)
  } else {
    format!("{ms:.3}ms")
  }
}

/// What `console.table` shows: a row of names and then one for each entry.
struct Table {
  headers: Vec<String>,
  rows: Vec<Vec<String>>,
}

const VALUES_COLUMN: &str = "Values";
const INDEX_COLUMN: &str = "(index)";
const ITERATION_COLUMN: &str = "(iteration index)";

/// A value in one cell, of which nothing nested is shown, and nothing at all of an object
/// with more than two members.
fn cell(inspector: Inspector, value: &Value<'_>) -> rquickjs::Result<String> {
  let mut is_wide = false;
  if let Some(object) = value.as_object().filter(|_| !value.is_array() && !value.is_function()) {
    is_wide = object.keys::<Value<'_>>().take(3).count() > 2;
  }
  let mut out = String::new();
  let inspector = inspector.quoted().with_depth(0);
  inspector.value(&mut out, value, usize::from(is_wide))?;
  Ok(out)
}

fn is_a(object: &Object<'_>, class: &str) -> rquickjs::Result<bool> {
  let class: Value<'_> = object.ctx().globals().get(class)?;
  Ok(class.as_object().is_some_and(|class| object.is_instance_of(class)))
}

/// The entries of a `Map` or a `Set`, without calling what a script may have put on it.
fn spread<'js>(object: &Object<'js>) -> rquickjs::Result<Vec<Value<'js>>> {
  let array: Object<'js> = object.ctx().globals().get("Array")?;
  let from: rquickjs::Function<'js> = array.get("from")?;
  from.call((object.clone(),))
}

/// The table of `data`, or `None` when it has no parts, in which case it is logged.
fn build_table(inspector: Inspector, data: &Value<'_>, filter: Option<&[String]>) -> rquickjs::Result<Option<Table>> {
  let Some(object) = data.as_object().filter(|_| !data.is_function()) else {
    return Ok(None);
  };
  let numbered = |names: &[&str], cells: Vec<Vec<String>>| {
    let rows = cells.into_iter().enumerate();
    Ok(Some(Table {
      headers: std::iter::once(&ITERATION_COLUMN)
        .chain(names)
        .map(ToString::to_string)
        .collect(),
      rows: rows
        .map(|(at, cells)| std::iter::once(at.to_string()).chain(cells).collect())
        .collect(),
    }))
  };
  if is_a(object, "Map")? {
    let mut cells = Vec::new();
    for entry in spread(object)? {
      let entry: rquickjs::Array<'_> = entry.get()?;
      cells.push(vec![cell(inspector, &entry.get(0)?)?, cell(inspector, &entry.get(1)?)?]);
    }
    return numbered(&["Key", VALUES_COLUMN], cells);
  }
  if is_a(object, "Set")? {
    let values = spread(object)?;
    let cells = values.iter().map(|value| Ok(vec![cell(inspector, value)?]));
    return numbered(&[VALUES_COLUMN], cells.collect::<rquickjs::Result<_>>()?);
  }

  let mut columns: Vec<String> = filter.unwrap_or_default().to_vec();
  let mut has_values = false;
  // Each with its name, what it has in the columns, and what it is if it has none.
  let mut entries: Vec<(String, FxHashMap<usize, String>, Option<String>)> = Vec::new();
  for entry in object.props::<String, Value<'_>>() {
    let (index, value) = entry?;
    let mut cells = FxHashMap::default();
    let Some(inner) = value.as_object() else {
      has_values |= filter.is_none();
      let value = filter.is_none().then(|| cell(inspector, &value)).transpose()?;
      entries.push((index, cells, value));
      continue;
    };
    for prop in inner.props::<String, Value<'_>>() {
      let (name, value) = prop?;
      let known = columns.iter().position(|column| *column == name);
      let at = match (known, filter) {
        (Some(at), _) => at,
        (None, Some(_)) => continue,
        (None, None) => {
          columns.push(name);
          columns.len() - 1
        },
      };
      cells.insert(at, cell(inspector, &value)?);
    }
    entries.push((index, cells, None));
  }
  let count = columns.len();
  let rows = entries.into_iter().map(|(index, mut cells, value)| {
    let own = (0..count).map(|at| cells.remove(&at).unwrap_or_default());
    let value = has_values.then(|| value.unwrap_or_default());
    std::iter::once(index).chain(own).chain(value).collect()
  });
  let rows = rows.collect();
  let mut headers = vec![INDEX_COLUMN.to_string()];
  headers.extend(columns);
  headers.extend(has_values.then(|| VALUES_COLUMN.to_string()));
  Ok(Some(Table { headers, rows }))
}

/// The table in the frame that Node draws.
fn render_table(table: &Table) -> String {
  let Table { headers, rows: body } = table;
  let widths: Vec<usize> = headers
    .iter()
    .enumerate()
    .map(|(i, h)| {
      body
        .iter()
        .filter_map(|row| row.get(i))
        .map(|cell| width(cell))
        .chain(std::iter::once(width(h)))
        .max()
        .unwrap_or(0)
    })
    .collect();

  let rule = |left: &str, mid: &str, right: &str| {
    let mut s = String::from(left);
    for (i, w) in widths.iter().enumerate() {
      if i > 0 {
        s.push_str(mid);
      }
      s.push_str(&"─".repeat(w + 2));
    }
    s.push_str(right);
    s
  };
  let line = |cells: &[String]| {
    let mut s = String::from("│");
    for (i, w) in widths.iter().enumerate() {
      let cell = cells.get(i).map_or_default(String::as_str);
      let pad = w.saturating_sub(width(cell));
      s.push(' ');
      s.push_str(cell);
      s.push_str(&" ".repeat(pad));
      s.push_str(" │");
    }
    s
  };

  let mut out = vec![rule("┌", "┬", "┐"), line(headers), rule("├", "┼", "┤")];
  out.extend(body.iter().map(|row| line(row)));
  out.push(rule("└", "┴", "┘"));
  out.join("\n")
}

/// Install the `console` global backed by `capture`, in a slot of its
/// own. For a caller with no slot to keep; a realm uses
/// [`install_console_slot`] so later runs can retarget it.
pub fn install_console(ctx: &Ctx<'_>, capture: Arc<ConsoleCapture>) -> rquickjs::Result<()> {
  install_console_slot(ctx, &Arc::new(ConsoleSlot::new(capture)))
}

/// Per-realm handle to the active `ConsoleSlot` for zero-alloc C-function
/// `console.{log,info,warn,error,debug}` dispatch.
struct ConsoleSlotUd(Arc<ConsoleSlot>);

#[allow(unsafe_code)]
unsafe impl rquickjs::JsLifetime<'_> for ConsoleSlotUd {
  type Changed<'to> = ConsoleSlotUd;
}

#[allow(unsafe_code)]
unsafe extern "C" fn console_log_cfunc(
  raw_ctx: *mut rquickjs::qjs::JSContext,
  _this: rquickjs::qjs::JSValue,
  arg_count: std::ffi::c_int,
  args_ptr: *mut rquickjs::qjs::JSValue,
  magic: std::ffi::c_int,
  _func_data: *mut rquickjs::qjs::JSValue,
) -> rquickjs::qjs::JSValue {
  let Some(nn) = std::ptr::NonNull::new(raw_ctx) else {
    return rquickjs::qjs::JS_EXCEPTION;
  };
  let ctx = unsafe { Ctx::from_raw(nn) };
  let Some(ud) = ctx.userdata::<ConsoleSlotUd>() else {
    return rquickjs::qjs::JS_UNDEFINED;
  };
  if !ud.0.is_enabled() {
    return rquickjs::qjs::JS_UNDEFINED;
  }
  let idx = (magic as usize) & 0x7;
  let level = LOGGING[idx].1;
  let styled = ud.0.is_styled_idx(idx);
  let inspector = Inspector::new(styled);
  let mut msg = String::with_capacity(64);
  let n = usize::try_from(arg_count).unwrap_or(0);
  if unsafe { inspector.args_raw(&ctx, &mut msg, args_ptr, n) }.is_err() {
    return rquickjs::qjs::JS_EXCEPTION;
  }
  let slot = Arc::clone(&ud.0);
  // What a script put in the place of a stream's `write` runs in here.
  drop(ud);
  match say(&ctx, &slot, level, msg) {
    Ok(()) => rquickjs::qjs::JS_UNDEFINED,
    Err(_) => rquickjs::qjs::JS_EXCEPTION,
  }
}

/// Install the `console` global writing through `slot`.
///
/// Whether ANSI styling is safe is read from the slot's current capture
/// once, here: it comes from the realm's sink, which a retarget never
/// changes.
#[allow(unsafe_code)]
pub fn install_console_slot(ctx: &Ctx<'_>, slot: &Arc<ConsoleSlot>) -> rquickjs::Result<()> {
  ferrijs_std::utils::userdata::keep(ctx, ConsoleSlotUd(Arc::clone(slot)));
  let console = Object::new(ctx.clone())?;
  let raw_ctx = ctx.as_raw().as_ptr();
  for (idx, (name, _)) in (0i32..).zip(LOGGING) {
    let func =
      unsafe { rquickjs::qjs::JS_NewCFunctionData(raw_ctx, Some(console_log_cfunc), 0, idx, 0, std::ptr::null_mut()) };
    console.set(name, unsafe { Value::from_raw(ctx.clone(), func) })?;
  }
  fill(&console, slot)?;
  crate::console_class::offer(&console)?;
  ctx.globals().set("console", console)
}

/// A console that writes through `slot`, for a script that makes one of its own.
pub(crate) fn console_over<'js>(ctx: &Ctx<'js>, slot: &Arc<ConsoleSlot>) -> rquickjs::Result<Object<'js>> {
  let console = Object::new(ctx.clone())?;
  for (name, level) in LOGGING {
    let slot = Arc::clone(slot);
    let inspector = Inspector::new(slot.with_capture(|capture| capture.styled_for(level)).unwrap_or(false));
    let log = move |ctx: Ctx<'_>, args: Rest<Value<'_>>| -> rquickjs::Result<()> {
      let mut message = String::with_capacity(64);
      inspector.args(&mut message, &args.0)?;
      say(&ctx, &slot, level, message)
    };
    console.set(name, Func::from(log))?;
  }
  fill(&console, slot)?;
  Ok(console)
}

const LOGGING: [(&str, ConsoleLevel); 5] = [
  ("log", ConsoleLevel::Log),
  ("info", ConsoleLevel::Info),
  ("warn", ConsoleLevel::Warn),
  ("error", ConsoleLevel::Error),
  ("debug", ConsoleLevel::Debug),
];

/// Every method but those that log a line.
fn fill(console: &Object<'_>, slot: &Arc<ConsoleSlot>) -> rquickjs::Result<()> {
  let styled = |level| slot.with_capture(|c| c.styled_for(level)).unwrap_or(false);
  // `log` and `error` land on different streams, so whether ANSI styling is
  // safe is decided per level, not once for the whole console.
  let log_inspector = Inspector::new(styled(ConsoleLevel::Log));
  let error_inspector = Inspector::new(styled(ConsoleLevel::Error));
  let trace_inspector = Inspector::new(styled(ConsoleLevel::Trace));
  {
    let slot = slot.clone();
    console.set(
      "trace",
      Func::from(move |ctx: Ctx<'_>, args: Rest<Value<'_>>| -> rquickjs::Result<()> {
        let mut msg = String::from("Trace");
        if !args.0.is_empty() {
          msg.push_str(": ");
          trace_inspector.args(&mut msg, &args.0)?;
        }
        // The capture-site stack: an Exception built here carries the JS
        // frames below this native call.
        if let Some(stack) = rquickjs::Exception::from_message(ctx.clone(), "")
          .ok()
          .and_then(|e| e.stack())
          .filter(|s| !s.is_empty())
        {
          msg.push('\n');
          msg.push_str(strip_ansi(&stack).trim_end());
        }
        say(&ctx, &slot, ConsoleLevel::Trace, msg)
      }),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "dir",
      Func::from(
        move |ctx: Ctx<'_>, value: Value<'_>, options: rquickjs::function::Opt<Value<'_>>| -> rquickjs::Result<()> {
          // `{ depth: null }` means all of it, which the renderer bounds.
          let depth =
            options
              .0
              .as_ref()
              .and_then(Value::as_object)
              .map_or(MAX_DEPTH, |o| match o.get::<_, Value<'_>>("depth") {
                Ok(v) if v.is_null() => usize::MAX,
                Ok(v) => v.as_number().map_or(MAX_DEPTH, |n| n as usize),
                Err(_) => MAX_DEPTH,
              });
          // Node's `dir` defaults `colors: false` — unlike `log`, which
          // colours whenever the stream is a terminal.
          let colors = options
            .0
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get::<_, Value<'_>>("colors").ok())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
          let mut msg = String::with_capacity(64);
          // `dir` quotes a bare string, unlike `log`.
          Inspector::new(colors && log_inspector.styled)
            .quoted()
            .with_depth(depth)
            .value(&mut msg, &value, 0)?;
          say(&ctx, &slot, ConsoleLevel::Log, msg)
        },
      ),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "table",
      Func::from(
        move |ctx: Ctx<'_>, data: Value<'_>, columns: rquickjs::function::Opt<Value<'_>>| -> rquickjs::Result<()> {
          let columns = columns.0.filter(|columns| !columns.is_undefined());
          if let Some(columns) = columns.as_ref().filter(|columns| !columns.is_array()) {
            let expected = "an instance of Array";
            return Err(ferrijs_std::node::check::invalid_type(
              columns.ctx(),
              "properties",
              expected,
              columns,
            ));
          }
          let filter: Option<Vec<String>> = columns
            .as_ref()
            .and_then(Value::as_array)
            .map(|a| a.iter::<String>().collect::<rquickjs::Result<Vec<_>>>())
            .transpose()?;
          let mut msg = String::new();
          match build_table(log_inspector, &data, filter.as_deref())? {
            Some(table) => msg.push_str(&render_table(&table)),
            // A primitive has no table shape — Node logs it as-is.
            None => log_inspector.args(&mut msg, std::slice::from_ref(&data))?,
          }
          say(&ctx, &slot, ConsoleLevel::Log, msg)
        },
      ),
    )?;
  }

  for name in ["group", "groupCollapsed"] {
    let slot = slot.clone();
    console.set(
      name,
      Func::from(move |ctx: Ctx<'_>, args: Rest<Value<'_>>| -> rquickjs::Result<()> {
        if !args.0.is_empty() {
          let mut msg = String::with_capacity(64);
          log_inspector.args(&mut msg, &args.0)?;
          say(&ctx, &slot, ConsoleLevel::Log, msg)?;
        }
        slot.state.indent.fetch_add(1, Ordering::Relaxed);
        Ok(())
      }),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "groupEnd",
      Func::from(move || {
        let _ = slot
          .state
          .indent
          .try_update(Ordering::Relaxed, Ordering::Relaxed, |d| Some(d.saturating_sub(1)));
      }),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "count",
      Func::from(move |ctx: Ctx<'_>, label: Label<'_>| -> rquickjs::Result<()> {
        let label = label_or_default(label)?;
        slot.state.used.store(true, Ordering::Relaxed);
        let n = slot.state.counts.lock().map_or(0, |mut c| {
          let n = c.entry(label.clone()).or_insert(0);
          *n += 1;
          *n
        });
        say(&ctx, &slot, ConsoleLevel::Log, format!("{}: {n}", strip_ansi(&label)))
      }),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "countReset",
      Func::from(move |label: Label<'_>| -> rquickjs::Result<()> {
        let label = label_or_default(label)?;
        if let Ok(mut counts) = slot.state.counts.lock() {
          counts.remove(&label);
        }
        Ok(())
      }),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "time",
      Func::from(move |ctx: Ctx<'_>, label: Label<'_>| -> rquickjs::Result<()> {
        let label = label_or_default(label)?;
        slot.state.used.store(true, Ordering::Relaxed);
        let duplicate = slot
          .state
          .timers
          .lock()
          .is_ok_and(|mut t| t.insert(label.clone(), Instant::now()).is_some());
        if duplicate {
          say(
            &ctx,
            &slot,
            ConsoleLevel::Warn,
            format!("Label '{}' already exists for console.time()", strip_ansi(&label)),
          )?;
        }
        Ok(())
      }),
    )?;
  }

  for (name, remove) in [("timeEnd", true), ("timeLog", false)] {
    let slot = slot.clone();
    console.set(
      name,
      Func::from(
        move |ctx: Ctx<'_>, label: Label<'_>, args: Rest<Value<'_>>| -> rquickjs::Result<()> {
          let label = label_or_default(label)?;
          let started = slot.state.timers.lock().ok().and_then(|mut t| {
            if remove {
              t.remove(&label)
            } else {
              t.get(&label).copied()
            }
          });
          let Some(started) = started else {
            // Node emits this through `process.emitWarning`, which lands on
            // stderr with exactly this text.
            return say(
              &ctx,
              &slot,
              ConsoleLevel::Warn,
              format!("No such label '{}' for console.{name}()", strip_ansi(&label)),
            );
          };
          let mut msg = format!("{}: {}", strip_ansi(&label), format_duration(started.elapsed()));
          if !args.0.is_empty() {
            msg.push(' ');
            log_inspector.args(&mut msg, &args.0)?;
          }
          say(&ctx, &slot, ConsoleLevel::Log, msg)
        },
      ),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "assert",
      Func::from(
        move |ctx: Ctx<'_>,
              condition: rquickjs::function::Opt<Value<'_>>,
              args: Rest<Value<'_>>|
              -> rquickjs::Result<()> {
          if condition.0.as_ref().is_some_and(is_truthy) {
            return Ok(());
          }
          let mut msg = String::from("Assertion failed");
          if !args.0.is_empty() {
            msg.push_str(": ");
            error_inspector.args(&mut msg, &args.0)?;
          }
          say(&ctx, &slot, ConsoleLevel::Error, msg)
        },
      ),
    )?;
  }

  {
    let slot = slot.clone();
    console.set(
      "clear",
      Func::from(move || {
        // Node resets group indentation on clear whether or not the stream
        // can actually be cleared.
        slot.state.indent.store(0, Ordering::Relaxed);
        slot.clear();
      }),
    )?;
  }

  {
    // Node's `dirxml` has no XML rendering outside a browser devtools host:
    // it is documented as an alias for `console.log`.
    let slot = slot.clone();
    console.set(
      "dirxml",
      Func::from(move |ctx: Ctx<'_>, args: Rest<Value<'_>>| -> rquickjs::Result<()> {
        let mut msg = String::with_capacity(64);
        log_inspector.args(&mut msg, &args.0)?;
        say(&ctx, &slot, ConsoleLevel::Log, msg)
      }),
    )?;
  }

  // Inspector-only in Node: without an attached inspector these are no-ops
  // that exist so instrumented code runs unmodified. We have no inspector,
  // so they are always no-ops — present, and honest about doing nothing.
  for name in ["profile", "profileEnd", "timeStamp"] {
    console.set(name, Func::from(|_label: Label<'_>| {}))?;
  }
  for entry in console.props::<String, Value<'_>>() {
    let (name, method) = entry?;
    if let Some(method) = method.as_function() {
      method.set_name(name)?;
    }
  }

  Ok(())
}

/// JS truthiness for `console.assert`'s condition.
fn is_truthy(value: &Value<'_>) -> bool {
  use rquickjs::Type;
  match value.type_of() {
    Type::Bool => value.as_bool().unwrap_or(false),
    Type::Int => value.as_int().unwrap_or(0) != 0,
    Type::Float => value.as_float().is_some_and(|f| f != 0.0 && !f.is_nan()),
    Type::String => value
      .as_string()
      .and_then(|s| s.to_string().ok())
      .is_some_and(|s| !s.is_empty()),
    Type::Null | Type::Undefined | Type::Uninitialized => false,
    _ => true,
  }
}
