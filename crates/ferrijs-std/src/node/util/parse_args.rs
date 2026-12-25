//! `util.parseArgs`, after Node 27's `internal/util/parse_args`.

use std::collections::VecDeque;

use rquickjs::{Array, Ctx, Object, Result, Value};

use crate::node::render::text_of;
use crate::node::{check, coded};
use crate::utils::native::Call;
use crate::utils::raw::{Name, Ref};

/// An option as it is described.
struct Known<'js> {
  name: String,
  takes_value: bool,
  short: Option<String>,
  multiple: bool,
  default: Value<'js>,
}

enum Token {
  Option {
    name: String,
    raw_name: String,
    index: usize,
    value: Option<String>,
    /// Whether the value came in the same argument; `None` where there is none.
    inline: Option<bool>,
  },
  Positional {
    index: usize,
    value: String,
  },
  Terminator {
    index: usize,
  },
}

fn own<'js>(object: &Object<'js>, name: &str) -> Result<Value<'js>> {
  if has_own(object, name)? {
    object.get(name)
  } else {
    Ok(Value::new_undefined(object.ctx().clone()))
  }
}

fn has_own(object: &Object<'_>, name: &str) -> Result<bool> {
  let name = Name::new(object.ctx(), name)?;
  Ok(Ref::of(object.as_value()).own(name.id())?.is_some())
}

fn string_or_booleans(ctx: &Ctx<'_>, value: &Value<'_>, name: &str, text: bool, many: bool) -> Result<()> {
  let one = |value: &Value<'_>, name: &str| {
    if text {
      check::string(ctx, value, name)
    } else {
      check::boolean(ctx, value, name).map(|_| ())
    }
  };
  if !many {
    return one(value, name);
  }
  let Some(items) = value.as_array() else {
    return Err(check::invalid_type(ctx, name, "an instance of Array", value));
  };
  for (at, item) in items.iter::<Value<'_>>().enumerate() {
    one(&item?, &format!("{name}[{at}]"))?;
  }
  Ok(())
}

fn describe<'js>(ctx: &Ctx<'js>, options: &Object<'js>) -> Result<Vec<Known<'js>>> {
  let mut known = Vec::new();
  for entry in options.props::<String, Value<'js>>() {
    let (name, config) = entry?;
    let path = format!("options.{name}");
    let config = check::object(ctx, &config, &path)?;
    let kind = own(&config, "type")?;
    let kind_text = if kind.is_string() {
      text_of(&kind)?
    } else {
      String::new()
    };
    let takes_value = match kind_text.as_str() {
      "string" => true,
      "boolean" => false,
      _ => {
        return Err(check::invalid_type(
          ctx,
          &format!("{path}.type"),
          "('string|boolean')",
          &kind,
        ));
      },
    };
    let mut short = None;
    if has_own(&config, "short")? {
      let given: Value<'js> = config.get("short")?;
      let path = format!("{path}.short");
      check::string(ctx, &given, &path)?;
      let text = text_of(&given)?;
      if text.encode_utf16().count() != 1 {
        let reason = "must be a single character";
        return Err(check::invalid_value(ctx, "TypeError", &path, &given, reason));
      }
      short = Some(text);
    }
    let mut multiple = false;
    if has_own(&config, "multiple")? {
      multiple = check::boolean(ctx, &config.get("multiple")?, &format!("{path}.multiple"))?;
    }
    let default = own(&config, "default")?;
    if !default.is_undefined() {
      string_or_booleans(ctx, &default, &format!("{path}.default"), takes_value, multiple)?;
    }
    known.push(Known {
      name,
      takes_value,
      short,
      multiple,
      default,
    });
  }
  Ok(known)
}

/// What the options are, by either name.
struct Options<'a, 'js>(&'a [Known<'js>]);

impl<'a, 'js> Options<'a, 'js> {
  fn get(&self, name: &str) -> Option<&'a Known<'js>> {
    self.0.iter().find(|known| known.name == name)
  }

  fn long(&self, short: &str) -> String {
    self
      .0
      .iter()
      .find(|known| known.short.as_deref() == Some(short))
      .map_or_else(|| short.to_owned(), |known| known.name.clone())
  }

  fn takes_value(&self, name: &str) -> bool {
    self.get(name).is_some_and(|known| known.takes_value)
  }
}

fn tokens(args: Vec<String>, options: &Options<'_, '_>) -> Vec<Token> {
  let mut found = Vec::new();
  let mut rest = VecDeque::from(args);
  let mut next_index = 0;
  let mut in_group = 0;
  while let Some(arg) = rest.pop_front() {
    if in_group > 0 {
      in_group -= 1;
    } else {
      next_index += 1;
    }
    let index = next_index - 1;
    if arg == "--" {
      found.push(Token::Terminator { index });
      for value in rest.drain(..) {
        found.push(Token::Positional {
          index: next_index,
          value,
        });
        next_index += 1;
      }
      break;
    }
    // `--name`, `--name=value` or `-n`, whose value may be the next argument.
    let mut alone = |name: String, raw_name: String, rest: &mut VecDeque<String>| {
      let value = if options.takes_value(&name) {
        rest.pop_front()
      } else {
        None
      };
      let inline = value.as_ref().map(|_| false);
      if value.is_some() {
        next_index += 1;
      }
      found.push(Token::Option {
        name,
        raw_name,
        index,
        value,
        inline,
      });
    };
    if let Some(long) = arg.strip_prefix("--") {
      // The name is at least a character long, so `--=x` is all name.
      let equals = long
        .char_indices()
        .nth(1)
        .and_then(|(start, _)| long[start..].find('=').map(|at| start + at));
      if let Some(equals) = equals {
        found.push(Token::Option {
          name: long[..equals].to_owned(),
          raw_name: format!("--{}", &long[..equals]),
          index,
          value: Some(long[equals + 1..].to_owned()),
          inline: Some(true),
        });
      } else {
        alone(long.to_owned(), arg.clone(), &mut rest);
      }
      continue;
    }
    let Some(shorts) = arg.strip_prefix('-').filter(|shorts| !shorts.is_empty()) else {
      found.push(Token::Positional { index, value: arg });
      continue;
    };
    let first: String = shorts.chars().take(1).collect();
    if first.len() == shorts.len() {
      alone(options.long(&first), arg.clone(), &mut rest);
      continue;
    }
    if options.takes_value(&options.long(&first)) {
      found.push(Token::Option {
        name: options.long(&first),
        raw_name: format!("-{first}"),
        index,
        value: Some(shorts[first.len()..].to_owned()),
        inline: Some(true),
      });
      continue;
    }
    // Several in one, of which one that takes a value has the rest for it.
    let mut group = Vec::new();
    for (at, short) in shorts.char_indices() {
      let short = short.to_string();
      if options.takes_value(&options.long(&short)) && at + short.len() < shorts.len() {
        group.push(format!("-{}", &shorts[at..]));
        break;
      }
      group.push(format!("-{short}"));
    }
    in_group = group.len();
    for expanded in group.into_iter().rev() {
      rest.push_front(expanded);
    }
  }
  found
}

struct Rules {
  strict: bool,
  positionals: bool,
  negative: bool,
}

fn unknown(ctx: &Ctx<'_>, option: &str, positionals: bool) -> rquickjs::Error {
  let mut message = format!("Unknown option '{option}'");
  if positionals && option.starts_with('-') {
    message = format!(
      "{message}. To specify a positional argument starting with a '-', place it at the end of the command after '--', \
       as in '-- \"{option}\""
    );
  }
  coded(ctx, "TypeError", "ERR_PARSE_ARGS_UNKNOWN_OPTION", &message)
}

fn check_usage(
  ctx: &Ctx<'_>,
  options: &Options<'_, '_>,
  rules: &Rules,
  name: &str,
  raw_name: &str,
  value: Option<&str>,
  inline: Option<bool>,
) -> Result<()> {
  let invalid = |message: &str| coded(ctx, "TypeError", "ERR_PARSE_ARGS_INVALID_OPTION_VALUE", message);
  let known = options
    .get(name)
    .or_else(|| {
      let negated = name.strip_prefix("no-").filter(|_| rules.negative)?;
      options.get(negated).filter(|known| !known.takes_value)
    })
    .ok_or_else(|| unknown(ctx, raw_name, rules.positionals))?;
  let shown = match &known.short {
    Some(short) => format!("-{short}, --{}", known.name),
    None => format!("--{}", known.name),
  };
  if known.takes_value && value.is_none() {
    return Err(invalid(&format!("Option '{shown} <value>' argument missing")));
  }
  if !known.takes_value && value.is_some() {
    return Err(invalid(&format!("Option '{shown}' does not take an argument")));
  }
  if inline != Some(true) && value.is_some_and(|value| value.len() > 1 && value.starts_with('-')) {
    let example = if raw_name.starts_with("--") {
      format!("'{raw_name}=-XYZ'")
    } else {
      format!("'--{name}=-XYZ' or '{raw_name}-XYZ'")
    };
    return Err(invalid(&format!(
      "Option '{raw_name}' argument is ambiguous.\nDid you forget to specify the option argument for '{raw_name}'?\nTo \
       specify an option argument starting with a dash use {example}."
    )));
  }
  Ok(())
}

fn store<'js>(values: &Object<'js>, name: &str, value: Value<'js>, multiple: bool) -> Result<()> {
  if name == "__proto__" {
    return Ok(());
  }
  if !multiple {
    return values.set(name, value);
  }
  let list: Array<'js> = if let Some(list) = values.get::<_, Option<Array<'js>>>(name)? {
    list
  } else {
    let list = Array::new(values.ctx().clone())?;
    values.set(name, list.clone())?;
    list
  };
  list.set(list.len(), value)
}

fn shown<'js>(ctx: &Ctx<'js>, tokens: &[Token]) -> Result<Array<'js>> {
  let list = Array::new(ctx.clone())?;
  for (at, token) in tokens.iter().enumerate() {
    let object = Object::new(ctx.clone())?;
    match token {
      Token::Option {
        name,
        raw_name,
        index,
        value,
        inline,
      } => {
        object.set("kind", "option")?;
        object.set("name", name.as_str())?;
        object.set("rawName", raw_name.as_str())?;
        object.set("index", *index)?;
        object.set("value", value.as_deref())?;
        object.set("inlineValue", *inline)?;
      },
      Token::Positional { index, value } => {
        object.set("kind", "positional")?;
        object.set("index", *index)?;
        object.set("value", value.as_str())?;
      },
      Token::Terminator { index } => {
        object.set("kind", "option-terminator")?;
        object.set("index", *index)?;
      },
    }
    list.set(at, object)?;
  }
  Ok(list)
}

/// The arguments of this process after its script's name.
fn of_process<'js>(ctx: &Ctx<'js>) -> Result<Value<'js>> {
  let process: Value<'js> = ctx.globals().get("process")?;
  let rest = Array::new(ctx.clone())?;
  if let Some(process) = process.as_object()
    && let Some(args) = process.get::<_, Option<Array<'js>>>("argv")?
  {
    for (at, arg) in args.iter::<Value<'js>>().skip(2).enumerate() {
      rest.set(at, arg?)?;
    }
  }
  Ok(rest.into_value())
}

pub(super) fn parse_args<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let config = match call.arg(0) {
    config if config.is_undefined() => Object::new(ctx.clone())?,
    config => check::object(ctx, &config, "config")?,
  };
  let given = |name: &str| own(&config, name).map(|value| Some(value).filter(|v| !v.is_undefined() && !v.is_null()));
  let flag = |name: &str, default: bool| match given(name)? {
    Some(value) => check::boolean(ctx, &value, name),
    None => Ok(default),
  };
  let args = match given("args")? {
    Some(args) => args,
    None => of_process(ctx)?,
  };
  let Some(args) = args.as_array() else {
    return Err(check::invalid_type(ctx, "args", "an instance of Array", &args));
  };
  let strict = flag("strict", true)?;
  let rules = Rules {
    strict,
    positionals: flag("allowPositionals", !strict)?,
    negative: false,
  };
  let with_tokens = flag("tokens", false)?;
  let rules = Rules {
    negative: flag("allowNegative", false)?,
    ..rules
  };
  let described = match given("options")? {
    Some(options) => describe(ctx, &check::object(ctx, &options, "options")?)?,
    None => Vec::new(),
  };
  let options = Options(&described);
  let args = args
    .iter::<Value<'js>>()
    .map(|arg| text_of(&arg?))
    .collect::<Result<Vec<_>>>()?;
  let mut tokens = tokens(args, &options);

  let values = Object::new_proto(ctx.clone(), None)?;
  let positionals = Array::new(ctx.clone())?;
  for token in &mut tokens {
    match token {
      Token::Terminator { .. } => {},
      Token::Positional { value, .. } => {
        if !rules.positionals {
          let message = format!("Unexpected argument '{value}'. This command does not take positional arguments");
          return Err(coded(
            ctx,
            "TypeError",
            "ERR_PARSE_ARGS_UNEXPECTED_POSITIONAL",
            &message,
          ));
        }
        positionals.set(positionals.len(), value.as_str())?;
      },
      Token::Option {
        name,
        raw_name,
        value,
        inline,
        ..
      } => {
        if rules.strict {
          check_usage(ctx, &options, &rules, name, raw_name, value.as_deref(), *inline)?;
        }
        let mut on = true;
        if rules.negative
          && value.is_none()
          && let Some(negated) = name.strip_prefix("no-")
        {
          *name = negated.to_owned();
          on = false;
        }
        let stored = match value {
          Some(text) => rquickjs::String::from_str(ctx.clone(), text)?.into_value(),
          None => Value::new_bool(ctx.clone(), on),
        };
        store(
          &values,
          name,
          stored,
          options.get(name).is_some_and(|known| known.multiple),
        )?;
      },
    }
  }
  for known in &described {
    if !known.default.is_undefined() && !values.contains_key(known.name.as_str())? {
      store(&values, &known.name, known.default.clone(), false)?;
    }
  }

  let result = Object::new(ctx.clone())?;
  result.set("values", values)?;
  result.set("positionals", positionals)?;
  if with_tokens {
    result.set("tokens", shown(ctx, &tokens)?)?;
  }
  call.answer(result)
}
