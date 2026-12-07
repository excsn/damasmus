//! The units of a Cargo target dir and what each depends on, read from the records Cargo
//! keeps in `.fingerprint/`.
//!
//! Every unit has a directory `<package>-<hash>` there. The same hash names its files in
//! `deps/` and its directory in `build/`. A unit's `<kind>-<target>` file holds its
//! fingerprint as 16 hex digits and `<kind>-<target>.json` lists the fingerprint of each
//! dependency as it was when the unit was last compiled. Cargo removes the first before it
//! compiles a unit and writes both when the compile succeeds.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// One unit's records.
#[derive(Debug)]
pub struct Unit {
  /// `<profile>/.fingerprint/<package>-<hash>`.
  pub dir: PathBuf,
  /// The newest modification time among the unit's records: when Cargo last ran its compile.
  pub compiled: SystemTime,
  /// The fingerprints of its dependencies, as its records hold them.
  deps: Vec<String>,
}

impl Unit {
  /// The 16 hex digits that name the unit's files in `deps/` and its directory in `build/`.
  pub fn hash(&self) -> Option<&str> {
    unit_hash(self.dir.file_name()?.to_str()?)
  }
}

/// The units of the profile dirs of one target dir. A dependency can sit in another profile
/// dir: with `--target`, proc-macros and build scripts are built for the host.
#[derive(Debug, Default)]
pub struct Units {
  units: Vec<Unit>,
  by_fingerprint: HashMap<String, usize>,
}

/// The unit hash in a name Cargo gave a unit's directory or one of its files:
/// `libserde-0123456789abcdef.rlib`, `serde-0123456789abcdef` and
/// `app-0123456789abcdef.1abc.0xyz.rcgu.o` all give `0123456789abcdef`.
pub fn unit_hash(name: &str) -> Option<&str> {
  let stem = name.split('.').next()?;
  let (_, hash) = stem.rsplit_once('-')?;
  (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(hash)
}

fn invalid(path: &Path, what: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, format!("{}: {what}", path.display()))
}

/// The dependency fingerprints in a `.json` record: the fourth item of each entry of `deps`,
/// written as Cargo writes a fingerprint to its own file, the bytes of the number in
/// little-endian order as hex.
fn dependencies(path: &Path) -> io::Result<Vec<String>> {
  let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?).map_err(|e| invalid(path, &e.to_string()))?;
  let deps = record.get("deps").and_then(|d| d.as_array()).ok_or_else(|| invalid(path, "no deps list"))?;
  deps
    .iter()
    .map(|dep| {
      let fingerprint = dep.get(3).and_then(|f| f.as_u64()).ok_or_else(|| invalid(path, "a dependency without a fingerprint"))?;
      Ok(fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect())
    })
    .collect()
}

impl Units {
  /// Reads the records under each profile dir's `.fingerprint/`. A record that does not read
  /// as Cargo writes it is an error, since a graph with a part missing would call units
  /// unused that are not.
  pub fn read(profile_dirs: &[PathBuf]) -> io::Result<Self> {
    let mut all = Units::default();
    for profile in profile_dirs {
      let Ok(unit_dirs) = std::fs::read_dir(profile.join(".fingerprint")) else { continue };
      for unit_dir in unit_dirs {
        let unit_dir = unit_dir?;
        if !unit_dir.file_type()?.is_dir() {
          continue;
        }
        let mut unit = Unit {
          dir: unit_dir.path(),
          compiled: SystemTime::UNIX_EPOCH,
          deps: Vec::new(),
        };
        let mut fingerprints = Vec::new();
        for record in std::fs::read_dir(unit_dir.path())? {
          let record = record?;
          let path = record.path();
          unit.compiled = unit.compiled.max(record.metadata()?.modified()?);
          let name = record.file_name();
          let name = name.to_string_lossy();
          if name.ends_with(".json") {
            unit.deps.extend(dependencies(&path)?);
          } else if path.with_added_extension("json").is_file() {
            let fingerprint = std::fs::read_to_string(&path)?;
            let fingerprint = fingerprint.trim();
            if fingerprint.len() != 16 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
              return Err(invalid(&path, "not a fingerprint"));
            }
            fingerprints.push(fingerprint.to_string());
          }
        }
        for fingerprint in fingerprints {
          all.by_fingerprint.insert(fingerprint, all.units.len());
        }
        all.units.push(unit);
      }
    }
    Ok(all)
  }

  pub fn all(&self) -> &[Unit] {
    &self.units
  }

  /// The units compiled at or after `since` and every unit those depend on, by index into
  /// [`Units::all`]. `None` when one of them names a dependency no unit has the fingerprint
  /// of, which a build that stopped halfway leaves: what such a unit needs is then not known.
  pub fn needed_since(&self, since: SystemTime) -> Option<HashSet<usize>> {
    let mut needed = HashSet::new();
    let mut pending: Vec<usize> = (0..self.units.len()).filter(|&i| self.units[i].compiled >= since).collect();
    while let Some(index) = pending.pop() {
      if !needed.insert(index) {
        continue;
      }
      for dep in &self.units[index].deps {
        pending.push(*self.by_fingerprint.get(dep)?);
      }
    }
    Some(needed)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::time::Duration;

  /// Writes a unit's records as Cargo does. `fingerprint` 0 leaves out the fingerprint file,
  /// as Cargo does while the unit compiles.
  fn write_unit(profile: &Path, dir: &str, fingerprint: u64, deps: &[u64], age: Duration) {
    let unit = profile.join(".fingerprint").join(dir);
    std::fs::create_dir_all(&unit).unwrap();
    let deps: Vec<String> = deps.iter().map(|d| format!("[1,\"dep\",false,{d}]")).collect();
    let json = unit.join("lib-x.json");
    std::fs::write(&json, format!("{{\"rustc\":1,\"deps\":[{}],\"local\":[]}}", deps.join(","))).unwrap();
    let mut files = vec![json];
    if fingerprint != 0 {
      let hex: String = fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
      std::fs::write(unit.join("lib-x"), hex).unwrap();
      files.push(unit.join("lib-x"));
    }
    let when = SystemTime::now() - age;
    for file in files {
      let file = std::fs::File::options().write(true).open(file).unwrap();
      file.set_modified(when).unwrap();
    }
  }

  fn dirs(units: &Units, needed: &HashSet<usize>) -> Vec<String> {
    let mut names: Vec<String> = needed
      .iter()
      .map(|&i| units.all()[i].dir.file_name().unwrap().to_string_lossy().into_owned())
      .collect();
    names.sort();
    names
  }

  const DAY: Duration = Duration::from_secs(24 * 3600);

  #[test]
  fn a_unit_hash_is_read_from_every_name_cargo_gives_a_unit() {
    assert_eq!(unit_hash("libserde-0123456789abcdef.rlib"), Some("0123456789abcdef"));
    assert_eq!(unit_hash("serde-0123456789abcdef"), Some("0123456789abcdef"));
    assert_eq!(unit_hash("app-0123456789abcdef.1abc.0xyz.rcgu.o"), Some("0123456789abcdef"));
    assert_eq!(unit_hash("build_script_build-0123456789abcdef.d"), Some("0123456789abcdef"));
    assert_eq!(unit_hash("libserde.rlib"), None);
    assert_eq!(unit_hash("serde-0123456789ABCDEF"), None);
    assert_eq!(unit_hash("serde-0123"), None);
  }

  #[test]
  fn a_unit_compiled_long_ago_is_needed_when_a_recent_compile_depends_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("debug");
    let cross = dir.path().join("aarch64-apple-darwin/debug");
    write_unit(&cross, "leaf-aaaaaaaaaaaaaaaa", 10, &[20, 30], Duration::ZERO);
    write_unit(&cross, "mid-bbbbbbbbbbbbbbbb", 20, &[40], 30 * DAY);
    write_unit(&host, "macros-cccccccccccccccc", 30, &[], 30 * DAY);
    write_unit(&cross, "base-dddddddddddddddd", 40, &[], 30 * DAY);
    write_unit(&cross, "old_mid-eeeeeeeeeeeeeeee", 50, &[60], 30 * DAY);
    write_unit(&cross, "old_base-ffffffffffffffff", 60, &[], 30 * DAY);

    let units = Units::read(&[host, cross]).unwrap();
    assert_eq!(units.all().len(), 6);
    let needed = units.needed_since(SystemTime::now() - 14 * DAY).unwrap();
    assert_eq!(dirs(&units, &needed), ["base-dddddddddddddddd", "leaf-aaaaaaaaaaaaaaaa", "macros-cccccccccccccccc", "mid-bbbbbbbbbbbbbbbb"]);
    assert_eq!(units.all().iter().find(|u| u.dir.ends_with("mid-bbbbbbbbbbbbbbbb")).unwrap().hash(), Some("bbbbbbbbbbbbbbbb"));
  }

  #[test]
  fn what_is_needed_is_not_known_when_a_dependency_has_no_unit() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_unit(&profile, "leaf-aaaaaaaaaaaaaaaa", 10, &[20], Duration::ZERO);
    write_unit(&profile, "mid-bbbbbbbbbbbbbbbb", 0, &[], Duration::ZERO);
    write_unit(&profile, "old-eeeeeeeeeeeeeeee", 50, &[99], 30 * DAY);

    let units = Units::read(&[profile]).unwrap();
    assert_eq!(units.needed_since(SystemTime::now() - 14 * DAY), None, "mid is compiling: its fingerprint is gone");
    assert!(units.needed_since(SystemTime::now() + DAY).is_some_and(|needed| needed.is_empty()), "an old unit's stale record is not asked about");
  }

  #[test]
  fn a_record_that_does_not_read_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_unit(&profile, "leaf-aaaaaaaaaaaaaaaa", 10, &[], Duration::ZERO);
    std::fs::write(profile.join(".fingerprint/leaf-aaaaaaaaaaaaaaaa/lib-x.json"), "{\"deps\":[[1,\"dep\",false]]}").unwrap();
    assert!(Units::read(std::slice::from_ref(&profile)).is_err());
    std::fs::write(profile.join(".fingerprint/leaf-aaaaaaaaaaaaaaaa/lib-x.json"), "{\"deps\":[]}").unwrap();
    std::fs::write(profile.join(".fingerprint/leaf-aaaaaaaaaaaaaaaa/lib-x"), "not hex at all!!").unwrap();
    assert!(Units::read(&[profile]).is_err());
  }
}
