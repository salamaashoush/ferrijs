//! Panics of the code of a test, which fail it and nothing else.

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

/// A panic that was caught.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Panicked {
  pub message: String,
  /// Where it was raised, and the frames above that are the suite's own.
  pub stack: Option<String>,
}

thread_local! {
  /// What the hook saw, for the poll it happened in, which unwinds on the same thread.
  static STACK: RefCell<Option<String>> = const { RefCell::new(None) };
  /// Whether a future is polled here whose panics are caught.
  static IS_CAUGHT: Cell<bool> = const { Cell::new(false) };
}

/// Run `future`, whose panic is an error and is not printed: a report shows it. Every other
/// panic of the process goes on to the hook there was before.
///
/// It answers with the panic, if there is one.
pub fn catch_panic<F: Future>(future: F) -> CatchPanic<F> {
  install_hook();
  CatchPanic { future }
}

pin_project_lite::pin_project! {
  /// See [`catch_panic`].
  #[must_use = "futures do nothing unless they are awaited"]
  pub struct CatchPanic<F> {
    #[pin]
    future: F,
  }
}

impl<F: Future> Future for CatchPanic<F> {
  type Output = Result<F::Output, Panicked>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
    /// Tells the hook, and takes it back however the poll ends.
    struct Caught(bool);
    impl Drop for Caught {
      fn drop(&mut self) {
        IS_CAUGHT.set(self.0);
      }
    }

    let future = self.project().future;
    let _caught = Caught(IS_CAUGHT.replace(true));
    match std::panic::catch_unwind(AssertUnwindSafe(|| future.poll(cx))) {
      Ok(poll) => poll.map(Ok),
      Err(payload) => Poll::Ready(Err(Panicked {
        message: message_of(payload.as_ref()).to_owned(),
        stack: STACK.take(),
      })),
    }
  }
}

fn message_of(payload: &(dyn Any + Send)) -> &str {
  let text = payload.downcast_ref::<&str>().copied();
  text
    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    .unwrap_or("panic with non-string payload")
}

fn install_hook() {
  static HOOK: std::sync::Once = std::sync::Once::new();
  HOOK.call_once(|| {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
      if !IS_CAUGHT.get() {
        previous(info);
        return;
      }
      let mut stack = info.location().map_or_default(|at| format!("at {at}"));
      let frames = own_frames(
        &std::backtrace::Backtrace::force_capture().to_string(),
        &std::env::current_dir().unwrap_or_default(),
        crate::model::is_library_source,
      );
      if !frames.is_empty() {
        stack.push('\n');
        stack.push_str(&frames);
      }
      STACK.set(Some(stack));
    }));
  });
}

/// The frames of `backtrace` that are the suite's: not those of the runner, of a dependency
/// or of the standard library, which are the same for every panic and bury the one that
/// matters. A frame that has lost the name of its crate, such as `{async_fn#0}`, goes by its
/// file, which is told from `cwd` where it lies below.
fn own_frames(backtrace: &str, cwd: &Path, is_library: impl Fn(&str) -> bool) -> String {
  const CODE: [&str; 6] = ["std::", "core::", "alloc::", "tokio::", "futures", "ferrijs_"];
  const FILES: [&str; 4] = ["/rustc/", "/.cargo/registry/", "/.cargo/git/", "/library/"];
  let mut own = String::new();
  let mut lines = backtrace.lines().peekable();
  while let Some(line) = lines.next() {
    let Some(place) = lines.next_if(|next| next.trim_start().starts_with("at ")) else {
      continue;
    };
    let symbol = line.split_once(": ").map_or(line, |(_, symbol)| symbol);
    let code = symbol.trim_start_matches(['<', '&']);
    let path = place.trim_start().trim_start_matches("at ").replace('\\', "/");
    let path = match path.strip_prefix("./") {
      Some(below) => format!("{}/{below}", cwd.display()).replace('\\', "/"),
      None => path,
    };
    let is_foreign = CODE.iter().any(|root| code.starts_with(root))
      || FILES.iter().any(|root| path.contains(root))
      || is_library(&path)
      || symbol.ends_with("::main");
    if !is_foreign && !own.ends_with(place) {
      if !own.is_empty() {
        own.push('\n');
      }
      own.push_str("  ");
      own.push_str(symbol.trim());
      own.push('\n');
      own.push_str(place);
    }
  }
  own
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn only_the_frames_of_the_suite_are_kept() {
    let backtrace = "\
   0: std::backtrace::Backtrace::force_capture
             at /rustc/abc/library/std/src/backtrace.rs:312:18
   1: ferrijs_test_runner::panics::install_hook::{{closure}}
             at ./crates/ferrijs-test-runner/src/panics.rs:60:9
   2: core::panicking::panic_fmt
             at /rustc/abc/library/core/src/panicking.rs:80:14
   3: shop::cart::total
             at ./src/cart.rs:12:3
   4: shop_tests::adds::{{closure}}
             at ./tests/cart.rs:40:5
   5: <tokio::runtime::Runtime>::block_on
             at /home/salama/.cargo/registry/src/index/tokio-1/src/runtime.rs:1:1
   6: driver::page::click
             at ./crates/acme-driver/src/page.rs:9:9
   7: no_place
   8: shop_tests::main
             at ./tests/cart.rs:1:1";
    assert_eq!(
      own_frames(backtrace, Path::new("/work"), |path| path.contains("acme-driver/")),
      "  shop::cart::total\n             at ./src/cart.rs:12:3\n  shop_tests::adds::{{closure}}\n             at ./tests/cart.rs:40:5"
    );
  }

  #[test]
  fn a_frame_without_its_crate_goes_by_its_file() {
    let backtrace = "\
   0: {async_block#0}
             at ./tests/cart.rs:40:5
   1: {async_fn#0}<tokio::task::JoinHandle<()>>
             at ./src/budget.rs:118:5";
    let frames = |cwd: &str| own_frames(backtrace, Path::new(cwd), crate::model::is_library_source);
    let suite = "  {async_block#0}\n             at ./tests/cart.rs:40:5";
    assert_eq!(frames("/work/crates/ferrijs-test-runner"), suite);
    assert!(frames("/work/shop").contains("./src/budget.rs"));
  }

  #[tokio::test]
  async fn a_panic_is_an_error_across_awaits_and_leaves_no_trace() {
    let caught = catch_panic(async {
      tokio::task::yield_now().await;
      let inner = catch_panic(async { std::panic::panic_any(7_u8) }).await;
      assert_eq!(inner.unwrap_err().message, "panic with non-string payload");
      assert!(IS_CAUGHT.get(), "the inner one ends within this one");
      panic!("no {}", "luck");
    })
    .await;
    assert_eq!(caught.unwrap_err().message, "no luck");
    assert!(!IS_CAUGHT.get());
    assert_eq!(catch_panic(async { 1 }).await, Ok(1));
  }
}
