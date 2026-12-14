use crate::cache::shadow;
use crate::debugmap;
use crate::measure::{Category, ScanError, TargetDir, scan};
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
  /// The last this many builds in a target dir keep what they compiled and what that needs.
  pub keep_builds: usize,
  /// How far back counts as recent in a target dir with fewer recorded builds than
  /// `keep_builds`, for what was compiled before its first recorded build.
  pub fallback: Duration,
  /// Above this many bytes a target dir loses what its oldest builds compiled, never what its
  /// newest build needs.
  pub max_size: Option<u64>,
  pub dry_run: bool,
}

/// Why a unit was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rule {
  /// Built by a toolchain no recent build used, after another toolchain built there.
  Toolchain,
  /// A registry crate version no recorded `Cargo.lock` lists or a unit built on one.
  Unlisted,
  /// A later compile of the same target replaced it.
  Replaced,
  /// A registry or git crate nothing left depends on.
  Orphaned,
  /// Compiled only by builds older than the size cap allowed to keep.
  SizeCap,
}

/// What one [`prune`] removed. A dry run counts what it would remove.
#[derive(Debug, Default)]
pub struct PruneReport {
  /// `incremental/<crate>-<hash>` directories removed, those the size cap removed included.
  pub removed_units: usize,
  pub removed_bytes: u64,
  /// `incremental/<crate>-<hash>` directories left in place.
  pub kept_units: usize,
  /// The part of [`PruneReport::removed_units`] and its bytes the size cap removed.
  pub capped_incremental_units: usize,
  pub capped_incremental_bytes: u64,
  /// Units removed by one of the [`Rule`]s, each with its records in `.fingerprint/`, its
  /// files in `deps/` and `examples/` and its directory in `build/`.
  pub removed_artifact_units: usize,
  pub removed_artifact_bytes: u64,
  /// [`PruneReport::removed_artifact_units`] and their bytes by the rule that removed them.
  pub rules: BTreeMap<Rule, (usize, u64)>,
  /// Target dirs judged by their recorded builds.
  pub by_builds_targets: usize,
  /// Target dirs judged by days alone, having no recorded build.
  pub by_days_targets: usize,
  /// Target dirs still over the size cap after everything but their newest build's needs went.
  pub over_cap_targets: usize,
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
  /// What everything removed frees on disk: the blocks no file left behind shares, such as
  /// the store's copy of a file a cache hit restored. Lengths where the platform cannot say.
  pub disk_freed: u64,
  pub errors: Vec<ScanError>,
}

impl PruneReport {
  /// The units and bytes one rule removed.
  pub fn rule(&self, rule: Rule) -> (usize, u64) {
    self.rules.get(&rule).copied().unwrap_or_default()
  }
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
  /// What the last names removed so far free on disk: their blocks no clone shares.
  disk: u64,
}

impl Freed {
  /// The bytes removing one name of this file frees: its length when the name is the last.
  /// Adds what that frees on disk to [`Freed::disk`].
  fn name(&mut self, path: &Path, meta: &Metadata) -> u64 {
    let left = self.links_left.entry((meta.dev(), meta.ino())).or_insert_with(|| meta.nlink());
    *left = left.saturating_sub(1);
    if *left > 0 {
      return 0;
    }
    self.disk += crate::space::private_size(path).ok().flatten().unwrap_or(meta.len());
    meta.len()
  }

  fn tree(&mut self, dir: &Path) -> io::Result<u64> {
    let mut bytes = 0;
    for entry in fs::read_dir(dir)? {
      let entry = entry?;
      bytes += if entry.file_type()?.is_dir() {
        self.tree(&entry.path())?
      } else {
        self.name(&entry.path(), &entry.metadata()?)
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
  let bytes = if meta.is_dir() { freed.tree(path)? } else { freed.name(path, &meta) };
  if !dry_run {
    if meta.is_dir() { fs::remove_dir_all(path)? } else { fs::remove_file(path)? }
  }
  Ok(bytes)
}

/// The unit hashes to remove from each profile dir, each with the rule that removes it.
type Stale = BTreeMap<PathBuf, BTreeMap<String, Rule>>;

/// The units compiled from Cargo home's registry or a git checkout there, going by the
/// dep-info rustc wrote for each, with the `<name>-<version>` directory a registry crate was
/// compiled from. A unit with no dep-info, as the run of a build script has none, counts
/// without a directory when another unit of its package in the same profile dir counts.
/// Such a crate is only ever built because something depends on it.
fn units_from_cargo_home(units: &Units) -> HashMap<usize, Option<String>> {
  let home = crate::install::cargo_home();
  let home = home.canonicalize().unwrap_or(home);
  let registry_src = home.join("registry/src");
  let caches = [home.join("registry"), home.join("git")];
  let crate_of = |dep_info: &Path| -> Option<Option<String>> {
    let text = fs::read_to_string(dep_info).unwrap_or_default();
    let mut from_home = None;
    for source in crate::cache::key::parse_dep_info(&text).files {
      if let Some(dir) = source.strip_prefix(&registry_src).ok().and_then(|rest| rest.components().nth(1)) {
        return Some(Some(dir.as_os_str().to_string_lossy().into_owned()));
      }
      if caches.iter().any(|cache| source.starts_with(cache)) {
        from_home = Some(None);
      }
    }
    from_home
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
  let mut found = HashMap::new();
  for (index, unit) in units.all().iter().enumerate() {
    let (Some(profile), Some(hash), Some(package)) = (profile_of(unit), unit.hash(), unit.package()) else { continue };
    if let Some(crate_dir) = dep_info.get(&(profile.clone(), hash.to_string())).and_then(|path| crate_of(path)) {
      found.insert(index, crate_dir);
      packages.insert((profile, package.to_string()));
    }
  }
  for (index, unit) in units.all().iter().enumerate() {
    if let (Some(profile), Some(package)) = (profile_of(unit), unit.package())
      && packages.contains(&(profile, package.to_string()))
    {
      found.entry(index).or_insert(None);
    }
  }
  found
}

/// Which compiles in a target dir count as recent.
#[derive(Debug)]
struct Window {
  /// Compiles at or after this are recent.
  since: SystemTime,
  /// When each recorded build started, oldest first.
  starts: Vec<SystemTime>,
}

impl Window {
  /// The start of the `keep`-th newest recorded build when there are that many. Otherwise the
  /// earlier of the first recorded build and `fallback_since`, since what was compiled before
  /// the record began is judged by days.
  fn new(starts: Vec<SystemTime>, keep: usize, fallback_since: SystemTime) -> Self {
    let keep = keep.max(1);
    let since = if starts.len() >= keep {
      starts[starts.len() - keep]
    } else {
      starts.first().map_or(fallback_since, |first| (*first).min(fallback_since))
    };
    Self { since, starts }
  }

  fn first(&self) -> Option<SystemTime> {
    self.starts.first().copied()
  }

  fn latest(&self) -> Option<SystemTime> {
    self.starts.last().copied()
  }
}

/// The registry crates the recorded `Cargo.lock` files of a target dir list, as
/// `<name>-<version>`. `None` when none is recorded or one cannot be read, since what it
/// lists is then not known. A lock that is gone went with its workspace and lists nothing.
fn listed_crates(target: &Path, report: &mut PruneReport) -> Option<HashSet<String>> {
  let locks = crate::builds::locks(target);
  if locks.is_empty() {
    return None;
  }
  let mut listed = HashSet::new();
  for lock in locks {
    match fs::read_to_string(&lock) {
      Ok(text) => match crate::builds::registry_crates(&text) {
        Ok(crates) => listed.extend(crates),
        Err(e) => {
          report.errors.push(ScanError::new(&lock, io::Error::new(io::ErrorKind::InvalidData, e)));
          return None;
        }
      },
      Err(e) if e.kind() == io::ErrorKind::NotFound => {}
      Err(e) => {
        report.errors.push(ScanError::new(&lock, e));
        return None;
      }
    }
  }
  Some(listed)
}

/// A target dir's units, what its recent compiles need and what goes by which rule.
struct Judged {
  units: Units,
  going: HashMap<usize, Rule>,
}

/// Judges the units of a target dir. A unit goes when one of these holds:
///
/// - a toolchain built it that no recent compile used, after another toolchain built there
/// - it was compiled since the first recorded build from a registry crate version no
///   recorded `Cargo.lock` lists or built on such a unit. The newest build does not need it
/// - no recent compile needed it and a later compile replaced it
/// - no recent compile needed it, it is a crate from Cargo home and no unit left depends on
///   it, which is what removing a dependency from a project leaves behind
///
/// A unit of the project's own that nothing replaced stays however old it is: Cargo would
/// only build it again. `None` when the units cannot be judged.
fn judge_units(target: &Path, profiles: &[PathBuf], window: &Window, report: &mut PruneReport) -> Option<Judged> {
  let units = match Units::read(profiles) {
    Ok(units) => units,
    Err(e) => {
      report.errors.push(ScanError::new(target, e));
      return None;
    }
  };
  let Some(needed) = units.needed_since(window.since) else {
    report.unsettled_targets += 1;
    return None;
  };
  let count = units.all().len();
  let mut going: HashMap<usize, Rule> = HashMap::new();
  for index in units.old_toolchain(window.since) {
    if !needed.contains(&index) {
      going.entry(index).or_insert(Rule::Toolchain);
    }
  }

  let mut from_cargo_home = None;
  if let (Some(first), Some(latest)) = (window.first(), window.latest())
    && let Some(listed) = listed_crates(target, report)
    && let Some(newest_needs) = units.needed_since(latest)
  {
    let crates = from_cargo_home.get_or_insert_with(|| units_from_cargo_home(&units));
    let unlisted: HashSet<usize> = crates
      .iter()
      .filter(|(index, crate_dir)| crate_dir.as_ref().is_some_and(|dir| !listed.contains(dir)) && units.all()[**index].compiled >= first)
      .map(|(index, _)| *index)
      .collect();
    for index in units.with_dependents(&unlisted) {
      if !newest_needs.contains(&index) {
        going.entry(index).or_insert(Rule::Unlisted);
      }
    }
  }

  for index in units.replaced() {
    if !needed.contains(&index) {
      going.entry(index).or_insert(Rule::Replaced);
    }
  }
  // What goes can leave a dependency with nothing that uses it. That one's own
  // dependencies are looked at in the next round.
  loop {
    let kept: HashSet<usize> = (0..count).filter(|index| !going.contains_key(index)).collect();
    let unused: Vec<usize> = units.unused_among(&kept).into_iter().filter(|index| !needed.contains(index)).collect();
    if unused.is_empty() {
      break;
    }
    let crates = from_cargo_home.get_or_insert_with(|| units_from_cargo_home(&units));
    let orphaned: Vec<usize> = unused.into_iter().filter(|index| crates.contains_key(index)).collect();
    if orphaned.is_empty() {
      break;
    }
    for index in orphaned {
      going.insert(index, Rule::Orphaned);
    }
  }
  Some(Judged { units, going })
}

/// Removes the units in `going`: each one's records in `.fingerprint/`, its files in `deps/`
/// and `examples/` and its directory in `build/`. Returns what it removed.
fn remove_units(units: &Units, going: &HashMap<usize, Rule>, dry_run: bool, freed: &mut Freed, report: &mut PruneReport) -> Stale {
  let mut stale = Stale::new();
  for (&index, &rule) in going {
    let unit = &units.all()[index];
    if let (Some(hash), Some(profile)) = (unit.hash(), unit.dir.parent().and_then(Path::parent)) {
      stale.entry(profile.to_path_buf()).or_default().entry(hash.to_string()).or_insert(rule);
    }
  }
  for (profile, hashes) in &stale {
    let deps = profile.join("deps");
    for dir in [".fingerprint", "build", "deps", "examples"] {
      for entry in fs::read_dir(profile.join(dir)).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(&rule) = unit_hash(&name.to_string_lossy()).and_then(|hash| hashes.get(hash)) else { continue };
        let mut paths = if dir == "deps" { shadow::paths_for(&deps, &name) } else { Vec::new() };
        paths.push(entry.path());
        for path in paths {
          match remove(&path, dry_run, freed) {
            Ok(bytes) => {
              report.removed_artifact_bytes += bytes;
              report.rules.entry(rule).or_default().1 += bytes;
            }
            Err(e) => report.errors.push(ScanError::new(&path, e)),
          }
        }
      }
    }
    report.removed_artifact_units += hashes.len();
    for &rule in hashes.values() {
      report.rules.entry(rule).or_default().0 += 1;
    }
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
      let of_stale_unit = unit_hash(&name.to_string_lossy()).is_some_and(|hash| already_stale.is_some_and(|hashes| hashes.contains_key(hash)));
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
/// Returns its units when they could be judged and the units it removed.
fn prune_artifacts(target: &Path, profiles: &[PathBuf], window: &Window, dry_run: bool, freed: &mut Freed, report: &mut PruneReport) -> (Option<Units>, Stale) {
  let (units, stale) = match judge_units(target, profiles, window, report) {
    Some(judged) => {
      let stale = remove_units(&judged.units, &judged.going, dry_run, freed, report);
      (Some(judged.units), stale)
    }
    None => (None, Stale::new()),
  };
  prune_shadow(profiles, dry_run, freed, report);
  prune_objects(profiles, &stale, dry_run, freed, report);
  (units, stale)
}

const DAY: Duration = Duration::from_secs(24 * 3600);

/// How many days stand for builds at most in a target dir with no recorded build.
const CAP_DAYS: u32 = 64;

fn nanos(at: SystemTime) -> i64 {
  at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i64)
}

/// Everything the report says was freed, in bytes.
fn freed_bytes(report: &PruneReport) -> u64 {
  report.removed_bytes + report.removed_artifact_bytes + report.removed_object_bytes + report.removed_shadow_bytes
}

/// The bytes of each unit's files in the scan, by profile dir and unit hash.
fn unit_bytes(target: &TargetDir, profiles: &[PathBuf]) -> HashMap<(PathBuf, String), u64> {
  let mut bytes = HashMap::new();
  for file in &target.files {
    let Some(profile) = profiles.iter().find(|profile| file.path.starts_with(profile)) else { continue };
    let Ok(relative) = file.path.strip_prefix(profile) else { continue };
    let mut parts = relative.iter();
    let hash = match parts.next().and_then(|part| part.to_str()) {
      Some("deps" | "examples") => relative.file_name().and_then(|name| unit_hash(&name.to_string_lossy()).map(str::to_string)),
      Some(".fingerprint" | "build") => parts.next().and_then(|dir| unit_hash(&dir.to_string_lossy()).map(str::to_string)),
      _ => None,
    };
    if let Some(hash) = hash {
      *bytes.entry((profile.clone(), hash)).or_default() += file.len;
    }
  }
  bytes
}

/// An incremental directory of a target dir: its path, its newest file's modification time
/// in nanoseconds and its bytes.
type Incremental = (PathBuf, i64, u64);

/// Brings a target dir that the other rules left above `cap` bytes under it or as close to it
/// as the newest build allows. It moves the start of what counts as recent forward one recorded build at a time
/// and removes every unit no compile from there on needs and every incremental directory
/// untouched since. It stops at the newest build, whose needs always stay. In a target dir
/// with no recorded build each day stands for a build.
#[allow(clippy::too_many_arguments)]
fn cap_size(
  target: &TargetDir,
  profiles: &[PathBuf],
  window: &Window,
  units: &Units,
  stale: &Stale,
  incremental: &[Incremental],
  over: u64,
  dry_run: bool,
  freed: &mut Freed,
  report: &mut PruneReport,
) {
  let boundaries: Vec<SystemTime> = if window.starts.is_empty() {
    let Some(newest) = units.all().iter().map(|unit| unit.compiled).max() else { return };
    let earliest = newest.checked_sub(DAY * CAP_DAYS).map_or(window.since, |at| at.max(window.since));
    (1..=CAP_DAYS).map(|days| earliest + DAY * days).take_while(|at| *at <= newest).collect()
  } else {
    window.starts.iter().copied().filter(|start| *start > window.since).collect()
  };
  let bytes = unit_bytes(target, profiles);
  let key = |index: usize| -> Option<(PathBuf, String)> {
    let unit = &units.all()[index];
    Some((unit.dir.parent()?.parent()?.to_path_buf(), unit.hash()?.to_string()))
  };
  let gone = |key: &(PathBuf, String)| stale.get(&key.0).is_some_and(|hashes| hashes.contains_key(&key.1));

  let mut chosen = None;
  for boundary in boundaries {
    let Some(needed) = units.needed_since(boundary) else { break };
    let going: HashMap<usize, Rule> = (0..units.all().len())
      .filter(|index| !needed.contains(index))
      .filter(|&index| key(index).is_some_and(|key| !gone(&key)))
      .map(|index| (index, Rule::SizeCap))
      .collect();
    let unit_estimate: u64 = going.keys().filter_map(|&index| key(index)).filter_map(|key| bytes.get(&key)).sum();
    let incremental_estimate: u64 = incremental.iter().filter(|(_, newest, _)| *newest < nanos(boundary)).map(|(_, _, bytes)| bytes).sum();
    let enough = unit_estimate + incremental_estimate >= over;
    chosen = Some((boundary, going));
    if enough {
      break;
    }
  }
  let Some((boundary, going)) = chosen else { return };
  remove_units(units, &going, dry_run, freed, report);
  for (dir, newest, dir_bytes) in incremental {
    if *newest >= nanos(boundary) {
      continue;
    }
    if let Err(e) = remove(dir, dry_run, freed) {
      report.errors.push(ScanError::new(dir, e));
      continue;
    }
    report.kept_units = report.kept_units.saturating_sub(1);
    report.removed_units += 1;
    report.removed_bytes += dir_bytes;
    report.capped_incremental_units += 1;
    report.capped_incremental_bytes += dir_bytes;
  }
}

/// Removes what a target dir holds that its recent builds did not use. What counts as recent
/// is what the last `keep_builds` recorded builds compiled. A target dir with fewer recorded
/// builds judges what came before its first one by `fallback`.
///
/// - the incremental compilation state of every crate not rebuilt recently, which Cargo
///   recreates on the next build of that crate
/// - the units [`judge_units`] finds stale, going by Cargo's own records of what each unit
///   depends on
/// - every object file no debug map names
/// - what the cache's shadow dir holds for no use
/// - with `max_size`, what the oldest builds compiled until the target dir fits
///
/// A target dir is left alone while a build holds Cargo's lock on it. A build that starts
/// while one is being pruned waits for the prune.
pub async fn prune(options: &PruneOptions) -> io::Result<PruneReport> {
  let mut report = PruneReport::default();
  let mut m = scan(&options.roots, options.threads).await?;
  report.errors.append(&mut m.errors);

  let fallback_since = SystemTime::now().checked_sub(options.fallback).unwrap_or(UNIX_EPOCH);

  for target in &m.targets {
    let mut incremental: BTreeMap<PathBuf, (i64, u64)> = BTreeMap::new();
    for file in target.files.iter().filter(|f| f.category == Category::Incremental) {
      if let Some(unit) = unit_dir(&target.path, &file.path) {
        let entry = incremental.entry(unit).or_insert((i64::MIN, 0));
        entry.0 = entry.0.max(file.mtime_ns);
        entry.1 += file.len;
      }
    }

    let profiles = walk::profile_dirs(&target.path);
    let Some(_locks) = cargo_locks(&profiles) else {
      report.busy_targets += 1;
      report.kept_units += incremental.len();
      continue;
    };

    let window = Window::new(crate::builds::starts(&target.path), options.keep_builds, fallback_since);
    if window.starts.is_empty() {
      report.by_days_targets += 1;
    } else {
      report.by_builds_targets += 1;
    }
    let freed_before = freed_bytes(&report);
    let mut freed = Freed::default();
    let since_ns = nanos(window.since);
    let mut kept_incremental: Vec<Incremental> = Vec::new();
    for (unit, (newest_ns, bytes)) in incremental {
      if newest_ns >= since_ns {
        report.kept_units += 1;
        kept_incremental.push((unit, newest_ns, bytes));
        continue;
      }
      if let Err(e) = remove(&unit, options.dry_run, &mut freed) {
        report.errors.push(ScanError::new(&unit, e));
        continue;
      }
      report.removed_units += 1;
      report.removed_bytes += bytes;
    }

    let (units, stale) = prune_artifacts(&target.path, &profiles, &window, options.dry_run, &mut freed, &mut report);
    if let (Some(cap), Some(units)) = (options.max_size, &units) {
      let size: u64 = target.files.iter().map(|file| file.len).sum();
      let left = |report: &PruneReport| size.saturating_sub(freed_bytes(report) - freed_before);
      if left(&report) > cap {
        let over = left(&report) - cap;
        cap_size(target, &profiles, &window, units, &stale, &kept_incremental, over, options.dry_run, &mut freed, &mut report);
        if left(&report) > cap {
          report.over_cap_targets += 1;
        }
      }
    }
    report.disk_freed += freed.disk;
    if !options.dry_run
      && let Err(e) = crate::builds::trim(&target.path, options.keep_builds)
    {
      report.errors.push(ScanError::new(&target.path, e));
    }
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
    prune_artifacts(&target, &profiles, &Window::new(Vec::new(), 8, UNIX_EPOCH), true, &mut Freed::default(), &mut planned);
    assert_eq!((planned.removed_objects, planned.removed_object_bytes), (1, object().len() as u64), "{planned:?}");
    assert_eq!((planned.removed_shadow_links, planned.removed_shadow_bytes), (3, 800), "the binary before its last relink and a dead process's temp link: {planned:?}");
    assert_eq!(names(&shadow).len(), 4, "a dry run removes nothing");

    let mut done = PruneReport::default();
    prune_artifacts(&target, &profiles, &Window::new(Vec::new(), 8, UNIX_EPOCH), false, &mut Freed::default(), &mut done);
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
