//! What the wrapper records in a target dir about the builds that ran there, under
//! `<target>/.damasmus/`.
//!
//! `builds` holds one line per build that compiled a unit the target dir did not have yet:
//! the pid of the `cargo` process and when the build's first such compile started, in
//! nanoseconds since the epoch. A rebuild after an edit compiles units the target dir
//! already has, so it adds no line. `locks` holds the path of every `Cargo.lock` whose
//! workspace has built a package of its own there.

use crate::flock;

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DIR: &str = ".damasmus";
const BUILDS: &str = "builds";
const LOCKS: &str = "locks";

/// How many build lines [`trim`] leaves at least.
const KEPT_LINES: usize = 64;

fn open_locked(target: &Path, name: &str) -> io::Result<File> {
  let dir = target.join(DIR);
  let open = || File::options().create(true).truncate(false).read(true).write(true).open(dir.join(name));
  let file = open().or_else(|e| match e.kind() {
    io::ErrorKind::NotFound => fs::create_dir_all(&dir).and_then(|()| open()),
    _ => Err(e),
  })?;
  flock::exclusive(&file)?;
  Ok(file)
}

fn read_all(file: &mut File) -> io::Result<String> {
  let mut text = String::new();
  file.seek(SeekFrom::Start(0))?;
  file.read_to_string(&mut text)?;
  Ok(text)
}

/// Records that the build run by `cargo_pid` compiled a unit `target` did not have. The
/// first such compile of a build adds its line. Later ones find the line already there.
pub fn record_new_unit(target: &Path, cargo_pid: u32, now: SystemTime) -> io::Result<()> {
  let mut file = open_locked(target, BUILDS)?;
  let text = read_all(&mut file)?;
  let last_pid = text.lines().last().and_then(|line| line.split(' ').next()).and_then(|pid| pid.parse::<u32>().ok());
  if last_pid == Some(cargo_pid) {
    return Ok(());
  }
  let nanos = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
  file.seek(SeekFrom::End(0))?;
  file.write_all(format!("{cargo_pid} {nanos}\n").as_bytes())
}

/// When each recorded build in `target` started, oldest first. Empty when none is recorded.
pub fn starts(target: &Path) -> Vec<SystemTime> {
  let text = fs::read_to_string(target.join(DIR).join(BUILDS)).unwrap_or_default();
  let mut starts: Vec<SystemTime> = text
    .lines()
    .filter_map(|line| line.split(' ').nth(1)?.parse::<u64>().ok())
    .map(|nanos| UNIX_EPOCH + Duration::from_nanos(nanos))
    .collect();
  starts.sort();
  starts
}

/// Drops the oldest build lines when there are more than twice the larger of `keep` and 64.
/// Only called while Cargo's locks are held, so no wrapper writes meanwhile.
pub fn trim(target: &Path, keep: usize) -> io::Result<()> {
  let path = target.join(DIR).join(BUILDS);
  let Ok(text) = fs::read_to_string(&path) else { return Ok(()) };
  let lines: Vec<&str> = text.lines().collect();
  let keep = keep.max(KEPT_LINES);
  if lines.len() <= 2 * keep {
    return Ok(());
  }
  let kept: String = lines[lines.len() - keep..].iter().map(|line| format!("{line}\n")).collect();
  let temp = path.with_extension("trim");
  fs::write(&temp, kept)?;
  fs::rename(temp, path)
}

/// Records the `Cargo.lock` of the workspace a package in `manifest_dir` belongs to: the
/// nearest one above it.
pub fn record_lock(target: &Path, manifest_dir: &Path) -> io::Result<()> {
  let Some(lock) = manifest_dir.ancestors().map(|dir| dir.join("Cargo.lock")).find(|lock| lock.is_file()) else {
    return Ok(());
  };
  let lock = std::path::absolute(lock)?;
  let line = lock.to_string_lossy();
  let known = fs::read_to_string(target.join(DIR).join(LOCKS)).unwrap_or_default();
  if known.lines().any(|known| known == line) {
    return Ok(());
  }
  let mut file = open_locked(target, LOCKS)?;
  if read_all(&mut file)?.lines().any(|known| known == line) {
    return Ok(());
  }
  file.seek(SeekFrom::End(0))?;
  file.write_all(format!("{line}\n").as_bytes())
}

/// The `Cargo.lock` files recorded for `target`.
pub fn locks(target: &Path) -> Vec<PathBuf> {
  fs::read_to_string(target.join(DIR).join(LOCKS)).unwrap_or_default().lines().map(PathBuf::from).collect()
}

/// The registry crates a `Cargo.lock` lists, as `<name>-<version>`, which is how Cargo names
/// a crate's directory under `registry/src/<index>/`.
pub fn registry_crates(lock: &str) -> Result<Vec<String>, String> {
  let doc: toml_edit::DocumentMut = lock.parse().map_err(|e: toml_edit::TomlError| e.to_string())?;
  let Some(packages) = doc.get("package").and_then(|p| p.as_array_of_tables()) else { return Ok(Vec::new()) };
  Ok(
    packages
      .iter()
      .filter(|package| package.get("source").and_then(|s| s.as_str()).is_some_and(|s| s.starts_with("registry+") || s.starts_with("sparse+")))
      .filter_map(|package| Some(format!("{}-{}", package.get("name")?.as_str()?, package.get("version")?.as_str()?)))
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_build_is_recorded_once_whatever_it_compiles() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path();
    let t = |secs: u64| UNIX_EPOCH + Duration::from_secs(secs);
    record_new_unit(target, 100, t(10)).unwrap();
    record_new_unit(target, 100, t(11)).unwrap();
    record_new_unit(target, 200, t(20)).unwrap();
    record_new_unit(target, 300, t(30)).unwrap();
    record_new_unit(target, 300, t(31)).unwrap();
    assert_eq!(starts(target), [t(10), t(20), t(30)]);
  }

  #[test]
  fn trimming_keeps_the_newest_builds() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path();
    for pid in 0..200u32 {
      record_new_unit(target, pid, UNIX_EPOCH + Duration::from_secs(u64::from(pid))).unwrap();
    }
    trim(target, 8).unwrap();
    let left = starts(target);
    assert_eq!(left.len(), 64);
    assert_eq!(left.last(), Some(&(UNIX_EPOCH + Duration::from_secs(199))));
    trim(target, 8).unwrap();
    assert_eq!(starts(target).len(), 64, "under twice the limit nothing goes");
  }

  #[test]
  fn a_workspaces_lock_is_recorded_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let target = root.join("ws/target");
    fs::create_dir_all(root.join("ws/members/a")).unwrap();
    fs::write(root.join("ws/Cargo.lock"), "version = 4\n").unwrap();
    record_lock(&target, &root.join("ws/members/a")).unwrap();
    record_lock(&target, &root.join("ws")).unwrap();
    record_lock(&target, &root.join("elsewhere")).unwrap();
    assert_eq!(locks(&target), [root.join("ws/Cargo.lock")]);
  }

  #[test]
  fn a_lock_lists_its_registry_crates_by_directory_name() {
    let lock = r#"
version = 4

[[package]]
name = "app"
version = "0.1.0"
dependencies = ["serde"]

[[package]]
name = "serde"
version = "1.0.219"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "pre-release"
version = "2.0.0-beta.1"
source = "sparse+https://index.example.com/"

[[package]]
name = "from-git"
version = "0.3.0"
source = "git+https://example.com/repo#abc"
"#;
    assert_eq!(registry_crates(lock).unwrap(), ["serde-1.0.219", "pre-release-2.0.0-beta.1"]);
    assert!(registry_crates("[[package]\n").is_err());
  }
}
