use std::time::{Duration, SystemTime};

use ferrijs::{Permissions, RunOptions, Runtime};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// `[date, milliseconds]` for `name` of the file at `path`.
async fn times(path: &std::path::Path, name: &str) -> Result<(f64, f64), Box<dyn std::error::Error>> {
  let realm = Runtime::builder()
    .permissions(Permissions::none().allow_read([path]))
    .build()
    .await?;
  let run = realm
    .eval_script(
      "const stats = require('node:fs').statSync(args[0]);
       return [stats[args[1]].getTime(), stats[`${args[1]}Ms`]];",
      &[serde_json::json!(path), name.into()],
      RunOptions::default(),
    )
    .await;
  Ok(serde_json::from_value(run.result?)?)
}

#[tokio::test]
async fn a_modification_time_counts_from_the_epoch() -> TestResult {
  let file = tempfile::NamedTempFile::new()?;
  file
    .as_file()
    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(1_234_567_890_123))?;
  let (date, millis) = times(file.path(), "mtime").await?;
  assert!((date - 1_234_567_890_123.0).abs() < 1.0, "{date}");
  assert!((millis - 1_234_567_890_123.0).abs() < 1.0, "{millis}");
  Ok(())
}

#[tokio::test]
async fn every_time_of_a_new_file_is_now() -> TestResult {
  let file = tempfile::NamedTempFile::new()?;
  let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs_f64() * 1e3;
  // Not every file system records when a file was made.
  let birth = file.as_file().metadata()?.created().is_ok().then_some("birthtime");
  for name in ["atime", "mtime", "ctime"].into_iter().chain(birth) {
    let (date, millis) = times(file.path(), name).await?;
    assert!((now - date).abs() < 60_000.0, "{name}: {date}");
    assert!((millis - date).abs() < 1.0, "{name}: {millis} is not {date}");
  }
  Ok(())
}
