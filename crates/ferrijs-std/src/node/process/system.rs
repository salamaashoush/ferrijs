//! What `process` tells of the process and the machine under it, and what it can do
//! to other processes.

#[cfg(unix)]
use rquickjs::Coerced;
use rquickjs::{Ctx, Function, Object, Result, Value};

use super::process_object;
use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::permissions::check_sys;
#[cfg(unix)]
use crate::utils::native::getter;
use crate::utils::native::{Call, Native, apply, methods};
use ferrijs_permissions::SysInfo;

pub(super) fn install(process: &Object<'_>) -> Result<()> {
  methods(process, true, METHODS)?;
  #[cfg(unix)]
  {
    methods(process, true, unix::METHODS)?;
    getter(process, true, "ppid", |call| {
      call.answer(std::os::unix::process::parent_id())
    })?;
  }
  Ok(())
}

const METHODS: &[(&str, i32, Native)] = &[
  ("availableMemory", 0, |call| {
    let heap = heap(call.ctx());
    if let Some(limit) = limit(&heap) {
      return call.answer(limit.saturating_sub(heap.malloc_size).max(0));
    }
    check_sys(call.ctx(), SysInfo::SystemMemory)?;
    call.answer(crate::os::get_free_mem())
  }),
  ("constrainedMemory", 0, |call| {
    call.answer(limit(&heap(call.ctx())).unwrap_or(0))
  }),
  ("chdir", 1, |call| {
    check::string(call.ctx(), &call.arg(0), "directory")?;
    // Where the process is, it is for everyone in it.
    let message = "process.chdir() is not supported in workers";
    Err(coded(
      call.ctx(),
      "TypeError",
      "ERR_WORKER_UNSUPPORTED_OPERATION",
      message,
    ))
  }),
  ("loadEnvFile", 0, load_env_file),
  ("ref", 1, |call| refer(&call, "ref")),
  ("unref", 1, |call| refer(&call, "unref")),
];

/// The realm's own memory, which is all that a script has.
pub(in crate::node) fn heap(ctx: &Ctx<'_>) -> rquickjs::qjs::JSMemoryUsage {
  // SAFETY: the runtime is the live context's own, and the struct is plain
  // counters that the call fills in.
  #[allow(unsafe_code)]
  unsafe {
    let mut usage = std::mem::zeroed();
    let runtime = rquickjs::qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    rquickjs::qjs::JS_ComputeMemoryUsage(runtime, &raw mut usage);
    usage
  }
}

fn limit(heap: &rquickjs::qjs::JSMemoryUsage) -> Option<i64> {
  Some(heap.malloc_limit).filter(|limit| *limit > 0)
}

pub(super) fn memory_usage(ctx: Ctx<'_>) -> Result<Object<'_>> {
  let usage = heap(&ctx);
  let memory = Object::new(ctx)?;
  memory.set("rss", usage.malloc_size)?;
  memory.set("heapTotal", usage.malloc_size)?;
  memory.set("heapUsed", usage.memory_used_size)?;
  memory.set("external", usage.binary_object_size)?;
  memory.set("arrayBuffers", usage.binary_object_size)?;
  Ok(memory)
}

/// `process.loadEnvFile(path)`: what the file sets that is not set yet.
fn load_env_file<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let mut path = call.arg(0);
  if path.is_undefined() || path.is_null() {
    path = call.answer(".env")?;
  } else if !path.is_string() && !path.is_object() {
    let expected = "of type string or an instance of Buffer or URL";
    return Err(check::invalid_type(ctx, "path", expected, &path));
  }
  let fs = crate::fs::fs_object(ctx)?;
  let text = apply(&fs.get("readFileSync")?, fs.as_value(), &[path, call.answer("utf8")?])?;
  let env: Object<'js> = process_object(ctx)?.get("env")?;
  for (name, value) in crate::node::util::env::parse(&text_of(&text)?) {
    if env.get::<_, Value<'js>>(name.as_str())?.is_undefined() {
      env.set(name, value)?;
    }
  }
  call.undefined()
}

/// Whether what is given is to keep the realm going, by either of the names it may
/// have for that.
fn refer<'js>(call: &Call<'_, 'js>, name: &str) -> Result<Value<'js>> {
  let given = call.arg(0);
  let Some(object) = given.as_object() else {
    return call.undefined();
  };
  let symbols: Object<'js> = call.ctx().globals().get("Symbol")?;
  let known: Function<'js> = symbols.get("for")?;
  let mut method: Value<'js> = object.get(known.call::<_, Value<'js>>((format!("nodejs.{name}"),))?)?;
  if method.is_undefined() || method.is_null() {
    method = object.get(name)?;
  }
  if method.is_function() {
    apply(&method, &given, &[])?;
  }
  call.undefined()
}

#[cfg(unix)]
mod unix {
  #![allow(unsafe_code)] // The calls of the system themselves.

  use super::{Call, Coerced, Ctx, Native, Object, Result, SysInfo, Value, check, check_sys, coded, text_of};
  use crate::node::child_process::signal;
  use crate::node::system_error;

  pub(super) const METHODS: &[(&str, i32, Native)] = &[
    ("cpuUsage", 1, |call| {
      let used = usage(libc::RUSAGE_SELF);
      #[allow(clippy::cast_precision_loss)] // Nothing runs for so long.
      let (mut user, mut system) = (micros(used.ru_utime) as f64, micros(used.ru_stime) as f64);
      let before = call.arg(0);
      if check::truthy(&before)? {
        let before = check::object(call.ctx(), &before, "prevValue")?;
        user -= earlier(call.ctx(), &before, "user")?;
        system -= earlier(call.ctx(), &before, "system")?;
      }
      let answer = Object::new(call.ctx().clone())?;
      answer.set("user", user)?;
      answer.set("system", system)?;
      call.answer(answer)
    }),
    ("resourceUsage", 0, |call| {
      let used = usage(libc::RUSAGE_SELF);
      let answer = Object::new(call.ctx().clone())?;
      answer.set("userCPUTime", micros(used.ru_utime))?;
      answer.set("systemCPUTime", micros(used.ru_stime))?;
      // Which Apple has in bytes and the rest in kilobytes.
      let unit = if cfg!(target_vendor = "apple") { 1024 } else { 1 };
      for (name, value) in [
        ("maxRSS", used.ru_maxrss / unit),
        ("sharedMemorySize", used.ru_ixrss),
        ("unsharedDataSize", used.ru_idrss),
        ("unsharedStackSize", used.ru_isrss),
        ("minorPageFault", used.ru_minflt),
        ("majorPageFault", used.ru_majflt),
        ("swappedOut", used.ru_nswap),
        ("fsRead", used.ru_inblock),
        ("fsWrite", used.ru_oublock),
        ("ipcSent", used.ru_msgsnd),
        ("ipcReceived", used.ru_msgrcv),
        ("signalsCount", used.ru_nsignals),
        ("voluntaryContextSwitches", used.ru_nvcsw),
        ("involuntaryContextSwitches", used.ru_nivcsw),
      ] {
        answer.set(name, value)?;
      }
      call.answer(answer)
    }),
    // SAFETY: none of these four takes anything, and none can fail.
    ("getuid", 0, |call| {
      id(&call, SysInfo::Uid, || unsafe { libc::getuid() })
    }),
    ("geteuid", 0, |call| {
      id(&call, SysInfo::Uid, || unsafe { libc::geteuid() })
    }),
    ("getgid", 0, |call| {
      id(&call, SysInfo::Gid, || unsafe { libc::getgid() })
    }),
    ("getegid", 0, |call| {
      id(&call, SysInfo::Gid, || unsafe { libc::getegid() })
    }),
    ("getgroups", 0, |call| {
      check_sys(call.ctx(), SysInfo::Gid)?;
      call.answer(groups().into_iter().map(f64::from).collect::<Vec<_>>())
    }),
    ("kill", 2, kill),
  ];

  fn id<'js>(call: &Call<'_, 'js>, what: SysInfo, read: fn() -> u32) -> Result<Value<'js>> {
    check_sys(call.ctx(), what)?;
    // As a double: rquickjs makes a negative number of one past 2^31, as `nobody` is.
    call.answer(f64::from(read()))
  }

  fn groups() -> Vec<u32> {
    // SAFETY: asked for none, it only counts; then it fills in what it is given room
    // for.
    let mut all = unsafe {
      let count = libc::getgroups(0, std::ptr::null_mut());
      let mut all: Vec<libc::gid_t> = vec![0; usize::try_from(count).unwrap_or(0)];
      let count = libc::getgroups(count.max(0), all.as_mut_ptr());
      all.truncate(usize::try_from(count).unwrap_or(0));
      all
    };
    // SAFETY: as above.
    let own = unsafe { libc::getegid() };
    if !all.contains(&own) {
      all.push(own);
    }
    all
  }

  fn usage(of: libc::c_int) -> libc::rusage {
    // SAFETY: plain counters, which the call fills in.
    unsafe {
      let mut usage = std::mem::zeroed();
      libc::getrusage(of, &raw mut usage);
      usage
    }
  }

  /// In whole microseconds.
  #[allow(clippy::useless_conversion)] // How wide each part is differs by system.
  fn micros(time: libc::timeval) -> i64 {
    i64::from(time.tv_sec) * 1_000_000 + i64::from(time.tv_usec)
  }

  /// What an earlier call answered, to count from.
  fn earlier<'js>(ctx: &Ctx<'js>, before: &Object<'js>, name: &str) -> Result<f64> {
    const SAFE: f64 = 9_007_199_254_740_991.0;
    let (value, name): (Value<'js>, _) = (before.get(name)?, format!("prevValue.{name}"));
    let Some(number) = value.as_number() else {
      return Err(check::invalid_type(ctx, &name, "of type number", &value));
    };
    if (0.0..=SAFE).contains(&number) {
      return Ok(number);
    }
    Err(check::invalid_value(ctx, "RangeError", &name, &value, "is invalid"))
  }

  /// `process.kill(pid, signal)`, which takes the grant to run `kill`: whoever has it
  /// can do the same with that.
  fn kill<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
    let (ctx, given, asked) = (call.ctx(), call.arg(0), call.arg(1));
    let number = if given.is_undefined() || given.is_null() || given.is_symbol() {
      None
    } else {
      Some(given.get::<Coerced<f64>>()?.0)
    };
    // Only one that is whole and fits is used.
    #[allow(clippy::cast_possible_truncation, clippy::float_cmp)]
    let pid = number
      .filter(|pid| f64::from(*pid as i32) == *pid)
      .map(|pid| pid as i32);
    let Some(pid) = pid else {
      return Err(check::invalid_type(ctx, "pid", "of type number", &given));
    };
    let number = match check::int(&asked) {
      Some(number) => number,
      None if !check::truthy(&asked)? => libc::SIGTERM,
      None => {
        let name = text_of(&asked)?;
        signal::number(&name).ok_or_else(|| {
          coded(
            ctx,
            "TypeError",
            "ERR_UNKNOWN_SIGNAL",
            &format!("Unknown signal: {name}"),
          )
        })?
      },
    };
    crate::permissions::check_run(ctx, "kill")?;
    // SAFETY: takes two numbers.
    if unsafe { libc::kill(pid, number) } != 0 {
      let error = std::io::Error::last_os_error();
      return Err(ctx.throw(system_error::call(ctx, &error, "kill")?));
    }
    call.answer(true)
  }
}
