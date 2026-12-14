//! The units of a Cargo target dir and what each depends on, read from the records Cargo
//! keeps in `.fingerprint/`.
//!
//! Every unit has a directory `<package>-<hash>` there. The same hash names its files in
//! `deps/` and its directory in `build/`. A unit's `<kind>-<target>` file holds its
//! fingerprint as 16 hex digits and `<kind>-<target>.json` lists the fingerprint of each
//! dependency as it was when the unit was last compiled. Cargo removes the first before it
//! compiles a unit and writes both when the compile succeeds. A compile that fails leaves the
//! first empty, which counts as no fingerprint.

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
  /// Cargo's hash of the version of the rustc that compiled it. `None` when no record says.
  pub rustc: Option<u64>,
  /// Each dependency as its records hold it.
  deps: Vec<Dep>,
  /// The unit's records by name, `<kind>-<target>` each: `lib-serde`, `test-lib-serde`,
  /// `build-script-build-script-build`.
  records: Vec<String>,
}

/// A dependency in a unit's records.
#[derive(Debug)]
struct Dep {
  /// What the dependency's own fingerprint was when the unit was compiled.
  fingerprint: String,
  /// The name the unit uses it under, which a rename in the manifest makes differ from the
  /// dependency's own.
  name: String,
  /// Cargo's number for the dependency's package: one per name, version and source.
  package_id: u64,
}

impl Unit {
  /// The 16 hex digits that name the unit's files in `deps/` and its directory in `build/`.
  pub fn hash(&self) -> Option<&str> {
    unit_hash(self.dir.file_name()?.to_str()?)
  }

  /// The package the unit belongs to: its directory's name without the hash.
  pub fn package(&self) -> Option<&str> {
    Some(self.dir.file_name()?.to_str()?.rsplit_once('-')?.0)
  }
}

/// The units of the profile dirs of one target dir. A dependency can sit in another profile
/// dir: with `--target`, proc-macros and build scripts are built for the host.
#[derive(Debug, Default)]
pub struct Units {
  units: Vec<Unit>,
  by_fingerprint: HashMap<String, usize>,
  /// The packages each package id was seen to stand for, learnt from every dependency whose
  /// fingerprint still has a unit.
  packages: HashMap<u64, HashSet<String>>,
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

/// The toolchain hash and the dependencies in a `.json` record, one per entry of `deps`. An
/// entry holds the package id, the name, whether it is public and the fingerprint. The
/// fingerprint is kept as Cargo writes one to its own file: the bytes of the number in
/// little-endian order as hex.
fn read_record(path: &Path) -> io::Result<(Option<u64>, Vec<Dep>)> {
  let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?).map_err(|e| invalid(path, &e.to_string()))?;
  let rustc = record.get("rustc").and_then(|r| r.as_u64());
  let deps = record.get("deps").and_then(|d| d.as_array()).ok_or_else(|| invalid(path, "no deps list"))?;
  let deps = deps
    .iter()
    .map(|dep| {
      let fingerprint = dep.get(3).and_then(|f| f.as_u64()).ok_or_else(|| invalid(path, "a dependency without a fingerprint"))?;
      let name = dep.get(1).and_then(|n| n.as_str()).ok_or_else(|| invalid(path, "a dependency without a name"))?;
      let package_id = dep.get(0).and_then(|p| p.as_u64()).ok_or_else(|| invalid(path, "a dependency without a package id"))?;
      Ok(Dep {
        fingerprint: fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect(),
        name: name.to_string(),
        package_id,
      })
    })
    .collect::<io::Result<Vec<Dep>>>()?;
  Ok((rustc, deps))
}

impl Units {
  /// Reads the records under each profile dir's `.fingerprint/`. A record that does not read
  /// as Cargo writes it is an error, since a graph with a part missing would call units
  /// unused that are not. A unit directory holding no record is not a unit.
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
          rustc: None,
          deps: Vec::new(),
          records: Vec::new(),
        };
        let mut fingerprints = Vec::new();
        for record in std::fs::read_dir(unit_dir.path())? {
          let record = record?;
          let path = record.path();
          unit.compiled = unit.compiled.max(record.metadata()?.modified()?);
          let name = record.file_name();
          let name = name.to_string_lossy();
          if let Some(record) = name.strip_suffix(".json") {
            let (rustc, deps) = read_record(&path)?;
            unit.rustc = unit.rustc.or(rustc);
            unit.deps.extend(deps);
            unit.records.push(record.to_string());
          } else if path.with_added_extension("json").is_file() {
            let fingerprint = std::fs::read_to_string(&path)?;
            let fingerprint = fingerprint.trim();
            if fingerprint.is_empty() {
              continue;
            }
            if fingerprint.len() != 16 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
              return Err(invalid(&path, "not a fingerprint"));
            }
            fingerprints.push(fingerprint.to_string());
          }
        }
        // Cargo makes the directory before it compiles the unit and writes its records
        // when the compile succeeds. One without records says nothing to go by.
        if unit.records.is_empty() {
          continue;
        }
        for fingerprint in fingerprints {
          all.by_fingerprint.insert(fingerprint, all.units.len());
        }
        all.units.push(unit);
      }
    }
    for unit in &all.units {
      for dep in &unit.deps {
        let package = all.by_fingerprint.get(&dep.fingerprint).and_then(|&found| all.units[found].package());
        if let Some(package) = package {
          all.packages.entry(dep.package_id).or_default().insert(package.to_string());
        }
      }
    }
    Ok(all)
  }

  pub fn all(&self) -> &[Unit] {
    &self.units
  }

  /// The units compiled at or after `since` and every unit those depend on, by index into
  /// [`Units::all`].
  ///
  /// `None` when one of them names a dependency that [`Units::resolve`] finds no unit for,
  /// since what that unit needs is then not known.
  pub fn needed_since(&self, since: SystemTime) -> Option<HashSet<usize>> {
    let mut needed = HashSet::new();
    let mut pending: Vec<usize> = (0..self.units.len()).filter(|&i| self.units[i].compiled >= since).collect();
    while let Some(index) = pending.pop() {
      if !needed.insert(index) {
        continue;
      }
      for dep in &self.units[index].deps {
        let found = self.resolve(dep);
        if found.is_empty() {
          return None;
        }
        pending.extend(found);
      }
    }
    Some(needed)
  }

  /// The units among `kept` that no unit in `kept` depends on.
  pub fn unused_among(&self, kept: &HashSet<usize>) -> HashSet<usize> {
    let used: HashSet<usize> = kept.iter().flat_map(|&index| &self.units[index].deps).flat_map(|dep| self.resolve(dep)).collect();
    kept.difference(&used).copied().collect()
  }

  /// The units a dependency stands for. Normally that is the one unit with its fingerprint.
  ///
  /// A build that stopped halfway leaves records naming a fingerprint no unit has any more:
  /// the dependency was compiled again and the unit that uses it was not. Such a dependency
  /// stands for every unit with a record for a target of its name. It also stands for
  /// every unit of its package, which is known when any other record names the same
  /// package id with a fingerprint that still has a unit. Empty when neither finds one.
  fn resolve(&self, dep: &Dep) -> Vec<usize> {
    if let Some(&found) = self.by_fingerprint.get(&dep.fingerprint) {
      return vec![found];
    }
    let mut found = self.named(&dep.name);
    if let Some(packages) = self.packages.get(&dep.package_id) {
      let of_package = |index: &usize| self.units[*index].package().is_some_and(|package| packages.contains(package));
      found.extend((0..self.units.len()).filter(of_package));
    }
    found
  }

  /// The units with a record for a target called `name`. A record is `<kind>-<target>` and
  /// Cargo writes a build script's target as `build-script-build` where a dependency names
  /// it `build_script_build`.
  fn named(&self, name: &str) -> Vec<usize> {
    let endings = [format!("-{name}"), format!("-{}", name.replace('_', "-"))];
    (0..self.units.len())
      .filter(|&i| self.units[i].records.iter().any(|record| endings.iter().any(|ending| record.ends_with(ending))))
      .collect()
  }

  /// The units built by a toolchain no unit compiled at or after `since` was built by, when
  /// another toolchain compiled a unit after the last of them. A unit whose records name no
  /// toolchain is never among them.
  pub fn old_toolchain(&self, since: SystemTime) -> HashSet<usize> {
    let mut newest: HashMap<u64, SystemTime> = HashMap::new();
    for unit in &self.units {
      if let Some(rustc) = unit.rustc {
        let at = newest.entry(rustc).or_insert(unit.compiled);
        *at = (*at).max(unit.compiled);
      }
    }
    let Some(&latest) = newest.values().max() else { return HashSet::new() };
    (0..self.units.len())
      .filter(|&i| self.units[i].rustc.and_then(|rustc| newest.get(&rustc)).is_some_and(|&last| last < since && last < latest))
      .collect()
  }

  /// `seeds` and every unit that depends on one of them, directly or through others. Only a
  /// dependency named by a fingerprint its unit still has counts.
  pub fn with_dependents(&self, seeds: &HashSet<usize>) -> HashSet<usize> {
    let mut dependents: HashMap<usize, Vec<usize>> = HashMap::new();
    for (index, unit) in self.units.iter().enumerate() {
      for dep in &unit.deps {
        if let Some(&found) = self.by_fingerprint.get(&dep.fingerprint) {
          dependents.entry(found).or_default().push(index);
        }
      }
    }
    let mut all = HashSet::new();
    let mut pending: Vec<usize> = seeds.iter().copied().collect();
    while let Some(index) = pending.pop() {
      if all.insert(index) {
        pending.extend(dependents.get(&index).into_iter().flatten());
      }
    }
    all
  }

  /// The units a later compile replaced, by index into [`Units::all`]: another unit in the
  /// same profile dir has the same package and records and was compiled after it. That is
  /// what a change of version, features or flags leaves behind.
  pub fn replaced(&self) -> HashSet<usize> {
    let mut newest: HashMap<(Option<&Path>, &str, Vec<&str>), usize> = HashMap::new();
    let mut replaced = HashSet::new();
    for (index, unit) in self.units.iter().enumerate() {
      let name = unit.dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
      let package = name.rsplit_once('-').map_or(name, |(package, _)| package);
      let mut records: Vec<&str> = unit.records.iter().map(String::as_str).collect();
      records.sort();
      let profile = unit.dir.parent().and_then(Path::parent);
      match newest.entry((profile, package, records)) {
        std::collections::hash_map::Entry::Vacant(first) => {
          first.insert(index);
        }
        std::collections::hash_map::Entry::Occupied(mut other) => {
          let later = (unit.compiled, &unit.dir) > (self.units[*other.get()].compiled, &self.units[*other.get()].dir);
          replaced.insert(if later { other.insert(index) } else { index });
        }
      }
    }
    replaced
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
    let deps: Vec<String> = deps.iter().map(|d| format!("[{d},\"dep\",false,{d}]")).collect();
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

  /// Writes a unit's records with the names Cargo gives them: `<kind>-<target>` for the
  /// unit and the target's name on each dependency.
  fn write_named(profile: &Path, dir: &str, record: &str, fingerprint: u64, deps: &[(&str, u64)], age: Duration) {
    let package_id = |name: &str| name.bytes().fold(7u64, |id, b| id.wrapping_mul(31).wrapping_add(u64::from(b)));
    let with_ids: Vec<(u64, &str, u64)> = deps.iter().map(|(name, d)| (package_id(name), *name, *d)).collect();
    write_with_ids(profile, dir, record, fingerprint, &with_ids, age);
  }

  /// [`write_named`] with the package id Cargo puts first in each dependency.
  fn write_with_ids(profile: &Path, dir: &str, record: &str, fingerprint: u64, deps: &[(u64, &str, u64)], age: Duration) {
    let unit = profile.join(".fingerprint").join(dir);
    std::fs::create_dir_all(&unit).unwrap();
    let deps: Vec<String> = deps.iter().map(|(id, name, d)| format!("[{id},\"{name}\",false,{d}]")).collect();
    let mut files = vec![unit.join(format!("{record}.json"))];
    std::fs::write(&files[0], format!("{{\"rustc\":1,\"deps\":[{}],\"local\":[]}}", deps.join(","))).unwrap();
    if fingerprint != 0 {
      let hex: String = fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect();
      std::fs::write(unit.join(record), hex).unwrap();
      files.push(unit.join(record));
    }
    let when = SystemTime::now() - age;
    for file in files {
      std::fs::File::options().write(true).open(file).unwrap().set_modified(when).unwrap();
    }
  }

  #[test]
  fn a_dependency_whose_fingerprint_is_gone_is_found_by_its_name() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_named(&profile, "leaf-aaaaaaaaaaaaaaaa", "lib-leaf", 0, &[("mid", 20), ("build_script_build", 70)], Duration::ZERO);
    write_named(&profile, "mid-bbbbbbbbbbbbbbbb", "lib-mid", 21, &[("base_lib", 40)], Duration::ZERO);
    write_named(&profile, "mid-eeeeeeeeeeeeeeee", "lib-mid", 50, &[("base_lib", 41)], 30 * DAY);
    write_named(&profile, "base-dddddddddddddddd", "lib-base_lib", 42, &[], 30 * DAY);
    write_named(&profile, "leaf-1111111111111111", "build-script-build-script-build", 71, &[], 30 * DAY);
    write_named(&profile, "leaf-2222222222222222", "run-build-script-build-script-build", 72, &[], 30 * DAY);
    write_named(&profile, "other-ffffffffffffffff", "lib-other", 60, &[], 30 * DAY);

    let units = Units::read(&[profile]).unwrap();
    let needed = units.needed_since(SystemTime::now() - 14 * DAY).expect("every dependency has a unit of its name");
    assert_eq!(
      dirs(&units, &needed),
      ["base-dddddddddddddddd", "leaf-1111111111111111", "leaf-2222222222222222", "leaf-aaaaaaaaaaaaaaaa", "mid-bbbbbbbbbbbbbbbb", "mid-eeeeeeeeeeeeeeee"]
    );
  }

  #[test]
  fn a_dependency_used_under_another_name_is_found_by_its_package() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_with_ids(&profile, "leaf-aaaaaaaaaaaaaaaa", "lib-leaf", 0, &[(77, "short", 20)], Duration::ZERO);
    write_with_ids(&profile, "leaf-eeeeeeeeeeeeeeee", "lib-leaf", 11, &[(77, "short", 50)], 40 * DAY);
    write_with_ids(&profile, "long_name-bbbbbbbbbbbbbbbb", "lib-long_name", 21, &[], Duration::ZERO);
    write_with_ids(&profile, "long_name-cccccccccccccccc", "lib-long_name", 50, &[], 40 * DAY);
    write_with_ids(&profile, "other-ffffffffffffffff", "lib-other", 60, &[], 40 * DAY);

    let units = Units::read(&[profile]).unwrap();
    let needed = units.needed_since(SystemTime::now() - 14 * DAY).expect("an older record shows which package the name stands for");
    assert_eq!(dirs(&units, &needed), ["leaf-aaaaaaaaaaaaaaaa", "long_name-bbbbbbbbbbbbbbbb", "long_name-cccccccccccccccc"]);
  }

  #[test]
  fn a_unit_nothing_kept_depends_on_is_unused() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_named(&profile, "app-aaaaaaaaaaaaaaaa", "bin-app", 10, &[("mid", 20)], Duration::ZERO);
    write_named(&profile, "app-eeeeeeeeeeeeeeee", "bin-app", 11, &[("mid", 20), ("extra", 30)], 40 * DAY);
    write_named(&profile, "mid-bbbbbbbbbbbbbbbb", "lib-mid", 20, &[], 40 * DAY);
    write_named(&profile, "extra-cccccccccccccccc", "lib-extra", 30, &[("extra_dep", 40)], 40 * DAY);
    write_named(&profile, "extra_dep-dddddddddddddddd", "lib-extra_dep", 40, &[], 40 * DAY);

    let units = Units::read(&[profile]).unwrap();
    let index = |dir: &str| units.all().iter().position(|u| u.dir.ends_with(dir)).unwrap();
    let all: HashSet<usize> = (0..units.all().len()).collect();
    assert_eq!(dirs(&units, &units.unused_among(&all)), ["app-aaaaaaaaaaaaaaaa", "app-eeeeeeeeeeeeeeee"]);

    let mut without_old_app = all.clone();
    without_old_app.remove(&index("app-eeeeeeeeeeeeeeee"));
    assert_eq!(dirs(&units, &units.unused_among(&without_old_app)), ["app-aaaaaaaaaaaaaaaa", "extra-cccccccccccccccc"]);
    assert_eq!(units.all()[index("extra-cccccccccccccccc")].package(), Some("extra"));
  }

  #[test]
  fn a_unit_is_replaced_only_by_a_later_compile_of_the_same_target_in_the_same_profile_dir() {
    let dir = tempfile::tempdir().unwrap();
    let host = dir.path().join("debug");
    let cross = dir.path().join("aarch64-apple-darwin/debug");
    write_named(&host, "mid-bbbbbbbbbbbbbbbb", "lib-mid", 20, &[], 10 * DAY);
    write_named(&host, "mid-eeeeeeeeeeeeeeee", "lib-mid", 50, &[], 40 * DAY);
    write_named(&host, "mid-cccccccccccccccc", "test-lib-mid", 51, &[], 40 * DAY);
    write_named(&host, "solo-9999999999999999", "lib-solo", 60, &[], 40 * DAY);
    write_named(&host, "macros-1111111111111111", "lib-macros", 70, &[], 40 * DAY);
    write_named(&cross, "macros-2222222222222222", "lib-macros", 71, &[], 10 * DAY);

    let units = Units::read(&[host, cross]).unwrap();
    assert_eq!(dirs(&units, &units.replaced()), ["mid-eeeeeeeeeeeeeeee"]);
  }

  fn write_built_by(profile: &Path, dir: &str, record: &str, rustc: u64, fingerprint: u64, deps: &[u64], age: Duration) {
    let unit = profile.join(".fingerprint").join(dir);
    std::fs::create_dir_all(&unit).unwrap();
    let deps: Vec<String> = deps.iter().map(|d| format!("[{d},\"dep\",false,{d}]")).collect();
    let files = [unit.join(format!("{record}.json")), unit.join(record)];
    std::fs::write(&files[0], format!("{{\"rustc\":{rustc},\"deps\":[{}],\"local\":[]}}", deps.join(","))).unwrap();
    std::fs::write(&files[1], fingerprint.to_le_bytes().iter().map(|b| format!("{b:02x}")).collect::<String>()).unwrap();
    let when = SystemTime::now() - age;
    for file in files {
      std::fs::File::options().write(true).open(file).unwrap().set_modified(when).unwrap();
    }
  }

  #[test]
  fn a_toolchain_is_old_when_another_compiled_after_it_and_it_compiled_nothing_recent() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_built_by(&profile, "a-aaaaaaaaaaaaaaaa", "lib-a", 1, 10, &[], 30 * DAY);
    write_built_by(&profile, "b-bbbbbbbbbbbbbbbb", "lib-b", 1, 20, &[], 20 * DAY);
    write_built_by(&profile, "a-cccccccccccccccc", "lib-a", 2, 30, &[], 3 * DAY);
    write_built_by(&profile, "a-dddddddddddddddd", "lib-a", 3, 40, &[], 2 * DAY);
    write_built_by(&profile, "a-eeeeeeeeeeeeeeee", "lib-a", 4, 50, &[], Duration::ZERO);

    let units = Units::read(&[profile]).unwrap();
    assert_eq!(dirs(&units, &units.old_toolchain(SystemTime::now() - 14 * DAY)), ["a-aaaaaaaaaaaaaaaa", "b-bbbbbbbbbbbbbbbb"]);
    assert_eq!(dirs(&units, &units.old_toolchain(SystemTime::now() - DAY)), ["a-aaaaaaaaaaaaaaaa", "a-cccccccccccccccc", "a-dddddddddddddddd", "b-bbbbbbbbbbbbbbbb"]);
    assert_eq!(dirs(&units, &units.old_toolchain(SystemTime::now() + DAY)), ["a-aaaaaaaaaaaaaaaa", "a-cccccccccccccccc", "a-dddddddddddddddd", "b-bbbbbbbbbbbbbbbb"], "the newest toolchain is never old");
  }

  #[test]
  fn what_depends_on_a_unit_is_found_through_every_level() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("debug");
    write_unit(&profile, "base-aaaaaaaaaaaaaaaa", 10, &[], Duration::ZERO);
    write_unit(&profile, "mid-bbbbbbbbbbbbbbbb", 20, &[10], Duration::ZERO);
    write_unit(&profile, "top-cccccccccccccccc", 30, &[20], Duration::ZERO);
    write_unit(&profile, "other-dddddddddddddddd", 40, &[], Duration::ZERO);

    let units = Units::read(&[profile]).unwrap();
    let base = units.all().iter().position(|u| u.dir.ends_with("base-aaaaaaaaaaaaaaaa")).unwrap();
    assert_eq!(dirs(&units, &units.with_dependents(&HashSet::from([base]))), ["base-aaaaaaaaaaaaaaaa", "mid-bbbbbbbbbbbbbbbb", "top-cccccccccccccccc"]);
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
