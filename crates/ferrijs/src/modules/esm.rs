//! ES modules on disk that a `require` reaches, resolved and run as Node does.
//!
//! They are a graph of their own beside what a program imports: each goes by its
//! `file:` URL, finds packages in `node_modules`, and may import `CommonJS` files.
//!
//! The engine must never be asked to link or evaluate a module that it is in the
//! middle of evaluating: it asserts against that in a debug build and corrupts the
//! module in a release one, and it does not say which those are. A `require` runs in
//! the middle of whatever called it, so this graph is evaluated here, one group of
//! modules that import each other at a time, what they import first. That is the order
//! the engine has too, and it tells at any moment which modules are running. A
//! `require` that would come back to one of them is `ERR_REQUIRE_CYCLE_MODULE`, as in
//! Node. It is also when a `CommonJS` file runs that is imported, just before what
//! imports it is linked, so that its exports have their names by then.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::rc::Rc;

use ferrijs_std::node::require_resolve::{self, Form, Found};
use ferrijs_std::utils::{native, value_module};
use rquickjs::loader::ImportAttributes;
use rquickjs::promise::PromiseState;
use rquickjs::{Ctx, Exception, JsLifetime, Module, Object, Promise, Value, qjs};
use rustc_hash::{FxHashMap, FxHashSet};

use super::require;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Module,
  CommonJs,
  Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Progress {
  Waiting,
  Running,
  /// Whatever came of it. The engine keeps the error of one that failed.
  Done,
}

struct Node {
  path: PathBuf,
  kind: Kind,
  /// The engine's, once it has been made, which then lives as long as the realm: a
  /// load that fails takes every node it added with it.
  module: Option<NonNull<qjs::JSModuleDef>>,
  imports: Vec<Rc<str>>,
  progress: Progress,
  /// Whether it waited for something as it ran, or for a module that did.
  waited: bool,
}

#[derive(Default)]
struct Graph {
  /// By the name the engine knows each by.
  nodes: RefCell<FxHashMap<Rc<str>, Node>>,
  names: RefCell<FxHashMap<PathBuf, Rc<str>>>,
  /// The `CommonJS` files that have run, whose `import()` is answered from here too.
  scripts: RefCell<FxHashSet<String>>,
  /// What the packages say of the `.js` files in each directory.
  packages: RefCell<FxHashMap<PathBuf, Option<bool>>>,
  /// What the load under way has added.
  added: RefCell<Vec<Rc<str>>>,
  /// How many loads have failed. The engine may hold on to modules of those, so what
  /// is loaded after goes by another name.
  failed: Cell<u32>,
}

#[derive(Clone)]
struct GraphUd(Rc<Graph>);

// SAFETY: the graph holds names, paths and addresses of modules, and no values.
#[allow(unsafe_code)]
unsafe impl JsLifetime<'_> for GraphUd {
  type Changed<'to> = GraphUd;
}

fn existing(ctx: &Ctx<'_>) -> Option<Rc<Graph>> {
  ctx.userdata::<GraphUd>().map(|graph| Rc::clone(&graph.0))
}

/// The realm's graph. With it `import()` comes through here, which the engine would
/// otherwise evaluate itself.
fn graph(ctx: &Ctx<'_>) -> Rc<Graph> {
  if let Some(graph) = existing(ctx) {
    return graph;
  }
  let graph = Rc::new(Graph::default());
  ferrijs_std::utils::userdata::keep(ctx, GraphUd(Rc::clone(&graph)));
  // SAFETY: the runtime of a live context, and a function that is there for good.
  #[allow(unsafe_code)]
  unsafe {
    let runtime = qjs::JS_GetRuntime(ctx.as_raw().as_ptr());
    qjs::JS_SetDynamicImportFunc(runtime, Some(import), std::ptr::null_mut());
  }
  graph
}

/// Remember that the `CommonJS` file `path` runs.
pub(super) fn note_script(ctx: &Ctx<'_>, path: &str) {
  graph(ctx).scripts.borrow_mut().insert(path.to_owned());
}

/// Whether the package of `path` says that its `.js` files are ES modules, or that they
/// are not.
pub(super) fn is_module_package(ctx: &Ctx<'_>, path: &Path) -> Option<bool> {
  let graph = graph(ctx);
  let directory = path.parent().unwrap_or(path);
  if let Some(known) = graph.packages.borrow().get(directory) {
    return *known;
  }
  let found = require_resolve::is_module_package(path);
  graph.packages.borrow_mut().insert(directory.to_path_buf(), found);
  found
}

fn coded(ctx: &Ctx<'_>, class: &str, code: &str, message: &str) -> rquickjs::Error {
  ferrijs_std::node::throw_error(ctx, class, Some(code), message)
}

fn cycle(ctx: &Ctx<'_>, path: &Path) -> rquickjs::Error {
  let message = format!("Cannot require() ES Module {} in a cycle.", path.display());
  coded(ctx, "Error", "ERR_REQUIRE_CYCLE_MODULE", &message)
}

impl Graph {
  /// The name `path` goes by, and a node for it where there is none.
  fn name(&self, ctx: &Ctx<'_>, path: &Path) -> rquickjs::Result<Rc<str>> {
    if let Some(name) = self.names.borrow().get(path) {
      return Ok(Rc::clone(name));
    }
    let extension = path.extension().and_then(|extension| extension.to_str()).unwrap_or("");
    let kind = match extension.to_ascii_lowercase().as_str() {
      "mjs" => Kind::Module,
      "cjs" => Kind::CommonJs,
      "json" => Kind::Json,
      "js" => match is_module_package(ctx, path) {
        Some(false) => Kind::CommonJs,
        None if require::is_commonjs(ctx, path) => Kind::CommonJs,
        Some(true) | None => Kind::Module,
      },
      _ => {
        let message = format!("Unknown file extension \".{extension}\" for {}", path.display());
        return Err(coded(ctx, "TypeError", "ERR_UNKNOWN_FILE_EXTENSION", &message));
      },
    };
    let mut name = url_of(path);
    if self.failed.get() > 0 {
      name = format!("{name}?{}", self.failed.get());
    }
    let name: Rc<str> = name.into();
    let node = Node {
      path: path.to_path_buf(),
      kind,
      module: None,
      imports: Vec::new(),
      progress: Progress::Waiting,
      waited: false,
    };
    self.nodes.borrow_mut().insert(Rc::clone(&name), node);
    self.names.borrow_mut().insert(path.to_path_buf(), Rc::clone(&name));
    self.added.borrow_mut().push(Rc::clone(&name));
    Ok(name)
  }

  fn module(&self, name: &str) -> Option<NonNull<qjs::JSModuleDef>> {
    self.nodes.borrow().get(name)?.module
  }

  fn set(&self, names: &[Rc<str>], progress: Progress) {
    let mut nodes = self.nodes.borrow_mut();
    for name in names {
      if let Some(node) = nodes.get_mut(name) {
        node.progress = progress;
      }
    }
  }

  fn progress(&self, name: &str) -> Progress {
    let nodes = self.nodes.borrow();
    nodes.get(name).map_or(Progress::Done, |node| node.progress)
  }

  /// Have the engine make `path` a module, and all that it imports.
  fn load(&self, ctx: &Ctx<'_>, path: &Path) -> rquickjs::Result<Rc<str>> {
    self.added.borrow_mut().clear();
    let made = self.name(ctx, path).and_then(|name| {
      if self.module(&name).is_none() {
        make(ctx, self, &name)?;
        resolve_imports(ctx, self, &name)?;
      }
      Ok(name)
    });
    let added = std::mem::take(&mut *self.added.borrow_mut());
    if made.is_err() {
      let mut nodes = self.nodes.borrow_mut();
      for name in added {
        if let Some(node) = nodes.remove(&name) {
          self.names.borrow_mut().remove(&node.path);
        }
      }
      self.failed.set(self.failed.get() + 1);
    }
    made
  }

  /// What has yet to run for `root` to, in groups that import each other, each after
  /// those it needs. A group starts with the member that was come to first.
  ///
  /// By Tarjan's algorithm, without recursion: how deep it goes is up to the files.
  fn order(&self, ctx: &Ctx<'_>, root: &Rc<str>) -> rquickjs::Result<Vec<Vec<Rc<str>>>> {
    struct Visit {
      name: Rc<str>,
      place: usize,
      next: usize,
    }
    let (mut groups, mut stack, mut path) = (Vec::new(), Vec::<Rc<str>>::new(), Vec::<Visit>::new());
    // The place each was come to in, and the first place it leads back to.
    let mut places: FxHashMap<Rc<str>, usize> = FxHashMap::default();
    let mut lowest: Vec<usize> = Vec::new();
    let mut settled: FxHashSet<Rc<str>> = FxHashSet::default();
    let mut coming = Some(Rc::clone(root));
    loop {
      if let Some(name) = coming.take() {
        match self.progress(&name) {
          Progress::Done => {},
          Progress::Running => return Err(self.cycle(ctx, &name)),
          Progress::Waiting => {
            if self.is_script_running(ctx, &name)? {
              return Err(self.cycle(ctx, &name));
            }
            let place = lowest.len();
            places.insert(Rc::clone(&name), place);
            lowest.push(place);
            stack.push(Rc::clone(&name));
            path.push(Visit { name, place, next: 0 });
          },
        }
      }
      let Some(visit) = path.last_mut() else {
        return Ok(groups);
      };
      let import = {
        let nodes = self.nodes.borrow();
        nodes
          .get(&visit.name)
          .and_then(|node| node.imports.get(visit.next).cloned())
      };
      if let Some(import) = import {
        visit.next += 1;
        match places.get(&import) {
          Some(_) if settled.contains(&import) => {},
          Some(&place) => lowest[visit.place] = lowest[visit.place].min(place),
          None => coming = Some(import),
        }
        continue;
      }
      let place = visit.place;
      path.pop();
      if let Some(before) = path.last() {
        lowest[before.place] = lowest[before.place].min(lowest[place]);
      }
      if lowest[place] == place {
        let start = stack
          .iter()
          .rposition(|name| places.get(name) == Some(&place))
          .unwrap_or(0);
        let group = stack.split_off(start);
        settled.extend(group.iter().cloned());
        groups.push(group);
      }
    }
  }

  fn cycle(&self, ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
    let path = self.nodes.borrow().get(name).map(|node| node.path.clone());
    cycle(ctx, &path.unwrap_or_default())
  }

  fn script(&self, name: &str) -> Option<PathBuf> {
    let nodes = self.nodes.borrow();
    let node = nodes.get(name).filter(|node| node.kind == Kind::CommonJs)?;
    Some(node.path.clone())
  }

  fn is_script_running(&self, ctx: &Ctx<'_>, name: &str) -> rquickjs::Result<bool> {
    match self.script(name) {
      Some(path) => require::is_loading(ctx, &path),
      None => Ok(false),
    }
  }

  /// Run what `root` needs and then itself, which the answer tells the end of.
  fn run<'js>(&self, ctx: &Ctx<'js>, root: &Rc<str>) -> rquickjs::Result<Promise<'js>> {
    for group in self.order(ctx, root)? {
      // One that ran before may have required this one itself.
      let Some(first) = group.first().filter(|name| self.progress(name) == Progress::Waiting) else {
        continue;
      };
      self.set(&group, Progress::Running);
      if let Some(path) = self.script(first)
        && let Err(error) = self.run_script(ctx, first, &path)
      {
        // Which starts over the next time it is asked for.
        self.set(&group, Progress::Waiting);
        return Err(error);
      }
      let ran = self.evaluate(ctx, first);
      self.set(&group, Progress::Done);
      let ran = ran?;
      match ran.state() {
        PromiseState::Resolved => {},
        PromiseState::Rejected => ran.result::<Value<'js>>().transpose().map(drop)?,
        // What imports it hears of an error too.
        PromiseState::Pending => {
          ignore_errors(&ran)?;
          let mut nodes = self.nodes.borrow_mut();
          for name in &group {
            if let Some(node) = nodes.get_mut(name) {
              node.waited = true;
            }
          }
        },
      }
    }
    self.evaluate(ctx, root)
  }

  /// Run an imported `CommonJS` file, for its module to export what that did.
  fn run_script(&self, ctx: &Ctx<'_>, name: &str, path: &Path) -> rquickjs::Result<()> {
    let exports = require::load_script(ctx, path)?;
    let Some(module) = self.module(name) else {
      return Err(missing(ctx, name));
    };
    // SAFETY: a live module of this context that `make` declared. Only what imports it
    // links it, and that comes later.
    #[allow(unsafe_code)]
    unsafe {
      let raw = ctx.as_raw().as_ptr();
      let exports = qjs::JS_DupValue(raw, exports.as_raw());
      value_module::give(raw, module.as_ptr(), exports, true, Some(value_module::COMMONJS));
    }
    Ok(())
  }

  /// Have the engine link and evaluate a module whose imports have been.
  fn evaluate<'js>(&self, ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Promise<'js>> {
    let Some(module) = self.module(name) else {
      return Err(missing(ctx, name));
    };
    // SAFETY: a live module of this context, a reference to which the engine takes. It
    // is not being evaluated: `order` refuses one that is.
    #[allow(unsafe_code)]
    let ran = unsafe {
      let raw = ctx.as_raw().as_ptr();
      let value = qjs::JS_MKPTR(qjs::JS_TAG_MODULE, module.as_ptr().cast());
      let ran = qjs::JS_EvalFunction(raw, qjs::JS_DupValue(raw, value));
      if qjs::JS_VALUE_GET_NORM_TAG(ran) == qjs::JS_TAG_EXCEPTION {
        return Err(rquickjs::Error::Exception);
      }
      Value::from_raw(ctx.clone(), ran)
    };
    ran.into_promise().ok_or(rquickjs::Error::Unknown)
  }

  fn namespace<'js>(&self, ctx: &Ctx<'js>, name: &str) -> rquickjs::Result<Object<'js>> {
    let Some(module) = self.module(name) else {
      return Err(missing(ctx, name));
    };
    // SAFETY: a live module of this context, which has been linked.
    #[allow(unsafe_code)]
    let namespace = unsafe {
      let raw = ctx.as_raw().as_ptr();
      let namespace = qjs::JS_GetModuleNamespace(raw, module.as_ptr());
      if qjs::JS_VALUE_GET_NORM_TAG(namespace) == qjs::JS_TAG_EXCEPTION {
        return Err(rquickjs::Error::Exception);
      }
      Value::from_raw(ctx.clone(), namespace)
    };
    namespace.into_object().ok_or(rquickjs::Error::Unknown)
  }
}

fn missing(ctx: &Ctx<'_>, name: &str) -> rquickjs::Error {
  Exception::throw_internal(ctx, &format!("{name} is not loaded"))
}

fn url_of(path: &Path) -> String {
  url::Url::from_file_path(path).map_or_else(|()| path.to_string_lossy().into_owned(), String::from)
}

fn ignore_errors(promise: &Promise<'_>) -> rquickjs::Result<()> {
  let nothing = native::native(promise.ctx(), "", 0, &[], |call| call.undefined())?;
  promise
    .catch()?
    .call((rquickjs::function::This(promise.clone()), nothing))
}

/// Have the engine make the module of a node.
fn make(ctx: &Ctx<'_>, graph: &Graph, name: &str) -> rquickjs::Result<()> {
  let node = graph
    .nodes
    .borrow()
    .get(name)
    .map(|node| (node.path.clone(), node.kind));
  let Some((path, kind)) = node else {
    return Err(missing(ctx, name));
  };
  let named = CString::new(name)?;
  let read = || {
    std::fs::read(&path)
      .map_err(|error| Exception::throw_message(ctx, &format!("failed to read {}: {error}", path.display())))
  };
  let raw = ctx.as_raw().as_ptr();
  let module = match kind {
    Kind::Module => compile(ctx, &named, read()?, &path)?,
    Kind::CommonJs => {
      // SAFETY: a live context and a name that outlives the call.
      #[allow(unsafe_code)]
      let module = unsafe { value_module::declare(raw, named.as_ptr()) };
      NonNull::new(module).ok_or(rquickjs::Error::Exception)?
    },
    Kind::Json => {
      let text = read()?;
      let value = ferrijs_std::json::parse(ctx, text.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&text))?;
      // SAFETY: as above, and the value is given a reference of its own.
      #[allow(unsafe_code)]
      unsafe {
        let module = NonNull::new(value_module::declare(raw, named.as_ptr())).ok_or(rquickjs::Error::Exception)?;
        let value = qjs::JS_DupValue(raw, value.as_raw());
        value_module::give(raw, module.as_ptr(), value, false, None);
        module
      }
    },
  };
  if let Some(node) = graph.nodes.borrow_mut().get_mut(name) {
    node.module = Some(module);
  }
  Ok(())
}

fn compile(
  ctx: &Ctx<'_>,
  name: &CStr,
  mut source: Vec<u8>,
  path: &Path,
) -> rquickjs::Result<NonNull<qjs::JSModuleDef>> {
  if source.starts_with(b"\xef\xbb\xbf") {
    source.drain(..3);
  }
  let has_meta = source.windows(11).any(|part| part == b"import.meta");
  let length = source.len();
  source.push(0);
  let raw = ctx.as_raw().as_ptr();
  let flags = qjs::JS_EVAL_TYPE_MODULE | qjs::JS_EVAL_FLAG_STRICT | qjs::JS_EVAL_FLAG_COMPILE_ONLY;
  // SAFETY: the source ends in the zero that the engine asks for, after `length`. The
  // module is kept by the context's own list, and the value is one more reference.
  #[allow(unsafe_code)]
  let module = unsafe {
    let made = qjs::JS_Eval(
      raw,
      source.as_ptr().cast(),
      length as _,
      name.as_ptr(),
      flags.cast_signed(),
    );
    if qjs::JS_VALUE_GET_NORM_TAG(made) == qjs::JS_TAG_EXCEPTION {
      return Err(rquickjs::Error::Exception);
    }
    let module: *mut qjs::JSModuleDef = qjs::JS_VALUE_GET_PTR(made).cast();
    qjs::JS_FreeValue(raw, made);
    NonNull::new(module).ok_or(rquickjs::Error::Unknown)?
  };
  if has_meta {
    // SAFETY: the module made above.
    #[allow(unsafe_code)]
    let meta = unsafe { Value::from_raw(ctx.clone(), qjs::JS_GetImportMeta(raw, module.as_ptr())) };
    if let Some(meta) = meta.as_object() {
      describe(meta, path)?;
    }
  }
  Ok(module)
}

/// Fill in `import.meta`.
fn describe(meta: &Object<'_>, path: &Path) -> rquickjs::Result<()> {
  let ctx = meta.ctx();
  let filename = path.to_string_lossy();
  meta.set("dirname", path.parent().unwrap_or(path).to_string_lossy().as_ref())?;
  meta.set("filename", filename.as_ref())?;
  meta.set("main", false)?;
  let filename = rquickjs::String::from_str(ctx.clone(), &filename)?.into_value();
  let resolve = native::native(ctx, "resolve", 1, &[filename], |call| {
    let (filename, specifier): (String, Value<'_>) = (call.held_as(0)?, call.arg(0));
    let ctx = call.ctx();
    let specifier: rquickjs::Coerced<String> = specifier.get()?;
    call.answer(match locate(ctx, Path::new(&filename), &specifier.0)? {
      Target::File(path) => url_of(&path),
      Target::Native(name) if name.starts_with("node:") => name,
      Target::Native(name) => format!("node:{name}"),
    })
  })?;
  meta.set("resolve", resolve)?;
  meta.set("url", url_of(path))
}

/// Resolve what a module imports. The engine does it as it compiles one, but not for a
/// module that was not compiled, and lets go of what it was not done for.
fn resolve_imports(ctx: &Ctx<'_>, graph: &Graph, name: &str) -> rquickjs::Result<()> {
  let Some(module) = graph.module(name) else {
    return Err(missing(ctx, name));
  };
  // SAFETY: a live module of this context.
  #[allow(unsafe_code)]
  let failed = unsafe {
    let value = qjs::JS_MKPTR(qjs::JS_TAG_MODULE, module.as_ptr().cast());
    qjs::JS_ResolveModule(ctx.as_raw().as_ptr(), value) < 0
  };
  if failed {
    Err(rquickjs::Error::Exception)
  } else {
    Ok(())
  }
}

enum Target {
  File(PathBuf),
  /// A module that the realm serves.
  Native(String),
}

/// What `specifier` names in the file `from`.
fn locate(ctx: &Ctx<'_>, from: &Path, specifier: &str) -> rquickjs::Result<Target> {
  let directory = from.parent().unwrap_or(from);
  let serves = |name: &str| require::serves(ctx, name);
  if serves(specifier) {
    return Ok(Target::Native(specifier.to_owned()));
  }
  let from_url = url::Url::parse(specifier)
    .ok()
    .filter(|url| url.scheme() == "file")
    .and_then(|url| url.to_file_path().ok());
  let found = match &from_url {
    Some(path) => require_resolve::find(directory, &path.to_string_lossy(), Form::Import),
    None => require_resolve::find(directory, specifier, Form::Import),
  };
  match found {
    Ok(Found::File(path)) => {
      require::admit(ctx, &path)?;
      Ok(Target::File(path))
    },
    Ok(Found::Named(name)) if serves(&name) => Ok(Target::Native(name)),
    _ => {
      let is_relative = specifier.starts_with(['.', '/']);
      let written = from_url.or_else(|| {
        let from = url::Url::from_file_path(from).ok().filter(|_| is_relative)?;
        from.join(specifier).ok()?.to_file_path().ok()
      });
      let what = match written {
        Some(path) => format!("module '{}'", path.display()),
        None => format!("package '{specifier}'"),
      };
      let message = format!("Cannot find {what} imported from {}", from.display());
      Err(coded(ctx, "Error", "ERR_MODULE_NOT_FOUND", &message))
    },
  }
}

/// Refuse a kind of import that is not for the file: the engine would take the two for
/// different modules.
fn check_type(ctx: &Ctx<'_>, path: &Path, asked: Option<&str>) -> rquickjs::Result<()> {
  let is_json = path
    .extension()
    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
  let shown = url_of(path);
  match asked {
    None if is_json => {
      let message = format!("Module \"{shown}\" needs an import attribute of \"type: json\"");
      Err(coded(ctx, "TypeError", "ERR_IMPORT_ATTRIBUTE_MISSING", &message))
    },
    Some("json") if is_json => Ok(()),
    None => Ok(()),
    Some(kind) => {
      let message = format!("Module \"{shown}\" is not of type \"{kind}\"");
      Err(coded(
        ctx,
        "TypeError",
        "ERR_IMPORT_ATTRIBUTE_TYPE_INCOMPATIBLE",
        &message,
      ))
    },
  }
}

/// What the module `base` imports by `name`, where `base` is one of this graph.
pub(super) fn resolve<'js>(
  ctx: &Ctx<'js>,
  base: &str,
  name: &str,
  attributes: Option<&ImportAttributes<'js>>,
) -> Option<rquickjs::Result<String>> {
  let graph = existing(ctx)?;
  let from = {
    let nodes = graph.nodes.borrow();
    nodes.get(base)?.path.clone()
  };
  let asked = attributes.map_or(Ok(None), ImportAttributes::get_type);
  Some(asked.and_then(|asked| match locate(ctx, &from, name)? {
    Target::Native(name) => Ok(name),
    Target::File(path) => {
      check_type(ctx, &path, asked.as_deref())?;
      let name = graph.name(ctx, &path)?;
      if let Some(node) = graph.nodes.borrow_mut().get_mut(base) {
        node.imports.push(Rc::clone(&name));
      }
      Ok(name.to_string())
    },
  }))
}

/// The module `name`, where it is one of this graph.
pub(super) fn load<'js>(ctx: &Ctx<'js>, name: &str) -> Option<rquickjs::Result<Module<'js>>> {
  // SAFETY: called with a live context, for a module that `make` has just made there.
  #[allow(unsafe_code)]
  unsafe extern "C" fn made(ctx: *mut qjs::JSContext, name: *const c_char) -> *mut qjs::JSModuleDef {
    let Some(ctx) = NonNull::new(ctx) else {
      return std::ptr::null_mut();
    };
    let (ctx, name) = unsafe { (Ctx::from_raw(ctx), CStr::from_ptr(name)) };
    let module = existing(&ctx).and_then(|graph| graph.module(name.to_str().ok()?));
    module.map_or(std::ptr::null_mut(), NonNull::as_ptr)
  }
  let graph = existing(ctx)?;
  if !graph.nodes.borrow().contains_key(name) {
    return None;
  }
  // SAFETY: `made` answers with a module of the context it is given.
  #[allow(unsafe_code)]
  Some(make(ctx, &graph, name).and_then(|()| unsafe { Module::from_load_fn(ctx.clone(), name, made) }))
}

/// What a `require` of the ES module at `path` answers.
pub(super) fn require<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Value<'js>> {
  let graph = graph(ctx);
  let name = graph.load(ctx, path)?;
  let ran = graph.run(ctx, &name)?;
  if let Some(Err(error)) = ran.result::<Value<'js>>() {
    return Err(error);
  }
  // Also once it is over, or it would depend on when it is asked for.
  if graph.nodes.borrow().get(&name).is_some_and(|node| node.waited) {
    let message = "require() cannot be used on an ESM graph with top-level await. Use import() instead.";
    return Err(coded(ctx, "Error", "ERR_REQUIRE_ASYNC_MODULE", message));
  }
  super::cjs::as_required(ctx, graph.namespace(ctx, &name)?)
}

/// Run the file at `path` as the program that a realm is for. The promise is kept when it
/// has run to its end.
pub(crate) fn run_file<'js>(ctx: &Ctx<'js>, path: &Path) -> rquickjs::Result<Promise<'js>> {
  if !path.is_file() {
    return Err(require::not_found(ctx, &path.to_string_lossy()));
  }
  require::admit(ctx, path)?;
  let graph = graph(ctx);
  let name = graph.load(ctx, path)?;
  graph.run(ctx, &name)
}

/// `import(specifier)` in the file `base`, where that is of this graph and the specifier
/// is a file: a promise of the namespace.
fn import_from<'js>(
  ctx: &Ctx<'js>,
  base: &str,
  specifier: &str,
  attributes: &Value<'js>,
) -> rquickjs::Result<Option<Promise<'js>>> {
  let Some(graph) = existing(ctx) else {
    return Ok(None);
  };
  let from = match graph.nodes.borrow().get(base) {
    Some(node) => node.path.clone(),
    None if graph.scripts.borrow().contains(base) => PathBuf::from(base),
    None => return Ok(None),
  };
  let Target::File(path) = locate(ctx, &from, specifier)? else {
    return Ok(None);
  };
  let asked = match attributes.as_object() {
    Some(attributes) => attributes.get::<_, Option<String>>("type")?,
    None => None,
  };
  check_type(ctx, &path, asked.as_deref())?;
  let name = graph.load(ctx, &path)?;
  let ran = graph.run(ctx, &name)?;
  let namespace = graph.namespace(ctx, &name)?.into_value();
  let answer = native::native(ctx, "", 0, &[namespace], |call| call.held_as(0))?;
  ran
    .then()?
    .call((rquickjs::function::This(ran.clone()), answer))
    .map(Some)
}

/// Every `import()` of a realm with a graph.
///
/// # Safety
///
/// For the engine to call, which passes live strings and values, and a token that is
/// this function's to give back.
#[allow(unsafe_code)]
unsafe extern "C" fn import(
  raw: *mut qjs::JSContext,
  base: *const c_char,
  specifier: *const c_char,
  token: qjs::JSValue,
  attributes: qjs::JSValue,
  _: *mut c_void,
) {
  let Some(live) = NonNull::new(raw) else {
    return;
  };
  // SAFETY: as the engine promises. `JS_FinishDynamicImport` takes the references it is
  // passed, one of each of which is made for it here.
  unsafe {
    let ctx = Ctx::from_raw(live);
    let given = Value::from_raw(ctx.clone(), qjs::JS_DupValue(raw, attributes));
    let ours = catch_unwind(AssertUnwindSafe(|| {
      let (base, specifier) = (CStr::from_ptr(base).to_str()?, CStr::from_ptr(specifier).to_str()?);
      import_from(&ctx, base, specifier, &given)
    }))
    .unwrap_or_else(|_| Err(Exception::throw_internal(&ctx, "an import panicked")));
    let promise = match ours {
      Ok(Some(promise)) => qjs::JS_DupValue(raw, promise.as_raw()),
      Ok(None) => qjs::JS_LoadModule(raw, base, specifier, attributes),
      Err(error) => {
        if !error.is_exception() {
          let _ = rquickjs::CaughtError::from_error(&ctx, error).throw(&ctx);
        }
        qjs::JS_EXCEPTION
      },
    };
    let error = if qjs::JS_VALUE_GET_NORM_TAG(promise) == qjs::JS_TAG_EXCEPTION {
      qjs::JS_GetException(raw)
    } else {
      qjs::JS_UNDEFINED
    };
    qjs::JS_FinishDynamicImport(raw, token, promise, error);
  }
}
