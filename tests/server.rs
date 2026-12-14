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

#[test]
fn with_no_logging_config_the_server_logs_to_stdout() {
  let f = fixture_at(None);
  let child = Command::new(DAMASMUS)
    .args(["server", "--idle-secs", "0"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("DAMASMUS_LOG_CONFIG", f.root.join("no-logging.yaml"))
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .unwrap();
  let deadline = Instant::now() + Duration::from_secs(5);
  while status(&f).is_none() && Instant::now() < deadline {
    std::thread::sleep(Duration::from_millis(20));
  }
  let _ = damasmus(&f, &["server", "--stop"]);
  let out = child.wait_with_output().unwrap();
  let said = String::from_utf8_lossy(&out.stdout);
  assert!(said.contains("damasmus server listening"), "stdout: {said}\nstderr: {}", String::from_utf8_lossy(&out.stderr));
}

mod pruning {
  use super::*;
  use damasmus::cache::client::Client;
  use damasmus::cache::protocol::{Request, Response, ServerStats};
  use damasmus::server::{PruneSchedule, ServerOptions, serve};

  const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";

  /// Adds an object file no debug map names to the target dir under `roots`.
  fn stale_object(roots: &Path, name: &str) -> PathBuf {
    let target = roots.join("p/target");
    write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG);
    let object = target.join("debug/deps").join(name);
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    fs::write(&object, [0xcf, 0xfa, 0xed, 0xfe]).unwrap();
    object
  }

  fn options(root: &Path, every: Duration) -> ServerOptions {
    ServerOptions {
      state_dir: root.join("st"),
      store_dir: root.join("store"),
      budget_bytes: u64::MAX,
      compress_after: Duration::MAX,
      threads: 2,
      idle: Duration::ZERO,
      gc_every: Duration::from_secs(600),
      prune: Some(PruneSchedule {
        roots: vec![root.join("roots")],
        keep_builds: 8,
        fallback: Duration::from_secs(14 * 24 * 3600),
        max_size: None,
        every,
        check_every: Duration::from_millis(50),
      }),
    }
  }

  async fn ask(state: PathBuf, request: Request) -> Response {
    tokio::task::spawn_blocking(move || {
      let started = Instant::now();
      loop {
        match Client::connect(&state).and_then(|client| client.request(&request)) {
          Ok(response) => return response,
          Err(e) if started.elapsed() > Duration::from_secs(10) => panic!("no server answered: {e}"),
          Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
      }
    })
    .await
    .unwrap()
  }

  async fn stats(state: &Path) -> ServerStats {
    match ask(state.to_path_buf(), Request::Stats).await {
      Response::Stats(stats) => stats,
      other => panic!("{other:?}"),
    }
  }

  async fn gone_within(path: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while path.exists() && started.elapsed() < limit {
      tokio::time::sleep(Duration::from_millis(25)).await;
    }
    !path.exists()
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_file_many_requests_ask_for_at_once_is_hashed_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let rlib = root.join("libbig-0123456789abcdef.rlib");
    fs::write(&rlib, vec![7u8; 64 << 20]).unwrap();
    let server = tokio::spawn(serve(ServerOptions { prune: None, ..options(&root, Duration::from_secs(3600)) }));
    stats(&state).await;

    let asks: Vec<_> = (0..16).map(|_| tokio::spawn(ask(state.clone(), Request::Digest { paths: vec![rlib.clone()] }))).collect();
    for asked in asks {
      assert!(matches!(asked.await.unwrap(), Response::Digests { ref digests } if digests[0].is_some()));
    }
    let after = stats(&state).await;
    assert_eq!(after.digests_hashed, 1, "{after:?}");
    server.abort();
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn the_server_prunes_its_roots_when_a_prune_is_due_and_not_before() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let first = stale_object(&root.join("roots"), "x-0123456789abcdef.1cgu.1old.rcgu.o");

    let server = tokio::spawn(serve(options(&root, Duration::from_millis(100))));
    assert!(gone_within(&first, Duration::from_secs(15)).await, "no prune ran");
    let counted = stats(&state).await;
    assert!(counted.prunes >= 1, "{counted:?}");
    assert!(counted.last_prune_secs_ago.is_some_and(|ago| ago < 60), "{counted:?}");
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();

    let second = stale_object(&root.join("roots"), "x-0123456789abcdef.1cgu.2old.rcgu.o");
    let server = tokio::spawn(serve(options(&root, Duration::from_secs(3600))));
    assert_eq!(stats(&state).await.prunes, 0);
    assert!(!gone_within(&second, Duration::from_millis(600)).await, "the last prune was a moment ago, by an earlier server");
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn the_server_prunes_the_target_dirs_builds_recorded_with_no_roots_configured() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let object = stale_object(&root.join("elsewhere"), "x-0123456789abcdef.1cgu.1old.rcgu.o");
    let records = state.join("targets");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join("built-in"), root.join("elsewhere/p/target").as_os_str().as_bytes()).unwrap();
    fs::write(records.join("removed-since"), root.join("removed/target").as_os_str().as_bytes()).unwrap();
    fs::create_dir_all(root.join("moved/target/notes")).unwrap();
    fs::write(records.join("moved-since"), root.join("moved/target").as_os_str().as_bytes()).unwrap();

    let mut without_roots = options(&root, Duration::from_millis(100));
    without_roots.prune.as_mut().unwrap().roots.clear();
    let server = tokio::spawn(serve(without_roots));
    assert!(gone_within(&object, Duration::from_secs(15)).await, "no prune reached the recorded target dir");
    assert!(gone_within(&records.join("removed-since"), Duration::from_secs(5)).await, "the record of a target dir that is gone stays");
    assert!(gone_within(&records.join("moved-since"), Duration::from_secs(5)).await, "the record of a path that is no longer a target dir stays");
    assert!(records.join("built-in").exists());
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn the_server_prunes_a_recorded_target_dir_that_has_no_tag() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let target = root.join("made-before-cargo/target");
    fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
    let object = target.join("debug/deps/x-0123456789abcdef.1cgu.1old.rcgu.o");
    fs::create_dir_all(object.parent().unwrap()).unwrap();
    fs::write(&object, [0xcf, 0xfa, 0xed, 0xfe]).unwrap();
    fs::create_dir_all(state.join("targets")).unwrap();
    fs::write(state.join("targets/built-in"), target.as_os_str().as_bytes()).unwrap();

    let mut without_roots = options(&root, Duration::from_millis(100));
    without_roots.prune.as_mut().unwrap().roots.clear();
    let server = tokio::spawn(serve(without_roots));
    assert!(gone_within(&object, Duration::from_secs(15)).await, "no prune reached the untagged target dir");
    assert!(state.join("targets/built-in").exists(), "its record was dropped though it is still a target dir");
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_server_with_no_target_dir_to_prune_counts_no_prune() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let mut nothing_known = options(&root, Duration::from_millis(100));
    nothing_known.prune.as_mut().unwrap().roots.clear();

    let server = tokio::spawn(serve(nothing_known));
    stats(&state).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let counted = stats(&state).await;
    assert_eq!((counted.prunes, counted.last_prune_secs_ago), (0, None), "{counted:?}");
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();
  }

  #[tokio::test(flavor = "multi_thread")]
  async fn a_server_without_a_schedule_prunes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let object = stale_object(&root.join("roots"), "x-0123456789abcdef.1cgu.1old.rcgu.o");

    let server = tokio::spawn(serve(ServerOptions { prune: None, ..options(&root, Duration::from_millis(100)) }));
    assert_eq!(stats(&state).await.prunes, 0);
    assert!(!gone_within(&object, Duration::from_millis(600)).await);
    ask(state.clone(), Request::Stop).await;
    server.await.unwrap().unwrap();
  }
}
