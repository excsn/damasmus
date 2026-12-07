use super::incremental::Session;
use crate::clone;
use crate::measure::Digest;

use std::fs::{self, FileTimes};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Stands in for the build's `--out-dir` inside stored `.d` files and replayed output, so an
/// entry written by one target dir serves another.
pub const OUT_DIR_TOKEN: &[u8] = b"@@DAMASMUS_OUT_DIR@@";
/// Stands in for the profile directory holding `deps/`, which also holds every build
/// script's `OUT_DIR`.
pub const BUILD_ROOT_TOKEN: &[u8] = b"@@DAMASMUS_BUILD_ROOT@@";

/// Stands in for the working directory of a compile whose paths are remapped, so a checkout
/// at another path serves the same entries.
pub const WORKSPACE_TOKEN: &[u8] = b"@@DAMASMUS_WORKSPACE@@";

/// The directories a compile's stored paths are relative to.
#[derive(Debug, Clone, Default)]
pub struct Roots {
  pub out_dir: PathBuf,
  /// The working directory, when rustc was asked to remap it.
  pub workspace: Option<PathBuf>,
}

impl Roots {
  /// Replaces the out-dir, the build root and the workspace with their tokens.
  pub fn to_token(&self, bytes: &[u8]) -> Vec<u8> {
    let bytes = self.to_token_build(bytes);
    match &self.workspace {
      Some(dir) => replace_path(&bytes, dir.as_os_str().as_bytes(), WORKSPACE_TOKEN),
      None => bytes,
    }
  }

  /// Replaces the out-dir and the build root only. Environment variable values keep the
  /// workspace path, since code can embed them.
  pub fn to_token_build(&self, bytes: &[u8]) -> Vec<u8> {
    to_token(bytes, &self.out_dir)
  }

  pub fn from_token(&self, bytes: &[u8]) -> Vec<u8> {
    let bytes = from_token(bytes, &self.out_dir);
    match &self.workspace {
      Some(dir) => replace(&bytes, WORKSPACE_TOKEN, dir.as_os_str().as_bytes()),
      None => bytes,
    }
  }
}

/// The profile directory of a Cargo `deps/` out-dir: `target/debug` for `target/debug/deps`.
pub fn build_root(out_dir: &Path) -> Option<&Path> {
  (out_dir.file_name()? == "deps").then(|| out_dir.parent()).flatten()
}

/// A content-addressed directory of compile results: `<store>/<2 hex>/<64 hex>/` holding the
/// output files, `stdout`, `stderr` and `last-used`.
#[derive(Debug, Clone)]
pub struct Store {
  root: PathBuf,
}

/// One stored compile.
pub struct Entry {
  pub dir: PathBuf,
}

fn hex(key: &Digest) -> String {
  key.iter().map(|b| format!("{b:02x}")).collect()
}

fn replace(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
  if from.is_empty() {
    return haystack.to_vec();
  }
  let mut out = Vec::with_capacity(haystack.len());
  let mut i = 0;
  while i < haystack.len() {
    if haystack[i..].starts_with(from) {
      out.extend_from_slice(to);
      i += from.len();
    } else {
      out.push(haystack[i]);
      i += 1;
    }
  }
  out
}

/// Like [`replace`], but only where `from` ends at a path boundary, so `/w/a` is not found
/// inside `/w/ab`.
fn replace_path(haystack: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
  if from.is_empty() {
    return haystack.to_vec();
  }
  let mut out = Vec::with_capacity(haystack.len());
  let mut i = 0;
  while i < haystack.len() {
    let next = haystack.get(i + from.len()).copied();
    let boundary = next.is_none_or(|b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.'));
    if haystack[i..].starts_with(from) && boundary {
      out.extend_from_slice(to);
      i += from.len();
    } else {
      out.push(haystack[i]);
      i += 1;
    }
  }
  out
}

/// Replaces the build's out-dir, then its build root, with their tokens.
pub fn to_token(bytes: &[u8], out_dir: &Path) -> Vec<u8> {
  let bytes = replace(bytes, out_dir.as_os_str().as_bytes(), OUT_DIR_TOKEN);
  match build_root(out_dir) {
    Some(root) => replace(&bytes, root.as_os_str().as_bytes(), BUILD_ROOT_TOKEN),
    None => bytes,
  }
}

/// Replaces the tokens with this build's out-dir and build root.
pub fn from_token(bytes: &[u8], out_dir: &Path) -> Vec<u8> {
  let bytes = replace(bytes, OUT_DIR_TOKEN, out_dir.as_os_str().as_bytes());
  match build_root(out_dir) {
    Some(root) => replace(&bytes, BUILD_ROOT_TOKEN, root.as_os_str().as_bytes()),
    None => bytes,
  }
}

impl Store {
  pub fn new(root: PathBuf) -> Self {
    Self { root }
  }

  pub fn root(&self) -> &Path {
    &self.root
  }

  pub fn entry_dir(&self, key: &Digest) -> PathBuf {
    let hex = hex(key);
    self.root.join(&hex[..2]).join(&hex)
  }

  /// The entry for `key` if it holds every file in `names`, marked as used now.
  pub fn get(&self, key: &Digest, names: &[String]) -> Option<Entry> {
    let dir = self.entry_dir(key);
    if !holds(&dir, names) {
      return None;
    }
    if let Ok(file) = fs::File::create(dir.join("last-used")) {
      let _ = file.set_times(FileTimes::new().set_modified(SystemTime::now()));
    }
    Some(Entry { dir })
  }

  /// Stores a finished compile. `names` are files in `out_dir`; the `.d` file and the
  /// captured output are stored with the out-dir replaced by the token. `session` is the
  /// incremental session the compile finalized, stored under `incremental/`. An entry already
  /// there with every output stays and this one is dropped. One missing an output is replaced.
  pub fn put(
    &self,
    key: &Digest,
    roots: &Roots,
    names: &[String],
    stdout: &[u8],
    stderr: &[u8],
    session: Option<&Session>,
  ) -> io::Result<()> {
    let out_dir = &roots.out_dir;
    let tmp_root = self.root.join("tmp");
    fs::create_dir_all(&tmp_root)?;
    let temp = tmp_root.join(format!("{}.{}", hex(key), std::process::id()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir(&temp)?;

    let result = (|| {
      for name in names {
        let src = out_dir.join(name);
        if name.ends_with(".d") {
          fs::write(temp.join(name), roots.to_token(&fs::read(&src)?))?;
        } else {
          clone::clone_or_copy(&src, &temp.join(name))?;
        }
      }
      fs::write(temp.join("stdout"), roots.to_token(stdout))?;
      fs::write(temp.join("stderr"), roots.to_token(stderr))?;
      if let Some(session) = session {
        let crate_dir = session.crate_dir.file_name().ok_or_else(|| io::Error::other("session has no crate dir"))?;
        let dest = temp.join("incremental").join(crate_dir);
        fs::create_dir_all(&dest)?;
        clone::clone_tree(&session.path(), &dest.join(&session.name))?;
        if let Some(lock) = session.lock_name() {
          fs::File::create(dest.join(lock))?;
        }
      }
      fs::File::create(temp.join("last-used"))?;

      let dest = self.entry_dir(key);
      fs::create_dir_all(dest.parent().expect("entry dirs have a parent"))?;
      match fs::rename(&temp, &dest) {
        Ok(()) => Ok(()),
        Err(_) if holds(&dest, names) => Ok(()),
        Err(_) if dest.is_dir() => {
          fs::remove_dir_all(&dest)?;
          match fs::rename(&temp, &dest) {
            Err(e) if !holds(&dest, names) => Err(e),
            _ => Ok(()),
          }
        }
        Err(e) => Err(e),
      }
    })();
    let _ = fs::remove_dir_all(&temp);
    result
  }

  /// Takes the in-flight lock for a manifest key, waiting while another process holds it. The
  /// lock is released when the returned file is dropped or the process exits.
  pub fn lock(&self, manifest: &Digest) -> io::Result<fs::File> {
    use std::os::unix::fs::MetadataExt;
    let dir = self.root.join("locks");
    fs::create_dir_all(&dir)?;
    let path = dir.join(hex(manifest));
    loop {
      let file = crate::flock::open(&path)?;
      crate::flock::exclusive(&file)?;
      // GC removes lock files nothing holds. One it removed while this waited is no longer
      // the file other compiles open, so the lock is taken again on the one that is.
      let ours = file.metadata()?;
      if fs::metadata(&path).is_ok_and(|now| now.ino() == ours.ino() && now.dev() == ours.dev()) {
        return Ok(file);
      }
    }
  }

  fn manifest_path(&self, key: &Digest) -> PathBuf {
    let hex = hex(key);
    self.root.join("manifests").join(&hex[..2]).join(hex)
  }

  /// The files and environment variable names the last compile under this manifest key read,
  /// with paths under the build root moved to this build's. Marks the manifest as used now.
  pub fn manifest(&self, key: &Digest, roots: &Roots) -> Option<(Vec<PathBuf>, Vec<String>)> {
    let path = self.manifest_path(key);
    let bytes = roots.from_token(&fs::read(&path).ok()?);
    if let Ok(file) = fs::File::options().write(true).open(&path) {
      let _ = file.set_modified(SystemTime::now());
    }
    let mut files = Vec::new();
    let mut env = Vec::new();
    for line in bytes.split(|&b| b == b'\n') {
      match line.split_first() {
        Some((b'F', rest)) => files.push(PathBuf::from(std::ffi::OsStr::from_bytes(rest.get(1..)?))),
        Some((b'E', rest)) => env.push(String::from_utf8(rest.get(1..)?.to_vec()).ok()?),
        _ => {}
      }
    }
    Some((files, env))
  }

  /// Records what a compile read, so the next lookup can skip the dep-info pass.
  pub fn put_manifest(&self, key: &Digest, roots: &Roots, files: &[PathBuf], env: &[String]) -> io::Result<()> {
    let mut out = Vec::new();
    for file in files {
      let bytes = file.as_os_str().as_bytes();
      if bytes.contains(&b'\n') {
        return Ok(());
      }
      out.extend_from_slice(b"F\t");
      out.extend_from_slice(bytes);
      out.push(b'\n');
    }
    for name in env {
      out.extend_from_slice(b"E\t");
      out.extend_from_slice(name.as_bytes());
      out.push(b'\n');
    }
    let path = self.manifest_path(key);
    fs::create_dir_all(path.parent().expect("manifests have a parent"))?;
    let temp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&temp, roots.to_token(&out))?;
    fs::rename(&temp, &path)
  }

  /// Every entry with its size in bytes and last use, for garbage collection.
  pub fn entries(&self) -> io::Result<Vec<(PathBuf, u64, SystemTime)>> {
    let mut out = Vec::new();
    let Ok(shards) = fs::read_dir(&self.root) else { return Ok(out) };
    for shard in shards.flatten() {
      if shard.file_name().len() != 2 || !shard.file_type()?.is_dir() {
        continue;
      }
      for entry in fs::read_dir(shard.path())?.flatten() {
        let dir = entry.path();
        let size = tree_size(&dir);
        let used = fs::metadata(dir.join("last-used"))
          .and_then(|m| m.modified())
          .unwrap_or(SystemTime::UNIX_EPOCH);
        out.push((dir, size, used));
      }
    }
    Ok(out)
  }

  /// The entries' bytes no clone in a target dir shares: what deleting them would free.
  /// `None` when the platform cannot say.
  pub fn unshared_bytes(&self) -> io::Result<Option<u64>> {
    let mut total = 0;
    for (dir, _, _) in self.entries()? {
      match tree_private_size(&dir) {
        Some(bytes) => total += bytes,
        None => return Ok(None),
      }
    }
    Ok(Some(total))
  }

  /// Compresses the stored files no target dir shares in entries unused for at least
  /// `compress_after`, then removes the least recently used entries until the store holds at
  /// most `budget` bytes. Then removes what no entry it kept can use: manifests last used
  /// before the oldest of them, lock files nothing holds and directories an interrupted
  /// [`Store::put`] left.
  pub fn gc(&self, budget: u64, compress_after: Duration) -> io::Result<GcReport> {
    let mut report = GcReport::default();
    let now = SystemTime::now();
    for (dir, _, used) in self.entries()? {
      if now.duration_since(used).unwrap_or_default() >= compress_after {
        compact_tree(&dir, &mut report);
      }
    }
    let mut entries = self.entries()?;
    let mut total: u64 = entries.iter().map(|e| e.1).sum();
    entries.sort_by_key(|e| e.2);
    let mut oldest_kept = None;
    for (dir, size, used) in entries {
      if total > budget && fs::remove_dir_all(&dir).is_ok() {
        total -= size;
        report.removed_entries += 1;
        report.removed_bytes += size;
      } else if oldest_kept.is_none() {
        oldest_kept = Some(used);
      }
    }
    self.sweep_manifests(oldest_kept.unwrap_or(now), &mut report);
    self.sweep_locks(now, &mut report);
    self.sweep_tmp(now, &mut report);
    Ok(report)
  }

  /// Removes the manifests last used more than [`MANIFEST_SLACK`] before `oldest_kept`, the
  /// last use of the oldest entry GC kept. A hit reads its manifest just before it marks its
  /// entry, so such a manifest leads to no entry that is still there.
  fn sweep_manifests(&self, oldest_kept: SystemTime, report: &mut GcReport) {
    let root = self.root.join("manifests");
    let marker = root.join(TRACKED_SINCE);
    let Ok(tracked_since) = fs::metadata(&marker).and_then(|m| m.modified()) else {
      if root.is_dir() {
        let _ = fs::File::create(&marker);
      }
      return;
    };
    let Some(cutoff) = oldest_kept.checked_sub(MANIFEST_SLACK) else { return };
    for shard in fs::read_dir(&root).into_iter().flatten().flatten() {
      for manifest in fs::read_dir(shard.path()).into_iter().flatten().flatten() {
        let Ok(written) = manifest.metadata().and_then(|m| m.modified()) else { continue };
        if written.max(tracked_since) < cutoff && fs::remove_file(manifest.path()).is_ok() {
          report.removed_manifests += 1;
        }
      }
    }
  }

  /// Removes the lock files older than [`STALE_AFTER`] that no compile holds or waits behind.
  fn sweep_locks(&self, now: SystemTime, report: &mut GcReport) {
    for lock in fs::read_dir(self.root.join("locks")).into_iter().flatten().flatten() {
      if !older_than(&lock, now, STALE_AFTER) {
        continue;
      }
      let Ok(file) = fs::File::options().write(true).open(lock.path()) else { continue };
      if crate::flock::try_exclusive(&file) && fs::remove_file(lock.path()).is_ok() {
        report.removed_locks += 1;
      }
    }
  }

  /// Removes the directories under `tmp/` older than [`STALE_AFTER`], which a `put` that was
  /// killed left behind.
  fn sweep_tmp(&self, now: SystemTime, report: &mut GcReport) {
    for temp in fs::read_dir(self.root.join("tmp")).into_iter().flatten().flatten() {
      if older_than(&temp, now, STALE_AFTER) && fs::remove_dir_all(temp.path()).is_ok() {
        report.removed_temps += 1;
      }
    }
  }
}

/// How long a lock file or a `tmp/` directory goes untouched before GC takes it for left behind.
const STALE_AFTER: Duration = Duration::from_secs(3600);

/// How far before the oldest kept entry's last use a manifest's own has to be for GC to
/// remove it.
const MANIFEST_SLACK: Duration = Duration::from_secs(3600);

/// A file in `manifests/` whose modification time is when reads began to mark manifests as
/// used. A manifest written before that counts as used then: its own time says only when a
/// compile last wrote it.
const TRACKED_SINCE: &str = "tracked-since";

fn older_than(entry: &fs::DirEntry, now: SystemTime, age: Duration) -> bool {
  entry
    .metadata()
    .and_then(|m| m.modified())
    .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|elapsed| elapsed >= age))
}

/// Whether an entry dir holds every output in `names` and the captured output.
fn holds(dir: &Path, names: &[String]) -> bool {
  names.iter().all(|name| stored(dir, name).is_some()) && dir.join("stderr").is_file()
}

/// What one [`Store::gc`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GcReport {
  pub compressed_files: usize,
  /// Bytes compression took off the files it compressed.
  pub compressed_saved: u64,
  pub removed_entries: usize,
  pub removed_bytes: u64,
  pub removed_manifests: usize,
  pub removed_locks: usize,
  /// Directories an interrupted [`Store::put`] left in `tmp/`.
  pub removed_temps: usize,
}

/// The suffix of a stored file compressed with zstd.
const COMPRESSED: &str = ".zst";

/// Files smaller than this stay as they are: compressing them saves at most a block.
const COMPRESS_MIN: u64 = 4096;

/// The stored copy of `name` in an entry dir, compressed or not.
fn stored(dir: &Path, name: &str) -> Option<PathBuf> {
  let plain = dir.join(name);
  if plain.is_file() {
    return Some(plain);
  }
  let packed = dir.join(format!("{name}{COMPRESSED}"));
  packed.is_file().then_some(packed)
}

/// Clones a stored file to `dst`. A compressed file is first expanded back into a plain file
/// in the store, so the store copy and `dst` share blocks and the next hit is a plain clone.
fn unpack(src: &Path, dst: &Path) -> io::Result<()> {
  let plain = match src.to_string_lossy().strip_suffix(COMPRESSED) {
    Some(stem) => expand(src, Path::new(stem))?,
    None => src.to_path_buf(),
  };
  clone::clone_or_copy(&plain, dst)
}

/// Decompresses `packed` into `plain` beside it and removes `packed`. Another process may
/// have expanded it first, in which case its plain file is used.
fn expand(packed: &Path, plain: &Path) -> io::Result<PathBuf> {
  let mut temp_name = plain.file_name().unwrap_or_default().to_os_string();
  temp_name.push(format!(".expand{}", std::process::id()));
  let temp = plain.with_file_name(temp_name);
  let result = (|| {
    let mut reader = fs::File::open(packed)?;
    let mut writer = fs::File::options().write(true).create_new(true).open(&temp)?;
    zstd::stream::copy_decode(&mut reader, &mut writer)?;
    writer.set_permissions(reader.metadata()?.permissions())?;
    fs::rename(&temp, plain)?;
    let _ = fs::remove_file(packed);
    Ok(plain.to_path_buf())
  })();
  if result.is_err() {
    let _ = fs::remove_file(&temp);
    if plain.is_file() {
      return Ok(plain.to_path_buf());
    }
  }
  result
}

/// Reads a restored file once so its pages are cached. A new clone starts with none. Reading
/// it in large blocks costs a fraction of what the page faults of a later mmap do.
fn warm(mut file: fs::File) {
  use std::io::Read;
  let mut buf = vec![0u8; 8 << 20];
  while matches!(file.read(&mut buf), Ok(n) if n > 0) {}
}

/// [`unpack`] for every file under `src`, with compressed files losing their suffix. The
/// listing is read whole first, since expanding adds files to `src` that a live listing returns.
fn unpack_tree(src: &Path, dst: &Path) -> io::Result<()> {
  fs::create_dir(dst)?;
  let entries = fs::read_dir(src)?.collect::<io::Result<Vec<_>>>()?;
  for entry in entries {
    let name = entry.file_name().to_string_lossy().into_owned();
    if entry.file_type()?.is_dir() {
      unpack_tree(&entry.path(), &dst.join(&name))?;
    } else {
      unpack(&entry.path(), &dst.join(name.strip_suffix(COMPRESSED).unwrap_or(&name)))?;
    }
  }
  Ok(())
}

/// Compresses the files under an entry dir that no target dir shares. A file still shared
/// costs nothing extra and stays a clone. Captured output, dep-info and markers stay plain.
fn compact_tree(dir: &Path, report: &mut GcReport) {
  let Ok(entries) = fs::read_dir(dir) else { return };
  let entries: Vec<_> = entries.flatten().collect();
  for entry in entries {
    let path = entry.path();
    if entry.file_type().is_ok_and(|t| t.is_dir()) {
      compact_tree(&path, report);
      continue;
    }
    let name = entry.file_name().to_string_lossy().into_owned();
    if name.ends_with(COMPRESSED) || name.ends_with(".d") || matches!(name.as_str(), "stdout" | "stderr" | "last-used") {
      continue;
    }
    let Ok(len) = entry.metadata().map(|m| m.len()) else { continue };
    if len < COMPRESS_MIN {
      continue;
    }
    let Ok(Some(private)) = crate::space::private_size(&path) else { continue };
    if private < len / 2 {
      continue;
    }
    if let Ok(packed) = compress(&path) {
      report.compressed_files += 1;
      report.compressed_saved += len.saturating_sub(packed);
    }
  }
}

/// Replaces `path` with `path.zst`. Returns the compressed size.
fn compress(path: &Path) -> io::Result<u64> {
  let mut packed_name = path.file_name().unwrap_or_default().to_os_string();
  packed_name.push(COMPRESSED);
  let packed = path.with_file_name(&packed_name);
  let temp = path.with_file_name({
    let mut t = packed_name.clone();
    t.push(format!(".tmp{}", std::process::id()));
    t
  });
  let result = (|| {
    let mut reader = fs::File::open(path)?;
    let writer = fs::File::options().write(true).create_new(true).open(&temp)?;
    writer.set_permissions(reader.metadata()?.permissions())?;
    let mut encoder = zstd::stream::Encoder::new(writer, 3)?;
    io::copy(&mut reader, &mut encoder)?;
    encoder.finish()?.sync_all()?;
    fs::rename(&temp, &packed)?;
    fs::remove_file(path)?;
    Ok(fs::metadata(&packed)?.len())
  })();
  if result.is_err() {
    let _ = fs::remove_file(&temp);
  }
  result
}

/// Bytes of every file under `dir` no clone shares, or `None` when the platform cannot say.
fn tree_private_size(dir: &Path) -> Option<u64> {
  let Ok(entries) = fs::read_dir(dir) else { return Some(0) };
  let mut total = 0;
  for entry in entries.flatten() {
    total += match entry.file_type() {
      Ok(t) if t.is_dir() => tree_private_size(&entry.path())?,
      _ => crate::space::private_size(&entry.path()).ok().flatten()?,
    };
  }
  Some(total)
}

fn tree_size(dir: &Path) -> u64 {
  let Ok(entries) = fs::read_dir(dir) else { return 0 };
  entries
    .flatten()
    .map(|entry| match entry.file_type() {
      Ok(t) if t.is_dir() => tree_size(&entry.path()),
      _ => entry.metadata().map_or(0, |m| m.len()),
    })
    .sum()
}

impl Entry {
  /// Replaces the crate's incremental dir under `incremental_root` with the session stored
  /// with this entry. `Ok(false)` when the entry holds none. A failed restore removes the
  /// crate's incremental dir, which rustc treats as no previous session.
  pub fn restore_incremental(&self, incremental_root: &Path) -> io::Result<bool> {
    let stored = self.dir.join("incremental");
    let Ok(mut crates) = fs::read_dir(&stored) else { return Ok(false) };
    let Some(crate_dir) = crates.next().transpose()? else { return Ok(false) };
    let dest = incremental_root.join(crate_dir.file_name());
    match fs::remove_dir_all(&dest) {
      Ok(()) => {}
      Err(e) if e.kind() == io::ErrorKind::NotFound => {}
      Err(e) => return Err(e),
    }
    fs::create_dir_all(incremental_root)?;
    let result = unpack_tree(&crate_dir.path(), &dest);
    if result.is_err() {
      let _ = fs::remove_dir_all(&dest);
    }
    result.map(|()| true)
  }

  /// Writes the entry's outputs into `out_dir` with this build's out-dir restored, each one
  /// renamed into place, with a modification time of now.
  pub fn restore(&self, roots: &Roots, names: &[String]) -> io::Result<()> {
    let out_dir = &roots.out_dir;
    let now = SystemTime::now();
    for name in names {
      let src = stored(&self.dir, name).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, name.clone()))?;
      let dest = out_dir.join(name);
      let mut temp_name = dest.file_name().unwrap_or_default().to_os_string();
      temp_name.push(format!(".damasmus-{}", std::process::id()));
      let temp = dest.with_file_name(temp_name);
      let _ = fs::remove_file(&temp);
      let result = (|| {
        if name.ends_with(".d") {
          fs::write(&temp, roots.from_token(&fs::read(&src)?))?;
        } else {
          unpack(&src, &temp)?;
          let file = fs::File::options().read(true).write(true).open(&temp)?;
          file.set_times(FileTimes::new().set_accessed(now).set_modified(now))?;
          if name.ends_with(".rlib") {
            warm(file);
          }
        }
        fs::rename(&temp, &dest)
      })();
      if result.is_err() {
        let _ = fs::remove_file(&temp);
      }
      result?;
    }
    Ok(())
  }

  /// The entry's uncompressed copy of `name`, which a restore leaves behind.
  pub fn plain(&self, name: &str) -> Option<PathBuf> {
    let path = self.dir.join(name);
    path.is_file().then_some(path)
  }

  pub fn stdout(&self, roots: &Roots) -> io::Result<Vec<u8>> {
    Ok(roots.from_token(&fs::read(self.dir.join("stdout"))?))
  }

  pub fn stderr(&self, roots: &Roots) -> io::Result<Vec<u8>> {
    Ok(roots.from_token(&fs::read(self.dir.join("stderr"))?))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_out_dir_round_trips_through_the_token() {
    let a = Path::new("/p1/target/debug/deps");
    let b = Path::new("/p2/t/deps");
    let text = b"/p1/target/debug/deps/libx-1.rmeta: src/lib.rs\n";
    let stored = to_token(text, a);
    assert_eq!(stored, b"@@DAMASMUS_OUT_DIR@@/libx-1.rmeta: src/lib.rs\n");
    assert_eq!(from_token(&stored, b), b"/p2/t/deps/libx-1.rmeta: src/lib.rs\n");
  }

  #[test]
  fn the_workspace_token_matches_whole_path_components_only() {
    let roots = Roots { out_dir: PathBuf::from("/w/a/target/debug/deps"), workspace: Some(PathBuf::from("/w/a")) };
    assert_eq!(
      roots.to_token(b"/w/a/src/lib.rs /w/ab/x /w/a /w/a/target/debug/build/x/out/gen.rs"),
      b"@@DAMASMUS_WORKSPACE@@/src/lib.rs /w/ab/x @@DAMASMUS_WORKSPACE@@ @@DAMASMUS_BUILD_ROOT@@/build/x/out/gen.rs"
    );
    let other = Roots { out_dir: PathBuf::from("/v/target/debug/deps"), workspace: Some(PathBuf::from("/v/b")) };
    assert_eq!(other.from_token(b"@@DAMASMUS_WORKSPACE@@/src/lib.rs"), b"/v/b/src/lib.rs");
    assert_eq!(roots.to_token_build(b"/w/a/src/lib.rs"), b"/w/a/src/lib.rs");
  }

  #[test]
  fn put_then_get_then_restore_into_another_out_dir() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let first = dir.path().join("p1/deps");
    let second = dir.path().join("p2/deps");
    fs::create_dir_all(&first).unwrap();
    fs::create_dir_all(&second).unwrap();
    fs::write(first.join("libx-1.rlib"), b"rlib bytes").unwrap();
    fs::write(first.join("x-1.d"), format!("{}/libx-1.rlib: src/lib.rs\n", first.display())).unwrap();

    let names = vec!["libx-1.rlib".to_string(), "x-1.d".to_string()];
    let key = [7u8; 32];
    assert!(store.get(&key, &names).is_none());
    let first_roots = Roots { out_dir: first.clone(), workspace: None };
    let second_roots = Roots { out_dir: second.clone(), workspace: None };
    store.put(&key, &first_roots, &names, b"", format!("warning in {}", first.display()).as_bytes(), None).unwrap();

    let entry = store.get(&key, &names).unwrap();
    entry.restore(&second_roots, &names).unwrap();
    assert_eq!(fs::read(second.join("libx-1.rlib")).unwrap(), b"rlib bytes");
    assert_eq!(
      fs::read_to_string(second.join("x-1.d")).unwrap(),
      format!("{}/libx-1.rlib: src/lib.rs\n", second.display())
    );
    assert_eq!(entry.stderr(&second_roots).unwrap(), format!("warning in {}", second.display()).as_bytes());
  }

  #[test]
  fn an_entry_size_counts_the_files_in_its_subdirectories() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let entry = store.entry_dir(&[9; 32]);
    fs::create_dir_all(entry.join("incremental/x-1/s-a")).unwrap();
    fs::write(entry.join("libx.rlib"), vec![0u8; 100]).unwrap();
    fs::write(entry.join("incremental/x-1/s-a/dep-graph.bin"), vec![0u8; 1000]).unwrap();
    let entries = store.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].1, 1100);
  }

  #[test]
  fn gc_removes_least_recently_used_entries_first() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("a.rlib"), vec![0u8; 1000]).unwrap();
    let names = vec!["a.rlib".to_string()];
    for k in 0..3u8 {
      store.put(&[k; 32], &Roots { out_dir: out.clone(), workspace: None }, &names, b"", b"", None).unwrap();
      let used = SystemTime::now() - std::time::Duration::from_secs(1000 - k as u64 * 100);
      let file = fs::File::options().write(true).open(store.entry_dir(&[k; 32]).join("last-used")).unwrap();
      file.set_times(FileTimes::new().set_modified(used)).unwrap();
    }

    let report = store.gc(2000, Duration::MAX).unwrap();
    assert_eq!(report.removed_entries, 1);
    assert!(!store.entry_dir(&[0; 32]).exists(), "the oldest entry goes first");
    assert!(store.entry_dir(&[2; 32]).exists());
  }

  fn backdate(path: &Path, seconds: u64) {
    let when = SystemTime::now() - Duration::from_secs(seconds);
    fs::File::open(path).unwrap().set_times(FileTimes::new().set_modified(when)).unwrap();
  }

  /// A store with an out-dir holding one 1000-byte output, `a.rlib`.
  fn store_with_output() -> (tempfile::TempDir, Store, Roots, Vec<String>) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join("store"));
    let out = dir.path().join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("a.rlib"), vec![0u8; 1000]).unwrap();
    (dir, store, Roots { out_dir: out, workspace: None }, vec!["a.rlib".to_string()])
  }

  #[test]
  fn gc_removes_lock_files_nothing_holds_and_keeps_a_held_one() {
    let (_dir, store, _, _) = store_with_output();
    let held = store.lock(&[1; 32]).unwrap();
    drop(store.lock(&[2; 32]).unwrap());
    let locks = store.root().join("locks");
    backdate(&locks.join(hex(&[1; 32])), 7200);
    backdate(&locks.join(hex(&[2; 32])), 7200);
    drop(store.lock(&[3; 32]).unwrap());

    store.gc(u64::MAX, Duration::MAX).unwrap();
    assert!(locks.join(hex(&[1; 32])).exists(), "a compile is waiting behind this one");
    assert!(!locks.join(hex(&[2; 32])).exists());
    assert!(locks.join(hex(&[3; 32])).exists(), "a lock file just created may be about to be taken");
    drop(held);
  }

  #[test]
  fn gc_removes_what_an_interrupted_put_left_in_tmp() {
    let (_dir, store, _, _) = store_with_output();
    let tmp = store.root().join("tmp");
    let stale = tmp.join(format!("{}.4242", hex(&[3; 32])));
    let recent = tmp.join(format!("{}.4243", hex(&[4; 32])));
    for dir in [&stale, &recent] {
      fs::create_dir_all(dir).unwrap();
      fs::write(dir.join("a.rlib"), b"partial").unwrap();
    }
    backdate(&stale, 7200);

    store.gc(u64::MAX, Duration::MAX).unwrap();
    assert!(!stale.exists());
    assert!(recent.exists(), "a put may still be writing it");
  }

  #[test]
  fn gc_removes_manifests_last_used_before_every_entry_it_keeps() {
    let (_dir, store, roots, names) = store_with_output();
    let sources = [PathBuf::from("src/lib.rs")];
    store.put(&[1; 32], &roots, &names, b"", b"", None).unwrap();
    store.put_manifest(&[11; 32], &roots, &sources, &[]).unwrap();
    store.put(&[2; 32], &roots, &names, b"", b"", None).unwrap();
    store.put_manifest(&[12; 32], &roots, &sources, &[]).unwrap();
    backdate(&store.entry_dir(&[1; 32]).join("last-used"), 2 * 24 * 3600);
    backdate(&store.manifest_path(&[11; 32]), 2 * 24 * 3600);
    let tracked_since = store.root().join("manifests/tracked-since");
    fs::write(&tracked_since, b"").unwrap();
    backdate(&tracked_since, 30 * 24 * 3600);

    let report = store.gc(1500, Duration::MAX).unwrap();
    assert_eq!(report.removed_entries, 1);
    assert!(store.manifest(&[11; 32], &roots).is_none(), "its last use is older than the oldest entry kept");
    assert!(store.manifest(&[12; 32], &roots).is_some());
  }

  #[test]
  fn gc_keeps_manifests_whose_use_was_not_tracked_yet() {
    let (_dir, store, roots, names) = store_with_output();
    let sources = [PathBuf::from("src/lib.rs")];
    store.put(&[1; 32], &roots, &names, b"", b"", None).unwrap();
    store.put_manifest(&[11; 32], &roots, &sources, &[]).unwrap();
    backdate(&store.manifest_path(&[11; 32]), 2 * 24 * 3600);

    store.gc(u64::MAX, Duration::MAX).unwrap();
    assert!(store.manifest(&[11; 32], &roots).is_some(), "a store older than use tracking has manifests with old times that are in use");
  }

  #[test]
  fn putting_an_entry_again_restores_an_output_it_lost() {
    let (_dir, store, roots, names) = store_with_output();
    let key = [5u8; 32];
    store.put(&key, &roots, &names, b"", b"", None).unwrap();
    fs::remove_file(store.entry_dir(&key).join("a.rlib")).unwrap();
    assert!(store.get(&key, &names).is_none());

    store.put(&key, &roots, &names, b"", b"", None).unwrap();
    assert!(store.get(&key, &names).is_some());
  }

  #[test]
  fn putting_a_complete_entry_again_keeps_the_first() {
    let (_dir, store, roots, names) = store_with_output();
    let key = [6u8; 32];
    store.put(&key, &roots, &names, b"", b"first", None).unwrap();
    store.put(&key, &roots, &names, b"", b"second", None).unwrap();
    assert_eq!(store.get(&key, &names).unwrap().stderr(&roots).unwrap(), b"first");
  }

  #[test]
  fn a_compressed_session_restores_every_file() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session");
    fs::create_dir(&session).unwrap();
    for i in 0..300 {
      let file = session.join(format!("{i:03}.o"));
      fs::write(&file, vec![i as u8; 8192]).unwrap();
      compress(&file).unwrap();
    }

    let restored = dir.path().join("restored");
    unpack_tree(&session, &restored).unwrap();
    assert_eq!(fs::read_dir(&restored).unwrap().count(), 300);
    assert_eq!(fs::read(restored.join("123.o")).unwrap(), vec![123u8; 8192]);
  }
}
