//! Append-only logs in the state dir, kept to two generations: the file itself and the one
//! it replaced, `<name>.1`.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// The size at which a log becomes the previous generation and a new one starts.
pub const LIMIT: u64 = 32 << 20;

/// The generation `path` replaced.
pub fn previous(path: &Path) -> PathBuf {
  let mut name = path.as_os_str().to_os_string();
  name.push(".1");
  PathBuf::from(name)
}

/// Appends `line` to the log at `path`. One short write on an `O_APPEND` file, so concurrent
/// invocations do not interleave. A log that has reached [`LIMIT`] replaces the previous
/// generation.
pub fn append(path: &Path, line: &str) {
  append_up_to(path, line, LIMIT);
}

fn append_up_to(path: &Path, line: &str, limit: u64) {
  if let Some(dir) = path.parent() {
    let _ = std::fs::create_dir_all(dir);
  }
  let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else { return };
  let _ = file.write_all(line.as_bytes());
  let Ok(written) = file.metadata() else { return };
  // Another invocation may have rotated the log since this one opened it. Renaming then
  // would put the new, short log over the full one.
  let still_current = std::fs::metadata(path).is_ok_and(|now| now.ino() == written.ino() && now.dev() == written.dev());
  if written.len() >= limit && still_current {
    let _ = std::fs::rename(path, previous(path));
  }
}

/// Both generations of the log at `path`, oldest first. Empty when there is no log.
pub fn read(path: &Path) -> io::Result<String> {
  let mut text = String::new();
  for generation in [previous(path), path.to_path_buf()] {
    match std::fs::read_to_string(&generation) {
      Ok(part) => text.push_str(&part),
      Err(e) if e.kind() == io::ErrorKind::NotFound => {}
      Err(e) => return Err(e),
    }
  }
  Ok(text)
}

/// Removes both generations of the log at `path`.
pub fn clear(path: &Path) -> io::Result<()> {
  for generation in [previous(path), path.to_path_buf()] {
    match std::fs::remove_file(&generation) {
      Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
      _ => {}
    }
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_log_holds_two_generations_and_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("state/events.log");
    for n in 0..10 {
      append_up_to(&log, &format!("line {n}\n"), 21);
    }
    let on_disk = std::fs::metadata(&log).map_or(0, |m| m.len()) + std::fs::metadata(previous(&log)).unwrap().len();
    assert!(on_disk <= 2 * 21 + 7, "{on_disk} bytes kept");
    let kept = read(&log).unwrap();
    assert!(kept.ends_with("line 8\nline 9\n"), "{kept:?}");
    assert!(!kept.contains("line 0\n"), "{kept:?}");
    let lines: Vec<&str> = kept.lines().collect();
    assert!(lines.windows(2).all(|pair| pair[0] < pair[1]), "oldest first: {lines:?}");
  }

  #[test]
  fn clearing_a_log_removes_both_generations() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("events.log");
    for n in 0..10 {
      append_up_to(&log, &format!("line {n}\n"), 21);
    }
    clear(&log).unwrap();
    assert_eq!(read(&log).unwrap(), "");
    clear(&log).unwrap();
  }
}
