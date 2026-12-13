use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");
const HEARTBEAT: &str = "damasmus: rustc is still running";

struct Fixture {
  _dir: tempfile::TempDir,
  root: PathBuf,
  rustc: PathBuf,
}

/// A stand-in rustc that answers `-vV` and otherwise takes `seconds` before exiting with
/// `code`, writing nothing.
fn fixture(seconds: &str, code: i32) -> Fixture {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().to_path_buf();
  let rustc = root.join("rustc");
  fs::write(
    &rustc,
    format!(
      "#!/bin/sh\nif [ \"$1\" = \"-vV\" ]; then\n  printf 'rustc 1.0.0\\nbinary: rustc\\nhost: test\\nrelease: 1.0.0\\n'\n  exit 0\nfi\nsleep {seconds}\nexit {code}\n"
    ),
  )
  .unwrap();
  fs::set_permissions(&rustc, fs::Permissions::from_mode(0o755)).unwrap();
  fs::create_dir_all(root.join("out")).unwrap();
  fs::write(root.join("lib.rs"), "pub fn f() {}\n").unwrap();
  Fixture { _dir: dir, root, rustc }
}

fn wrap(f: &Fixture, args: &[&str], heartbeat_secs: Option<&str>) -> Output {
  let mut command = Command::new(DAMASMUS);
  command
    .arg(&f.rustc)
    .args(args)
    .current_dir(&f.root)
    .env("DAMASMUS_MODE", "local")
    .env("DAMASMUS_STORE", f.root.join("store"))
    .env("DAMASMUS_STATE_DIR", f.root.join("state"))
    .env_remove("DAMASMUS_HEARTBEAT_SECS");
  if let Some(secs) = heartbeat_secs {
    command.env("DAMASMUS_HEARTBEAT_SECS", secs);
  }
  command.output().unwrap()
}

fn path(p: &Path) -> String {
  p.to_string_lossy().into_owned()
}

fn heartbeats(output: &Output) -> usize {
  String::from_utf8_lossy(&output.stderr).matches(HEARTBEAT).count()
}

#[test]
fn a_rustc_that_runs_past_the_interval_without_a_crate_name_is_reported_while_it_runs() {
  let f = fixture("2.5", 0);

  let output = wrap(&f, &["-"], Some("1"));

  assert_eq!(output.status.code(), Some(0));
  assert!(heartbeats(&output) >= 2, "stderr: {}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn without_the_setting_nothing_is_added_to_the_output() {
  let f = fixture("1.5", 0);

  let output = wrap(&f, &["-"], None);

  assert_eq!(output.status.code(), Some(0));
  assert_eq!(heartbeats(&output), 0, "stderr: {}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn a_cacheable_compile_that_runs_past_the_interval_is_reported_and_keeps_its_exit_code() {
  let f = fixture("2.5", 3);
  let out_dir = path(&f.root.join("out"));

  let output = wrap(
    &f,
    &["--crate-name", "hb", "--crate-type", "lib", "--emit=dep-info,metadata,link", "--out-dir", &out_dir, "lib.rs"],
    Some("1"),
  );

  assert_eq!(output.status.code(), Some(3));
  let stderr = String::from_utf8_lossy(&output.stderr);
  assert!(heartbeats(&output) >= 2, "stderr: {stderr}");
  assert!(stderr.contains("hb"), "the heartbeat names the crate: {stderr}");
}
