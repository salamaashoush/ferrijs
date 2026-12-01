#![allow(clippy::expect_used, clippy::unwrap_used)]
//! `fs.unlinkSync` / `fs.copyFileSync` and their `fs/promises` forms, each
//! behind the same write grant the rest of `fs` asks for.

use ferrijs::{Permissions, RunOptions, Runtime};

#[tokio::test]
async fn unlink_and_copy_file_act_inside_the_write_grant() {
  let dir = tempfile::tempdir().expect("tempdir");
  let source = dir.path().join("source.txt");
  std::fs::write(&source, "acme").expect("write");
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_read([dir.path()]).allow_write([dir.path()]))
    .build()
    .await
    .expect("runtime");
  let run = rt
    .eval_script(
      "const fs = require('node:fs'); const fsp = require('node:fs/promises');
       const [dir] = args;
       fs.copyFileSync(dir + '/source.txt', dir + '/sync.txt');
       await fsp.copyFile(dir + '/source.txt', dir + '/async.txt');
       const copied = [fs.readFileSync(dir + '/sync.txt', 'utf8'), fs.readFileSync(dir + '/async.txt', 'utf8')];
       fs.unlinkSync(dir + '/sync.txt');
       await fsp.unlink(dir + '/async.txt');
       let missing = '';
       try { fs.unlinkSync(dir + '/sync.txt'); } catch (e) { missing = 'threw'; }
       return { copied, left: fs.readdirSync(dir), missing };",
      &[serde_json::json!(dir.path())],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({ "copied": ["acme", "acme"], "left": ["source.txt"], "missing": "threw" })
  );
}

#[tokio::test]
async fn unlink_outside_the_write_grant_is_refused() {
  let dir = tempfile::tempdir().expect("tempdir");
  let file = dir.path().join("keep.txt");
  std::fs::write(&file, "acme").expect("write");
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_read([dir.path()]))
    .build()
    .await
    .expect("runtime");
  let run = rt
    .eval_script(
      "try { require('node:fs').unlinkSync(args[0]); return 'deleted'; } catch (e) { return e.code; }",
      &[serde_json::json!(file)],
      RunOptions::default(),
    )
    .await;
  assert_eq!(run.result.expect("run"), serde_json::json!("ERR_ACCESS_DENIED"));
  assert!(file.exists());
}

#[tokio::test]
async fn copy_file_excl_refuses_to_overwrite_existing_destination() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("src.txt"), "new").expect("write");
  std::fs::write(dir.path().join("dst.txt"), "existing").expect("write");
  let rt = Runtime::builder()
    .permissions(Permissions::none().allow_read([dir.path()]).allow_write([dir.path()]))
    .build()
    .await
    .expect("runtime");
  let run = rt
    .eval_script(
      "const fs = require('node:fs'); const fsp = require('node:fs/promises');
       const [dir] = args;
       let syncThrew = false;
       try { fs.copyFileSync(dir + '/src.txt', dir + '/dst.txt', fs.constants.COPYFILE_EXCL); } catch { syncThrew = true; }
       let asyncThrew = false;
       try { await fsp.copyFile(dir + '/src.txt', dir + '/dst.txt', fs.constants.COPYFILE_EXCL); } catch { asyncThrew = true; }
       return { syncThrew, asyncThrew, body: fs.readFileSync(dir + '/dst.txt', 'utf8') };",
      &[serde_json::json!(dir.path())],
      RunOptions::default(),
    )
    .await;
  assert_eq!(
    run.result.expect("run"),
    serde_json::json!({ "syncThrew": true, "asyncThrew": true, "body": "existing" })
  );
}
