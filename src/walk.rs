use crate::measure::{Category, FileEntry, ScanError};

use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

/// The first line of a `CACHEDIR.TAG`, from the Cache Directory Tagging Specification.
const CACHEDIR_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
/// Cargo's comment on the next line. Other tools (uv, for one) write the same signature.
const CARGO_MARK: &[u8] = b"created by cargo";

/// The directories Cargo creates inside a profile dir such as `target/debug`.
const LAYOUT: [&str; 4] = ["deps", "build", ".fingerprint", "incremental"];

/// The directories directly inside `dir`. None when it cannot be listed.
pub fn subdirs(dir: &Path) -> impl Iterator<Item = PathBuf> {
  fs::read_dir(dir)
    .into_iter()
    .flatten()
    .flatten()
    .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
    .map(|entry| entry.path())
}

fn is_profile_dir(dir: &Path) -> bool {
  LAYOUT.iter().any(|name| dir.join(name).is_dir())
}

/// Whether `dir` holds a profile dir, directly (`debug/`) or under a target triple
/// (`aarch64-apple-darwin/release/`).
pub fn holds_profile_dir(dir: &Path) -> bool {
  subdirs(dir).any(|child| is_profile_dir(&child) || subdirs(&child).any(|inner| is_profile_dir(&inner)))
}

/// The profile dirs of a target dir, sorted: `debug`, `release` and the same under each
/// target triple.
pub fn profile_dirs(target: &Path) -> Vec<PathBuf> {
  let mut found = Vec::new();
  for child in subdirs(target) {
    if is_profile_dir(&child) {
      found.push(child);
    } else {
      found.extend(subdirs(&child).filter(|inner| is_profile_dir(inner)));
    }
  }
  found.sort();
  found
}

/// Whether `dir` holds a `CACHEDIR.TAG` whose comment says Cargo wrote it. Cargo 1.98 no
/// longer writes `.rustc_info.json` into a target dir, so the tag is the marker that holds.
fn is_cargo_tagged(dir: &Path) -> bool {
  let mut head = Vec::with_capacity(256);
  match fs::File::open(dir.join("CACHEDIR.TAG")) {
    Ok(file) => {
      if file.take(256).read_to_end(&mut head).is_err() {
        return false;
      }
    }
    Err(_) => return false,
  }
  head.starts_with(CACHEDIR_SIGNATURE) && head.windows(CARGO_MARK.len()).any(|w| w == CARGO_MARK)
}

/// Every Cargo target dir under `root`, `root` itself included. A target dir is told one of
/// two ways:
///
/// - It carries Cargo's tag and holds a profile dir. The tag alone does not say so, since
///   Cargo writes the same one into its home's `registry` and `git`.
/// - It holds a profile dir with Cargo's `.fingerprint`. Cargo tags only a target dir it
///   creates, so one whose directory was there first has no tag.
///
/// Does not follow symlinks, skips `.git` and does not look inside a directory Cargo tagged
/// or inside a profile dir.
pub fn find_target_dirs(root: &Path) -> (Vec<PathBuf>, Vec<ScanError>) {
  let mut found = Vec::new();
  let mut by_layout: Vec<PathBuf> = Vec::new();
  let mut errors = Vec::new();
  let mut stack = vec![root.to_path_buf()];

  while let Some(dir) = stack.pop() {
    if is_cargo_tagged(&dir) {
      if holds_profile_dir(&dir) {
        found.push(dir);
      }
      continue;
    }
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(e) => {
        errors.push(ScanError::new(&dir, e));
        continue;
      }
    };
    let mut inside = Vec::new();
    let mut is_profile_dir = false;
    for entry in entries.flatten() {
      if !entry.file_type().is_ok_and(|t| t.is_dir()) {
        continue;
      }
      let name = entry.file_name();
      is_profile_dir |= name == ".fingerprint";
      if name != ".git" {
        inside.push(entry.path());
      }
    }
    if !is_profile_dir {
      stack.extend(inside);
    } else if let Some(target) = dir.parent().filter(|target| target.starts_with(root)) {
      by_layout.push(target.to_path_buf());
    }
  }

  // A profile dir under a target triple names the triple's directory, which Cargo also
  // tags. Both sit inside the target dir a host profile dir names.
  found.extend(by_layout);
  (outermost(found), errors)
}

/// The paths that sit inside none of the others, sorted.
pub fn outermost(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
  // Paths order by component, so everything inside a directory follows it directly.
  paths.sort();
  let mut kept: Vec<PathBuf> = Vec::new();
  for path in paths {
    if !kept.last().is_some_and(|outer| path.starts_with(outer)) {
      kept.push(path);
    }
  }
  kept
}

/// Every regular file under a target dir, with the category its path puts it in.
pub fn list_files(target: &Path) -> (Vec<FileEntry>, Vec<ScanError>) {
  let mut files = Vec::new();
  let mut errors = Vec::new();
  let mut stack = vec![target.to_path_buf()];

  while let Some(dir) = stack.pop() {
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      Err(e) => {
        errors.push(ScanError::new(&dir, e));
        continue;
      }
    };
    for entry in entries.flatten() {
      let path = entry.path();
      let Ok(file_type) = entry.file_type() else { continue };
      if file_type.is_dir() {
        stack.push(path);
      } else if file_type.is_file() {
        match entry.metadata() {
          Ok(meta) => files.push(FileEntry {
            category: category(path.strip_prefix(target).unwrap_or(&path)),
            path,
            len: meta.len(),
            dev: meta.dev(),
            ino: meta.ino(),
            nlink: meta.nlink(),
            mode: meta.mode(),
            mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
            atime_ns: meta.atime() * 1_000_000_000 + meta.atime_nsec(),
            links: Vec::new(),
          }),
          Err(e) => errors.push(ScanError::new(&path, e)),
        }
      }
    }
  }
  (files, errors)
}

/// The category of a path relative to its target dir, from the first Cargo layout
/// directory in it: `<profile>/deps`, `<triple>/<profile>/build` and so on. The cache's
/// shadow dir under `<profile>/.damasmus` mirrors `deps/` with links and is not Cargo output.
pub fn category(relative: &Path) -> Category {
  for component in relative.components() {
    if let Component::Normal(name) = component {
      match name.to_str() {
        Some(".damasmus") => return Category::Other,
        Some("deps") => return Category::Deps,
        Some("build") => return Category::Build,
        Some("incremental") => return Category::Incremental,
        Some(".fingerprint") => return Category::Fingerprint,
        _ => {}
      }
    }
  }
  Category::Other
}

/// The crate a `deps/` or `build/` path belongs to: `libserde-0123456789abcdef.rlib` and
/// `build/serde-0123456789abcdef/output` both give `serde`.
pub fn crate_name(relative: &Path) -> Option<String> {
  let mut components = relative.components().filter_map(|c| match c {
    Component::Normal(name) => name.to_str(),
    _ => None,
  });
  let name = loop {
    match components.next()? {
      "deps" => break components.next()?,
      "build" => break components.next()?,
      _ => {}
    }
  };
  let stem = name.split('.').next()?;
  let (crate_part, hash) = stem.rsplit_once('-')?;
  if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
    return None;
  }
  Some(crate_part.strip_prefix("lib").unwrap_or(crate_part).to_string())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn category_comes_from_the_first_layout_directory() {
    assert_eq!(category(Path::new("debug/deps/libfoo-0123456789abcdef.rlib")), Category::Deps);
    assert_eq!(
      category(Path::new("aarch64-apple-darwin/release/build/foo-0123456789abcdef/out/x")),
      Category::Build
    );
    assert_eq!(category(Path::new("debug/incremental/foo-1/s-2/x.o")), Category::Incremental);
    assert_eq!(category(Path::new("debug/.fingerprint/foo-1/lib-foo")), Category::Fingerprint);
    assert_eq!(category(Path::new("debug/libfoo.rlib")), Category::Other);
    assert_eq!(category(Path::new("CACHEDIR.TAG")), Category::Other);
  }

  #[test]
  fn the_cache_shadow_dir_is_not_shareable() {
    assert_eq!(category(Path::new("debug/.damasmus/deps/libfoo-0123456789abcdef.rlib")), Category::Other);
    assert_eq!(category(Path::new("debug/.damasmus/restored/libfoo-0123456789abcdef.dylib")), Category::Other);
  }

  #[test]
  fn crate_name_strips_lib_hash_and_extension() {
    assert_eq!(crate_name(Path::new("debug/deps/libserde-0123456789abcdef.rlib")).as_deref(), Some("serde"));
    assert_eq!(crate_name(Path::new("debug/deps/serde_json-0123456789abcdef.d")).as_deref(), Some("serde_json"));
    assert_eq!(
      crate_name(Path::new("release/build/proc-macro2-0123456789abcdef/output")).as_deref(),
      Some("proc-macro2")
    );
    assert_eq!(crate_name(Path::new("debug/deps/libfoo.rlib")), None);
    assert_eq!(crate_name(Path::new("debug/libfoo-0123456789abcdef.rlib")), None);
  }
}
