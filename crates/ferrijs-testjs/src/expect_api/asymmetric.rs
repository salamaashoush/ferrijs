use super::extend::{
  EXPECT_TABLE, matcher_context, matcher_table, matcher_tables, parse_matcher_result, push_onto,
  refresh_cached_table_names, store_cached_table_names,
};
use super::{
  Arc, Array, Class, Ctx, Duration, ExpectJs, Function, IntoJs, JsLive, LiveValue, Object, Opt, Value, build_expect,
  custom_message, define_accessor, define_hidden, install_user_matchers, live, make_asymmetric, make_poll_fn,
  table_names, type_error,
};

pub(super) fn create_expect<'js>(
  ctx: &Ctx<'js>,
  meta: &ferrijs_expect::ExpectMeta<()>,
  table: u32,
) -> rquickjs::Result<Function<'js>> {
  let call_meta = meta.clone();
  let expect_fn = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, value: Value<'js>, message: Opt<Value<'js>>| -> rquickjs::Result<Value<'js>> {
      let mut inst = build_expect(&ctx, value);
      inst.message = custom_message(message.0.as_ref())?.or_else(|| call_meta.message.clone());
      inst.is_soft = call_meta.is_soft;
      if let Some(timeout) = call_meta.timeout {
        inst.timeout = timeout;
      }
      inst.matcher_table = table;
      // Read the names off the table, not off the captured meta: an
      // `expect.extend({...})` whose result was discarded publishes its
      // new names by mutating the table this expect already points at
      // (Playwright's legacy behavior).
      let names = table_names(&ctx, table)?;
      let has_custom = !names.is_empty();
      inst.matcher_names = names;
      let val = Class::instance(ctx.clone(), inst)?.into_value();
      if has_custom {
        install_user_matchers(&ctx, &val)?;
      }
      Ok(val)
    },
  )?;
  expect_fn.set_name("expect")?;

  // expect.not.<asym>(...) — wraps an asymmetric matcher in a NOT
  // tag. Mirrors Jest's `expect.not.objectContaining` etc. The wrappers
  // resolve `expect.<name>` from globals at call time (see the no-capture
  // rule below).
  let not_obj = Object::new(ctx.clone())?;
  install_not_asym(ctx, &not_obj, "any")?;
  install_not_asym(ctx, &not_obj, "anything")?;
  install_not_asym(ctx, &not_obj, "arrayContaining")?;
  install_not_asym(ctx, &not_obj, "objectContaining")?;
  install_not_asym(ctx, &not_obj, "stringContaining")?;
  install_not_asym(ctx, &not_obj, "stringMatching")?;
  install_not_asym(ctx, &not_obj, "closeTo")?;
  install_not_asym(ctx, &not_obj, "arrayOf")?;

  // Attach the helpers to expect()'s own properties.
  let expect_obj = expect_fn
    .as_object()
    .ok_or_else(|| type_error(ctx, "expect.install: expect Function has no object representation"))?;
  expect_obj.set("poll", make_poll_fn(ctx, meta)?)?;
  install_asymmetric_factories(ctx, expect_obj)?;
  expect_obj.set("not", not_obj.clone())?;
  // Playwright publishes every custom matcher as an asymmetric one too
  // (`buildCustomAsymmetricMatcher`), so `expect.toBeX()` can stand in
  // for a value inside `toEqual`.
  for name in table_names(ctx, table)?.iter() {
    install_custom_asym(ctx, expect_obj, &not_obj, name)?;
  }
  install_expect_meta(ctx, expect_obj, meta, table)?;
  Ok(expect_fn)
}

/// `expect.arrayContaining(sample)` or the one of objects: what it takes, its name and
/// the place its sample is kept in.
fn containing<'js>(
  ctx: &Ctx<'js>,
  [kind, class, place]: [&'static str; 3],
  sample: Value<'js>,
  is_right: bool,
) -> rquickjs::Result<Object<'js>> {
  if !is_right {
    let given = type_name(&sample);
    let message = format!("You must provide an {kind} to {class}, not '{given}'.");
    return Err(type_error(ctx, message));
  }
  let made = Object::new(ctx.clone())?;
  made.set(place, sample)?;
  let tag = if kind == "array" {
    "arrayContaining"
  } else {
    "objectContaining"
  };
  make_asymmetric(ctx, tag, made)
}

pub(super) fn install_asymmetric_factories<'js>(ctx: &Ctx<'js>, target: &Object<'js>) -> rquickjs::Result<()> {
  let any_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, ctor: Opt<Value<'js>>| -> rquickjs::Result<Object<'js>> {
      let ctor = ctor.0.unwrap_or_else(|| Value::new_undefined(ctx.clone()));
      let class = ctor.as_function().ok_or_else(|| {
        type_error(
          &ctx,
          "any() expects to be passed a constructor function. Please pass one or use anything() to match any object.",
        )
      })?;
      make_asymmetric(&ctx, "any", live::any_of(&ctx, class)?)
    },
  )?;
  let anything_fn = Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Object<'js>> {
    make_asymmetric(&ctx, "anything", Object::new(ctx.clone())?)
  })?;
  let array_containing_fn = Function::new(ctx.clone(), |ctx: Ctx<'js>, items: Value<'js>| {
    let is_right = items.is_array();
    containing(&ctx, ["array", "ArrayContaining", "items"], items, is_right)
  })?;
  let object_containing_fn = Function::new(ctx.clone(), |ctx: Ctx<'js>, subset: Value<'js>| {
    let is_right = subset.is_object();
    containing(&ctx, ["object", "ObjectContaining", "subset"], subset, is_right)
  })?;
  let string_containing_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, s: String| -> rquickjs::Result<Object<'js>> {
      let obj = Object::new(ctx.clone())?;
      obj.set("substring", s)?;
      make_asymmetric(&ctx, "stringContaining", obj)
    },
  )?;
  let string_matching_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, pat: Value<'js>| -> rquickjs::Result<Object<'js>> {
      let obj = Object::new(ctx.clone())?;
      if let Some(s) = pat.as_string() {
        // `new RegExp(sample)`, which throws for one that is none.
        let class: rquickjs::function::Constructor<'js> = ctx.globals().get("RegExp")?;
        class.construct::<_, Value<'js>>((s.clone(),))?;
        obj.set("regex", s.to_string()?)?;
      } else if let Some(re_obj) = pat.as_object() {
        let source = re_obj.get::<_, rquickjs::Value<'js>>("source")?;
        let flags = re_obj
          .get::<_, rquickjs::Value<'js>>("flags")
          .unwrap_or_else(|_| Value::new_undefined(ctx.clone()));
        if let Some(s) = source.as_string() {
          obj.set("regex", s.to_string()?)?;
        }
        if let Some(f) = flags.as_string() {
          obj.set("flags", f.to_string()?)?;
        }
      } else {
        return Err(type_error(&ctx, "expect.stringMatching expects a string or RegExp"));
      }
      make_asymmetric(&ctx, "stringMatching", obj)
    },
  )?;
  // Playwright: `expect.arrayOf(sample)` — an array whose EVERY item
  // matches (`expectLibrary.ts:335`).
  let array_of_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, sample: Value<'js>| -> rquickjs::Result<Object<'js>> {
      let obj = Object::new(ctx.clone())?;
      obj.set("sample", sample)?;
      make_asymmetric(&ctx, "arrayOf", obj)
    },
  )?;
  let close_to_fn = Function::new(
    ctx.clone(),
    |ctx: Ctx<'js>, value: Value<'js>, digits: Opt<i32>| -> rquickjs::Result<Object<'js>> {
      let value = value
        .as_number()
        .ok_or_else(|| crate::convert::throw_named(&ctx, "Error", "Expected is not a Number"))?;
      let obj = Object::new(ctx.clone())?;
      obj.set("value", value)?;
      obj.set("digits", digits.0.unwrap_or(2))?;
      make_asymmetric(&ctx, "closeTo", obj)
    },
  )?;

  target.set("any", any_fn)?;
  target.set("anything", anything_fn)?;
  target.set("arrayContaining", array_containing_fn)?;
  target.set("objectContaining", object_containing_fn)?;
  target.set("stringContaining", string_containing_fn)?;
  target.set("stringMatching", string_matching_fn)?;
  target.set("closeTo", close_to_fn)?;
  target.set("arrayOf", array_of_fn)?;
  Ok(())
}

/// `extend` / `configure` / `getState` / `soft`, plus the hidden state
/// `mergeExpects` reads back off another expect.
pub(super) fn install_expect_meta<'js>(
  ctx: &Ctx<'js>,
  expect_obj: &Object<'js>,
  meta: &ferrijs_expect::ExpectMeta<()>,
  table: u32,
) -> rquickjs::Result<()> {
  define_hidden(ctx, expect_obj, EXPECT_TABLE, table.into_js(ctx)?)?;

  let extend_meta = meta.clone();
  let extend = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, matchers: Value<'js>| -> rquickjs::Result<Function<'js>> {
      let Some(additions) = matchers.as_object() else {
        return Err(crate::convert::throw_named(
          &ctx,
          "TypeError",
          ferrijs_expect::not_a_matcher_message("matchers", &type_name(&matchers)),
        ));
      };
      extend_expect(&ctx, &extend_meta, table, additions)
    },
  )?;
  expect_obj.set("extend", extend)?;

  let configure_meta = meta.clone();
  let configure = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, config: Opt<Value<'js>>| -> rquickjs::Result<Function<'js>> {
      let cfg = parse_configure(&ctx, config.0.as_ref())?;
      create_expect(&ctx, &configure_meta.configure(&cfg), table)
    },
  )?;
  expect_obj.set("configure", configure)?;

  // Jest compatibility: Playwright answers an empty state object.
  let get_state = Function::new(ctx.clone(), |ctx: Ctx<'js>| -> rquickjs::Result<Object<'js>> {
    Object::new(ctx.clone())
  })?;
  expect_obj.set("getState", get_state)?;

  // `expect.soft` is a getter returning an Expect, so `expect.soft(x)`
  // and `expect.soft.poll(...)` are both the soft expect. An already
  // soft expect answers itself.
  let soft_meta = meta.clone();
  let soft_getter = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, this: rquickjs::function::This<Value<'js>>| -> rquickjs::Result<Value<'js>> {
      if soft_meta.is_soft {
        return Ok(this.0);
      }
      Ok(create_expect(&ctx, &soft_meta.softened(), table)?.into_value())
    },
  )?;
  define_accessor(ctx, expect_obj.as_value(), "soft", soft_getter)?;
  Ok(())
}

fn type_name(value: &Value<'_>) -> String {
  JsLive::new(value.ctx(), value.clone()).js_type().name().to_string()
}

/// `expect.configure({ message?, timeout?, soft? })` — presence is what
/// decides, so a key given as `undefined` CLEARS rather than keeps.
fn parse_configure<'js>(
  ctx: &Ctx<'js>,
  config: Option<&Value<'js>>,
) -> rquickjs::Result<ferrijs_expect::ExpectConfigure> {
  let mut out = ferrijs_expect::ExpectConfigure::default();
  let Some(obj) = config.and_then(Value::as_object) else {
    return Ok(out);
  };
  let _ = ctx;
  if obj.contains_key("message").unwrap_or(false) {
    let v: Value<'js> = obj.get("message")?;
    out.message = ferrijs_expect::Setting::from_optional(true, v.as_string().and_then(|s| s.to_string().ok()));
  }
  if obj.contains_key("timeout").unwrap_or(false) {
    let v: Value<'js> = obj.get("timeout")?;
    out.timeout = ferrijs_expect::Setting::from_optional(
      true,
      v.as_number()
        .map(|ms| Duration::from_millis(crate::convert::f64_to_u64(ms))),
    );
  }
  if obj.contains_key("soft").unwrap_or(false) {
    let v: Value<'js> = obj.get("soft")?;
    out.soft = Some(v.as_bool().unwrap_or(false));
  }
  Ok(out)
}

/// The body of `expect.extend`, both halves of it.
fn extend_expect<'js>(
  ctx: &Ctx<'js>,
  meta: &ferrijs_expect::ExpectMeta<()>,
  table: u32,
  additions: &Object<'js>,
) -> rquickjs::Result<Function<'js>> {
  let mut names = Vec::new();
  for entry in additions.props::<String, Value<'js>>() {
    let (name, value) = entry?;
    if !value.is_function() {
      return Err(crate::convert::throw_named(
        ctx,
        "TypeError",
        ferrijs_expect::not_a_matcher_message(&name, &type_name(&value)),
      ));
    }
    names.push((name, value));
  }

  // Playwright's legacy half: a NON-builtin name also lands on the
  // expect `extend` was called on, so `expect.extend({...})` works
  // without capturing the return value. A built-in name is only
  // shadowed on the expect this returns.
  let current = matcher_table(ctx, table)?;
  let mut mutated_current = false;
  for (name, value) in &names {
    if !ferrijs_expect::is_builtin_matcher(name) {
      current.set(name.as_str(), value.clone())?;
      mutated_current = true;
    }
  }
  if mutated_current {
    refresh_cached_table_names(ctx, table, &current)?;
  }

  // The returned expect gets its own table carrying everything.
  let next = Object::new(ctx.clone())?;
  for entry in current.props::<String, Value<'js>>() {
    let (name, value) = entry?;
    next.set(name, value)?;
  }
  for (name, value) in &names {
    next.set(name.as_str(), value.clone())?;
  }
  let index = push_onto(ctx, &matcher_tables(ctx)?, next.clone().into_value())?;
  let mut published: Vec<(String, ())> = Vec::new();
  let mut next_names: Vec<String> = Vec::new();
  for entry in next.props::<String, Value<'js>>() {
    let key = entry?.0;
    next_names.push(key.clone());
    published.push((key, ()));
  }
  store_cached_table_names(ctx, index, Arc::from(next_names));
  create_expect(ctx, &meta.extended(published), index)
}

// A native closure must NEVER capture a live JS value (`Function`,
// `Object`, `Value`, or a `Persistent` of one): the value owns a `Ctx`
// (a JSContext refcount), so a JS object holding such a closure forms a
// cross-language reference cycle QuickJS's GC cannot trace. The cycle
// survives until `JS_FreeRuntime`, which then aborts on its
// `gc_obj_list` assertion when the session VM is dropped. Closures here
// re-resolve what they need at call time instead (globals lookup /
// `This`).

/// `expect.<name>(...args)` and `expect.not.<name>(...args)` for a
/// matcher registered through `expect.extend`. The tag carries the name
/// and the arguments; the body runs later, through the evaluator the
/// structural matchers install.
pub(super) fn install_custom_asym<'js>(
  ctx: &Ctx<'js>,
  expect_obj: &Object<'js>,
  not_obj: &Object<'js>,
  name: &str,
) -> rquickjs::Result<()> {
  let owned = name.to_string();
  let positive = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: rquickjs::function::Rest<Value<'js>>| -> rquickjs::Result<Object<'js>> {
      custom_asym_tag(&ctx, &owned, args.0)
    },
  )?;
  expect_obj.set(name, positive)?;
  let owned = name.to_string();
  let inverse = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: rquickjs::function::Rest<Value<'js>>| -> rquickjs::Result<Object<'js>> {
      let inner = custom_asym_tag(&ctx, &owned, args.0)?;
      let wrapper = Object::new(ctx.clone())?;
      wrapper.set("inner", inner)?;
      make_asymmetric(&ctx, "not", wrapper)
    },
  )?;
  not_obj.set(name, inverse)?;
  Ok(())
}

fn custom_asym_tag<'js>(ctx: &Ctx<'js>, name: &str, args: Vec<Value<'js>>) -> rquickjs::Result<Object<'js>> {
  let obj = Object::new(ctx.clone())?;
  obj.set("name", name)?;
  let arr = Array::new(ctx.clone())?;
  for (i, arg) in args.into_iter().enumerate() {
    arr.set(i, arg)?;
  }
  obj.set("args", arr)?;
  make_asymmetric(ctx, "custom", obj)
}

/// Runs a custom matcher as an asymmetric one, mid-comparison, on the
/// values that are being compared.
pub(super) struct TableEvaluator<'a, 'js> {
  ctx: &'a Ctx<'js>,
  table: u32,
  timeout: Duration,
}

impl<'js> ferrijs_expect::CustomAsymmetric<JsLive<'_, 'js>> for TableEvaluator<'_, 'js> {
  fn matches(&self, name: &str, args: &[JsLive<'_, 'js>], actual: &JsLive<'_, 'js>) -> bool {
    let run = || -> rquickjs::Result<bool> {
      let body: Function<'_> = matcher_table(self.ctx, self.table)?.get(name)?;
      let cx = ferrijs_expect::MatcherContext {
        is_not: false,
        is_soft: false,
        promise: None,
        timeout: self.timeout,
        custom_message: None,
      };
      let call_args: Vec<_> = std::iter::once(actual).chain(args).map(JsLive::value).collect();
      let outcome: Value<'_> = body.call((
        rquickjs::function::This(matcher_context(self.ctx, name, &cx)?),
        rquickjs::function::Rest(call_args),
      ))?;
      if outcome.as_promise().is_some() {
        // An asymmetric matcher is used mid-comparison, where there is
        // nothing to await into — jest's `asymmetricMatch` is sync too.
        return Err(crate::convert::throw_named(
          self.ctx,
          "TypeError",
          format!("expect.{name}() is asynchronous and cannot be used as an asymmetric matcher"),
        ));
      }
      Ok(parse_matcher_result(self.ctx, name, &outcome)?.pass)
    };
    run().unwrap_or_else(|_| {
      // The comparison has no way to carry an error; the pending
      // exception must still be cleared or it leaks into the next call.
      let _ = self.ctx.catch();
      false
    })
  }
}

impl ExpectJs {
  /// This assertion's custom matchers, ready to answer as asymmetric
  /// ones inside a structural comparison.
  pub(super) fn evaluator<'a, 'js>(&self, ctx: &'a Ctx<'js>) -> Option<TableEvaluator<'a, 'js>> {
    (!self.matcher_names.is_empty()).then_some(TableEvaluator {
      ctx,
      table: self.matcher_table,
      timeout: self.timeout,
    })
  }
}

pub(super) fn install_not_asym<'js>(ctx: &Ctx<'js>, not_obj: &Object<'js>, name: &'static str) -> rquickjs::Result<()> {
  let wrapped = Function::new(
    ctx.clone(),
    move |ctx: Ctx<'js>, args: rquickjs::function::Rest<Value<'js>>| -> rquickjs::Result<Object<'js>> {
      let expect_obj: Object<'js> = ctx.globals().get("expect")?;
      let inner: Function<'js> = expect_obj.get(name)?;
      let inner_obj: Object<'js> = inner.call((rquickjs::function::Rest(args.0),))?;
      let wrapper = Object::new(ctx.clone())?;
      wrapper.set("inner", inner_obj)?;
      make_asymmetric(&ctx, "not", wrapper)
    },
  )?;
  not_obj.set(name, wrapped)?;
  Ok(())
}
