//! The target dirs builds have run in. The wrapper records each one in the state dir, so the
//! server can prune them without being told where projects are.
//!
//! One file per target dir in `<state>/targets/`, named by a hash of the path and holding it.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

const DIR: &str = "targets";
const TAG: &str = "CACHEDIR.TAG";

/// The target dir an `--out-dir` sits in: the nearest directory above it that holds Cargo's
/// tag. Cargo's deepest out-dir is `<target>/<triple>/<profile>/build/<unit>`, four levels in.
pub fn of_out_dir(out_dir: &Path) -> Option<PathBuf> {
  let target = out_dir.ancestors().skip(1).take(4).find(|dir| dir.join(TAG).is_file())?;
  std::path::absolute(target).ok()
}

/// Records that a build ran in `target`. A target dir already recorded costs one failed
/// file create.
pub fn record(state_dir: &Path, target: &Path) {
  let dir = state_dir.join(DIR);
  let path = dir.join(blake3::hash(target.as_os_str().as_bytes()).to_hex().as_str());
  let create = || File::options().write(true).create_new(true).open(&path);
  let created = create().or_else(|e| match e.kind() {
    io::ErrorKind::NotFound => std::fs::create_dir_all(&dir).and_then(|()| create()),
    _ => Err(e),
  });
  if let Ok(mut record) = created {
    let _ = record.write_all(target.as_os_str().as_bytes());
  }
}

/// Every record as its own path, the target dir it holds and whether that is still one.
fn records(state_dir: &Path) -> Vec<(PathBuf, PathBuf, bool)> {
  let mut found = Vec::new();
  for record in std::fs::read_dir(state_dir.join(DIR)).into_iter().flatten().flatten() {
    let Ok(path) = std::fs::read(record.path()) else { continue };
    // A record is empty for the moment between its create and its write.
    if path.is_empty() {
      continue;
    }
    let target = PathBuf::from(OsString::from_vec(path));
    let still_there = target.join(TAG).is_file();
    found.push((record.path(), target, still_there));
  }
  found
}

/// The recorded target dirs that are still there, sorted. Changes nothing.
pub fn listed(state_dir: &Path) -> Vec<PathBuf> {
  let mut found: Vec<PathBuf> = records(state_dir).into_iter().filter(|r| r.2).map(|r| r.1).collect();
  found.sort();
  found
}

/// [`listed`], after removing every record whose path is gone or no longer holds Cargo's
/// tag: the directory was deleted or moved. A build in its new place records it again.
pub fn known(state_dir: &Path) -> Vec<PathBuf> {
  for (record, _, _) in records(state_dir).into_iter().filter(|r| !r.2) {
    let _ = std::fs::remove_file(record);
  }
  listed(state_dir)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn target(root: &Path, name: &str) -> PathBuf {
    let target = root.join(name);
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join(TAG), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
    target
  }

  #[test]
  fn the_target_dir_is_found_from_every_out_dir_cargo_uses() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let target = target(&root, "p/target");
    for out_dir in ["debug/deps", "debug/examples", "debug/build/pkg-0123456789abcdef", "aarch64-apple-darwin/release/deps", "aarch64-apple-darwin/release/build/pkg-0123456789abcdef"] {
      assert_eq!(of_out_dir(&target.join(out_dir)), Some(target.clone()), "{out_dir}");
    }
    assert_eq!(of_out_dir(&root.join("elsewhere/out")), None);
  }

  #[test]
  fn a_target_dir_is_recorded_once_and_known_while_it_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("state");
    let (a, b) = (target(&root, "a/target"), target(&root, "b/target"));
    for built in [&b, &a, &b, &b] {
      record(&state, built);
    }
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 2);
    assert_eq!(known(&state), vec![a.clone(), b.clone()]);

    std::fs::rename(root.join("a"), root.join("moved")).unwrap();
    std::fs::remove_file(b.join(TAG)).unwrap();
    assert_eq!(listed(&state), Vec::<PathBuf>::new());
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 2, "listing drops no record");
    assert_eq!(known(&state), Vec::<PathBuf>::new(), "one moved, the other is no longer a target dir");
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 0, "their records are dropped");

    record(&state, &root.join("moved/target"));
    assert_eq!(known(&state), vec![root.join("moved/target")]);
  }

  #[test]
  fn nothing_is_known_before_anything_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(known(dir.path()), Vec::<PathBuf>::new());
  }
}
