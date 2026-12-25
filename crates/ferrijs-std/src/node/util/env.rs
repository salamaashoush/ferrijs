//! `util.parseEnv`: the `.env` format, as Node reads it.

use rquickjs::{Object, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::Call;

const SPACES: [char; 2] = [' ', '\t'];

/// Every name and value of `text`, in order; a name may come again.
pub(crate) fn parse(text: &str) -> Vec<(String, String)> {
  let text = text.replace('\r', "");
  let mut rest = text.as_str();
  let mut found = Vec::new();
  let line_of = |text: &str| text.find('\n').unwrap_or(text.len());
  loop {
    rest = rest.trim_start_matches([' ', '\t', '\n']);
    if rest.is_empty() {
      return found;
    }
    let end = line_of(rest);
    let Some(equals) = rest[..end].find('=').filter(|_| !rest.starts_with('#')) else {
      rest = &rest[end..];
      continue;
    };
    let name = rest[..equals].trim_matches(SPACES);
    let name = name.strip_prefix("export ").unwrap_or(name).trim_matches(SPACES);
    let after = rest[equals + 1..].trim_start_matches(SPACES);
    let quote = after.chars().next().filter(|first| ['"', '\'', '`'].contains(first));
    let closed = quote.and_then(|quote| after[1..].find(quote).map(|at| (quote, at + 1)));
    let value = if let Some((quote, close)) = closed {
      rest = &after[close + 1..];
      rest = &rest[line_of(rest)..];
      let inside = &after[1..close];
      if quote == '"' {
        inside.replace("\\n", "\n")
      } else {
        inside.to_owned()
      }
    } else {
      let line = &after[..line_of(after)];
      rest = &after[line.len()..];
      let line = match line.find('#') {
        Some(comment) if quote.is_none() => &line[..comment],
        _ => line,
      };
      line.trim_matches(SPACES).to_owned()
    };
    if !name.is_empty() {
      found.push((name.to_owned(), value));
    }
  }
}

pub(super) fn parse_env<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let content = call.arg(0);
  check::string(ctx, &content, "content")?;
  let parsed = Object::new_proto(ctx.clone(), None)?;
  for (name, value) in parse(&text_of(&content)?) {
    parsed.set(name, value)?;
  }
  call.answer(parsed)
}
