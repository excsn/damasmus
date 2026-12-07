use crate::clone;
use crate::journal::Journal;
use crate::measure::{Digest, FileAt, FileEntry, ScanError, measure_with_memo};
use crate::memo::{Memo, MemoRecord};
use crate::pool::Pool;

use std::collections::HashMap;
use std::fs::{self, FileTimes, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct DedupOptions {
  pub roots: Vec<PathBuf>,
  /// Holds the memo and the swap journal.
  pub state_dir: PathBuf,
  pub threads: usize,
  /// Files written more recently than this are left alone, to keep clear of running builds.
  pub min_age: Duration,
  /// Plan and count, change nothing.
  pub dry_run: bool,
}

#[derive(Debug, Default)]
pub struct DedupReport {
  pub duplicate_groups: usize,
  /// Inodes replaced by a clone of their group's kept file. A dry run counts what it would
  /// replace.
  pub swapped_files: usize,
  pub swapped_bytes: u64,
  pub already_cloned: usize,
  pub skipped_recent: usize,
  /// Hard-linked files with a link outside the scanned target dirs, where a swap frees nothing.
  pub skipped_links: usize,
  pub skipped_changed: usize,
  pub skipped_other_volume: usize,
  pub recovered_temps: usize,
  /// Every replaced path with its kept copy, first path of each inode only.
  pub swaps: Vec<(PathBuf, PathBuf)>,
  pub errors: Vec<ScanError>,
}

/// The stat a file was hashed at. A swap goes ahead only while both files still match it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
  len: u64,
  mtime_ns: i64,
  ino: u64,
}

impl Stamp {
  fn of(file: &FileEntry) -> Self {
    Self {
      len: file.len,
      mtime_ns: file.mtime_ns,
      ino: file.ino,
    }
  }

  fn now(path: &Path) -> io::Result<Self> {
    let meta = fs::symlink_metadata(path)?;
    Ok(Self {
      len: meta.len(),
      mtime_ns: meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
      ino: meta.ino(),
    })
  }
}

struct Swap {
  at: FileAt,
  keep: PathBuf,
  keep_stamp: Stamp,
  /// The inode's first path, then every other link to it.
  paths: Vec<PathBuf>,
  stamp: Stamp,
  mode: u32,
  atime_ns: i64,
  mtime_ns: i64,
}

enum Outcome {
  /// `replaced` holds each replaced path with the inode of its clone. A dry run reports the
  /// paths with their current inode.
  Swapped { at: FileAt, len: u64, keep: PathBuf, replaced: Vec<(PathBuf, u64)> },
  Changed,
  Failed(ScanError),
}

fn time(ns: i64) -> SystemTime {
  if ns >= 0 {
    UNIX_EPOCH + Duration::from_nanos(ns as u64)
  } else {
    UNIX_EPOCH - Duration::from_nanos(ns.unsigned_abs())
  }
}

fn temp_for(path: &Path) -> PathBuf {
  let mut name = path.file_name().unwrap_or_default().to_os_string();
  name.push(".damasmus-tmp");
  path.with_file_name(name)
}

/// Clones `swap.keep` over one path: clone to a temp beside it, give the temp the original's
/// times and mode, re-check the original, rename.
fn replace_one(swap: &Swap, path: &Path, journal: &Journal) -> io::Result<bool> {
  let temp = temp_for(path);
  let _ = fs::remove_file(&temp);
  journal.intent(&temp)?;
  let result = (|| {
    clone::clone_file(&swap.keep, &temp)?;
    let file = fs::File::options().write(true).open(&temp)?;
    file.set_times(FileTimes::new().set_accessed(time(swap.atime_ns)).set_modified(time(swap.mtime_ns)))?;
    drop(file);
    fs::set_permissions(&temp, Permissions::from_mode(swap.mode & 0o7777))?;
    if Stamp::now(&swap.keep)? != swap.keep_stamp || Stamp::now(path)? != swap.stamp {
      return Ok(false);
    }
    fs::rename(&temp, path)?;
    Ok(true)
  })();
  if !matches!(result, Ok(true)) {
    let _ = fs::remove_file(&temp);
  }
  journal.done(&temp)?;
  result
}

/// Carries out one swap. Without a journal it is a dry run: the swap is checked and reported
/// and nothing is written.
fn run_swap(swap: Swap, journal: Option<&Journal>) -> Outcome {
  let failed = |path: &Path, e: io::Error| Outcome::Failed(ScanError::new(path, e));
  match (Stamp::now(&swap.keep), Stamp::now(&swap.paths[0])) {
    (Ok(keep), Ok(target)) if keep == swap.keep_stamp && target == swap.stamp => {}
    (Err(e), _) => return failed(&swap.keep, e),
    (_, Err(e)) => return failed(&swap.paths[0], e),
    _ => return Outcome::Changed,
  }
  let Some(journal) = journal else {
    return Outcome::Swapped {
      at: swap.at,
      len: swap.stamp.len,
      keep: swap.keep.clone(),
      replaced: swap.paths.iter().map(|p| (p.clone(), swap.stamp.ino)).collect(),
    };
  };

  let mut replaced = Vec::with_capacity(swap.paths.len());
  for path in &swap.paths {
    match replace_one(&swap, path, journal) {
      Ok(true) => {}
      Ok(false) => return Outcome::Changed,
      Err(e) => return failed(path, e),
    }
    match Stamp::now(path) {
      Ok(stamp) => replaced.push((path.clone(), stamp.ino)),
      Err(e) => return failed(path, e),
    }
  }
  Outcome::Swapped {
    at: swap.at,
    len: swap.stamp.len,
    keep: swap.keep.clone(),
    replaced,
  }
}

/// The lock a run that writes holds on the state dir for as long as it runs.
fn run_lock(state_dir: &Path) -> io::Result<fs::File> {
  fs::create_dir_all(state_dir)?;
  let path = state_dir.join("dedup.lock");
  let file = crate::flock::open(&path)?;
  if crate::flock::try_exclusive(&file) {
    Ok(file)
  } else {
    Err(io::Error::new(
      io::ErrorKind::ResourceBusy,
      format!("another dedup run holds {}", path.display()),
    ))
  }
}

/// Replaces every exact duplicate among the shareable files under `roots` with a clone of
/// one kept copy, then saves the memo. Fails when another run that writes is in progress on
/// the same state dir. A dry run writes nothing, the journal included, so it runs beside one.
pub async fn dedup(options: &DedupOptions) -> io::Result<DedupReport> {
  let mut report = DedupReport::default();
  let run = if options.dry_run {
    None
  } else {
    let lock = run_lock(&options.state_dir)?;
    let journal = Journal::open(&options.state_dir)?;
    report.recovered_temps = journal.recover()?;
    Some((lock, journal))
  };

  let memo = Memo::load(&options.state_dir).unwrap_or_else(|_| Memo::empty());
  let mut m = measure_with_memo(&options.roots, options.threads, Some(&memo)).await?;
  drop(memo);
  report.errors.append(&mut m.errors);

  let mut groups: HashMap<(u64, Digest), Vec<FileAt>> = HashMap::new();
  for (&at, &digest) in &m.hashes {
    groups.entry((m.file(at).len, digest)).or_default().push(at);
  }

  let now_ns = SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(i64::MAX, |d| d.as_nanos() as i64);
  let min_age_ns = options.min_age.as_nanos() as i64;

  let mut swaps = Vec::new();
  for (_, mut members) in groups {
    if members.len() < 2 {
      continue;
    }
    report.duplicate_groups += 1;
    members.sort_by(|a, b| m.file(*a).path.cmp(&m.file(*b).path));
    let keep = m.file(members[0]);
    for &at in &members[1..] {
      let file = m.file(at);
      if m.cloned.contains(&at) {
        report.already_cloned += 1;
      } else if file.dev != keep.dev {
        report.skipped_other_volume += 1;
      } else if now_ns - file.mtime_ns < min_age_ns {
        report.skipped_recent += 1;
      } else if file.nlink != 1 + file.links.len() as u64 {
        report.skipped_links += 1;
      } else {
        let mut paths = vec![file.path.clone()];
        paths.extend(file.links.iter().cloned());
        swaps.push(Swap {
          at,
          keep: keep.path.clone(),
          keep_stamp: Stamp::of(keep),
          paths,
          stamp: Stamp::of(file),
          mode: file.mode,
          atime_ns: file.atime_ns,
          mtime_ns: file.mtime_ns,
        });
      }
    }
  }

  let dry_run = options.dry_run;
  let worker_journal = run.as_ref().map(|(_, journal)| journal.clone());
  let mut pool = Pool::new(options.threads, options.threads * 4, move |swap| {
    run_swap(swap, worker_journal.as_ref())
  });
  let outcomes = pool.run_all(swaps).await;
  tokio::task::spawn_blocking(move || pool.shutdown())
    .await
    .map_err(io::Error::other)?;

  let mut link_clones = Vec::new();
  for outcome in outcomes {
    match outcome {
      Outcome::Swapped { at, len, keep, replaced } => {
        report.swapped_files += 1;
        report.swaps.push((replaced[0].0.clone(), keep));
        report.swapped_bytes += len;
        if !dry_run {
          let file = &mut m.targets[at.0].files[at.1];
          file.ino = replaced[0].1;
          let digest = m.hashes[&at];
          for (path, ino) in &replaced[1..] {
            link_clones.push((
              path.clone(),
              MemoRecord {
                len: file.len,
                mtime_ns: file.mtime_ns,
                ino: *ino,
                digest,
                cloned: true,
              },
            ));
          }
          m.cloned.insert(at);
        }
      }
      Outcome::Changed => report.skipped_changed += 1,
      Outcome::Failed(e) => report.errors.push(e),
    }
  }

  if !dry_run {
    let mut entries = m.memo_entries();
    entries.append(&mut link_clones);
    Memo::save(&options.state_dir, entries)?;
  }
  Ok(report)
}
