//! The target dirs builds have run in. The wrapper records each one in the state dir, so the
//! server can prune them without being told where projects are.
//!
//! One file per target dir in `<state>/targets/`, named by a hash of the path and holding it.

use crate::walk;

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

/// The profile dir one of Cargo's out-dirs sits in: `deps/` and `examples/` are directly
/// inside it and a build script's out-dir is `build/<unit>`.
fn profile_of(out_dir: &Path) -> Option<&Path> {
  let parent = out_dir.parent()?;
  match out_dir.file_name()?.to_str()? {
    "deps" | "examples" => Some(parent),
    _ if parent.file_name()? == "build" => parent.parent(),
    _ => None,
  }
}

/// The target dir an `--out-dir` sits in, for a compile whose `--target` is `triple`.
///
/// It is read from Cargo's layout. The out-dir sits in a profile dir. The profile dir sits
/// in the target dir or, when the compile names a target, in the directory named after it
/// inside the target dir. The tag does not settle it: Cargo tags the triple's directory too
/// and tags neither when the target dir was there before it. The result counts when it
/// carries the tag or the profile dir holds Cargo's `.fingerprint`. An out-dir of another
/// shape falls back to [`of_out_dir`].
pub fn target_dir(out_dir: &Path, triple: Option<&str>) -> Option<PathBuf> {
  let Some(profile) = profile_of(out_dir) else { return of_out_dir(out_dir) };
  let above = profile.parent()?;
  let triple_dir = triple.and_then(|triple| Path::new(triple).file_stem());
  let target = if triple_dir.is_some() && above.file_name() == triple_dir { above.parent()? } else { above };
  if target.join(TAG).is_file() || profile.join(".fingerprint").is_dir() {
    std::path::absolute(target).ok()
  } else {
    None
  }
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
    let still_there = target.join(TAG).is_file() || walk::holds_profile_dir(&target);
    found.push((record.path(), target, still_there));
  }
  found
}

/// The recorded target dirs that are still there, sorted. One recorded inside another is
/// part of it and is left out. Changes nothing.
pub fn listed(state_dir: &Path) -> Vec<PathBuf> {
  walk::outermost(records(state_dir).into_iter().filter(|r| r.2).map(|r| r.1).collect())
}

/// [`listed`], after removing every other record. Its path holds neither Cargo's tag nor a
/// profile dir, so the directory was deleted or moved and a build in its new place records
/// it again. Or it sits inside a recorded target dir, as a triple's directory does.
pub fn known(state_dir: &Path) -> Vec<PathBuf> {
  let listed = listed(state_dir);
  for (record, target, _) in records(state_dir) {
    if !listed.contains(&target) {
      let _ = std::fs::remove_file(record);
    }
  }
  listed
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

  /// A target dir as Cargo lays one out when the directory was there before it: no tag.
  fn untagged_target(root: &Path, name: &str, profiles: &[&str]) -> PathBuf {
    let target = root.join(name);
    for profile in profiles {
      std::fs::create_dir_all(target.join(profile).join(".fingerprint")).unwrap();
      std::fs::create_dir_all(target.join(profile).join("deps")).unwrap();
    }
    target
  }

  #[test]
  fn a_target_dir_without_the_tag_is_found_from_cargos_layout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let target = untagged_target(&root, "p/target", &["debug", "aarch64-apple-darwin/release"]);
    assert_eq!(target_dir(&target.join("debug/deps"), None), Some(target.clone()));
    assert_eq!(target_dir(&target.join("debug/examples"), None), Some(target.clone()));
    assert_eq!(target_dir(&target.join("debug/build/pkg-0123456789abcdef"), None), Some(target.clone()));
    let triple = Some("aarch64-apple-darwin");
    assert_eq!(target_dir(&target.join("aarch64-apple-darwin/release/deps"), triple), Some(target.clone()));
    assert_eq!(target_dir(&target.join("aarch64-apple-darwin/release/build/pkg-0123456789abcdef"), triple), Some(target.clone()));

    let named_like_a_triple = untagged_target(&root, "builds/aarch64-apple-darwin", &["debug"]);
    assert_eq!(target_dir(&named_like_a_triple.join("debug/deps"), None), Some(named_like_a_triple), "a host build passes no --target");

    std::fs::create_dir_all(root.join("other/out/deps")).unwrap();
    assert_eq!(target_dir(&root.join("other/out/deps"), None), None, "no profile dir of Cargo's");
    assert_eq!(target_dir(&root.join("other/out"), None), None);
  }

  #[test]
  fn the_target_dir_is_the_one_above_a_triples_directory_cargo_tagged() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let triple = Some("aarch64-apple-darwin");
    for made_by_cargo in [true, false] {
      let name = if made_by_cargo { "tagged/target" } else { "untagged/target" };
      let target = untagged_target(&root, name, &["debug", "aarch64-apple-darwin/debug"]);
      std::fs::write(target.join("aarch64-apple-darwin").join(TAG), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
      if made_by_cargo {
        std::fs::write(target.join(TAG), "Signature: 8a477f597d28d172789f06886806bc55\n").unwrap();
      }
      assert_eq!(target_dir(&target.join("aarch64-apple-darwin/debug/deps"), triple), Some(target.clone()), "{name}");
      assert_eq!(target_dir(&target.join("aarch64-apple-darwin/debug/build/pkg-0123456789abcdef"), triple), Some(target.clone()), "{name}");
      assert_eq!(target_dir(&target.join("debug/deps"), None), Some(target), "{name}");
    }
  }

  #[test]
  fn a_record_of_a_directory_inside_a_recorded_target_dir_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("state");
    let outer = target(&root, "p/target");
    let triple = target(&root, "p/target/aarch64-apple-darwin");
    record(&state, &triple);
    record(&state, &outer);
    assert_eq!(listed(&state), vec![outer.clone()]);
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 2, "listing drops no record");
    assert_eq!(known(&state), vec![outer]);
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 1);
  }

  #[test]
  fn an_untagged_target_dir_is_known_while_it_holds_a_profile_dir() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let state = root.join("state");
    let target = untagged_target(&root, "p/target", &["debug"]);
    record(&state, &target);
    assert_eq!(listed(&state), vec![target.clone()]);
    assert_eq!(known(&state), vec![target.clone()]);

    std::fs::remove_dir_all(target.join("debug")).unwrap();
    assert_eq!(known(&state), Vec::<PathBuf>::new());
    assert_eq!(std::fs::read_dir(state.join(DIR)).unwrap().count(), 0);
  }

  #[test]
  fn nothing_is_known_before_anything_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(known(dir.path()), Vec::<PathBuf>::new());
  }
}
