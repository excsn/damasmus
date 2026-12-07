//! A mirror of a Cargo `deps/` dir that rustc reads in its place, made of hard links.
//!
//! Cargo judges freshness by the mtimes of the files in `deps/`, so a hit restores private
//! clones there. On macOS Gatekeeper scans a dylib on its first load, serially and once per
//! inode. The shadow dir links a restored proc-macro dylib to the store's copy, which is
//! scanned once ever. Every other library links to the one in `deps/`. What rustc never
//! loads from there, such as object files and executables, is not linked: a link would keep
//! a replaced file on disk. Builds that never restored a dylib have no shadow dir and rustc
//! reads `deps/` as usual.

use super::args;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The shadow dir of a Cargo deps dir: `target/debug/.damasmus/deps` for `target/debug/deps`.
/// Cargo puts binaries in `target/debug` by name and no Cargo target name starts with a dot.
pub fn dir_for(deps: &Path) -> Option<PathBuf> {
  Some(super::store::build_root(deps)?.join(".damasmus").join("deps"))
}

/// Where the shadow dir records, per file name, the `deps/` inode a store link stands for.
fn records_for(shadow: &Path) -> PathBuf {
  shadow.with_file_name("restored")
}

/// Links the store's copy of a file a hit restored into `deps` into the shadow dir and
/// records which `deps/` file it stands for.
pub fn link_restored(deps: &Path, name: &str, stored: &Path) -> io::Result<()> {
  let Some(shadow) = dir_for(deps) else { return Ok(()) };
  let records = records_for(&shadow);
  fs::create_dir_all(&shadow)?;
  fs::create_dir_all(&records)?;
  let ino = fs::metadata(deps.join(name))?.ino();
  fs::write(temp_for(&records.join(name)), ino.to_string())?;
  fs::rename(temp_for(&records.join(name)), records.join(name))?;
  replace_link(stored, &shadow.join(name))
}

/// `name` with a leading dot and this process's id, so rustc's search, which only takes names
/// starting with `lib`, never picks it up.
fn temp_for(path: &Path) -> PathBuf {
  let mut name = OsString::from(".");
  name.push(path.file_name().unwrap_or_default());
  name.push(format!(".{}", std::process::id()));
  path.with_file_name(name)
}

fn replace_link(src: &Path, dst: &Path) -> io::Result<()> {
  let temp = temp_for(dst);
  let _ = fs::remove_file(&temp);
  fs::hard_link(src, &temp)?;
  let result = fs::rename(&temp, dst);
  // A rename onto another link to the same file succeeds and moves nothing, which two
  // syncs linking one file at once run into. The temp link goes either way.
  let _ = fs::remove_file(&temp);
  result
}

/// Whether rustc can load a `deps/` file through `-L dependency` or `--extern`: a library, as
/// an rlib, its metadata or a dylib. Its search takes only names starting with `lib`.
fn loadable(name: &OsStr) -> bool {
  let name = name.to_string_lossy();
  name.starts_with("lib") && [".rlib", ".rmeta", ".dylib", ".so"].iter().any(|kind| name.ends_with(kind))
}

/// The process whose [`temp_for`] name this is, if it is one.
fn temp_owner(name: &OsStr) -> Option<i32> {
  name.to_string_lossy().strip_prefix('.')?.rsplit_once('.')?.1.parse().ok()
}

fn running(process: i32) -> bool {
  // SAFETY: signal 0 delivers nothing and only reports whether the process exists.
  let found = unsafe { libc::kill(process, 0) } == 0;
  found || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The names in `shadow` that stand for nothing rustc can load from `deps`: a link whose
/// `deps/` file is gone or is not a library. So is a temp link whose process is gone.
/// `present` holds names known to be in `deps`, which saves looking again.
fn leftovers(deps: &Path, shadow: &Path, present: &HashSet<OsString>) -> io::Result<Vec<OsString>> {
  let mut found = Vec::new();
  for entry in fs::read_dir(shadow)? {
    let name = entry?.file_name();
    let leftover = match temp_owner(&name) {
      Some(process) => !running(process),
      None if name.as_encoded_bytes().starts_with(b".") => false,
      None => !loadable(&name) || !(present.contains(&name) || deps.join(&name).exists()),
    };
    if leftover {
      found.push(name);
    }
  }
  Ok(found)
}

/// What a `deps` dir's shadow dir holds for no use, as paths: each leftover link with the
/// record beside it. Empty when `deps` has no shadow dir.
pub fn leftover_paths(deps: &Path) -> Vec<PathBuf> {
  let Some(shadow) = dir_for(deps).filter(|shadow| shadow.is_dir()) else { return Vec::new() };
  let records = records_for(&shadow);
  let mut paths = Vec::new();
  for name in leftovers(deps, &shadow, &HashSet::new()).unwrap_or_default() {
    paths.push(shadow.join(&name));
    paths.extend(Some(records.join(&name)).filter(|record| record.exists()));
  }
  paths
}

/// The shadow dir's link to the `deps` file `name` and its record, whichever exist.
pub fn paths_for(deps: &Path, name: &OsStr) -> Vec<PathBuf> {
  let Some(shadow) = dir_for(deps) else { return Vec::new() };
  [shadow.join(name), records_for(&shadow).join(name)]
    .into_iter()
    .filter(|path| fs::symlink_metadata(path).is_ok())
    .collect()
}

fn recorded(records: &Path, name: &OsStr) -> Option<u64> {
  fs::read_to_string(records.join(name)).ok()?.trim().parse().ok()
}

/// Makes `shadow` hold every library in `deps` that rustc can load: a store link while the
/// `deps/` file is the one it was restored for, else a link to the `deps/` file itself.
fn sync(deps: &Path, shadow: &Path) -> io::Result<()> {
  let records = records_for(shadow);
  let mut present = HashSet::new();
  for entry in fs::read_dir(deps)? {
    let entry = entry?;
    let name = entry.file_name();
    if !entry.file_type()?.is_file() || !loadable(&name) {
      continue;
    }
    let Ok(meta) = entry.metadata() else { continue };
    present.insert(name.clone());
    let target = shadow.join(&name);
    let current = fs::metadata(&target).ok().map(|m| m.ino());
    if current == Some(meta.ino()) || (current.is_some() && recorded(&records, &name) == Some(meta.ino())) {
      continue;
    }
    let _ = fs::remove_file(records.join(&name));
    match replace_link(&entry.path(), &target) {
      Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
      _ => {}
    }
  }
  prune(deps, shadow, &present)
}

/// Removes the shadow entries that stand for nothing rustc can load from `deps`. `present` is
/// the listing [`sync`] took, which a concurrent sync may already have outdated, so a name
/// missing from it is checked again before its link goes.
fn prune(deps: &Path, shadow: &Path, present: &HashSet<OsString>) -> io::Result<()> {
  let records = records_for(shadow);
  for name in leftovers(deps, shadow, present)? {
    let _ = fs::remove_file(shadow.join(&name));
    let _ = fs::remove_file(records.join(&name));
  }
  Ok(())
}

/// `args` with every `-L dependency=<deps>` that has a shadow dir and every `--extern` path
/// inside such a `deps`, pointing at the synced shadow dir instead. With `-Z
/// binary-dep-depinfo` the paths would reach Cargo's dep-info, so nothing changes.
pub fn route(raw: &[OsString]) -> Vec<OsString> {
  if raw.iter().any(|a| a.to_string_lossy().contains("binary-dep-depinfo")) {
    return raw.to_vec();
  }
  let split = args::split(raw);
  let mut routed: Vec<(PathBuf, PathBuf)> = Vec::new();
  for arg in &split {
    if arg.flag.as_deref() != Some("-L") {
      continue;
    }
    let Some(deps) = arg.value.to_string_lossy().strip_prefix("dependency=").map(PathBuf::from) else { continue };
    let Some(shadow) = dir_for(&deps) else { continue };
    if shadow.is_dir() && !routed.iter().any(|(d, _)| *d == deps) && sync(&deps, &shadow).is_ok() {
      routed.push((deps, shadow));
    }
  }
  if routed.is_empty() {
    return raw.to_vec();
  }
  let mut out = Vec::with_capacity(raw.len());
  let mut i = 0;
  for arg in split {
    let value = arg.value.to_string_lossy();
    let new = match arg.flag.as_deref() {
      Some("-L") => value
        .strip_prefix("dependency=")
        .and_then(|d| routed.iter().find(|(deps, _)| deps == Path::new(d)))
        .map(|(_, shadow)| format!("dependency={}", shadow.display())),
      Some("--extern") => value.split_once('=').and_then(|(name, path)| {
        let path = Path::new(path);
        let (_, shadow) = routed.iter().find(|(deps, _)| path.parent() == Some(deps.as_path()))?;
        let file = path.file_name().filter(|file| loadable(file))?;
        Some(format!("{name}={}", shadow.join(file).display()))
      }),
      _ => None,
    };
    match (new, arg.flag) {
      (Some(new), Some(flag)) if arg.width == 2 => {
        out.push(OsString::from(flag));
        out.push(OsString::from(new));
      }
      (Some(new), Some(flag)) if flag.len() == 2 => out.push(OsString::from(format!("{flag}{new}"))),
      (Some(new), Some(flag)) => out.push(OsString::from(format!("{flag}={new}"))),
      _ => out.extend_from_slice(&raw[i..i + arg.width]),
    }
    i += arg.width;
  }
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn deps_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let deps = dir.path().canonicalize().unwrap().join("target/debug/deps");
    fs::create_dir_all(&deps).unwrap();
    (dir, deps)
  }

  fn ino(path: &Path) -> u64 {
    fs::metadata(path).unwrap().ino()
  }

  fn os(s: &str) -> Vec<OsString> {
    s.split_whitespace().map(OsString::from).collect()
  }

  fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
  }

  #[test]
  fn linking_a_file_the_shadow_dir_already_links_leaves_no_temp_link() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    fs::write(deps.join("libx-1.rlib"), "x").unwrap();
    fs::hard_link(deps.join("libx-1.rlib"), shadow.join("libx-1.rlib")).unwrap();

    replace_link(&deps.join("libx-1.rlib"), &shadow.join("libx-1.rlib")).unwrap();
    assert_eq!(names(&shadow), ["libx-1.rlib"]);
  }

  #[test]
  fn only_the_libraries_rustc_can_load_are_linked() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    let dylib = format!("libm-3.{}", std::env::consts::DLL_EXTENSION);
    for name in ["libx-1.rlib", "liby-2.rmeta", dylib.as_str(), "x-1.d", "x-1.1cgu.0ses.rcgu.o", "app-4"] {
      fs::write(deps.join(name), name).unwrap();
    }
    for linked_by_an_older_damasmus in ["x-1.d", "x-1.1cgu.0ses.rcgu.o", "app-4"] {
      fs::hard_link(deps.join(linked_by_an_older_damasmus), shadow.join(linked_by_an_older_damasmus)).unwrap();
    }

    route(&os(&format!("-L dependency={}", deps.display())));
    let mut loadable = vec![dylib, "libx-1.rlib".to_string(), "liby-2.rmeta".to_string()];
    loadable.sort();
    assert_eq!(names(&shadow), loadable);
  }

  #[test]
  fn a_temp_link_left_by_a_process_that_is_gone_is_removed() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    fs::write(deps.join("libx-1.rlib"), "x").unwrap();
    let left_behind = shadow.join(".libx-1.rlib.999999999");
    let in_flight = shadow.join(format!(".libx-1.rlib.{}", std::os::unix::process::parent_id()));
    fs::hard_link(deps.join("libx-1.rlib"), &left_behind).unwrap();
    fs::hard_link(deps.join("libx-1.rlib"), &in_flight).unwrap();

    route(&os(&format!("-L dependency={}", deps.display())));
    assert!(!left_behind.exists());
    assert!(in_flight.exists(), "a process that is still running may be about to rename it");
    assert!(shadow.join("libx-1.rlib").exists());
  }

  #[test]
  fn arguments_are_unchanged_without_a_shadow_dir() {
    let (_dir, deps) = deps_dir();
    fs::write(deps.join("libx-1.rlib"), "x").unwrap();
    let args = os(&format!("-L dependency={0} --extern x={0}/libx-1.rlib", deps.display()));
    assert_eq!(route(&args), args);
    assert!(!dir_for(&deps).unwrap().exists());
  }

  #[test]
  fn rustc_reads_every_deps_file_through_the_shadow_dir() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    fs::write(deps.join("libx-1.rlib"), "x").unwrap();
    fs::write(deps.join("liby-2.rmeta"), "y").unwrap();
    let args = os(&format!("-L dependency={0} --extern x={0}/libx-1.rlib -Ldependency={0} --extern=y={0}/liby-2.rmeta", deps.display()));
    assert_eq!(
      route(&args),
      os(&format!("-L dependency={0} --extern x={0}/libx-1.rlib -Ldependency={0} --extern=y={0}/liby-2.rmeta", shadow.display()))
    );
    assert_eq!(ino(&shadow.join("libx-1.rlib")), ino(&deps.join("libx-1.rlib")));
    assert_eq!(ino(&shadow.join("liby-2.rmeta")), ino(&deps.join("liby-2.rmeta")));
  }

  #[test]
  fn a_store_link_lasts_until_its_deps_file_is_replaced() {
    let (dir, deps) = deps_dir();
    let stored = dir.path().join("stored.dylib");
    fs::write(&stored, "m").unwrap();
    fs::copy(&stored, deps.join("libm-1.dylib")).unwrap();
    link_restored(&deps, "libm-1.dylib", &stored).unwrap();
    let shadow = dir_for(&deps).unwrap();
    let args = os(&format!("-L dependency={0} --extern m={0}/libm-1.dylib", deps.display()));

    route(&args);
    assert_eq!(ino(&shadow.join("libm-1.dylib")), ino(&stored), "the restored file stays the store's copy");

    let rebuilt = deps.join(".rebuilt");
    fs::write(&rebuilt, "m2").unwrap();
    fs::rename(&rebuilt, deps.join("libm-1.dylib")).unwrap();
    route(&args);
    assert_eq!(ino(&shadow.join("libm-1.dylib")), ino(&deps.join("libm-1.dylib")), "a rebuilt file replaces the store link");
    assert_eq!(fs::read(shadow.join("libm-1.dylib")).unwrap(), b"m2");
  }

  #[test]
  fn an_entry_whose_deps_file_appeared_after_the_listing_is_kept() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    fs::write(deps.join("libx-1.rmeta"), "x").unwrap();
    fs::hard_link(deps.join("libx-1.rmeta"), shadow.join("libx-1.rmeta")).unwrap();
    prune(&deps, &shadow, &HashSet::new()).unwrap();
    assert!(shadow.join("libx-1.rmeta").exists(), "a listing taken before the file existed must not remove its link");
  }

  #[test]
  fn a_file_removed_from_deps_leaves_the_shadow_dir() {
    let (_dir, deps) = deps_dir();
    let shadow = dir_for(&deps).unwrap();
    fs::create_dir_all(&shadow).unwrap();
    fs::write(deps.join("libx-1.rlib"), "x").unwrap();
    let args = os(&format!("-L dependency={}", deps.display()));
    route(&args);
    assert!(shadow.join("libx-1.rlib").exists());
    fs::remove_file(deps.join("libx-1.rlib")).unwrap();
    route(&args);
    assert!(!shadow.join("libx-1.rlib").exists());
  }
}
