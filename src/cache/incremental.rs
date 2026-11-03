//! rustc's incremental session dirs: `<incremental>/<crate>-<hash>/s-<time>-<random>-<svh>/`
//! beside a `s-<time>-<random>.lock` file. A session is finalized once it has the svh suffix.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// One finalized session dir of a crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
  /// `<incremental>/<crate>-<hash>`.
  pub crate_dir: PathBuf,
  /// `s-<time>-<random>-<svh>`.
  pub name: String,
}

impl Session {
  pub fn path(&self) -> PathBuf {
    self.crate_dir.join(&self.name)
  }

  /// The lock file rustc keeps beside the session: the name without its svh, plus `.lock`.
  pub fn lock_name(&self) -> Option<String> {
    lock_name(&self.name)
  }
}

pub fn lock_name(session: &str) -> Option<String> {
  session.rsplit_once('-').map(|(stem, _)| format!("{stem}.lock"))
}

fn is_finalized(name: &str) -> bool {
  name.starts_with("s-") && !name.ends_with("-working") && name.matches('-').count() == 3
}

/// Every finalized session of `crate_name` under the incremental root.
pub fn sessions(root: &Path, crate_name: &str) -> BTreeSet<PathBuf> {
  let prefix = format!("{crate_name}-");
  let mut out = BTreeSet::new();
  let Ok(dirs) = std::fs::read_dir(root) else { return out };
  for dir in dirs.flatten() {
    let name = dir.file_name().to_string_lossy().into_owned();
    if !name.strip_prefix(&prefix).is_some_and(|hash| !hash.is_empty() && !hash.contains('-')) {
      continue;
    }
    let Ok(entries) = std::fs::read_dir(dir.path()) else { continue };
    for entry in entries.flatten() {
      if is_finalized(&entry.file_name().to_string_lossy()) && entry.path().is_dir() {
        out.insert(entry.path());
      }
    }
  }
  out
}

/// The sessions of one crate before a compile, to find the one the compile finalizes.
pub struct Snapshot {
  root: PathBuf,
  crate_name: String,
  before: BTreeSet<PathBuf>,
}

impl Snapshot {
  pub fn take(root: &Path, crate_name: &str) -> Self {
    Self {
      root: root.to_path_buf(),
      crate_name: crate_name.to_string(),
      before: sessions(root, crate_name),
    }
  }

  /// The one session finalized since the snapshot. `None` when there is none or more than
  /// one, since then it is not known which belongs to this compile.
  pub fn new_session(&self) -> Option<Session> {
    let mut new = sessions(&self.root, &self.crate_name).into_iter().filter(|s| !self.before.contains(s));
    let path = new.next()?;
    if new.next().is_some() {
      return None;
    }
    Some(Session {
      crate_dir: path.parent()?.to_path_buf(),
      name: path.file_name()?.to_string_lossy().into_owned(),
    })
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn the_lock_file_drops_the_svh() {
    assert_eq!(lock_name("s-hnt5k11x6d-1xsttxc-1j2m6jutdkfs1oczlcm0ggq9m").as_deref(), Some("s-hnt5k11x6d-1xsttxc.lock"));
  }

  #[test]
  fn only_the_session_finalized_after_the_snapshot_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("shared-1ab/s-aa-bb-old")).unwrap();
    std::fs::create_dir_all(root.join("shared_more-2cd/s-aa-bb-other")).unwrap();
    let snapshot = Snapshot::take(root, "shared");

    std::fs::create_dir_all(root.join("shared-1ab/s-cc-dd-working")).unwrap();
    assert_eq!(snapshot.new_session(), None, "a working session is not finalized");

    std::fs::rename(root.join("shared-1ab/s-cc-dd-working"), root.join("shared-1ab/s-cc-dd-svh")).unwrap();
    assert_eq!(
      snapshot.new_session(),
      Some(Session { crate_dir: root.join("shared-1ab"), name: "s-cc-dd-svh".to_string() })
    );

    std::fs::create_dir_all(root.join("shared-3ef/s-ee-ff-svh")).unwrap();
    assert_eq!(snapshot.new_session(), None, "two new sessions are ambiguous");
  }
}
