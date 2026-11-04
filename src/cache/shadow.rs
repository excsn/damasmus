//! A mirror of a Cargo `deps/` dir that rustc reads in its place, made of hard links.
//!
//! Cargo judges freshness by the mtimes of the files in `deps/`, so a hit restores private
//! clones there. On macOS Gatekeeper scans a dylib on its first load, serially and once per
//! inode. The shadow dir links a restored proc-macro dylib to the store's copy, which is
//! scanned once ever. Every other file links to the one in `deps/`. Builds that never
//! restored a dylib have no shadow dir and rustc reads `deps/` as usual.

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
  if result.is_err() {
    let _ = fs::remove_file(&temp);
  }
  result
}

fn recorded(records: &Path, name: &OsStr) -> Option<u64> {
  fs::read_to_string(records.join(name)).ok()?.trim().parse().ok()
}

/// Makes `shadow` hold every file in `deps`: a store link while the `deps/` file is the one it
/// was restored for, else a link to the `deps/` file itself.
fn sync(deps: &Path, shadow: &Path) -> io::Result<()> {
  let records = records_for(shadow);
  let mut present = HashSet::new();
  for entry in fs::read_dir(deps)? {
    let entry = entry?;
    if !entry.file_type()?.is_file() {
      continue;
    }
    let name = entry.file_name();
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

/// Removes the shadow entries whose `deps/` file is gone. `present` is the listing [`sync`]
/// took, which a concurrent sync may already have outdated, so a name missing from it is
/// checked again before its link goes.
fn prune(deps: &Path, shadow: &Path, present: &HashSet<OsString>) -> io::Result<()> {
  let records = records_for(shadow);
  for entry in fs::read_dir(shadow)? {
    let name = entry?.file_name();
    if present.contains(&name) || name.as_encoded_bytes().starts_with(b".") || deps.join(&name).exists() {
      continue;
    }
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
        Some(format!("{name}={}", shadow.join(path.file_name()?).display()))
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
