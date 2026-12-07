use damasmus::prune::{PruneOptions, prune};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
const DAY: u64 = 24 * 3600;

fn write(path: &Path, bytes: &[u8]) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, bytes).unwrap();
}

fn age(path: &Path, seconds: u64) {
  let when = SystemTime::now() - Duration::from_secs(seconds);
  let file = fs::File::options().write(true).open(path).unwrap();
  file.set_times(fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
}

fn options(root: &Path) -> PruneOptions {
  PruneOptions {
    roots: vec![root.to_path_buf()],
    threads: 2,
    older_than: Duration::from_secs(14 * DAY),
    dry_run: false,
  }
}

#[tokio::test]
async fn a_registry_crates_incremental_directory_is_left_alone() {
  let dir = tempfile::tempdir().unwrap();
  let registry = dir.path().join("cargo_home/registry");
  write(&registry.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  let source = registry.join("src/index.crates.io-1949cf8c6b5b557f/sha3-0.0.12/src/incremental/portable/cshake.rs");
  write(&source, b"pub fn cshake() {}\n");
  age(&source, 30 * DAY);

  let report = prune(&options(dir.path())).await.unwrap();
  assert_eq!(report.removed_units, 0, "{report:?}");
  assert!(source.exists());
}

/// Writes a unit's records as Cargo does. `fingerprint` 0 leaves out the fingerprint file,
/// as Cargo does while the unit compiles.
fn unit(profile: &Path, dir: &str, fingerprint: u64, deps: &[u64], age_seconds: u64) {
  let records = profile.join(".fingerprint").join(dir);
  let deps: Vec<String> = deps.iter().map(|d| format!("[{d},\"dep\",false,{d}]")).collect();
  write(&records.join("lib-x.json"), format!("{{\"rustc\":1,\"deps\":[{}],\"local\":[]}}", deps.join(",")).as_bytes());
  age(&records.join("lib-x.json"), age_seconds);
  if fingerprint != 0 {
    let hex: String = fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
    write(&records.join("lib-x"), hex.as_bytes());
    age(&records.join("lib-x"), age_seconds);
  }
}

struct Built {
  _dir: tempfile::TempDir,
  root: std::path::PathBuf,
  profile: std::path::PathBuf,
}

/// A target dir where `leaf` was compiled now and needs `mid` and `mid_build`, compiled a
/// month ago. The `eeee` and `ffff` units are what `mid` and `mid_build` were before their
/// features changed, compiled ten days earlier still.
fn built() -> Built {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().join("roots");
  let target = root.join("p/target");
  let profile = target.join("debug");
  write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  unit(&profile, "leaf-aaaaaaaaaaaaaaaa", 10, &[20, 30], 0);
  unit(&profile, "mid-bbbbbbbbbbbbbbbb", 20, &[], 30 * DAY);
  unit(&profile, "mid_build-cccccccccccccccc", 30, &[], 30 * DAY);
  unit(&profile, "mid-eeeeeeeeeeeeeeee", 50, &[60], 40 * DAY);
  unit(&profile, "mid_build-ffffffffffffffff", 60, &[], 40 * DAY);
  for live in ["deps/libleaf-aaaaaaaaaaaaaaaa.rlib", "deps/libmid-bbbbbbbbbbbbbbbb.rlib", "deps/libmid-bbbbbbbbbbbbbbbb.rmeta", "deps/mid-bbbbbbbbbbbbbbbb.d", "build/mid_build-cccccccccccccccc/out/gen.rs"] {
    write(&profile.join(live), b"in use");
    age(&profile.join(live), 30 * DAY);
  }
  write(&profile.join("deps/libmid-eeeeeeeeeeeeeeee.rlib"), &[1u8; 1000]);
  write(&profile.join("deps/mid-eeeeeeeeeeeeeeee.d"), b"deps");
  write(&profile.join("deps/libmid_build-ffffffffffffffff.rlib"), &[2u8; 500]);
  write(&profile.join("examples/demo-eeeeeeeeeeeeeeee"), &[3u8; 300]);
  write(&profile.join("build/mid_build-ffffffffffffffff/out/generated.rs"), &[4u8; 2000]);
  fs::hard_link(profile.join("deps/libmid-eeeeeeeeeeeeeeee.rlib"), profile.join("libold_mid.rlib")).unwrap();
  Built { _dir: dir, root, profile }
}

const STALE: [&str; 7] = [
  ".fingerprint/mid-eeeeeeeeeeeeeeee",
  ".fingerprint/mid_build-ffffffffffffffff",
  "deps/libmid-eeeeeeeeeeeeeeee.rlib",
  "deps/mid-eeeeeeeeeeeeeeee.d",
  "deps/libmid_build-ffffffffffffffff.rlib",
  "examples/demo-eeeeeeeeeeeeeeee",
  "build/mid_build-ffffffffffffffff",
];

const NEEDED: [&str; 8] = [
  ".fingerprint/leaf-aaaaaaaaaaaaaaaa",
  ".fingerprint/mid-bbbbbbbbbbbbbbbb",
  ".fingerprint/mid_build-cccccccccccccccc",
  "deps/libleaf-aaaaaaaaaaaaaaaa.rlib",
  "deps/libmid-bbbbbbbbbbbbbbbb.rlib",
  "deps/libmid-bbbbbbbbbbbbbbbb.rmeta",
  "deps/mid-bbbbbbbbbbbbbbbb.d",
  "build/mid_build-cccccccccccccccc/out/gen.rs",
];

fn present(b: &Built, paths: &[&str]) -> Vec<bool> {
  paths.iter().map(|p| b.profile.join(p).exists()).collect()
}

#[tokio::test]
async fn units_no_recent_compile_needed_are_removed_and_what_one_needs_is_kept() {
  let b = built();
  let planned = prune(&PruneOptions { dry_run: true, ..options(&b.root) }).await.unwrap();
  assert_eq!(planned.removed_artifact_units, 2, "{planned:?}");
  assert_eq!(present(&b, &STALE), [true; 7], "a dry run removes nothing");

  let done = prune(&options(&b.root)).await.unwrap();
  assert!(done.errors.is_empty(), "{:?}", done.errors);
  assert_eq!(done.removed_artifact_units, 2);
  assert_eq!(done.removed_artifact_bytes, planned.removed_artifact_bytes);
  assert!((2800..3800).contains(&done.removed_artifact_bytes), "the rlib a link outside deps still holds frees nothing: {done:?}");
  assert_eq!(present(&b, &STALE), [false; 7]);
  assert_eq!(present(&b, &NEEDED), [true; 8], "old units a recent compile depends on stay");
  assert!(b.profile.join("libold_mid.rlib").exists());
  assert_eq!((done.busy_targets, done.unsettled_targets), (0, 0));
}

#[tokio::test]
async fn an_old_unit_no_later_compile_replaced_is_kept() {
  let b = built();
  unit(&b.profile, "tool-9999999999999999", 70, &[], 40 * DAY);
  write(&b.profile.join("deps/tool-9999999999999999"), b"a test binary nobody rebuilt in a while");

  let done = prune(&options(&b.root)).await.unwrap();
  assert_eq!(done.removed_artifact_units, 2, "{done:?}");
  assert!(b.profile.join(".fingerprint/tool-9999999999999999").exists());
  assert!(b.profile.join("deps/tool-9999999999999999").exists());
}

/// Cargo makes a unit's directory before it compiles the unit and fills it when the compile
/// succeeds.
#[tokio::test]
async fn a_unit_cargo_planned_and_never_built_is_left_alone() {
  let b = built();
  for planned in ["ghost-1111111111111111", "ghost-2222222222222222"] {
    fs::create_dir_all(b.profile.join(".fingerprint").join(planned)).unwrap();
  }
  write(&b.profile.join(".fingerprint/ghost-2222222222222222/invoked.timestamp"), b"This file has an mtime of when this was started.");
  age(&b.profile.join(".fingerprint/ghost-2222222222222222/invoked.timestamp"), 40 * DAY);
  write(&b.profile.join("build/ghost-1111111111111111/out/partial"), b"left by a build script that failed");

  let done = prune(&options(&b.root)).await.unwrap();
  assert_eq!(done.removed_artifact_units, 2, "{done:?}");
  assert!(b.profile.join(".fingerprint/ghost-1111111111111111").exists());
  assert!(b.profile.join(".fingerprint/ghost-2222222222222222").exists());
  assert!(b.profile.join("build/ghost-1111111111111111/out/partial").exists());
}

/// Writes a unit's records with the names Cargo gives them: `lib-<target>` for the unit and
/// the target's name on each dependency. `fingerprint` 0 leaves out the fingerprint file.
fn named_unit(profile: &Path, dir: &str, target: &str, fingerprint: u64, deps: &[(&str, u64)], age_seconds: u64) {
  let records = profile.join(".fingerprint").join(dir);
  let package_id = |name: &str| name.bytes().fold(7u64, |id, b| id.wrapping_mul(31).wrapping_add(u64::from(b)));
  let deps: Vec<String> = deps.iter().map(|(name, d)| format!("[{},\"{name}\",false,{d}]", package_id(name))).collect();
  let json = records.join(format!("lib-{target}.json"));
  write(&json, format!("{{\"rustc\":1,\"deps\":[{}],\"local\":[]}}", deps.join(",")).as_bytes());
  age(&json, age_seconds);
  if fingerprint != 0 {
    let hex: String = fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
    write(&records.join(format!("lib-{target}")), hex.as_bytes());
    age(&records.join(format!("lib-{target}")), age_seconds);
  }
}

/// `mid` compiled and got a new fingerprint, then `leaf` failed to compile: its records
/// still name the fingerprint `mid` had before.
#[tokio::test]
async fn after_a_build_that_stopped_halfway_a_dependency_is_found_by_its_name() {
  let dir = tempfile::tempdir().unwrap();
  let target = dir.path().join("p/target");
  let profile = target.join("debug");
  write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  named_unit(&profile, "leaf-aaaaaaaaaaaaaaaa", "leaf", 0, &[("mid", 20)], 0);
  named_unit(&profile, "mid-bbbbbbbbbbbbbbbb", "mid", 21, &[("base", 40)], 0);
  named_unit(&profile, "mid-eeeeeeeeeeeeeeee", "mid", 50, &[], 40 * DAY);
  named_unit(&profile, "base-1111111111111111", "base", 40, &[], 20 * DAY);
  named_unit(&profile, "base-2222222222222222", "base", 41, &[], 40 * DAY);

  let done = prune(&options(dir.path())).await.unwrap();
  assert_eq!((done.unsettled_targets, done.removed_artifact_units), (0, 1), "{done:?}");
  let kept = |unit: &str| profile.join(".fingerprint").join(unit).exists();
  assert!(!kept("base-2222222222222222"), "an older build of base that nothing names");
  assert!(kept("mid-eeeeeeeeeeeeeeee"), "leaf names a mid by a fingerprint that is gone, so every mid stays");
  assert!(kept("mid-bbbbbbbbbbbbbbbb") && kept("base-1111111111111111") && kept("leaf-aaaaaaaaaaaaaaaa"));
}

#[tokio::test]
async fn a_target_dir_a_build_holds_is_left_alone() {
  use std::os::fd::AsRawFd;
  let b = built();
  let stale_object = b.profile.join("deps/mid-bbbbbbbbbbbbbbbb.1cgu.1old.rcgu.o");
  write(&stale_object, &[0xcf, 0xfa, 0xed, 0xfe]);
  write(&b.profile.join(".cargo-lock"), b"");
  let building = fs::File::open(b.profile.join(".cargo-lock")).unwrap();
  // SAFETY: flock on a descriptor this test owns.
  assert_eq!(unsafe { libc::flock(building.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

  let held = prune(&options(&b.root)).await.unwrap();
  assert_eq!((held.busy_targets, held.removed_artifact_units, held.removed_objects), (1, 0, 0), "{held:?}");
  assert_eq!(present(&b, &STALE), [true; 7]);
  assert!(stale_object.exists());

  drop(building);
  let free = prune(&options(&b.root)).await.unwrap();
  assert_eq!((free.busy_targets, free.removed_artifact_units), (0, 2), "{free:?}");
}

#[tokio::test]
async fn units_are_left_alone_while_the_last_build_stopped_halfway() {
  let b = built();
  fs::remove_file(b.profile.join(".fingerprint/mid-bbbbbbbbbbbbbbbb/lib-x")).unwrap();

  let report = prune(&options(&b.root)).await.unwrap();
  assert_eq!((report.unsettled_targets, report.removed_artifact_units), (1, 0), "{report:?}");
  assert_eq!(present(&b, &STALE), [true; 7], "leaf names a fingerprint of mid that no unit has, so what leaf needs is not known");
}

mod with_cargo {
  use super::*;
  use std::path::PathBuf;
  use std::process::Command;

  const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

  fn text(path: &Path, text: &str) {
    write(path, text.as_bytes());
  }

  fn build(root: &Path) -> String {
    build_with(root, &[])
  }

  fn build_with(root: &Path, env: &[(&str, &Path)]) -> String {
    let out = Command::new("cargo")
      .envs(env.iter().copied())
      .args(["build", "-v", "--offline"])
      .current_dir(root.join("app"))
      .env("RUSTC_WRAPPER", DAMASMUS)
      .env("DAMASMUS_MODE", "local")
      .env("DAMASMUS_STORE", root.join("store"))
      .env("DAMASMUS_STATE_DIR", root.join("state"))
      .env("CARGO_TARGET_DIR", root.join("app/target"))
      .env("CARGO_INCREMENTAL", "1")
      .env_remove("RUSTFLAGS")
      .output()
      .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "cargo failed:\n{stderr}");
    stderr
  }

  fn in_deps(deps: &Path, matches: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    fs::read_dir(deps)
      .unwrap()
      .map(|e| e.unwrap().path())
      .filter(|p| matches(&p.file_name().unwrap().to_string_lossy()))
      .collect()
  }

  /// Builds a binary and a library it depends on through several edits, then once more with
  /// the library's features changed, which gives both units new hashes.
  #[tokio::test]
  async fn a_pruned_target_dir_is_still_fresh_and_its_binary_keeps_its_debug_map() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    text(&root.join("shared/Cargo.toml"), "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nloud = []\n");
    text(&root.join("shared/src/lib.rs"), "pub fn word() -> &'static str { \"one\" }\n");
    text(
      &root.join("app/Cargo.toml"),
      "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
    );
    text(&root.join("app/src/main.rs"), "fn main() { println!(\"{}\", shared::word()); }\n");
    build(&root);
    for word in ["two", "three"] {
      text(&root.join("shared/src/lib.rs"), &format!("pub fn word() -> &'static str {{ \"{word}\" }}\n"));
      text(&root.join("app/src/main.rs"), &format!("fn main() {{ println!(\"{{}} {word}\", shared::word()); }}\n"));
      build(&root);
    }
    let deps = root.join("app/target/debug/deps");
    let first_units = in_deps(&deps, |name| name.ends_with(".d"));

    std::thread::sleep(Duration::from_millis(1200));
    let features_changed = SystemTime::now();
    std::thread::sleep(Duration::from_millis(1200));
    text(
      &root.join("app/Cargo.toml"),
      "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\", features = [\"loud\"] }\n",
    );
    build(&root);
    let objects_before = in_deps(&deps, |name| name.ends_with(".rcgu.o")).len();

    let report = prune(&PruneOptions {
      roots: vec![root.join("app")],
      threads: 2,
      older_than: features_changed.elapsed().unwrap(),
      dry_run: false,
    })
    .await
    .unwrap();
    assert!(report.errors.is_empty(), "{:?}", report.errors);
    assert_eq!((report.busy_targets, report.unsettled_targets), (0, 0), "{report:?}");
    assert_eq!(report.removed_artifact_units, first_units.len(), "the units from before the feature change: {report:?}");
    assert!(first_units.iter().all(|d| !d.exists()));

    let again = build(&root);
    assert!(!again.contains("Compiling") && !again.contains("Running `"), "everything Cargo needs is still there:\n{again}");
    let ran = Command::new(root.join("app/target/debug/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "three three");

    if cfg!(target_os = "macos") {
      let exe = in_deps(&deps, |name| name.starts_with("app-") && !name.contains('.')).pop().unwrap();
      let named = damasmus::debugmap::object_names(&exe).unwrap().unwrap();
      assert!(!named.is_empty());
      assert!(named.iter().all(|object| deps.join(object).is_file()), "an object the binary's debug map names is gone");
      let objects_after = in_deps(&deps, |name| name.ends_with(".rcgu.o")).len();
      assert_eq!(objects_after, named.len(), "{objects_before} object files before, only the named ones after");
      assert!(report.removed_objects > 0, "{report:?}");
    }
  }

  /// The whole path a target dir takes when Cargo did not create it, so it has no tag: the
  /// wrapper records it, a prune with no directories finds it by that record and the build
  /// is fresh afterwards.
  #[test]
  fn a_target_dir_made_before_cargo_is_recorded_pruned_and_still_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    text(&root.join("shared/Cargo.toml"), "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n");
    text(&root.join("shared/src/lib.rs"), "pub fn word() -> &'static str { \"one\" }\n");
    text(
      &root.join("app/Cargo.toml"),
      "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n",
    );
    text(&root.join("app/src/main.rs"), "fn main() { println!(\"{}\", shared::word()); }\n");
    fs::create_dir_all(root.join("app/target")).unwrap();
    build(&root);
    for word in ["two", "three"] {
      text(&root.join("shared/src/lib.rs"), &format!("pub fn word() -> &'static str {{ \"{word}\" }}\n"));
      text(&root.join("app/src/main.rs"), &format!("fn main() {{ println!(\"{{}} {word}\", shared::word()); }}\n"));
      build(&root);
    }
    assert!(!root.join("app/target/CACHEDIR.TAG").exists(), "Cargo tags only a target dir it creates");
    let deps = root.join("app/target/debug/deps");
    let objects_before = in_deps(&deps, |name| name.ends_with(".rcgu.o")).len();

    let elsewhere = tempfile::tempdir().unwrap();
    let pruned = Command::new(DAMASMUS)
      .arg("prune")
      .current_dir(elsewhere.path())
      .env("DAMASMUS_CONFIG", root.join("no-config.yaml"))
      .env("DAMASMUS_STATE_DIR", root.join("state"))
      .env("DAMASMUS_STORE", root.join("store"))
      .output()
      .unwrap();
    let said = String::from_utf8_lossy(&pruned.stderr).into_owned();
    assert!(pruned.status.success(), "{said}");
    assert!(!said.contains("working on the current directory"), "the record names the target dir: {said}");
    let report = String::from_utf8_lossy(&pruned.stdout).into_owned();
    assert!(report.contains("Errors: 0"), "{report}");

    let again = build(&root);
    assert!(!again.contains("Compiling") && !again.contains("Running `"), "everything Cargo needs is still there:\n{again}");
    let ran = Command::new(root.join("app/target/debug/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "three three");

    if cfg!(target_os = "macos") {
      let exe = in_deps(&deps, |name| name.starts_with("app-") && !name.contains('.')).pop().unwrap();
      let named = damasmus::debugmap::object_names(&exe).unwrap().unwrap();
      assert!(!named.is_empty());
      assert!(named.iter().all(|object| deps.join(object).is_file()), "an object the binary's debug map names is gone");
      let objects_after = in_deps(&deps, |name| name.ends_with(".rcgu.o")).len();
      assert_eq!(objects_after, named.len(), "{objects_before} object files before, only the named ones after:\n{report}");
      assert!(objects_before > objects_after, "{report}");
    }
  }

  /// `app` depends on a crate from the registry, then drops it from its manifest.
  #[test]
  fn a_dependency_dropped_from_the_manifest_goes_and_the_build_stays_fresh() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cargo_home = root.join("cargo_home");
    let extra = cargo_home.join("registry/src/index.crates.io-1949cf8c6b5b557f/extra-1.0.0");
    text(&extra.join("Cargo.toml"), "[package]\nname = \"extra\"\nversion = \"1.0.0\"\nedition = \"2021\"\n");
    text(&extra.join("src/lib.rs"), "pub fn word() -> &'static str { \"extra\" }\n");
    let manifest = |dependencies: &str| format!("[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\n{dependencies}");
    text(&root.join("app/Cargo.toml"), &manifest(&format!("extra = {{ path = \"{}\" }}\n", extra.display())));
    text(&root.join("app/src/main.rs"), "fn main() { println!(\"{}\", extra::word()); }\n");
    let env = [("CARGO_HOME", cargo_home.as_path())];
    build_with(&root, &env);
    let deps = root.join("app/target/debug/deps");
    assert_eq!(in_deps(&deps, |name| name.starts_with("libextra-")).len(), 2, "its rlib and its metadata");

    text(&root.join("app/Cargo.toml"), &manifest(""));
    text(&root.join("app/src/main.rs"), "fn main() { println!(\"alone\"); }\n");
    build_with(&root, &env);

    let pruned = Command::new(DAMASMUS)
      .args(["prune", "--older-than-days", "0"])
      .arg(root.join("app"))
      .env("CARGO_HOME", &cargo_home)
      .env("DAMASMUS_CONFIG", root.join("no-config.yaml"))
      .env("DAMASMUS_STATE_DIR", root.join("state"))
      .env("DAMASMUS_STORE", root.join("store"))
      .output()
      .unwrap();
    let report = String::from_utf8_lossy(&pruned.stdout).into_owned();
    assert!(pruned.status.success(), "{}", String::from_utf8_lossy(&pruned.stderr));
    assert!(report.contains("Errors: 0"), "{report}");
    assert_eq!(in_deps(&deps, |name| name.contains("extra-")), Vec::<PathBuf>::new(), "{report}");

    let again = build_with(&root, &env);
    assert!(!again.contains("Compiling") && !again.contains("Running `"), "everything Cargo needs is still there:\n{again}");
    let ran = Command::new(root.join("app/target/debug/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), "alone");
  }
}

#[tokio::test]
async fn incremental_state_in_a_target_dir_a_build_holds_is_left_alone() {
  use std::os::fd::AsRawFd;
  let dir = tempfile::tempdir().unwrap();
  let target = dir.path().join("p/target");
  write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  let old = target.join("debug/incremental/old_crate-1a2b3c/s-1/dep-graph.bin");
  write(&old, &[1u8; 1000]);
  age(&old, 30 * DAY);
  write(&target.join("debug/.cargo-lock"), b"");
  let building = fs::File::open(target.join("debug/.cargo-lock")).unwrap();
  // SAFETY: flock on a descriptor this test owns.
  assert_eq!(unsafe { libc::flock(building.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);

  let held = prune(&options(dir.path())).await.unwrap();
  assert_eq!((held.busy_targets, held.removed_units, held.kept_units), (1, 0, 1), "{held:?}");
  assert!(old.exists());

  drop(building);
  let free = prune(&options(dir.path())).await.unwrap();
  assert_eq!((free.busy_targets, free.removed_units), (0, 1), "{free:?}");
  assert!(!old.exists());
}

mod from_the_command_line {
  use super::*;
  use std::os::unix::ffi::OsStrExt;
  use std::path::PathBuf;
  use std::process::{Command, Output};

  const DAMASMUS: &str = env!("CARGO_BIN_EXE_damasmus");

  /// Runs damasmus with no config file and `state` as its state dir.
  fn damasmus(state: &Path, args: &[&str]) -> Output {
    Command::new(DAMASMUS)
      .args(args)
      .env("DAMASMUS_CONFIG", state.join("no-config.yaml"))
      .env("DAMASMUS_STATE_DIR", state)
      .env("DAMASMUS_STORE", state.join("store"))
      .output()
      .unwrap()
  }

  /// A target dir holding one object file no debug map names, recorded in `state` as a build
  /// records it, beside the record of a target dir that is gone. Returns the object file.
  fn recorded_target(root: &Path, state: &Path) -> PathBuf {
    let target = root.join("p/target");
    write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
    let object = target.join("debug/deps/x-0123456789abcdef.1cgu.1old.rcgu.o");
    write(&object, &[0xcf, 0xfa, 0xed, 0xfe]);
    write(&state.join("targets/built-in"), target.as_os_str().as_bytes());
    write(&state.join("targets/removed-since"), root.join("gone/target").as_os_str().as_bytes());
    object
  }

  fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
  }

  #[test]
  fn prune_without_directories_covers_the_target_dirs_builds_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let object = recorded_target(&root, &state);

    let planned = damasmus(&state, &["prune", "--dry-run"]);
    assert!(planned.status.success(), "{}", text(&planned.stderr));
    assert!(text(&planned.stdout).contains("Would remove 1 object files"), "{}", text(&planned.stdout));
    assert!(object.exists());
    assert!(state.join("targets/removed-since").exists(), "a dry run writes nothing");

    let done = damasmus(&state, &["prune"]);
    assert!(done.status.success(), "{}", text(&done.stderr));
    assert!(!object.exists());
  }

  #[test]
  fn prune_reaches_a_recorded_target_dir_that_has_no_tag() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let target = root.join("p/target");
    fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
    let object = target.join("debug/deps/x-0123456789abcdef.1cgu.1old.rcgu.o");
    write(&object, &[0xcf, 0xfa, 0xed, 0xfe]);
    write(&state.join("targets/built-in"), target.as_os_str().as_bytes());

    let planned = damasmus(&state, &["prune", "--dry-run"]);
    assert!(planned.status.success(), "{}", text(&planned.stderr));
    assert!(text(&planned.stdout).contains("Would remove 1 object files"), "{}", text(&planned.stdout));

    let done = damasmus(&state, &["prune"]);
    assert!(done.status.success(), "{}", text(&done.stderr));
    assert!(!object.exists());
    assert!(state.join("targets/built-in").exists(), "it is still a target dir");
  }

  /// `app` used to depend on `extra`, a crate from the registry, and no longer does.
  #[test]
  fn a_registry_crate_nothing_depends_on_any_more_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let cargo_home = root.join("cargo_home");
    let target = root.join("p/target");
    let profile = target.join("debug");
    write(&target.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
    named_unit(&profile, "app-aaaaaaaaaaaaaaaa", "app", 10, &[("mid", 20)], 0);
    named_unit(&profile, "app-eeeeeeeeeeeeeeee", "app", 11, &[("mid", 20), ("extra", 30)], 40 * DAY);
    named_unit(&profile, "mid-bbbbbbbbbbbbbbbb", "mid", 20, &[], 40 * DAY);
    named_unit(&profile, "extra-cccccccccccccccc", "extra", 30, &[("extra_dep", 40)], 40 * DAY);
    named_unit(&profile, "extra_dep-dddddddddddddddd", "extra_dep", 40, &[], 40 * DAY);
    named_unit(&profile, "tool-9999999999999999", "tool", 50, &[], 40 * DAY);
    let registry = cargo_home.join("registry/src/index.crates.io-1949cf8c6b5b557f");
    let dep_info = |unit: &str, source: &Path| {
      write(&profile.join(format!("deps/{unit}.d")), format!("{0}/deps/lib{unit}.rmeta: {1}\n\n{1}:\n", profile.display(), source.display()).as_bytes());
      write(&profile.join(format!("deps/lib{unit}.rlib")), b"!<arch>\n");
    };
    dep_info("extra-cccccccccccccccc", &registry.join("extra-1.0.0/src/lib.rs"));
    dep_info("extra_dep-dddddddddddddddd", &registry.join("extra_dep-1.0.0/src/lib.rs"));
    dep_info("mid-bbbbbbbbbbbbbbbb", &registry.join("mid-1.0.0/src/lib.rs"));
    dep_info("tool-9999999999999999", &root.join("p/tool/src/lib.rs"));
    let prune = |args: &[&str]| {
      Command::new(DAMASMUS)
        .args(args)
        .arg(&target)
        .env("CARGO_HOME", &cargo_home)
        .env("DAMASMUS_CONFIG", state.join("no-config.yaml"))
        .env("DAMASMUS_STATE_DIR", &state)
        .output()
        .unwrap()
    };

    let done = prune(&["prune"]);
    assert!(done.status.success(), "{}", text(&done.stderr));
    assert!(text(&done.stdout).contains("Removed 3 replaced or orphaned units"), "{}", text(&done.stdout));
    let kept = |unit: &str| profile.join(".fingerprint").join(unit).exists();
    assert!(!kept("app-eeeeeeeeeeeeeeee"), "the build of app that a later one replaced");
    assert!(!kept("extra-cccccccccccccccc") && !profile.join("deps/libextra-cccccccccccccccc.rlib").exists(), "only the old app used extra");
    assert!(!kept("extra_dep-dddddddddddddddd"), "only extra used extra_dep");
    assert!(kept("mid-bbbbbbbbbbbbbbbb"), "app still uses mid");
    assert!(kept("tool-9999999999999999"), "a crate of the project's own that nothing depends on is a thing someone builds");
    assert!(kept("app-aaaaaaaaaaaaaaaa"));
  }

  #[test]
  fn measure_without_directories_covers_the_target_dirs_builds_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    recorded_target(&root, &state);

    let measured = damasmus(&state, &["measure"]);
    assert!(measured.status.success(), "{}", text(&measured.stderr));
    assert!(text(&measured.stdout).contains("- Target dirs: 1\n"), "{}", text(&measured.stdout));
    assert!(state.join("targets/removed-since").exists(), "measure only reads");
  }

  #[test]
  fn with_nothing_recorded_and_no_roots_prune_and_measure_work_on_the_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("st");
    let object = recorded_target(&root, &state);
    fs::remove_dir_all(state.join("targets")).unwrap();
    let here = |args: &[&str]| {
      Command::new(DAMASMUS)
        .args(args)
        .current_dir(&root)
        .env("DAMASMUS_CONFIG", state.join("no-config.yaml"))
        .env("DAMASMUS_STATE_DIR", &state)
        .env("DAMASMUS_STORE", state.join("store"))
        .output()
        .unwrap()
    };

    let measured = here(&["measure"]);
    assert!(measured.status.success(), "{}", text(&measured.stderr));
    assert!(text(&measured.stdout).contains("- Target dirs: 1\n"), "{}", text(&measured.stdout));

    let pruned = here(&["prune"]);
    assert!(pruned.status.success(), "{}", text(&pruned.stderr));
    assert!(!object.exists());
    let said = text(&pruned.stderr);
    assert!(said.contains("no build recorded since this version was installed"), "{said}");
    assert!(said.contains(&format!("working on the current directory, {}", root.display())), "{said}");

    let dedup = here(&["dedup", "--dry-run"]);
    assert!(dedup.status.success(), "{}", text(&dedup.stderr));
    assert!(text(&dedup.stderr).contains(&format!("working on the current directory, {}", root.display())), "{}", text(&dedup.stderr));
    assert!(text(&dedup.stdout).contains("Duplicate groups: 0"), "{}", text(&dedup.stdout));
  }
}
