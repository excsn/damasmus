use crate::memo::{Memo, MemoRecord};
use crate::pool::Pool;
use crate::walk;

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// A file's position: `(target index, file index)` into [`Measurement::targets`].
pub type FileAt = (usize, usize);

/// A BLAKE3 digest.
pub type Digest = [u8; 32];

/// Where a file sits in Cargo's target dir layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Category {
  Deps,
  Build,
  Incremental,
  Fingerprint,
  Other,
}

impl Category {
  pub fn name(self) -> &'static str {
    match self {
      Category::Deps => "deps",
      Category::Build => "build",
      Category::Incremental => "incremental",
      Category::Fingerprint => ".fingerprint",
      Category::Other => "other",
    }
  }

  /// Whether files here are the same bytes wherever the same crate is built the same way,
  /// so a copy in another target dir can be shared.
  pub fn shareable(self) -> bool {
    matches!(self, Category::Deps | Category::Build)
  }
}

#[derive(Debug, Clone)]
pub struct FileEntry {
  pub path: PathBuf,
  pub category: Category,
  pub len: u64,
  pub dev: u64,
  pub ino: u64,
  pub nlink: u64,
  pub mode: u32,
  /// Nanoseconds since the Unix epoch.
  pub mtime_ns: i64,
  pub atime_ns: i64,
  /// Other paths of this inode found in the same target dir.
  pub links: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ScanError {
  pub path: PathBuf,
  pub error: String,
}

impl ScanError {
  pub fn new(path: &Path, error: io::Error) -> Self {
    Self {
      path: path.to_path_buf(),
      error: error.to_string(),
    }
  }
}

#[derive(Debug)]
pub struct TargetDir {
  pub path: PathBuf,
  /// One entry per inode. A file Cargo hard-linked out of `deps/` appears once, under the
  /// category that ranks first.
  pub files: Vec<FileEntry>,
}

#[derive(Debug, Default)]
pub struct Measurement {
  pub targets: Vec<TargetDir>,
  /// BLAKE3 of each shareable file whose size another shareable file also has.
  pub hashes: HashMap<FileAt, Digest>,
  /// Duplicates that already share all their blocks with a clone: a dedup run's, or a cache
  /// hit's restored from the store. Where the platform cannot say, the ones the memo says a
  /// dedup run replaced.
  pub cloned: HashSet<FileAt>,
  /// Files hashed by this run rather than answered from the memo.
  pub hashed_now: usize,
  pub errors: Vec<ScanError>,
}

enum Job {
  Find(PathBuf),
  List(PathBuf),
  Hash { at: FileAt, path: PathBuf },
  Private { at: FileAt, path: PathBuf },
}

enum Done {
  Found(Vec<PathBuf>, Vec<ScanError>),
  Listed(PathBuf, Vec<FileEntry>, Vec<ScanError>),
  Hashed(FileAt, Result<Digest, ScanError>),
  Private(FileAt, Option<u64>),
}

fn run(job: Job) -> Done {
  match job {
    Job::Find(root) => {
      let (found, errors) = walk::find_target_dirs(&root);
      Done::Found(found, errors)
    }
    Job::List(target) => {
      let (files, errors) = walk::list_files(&target);
      Done::Listed(target, files, errors)
    }
    Job::Hash { at, path } => Done::Hashed(at, hash_file(&path).map_err(|e| ScanError::new(&path, e))),
    Job::Private { at, path } => Done::Private(at, crate::space::private_size(&path).ok().flatten()),
  }
}

fn hash_file(path: &Path) -> io::Result<Digest> {
  let mut hasher = blake3::Hasher::new();
  hasher.update_reader(File::open(path)?)?;
  Ok(*hasher.finalize().as_bytes())
}

/// Keeps one entry per inode, preferring the category that ranks first, with the inode's
/// other paths in `links`.
fn one_per_inode(mut files: Vec<FileEntry>) -> Vec<FileEntry> {
  files.sort_by(|a, b| (a.dev, a.ino, a.category, &a.path).cmp(&(b.dev, b.ino, b.category, &b.path)));
  let mut kept: Vec<FileEntry> = Vec::with_capacity(files.len());
  for file in files {
    match kept.last_mut() {
      Some(first) if first.dev == file.dev && first.ino == file.ino => first.links.push(file.path),
      _ => kept.push(file),
    }
  }
  kept.sort_by(|a, b| a.path.cmp(&b.path));
  kept
}

/// Finds every Cargo target dir under `roots` and lists their files. Reads only.
pub async fn scan(roots: &[PathBuf], threads: usize) -> io::Result<Measurement> {
  let mut pool = Pool::new(threads, threads * 4, run);
  let m = list(&mut pool, roots).await;
  shut(pool).await?;
  Ok(m)
}

/// [`scan`], then hashes the shareable files that could have a duplicate. Reads only.
pub async fn measure(roots: &[PathBuf], threads: usize) -> io::Result<Measurement> {
  measure_with_memo(roots, threads, None).await
}

/// [`measure`], taking a file's digest from `memo` when its length, mtime and inode still
/// match what the memo recorded.
pub async fn measure_with_memo(roots: &[PathBuf], threads: usize, memo: Option<&Memo>) -> io::Result<Measurement> {
  let mut pool = Pool::new(threads, threads * 4, run);
  let mut m = list(&mut pool, roots).await;

  let mut seen_inodes = HashSet::new();
  let mut by_size: HashMap<u64, Vec<FileAt>> = HashMap::new();
  for (t, target) in m.targets.iter().enumerate() {
    for (f, file) in target.files.iter().enumerate() {
      if file.category.shareable() && file.len > 0 && seen_inodes.insert((file.dev, file.ino)) {
        by_size.entry(file.len).or_default().push((t, f));
      }
    }
  }

  let mut hash_jobs = Vec::new();
  for at in by_size.into_values().filter(|group| group.len() > 1).flatten() {
    let file = &m.targets[at.0].files[at.1];
    let remembered = memo
      .and_then(|memo| memo.get(&file.path))
      .filter(|r| r.len == file.len && r.mtime_ns == file.mtime_ns && r.ino == file.ino);
    match remembered {
      Some(record) => {
        m.hashes.insert(at, record.digest);
        if record.cloned {
          m.cloned.insert(at);
        }
      }
      None => hash_jobs.push(Job::Hash {
        at,
        path: file.path.clone(),
      }),
    }
  }

  for done in pool.run_all(hash_jobs).await {
    if let Done::Hashed(at, result) = done {
      match result {
        Ok(hash) => {
          m.hashes.insert(at, hash);
          m.hashed_now += 1;
        }
        Err(e) => m.errors.push(e),
      }
    }
  }

  let private_jobs = m
    .duplicate_groups()
    .into_iter()
    .flatten()
    .map(|at| Job::Private { at, path: m.file(at).path.clone() })
    .collect();
  for done in pool.run_all(private_jobs).await {
    match done {
      Done::Private(at, Some(0)) => {
        m.cloned.insert(at);
      }
      Done::Private(at, Some(_)) => {
        m.cloned.remove(&at);
      }
      _ => {}
    }
  }

  shut(pool).await?;
  Ok(m)
}

async fn list(pool: &mut Pool<Job, Done>, roots: &[PathBuf]) -> Measurement {
  let mut m = Measurement::default();
  let mut target_paths = Vec::new();
  for done in pool.run_all(roots.iter().cloned().map(Job::Find).collect()).await {
    if let Done::Found(found, errors) = done {
      target_paths.extend(found);
      m.errors.extend(errors);
    }
  }
  let target_paths = walk::outermost(target_paths);

  for done in pool.run_all(target_paths.into_iter().map(Job::List).collect()).await {
    if let Done::Listed(path, files, errors) = done {
      m.targets.push(TargetDir {
        path,
        files: one_per_inode(files),
      });
      m.errors.extend(errors);
    }
  }
  m.targets.sort_by(|a, b| a.path.cmp(&b.path));
  m
}

async fn shut(pool: Pool<Job, Done>) -> io::Result<()> {
  tokio::task::spawn_blocking(move || pool.shutdown())
    .await
    .map_err(io::Error::other)
}

impl Measurement {
  /// Memo records for every file this measurement holds a digest for.
  pub fn memo_entries(&self) -> Vec<(PathBuf, MemoRecord)> {
    self
      .hashes
      .iter()
      .map(|(&at, &digest)| {
        let file = &self.targets[at.0].files[at.1];
        (
          file.path.clone(),
          MemoRecord {
            len: file.len,
            mtime_ns: file.mtime_ns,
            ino: file.ino,
            digest,
            cloned: self.cloned.contains(&at),
          },
        )
      })
      .collect()
  }

  pub fn file(&self, at: FileAt) -> &FileEntry {
    &self.targets[at.0].files[at.1]
  }

  /// Each set of two or more files with the same length and digest, the copy to keep first:
  /// the first by path among those in [`Measurement::cloned`], else the first by path. The
  /// rest follow by path.
  pub fn duplicate_groups(&self) -> Vec<Vec<FileAt>> {
    let mut groups: HashMap<(u64, Digest), Vec<FileAt>> = HashMap::new();
    for (&at, &digest) in &self.hashes {
      groups.entry((self.file(at).len, digest)).or_default().push(at);
    }
    groups
      .into_values()
      .filter(|members| members.len() > 1)
      .map(|mut members| {
        members.sort_by(|a, b| self.file(*a).path.cmp(&self.file(*b).path));
        if let Some(shared) = members.iter().position(|at| self.cloned.contains(at)) {
          members[..=shared].rotate_right(1);
        }
        members
      })
      .collect()
  }
}
