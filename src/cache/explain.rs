//! The key inputs of recent misses, kept per crate in `<state>/explain/<package>.<crate>/`, so
//! `damasmus cache explain` can say which input changed between two compiles.

use crate::measure::Digest;

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Misses kept per crate.
const KEPT: usize = 5;

fn label(package: Option<&str>, crate_name: &str) -> String {
  match package {
    Some(package) => format!("{}.{crate_name}", package.replace('-', "_")),
    None => crate_name.to_string(),
  }
}

/// Records the key inputs of one miss and keeps the newest [`KEPT`] for the crate.
pub fn record(state_dir: &Path, package: Option<&str>, crate_name: &str, key: &Digest, inputs: &[String]) -> io::Result<()> {
  let dir = state_dir.join("explain").join(label(package, crate_name));
  std::fs::create_dir_all(&dir)?;
  let previous = records(&dir)?
    .last()
    .and_then(|p| p.file_name()?.to_string_lossy().split('-').next()?.parse::<u128>().ok());
  let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
  let nanos = previous.map_or(now, |p| now.max(p + 1));
  let hex: String = key.iter().take(4).map(|b| format!("{b:02x}")).collect();
  let name = format!("{nanos:024}-{hex}");
  let temp = dir.join(format!(".{name}"));
  std::fs::write(&temp, inputs.join("\n"))?;
  std::fs::rename(&temp, dir.join(&name))?;

  let mut records = records(&dir)?;
  while records.len() > KEPT {
    let _ = std::fs::remove_file(records.remove(0));
  }
  Ok(())
}

/// A crate's recorded misses, oldest first.
fn records(dir: &Path) -> io::Result<Vec<PathBuf>> {
  let mut out: Vec<PathBuf> = std::fs::read_dir(dir)?
    .flatten()
    .map(|e| e.path())
    .filter(|p| p.file_name().is_some_and(|n| !n.to_string_lossy().starts_with('.')))
    .collect();
  out.sort();
  Ok(out)
}

/// The lines only in `old` and the lines only in `new`, each in its own order. A line that
/// appears twice in one and once in the other counts once as changed.
pub fn diff(old: &[String], new: &[String]) -> (Vec<String>, Vec<String>) {
  let mut unmatched_new: Vec<Option<&String>> = new.iter().map(Some).collect();
  let mut removed = Vec::new();
  for line in old {
    match unmatched_new.iter_mut().find(|n| n.is_some_and(|n| n == line)) {
      Some(slot) => *slot = None,
      None => removed.push(line.clone()),
    }
  }
  let added = unmatched_new.into_iter().flatten().cloned().collect();
  (removed, added)
}

/// What changed in one crate's newest miss.
#[derive(Debug)]
pub struct Explanation {
  pub crate_label: String,
  /// The key prefix of the newest miss.
  pub newest: String,
  /// The key prefix of the earlier miss closest to it, with how many earlier misses were kept.
  /// `None` when the crate has missed once.
  pub against: Option<(String, usize)>,
  pub removed: Vec<String>,
  pub added: Vec<String>,
}

fn key_prefix(path: &Path) -> String {
  path
    .file_name()
    .and_then(|n| n.to_string_lossy().rsplit_once('-').map(|(_, k)| k.to_string()))
    .unwrap_or_default()
}

fn read_lines(path: &Path) -> io::Result<Vec<String>> {
  Ok(std::fs::read_to_string(path)?.lines().map(str::to_string).collect())
}

/// Explains the newest miss of every crate whose name or package is `name`, against the
/// earlier miss with the fewest differing inputs.
pub fn explain(state_dir: &Path, name: &str) -> io::Result<Vec<Explanation>> {
  let name = name.replace('-', "_");
  let root = state_dir.join("explain");
  let mut out = Vec::new();
  let Ok(dirs) = std::fs::read_dir(&root) else { return Ok(out) };
  let mut dirs: Vec<PathBuf> = dirs.flatten().map(|e| e.path()).collect();
  dirs.sort();
  for dir in dirs {
    let crate_label = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let matches = crate_label == name || crate_label.split('.').any(|part| part == name);
    if !matches {
      continue;
    }
    let mut records = records(&dir)?;
    let Some(newest_path) = records.pop() else { continue };
    let newest = read_lines(&newest_path)?;
    let mut best: Option<(PathBuf, Vec<String>, Vec<String>)> = None;
    for earlier in &records {
      let (removed, added) = diff(&read_lines(earlier)?, &newest);
      if best.as_ref().is_none_or(|(_, r, a)| removed.len() + added.len() < r.len() + a.len()) {
        best = Some((earlier.clone(), removed, added));
      }
    }
    let (against, removed, added) = match best {
      Some((path, removed, added)) => (Some((key_prefix(&path), records.len())), removed, added),
      None => (None, Vec::new(), Vec::new()),
    };
    out.push(Explanation {
      crate_label,
      newest: key_prefix(&newest_path),
      against,
      removed,
      added,
    });
  }
  Ok(out)
}

#[cfg(test)]
mod tests {
  use super::*;

  fn lines(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_string).collect()
  }

  #[test]
  fn diff_keeps_only_what_differs() {
    let (removed, added) = diff(&lines("a b c b"), &lines("a c b d"));
    assert_eq!(removed, lines("b"));
    assert_eq!(added, lines("d"));
  }

  #[test]
  fn explain_compares_with_the_closest_earlier_miss_and_keeps_five() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    for (i, inputs) in ["a x", "a y", "q r s", "a z", "a w", "a v", "a u"].iter().enumerate() {
      record(state, Some("pkg"), "krate", &[i as u8; 32], &lines(inputs)).unwrap();
    }
    let kept = records(&state.join("explain/pkg.krate")).unwrap();
    assert_eq!(kept.len(), KEPT);

    let explained = explain(state, "krate").unwrap();
    assert_eq!(explained.len(), 1);
    let e = &explained[0];
    assert_eq!(e.newest, "06060606");
    assert_eq!(e.against.as_ref().map(|a| a.1), Some(4));
    assert_eq!((e.removed.len(), e.added.len()), (1, 1), "{e:?}");
    assert_eq!(e.added, lines("u"));
  }
}
