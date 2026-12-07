use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

struct Fixture {
  _dir: tempfile::TempDir,
  root: PathBuf,
  store: PathBuf,
  state: PathBuf,
}

fn write(path: &Path, text: &str) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, text).unwrap();
}

/// A library crate `shared` used by two binary projects, `p1` and `p2`.
fn fixture() -> Fixture {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().canonicalize().unwrap();
  write(
    &root.join("shared/Cargo.toml"),
    "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
  );
  write(
    &root.join("shared/src/lib.rs"),
    "pub fn greeting() -> &'static str { include_str!(\"greeting.txt\") }\n",
  );
  write(&root.join("shared/src/greeting.txt"), "hello");
  for p in ["p1", "p2"] {
    write(
      &root.join(format!("{p}/Cargo.toml")),
      &format!(
        "[package]\nname = \"{p}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = {{ path = \"../shared\" }}\n"
      ),
    );
    write(
      &root.join(format!("{p}/src/main.rs")),
      "fn main() { println!(\"{}\", shared::greeting()); }\n",
    );
  }
  Fixture {
    store: root.join("store"),
    state: root.join("state"),
    root,
    _dir: dir,
  }
}

fn cargo(f: &Fixture, project: &str, args: &[&str]) -> Output {
  cargo_with(f, project, args, false)
}

fn cargo_incremental(f: &Fixture, project: &str, args: &[&str]) -> Output {
  cargo_with(f, project, args, true)
}

fn cargo_with(f: &Fixture, project: &str, args: &[&str], incremental: bool) -> Output {
  cargo_env(f, project, args, incremental, &[])
}

fn cargo_env(f: &Fixture, project: &str, args: &[&str], incremental: bool, env: &[(&str, &str)]) -> Output {
  Command::new("cargo")
    .envs(env.iter().copied())
    .args(args)
    .arg("--offline")
    .current_dir(f.root.join(project))
    .env("RUSTC_WRAPPER", DAMASMUS)
    .env("DAMASMUS_MODE", "local")
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("CARGO_TARGET_DIR", f.root.join(format!("{project}/target")))
    .env("CARGO_INCREMENTAL", if incremental { "1" } else { "0" })
    .env_remove("RUSTFLAGS")
    .output()
    .unwrap()
}

fn ok(output: Output) -> String {
  let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
  assert!(output.status.success(), "cargo failed:\n{stderr}");
  stderr
}

/// Hit, miss and pass-through counts from `damasmus cache stats`.
fn stats(f: &Fixture) -> (u64, u64, u64) {
  let out = Command::new(DAMASMUS)
    .args(["cache", "stats"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  let text = String::from_utf8_lossy(&out.stdout).into_owned();
  let count = |label: &str| -> u64 {
    text
      .lines()
      .find_map(|l| l.strip_prefix(label))
      .unwrap_or_else(|| panic!("no {label} in:\n{text}"))
      .trim()
      .parse()
      .unwrap()
  };
  (count("Hits:"), count("Misses:"), count("Passed through:"))
}

fn run_bin(f: &Fixture, project: &str) -> String {
  let out = Command::new(f.root.join(format!("{project}/target/debug/{project}")))
    .output()
    .unwrap();
  assert!(out.status.success());
  String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_second_project_gets_the_shared_crate_from_the_cache() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (0, 1), "shared is a miss, p1 is a binary");

  ok(cargo(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 1));
  assert_eq!(run_bin(&f, "p2"), "hello");
}

#[test]
fn telemetry_lists_every_wrapped_invocation_with_where_its_time_went() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let out = Command::new(DAMASMUS)
    .args(["cache", "telemetry", "--crate", "shared"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  let text = String::from_utf8_lossy(&out.stdout).into_owned();
  assert!(text.contains("Invocations: 2 (1 hits, 1 misses, 0 passed through)"), "{text}");
  assert!(text.contains("Not answered by the server: 0 (0 timed out)"), "local mode asks no server: {text}");
  let hashed: u64 = text.lines().find_map(|l| l.strip_prefix("Hashed here: ")).and_then(|rest| rest.split(' ').next()).and_then(|n| n.parse().ok()).unwrap_or_else(|| panic!("{text}"));
  assert!(hashed > 0, "local mode hashes its own inputs: {text}");
  assert!(text.lines().any(|l| l.trim_start().starts_with("compile") && !l.contains("total         0 ms")), "the miss compiled: {text}");
}

#[test]
fn a_build_from_the_cache_is_fresh_on_the_next_build() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));

  let again = ok(cargo(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "p2 rebuilt after a cache hit:\n{again}");
  assert!(again.contains("Fresh shared"), "{again}");
}

#[test]
fn changing_an_included_file_misses() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  write(&f.root.join("shared/src/greeting.txt"), "changed");

  ok(cargo(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (0, 2), "include_str! input changed, so the key must differ");
  assert_eq!(run_bin(&f, "p2"), "changed");
}

#[test]
fn check_and_build_are_cached_separately() {
  let f = fixture();
  ok(cargo(&f, "p1", &["check"]));
  ok(cargo(&f, "p2", &["check"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 1));

  ok(cargo(&f, "p2", &["build"]));
  let (_, misses, _) = stats(&f);
  assert_eq!(misses, 2, "a metadata-only entry cannot answer a full build");
  assert_eq!(run_bin(&f, "p2"), "hello");
}

#[test]
fn a_compile_error_is_reported_and_not_stored() {
  let f = fixture();
  write(&f.root.join("shared/src/lib.rs"), "pub fn greeting() -> &'static str { 42 }\n");
  let out = cargo(&f, "p1", &["build"]);
  assert!(!out.status.success());
  let stderr = String::from_utf8_lossy(&out.stderr);
  assert!(stderr.contains("mismatched types"), "{stderr}");

  let out = cargo(&f, "p2", &["build"]);
  assert!(!out.status.success());
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (0, 2));
}

#[test]
fn warnings_are_replayed_on_a_hit() {
  let f = fixture();
  write(
    &f.root.join("shared/src/lib.rs"),
    "pub fn greeting() -> &'static str { let unused = 1; include_str!(\"greeting.txt\") }\n",
  );
  let first = ok(cargo(&f, "p1", &["build"]));
  assert!(first.contains("unused variable"), "{first}");

  let second = ok(cargo(&f, "p2", &["build"]));
  assert!(second.contains("unused variable"), "the hit dropped the warning:\n{second}");
  assert_eq!(stats(&f).0, 1);
}

#[test]
fn a_repeat_hit_does_not_run_rustc() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));

  let log = fs::read_to_string(f.state.join("cache-stats.log")).unwrap();
  let hit = log.lines().find(|l| l.starts_with("H ")).expect("p2 hits shared");
  assert!(hit.ends_with(" direct"), "the hit should come from the manifest, without a dep-info pass: {hit}");
}

#[test]
fn adding_a_module_through_an_edit_misses_even_with_a_manifest() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  write(&f.root.join("shared/src/extra.rs"), "pub fn extra() -> u8 { 7 }\n");
  write(
    &f.root.join("shared/src/lib.rs"),
    "pub mod extra;\npub fn greeting() -> &'static str { include_str!(\"greeting.txt\") }\n",
  );
  ok(cargo(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (0, 2));

  write(&f.root.join("shared/src/extra.rs"), "pub fn extra() -> u8 { 8 }\n");
  ok(cargo(&f, "p1", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (0, 3), "the new module is in the manifest now, so its edit misses");
}

/// `shared` uses a derive from the proc-macro crate `mac`.
fn proc_macro_fixture() -> Fixture {
  let f = fixture();
  write(
    &f.root.join("mac/Cargo.toml"),
    "[package]\nname = \"mac\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[lib]\nproc-macro = true\n",
  );
  write(
    &f.root.join("mac/src/lib.rs"),
    "use proc_macro::TokenStream;\n#[proc_macro]\npub fn answer(_: TokenStream) -> TokenStream { \"42u32\".parse().unwrap() }\n",
  );
  write(
    &f.root.join("shared/Cargo.toml"),
    "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nmac = { path = \"../mac\" }\n",
  );
  write(
    &f.root.join("shared/src/lib.rs"),
    "pub fn greeting() -> &'static str { if mac::answer!() == 42 { \"hello\" } else { \"no\" } }\n",
  );
  f
}

#[test]
fn a_crate_using_a_proc_macro_hits_in_a_second_target_dir() {
  let f = proc_macro_fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (2, 2), "mac and shared both hit for p2");
  assert_eq!(run_bin(&f, "p2"), "hello");

  let again = ok(cargo(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

/// [`proc_macro_fixture`] with `p2` also using `mac` itself, so p2's binary, which always
/// compiles, loads the macro.
fn proc_macro_user_fixture() -> Fixture {
  let f = proc_macro_fixture();
  write(
    &f.root.join("p2/Cargo.toml"),
    "[package]\nname = \"p2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\nmac = { path = \"../mac\" }\n",
  );
  write(
    &f.root.join("p2/src/main.rs"),
    "fn main() { println!(\"{} {}\", shared::greeting(), mac::answer!()); }\n",
  );
  f
}

fn find_file(dir: &Path, prefix: &str, suffix: &str) -> Option<PathBuf> {
  for entry in fs::read_dir(dir).ok()?.flatten() {
    let path = entry.path();
    let name = entry.file_name().to_string_lossy().into_owned();
    if entry.file_type().unwrap().is_dir() {
      if let Some(found) = find_file(&path, prefix, suffix) {
        return Some(found);
      }
    } else if name.starts_with(prefix) && name.ends_with(suffix) {
      return Some(path);
    }
  }
  None
}

fn inode(path: &Path) -> u64 {
  use std::os::unix::fs::MetadataExt;
  fs::metadata(path).unwrap().ino()
}

#[test]
fn a_binary_named_damasmus_builds_after_a_proc_macro_hit() {
  let f = proc_macro_user_fixture();
  write(
    &f.root.join("p2/Cargo.toml"),
    "[package]\nname = \"p2\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"damasmus\"\npath = \"src/main.rs\"\n\n[dependencies]\nshared = { path = \"../shared\" }\nmac = { path = \"../mac\" }\n",
  );
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let out = Command::new(f.root.join("p2/target/debug/damasmus")).output().unwrap();
  assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hello 42");
}

#[test]
fn rustc_loads_a_restored_proc_macro_through_the_store_copy() {
  let f = proc_macro_user_fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  assert_eq!(run_bin(&f, "p2"), "hello 42");

  let suffix = format!(".{}", std::env::consts::DLL_EXTENSION);
  let stored = find_file(&f.store, "libmac-", &suffix).expect("mac is stored");
  let deps = output_named(&f.root.join("p2/target/debug/deps"), "libmac-", &suffix);
  let shadow = output_named(&f.root.join("p2/target/debug/.damasmus/deps"), "libmac-", &suffix);
  assert_eq!(inode(&shadow), inode(&stored), "the shadow dir links the store's copy");
  assert_ne!(inode(&deps), inode(&stored), "deps/ keeps a private file for Cargo's mtimes");

  let again = ok(cargo(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

#[test]
fn a_proc_macro_rebuilt_after_a_hit_is_the_one_rustc_loads() {
  let f = proc_macro_user_fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  assert_eq!(run_bin(&f, "p2"), "hello 42");

  write(
    &f.root.join("mac/src/lib.rs"),
    "use proc_macro::TokenStream;\n#[proc_macro]\npub fn answer(_: TokenStream) -> TokenStream { \"43u32\".parse().unwrap() }\n",
  );
  ok(cargo(&f, "p2", &["build"]));
  assert_eq!(run_bin(&f, "p2"), "no 43");
}

/// `shared` includes a file its build script writes into `OUT_DIR`.
fn out_dir_fixture() -> Fixture {
  let f = fixture();
  write(
    &f.root.join("shared/build.rs"),
    "fn main() {\n  let out = std::env::var(\"OUT_DIR\").unwrap();\n  std::fs::write(format!(\"{out}/gen.rs\"), \"pub const WORD: &str = \\\"generated\\\";\").unwrap();\n}\n",
  );
  write(
    &f.root.join("shared/src/lib.rs"),
    "include!(concat!(env!(\"OUT_DIR\"), \"/gen.rs\"));\npub fn greeting() -> &'static str { WORD }\n",
  );
  f
}

#[test]
fn a_crate_including_build_script_output_hits_in_a_second_target_dir() {
  let f = out_dir_fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (2, 2), "the build script and shared both hit: OUT_DIR differs only by target dir");
  assert_eq!(run_bin(&f, "p2"), "generated");

  let deps = f.root.join("p2/target/debug/deps");
  let d = fs::read_dir(&deps)
    .unwrap()
    .flatten()
    .find(|e| e.file_name().to_string_lossy().starts_with("shared-") && e.file_name().to_string_lossy().ends_with(".d"))
    .unwrap();
  let text = fs::read_to_string(d.path()).unwrap();
  assert!(text.contains(&*f.root.join("p2/target").to_string_lossy()), "{text}");
  assert!(!text.contains(&*f.root.join("p1/target").to_string_lossy()), "{text}");

  let again = ok(cargo(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

#[test]
fn a_build_script_compile_hits_in_a_second_target_dir() {
  let f = out_dir_fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let log = fs::read_to_string(f.state.join("cache-stats.log")).unwrap();
  assert!(
    log.lines().any(|l| l.starts_with("H ") && l.contains(" build_script_build")),
    "the build script compile should hit:\n{log}"
  );
  assert_eq!(run_bin(&f, "p2"), "generated");
}

#[test]
fn a_miss_runs_rustc_once() {
  let f = fixture();
  let log = f.root.join("rustc-calls.log");
  let script = f.root.join("logging-rustc");
  write(
    &script,
    &format!("#!/bin/sh\necho \"$*\" >> {}\nexec rustc \"$@\"\n", log.display()),
  );
  std::process::Command::new("chmod").arg("+x").arg(&script).status().unwrap();

  let out = Command::new("cargo")
    .args(["build", "--offline"])
    .current_dir(f.root.join("p1"))
    .env("RUSTC", &script)
    .env("RUSTC_WRAPPER", DAMASMUS)
    .env("DAMASMUS_MODE", "local")
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("CARGO_TARGET_DIR", f.root.join("p1/target"))
    .env("CARGO_INCREMENTAL", "0")
    .output()
    .unwrap();
  ok(out);
  let calls = fs::read_to_string(&log).unwrap();
  let shared = calls.lines().filter(|l| l.contains("--crate-name shared")).count();
  assert_eq!(shared, 1, "rustc ran {shared} times for one miss:\n{calls}");
  assert_eq!(stats(&f).1, 1);
}

#[test]
fn an_incremental_library_hits_in_a_second_target_dir() {
  let f = fixture();
  ok(cargo_incremental(&f, "p1", &["build"]));
  ok(cargo_incremental(&f, "p2", &["build"]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 1), "shared hits for p2");
  assert_eq!(run_bin(&f, "p2"), "hello");

  let again = ok(cargo_incremental(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

fn library(word: &str) -> String {
  format!(
    "pub fn greeting() -> &'static str {{ pick(\"{word}\") }}\n\
     fn pick(w: &'static str) -> &'static str {{ if w.is_empty() {{ other() }} else {{ w }} }}\n\
     fn other() -> &'static str {{ \"empty\" }}\n"
  )
}

#[test]
fn an_edit_after_an_incremental_hit_compiles_against_the_older_incremental_state() {
  let f = fixture();
  write(&f.root.join("shared/src/lib.rs"), &library("a"));
  ok(cargo_incremental(&f, "p1", &["build"]));
  write(&f.root.join("shared/src/lib.rs"), &library("b"));
  ok(cargo_incremental(&f, "p2", &["build"]));
  ok(cargo_incremental(&f, "p1", &["build"]));
  assert_eq!(stats(&f).0, 1, "p1 gets b from the cache while its incremental state is still a");
  assert_eq!(run_bin(&f, "p1"), "b");

  write(&f.root.join("shared/src/lib.rs"), &library("c"));
  ok(cargo_incremental(&f, "p1", &["build"]));
  assert_eq!(run_bin(&f, "p1"), "c");
  ok(cargo_incremental(&f, "p2", &["build"]));
  assert_eq!(run_bin(&f, "p2"), "c");
}

/// Finalized incremental session dirs of `crate_name` in a project's dev target dir.
fn sessions(f: &Fixture, project: &str, crate_name: &str) -> Vec<PathBuf> {
  let root = f.root.join(format!("{project}/target/debug/incremental"));
  let Ok(dirs) = fs::read_dir(&root) else { return Vec::new() };
  let mut out = Vec::new();
  for dir in dirs.flatten() {
    if !dir.file_name().to_string_lossy().starts_with(&format!("{crate_name}-")) {
      continue;
    }
    for session in fs::read_dir(dir.path()).unwrap().flatten() {
      let name = session.file_name().to_string_lossy().into_owned();
      if name.starts_with("s-") && !name.ends_with("-working") && session.path().is_dir() {
        out.push(session.path());
      }
    }
  }
  out
}

#[test]
fn an_incremental_hit_restores_the_crate_incremental_state() {
  let f = fixture();
  ok(cargo_incremental(&f, "p1", &["build"]));
  ok(cargo_incremental(&f, "p2", &["build"]));
  assert_eq!(stats(&f).0, 1, "shared hits for p2");

  let restored = sessions(&f, "p2", "shared");
  assert_eq!(restored.len(), 1, "one session for shared in p2: {restored:?}");
  assert!(restored[0].join("dep-graph.bin").is_file(), "{:?}", restored[0]);
  let original = sessions(&f, "p1", "shared");
  assert_eq!(
    restored[0].file_name(),
    original.iter().find_map(|s| s.file_name()),
    "the session p1's compile wrote"
  );

  let again = ok(cargo_incremental(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

fn output_named(dir: &Path, prefix: &str, suffix: &str) -> PathBuf {
  fs::read_dir(dir)
    .unwrap()
    .flatten()
    .map(|e| e.path())
    .find(|p| {
      let name = p.file_name().unwrap().to_string_lossy().into_owned();
      name.starts_with(prefix) && name.ends_with(suffix)
    })
    .unwrap_or_else(|| panic!("no {prefix}*{suffix} in {}", dir.display()))
}

#[test]
fn a_proc_macro_dylib_is_identical_in_every_target_dir() {
  let f = proc_macro_fixture();
  ok(cargo(&f, "p1", &["build"]));
  fs::remove_dir_all(&f.store).unwrap();
  ok(cargo(&f, "p2", &["build"]));
  assert_eq!(stats(&f).0, 0, "p2 compiled mac itself");

  let suffix = format!(".{}", std::env::consts::DLL_EXTENSION);
  let first = output_named(&f.root.join("p1/target/debug/deps"), "libmac-", &suffix);
  let second = output_named(&f.root.join("p2/target/debug/deps"), "libmac-", &suffix);
  assert!(fs::read(&first).unwrap() == fs::read(&second).unwrap(), "{} and {} differ", first.display(), second.display());
}

fn cargo_in(f: &Fixture, dir: &Path, args: &[&str]) -> Output {
  Command::new("cargo")
    .args(args)
    .arg("--offline")
    .current_dir(dir)
    .env("RUSTC_WRAPPER", DAMASMUS)
    .env("DAMASMUS_MODE", "local")
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .env("CARGO_TARGET_DIR", dir.join("target"))
    .env("CARGO_INCREMENTAL", "0")
    .env_remove("RUSTFLAGS")
    .output()
    .unwrap()
}

/// A workspace with `shared` and `p1` as members, the shape of a git checkout.
fn workspace_at(dir: &Path) {
  write(&dir.join("Cargo.toml"), "[workspace]\nmembers = [\"shared\", \"p1\"]\nresolver = \"2\"\n");
  write(
    &dir.join("shared/Cargo.toml"),
    "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
  );
  write(
    &dir.join("shared/src/lib.rs"),
    "pub fn greeting() -> &'static str { include_str!(\"greeting.txt\") }\n",
  );
  write(&dir.join("shared/src/greeting.txt"), "hello");
  write(
    &dir.join("p1/Cargo.toml"),
    "[package]\nname = \"p1\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
  );
  write(&dir.join("p1/src/main.rs"), "fn main() { println!(\"{}\", shared::greeting()); }\n");
}

#[test]
fn a_checkout_at_another_path_gets_its_crates_from_the_cache() {
  let f = fixture();
  let first = f.root.join("first");
  let second = f.root.join("second");
  workspace_at(&first);
  workspace_at(&second);

  ok(cargo_in(&f, &first, &["build"]));
  ok(cargo_in(&f, &second, &["build"]));
  assert_eq!(stats(&f).0, 1, "shared hits in the second checkout");
  let run = Command::new(second.join("target/debug/p1")).output().unwrap();
  assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "hello");

  let first_checkout = first.to_string_lossy().into_owned();
  let deps = second.join("target/debug/deps");
  let d = fs::read_to_string(output_named(&deps, "shared-", ".d")).unwrap();
  assert!(!d.contains(&first_checkout), "the dep-info names the first checkout:\n{d}");
  let rlib = fs::read(output_named(&deps, "libshared-", ".rlib")).unwrap();
  assert!(
    !rlib.windows(first_checkout.len()).any(|w| w == first_checkout.as_bytes()),
    "the rlib names the first checkout"
  );

  write(&second.join("shared/src/greeting.txt"), "changed here");
  ok(cargo_in(&f, &second, &["build"]));
  let run = Command::new(second.join("target/debug/p1")).output().unwrap();
  assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "changed here", "Cargo tracks this checkout's file");
}

fn explain(f: &Fixture, crate_name: &str) -> Output {
  Command::new(DAMASMUS)
    .args(["cache", "explain", crate_name])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap()
}

#[test]
fn explain_names_the_input_that_changed_between_two_misses() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  write(&f.root.join("shared/src/greeting.txt"), "changed");
  ok(cargo(&f, "p2", &["build"]));

  let out = explain(&f, "shared");
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  let text = String::from_utf8_lossy(&out.stdout).into_owned();
  let changed: Vec<&str> = text.lines().filter(|l| l.starts_with("- ") || l.starts_with("+ ")).collect();
  assert_eq!(changed.len(), 2, "one input changed, shown as old and new:\n{text}");
  assert!(changed.iter().all(|l| l.contains("greeting.txt")), "{text}");
  assert!(changed[0].starts_with("- ") && changed[1].starts_with("+ "), "{text}");
}

#[test]
fn explain_with_a_single_compile_has_nothing_to_compare() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  let out = explain(&f, "shared");
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  assert!(String::from_utf8_lossy(&out.stdout).contains("nothing to compare"), "{}", String::from_utf8_lossy(&out.stdout));
}

#[test]
fn explain_of_a_crate_never_compiled_is_an_error() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  let out = explain(&f, "nope");
  assert!(!out.status.success());
  assert!(String::from_utf8_lossy(&out.stderr).contains("no miss of nope"), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn two_builds_at_once_compile_a_shared_crate_once() {
  let f = fixture();
  let log = f.root.join("rustc-calls.log");
  let script = f.root.join("slow-rustc");
  write(
    &script,
    &format!(
      "#!/bin/sh\ncase \"$*\" in *\"--crate-name shared \"*) echo shared >> {}; sleep 2;; esac\nexec rustc \"$@\"\n",
      log.display()
    ),
  );
  Command::new("chmod").arg("+x").arg(&script).status().unwrap();

  let spawn = |project: &str| {
    Command::new("cargo")
      .args(["build", "--offline"])
      .current_dir(f.root.join(project))
      .env("RUSTC", &script)
      .env("RUSTC_WRAPPER", DAMASMUS)
      .env("DAMASMUS_MODE", "local")
      .env("DAMASMUS_STORE", &f.store)
      .env("DAMASMUS_STATE_DIR", &f.state)
      .env("CARGO_TARGET_DIR", f.root.join(format!("{project}/target")))
      .env("CARGO_INCREMENTAL", "0")
      .env_remove("RUSTFLAGS")
      .spawn()
      .unwrap()
  };
  let mut first = spawn("p1");
  let mut second = spawn("p2");
  assert!(first.wait().unwrap().success());
  assert!(second.wait().unwrap().success());

  let calls = fs::read_to_string(&log).unwrap();
  assert_eq!(calls.lines().count(), 1, "rustc compiled shared {} times", calls.lines().count());
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 1));
  let out = Command::new(DAMASMUS)
    .args(["cache", "stats"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  let text = String::from_utf8_lossy(&out.stdout).into_owned();
  assert!(text.contains("Hits after waiting: 1"), "{text}");
  assert_eq!(run_bin(&f, "p1"), "hello");
  assert_eq!(run_bin(&f, "p2"), "hello");
}

/// The store's bytes not shared with any target dir, from `damasmus cache stats`.
#[cfg(target_os = "macos")]
fn unshared_bytes(f: &Fixture) -> u64 {
  let out = Command::new(DAMASMUS)
    .args(["cache", "stats", "--bytes"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  let text = String::from_utf8_lossy(&out.stdout).into_owned();
  text
    .lines()
    .find_map(|l| l.strip_prefix("Not shared with target dirs:"))
    .unwrap_or_else(|| panic!("no unshared bytes in:\n{text}"))
    .trim()
    .trim_end_matches(" bytes")
    .parse()
    .unwrap()
}

#[cfg(target_os = "macos")]
#[test]
fn the_store_counts_only_the_bytes_no_target_dir_shares() {
  let f = fixture();
  write(&f.root.join("shared/src/greeting.txt"), &"a".repeat(1 << 20));
  ok(cargo(&f, "p1", &["build"]));
  let rlib = output_named(&f.root.join("p1/target/debug/deps"), "libshared-", ".rlib");
  let rlib_len = fs::metadata(&rlib).unwrap().len();
  assert!(rlib_len >= 1 << 20, "{rlib_len}");
  let shared = unshared_bytes(&f);
  assert!(shared < rlib_len / 2, "the stored rlib shares its blocks with p1's: {shared} unshared, rlib {rlib_len}");

  fs::remove_dir_all(f.root.join("p1/target")).unwrap();
  let alone = unshared_bytes(&f);
  assert!(alone >= rlib_len, "with p1's target dir gone the store holds the rlib alone: {alone} unshared, rlib {rlib_len}");
}

#[test]
fn a_declared_environment_variable_is_part_of_the_key() {
  let f = fixture();
  let declared = [("DAMASMUS_KEY_ENV", "MY_SCHEMA"), ("MY_SCHEMA", "a")];
  ok(cargo_env(&f, "p1", &["build"], false, &declared));
  ok(cargo_env(&f, "p2", &["build"], false, &declared));
  assert_eq!(stats(&f).0, 1, "the same value hits");

  fs::remove_dir_all(f.root.join("p2/target")).unwrap();
  ok(cargo_env(&f, "p2", &["build"], false, &[("DAMASMUS_KEY_ENV", "MY_SCHEMA"), ("MY_SCHEMA", "b")]));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 2), "a changed value misses");
}

#[test]
fn a_declared_path_is_part_of_the_key() {
  let f = fixture();
  let schema = f.root.join("schema.sql");
  write(&schema, "create table a (x int);");
  let paths = schema.to_string_lossy().into_owned();
  let declared = [("DAMASMUS_KEY_PATHS", paths.as_str())];
  ok(cargo_env(&f, "p1", &["build"], false, &declared));
  ok(cargo_env(&f, "p2", &["build"], false, &declared));
  assert_eq!(stats(&f).0, 1, "the same contents hit");

  write(&schema, "create table a (x int, y int);");
  fs::remove_dir_all(f.root.join("p2/target")).unwrap();
  ok(cargo_env(&f, "p2", &["build"], false, &declared));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 2), "changed contents miss");
}

fn gc(f: &Fixture) -> String {
  let out = Command::new(DAMASMUS)
    .args(["cache", "gc", "--budget-gib", "100", "--compress-after-hours", "0"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stored_files(f: &Fixture, suffix: &str) -> usize {
  fn walk(dir: &Path, suffix: &str) -> usize {
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    entries
      .flatten()
      .map(|e| {
        if e.path().is_dir() {
          walk(&e.path(), suffix)
        } else {
          usize::from(e.file_name().to_string_lossy().ends_with(suffix))
        }
      })
      .sum()
  }
  walk(&f.store, suffix)
}

#[cfg(target_os = "macos")]
#[test]
fn gc_compresses_entries_no_target_dir_shares_and_they_still_hit() {
  let f = fixture();
  write(&f.root.join("shared/src/greeting.txt"), &"hello ".repeat(100_000));
  ok(cargo_incremental(&f, "p1", &["build"]));
  gc(&f);
  assert_eq!(stored_files(&f, ".zst"), 0, "entries p1 still shares stay as clones");

  fs::remove_dir_all(f.root.join("p1/target")).unwrap();
  let before = unshared_bytes(&f);
  let report = gc(&f);
  assert!(stored_files(&f, ".zst") > 0, "{report}");
  let after = unshared_bytes(&f);
  assert!(after * 2 < before, "compressed {before} unshared bytes only to {after}");

  ok(cargo_incremental(&f, "p2", &["build"]));
  assert_eq!(stats(&f).0, 1, "a compressed entry still hits");
  assert_eq!(stored_files(&f, ".zst"), 0, "the hit expanded the entry back into clones");
  assert!(unshared_bytes(&f) * 2 < after, "the expanded entry shares its blocks with p2 again");
  assert!(run_bin(&f, "p2") == "hello ".repeat(100_000).trim_end(), "p2 prints the stored greeting");
  assert_eq!(sessions(&f, "p2", "shared").len(), 1, "its session is restored too");
  let again = ok(cargo_incremental(&f, "p2", &["build", "-v"]));
  assert!(!again.contains("Compiling"), "{again}");
}

#[cfg(target_os = "macos")]
#[test]
fn a_compressed_build_script_keeps_its_executable_mode() {
  let f = out_dir_fixture();
  ok(cargo(&f, "p1", &["build"]));
  fs::remove_dir_all(f.root.join("p1/target")).unwrap();
  gc(&f);
  assert!(stored_files(&f, ".zst") > 0);

  ok(cargo(&f, "p2", &["build"]));
  assert_eq!(run_bin(&f, "p2"), "generated");
}

#[cfg(target_os = "macos")]
#[test]
fn gc_leaves_recently_used_entries_uncompressed() {
  let f = fixture();
  write(&f.root.join("shared/src/greeting.txt"), &"hello ".repeat(100_000));
  ok(cargo(&f, "p1", &["build"]));
  fs::remove_dir_all(f.root.join("p1/target")).unwrap();
  let out = Command::new(DAMASMUS)
    .args(["cache", "gc", "--budget-gib", "100"])
    .env("DAMASMUS_STORE", &f.store)
    .env("DAMASMUS_STATE_DIR", &f.state)
    .output()
    .unwrap();
  assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
  assert_eq!(stored_files(&f, ".zst"), 0, "an entry used within a day stays a plain file");
}

#[test]
fn a_variable_holding_a_newline_and_a_backslash_hits_in_a_second_target_dir() {
  let f = fixture();
  write(&f.root.join("shared/src/lib.rs"), "pub fn greeting() -> &'static str { env!(\"GREETING\") }\n");
  let env = [("GREETING", "two\nlines \\ and a backslash")];
  ok(cargo_env(&f, "p1", &["build"], false, &env));
  ok(cargo_env(&f, "p2", &["build"], false, &env));
  let (hits, misses, _) = stats(&f);
  assert_eq!((hits, misses), (1, 1), "the value rustc recorded and the value in the environment are one value");
}

#[test]
fn every_target_dir_a_build_runs_in_is_recorded_once() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p1", &["build"]));
  ok(cargo(&f, "p2", &["build"]));
  let mut recorded: Vec<PathBuf> = fs::read_dir(f.state.join("targets"))
    .unwrap()
    .map(|record| PathBuf::from(fs::read_to_string(record.unwrap().path()).unwrap()))
    .collect();
  recorded.sort();
  assert_eq!(recorded, vec![f.root.join("p1/target"), f.root.join("p2/target")]);
}

#[test]
fn a_target_dir_that_existed_before_cargo_ran_is_recorded() {
  let f = fixture();
  fs::create_dir_all(f.root.join("p1/target")).unwrap();
  ok(cargo(&f, "p1", &["build"]));
  assert!(!f.root.join("p1/target/CACHEDIR.TAG").exists(), "Cargo tags only a target dir it creates");
  let recorded: Vec<PathBuf> = fs::read_dir(f.state.join("targets"))
    .map(|records| records.map(|record| PathBuf::from(fs::read_to_string(record.unwrap().path()).unwrap())).collect())
    .unwrap_or_default();
  assert_eq!(recorded, vec![f.root.join("p1/target")]);
}

/// The host's target triple, as `rustc -vV` names it.
fn host_triple() -> String {
  let out = Command::new("rustc").arg("-vV").output().unwrap();
  String::from_utf8_lossy(&out.stdout)
    .lines()
    .find_map(|line| line.strip_prefix("host: "))
    .expect("rustc names its host")
    .to_string()
}

#[test]
fn a_build_for_a_named_target_records_the_target_dir_and_not_the_triples_directory() {
  let f = fixture();
  ok(cargo(&f, "p1", &["build", "--target", &host_triple()]));
  assert!(f.root.join("p1/target").join(host_triple()).join("CACHEDIR.TAG").exists(), "Cargo tags the triple's directory as well");
  let recorded: Vec<PathBuf> = fs::read_dir(f.state.join("targets"))
    .unwrap()
    .map(|record| PathBuf::from(fs::read_to_string(record.unwrap().path()).unwrap()))
    .collect();
  assert_eq!(recorded, vec![f.root.join("p1/target")]);
}
