//! `util.inspect`'s colours, and `util.styleText` and
//! `util.stripVTControlCharacters`, which work with the same codes.

use rquickjs::{Array, Ctx, Function, Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::{Call, accessor};

const FOREGROUND: i32 = 39;
const BACKGROUND: i32 = 49;

/// What each style is started and ended with.
const COLORS: &[(&str, i32, i32)] = &[
  ("reset", 0, 0),
  ("bold", 1, 22),
  ("dim", 2, 22),
  ("italic", 3, 23),
  ("underline", 4, 24),
  ("blink", 5, 25),
  ("inverse", 7, 27),
  ("hidden", 8, 28),
  ("strikethrough", 9, 29),
  ("doubleunderline", 21, 24),
  ("black", 30, FOREGROUND),
  ("red", 31, FOREGROUND),
  ("green", 32, FOREGROUND),
  ("yellow", 33, FOREGROUND),
  ("blue", 34, FOREGROUND),
  ("magenta", 35, FOREGROUND),
  ("cyan", 36, FOREGROUND),
  ("white", 37, FOREGROUND),
  ("bgBlack", 40, BACKGROUND),
  ("bgRed", 41, BACKGROUND),
  ("bgGreen", 42, BACKGROUND),
  ("bgYellow", 43, BACKGROUND),
  ("bgBlue", 44, BACKGROUND),
  ("bgMagenta", 45, BACKGROUND),
  ("bgCyan", 46, BACKGROUND),
  ("bgWhite", 47, BACKGROUND),
  ("framed", 51, 54),
  ("overlined", 53, 55),
  ("gray", 90, FOREGROUND),
  ("redBright", 91, FOREGROUND),
  ("greenBright", 92, FOREGROUND),
  ("yellowBright", 93, FOREGROUND),
  ("blueBright", 94, FOREGROUND),
  ("magentaBright", 95, FOREGROUND),
  ("cyanBright", 96, FOREGROUND),
  ("whiteBright", 97, FOREGROUND),
  ("bgGray", 100, BACKGROUND),
  ("bgRedBright", 101, BACKGROUND),
  ("bgGreenBright", 102, BACKGROUND),
  ("bgYellowBright", 103, BACKGROUND),
  ("bgBlueBright", 104, BACKGROUND),
  ("bgMagentaBright", 105, BACKGROUND),
  ("bgCyanBright", 106, BACKGROUND),
  ("bgWhiteBright", 107, BACKGROUND),
];

const ALIASES: &[(&str, &str)] = &[
  ("grey", "gray"),
  ("blackBright", "gray"),
  ("bgGrey", "bgGray"),
  ("bgBlackBright", "bgGray"),
  ("faint", "dim"),
  ("crossedout", "strikethrough"),
  ("strikeThrough", "strikethrough"),
  ("crossedOut", "strikethrough"),
  ("conceal", "hidden"),
  ("swapColors", "inverse"),
  ("swapcolors", "inverse"),
  ("doubleUnderline", "doubleunderline"),
];

const STYLES: &[(&str, &str)] = &[
  ("special", "cyan"),
  ("number", "yellow"),
  ("bigint", "yellow"),
  ("boolean", "yellow"),
  ("undefined", "grey"),
  ("null", "bold"),
  ("string", "green"),
  ("symbol", "green"),
  ("date", "magenta"),
  ("regexp", "red"),
  ("module", "underline"),
];

/// `inspect.colors`, `styles` and `defaultOptions`.
pub(super) fn install<'js>(ctx: &Ctx<'js>, inspect: &Function<'js>) -> Result<()> {
  let colors = Object::new_proto(ctx.clone(), None)?;
  for (name, start, end) in COLORS {
    let codes = Array::new(ctx.clone())?;
    codes.set(0, *start)?;
    codes.set(1, *end)?;
    colors.set(*name, codes)?;
  }
  for (alias, name) in ALIASES {
    let name = rquickjs::String::from_str(ctx.clone(), name)?.into_value();
    accessor(
      &colors,
      false,
      alias,
      &[name],
      |call| {
        let name: rquickjs::String<'_> = call.held_as(0)?;
        match call.this().as_object() {
          Some(colors) => colors.get(name),
          None => call.undefined(),
        }
      },
      Some(|call| {
        let name: rquickjs::String<'_> = call.held_as(0)?;
        if let Some(colors) = call.this().as_object() {
          colors.set(name, call.arg(0))?;
        }
        call.undefined()
      }),
    )?;
  }
  inspect.set("colors", colors)?;

  let styles = Object::new_proto(ctx.clone(), None)?;
  for (kind, style) in STYLES {
    styles.set(*kind, *style)?;
  }
  inspect.set("styles", styles)?;

  let defaults = Object::new(ctx.clone())?;
  defaults.set("showHidden", false)?;
  defaults.set("depth", 2)?;
  defaults.set("colors", false)?;
  defaults.set("customInspect", true)?;
  defaults.set("showProxy", false)?;
  defaults.set("maxArrayLength", 100)?;
  defaults.set("maxStringLength", 10_000)?;
  defaults.set("breakLength", 80)?;
  defaults.set("compact", 3)?;
  defaults.set("sorted", false)?;
  defaults.set("getters", false)?;
  defaults.set("numericSeparator", false)?;
  inspect.set("defaultOptions", defaults)
}

/// Whether what is written to `stream` is to have colours.
pub(super) fn should_colorize<'js>(ctx: &Ctx<'js>, stream: &Value<'js>) -> Result<bool> {
  let process: Value<'js> = ctx.globals().get("process")?;
  let env = match process.as_object() {
    Some(process) => process.get::<_, Option<Object<'js>>>("env")?,
    None => None,
  };
  let variable = |name: &str| -> Result<Option<String>> {
    match &env {
      Some(env) => {
        let value: Value<'js> = env.get(name)?;
        if value.is_undefined() {
          Ok(None)
        } else {
          text_of(&value).map(Some)
        }
      },
      None => Ok(None),
    }
  };
  if let Some(forced) = variable("FORCE_COLOR")? {
    return Ok(matches!(forced.as_str(), "" | "1" | "true" | "2" | "3"));
  }
  let Some(stream) = stream.as_object() else {
    return Ok(false);
  };
  if !check::truthy(&stream.get("isTTY")?)? {
    return Ok(false);
  }
  let depth: Value<'js> = stream.get("getColorDepth")?;
  if let Some(depth) = depth.as_function() {
    let depth: f64 = depth.call((rquickjs::function::This(stream.clone()),))?;
    return Ok(depth > 2.0);
  }
  Ok(variable("NO_COLOR")?.is_none() && variable("TERM")?.as_deref() != Some("dumb"))
}

/// What a style is started and ended with.
struct Codes {
  open: String,
  close: String,
  /// Bold and dim end alike: inside one, the end of the other has to stand.
  keep_close: bool,
}

/// A colour written `#RGB` or `#RRGGBB`.
fn hex(name: &str) -> Option<Codes> {
  let digits = name
    .strip_prefix('#')
    .filter(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()))?;
  let part = |at: usize| match digits.len() {
    3 => u8::from_str_radix(&digits[at..=at].repeat(2), 16).ok(),
    6 => u8::from_str_radix(&digits[at * 2..at * 2 + 2], 16).ok(),
    _ => None,
  };
  let (red, green, blue) = (part(0)?, part(1)?, part(2)?);
  Some(Codes {
    open: format!("\u{1b}[38;2;{red};{green};{blue}m"),
    close: format!("\u{1b}[{FOREGROUND}m"),
    keep_close: false,
  })
}

/// Start the style again wherever one inside it ends with the same code.
fn reopen(text: String, codes: &Codes) -> String {
  if !text.contains(&codes.close) {
    return text;
  }
  let mut made = String::with_capacity(text.len() + codes.open.len());
  let mut rest = text.as_str();
  while let Some(at) = rest.find(&codes.close) {
    let after = at + codes.close.len();
    if after == rest.len() {
      break;
    }
    made.push_str(&rest[..at]);
    if codes.keep_close {
      made.push_str(&codes.close);
    }
    made.push_str(&codes.open);
    rest = &rest[after..];
  }
  made + rest
}

fn is_stream(stream: &Value<'_>) -> Result<bool> {
  let Some(stream) = stream.as_object() else {
    return Ok(false);
  };
  for method in ["write", "pipe", "getReader", "getWriter"] {
    if stream.get::<_, Value<'_>>(method)?.is_function() {
      return Ok(true);
    }
  }
  Ok(false)
}

/// `styleText(format, text[, options])`. It holds `inspect`, whose colours a
/// script may change.
pub(super) fn style_text<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let (format, text) = (call.arg(0), call.arg(1));
  check::string(ctx, &text, "text")?;
  let options = check::options(ctx, &call.arg(2), "options")?;
  let validate = match &options {
    Some(options) => match options.get::<_, Value<'js>>("validateStream")? {
      value if value.is_undefined() || value.is_null() => true,
      value => check::boolean(ctx, &value, "options.validateStream")?,
    },
    None => true,
  };
  let mut plain = false;
  if validate {
    let mut stream = match &options {
      Some(options) => options.get::<_, Value<'js>>("stream")?,
      None => call.undefined()?,
    };
    if stream.is_undefined() || stream.is_null() {
      let process: Value<'js> = ctx.globals().get("process")?;
      if let Some(process) = process.as_object() {
        stream = process.get("stdout")?;
      }
    }
    if !is_stream(&stream)? {
      let expected = "an instance of ReadableStream, WritableStream, or Stream";
      return Err(check::invalid_type(ctx, "stream", expected, &stream));
    }
    plain = !should_colorize(ctx, &stream)?;
  }
  let inspect: Object<'js> = call.held_as(0)?;
  let colors: Object<'js> = inspect.get("colors")?;
  let formats: Vec<Value<'js>> = match format.as_array() {
    Some(formats) => formats.iter().collect::<Result<_>>()?,
    None => vec![format],
  };
  let (mut open, mut close, mut body) = (String::new(), String::new(), text_of(&text)?);
  for format in formats {
    let name = if format.is_string() {
      text_of(&format)?
    } else {
      String::new()
    };
    if name == "none" {
      continue;
    }
    let codes = if name.starts_with('#') {
      hex(&name).ok_or_else(|| {
        let reason = "must be a valid hex color (#RGB or #RRGGBB)";
        check::invalid_value(ctx, "TypeError", "format", &format, reason)
      })?
    } else {
      let codes: Value<'js> = if name.is_empty() {
        call.undefined()?
      } else {
        colors.get(name.as_str())?
      };
      let Some(codes) = codes.as_object() else {
        let names: Vec<String> = colors
          .own_keys::<String>(rquickjs::object::Filter::new().string())
          .map(|name| name.map(|name| format!("'{name}'")))
          .collect::<Result<_>>()?;
        let reason = format!("must be one of: {}", names.join(", "));
        return Err(check::invalid_value(ctx, "TypeError", "format", &format, &reason));
      };
      let (start, end) = (codes.get::<_, Value<'js>>(0)?, codes.get::<_, Value<'js>>(1)?);
      Codes {
        open: format!("\u{1b}[{}m", text_of(&start)?),
        close: format!("\u{1b}[{}m", text_of(&end)?),
        keep_close: matches!(crate::node::check::int(&start), Some(1 | 2)),
      }
    };
    if plain {
      continue;
    }
    body = reopen(body, &codes);
    open.push_str(&codes.open);
    close.insert_str(0, &codes.close);
  }
  if plain {
    return Ok(text);
  }
  call.answer(open + &body + &close)
}

/// How long the control sequence that `text` starts with is, if it does.
fn sequence(text: &str) -> Option<usize> {
  let mut chars = text.char_indices().peekable();
  let (_, first) = chars.next()?;
  let ends = |end: &str, at: usize| text[at..].starts_with(end).then_some(at + end.len());
  if first == '\u{1b}' && text[1..].starts_with(']') {
    // An operating system command goes on until it is ended.
    let ended = text[2..].char_indices().find_map(|(at, _)| {
      let at = at + 2;
      ends("\u{7}", at)
        .or_else(|| ends("\u{1b}\\", at))
        .or_else(|| ends("\u{9c}", at))
    });
    if ended.is_some() {
      return ended;
    }
  }
  while chars.next_if(|(_, c)| "[]()#;?".contains(*c)).is_some() {}
  // Numbers of up to four digits, of which only the first must have any.
  let ahead = chars.clone();
  let mut digits = 0;
  while digits < 4 && chars.next_if(|(_, c)| c.is_ascii_digit()).is_some() {
    digits += 1;
  }
  if digits > 0 {
    while chars.next_if(|(_, c)| matches!(c, ';' | ':')).is_some() {
      let mut digits = 0;
      while digits < 4 && chars.next_if(|(_, c)| c.is_ascii_digit()).is_some() {
        digits += 1;
      }
    }
  }
  let is_last = |c: char| matches!(c, '0'..='9' | 'A'..='P' | 'R'..='T' | 'Z' | 'c' | 'f'..='n' | 'q' | 'r' | 'u' | 'y' | '=' | '>' | '<' | '~');
  if let Some((at, last)) = chars.next()
    && is_last(last)
  {
    return Some(at + last.len_utf8());
  }
  // The last one may be a digit that was taken for a number's.
  let mut end = None;
  for (at, c) in ahead.take_while(|(_, c)| c.is_ascii_digit() || matches!(c, ';' | ':')) {
    if c.is_ascii_digit() {
      end = Some(at + 1);
    }
  }
  end
}

/// `text` without the control sequences of a terminal.
pub(crate) fn strip(text: &str) -> String {
  let mut made = String::with_capacity(text.len());
  let mut rest = text;
  while let Some(at) = rest.find(['\u{1b}', '\u{9b}']) {
    made.push_str(&rest[..at]);
    rest = &rest[at..];
    let length = sequence(rest).unwrap_or_else(|| {
      let first = rest.chars().next().map_or(0, char::len_utf8);
      made.push_str(&rest[..first]);
      first
    });
    rest = &rest[length..];
  }
  made + rest
}

pub(super) fn strip_control<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let text = call.arg(0);
  check::string(call.ctx(), &text, "str")?;
  let read = text_of(&text)?;
  if !read.contains(['\u{1b}', '\u{9b}']) {
    return Ok(text);
  }
  call.answer(strip(&read))
}
