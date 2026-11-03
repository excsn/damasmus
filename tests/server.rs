use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

struct Fixture {
  _dir: tempfile::TempDir,
  root: PathBuf,
  store: PathBuf,
  state: PathBuf,
}

impl Drop for Fixture {
  fn drop(&mut self) {
    let _ = damasmus(self, &["server", "--stop"]);
  }
}

fn write(path: &Path, text: &str) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, text).unwrap();
}

fn fixture_at(state: Option<PathBuf>) -> Fixture {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().canonicalize().unwrap();
  write(
    &root.join("shared/Cargo.toml"),
    "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
  );
  write(&root.join("shared/src/lib.rs"), "pub fn n() -> u32 { 41 + 1 }\n");
  for p in ["p1", "p2"] {
    write(
      &root.join(format!("{p}/Cargo.toml")),
      &format!(
        "[package]\nname = \"{p}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = {{ path = \"../shared\" }}\n"
      ),
    );
    write(&root.join(format!("{p}/src/main.rs")), "fn main() { println!(\"{}\", shared::n()); }\n");
  }
  Fixture {
    store: root.join("store"),
    state: state.unwrap_or_else(|| root.join("st")),
    root,
    _dir: dir,
  }
}

fn damasmus(f: &Fixture, args: &[&str]) -> Output {
  Command::new(DAMASMUS)
    .args(args)
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap()
}

fn cargo(f: &Fixture, project: &str, mode: Option<&str>) -> Output {
  let mut command = Command::new("cargo");
  command
    .args(["build", "--offline"])
    .current_dir(f.root.join(project))
    .env("RUSTC_WRAPPER", DAMASMUS)
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("CARGO_TARGET_DIR", f.root.join(format!("{project}/target")))
    .env("CARGO_INCREMENTAL", "0")
    .env_remove("RUSTFLAGS")
    .env_remove("DAMASMUS_MODE");
  if let Some(mode) = mode {
    command.env("DAMASMUS_MODE", mode);
  }
  let out = command.output().unwrap();
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  out
}

fn hits(f: &Fixture) -> u64 {
  let text = String::from_utf8_lossy(&damasmus(f, &["cache", "stats"]).stdout).into_owned();
  text
    .lines()
    .find_map(|l| l.strip_prefix("Hits:"))
    .unwrap()
    .trim()
    .parse()
    .unwrap()
}

fn status(f: &Fixture) -> Option<String> {
  let out = damasmus(f, &["server", "--status"]);
  out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn field(status: &str, name: &str) -> u64 {
  let words: Vec<&str> = status.split_whitespace().collect();
  let at = words.iter().position(|w| *w == name).unwrap_or_else(|| panic!("no {name} in {status}"));
  words[at + 1].parse().unwrap()
}

#[test]
fn a_wrapper_starts_the_server_and_the_second_build_reads_digests_from_its_memo() {
  let f = fixture_at(None);
  assert!(status(&f).is_none(), "no server before the first build");

  cargo(&f, "p1", None);
  let after_first = status(&f).expect("the first wrapper started a server");
  assert!(field(&after_first, "hashed") > 0, "{after_first}");

  cargo(&f, "p2", None);
  assert_eq!(hits(&f), 1);
  let after_second = status(&f).unwrap();
  assert!(
    field(&after_second, "memo") > field(&after_first, "memo"),
    "the second build reused digests: {after_first} then {after_second}"
  );
  assert!(field(&after_second, "hits") >= 1, "{after_second}");
}

#[test]
fn local_and_server_invocations_share_one_store() {
  let f = fixture_at(None);
  cargo(&f, "p1", Some("local"));
  assert!(status(&f).is_none(), "local mode starts no server");

  cargo(&f, "p2", None);
  assert_eq!(hits(&f), 1, "the server-mode build hit the entry the local build stored");
}

#[test]
fn an_unusable_socket_path_falls_back_at_once() {
  let dir = tempfile::tempdir().unwrap();
  let long = dir.path().canonicalize().unwrap().join("x".repeat(120));
  let started = Instant::now();
  assert!(damasmus::cache::client::Client::connect_or_start(&long).is_err());
  assert!(
    started.elapsed() < Duration::from_millis(100),
    "took {:?} to give up on a socket path that cannot exist",
    started.elapsed()
  );
}

#[test]
fn builds_still_work_when_no_server_can_start() {
  let dir = tempfile::tempdir().unwrap();
  let long = dir.path().canonicalize().unwrap().join("x".repeat(120));
  let f = fixture_at(Some(long));
  cargo(&f, "p1", None);
  cargo(&f, "p2", None);
  assert_eq!(hits(&f), 1);
}

#[test]
fn stop_ends_the_server_and_removes_its_socket() {
  let f = fixture_at(None);
  cargo(&f, "p1", None);
  assert!(f.state.join("server.sock").exists());

  assert!(damasmus(&f, &["server", "--stop"]).status.success());
  let deadline = Instant::now() + Duration::from_secs(5);
  while f.state.join("server.sock").exists() && Instant::now() < deadline {
    std::thread::sleep(Duration::from_millis(20));
  }
  assert!(!f.state.join("server.sock").exists());
  assert!(status(&f).is_none());
}

#[test]
fn idle_secs_zero_keeps_the_server_running() {
  let f = fixture_at(None);
  let mut child = Command::new(DAMASMUS)
    .args(["server", "--idle-secs", "0"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .spawn()
    .unwrap();
  let deadline = Instant::now() + Duration::from_secs(5);
  while status(&f).is_none() && Instant::now() < deadline {
    if child.try_wait().unwrap().is_some() {
      break;
    }
    std::thread::sleep(Duration::from_millis(20));
  }
  std::thread::sleep(Duration::from_millis(1500));
  let exited = child.try_wait().unwrap();
  if exited.is_none() {
    let _ = damasmus(&f, &["server", "--stop"]);
    let _ = child.wait();
  }
  assert!(exited.is_none(), "the server exited with --idle-secs 0: {exited:?}");
}
