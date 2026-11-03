use crate::measure::{Category, ScanError, scan};

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct PruneOptions {
  pub roots: Vec<PathBuf>,
  pub threads: usize,
  /// An incremental unit whose newest file is older than this is removed.
  pub older_than: Duration,
  pub dry_run: bool,
}

#[derive(Debug, Default)]
pub struct PruneReport {
  /// `incremental/<crate>-<hash>` directories removed. A dry run counts what it would remove.
  pub removed_units: usize,
  pub removed_bytes: u64,
  pub kept_units: usize,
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

/// Removes the incremental compilation state of every crate not rebuilt within
/// `older_than`. Cargo recreates it on the next build of that crate, which then runs
/// without incremental reuse once.
pub async fn prune(options: &PruneOptions) -> io::Result<PruneReport> {
  let mut report = PruneReport::default();
  let mut m = scan(&options.roots, options.threads).await?;
  report.errors.append(&mut m.errors);

  let mut units: BTreeMap<PathBuf, (i64, u64)> = BTreeMap::new();
  for target in &m.targets {
    for file in target.files.iter().filter(|f| f.category == Category::Incremental) {
      if let Some(unit) = unit_dir(&target.path, &file.path) {
        let entry = units.entry(unit).or_insert((i64::MIN, 0));
        entry.0 = entry.0.max(file.mtime_ns);
        entry.1 += file.len;
      }
    }
  }

  let now_ns = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(i64::MAX, |d| d.as_nanos() as i64);
  let limit_ns = options.older_than.as_nanos() as i64;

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
}
