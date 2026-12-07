use crate::cache::shadow;
use crate::debugmap;
use crate::measure::{Category, ScanError, scan};
use crate::units::{Units, unit_hash};
use crate::walk;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct PruneOptions {
  pub roots: Vec<PathBuf>,
  pub threads: usize,
  /// An incremental unit whose newest file is older than this is removed. So is a unit no
  /// compile within this long needed.
  pub older_than: Duration,
  pub dry_run: bool,
}

/// What one [`prune`] removed. A dry run counts what it would remove.
#[derive(Debug, Default)]
pub struct PruneReport {
  /// `incremental/<crate>-<hash>` directories removed.
  pub removed_units: usize,
  pub removed_bytes: u64,
  pub kept_units: usize,
  /// Units no compile within `older_than` needed that a later compile replaced or that
  /// nothing depends on any more, each with its records in `.fingerprint/`, its files in
  /// `deps/` and `examples/` and its directory in `build/`.
  pub removed_artifact_units: usize,
  pub removed_artifact_bytes: u64,
  /// Object files beside the build's outputs that no debug map names.
  pub removed_objects: usize,
  pub removed_object_bytes: u64,
  /// Links and records in the cache's shadow dir, `<profile>/.damasmus`, that stood for
  /// nothing rustc can load from `deps/`.
  pub removed_shadow_links: usize,
  pub removed_shadow_bytes: u64,
  /// Target dirs left alone because a build held Cargo's lock on them.
  pub busy_targets: usize,
  /// Target dirs whose units were left alone because their last build stopped halfway and
  /// left a dependency that no unit can be found for, so what its units need is not known.
  pub unsettled_targets: usize,
  pub errors: Vec<ScanError>,
}

/// The `incremental/<unit>` directory a file belongs to, given its target dir.
fn unit_dir(target: &Path, file: &Path) -> Option<PathBuf> {
  let relative = file.strip_prefix(target).ok()?;
  let mut unit = target.to_path_buf();
  let mut components = relative.components();
  for component in components.by_ref() {
    unit.push(component);
    if component == Component::Normal("incremental".as_ref()) {
      unit.push(components.next()?);
      return Some(unit);
    }
  }
  None
}

/// The locks Cargo holds on a profile dir for as long as it builds there.
const CARGO_LOCKS: [&str; 3] = [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"];

/// Takes Cargo's locks on every profile dir without waiting, so no build starts or runs
/// while the target dir is pruned. `None` when a build holds one.
fn cargo_locks(profiles: &[PathBuf]) -> Option<Vec<File>> {
  let mut held = Vec::new();
  for profile in profiles {
    for name in CARGO_LOCKS {
      let Ok(lock) = File::open(profile.join(name)) else { continue };
      if !crate::flock::try_exclusive(&lock) {
        return None;
      }
      held.push(lock);
    }
  }
  Some(held)
}

/// What removing names frees. A file's bytes go with the last of its links. A path counts
/// once however often it is named.
#[derive(Default)]
struct Freed {
  links_left: HashMap<(u64, u64), u64>,
  seen: HashSet<PathBuf>,
}

impl Freed {
  /// The bytes removing one name of this file frees: its length when the name is the last.
  fn name(&mut self, meta: &Metadata) -> u64 {
    let left = self.links_left.entry((meta.dev(), meta.ino())).or_insert_with(|| meta.nlink());
    *left = left.saturating_sub(1);
    if *left == 0 { meta.len() } else { 0 }
  }

  fn tree(&mut self, dir: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
      let entry = entry?;
      bytes += if entry.file_type()?.is_dir() {
        self.tree(&entry.path())?
      } else {
        self.name(&entry.metadata()?)
      };
    }
    Ok(bytes)
  }
}

/// Removes a file or a directory with everything in it and returns the bytes that freed. A
/// dry run only counts.
fn remove(path: &Path, dry_run: bool, freed: &mut Freed) -> io::Result<u64> {
  if !freed.seen.insert(path.to_path_buf()) {
    return Ok(0);
  }
  let meta = fs::symlink_metadata(path)?;
  let bytes = if meta.is_dir() { freed.tree(path)? } else { freed.name(&meta) };
  if !dry_run {
    if meta.is_dir() { fs::remove_dir_all(path)? } else { fs::remove_file(path)? }
  }
  Ok(bytes)
}

/// The unit hashes to remove from each profile dir.
type Stale = BTreeMap<PathBuf, BTreeSet<String>>;

/// The units compiled from Cargo home's registry or a git checkout there, going by the
/// dep-info rustc wrote for each. A unit with none, as the run of a build script has none,
/// counts when another unit of its package in the same profile dir does. Such a crate is
/// only ever built because something depends on it.
fn units_from_cargo_home(units: &Units) -> HashSet<usize> {
  let home = crate::install::cargo_home();
  let home = home.canonicalize().unwrap_or(home);
  let caches = [home.join("registry"), home.join("git")];
  let from_home = |dep_info: &Path| {
    let text = fs::read_to_string(dep_info).unwrap_or_default();
    let sources = crate::cache::key::parse_dep_info(&text).files;
    sources.iter().any(|source| caches.iter().any(|cache| source.starts_with(cache)))
  };

  let profile_of = |unit: &crate::units::Unit| unit.dir.parent().and_then(Path::parent).map(Path::to_path_buf);
  let profiles: BTreeSet<PathBuf> = units.all().iter().filter_map(profile_of).collect();
  let mut dep_info: HashMap<(PathBuf, String), PathBuf> = HashMap::new();
  for profile in profiles {
    let mut dirs = vec![profile.join("deps")];
    dirs.extend(walk::subdirs(&profile.join("build")));
    for entry in dirs.iter().flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten()) {
      let name = entry.file_name().to_string_lossy().into_owned();
      if let (true, Some(hash)) = (name.ends_with(".d"), unit_hash(&name)) {
        dep_info.insert((profile.clone(), hash.to_string()), entry.path());
      }
    }
  }

  let mut packages: HashSet<(PathBuf, String)> = HashSet::new();
  let mut found = HashSet::new();
  for (index, unit) in units.all().iter().enumerate() {
    let (Some(profile), Some(hash), Some(package)) = (profile_of(unit), unit.hash(), unit.package()) else { continue };
    if dep_info.get(&(profile.clone(), hash.to_string())).is_some_and(|path| from_home(path)) {
      found.insert(index);
      packages.insert((profile, package.to_string()));
    }
  }
  for (index, unit) in units.all().iter().enumerate() {
    if let (Some(profile), Some(package)) = (profile_of(unit), unit.package())
      && packages.contains(&(profile, package.to_string()))
    {
      found.insert(index);
    }
  }
  found
}

/// Removes the units of a target dir that no compile since `since` needed and that nothing
/// would build again as they are:
///
/// - one a later compile replaced
/// - a crate from Cargo home that no unit left depends on, which is what removing a
///   dependency from a project leaves behind
///
/// A unit of the project's own that nothing replaced stays however old it is: Cargo would
/// only build it again. Returns what it judged stale.
fn prune_units(target: &Path, profiles: &[PathBuf], since: SystemTime, dry_run: bool, freed: &mut Freed, report: &mut PruneReport) -> Stale {
  let mut stale = Stale::new();
  let units = match Units::read(profiles) {
    Ok(units) => units,
    Err(e) => {
      report.errors.push(ScanError::new(target, e));
      return stale;
    }
  };
  let Some(needed) = units.needed_since(since) else {
    report.unsettled_targets += 1;
    return stale;
  };
  let replaced = units.replaced();
  let count = units.all().len();
  let mut going: HashSet<usize> = (0..count).filter(|index| replaced.contains(index) && !needed.contains(index)).collect();
  // What goes can leave a dependency with nothing that uses it. That one's own
  // dependencies are looked at in the next round.
  let mut from_cargo_home = None;
  loop {
    let kept: HashSet<usize> = (0..count).filter(|index| !going.contains(index)).collect();
    let unused: Vec<usize> = units.unused_among(&kept).into_iter().filter(|index| !needed.contains(index)).collect();
    if unused.is_empty() {
      break;
    }
    let dependencies = from_cargo_home.get_or_insert_with(|| units_from_cargo_home(&units));
    let orphaned: Vec<usize> = unused.into_iter().filter(|index| dependencies.contains(index)).collect();
    if orphaned.is_empty() {
      break;
    }
    going.extend(orphaned);
  }
  for index in going {
    let unit = &units.all()[index];
    if let (Some(hash), Some(profile)) = (unit.hash(), unit.dir.parent().and_then(Path::parent)) {
      stale.entry(profile.to_path_buf()).or_default().insert(hash.to_string());
    }
  }

  for (profile, hashes) in &stale {
    let deps = profile.join("deps");
    for dir in [".fingerprint", "build", "deps", "examples"] {
      for entry in fs::read_dir(profile.join(dir)).into_iter().flatten().flatten() {
        let name = entry.file_name();
        if !unit_hash(&name.to_string_lossy()).is_some_and(|hash| hashes.contains(hash)) {
          continue;
        }
        let mut paths = if dir == "deps" { shadow::paths_for(&deps, &name) } else { Vec::new() };
        paths.push(entry.path());
        for path in paths {
          match remove(&path, dry_run, freed) {
            Ok(bytes) => report.removed_artifact_bytes += bytes,
            Err(e) => report.errors.push(ScanError::new(&path, e)),
          }
        }
      }
    }
    report.removed_artifact_units += hashes.len();
  }
  stale
}

/// Removes what the cache's shadow dir of each profile dir holds for no use: links to files
/// that are gone from `deps/`, links to files rustc never loads from there and temp links.
fn prune_shadow(profiles: &[PathBuf], dry_run: bool, freed: &mut Freed, report: &mut PruneReport) {
  for path in profiles.iter().flat_map(|profile| shadow::leftover_paths(&profile.join("deps"))) {
    match remove(&path, dry_run, freed) {
      Ok(bytes) => {
        report.removed_shadow_links += 1;
        report.removed_shadow_bytes += bytes;
      }
      Err(e) => report.errors.push(ScanError::new(&path, e)),
    }
  }
}

/// Removes the Mach-O object files in each profile dir's `deps/`, `examples/` and build
/// script dirs that the debug map of no executable or dylib there names. macOS dev builds
/// keep debug info in object files, so rustc leaves every one it writes and a rebuild adds
/// more under new names. A library's objects are read from inside its rlib, never from these.
fn prune_objects(profiles: &[PathBuf], stale: &Stale, dry_run: bool, freed: &mut Freed, report: &mut PruneReport) {
  for profile in profiles {
    let mut dirs = vec![profile.join("deps"), profile.join("examples")];
    dirs.extend(walk::subdirs(&profile.join("build")));
    let mut named = BTreeSet::new();
    let mut objects = Vec::new();
    let mut unread = false;
    for entry in dirs.iter().flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten()) {
      if !entry.file_type().is_ok_and(|t| t.is_file()) {
        continue;
      }
      let name = entry.file_name();
      let name = name.to_string_lossy();
      if name.ends_with(".rcgu.o") {
        objects.push(entry);
      } else if !name.contains('.') || name.ends_with(".dylib") {
        match debugmap::object_names(&entry.path()) {
          Ok(names) => named.extend(names.into_iter().flatten()),
          Err(e) => {
            report.errors.push(ScanError::new(&entry.path(), e));
            unread = true;
          }
        }
      }
    }
    if unread {
      continue;
    }

    let already_stale = stale.get(profile);
    for object in objects {
      let name = object.file_name();
      let of_stale_unit = unit_hash(&name.to_string_lossy()).is_some_and(|hash| already_stale.is_some_and(|hashes| hashes.contains(hash)));
      if of_stale_unit || named.contains(&name) || !debugmap::is_macho(&object.path()) {
        continue;
      }
      match remove(&object.path(), dry_run, freed) {
        Ok(bytes) => {
          report.removed_objects += 1;
          report.removed_object_bytes += bytes;
        }
        Err(e) => report.errors.push(ScanError::new(&object.path(), e)),
      }
    }
  }
}

/// Runs the rules that judge a target dir's artifacts, for a target dir no build holds.
fn prune_artifacts(target: &Path, profiles: &[PathBuf], since: SystemTime, dry_run: bool, report: &mut PruneReport) {
  let mut freed = Freed::default();
  let stale = prune_units(target, profiles, since, dry_run, &mut freed, report);
  prune_shadow(profiles, dry_run, &mut freed, report);
  prune_objects(profiles, &stale, dry_run, &mut freed, report);
}

/// Removes what a target dir holds that no build of the last `older_than` used:
///
/// - the incremental compilation state of every crate not rebuilt in that time, which Cargo
///   recreates on the next build of that crate
/// - every unit no compile in that time needed that a later compile replaced or that
///   nothing depends on any more, going by Cargo's own records of what each unit depends on
/// - every object file no debug map names
/// - what the cache's shadow dir holds for no use
///
/// A target dir is left alone while a build holds Cargo's lock on it. A build that starts
/// while one is being pruned waits for the prune.
pub async fn prune(options: &PruneOptions) -> io::Result<PruneReport> {
  let mut report = PruneReport::default();
  let mut m = scan(&options.roots, options.threads).await?;
  report.errors.append(&mut m.errors);

  let now = SystemTime::now();
  let now_ns = now.duration_since(UNIX_EPOCH).map_or(i64::MAX, |d| d.as_nanos() as i64);
  let limit_ns = options.older_than.as_nanos() as i64;
  let since = now.checked_sub(options.older_than).unwrap_or(UNIX_EPOCH);

  for target in &m.targets {
    let mut units: BTreeMap<PathBuf, (i64, u64)> = BTreeMap::new();
    for file in target.files.iter().filter(|f| f.category == Category::Incremental) {
      if let Some(unit) = unit_dir(&target.path, &file.path) {
        let entry = units.entry(unit).or_insert((i64::MIN, 0));
        entry.0 = entry.0.max(file.mtime_ns);
        entry.1 += file.len;
      }
    }

    let profiles = walk::profile_dirs(&target.path);
    let Some(_locks) = cargo_locks(&profiles) else {
      report.busy_targets += 1;
      report.kept_units += units.len();
      continue;
    };

    for (unit, (newest_ns, bytes)) in units {
      if now_ns - newest_ns < limit_ns {
        report.kept_units += 1;
        continue;
      }
      if !options.dry_run {
        if let Err(e) = std::fs::remove_dir_all(&unit) {
          report.errors.push(ScanError::new(&unit, e));
          continue;
        }
      }
      report.removed_units += 1;
      report.removed_bytes += bytes;
    }
    prune_artifacts(&target.path, &profiles, since, options.dry_run, &mut report);
  }
  Ok(report)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn unit_dir_is_the_directory_under_incremental() {
    let target = Path::new("/p/target");
    assert_eq!(
      unit_dir(target, Path::new("/p/target/debug/incremental/foo-1ab/s-2/dep-graph.bin")),
      Some(PathBuf::from("/p/target/debug/incremental/foo-1ab"))
    );
    assert_eq!(unit_dir(target, Path::new("/p/target/debug/incremental")), None);
    assert_eq!(unit_dir(target, Path::new("/p/target/debug/deps/x.rlib")), None);
  }

  fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
  }

  /// An object file as rustc writes one for macOS: Mach-O, here with no debug map of its own.
  fn object() -> Vec<u8> {
    debugmap::fixture(&[])
  }

  fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
  }

  #[test]
  fn object_files_stay_only_where_a_debug_map_names_them() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("target/debug");
    let deps = profile.join("deps");
    write(
      &deps.join("app-aaaaaaaaaaaaaaaa"),
      &debugmap::fixture(&[
        "/elsewhere/target/debug/deps/app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o",
        "/elsewhere/target/debug/deps/libdep-bbbbbbbbbbbbbbbb.rlib(dep-bbbbbbbbbbbbbbbb.3cgu.rcgu.o)",
      ]),
    );
    write(&deps.join("app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o"), &object());
    write(&deps.join("app-aaaaaaaaaaaaaaaa.1cgu.1old.rcgu.o"), &object());
    write(&deps.join("dep-bbbbbbbbbbbbbbbb.3cgu.2new.rcgu.o"), &object());
    write(&deps.join("libdep-bbbbbbbbbbbbbbbb.rlib"), b"!<arch>\n");
    write(&deps.join("elf-cccccccccccccccc.1cgu.rcgu.o"), b"\x7fELF an object for a platform with no debug map");
    let script = profile.join("build/pkg-dddddddddddddddd");
    write(&script.join("build_script_build-dddddddddddddddd"), &debugmap::fixture(&["/t/build_script_build-dddddddddddddddd.1cgu.rcgu.o"]));
    write(&script.join("build_script_build-dddddddddddddddd.1cgu.rcgu.o"), &object());
    write(&script.join("build_script_build-dddddddddddddddd.2cgu.rcgu.o"), &object());

    let profiles = vec![profile.clone()];
    let mut planned = PruneReport::default();
    prune_objects(&profiles, &Stale::new(), true, &mut Freed::default(), &mut planned);
    assert_eq!((planned.removed_objects, planned.removed_object_bytes), (3, 3 * object().len() as u64));
    assert_eq!(names(&deps).len(), 6, "a dry run removes nothing");

    let mut done = PruneReport::default();
    prune_objects(&profiles, &Stale::new(), false, &mut Freed::default(), &mut done);
    assert_eq!(done.removed_objects, 3);
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!(
      names(&deps),
      ["app-aaaaaaaaaaaaaaaa", "app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o", "elf-cccccccccccccccc.1cgu.rcgu.o", "libdep-bbbbbbbbbbbbbbbb.rlib"]
    );
    assert_eq!(names(&script), ["build_script_build-dddddddddddddddd", "build_script_build-dddddddddddddddd.1cgu.rcgu.o"]);
  }

  #[test]
  fn the_shadow_dirs_links_go_with_what_they_stood_for() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let profile = target.join("debug");
    let deps = profile.join("deps");
    let shadow = profile.join(".damasmus/deps");
    write(&deps.join("app-aaaaaaaaaaaaaaaa"), &debugmap::fixture(&["/t/app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o"]));
    write(&deps.join("app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o"), &object());
    write(&deps.join("app-aaaaaaaaaaaaaaaa.1cgu.1old.rcgu.o"), &object());
    write(&deps.join("libdep-bbbbbbbbbbbbbbbb.rlib"), b"!<arch>\n");
    fs::create_dir_all(&shadow).unwrap();
    for linked in ["app-aaaaaaaaaaaaaaaa.1cgu.1old.rcgu.o", "libdep-bbbbbbbbbbbbbbbb.rlib"] {
      fs::hard_link(deps.join(linked), shadow.join(linked)).unwrap();
    }
    write(&shadow.join("app-aaaaaaaaaaaaaaaa"), &[9u8; 500]);
    write(&shadow.join(".libgone-cccccccccccccccc.rlib.999999999"), &[8u8; 300]);

    let profiles = vec![profile];
    let mut planned = PruneReport::default();
    prune_artifacts(&target, &profiles, UNIX_EPOCH, true, &mut planned);
    assert_eq!((planned.removed_objects, planned.removed_object_bytes), (1, object().len() as u64), "{planned:?}");
    assert_eq!((planned.removed_shadow_links, planned.removed_shadow_bytes), (3, 800), "the binary before its last relink and a dead process's temp link: {planned:?}");
    assert_eq!(names(&shadow).len(), 4, "a dry run removes nothing");

    let mut done = PruneReport::default();
    prune_artifacts(&target, &profiles, UNIX_EPOCH, false, &mut done);
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!((done.removed_objects, done.removed_object_bytes), (1, object().len() as u64));
    assert_eq!((done.removed_shadow_links, done.removed_shadow_bytes), (3, 800));
    assert_eq!(names(&shadow), ["libdep-bbbbbbbbbbbbbbbb.rlib"]);
    assert_eq!(names(&deps), ["app-aaaaaaaaaaaaaaaa", "app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o", "libdep-bbbbbbbbbbbbbbbb.rlib"]);
  }

  #[test]
  fn an_object_file_with_another_link_frees_no_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("target/debug");
    let loose = profile.join("deps/dep-bbbbbbbbbbbbbbbb.3cgu.2new.rcgu.o");
    let session = profile.join("incremental/dep-1ab/s-1-2-3/3cgu.o");
    write(&loose, &object());
    fs::create_dir_all(session.parent().unwrap()).unwrap();
    fs::hard_link(&loose, &session).unwrap();

    let mut report = PruneReport::default();
    prune_objects(&[profile], &Stale::new(), false, &mut Freed::default(), &mut report);
    assert_eq!((report.removed_objects, report.removed_object_bytes), (1, 0));
    assert!(session.exists());
  }

  #[test]
  fn objects_are_left_alone_when_a_linked_files_debug_map_does_not_read() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("target/debug");
    let whole = debugmap::fixture(&["/t/app-aaaaaaaaaaaaaaaa.1cgu.2new.rcgu.o"]);
    write(&profile.join("deps/app-aaaaaaaaaaaaaaaa"), &whole[..whole.len() - 10]);
    write(&profile.join("deps/app-aaaaaaaaaaaaaaaa.1cgu.1old.rcgu.o"), &object());

    let mut report = PruneReport::default();
    prune_objects(std::slice::from_ref(&profile), &Stale::new(), false, &mut Freed::default(), &mut report);
    assert_eq!(report.removed_objects, 0);
    assert_eq!(report.errors.len(), 1);
    assert!(profile.join("deps/app-aaaaaaaaaaaaaaaa.1cgu.1old.rcgu.o").exists());
  }
}
