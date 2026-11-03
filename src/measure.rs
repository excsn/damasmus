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
  pub errors: Vec<ScanError>,
}

enum Job {
  Find(PathBuf),
  List(PathBuf),
  Hash { at: FileAt, path: PathBuf },
}

enum Done {
  Found(Vec<PathBuf>, Vec<ScanError>),
  Listed(PathBuf, Vec<FileEntry>, Vec<ScanError>),
  Hashed(FileAt, Result<Digest, ScanError>),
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
  }
}

fn hash_file(path: &Path) -> io::Result<Digest> {
  let mut hasher = blake3::Hasher::new();
  hasher.update_reader(File::open(path)?)?;
  Ok(*hasher.finalize().as_bytes())
}

/// Keeps one entry per inode, preferring the category that ranks first.
fn one_per_inode(mut files: Vec<FileEntry>) -> Vec<FileEntry> {
  files.sort_by(|a, b| (a.dev, a.ino, a.category, &a.path).cmp(&(b.dev, b.ino, b.category, &b.path)));
  files.dedup_by(|later, first| later.dev == first.dev && later.ino == first.ino);
  files.sort_by(|a, b| a.path.cmp(&b.path));
  files
}

/// Finds every Cargo target dir under `roots`, lists their files and hashes the shareable
/// files that could have a duplicate. Reads only.
pub async fn measure(roots: &[PathBuf], threads: usize) -> io::Result<Measurement> {
  let mut pool = Pool::new(threads, threads * 4, run);
  let mut m = Measurement::default();

  let mut target_paths = Vec::new();
  for done in pool.run_all(roots.iter().cloned().map(Job::Find).collect()).await {
    if let Done::Found(found, errors) = done {
      target_paths.extend(found);
      m.errors.extend(errors);
    }
  }
  target_paths.sort();
  target_paths.dedup();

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

  let mut seen_inodes = HashSet::new();
  let mut by_size: HashMap<u64, Vec<FileAt>> = HashMap::new();
  for (t, target) in m.targets.iter().enumerate() {
    for (f, file) in target.files.iter().enumerate() {
      if file.category.shareable() && file.len > 0 && seen_inodes.insert((file.dev, file.ino)) {
        by_size.entry(file.len).or_default().push((t, f));
      }
    }
  }

  let hash_jobs: Vec<Job> = by_size
    .into_values()
    .filter(|group| group.len() > 1)
    .flatten()
    .map(|at| Job::Hash {
      at,
      path: m.targets[at.0].files[at.1].path.clone(),
    })
    .collect();
  for done in pool.run_all(hash_jobs).await {
    if let Done::Hashed(at, result) = done {
      match result {
        Ok(hash) => {
          m.hashes.insert(at, hash);
        }
        Err(e) => m.errors.push(e),
      }
    }
  }

  tokio::task::spawn_blocking(move || pool.shutdown())
    .await
    .map_err(io::Error::other)?;
  Ok(m)
}
