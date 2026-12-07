use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

struct Fixture {
  _dir: tempfile::TempDir,
  home: PathBuf,
  cargo_home: PathBuf,
  state: PathBuf,
}

fn fixture() -> Fixture {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().canonicalize().unwrap();
  Fixture {
    home: root.join("home"),
    cargo_home: root.join("cargo"),
    state: root.join("state"),
    _dir: dir,
  }
}

fn damasmus(f: &Fixture, args: &[&str]) -> Output {
  Command::new(DAMASMUS)
    .args(args)
    .env("HOME", &f.home)
    .env("CARGO_HOME", &f.cargo_home)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env_remove("RUSTC_WRAPPER")
    .output()
    .unwrap()
}

fn ok(output: Output) -> String {
  let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
  assert!(output.status.success(), "damasmus failed:\n{stderr}");
  String::from_utf8_lossy(&output.stdout).into_owned()
}

fn config(f: &Fixture) -> String {
  fs::read_to_string(f.cargo_home.join("config.toml")).unwrap_or_default()
}

fn write_config(f: &Fixture, text: &str) {
  fs::create_dir_all(&f.cargo_home).unwrap();
  fs::write(f.cargo_home.join("config.toml"), text).unwrap();
}

fn wrapper(f: &Fixture) -> Option<String> {
  let doc: toml_edit::DocumentMut = config(f).parse().unwrap();
  doc.get("build")?.get("rustc-wrapper")?.as_str().map(str::to_string)
}

fn exe() -> String {
  Path::new(DAMASMUS).canonicalize().unwrap().to_string_lossy().into_owned()
}

const SCCACHE: &str = "/opt/homebrew/bin/sccache";

#[test]
fn install_stops_a_running_server_so_it_restarts_on_the_new_binary() {
  let f = fixture();
  let mut server = Command::new(DAMASMUS)
    .args(["server", "--idle-secs", "0"])
    .env("HOME", &f.home)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("DAMASMUS_STORE", f.state.join("store"))
    .spawn()
    .unwrap();
  let socket = f.state.join("server.sock");
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  while !socket.exists() && std::time::Instant::now() < deadline {
    std::thread::sleep(std::time::Duration::from_millis(20));
  }
  assert!(socket.exists(), "the server did not start");

  ok(damasmus(&f, &["install"]));
  let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
  let mut exited = server.try_wait().unwrap();
  while exited.is_none() && std::time::Instant::now() < deadline {
    std::thread::sleep(std::time::Duration::from_millis(20));
    exited = server.try_wait().unwrap();
  }
  if exited.is_none() {
    let _ = damasmus(&f, &["server", "--stop"]);
    let _ = server.wait();
  }
  assert!(exited.is_some(), "install left the old server running");
}

#[test]
fn install_creates_the_cargo_config_when_there_is_none() {
  let f = fixture();
  ok(damasmus(&f, &["install"]));
  assert_eq!(wrapper(&f), Some(exe()));
}

#[test]
fn install_sets_the_wrapper_and_keeps_the_rest_of_the_config() {
  let f = fixture();
  write_config(&f, "# my settings\n[net]\ngit-fetch-with-cli = true\n\n[build]\njobs = 8\n");
  ok(damasmus(&f, &["install"]));
  assert_eq!(wrapper(&f), Some(exe()));
  let text = config(&f);
  assert!(text.contains("# my settings"), "{text}");
  assert!(text.contains("git-fetch-with-cli = true"), "{text}");
  assert!(text.contains("jobs = 8"), "{text}");
}

#[test]
fn install_refuses_to_replace_another_wrapper_without_replace() {
  let f = fixture();
  let before = format!("[build]\nrustc-wrapper = \"{SCCACHE}\"\n");
  write_config(&f, &before);
  let out = damasmus(&f, &["install"]);
  assert!(!out.status.success());
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(stderr.contains(SCCACHE), "the error names the wrapper in place: {stderr}");
  assert!(stderr.contains("--replace"), "{stderr}");
  assert_eq!(config(&f), before);
}

#[test]
fn uninstall_restores_the_wrapper_install_replaced() {
  let f = fixture();
  write_config(&f, &format!("[build]\nrustc-wrapper = \"{SCCACHE}\"\n"));
  ok(damasmus(&f, &["install", "--replace"]));
  assert_eq!(wrapper(&f), Some(exe()));
  ok(damasmus(&f, &["install"]));
  assert_eq!(wrapper(&f), Some(exe()), "a second install leaves its own setting");

  ok(damasmus(&f, &["uninstall"]));
  assert_eq!(wrapper(&f).as_deref(), Some(SCCACHE));
}

#[test]
fn uninstall_without_a_previous_wrapper_removes_the_setting() {
  let f = fixture();
  write_config(&f, "[build]\njobs = 8\n");
  ok(damasmus(&f, &["install"]));
  ok(damasmus(&f, &["uninstall"]));
  assert_eq!(wrapper(&f), None);
  assert!(config(&f).contains("jobs = 8"), "{}", config(&f));
}

#[test]
fn uninstall_leaves_a_wrapper_it_did_not_set() {
  let f = fixture();
  let before = format!("[build]\nrustc-wrapper = \"{SCCACHE}\"\n");
  write_config(&f, &before);
  ok(damasmus(&f, &["uninstall"]));
  assert_eq!(config(&f), before);
}

#[test]
fn status_reports_the_wrapper_setting() {
  let f = fixture();
  let out = ok(damasmus(&f, &["install", "--status"]));
  assert!(out.contains("not set"), "{out}");
  ok(damasmus(&f, &["install"]));
  let out = ok(damasmus(&f, &["install", "--status"]));
  assert!(out.contains(&exe()), "{out}");
}

#[test]
fn install_and_uninstall_write_through_a_symlinked_cargo_config() {
  let f = fixture();
  let real = f.home.join("dotfiles/cargo-config.toml");
  let link = f.cargo_home.join("config.toml");
  fs::create_dir_all(real.parent().unwrap()).unwrap();
  fs::create_dir_all(&f.cargo_home).unwrap();
  fs::write(&real, "[net]\ngit-fetch-with-cli = true\n").unwrap();
  std::os::unix::fs::symlink(&real, &link).unwrap();

  ok(damasmus(&f, &["install"]));
  assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
  let installed = fs::read_to_string(&real).unwrap();
  assert!(installed.contains(&format!("rustc-wrapper = \"{}\"", exe())), "{installed}");
  assert!(installed.contains("git-fetch-with-cli = true"), "{installed}");

  ok(damasmus(&f, &["uninstall"]));
  assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
  let removed = fs::read_to_string(&real).unwrap();
  assert!(!removed.contains("rustc-wrapper"), "{removed}");
  assert!(removed.contains("git-fetch-with-cli = true"), "{removed}");
}
