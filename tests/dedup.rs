use damasmus::dedup::{DedupOptions, dedup};
use damasmus::measure::measure_with_memo;
use damasmus::memo::Memo;
use damasmus::prune::{PruneOptions, prune};
use damasmus::report::Summary;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
const SIZE: usize = 64 * 1024;

fn write(path: &Path, bytes: &[u8]) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, bytes).unwrap();
}

fn age(path: &Path, seconds: u64) {
  let when = SystemTime::now() - Duration::from_secs(seconds);
  let file = fs::File::options().write(true).open(path).unwrap();
  file.set_times(fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
}

fn cargo_target(dir: &Path) {
  write(&dir.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  write(&dir.join(".rustc_info.json"), b"{}");
}

fn bytes(seed: u8) -> Vec<u8> {
  (0..SIZE).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

struct Fixture {
  _dir: tempfile::TempDir,
  root: PathBuf,
  state: PathBuf,
  a: PathBuf,
  b: PathBuf,
  c: PathBuf,
}

/// Three target dirs holding the same serde rlib, all older than the minimum age.
fn fixture() -> Fixture {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().join("roots");
  let state = dir.path().join("state");
  let a = root.join("a/target/debug/deps/libserde-0123456789abcdef.rlib");
  let b = root.join("b/target/debug/deps/libserde-0123456789abcdef.rlib");
  let c = root.join("c/target/release/deps/libserde-0123456789abcdef.rlib");
  for (target, file) in [("a/target", &a), ("b/target", &b), ("c/target", &c)] {
    cargo_target(&root.join(target));
    write(file, &bytes(7));
    age(file, 3600);
  }
  fs::set_permissions(&b, fs::Permissions::from_mode(0o640)).unwrap();
  Fixture {
    _dir: dir,
    root,
    state,
    a,
    b,
    c,
  }
}

fn options(f: &Fixture) -> DedupOptions {
  DedupOptions {
    roots: vec![f.root.clone()],
    state_dir: f.state.clone(),
    threads: 2,
    min_age: Duration::from_secs(600),
    dry_run: false,
  }
}

#[tokio::test]
async fn dedup_replaces_duplicates_with_clones_keeping_bytes_times_and_mode() {
  let f = fixture();
  let before_b = fs::metadata(&f.b).unwrap();
  let before_c = fs::metadata(&f.c).unwrap();

  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!(report.swapped_files, 2, "{report:?}");
  assert_eq!(report.swapped_bytes, 2 * SIZE as u64);
  assert!(report.errors.is_empty(), "{:?}", report.errors);

  for (path, before) in [(&f.b, &before_b), (&f.c, &before_c)] {
    let after = fs::metadata(path).unwrap();
    assert_eq!(fs::read(path).unwrap(), bytes(7));
    assert_ne!(after.ino(), before.ino(), "{} was not replaced", path.display());
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    assert_eq!(after.mode() & 0o7777, before.mode() & 0o7777);
  }
  assert_eq!(fs::read(&f.a).unwrap(), bytes(7));
}

#[tokio::test]
async fn dry_run_changes_nothing() {
  let f = fixture();
  let inodes: Vec<u64> = [&f.a, &f.b, &f.c].iter().map(|p| fs::metadata(p).unwrap().ino()).collect();

  let report = dedup(&DedupOptions {
    dry_run: true,
    ..options(&f)
  })
  .await
  .unwrap();
  assert_eq!(report.swapped_files, 2);
  let after: Vec<u64> = [&f.a, &f.b, &f.c].iter().map(|p| fs::metadata(p).unwrap().ino()).collect();
  assert_eq!(after, inodes);
}

#[tokio::test]
async fn second_run_swaps_nothing_and_measure_stops_counting_clones() {
  let f = fixture();
  dedup(&options(&f)).await.unwrap();

  let again = dedup(&options(&f)).await.unwrap();
  assert_eq!(again.swapped_files, 0, "{again:?}");
  assert_eq!(again.already_cloned, 2);

  let memo = Memo::load(&f.state).unwrap();
  let m = measure_with_memo(std::slice::from_ref(&f.root), 2, Some(&memo)).await.unwrap();
  let s = Summary::new(&m);
  assert_eq!(s.duplicate_groups, 1);
  assert_eq!(s.reclaimable_bytes, 0);
  assert_eq!(m.hashed_now, 0, "memo should have answered every hash");
}

/// Replaces `paths` with clones of one copy outside the roots, as a cache hit restores them
/// from the store.
#[cfg(target_os = "macos")]
fn restored_from_store(f: &Fixture, paths: &[&Path]) {
  let stored = f._dir.path().join("store/libserde.rlib");
  write(&stored, &bytes(7));
  for path in paths {
    fs::remove_file(path).unwrap();
    damasmus::clone::clone_file(&stored, path).unwrap();
    age(path, 3600);
  }
}

#[cfg(target_os = "macos")]
async fn summary(f: &Fixture) -> Summary {
  let memo = Memo::load(&f.state).unwrap_or_else(|_| Memo::empty());
  Summary::new(&measure_with_memo(std::slice::from_ref(&f.root), 2, Some(&memo)).await.unwrap())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn files_a_cache_hit_restored_as_clones_count_as_already_cloned() {
  let f = fixture();
  restored_from_store(&f, &[&f.a, &f.b, &f.c]);

  assert_eq!(summary(&f).await.reclaimable_bytes, 0);
  let report = dedup(&DedupOptions { dry_run: true, ..options(&f) }).await.unwrap();
  assert_eq!((report.swapped_files, report.already_cloned), (0, 2), "{report:?}");
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_copy_beside_restored_clones_is_replaced_by_a_clone_of_one_of_them() {
  let f = fixture();
  restored_from_store(&f, &[&f.b, &f.c]);
  let before_a = fs::metadata(&f.a).unwrap().ino();

  assert_eq!(summary(&f).await.reclaimable_bytes, SIZE as u64);
  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!((report.swapped_files, report.swapped_bytes, report.already_cloned), (1, SIZE as u64, 1), "{report:?}");
  assert_ne!(fs::metadata(&f.a).unwrap().ino(), before_a, "a was the only copy of its own");
  assert_eq!(damasmus::space::private_size(&f.a).unwrap(), Some(0));
  assert_eq!(fs::read(&f.a).unwrap(), bytes(7));
}

#[tokio::test]
async fn recently_written_files_are_left_alone() {
  let f = fixture();
  write(&f.c, &bytes(7));

  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!(report.swapped_files, 1);
  assert_eq!(report.skipped_recent, 1);
}

#[tokio::test]
async fn a_file_with_an_unknown_hard_link_is_skipped() {
  let f = fixture();
  let outside = f.root.parent().unwrap().join("outside.rlib");
  fs::hard_link(&f.c, &outside).unwrap();

  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!(report.swapped_files, 1);
  assert_eq!(report.skipped_links, 1);
  assert_eq!(fs::metadata(&f.c).unwrap().ino(), fs::metadata(&outside).unwrap().ino());
}

#[tokio::test]
async fn known_hard_links_are_all_replaced() {
  let f = fixture();
  let uplift = f.root.join("c/target/release/deps/serde-0123456789abcdef.cgu1.rcgu.o");
  fs::hard_link(&f.c, &uplift).unwrap();

  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!(report.swapped_files, 2);
  assert_eq!(report.skipped_links, 0);
  assert_eq!(fs::read(&uplift).unwrap(), bytes(7));
  assert_eq!(fs::metadata(&uplift).unwrap().nlink(), 1);
  assert_eq!(fs::metadata(&f.c).unwrap().nlink(), 1);

  let again = dedup(&options(&f)).await.unwrap();
  assert_eq!(again.swapped_files, 0, "every replaced link is already a clone: {:?}", again.swaps);
}

#[tokio::test]
async fn leftover_temp_files_from_a_crashed_run_are_removed() {
  let f = fixture();
  let temp = f.c.with_file_name("libserde-0123456789abcdef.rlib.damasmus-tmp");
  write(&temp, b"partial");
  damasmus::journal::Journal::open(&f.state).unwrap().intent(&temp).unwrap();

  let report = dedup(&options(&f)).await.unwrap();
  assert_eq!(report.recovered_temps, 1);
  assert!(!temp.exists());
}

#[tokio::test]
async fn prune_removes_incremental_units_older_than_the_limit() {
  let dir = tempfile::tempdir().unwrap();
  let t = dir.path().join("p/target");
  cargo_target(&t);
  let old = t.join("debug/incremental/old_crate-1a2b3c/s-1/dep-graph.bin");
  let fresh = t.join("debug/incremental/fresh_crate-4d5e6f/s-1/dep-graph.bin");
  write(&old, &[1u8; 1000]);
  write(&fresh, &[2u8; 500]);
  age(&old, 30 * 24 * 3600);
  let deps = t.join("debug/deps/libx-0123456789abcdef.rlib");
  write(&deps, b"x");
  age(&deps, 30 * 24 * 3600);

  let opts = PruneOptions {
    roots: vec![dir.path().to_path_buf()],
    threads: 2,
    keep_builds: 8,
    fallback: Duration::from_secs(14 * 24 * 3600),
    max_size: None,
    dry_run: true,
  };
  let planned = prune(&opts).await.unwrap();
  assert_eq!(planned.removed_units, 1);
  assert_eq!(planned.removed_bytes, 1000);
  assert!(old.exists());

  let done = prune(&PruneOptions { dry_run: false, ..opts }).await.unwrap();
  assert_eq!(done.removed_units, 1);
  assert!(!t.join("debug/incremental/old_crate-1a2b3c").exists());
  assert!(fresh.exists());
  assert!(deps.exists());
}

#[tokio::test]
async fn a_dry_run_leaves_an_interrupted_runs_temp_file_for_the_next_real_run() {
  let f = fixture();
  let temp = f.c.with_file_name("libserde-0123456789abcdef.rlib.damasmus-tmp");
  write(&temp, b"partial");
  damasmus::journal::Journal::open(&f.state).unwrap().intent(&temp).unwrap();

  let planned = dedup(&DedupOptions {
    dry_run: true,
    ..options(&f)
  })
  .await
  .unwrap();
  assert_eq!(planned.recovered_temps, 0);
  assert!(temp.exists());

  let done = dedup(&options(&f)).await.unwrap();
  assert_eq!(done.recovered_temps, 1);
  assert!(!temp.exists());
}

#[tokio::test]
async fn a_run_is_refused_while_another_run_holds_the_state_dir() {
  use std::os::fd::AsRawFd;
  let f = fixture();
  fs::create_dir_all(&f.state).unwrap();
  let running = fs::File::options().create(true).truncate(false).write(true).open(f.state.join("dedup.lock")).unwrap();
  // SAFETY: flock on a descriptor this test owns.
  assert_eq!(unsafe { libc::flock(running.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0);
  let inodes: Vec<u64> = [&f.a, &f.b, &f.c].iter().map(|p| fs::metadata(p).unwrap().ino()).collect();

  let refused = dedup(&options(&f)).await;
  assert!(refused.is_err(), "{refused:?}");
  let after: Vec<u64> = [&f.a, &f.b, &f.c].iter().map(|p| fs::metadata(p).unwrap().ino()).collect();
  assert_eq!(after, inodes);

  let planned = dedup(&DedupOptions {
    dry_run: true,
    ..options(&f)
  })
  .await
  .unwrap();
  assert_eq!(planned.swapped_files, 2, "a dry run only reads, so it runs beside a real one");

  drop(running);
  assert_eq!(dedup(&options(&f)).await.unwrap().swapped_files, 2);
}

fn files_under(dir: &Path) -> Vec<PathBuf> {
  let mut out = Vec::new();
  for entry in fs::read_dir(dir).unwrap().flatten() {
    if entry.file_type().unwrap().is_dir() {
      out.extend(files_under(&entry.path()));
    } else {
      out.push(entry.path());
    }
  }
  out
}

#[test]
fn a_dedup_killed_partway_leaves_every_file_whole_and_the_next_run_finishes_the_job() {
  for at_first_temp in [true, false] {
    let delay = if at_first_temp { "the first temp file" } else { "150 ms" };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let roots = root.join("roots");
    let state = root.join("state");
    for t in 0..3 {
      let target = roots.join(format!("p{t}/target"));
      cargo_target(&target);
      for i in 0..400u32 {
        let file = target.join(format!("debug/deps/libc{i}-0123456789abcdef.rlib"));
        write(&file, &bytes((i % 200) as u8));
        age(&file, 3600);
      }
    }
    let run = || {
      let mut command = Command::new(env!("CARGO_BIN_EXE_damasmus"));
      command.args(["dedup", roots.to_str().unwrap()]).env("DAMASMUS_STATE_DIR", &state).env("DAMASMUS_CONFIG", root.join("config.yaml"));
      command
    };
    let mut killed = run().stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    if at_first_temp {
      let started = std::time::Instant::now();
      while killed.try_wait().unwrap().is_none() && started.elapsed() < Duration::from_secs(30) {
        if files_under(&roots).iter().any(|f| f.to_string_lossy().ends_with(".damasmus-tmp")) {
          break;
        }
      }
    } else {
      std::thread::sleep(Duration::from_millis(150));
    }
    let _ = killed.kill();
    let _ = killed.wait();

    let whole = |when: &str| {
      for file in files_under(&roots).iter().filter(|f| f.extension().is_some_and(|e| e == "rlib")) {
        let i: u32 = file.file_name().unwrap().to_string_lossy()[4..].split('-').next().unwrap().parse().unwrap();
        assert_eq!(fs::read(file).unwrap(), bytes((i % 200) as u8), "{} {when}, killed at {delay}", file.display());
      }
    };
    whole("after the kill");
    let finished = run().output().unwrap();
    let said = String::from_utf8_lossy(&finished.stdout).into_owned();
    assert!(finished.status.success() && said.contains("Errors: 0"), "the next run, killed at {delay}:\n{said}{}", String::from_utf8_lossy(&finished.stderr));
    whole("after the next run");
    let temps: Vec<_> = files_under(&roots).into_iter().filter(|f| f.to_string_lossy().ends_with(".damasmus-tmp")).collect();
    assert!(temps.is_empty(), "temp files left after the next run, killed at {delay}: {temps:?}");
    let again = run().output().unwrap();
    assert!(String::from_utf8_lossy(&again.stdout).contains("Would replace 0 files") || String::from_utf8_lossy(&again.stdout).contains("Replaced 0 files"), "a third run still has work:\n{}", String::from_utf8_lossy(&again.stdout));
  }
}
