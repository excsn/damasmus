//! Real Cargo builds through the wrapper, then `damasmus prune`, `dedup` or `cache gc`, then
//! the same build again, which must compile nothing. Crates come from the local registry
//! cache with `--offline`: a test whose crates or toolchain are not there says
//! `SKIPPED <test>: <why>` on stderr and passes.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

struct Sandbox {
  _dir: tempfile::TempDir,
  root: PathBuf,
  state: PathBuf,
  store: PathBuf,
  server_mode: bool,
}

impl Drop for Sandbox {
  fn drop(&mut self) {
    if self.server_mode {
      let _ = self.damasmus(&self.root, &["server", "--stop"]);
    }
  }
}

impl Sandbox {
  fn new() -> Self {
    Sandbox::in_mode(false)
  }

  fn with_server() -> Self {
    Sandbox::in_mode(true)
  }

  fn in_mode(server_mode: bool) -> Self {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    Sandbox {
      state: root.join("state"),
      store: root.join("store"),
      root,
      _dir: dir,
      server_mode,
    }
  }

  fn workspace(&self, name: &str, files: &[(&str, String)]) -> PathBuf {
    let dir = self.root.join(name);
    for (path, text) in files {
      write(&dir.join(path), text);
    }
    dir
  }

  fn command(&self, program: &str, dir: &Path) -> Command {
    let mut command = Command::new(program);
    command
      .current_dir(dir)
      .env("RUSTC_WRAPPER", DAMASMUS)
      .env("DAMASMUS_STATE_DIR", &self.state)
      .env("DAMASMUS_STORE", &self.store)
      .env("DAMASMUS_CONFIG", self.root.join("config.yaml"))
      .env("CARGO_TERM_COLOR", "never")
      .env_remove("RUSTFLAGS")
      .env_remove("CARGO_ENCODED_RUSTFLAGS")
      .env_remove("CARGO_BUILD_TARGET_DIR")
      .env("CARGO_TARGET_DIR", dir.join("target"));
    if !self.server_mode {
      command.env("DAMASMUS_MODE", "local");
    }
    command
  }

  fn cargo(&self, dir: &Path, args: &[&str]) -> Output {
    self.cargo_with(dir, args, None)
  }

  fn cargo_with(&self, dir: &Path, args: &[&str], target_dir: Option<&Path>) -> Output {
    let (toolchain, args) = match args.first() {
      Some(first) if first.starts_with('+') => (Some(*first), &args[1..]),
      _ => (None, args),
    };
    let mut command = self.command("cargo", dir);
    command.args(toolchain).args(args).args(["--offline", "-v"]);
    if let Some(target_dir) = target_dir {
      command.env("CARGO_TARGET_DIR", target_dir);
    }
    command.output().unwrap()
  }

  /// Runs `cargo` and asserts it succeeds. Returns what it printed on stderr.
  fn build(&self, dir: &Path, args: &[&str]) -> String {
    let out = self.cargo(dir, args);
    let said = text(&out.stderr);
    assert!(out.status.success(), "cargo {args:?} in {} failed:\n{said}", dir.display());
    said
  }

  /// The first build of a test: `None` after saying SKIPPED when Cargo cannot resolve the
  /// pinned crates offline.
  fn first_build(&self, test: &str, dir: &Path, args: &[&str]) -> Option<String> {
    let out = self.cargo(dir, args);
    let said = text(&out.stderr);
    if !out.status.success() && (said.contains("--offline") || said.contains("failed to select a version") || said.contains("no matching package")) {
      skip(test, "its pinned crates are not in the local registry cache");
      return None;
    }
    assert!(out.status.success(), "cargo {args:?} in {} failed:\n{said}", dir.display());
    Some(said)
  }

  fn assert_fresh(&self, dir: &Path, args: &[&str], after: &str) {
    let again = recompiled(&self.build(dir, args));
    assert!(again.is_empty(), "cargo {args:?} in {} after {after} compiled {again:?}", dir.display());
  }

  fn damasmus(&self, dir: &Path, args: &[&str]) -> Output {
    self.command(DAMASMUS, dir).args(args).output().unwrap()
  }

  /// Prunes `target` and asserts it ran without an error. Returns its report.
  fn prune(&self, target: &Path, extra: &[&str]) -> String {
    let mut args = vec!["prune", target.to_str().unwrap()];
    args.extend_from_slice(extra);
    let out = self.damasmus(&self.root, &args);
    let said = text(&out.stdout);
    assert!(out.status.success() && said.contains("Errors: 0"), "prune {extra:?} of {}:\n{said}{}", target.display(), text(&out.stderr));
    said
  }

  /// `cargo build` from an empty target dir with `envs` set. Asserts it succeeds.
  fn clean_build(&self, dir: &Path, args: &[&str], envs: &[(&str, &str)]) {
    let _ = std::fs::remove_dir_all(dir.join("target"));
    let out = self.command("cargo", dir).args(args).args(["--offline", "-v"]).envs(envs.iter().copied()).output().unwrap();
    assert!(out.status.success(), "cargo {args:?} with {envs:?}:\n{}", text(&out.stderr));
  }

  fn hits(&self) -> u64 {
    let stats = text(&self.damasmus(&self.root, &["cache", "stats"]).stdout);
    stats.lines().find_map(|line| line.strip_prefix("Hits: ")).and_then(|n| n.trim().parse().ok()).unwrap_or(0)
  }

  fn run(&self, dir: &Path, program: &str) -> String {
    let out = self.command(&dir.join("target/debug").join(program).to_string_lossy(), dir).output().unwrap();
    text(&out.stdout).trim().to_string()
  }
}

fn write(path: &Path, text: &str) {
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  std::fs::write(path, text).unwrap();
}

fn text(bytes: &[u8]) -> String {
  String::from_utf8_lossy(bytes).into_owned()
}

fn skip(test: &str, why: &str) {
  let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
}

/// The packages Cargo compiled or checked, by the status lines it printed.
fn recompiled(stderr: &str) -> Vec<String> {
  stderr
    .lines()
    .map(str::trim_start)
    .filter(|line| ["Compiling ", "Checking ", "Documenting "].iter().any(|status| line.starts_with(status)))
    .map(str::to_string)
    .collect()
}

fn manifest(name: &str, deps: &str, extra: &str) -> String {
  format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{deps}\n{extra}\n")
}

fn app(deps: &str, main: &str) -> Vec<(&'static str, String)> {
  vec![("Cargo.toml", manifest("app", deps, "")), ("src/main.rs", main.to_string())]
}

const ITOA_MAIN: &str = "fn main() { println!(\"{}\", itoa::Buffer::new().format(7)); }\n";
const SERDE_MAIN: &str = "#[derive(serde::Serialize)] struct S;\nfn main() { let _ = S; println!(\"{}\", itoa::Buffer::new().format(7)); }\n";
const SERDE_DEPS: &str = "serde = { version = \"=1.0.228\", features = [\"derive\"] }\nitoa = \"=1.0.15\"";

fn kill_tree(pid: u32) {
  let children = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
  for child in text(&children.stdout).split_whitespace().filter_map(|p| p.parse().ok()) {
    kill_tree(child);
  }
  // SAFETY: kill with a pid this test started or found under one it started.
  unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

#[test]
fn a_failed_library_compile_is_pruned_without_error_and_the_fixed_build_stays_fresh() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::word()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "", "")),
    ("lib/src/lib.rs", "pub fn word() -> &'static str { \"one\" }\n".into()),
  ]);
  s.build(&ws, &["build"]);
  write(&ws.join("lib/src/lib.rs"), "pub fn word() -> &'static str { nope }\n");
  assert!(!s.cargo(&ws, &["build"]).status.success());
  s.prune(&ws.join("target"), &[]);
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  write(&ws.join("lib/src/lib.rs"), "pub fn word() -> &'static str { \"two\" }\n");
  s.build(&ws, &["build"]);
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build"], "a failed then fixed library");
  assert_eq!(s.run(&ws, "app"), "two");
}

#[test]
fn failed_binary_proc_macro_and_build_script_compiles_are_pruned_without_error() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"mac\", \"gen\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "mac = { path = \"../mac\" }\ngen = { path = \"../gen\" }", "")),
    ("app/src/main.rs", "mac::hello!();\nfn main() { hello(); println!(\"{}\", gen::N); }\n".into()),
    ("mac/Cargo.toml", manifest("mac", "", "[lib]\nproc-macro = true\n")),
    ("mac/src/lib.rs", "use proc_macro::TokenStream;\n#[proc_macro]\npub fn hello(_: TokenStream) -> TokenStream { \"fn hello() {}\".parse().unwrap() }\n".into()),
    ("gen/Cargo.toml", manifest("gen", "", "")),
    ("gen/build.rs", "fn main() { let out = std::env::var(\"OUT_DIR\").unwrap(); std::fs::write(format!(\"{out}/n.rs\"), \"pub const N: u32 = 1;\").unwrap(); }\n".into()),
    ("gen/src/lib.rs", "include!(concat!(env!(\"OUT_DIR\"), \"/n.rs\"));\n".into()),
  ]);
  s.build(&ws, &["build"]);
  let breaks = [
    ("app/src/main.rs", "fn main() { nope }\n"),
    ("mac/src/lib.rs", "use proc_macro::TokenStream;\n#[proc_macro]\npub fn hello(_: TokenStream) -> TokenStream { nope }\n"),
    ("gen/build.rs", "fn main() { nope }\n"),
    ("gen/build.rs", "fn main() { panic!(\"fails at run time\") }\n"),
  ];
  for (path, broken) in breaks {
    let original = std::fs::read_to_string(ws.join(path)).unwrap();
    write(&ws.join(path), broken);
    assert!(!s.cargo(&ws, &["build"]).status.success(), "{path} was meant to fail");
    s.prune(&ws.join("target"), &["--keep-builds", "1"]);
    write(&ws.join(path), &original);
    s.build(&ws, &["build"]);
    s.prune(&ws.join("target"), &["--keep-builds", "1"]);
    s.assert_fresh(&ws, &["build"], &format!("a failed {path}"));
  }
  assert_eq!(s.run(&ws, "app"), "1");
}

#[test]
fn a_killed_build_is_pruned_without_error_and_the_next_build_stays_fresh() {
  const TEST: &str = "a_killed_build_is_pruned_without_error_and_the_next_build_stays_fresh";
  let s = Sandbox::new();
  let ws = s.workspace("ws", &app("regex = \"=1.11.1\"\nserde = { version = \"=1.0.228\", features = [\"derive\"] }", "fn main() { let _ = regex::Regex::new(\"a\"); }\n"));
  if !s.cargo(&ws, &["fetch"]).status.success() {
    return skip(TEST, "its pinned crates are not in the local registry cache");
  }
  for delay in [1500, 3000, 6000] {
    let _ = std::fs::remove_dir_all(ws.join("target"));
    let mut build = s.command("cargo", &ws).args(["build", "--offline"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(delay));
    kill_tree(build.id());
    let _ = build.wait();
    s.prune(&ws.join("target"), &[]);
    s.prune(&ws.join("target"), &["--keep-builds", "1"]);
    s.build(&ws, &["build"]);
    s.prune(&ws.join("target"), &["--keep-builds", "1"]);
    s.assert_fresh(&ws, &["build"], &format!("a build killed after {delay} ms"));
  }
}

#[test]
fn a_feature_flip_keeps_both_builds_fresh_within_keep_builds() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "[features]\nx = [\"lib/x\"]\n")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::word()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "itoa = { version = \"=1.0.15\", optional = true }", "[features]\nx = [\"dep:itoa\"]\n")),
    ("lib/src/lib.rs", "#[cfg(feature = \"x\")]\npub fn word() -> &'static str { \"x\" }\n#[cfg(not(feature = \"x\"))]\npub fn word() -> &'static str { \"plain\" }\n".into()),
  ]);
  let Some(_) = s.first_build("a_feature_flip_keeps_both_builds_fresh_within_keep_builds", &ws, &["build"]) else { return };
  s.build(&ws, &["build", "--features", "x"]);
  s.build(&ws, &["build"]);
  s.prune(&ws.join("target"), &[]);
  s.assert_fresh(&ws, &["build"], "plain after x");
  s.assert_fresh(&ws, &["build", "--features", "x"], "x within keepBuilds");
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build", "--features", "x"], "x, the last build, with keep 1");
}

#[test]
fn a_bumped_version_and_a_dropped_dependency_go_with_keep_one_and_the_build_stays_fresh() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &app("itoa = \"=1.0.14\"\nmemchr = \"=2.7.4\"", ITOA_MAIN));
  let Some(_) = s.first_build("a_bumped_version_and_a_dropped_dependency_go_with_keep_one_and_the_build_stays_fresh", &ws, &["build"]) else { return };
  write(&ws.join("Cargo.toml"), &manifest("app", "itoa = \"=1.0.15\"\nmemchr = \"=2.7.4\"", ""));
  s.build(&ws, &["build"]);
  write(&ws.join("Cargo.toml"), &manifest("app", "itoa = \"=1.0.15\"", ""));
  s.build(&ws, &["build"]);
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build"], "a bump and a dropped dependency");
  let memchr: Vec<String> = std::fs::read_dir(ws.join("target/debug/deps"))
    .unwrap()
    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
    .filter(|name| name.contains("memchr"))
    .collect();
  assert!(memchr.is_empty(), "the dropped dependency's files are still there: {memchr:?}");
}

#[test]
fn renamed_dependencies_stay_fresh_after_prune() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &app(
    "num = { package = \"itoa\", version = \"=1.0.15\" }\nold = { package = \"cfg-if\", version = \"=0.1.10\", optional = true }",
    "fn main() { println!(\"{}\", num::Buffer::new().format(7)); }\n",
  ));
  let Some(_) = s.first_build("renamed_dependencies_stay_fresh_after_prune", &ws, &["build"]) else { return };
  s.build(&ws, &["build", "--features", "old"]);
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build", "--features", "old"], "renamed dependencies");
}

#[test]
fn check_test_doc_examples_and_release_stay_fresh_after_prune() {
  let s = Sandbox::new();
  let mut files = app("itoa = \"=1.0.15\"\n\n[dev-dependencies]\nmemchr = \"=2.7.4\"", ITOA_MAIN);
  files.push(("src/lib.rs", "/// Doc.\npub fn f() -> u8 { 1 }\n#[cfg(test)]\nmod tests { #[test] fn t() { let _ = memchr::memchr(b'a', b\"a\"); } }\n".into()));
  files.push(("examples/ex.rs", "fn main() {}\n".into()));
  let ws = s.workspace("ws", &files);
  let runs: [&[&str]; 7] = [&["build"], &["check"], &["test", "--no-run"], &["doc"], &["build", "--examples"], &["build", "--release"], &["check", "--release"]];
  let Some(_) = s.first_build("check_test_doc_examples_and_release_stay_fresh_after_prune", &ws, runs[0]) else { return };
  for args in &runs[1..] {
    s.build(&ws, args);
  }
  let clippy = s.cargo(&ws, &["clippy"]).status.success();
  s.prune(&ws.join("target"), &[]);
  for args in runs {
    s.assert_fresh(&ws, args, "a prune with the default keep");
  }
  if clippy {
    s.assert_fresh(&ws, &["clippy"], "a prune with the default keep");
  }
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, runs[6], "a prune keeping the last build");
}

#[test]
fn a_target_triple_and_a_custom_profile_stay_fresh_after_prune() {
  let s = Sandbox::new();
  let triple = if cfg!(target_arch = "aarch64") { "aarch64-apple-darwin" } else { "x86_64-apple-darwin" };
  let ws = s.workspace("ws", &[
    ("Cargo.toml", manifest("app", SERDE_DEPS, "[profile.fast]\ninherits = \"release\"\nopt-level = 1\n")),
    ("src/main.rs", SERDE_MAIN.into()),
  ]);
  let Some(_) = s.first_build("a_target_triple_and_a_custom_profile_stay_fresh_after_prune", &ws, &["build", "--target", triple]) else { return };
  s.build(&ws, &["build", "--profile", "fast"]);
  s.build(&ws, &["build", "--target", triple]);
  s.prune(&ws.join("target"), &[]);
  s.assert_fresh(&ws, &["build", "--target", triple], "--target");
  s.assert_fresh(&ws, &["build", "--profile", "fast"], "a custom profile");
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build", "--profile", "fast"], "a custom profile, the last build, with keep 1");
}

#[test]
fn units_an_older_toolchain_built_go_once_only_the_newer_one_builds() {
  const TEST: &str = "units_an_older_toolchain_built_go_once_only_the_newer_one_builds";
  let old = "+1.81.0";
  let installed = Command::new("rustup").args(["toolchain", "list"]).output().map(|o| text(&o.stdout)).unwrap_or_default();
  if !installed.lines().any(|line| line.starts_with("1.81.0")) {
    return skip(TEST, "the 1.81.0 toolchain is not installed");
  }
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::n()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "", "")),
    ("lib/src/lib.rs", "pub fn n() -> u8 { 5 }\n".into()),
  ]);
  s.build(&ws, &[old, "build"]);
  s.build(&ws, &["build"]);
  s.prune(&ws.join("target"), &[]);
  s.assert_fresh(&ws, &["build"], "stable after 1.81");
  s.build(&ws, &[old, "build"]);
  s.prune(&ws.join("target"), &[]);
  s.assert_fresh(&ws, &[old, "build"], "1.81 and stable both recent");
  s.assert_fresh(&ws, &["build"], "1.81 and stable both recent");
  s.build(&ws, &[old, "build"]);
  s.build(&ws, &["build"]);
  let said = s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  assert!(said.contains("built by a toolchain no recent build used"), "{said}");
  s.assert_fresh(&ws, &["build"], "the 1.81 units went");
}

#[test]
fn an_edited_path_dependency_outside_the_workspace_stays_fresh_after_prune() {
  let s = Sandbox::new();
  let outside = s.workspace("outside", &[("Cargo.toml", manifest("outside", "", "")), ("src/lib.rs", "pub fn n() -> u8 { 3 }\n".into())]);
  let ws = s.workspace("ws", &app(&format!("outside = {{ path = \"{}\" }}", outside.display()), "fn main() { println!(\"{}\", outside::n()); }\n"));
  s.build(&ws, &["build"]);
  write(&outside.join("src/lib.rs"), "pub fn n() -> u8 { 4 }\n");
  s.build(&ws, &["build"]);
  s.prune(&ws.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&ws, &["build"], "an edit outside the workspace");
  assert_eq!(s.run(&ws, "app"), "4");
}

#[test]
fn a_target_dir_built_from_store_hits_stays_fresh_and_shares_every_compiled_output() {
  let s = Sandbox::new();
  let first = s.workspace("a", &app(SERDE_DEPS, SERDE_MAIN));
  let Some(_) = s.first_build("a_target_dir_built_from_store_hits_stays_fresh_and_shares_every_compiled_output", &first, &["build"]) else { return };
  let second = s.workspace("b", &app(SERDE_DEPS, SERDE_MAIN));
  s.build(&second, &["build"]);
  s.prune(&second.join("target"), &["--keep-builds", "1"]);
  s.assert_fresh(&second, &["build"], "a build from store hits");
  let out = s.damasmus(&s.root, &["dedup", "--dry-run", "--list", "--min-age-secs", "0", first.to_str().unwrap(), second.to_str().unwrap()]);
  assert!(out.status.success(), "{}", text(&out.stderr));
  let unshared: Vec<String> = text(&out.stdout)
    .lines()
    .filter(|line| line.contains(" <- ") && [".rlib ", ".rmeta ", ".dylib "].iter().any(|ext| line.contains(ext)))
    .map(str::to_string)
    .collect();
  assert!(unshared.is_empty(), "compiled outputs restored from the store do not share its blocks: {unshared:?}");
}

#[test]
fn builds_succeed_while_gc_removes_or_compresses_the_store() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &app(SERDE_DEPS, SERDE_MAIN));
  let Some(_) = s.first_build("builds_succeed_while_gc_removes_or_compresses_the_store", &ws, &["build"]) else { return };
  let runs = AtomicUsize::new(0);
  for budget in ["0", "1000"] {
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
      scope.spawn(|| {
        while !stop.load(Ordering::Relaxed) {
          let _ = s.damasmus(&s.root, &["cache", "gc", "--budget-gib", budget, "--compress-after-hours", "0"]);
          runs.fetch_add(1, Ordering::Relaxed);
        }
      });
      for round in 0..4 {
        let _ = std::fs::remove_dir_all(ws.join("target"));
        let out = s.cargo(&ws, &["build"]);
        let built = out.status.success() && s.run(&ws, "app") == "7";
        stop.store(true, Ordering::Relaxed);
        assert!(built, "build {round} with gc --budget-gib {budget} alongside:\n{}", text(&out.stderr));
        stop.store(false, Ordering::Relaxed);
      }
      stop.store(true, Ordering::Relaxed);
    });
  }
  assert!(runs.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_build_finishes_when_the_server_is_killed_partway_and_the_next_build_starts_another() {
  let s = Sandbox::with_server();
  let ws = s.workspace("ws", &app(SERDE_DEPS, SERDE_MAIN));
  if !s.cargo(&ws, &["fetch"]).status.success() {
    return skip("a_build_finishes_when_the_server_is_killed_partway_and_the_next_build_starts_another", "its pinned crates are not in the local registry cache");
  }
  for delay in [500, 1500] {
    let _ = std::fs::remove_dir_all(ws.join("target"));
    let build = s.command("cargo", &ws).args(["build", "--offline"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(delay));
    let status = text(&s.damasmus(&s.root, &["server", "--status"]).stdout);
    if let Some(pid) = status.lines().next().and_then(|line| line.strip_prefix("pid ")).and_then(|rest| rest.split_whitespace().next()).and_then(|pid| pid.parse::<i32>().ok()) {
      // SAFETY: kill of the server this sandbox's wrappers started.
      unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    let out = build.wait_with_output().unwrap();
    assert!(out.status.success(), "build with the server killed after {delay} ms:\n{}", text(&out.stderr));
    assert_eq!(s.run(&ws, "app"), "7");
  }
  std::thread::sleep(Duration::from_millis(500));
  let _ = std::fs::remove_dir_all(ws.join("target"));
  s.build(&ws, &["build"]);
  let status = s.damasmus(&s.root, &["server", "--status"]);
  assert!(status.status.success() && text(&status.stdout).starts_with("pid "), "no server answers after the next build: {}", text(&status.stdout));
}

#[test]
fn concurrent_builds_into_an_empty_store_all_succeed() {
  let s = Sandbox::new();
  let dirs: Vec<PathBuf> = (0..4).map(|i| s.workspace(&format!("ws{i}"), &app(SERDE_DEPS, SERDE_MAIN))).collect();
  if !s.cargo(&dirs[0], &["fetch"]).status.success() {
    return skip("concurrent_builds_into_an_empty_store_all_succeed", "its pinned crates are not in the local registry cache");
  }
  let builds: Vec<_> = dirs.iter().map(|dir| s.command("cargo", dir).args(["build", "--offline"]).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()).collect();
  for (dir, build) in dirs.iter().zip(builds) {
    let out = build.wait_with_output().unwrap();
    assert!(out.status.success(), "concurrent build in {}:\n{}", dir.display(), text(&out.stderr));
    assert_eq!(s.run(dir, "app"), "7");
  }
}

#[test]
fn edits_after_a_restored_incremental_session_build_the_edited_code() {
  let s = Sandbox::new();
  let files = [
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".to_string()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "")),
    ("app/src/main.rs", "fn main() { println!(\"{} {}\", lib::word(), lib::n()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "", "")),
    ("lib/src/lib.rs", "pub fn word() -> &'static str { \"one\" }\npub fn n() -> u32 { 1 }\n".into()),
  ];
  let first = s.workspace("a", &files);
  let second = s.workspace("b", &files);
  s.build(&first, &["build"]);
  s.build(&second, &["build"]);
  for (word, n) in [("two", 2), ("three", 3), ("one", 1)] {
    write(&second.join("lib/src/lib.rs"), &format!("pub fn word() -> &'static str {{ \"{word}\" }}\npub fn n() -> u32 {{ {n} }}\n"));
    s.build(&second, &["build"]);
    assert_eq!(s.run(&second, "app"), format!("{word} {n}"));
  }
  write(&second.join("app/src/main.rs"), "fn main() { println!(\"app {} {}\", lib::word(), lib::n()); }\n");
  s.build(&second, &["build"]);
  assert_eq!(s.run(&second, "app"), "app one 1");
  assert_eq!(s.run(&first, "app"), "one 1");
}

#[test]
fn two_workspaces_sharing_a_target_dir_stay_fresh_after_prune() {
  let s = Sandbox::new();
  let shared = s.root.join("shared_target");
  let a = s.workspace("a", &app("itoa = \"=1.0.14\"\nmemchr = \"=2.7.4\"", ITOA_MAIN));
  let b = s.workspace("b", &[
    ("Cargo.toml", manifest("app2", "itoa = \"=1.0.15\"\ncfg-if = { version = \"=1.0.0\", optional = true }", "[features]\nx = [\"dep:cfg-if\"]\n")),
    ("src/main.rs", ITOA_MAIN.into()),
  ]);
  let build = |dir: &Path, args: &[&str]| {
    let out = s.cargo_with(dir, args, Some(&shared));
    let said = text(&out.stderr);
    assert!(out.status.success(), "cargo {args:?} in {}:\n{said}", dir.display());
    said
  };
  let first = s.cargo_with(&a, &["build"], Some(&shared));
  if !first.status.success() {
    return skip("two_workspaces_sharing_a_target_dir_stay_fresh_after_prune", "its pinned crates are not in the local registry cache");
  }
  build(&b, &["build"]);
  build(&b, &["build", "--features", "x"]);
  build(&b, &["build"]);
  let locks = std::fs::read_to_string(shared.join(".damasmus/locks")).unwrap_or_default();
  for dir in [&a, &b] {
    assert!(locks.contains(&*dir.join("Cargo.lock").to_string_lossy()), "{} is not recorded: {locks}", dir.display());
  }
  for keep in [&[][..], &["--keep-builds", "3"][..]] {
    s.prune(&shared, keep);
    for dir in [&a, &b] {
      let again = recompiled(&build(dir, &["build"]));
      assert!(again.is_empty(), "{} after prune {keep:?} compiled {again:?}", dir.display());
    }
    build(&b, &["build", "--features", "x"]);
    build(&b, &["build"]);
  }
}

#[test]
fn a_check_beside_builds_does_not_undo_them_after_prunes() {
  let s = Sandbox::new();
  let mut files = app("itoa = \"=1.0.15\"\n\n[dev-dependencies]\nmemchr = \"=2.7.4\"", ITOA_MAIN);
  files.push(("src/lib.rs", String::new()));
  let ws = s.workspace("ws", &files);
  let check: &[&str] = &["check", "--workspace", "--all-targets", "--message-format=json-diagnostic-rendered-ansi"];
  let Some(_) = s.first_build("a_check_beside_builds_does_not_undo_them_after_prunes", &ws, &["build"]) else { return };
  for i in 0..10 {
    write(&ws.join("src/lib.rs"), &format!("pub fn f() -> u8 {{ {i} }}\n#[cfg(test)]\nmod tests {{ #[test] fn t() {{ let _ = memchr::memchr(b'a', b\"a\"); }} }}\n"));
    s.build(&ws, check);
    s.build(&ws, &["build"]);
    s.prune(&ws.join("target"), &[]);
  }
  s.assert_fresh(&ws, check, "ten rounds of edits, checks, builds and prunes");
  s.assert_fresh(&ws, &["build"], "ten rounds of edits, checks, builds and prunes");
}

#[test]
fn a_patch_to_a_local_checkout_stays_fresh_through_edits_and_removal() {
  const TEST: &str = "a_patch_to_a_local_checkout_stays_fresh_through_edits_and_removal";
  let cargo_home = std::env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap()).join(".cargo"));
  let Some(source) = std::fs::read_dir(cargo_home.join("registry/src")).ok().into_iter().flatten().flatten().map(|index| index.path().join("itoa-1.0.15")).find(|path| path.is_dir()) else {
    return skip(TEST, "itoa 1.0.15 is not in the local registry cache");
  };
  let s = Sandbox::new();
  let local = s.root.join("local_itoa");
  copy_tree(&source, &local);
  let patch = format!("\n[patch.crates-io]\nitoa = {{ path = \"{}\" }}\n", local.display());
  let mut checkouts = Vec::new();
  for name in ["a", "b"] {
    let dir = s.workspace(name, &[("Cargo.toml", manifest("app", "itoa = \"1.0.15\"", &patch)), ("src/main.rs", ITOA_MAIN.into())]);
    s.build(&dir, &["build"]);
    assert_eq!(s.run(&dir, "app"), "7");
    checkouts.push(dir);
  }
  let a = &checkouts[0];
  let lib = local.join("src/lib.rs");
  let original = std::fs::read_to_string(&lib).unwrap();
  write(&lib, &original.replacen("pub struct Buffer", "/// Patched.\npub struct Buffer", 1));
  let patched = manifest("app", "itoa = \"1.0.15\"", &patch);
  for (step, manifest_text) in [("an edit to the patched crate", patched.clone()), ("the patch removed", manifest("app", "itoa = \"1.0.15\"", "")), ("the patch back", patched)] {
    write(&a.join("Cargo.toml"), &manifest_text);
    s.build(a, &["build"]);
    s.prune(&a.join("target"), &["--keep-builds", "1"]);
    s.assert_fresh(a, &["build"], &step);
    assert_eq!(s.run(a, "app"), "7");
  }
}

fn copy_tree(from: &Path, to: &Path) {
  std::fs::create_dir_all(to).unwrap();
  for entry in std::fs::read_dir(from).unwrap().flatten() {
    let target = to.join(entry.file_name());
    if entry.file_type().unwrap().is_dir() {
      copy_tree(&entry.path(), &target);
    } else {
      std::fs::copy(entry.path(), &target).unwrap();
    }
  }
}

fn macro_workspace(s: &Sandbox) -> PathBuf {
  s.workspace("ws", &[
    ("Cargo.toml", manifest("app", "mac = { path = \"mac\" }", "[workspace]\nmembers = [\"mac\"]\n")),
    ("src/lib.rs", "mac::schema!();\n".into()),
    ("src/main.rs", "fn main() { println!(\"{}\", app::schema()); }\n".into()),
    ("mac/Cargo.toml", manifest("mac", "", "[lib]\nproc-macro = true\n")),
    (
      "mac/src/lib.rs",
      concat!(
        "use proc_macro::TokenStream;\n",
        "#[proc_macro]\n",
        "pub fn schema(_: TokenStream) -> TokenStream {\n",
        "  let url = std::env::var(\"DATABASE_URL\").unwrap_or_default();\n",
        "  let dir = std::env::var(\"CARGO_MANIFEST_DIR\").unwrap();\n",
        "  let query = std::fs::read_to_string(format!(\"{dir}/.sqlx/query.json\")).unwrap_or_default();\n",
        "  format!(\"pub fn schema() -> &'static str {{ {:?} }}\", format!(\"{url}|{}\", query.trim())).parse().unwrap()\n",
        "}\n",
      )
      .into(),
    ),
    (".sqlx/query.json", "q1".into()),
  ])
}

#[test]
fn an_env_var_named_in_key_env_changes_the_key_of_a_proc_macro_that_reads_it() {
  let s = Sandbox::new();
  let ws = macro_workspace(&s);
  s.clean_build(&ws, &["build"], &[("DATABASE_URL", "one")]);
  assert_eq!(s.run(&ws, "app"), "one|q1");
  s.clean_build(&ws, &["build"], &[("DATABASE_URL", "two")]);
  assert_eq!(s.run(&ws, "app"), "one|q1", "an undeclared variable is not in the key, so the stored compile is served");

  write(&s.root.join("config.yaml"), "cache:\n  keyEnv: [DATABASE_URL]\n");
  s.clean_build(&ws, &["build"], &[("DATABASE_URL", "two")]);
  assert_eq!(s.run(&ws, "app"), "two|q1");
  s.clean_build(&ws, &["build"], &[("DATABASE_URL", "one")]);
  assert_eq!(s.run(&ws, "app"), "one|q1");
  let hits = s.hits();
  s.clean_build(&ws, &["build"], &[("DATABASE_URL", "two")]);
  assert_eq!(s.run(&ws, "app"), "two|q1");
  assert!(s.hits() > hits, "the second build with DATABASE_URL=two comes from the store");
}

#[test]
fn a_file_under_a_path_named_in_key_paths_changes_the_key_of_a_proc_macro_that_reads_it() {
  let s = Sandbox::new();
  let ws = macro_workspace(&s);
  let paths = [("DAMASMUS_KEY_PATHS", ".sqlx")];
  s.clean_build(&ws, &["build"], &paths);
  assert_eq!(s.run(&ws, "app"), "|q1");
  write(&ws.join(".sqlx/query.json"), "q2");
  s.clean_build(&ws, &["build"], &paths);
  assert_eq!(s.run(&ws, "app"), "|q2");
  write(&ws.join(".sqlx/added.json"), "new file");
  write(&ws.join(".sqlx/query.json"), "q1");
  s.clean_build(&ws, &["build"], &paths);
  assert_eq!(s.run(&ws, "app"), "|q1");
  std::fs::remove_file(ws.join(".sqlx/added.json")).unwrap();
  let hits = s.hits();
  s.clean_build(&ws, &["build"], &paths);
  assert_eq!(s.run(&ws, "app"), "|q1");
  assert!(s.hits() > hits, "the first .sqlx contents come back from the store");
  std::fs::remove_dir_all(ws.join(".sqlx")).unwrap();
  s.clean_build(&ws, &["build"], &paths);
  assert_eq!(s.run(&ws, "app"), "|", "a declared path that is gone is part of the key too");
}

#[test]
fn flags_and_profile_settings_never_get_a_compile_made_under_other_ones() {
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::describe()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "", "[lints.rust]\nunexpected_cfgs = \"allow\"\n")),
    ("lib/src/lib.rs", "pub fn describe() -> String { format!(\"{} {}\", cfg!(debug_assertions), cfg!(flavor = \"x\")) }\n".into()),
  ]);
  let cases: [(&str, &[&str], &[(&str, &str)], &str); 7] = [
    ("default", &["build"], &[], "true false"),
    ("a --cfg in RUSTFLAGS", &["build"], &[("RUSTFLAGS", "--cfg flavor=\"x\"")], "true true"),
    ("debug assertions off", &["build"], &[("CARGO_PROFILE_DEV_DEBUG_ASSERTIONS", "false")], "false false"),
    ("incremental off", &["build"], &[("CARGO_INCREMENTAL", "0")], "true false"),
    ("target-cpu=native", &["build"], &[("RUSTFLAGS", "-C target-cpu=native")], "true false"),
    ("release", &["build", "--release"], &[], "false false"),
    ("release with fat LTO and one codegen unit", &["build", "--release"], &[("CARGO_PROFILE_RELEASE_LTO", "fat"), ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "1")], "false false"),
  ];
  for round in ["first", "second"] {
    let hits = s.hits();
    for (name, args, envs, expected) in cases {
      s.clean_build(&ws, args, envs);
      let profile = if args.contains(&"--release") { "release" } else { "debug" };
      let out = s.command(&ws.join("target").join(profile).join("app").to_string_lossy(), &ws).output().unwrap();
      assert_eq!(text(&out.stdout).trim(), expected, "{name}, {round} round");
    }
    if round == "second" {
      assert!(s.hits() > hits, "the second round comes from the store");
    }
  }
}

#[test]
fn dedup_of_target_dirs_cargo_built_without_the_wrapper_keeps_them_fresh() {
  let s = Sandbox::new();
  let dirs: Vec<PathBuf> = ["a", "b"].iter().map(|name| s.workspace(name, &app(SERDE_DEPS, SERDE_MAIN))).collect();
  let plain = |dir: &Path| {
    let out = s.command("cargo", dir).env("RUSTC_WRAPPER", "").args(["build", "--offline", "-v"]).output().unwrap();
    (out.status.success(), text(&out.stderr))
  };
  for dir in &dirs {
    let (built, said) = plain(dir);
    if !built && said.contains("--offline") {
      return skip("dedup_of_target_dirs_cargo_built_without_the_wrapper_keeps_them_fresh", "its pinned crates are not in the local registry cache");
    }
    assert!(built, "{said}");
  }
  let roots = [dirs[0].to_str().unwrap(), dirs[1].to_str().unwrap()];
  let dedup = |extra: &[&str]| {
    let mut args = vec!["dedup", "--min-age-secs", "0"];
    args.extend_from_slice(extra);
    args.extend_from_slice(&roots);
    let out = s.damasmus(&s.root, &args);
    let said = text(&out.stdout);
    assert!(out.status.success() && said.contains("Errors: 0"), "dedup {extra:?}:\n{said}{}", text(&out.stderr));
    said
  };
  let planned = dedup(&["--dry-run"]);
  assert!(!planned.contains("Would replace 0 files"), "two plain builds of one workspace hold no duplicates:\n{planned}");
  let done = dedup(&[]);
  assert!(done.contains("Replaced ") && !done.contains("Replaced 0 files"), "{done}");
  assert!(dedup(&[]).contains("Replaced 0 files"), "a second run still had work");
  for dir in &dirs {
    let (built, said) = plain(dir);
    assert!(built, "{said}");
    let again = recompiled(&said);
    assert!(again.is_empty(), "{} after dedup compiled {again:?}", dir.display());
    assert_eq!(s.run(dir, "app"), "7");
  }
}

fn slow_macro_workspace(s: &Sandbox) -> PathBuf {
  s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\", \"slow\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::n()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", "slow = { path = \"../slow\" }", "")),
    ("lib/src/lib.rs", "slow::slowly!();\npub fn n() -> u8 { 9 }\n".into()),
    ("slow/Cargo.toml", manifest("slow", "", "[lib]\nproc-macro = true\n")),
    ("slow/src/lib.rs", "use proc_macro::TokenStream;\n#[proc_macro]\npub fn slowly(_: TokenStream) -> TokenStream { std::thread::sleep(std::time::Duration::from_millis(2500)); TokenStream::new() }\n".into()),
  ])
}

#[test]
fn the_heartbeat_reaches_cargo_output_while_a_compile_runs_and_not_without_the_setting() {
  const HEARTBEAT: &str = "damasmus: rustc is still running for lib";
  let s = Sandbox::new();
  let ws = slow_macro_workspace(&s);
  let build = |envs: &[(&str, &str)]| {
    let _ = std::fs::remove_dir_all(ws.join("target"));
    let out = s.command("cargo", &ws).args(["build", "--offline"]).envs(envs.iter().copied()).output().unwrap();
    let said = text(&out.stderr);
    assert!(out.status.success(), "{said}");
    assert_eq!(s.run(&ws, "app"), "9");
    said
  };
  let silent = build(&[]);
  assert!(!silent.contains("damasmus:"), "without the setting:\n{silent}");
  let missed = build(&[("DAMASMUS_HEARTBEAT_SECS", "1"), ("DAMASMUS_STORE", s.root.join("other-store").to_str().unwrap())]);
  assert!(missed.contains(HEARTBEAT), "a 2.5 s compile with a 1 s heartbeat:\n{missed}");
  let hit = build(&[("DAMASMUS_HEARTBEAT_SECS", "1"), ("DAMASMUS_STORE", s.root.join("other-store").to_str().unwrap())]);
  assert!(!hit.contains(HEARTBEAT), "a hit runs no rustc for lib:\n{hit}");
}

#[tokio::test]
async fn the_size_cap_removes_what_only_older_builds_used_and_the_newest_build_stays_fresh() {
  use damasmus::prune::{PruneOptions, Rule, prune};
  let s = Sandbox::new();
  let ws = s.workspace("ws", &[
    ("Cargo.toml", "[workspace]\nmembers = [\"app\", \"lib\"]\nresolver = \"2\"\n".into()),
    ("app/Cargo.toml", manifest("app", "lib = { path = \"../lib\" }", "[features]\nx = [\"lib/x\"]\ny = [\"lib/y\"]\n")),
    ("app/src/main.rs", "fn main() { println!(\"{}\", lib::word()); }\n".into()),
    ("lib/Cargo.toml", manifest("lib", SERDE_DEPS, "[features]\nx = []\ny = []\n")),
    ("lib/src/lib.rs", "#[derive(serde::Serialize)] pub struct S;\npub fn word() -> String { format!(\"{} {}\", cfg!(feature = \"x\"), cfg!(feature = \"y\")) }\n".into()),
  ]);
  let Some(_) = s.first_build("the_size_cap_removes_what_only_older_builds_used_and_the_newest_build_stays_fresh", &ws, &["build"]) else { return };
  s.build(&ws, &["build", "--features", "x"]);
  s.build(&ws, &["build", "--features", "y"]);
  s.build(&ws, &["build", "--features", "x,y"]);
  let size = |dir: &Path| -> u64 {
    fn walk(dir: &Path) -> u64 {
      std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| if e.file_type().unwrap().is_dir() { walk(&e.path()) } else { e.metadata().unwrap().len() }).sum()
    }
    walk(dir)
  };
  let before = size(&ws.join("target"));
  let done = prune(&PruneOptions {
    roots: vec![ws.join("target")],
    threads: 2,
    keep_builds: 8,
    fallback: Duration::from_secs(14 * 24 * 3600),
    max_size: Some(before / 2),
    dry_run: false,
  })
  .await
  .unwrap();
  assert!(done.errors.is_empty(), "{:?}", done.errors);
  assert!(done.rule(Rule::SizeCap).0 > 0 || done.capped_incremental_units > 0, "a cap of half the size removed nothing: {done:?}");
  assert!(size(&ws.join("target")) < before);
  s.assert_fresh(&ws, &["build", "--features", "x,y"], "the size cap");
  assert_eq!(s.run(&ws, "app"), "true true");
}
