//! `util.diff`: Myers's algorithm, which of the shortest scripts it finds being
//! the one Node does.

use rquickjs::{Array, Ctx, Result, Value};

use crate::node::check;
use crate::node::render::text_of;
use crate::utils::native::Call;

/// How many numbers may be kept of the search. They grow with the square of how
/// much two texts differ, which is for a script to choose.
const MOST_KEPT: usize = 32 * 1024 * 1024;

/// An item that is only in the second, in both, or only in the first, and its
/// place there.
pub(in crate::node) type Step = (i32, usize);

/// Last to first. `None` when the two differ too much.
pub(in crate::node) fn steps(actual: usize, expected: usize, same: impl Fn(usize, usize) -> bool) -> Option<Vec<Step>> {
  // `reached[d][at]` is how far into the first `d` changes get on the diagonal
  // `2 * at - d`.
  let mut reached: Vec<Vec<usize>> = Vec::new();
  let mut kept = 0;
  // Where a change to that diagonal starts from: the index in the level before,
  // and whether the change skips an item of the second.
  let from = |before: &[usize], at: usize, level: usize| {
    let deletes = at == 0 || (at != level && before[at - 1] < before[at]);
    if deletes { (at, true) } else { (at - 1, false) }
  };
  let found = 'search: loop {
    let level = reached.len();
    let mut row = Vec::with_capacity(level + 1);
    for at in 0..=level {
      let mut x = match reached.last() {
        None => 0,
        Some(before) => {
          let (start, deletes) = from(before, at, level);
          before[start] + usize::from(!deletes)
        },
      };
      // A diagonal may start past the end of either; nothing is there to match.
      let mut y = (x + level).checked_sub(2 * at);
      while let Some(line) = y
        && x < actual
        && line < expected
        && same(x, line)
      {
        x += 1;
        y = Some(line + 1);
      }
      row.push(x);
      if x >= actual && y.is_some_and(|y| y >= expected) {
        reached.push(row);
        break 'search at;
      }
    }
    kept += row.len();
    if kept > MOST_KEPT {
      return None;
    }
    reached.push(row);
  };

  let mut made = Vec::new();
  let (mut at, mut x, mut y) = (found, actual, expected);
  for level in (0..reached.len()).rev() {
    let (before_x, before_y, start) = if level == 0 {
      (0, 0, 0)
    } else {
      let before = &reached[level - 1];
      let (start, _) = from(before, at, level);
      let before_x = before[start];
      (before_x, before_x + level - 1 - 2 * start, start)
    };
    while x > before_x && y > before_y {
      x -= 1;
      y -= 1;
      made.push((0, x));
    }
    if level > 0 {
      if x > before_x {
        x -= 1;
        made.push((1, x));
      } else {
        y -= 1;
        made.push((-1, y));
      }
      at = start;
    }
  }
  Some(made)
}

/// What is compared: a text's characters, or strings of a list.
fn items<'js>(ctx: &Ctx<'js>, value: &Value<'js>, name: &str) -> Result<Vec<String>> {
  let Some(list) = value.as_array() else {
    check::string(ctx, value, name)?;
    return Ok(text_of(value)?.chars().map(String::from).collect());
  };
  let mut items = Vec::new();
  for (at, item) in list.iter::<Value<'js>>().enumerate() {
    let item = item?;
    check::string(ctx, &item, &format!("{name}[{at}]"))?;
    items.push(text_of(&item)?);
  }
  Ok(items)
}

pub(super) fn diff<'js>(call: Call<'_, 'js>) -> Result<Value<'js>> {
  let ctx = call.ctx();
  let list = Array::new(ctx.clone())?;
  if call.arg_ref(0).is(call.arg_ref(1)) {
    return call.answer(list);
  }
  let actual = items(ctx, &call.arg(0), "actual")?;
  let expected = items(ctx, &call.arg(1), "expected")?;
  let steps = steps(actual.len(), expected.len(), |x, y| actual[x] == expected[y])
    .ok_or_else(|| rquickjs::Exception::throw_range(ctx, "The two differ too much to compare"))?;
  for (at, (kind, place)) in steps.into_iter().rev().enumerate() {
    let step = Array::new(ctx.clone())?;
    step.set(0, kind)?;
    let item = if kind < 0 { &expected[place] } else { &actual[place] };
    step.set(1, item.as_str())?;
    list.set(at, step)?;
  }
  call.answer(list)
}
