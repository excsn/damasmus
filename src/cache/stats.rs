use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

const FILE: &str = "cache-stats.log";

/// What happened to one rustc invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
  Hit,
  Miss,
  /// Not cacheable or the key could not be worked out. The reason is logged with it.
  PassThrough,
  /// A miss where rustc failed, so nothing was stored. Counted as a miss too.
  Failed,
}

impl Event {
  fn code(self) -> char {
    match self {
      Event::Hit => 'H',
      Event::Miss => 'M',
      Event::PassThrough => 'P',
      Event::Failed => 'F',
    }
  }
}

/// Appends one line to the stats log. Lines are short single writes on an `O_APPEND` file,
/// so concurrent rustc invocations do not interleave.
pub fn record(state_dir: &Path, event: Event, crate_name: &str, millis: u128, detail: &str) {
  let line = format!("{} {millis} {crate_name} {detail}\n", event.code());
  let _ = std::fs::create_dir_all(state_dir);
  if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(state_dir.join(FILE)) {
    let _ = file.write_all(line.as_bytes());
  }
}

#[derive(Debug, Default)]
pub struct Totals {
  pub hits: u64,
  pub misses: u64,
  pub passed_through: u64,
  pub failed: u64,
  pub hit_millis: u128,
  pub miss_millis: u128,
  /// Hits served after waiting for another process compiling the same crate.
  pub hits_after_waiting: u64,
  pub reasons: BTreeMap<String, u64>,
}

pub fn totals(state_dir: &Path) -> io::Result<Totals> {
  let text = match std::fs::read_to_string(state_dir.join(FILE)) {
    Ok(text) => text,
    Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
    Err(e) => return Err(e),
  };
  let mut t = Totals::default();
  for line in text.lines() {
    let mut parts = line.splitn(4, ' ');
    let code = parts.next().unwrap_or_default();
    let millis: u128 = parts.next().and_then(|m| m.parse().ok()).unwrap_or(0);
    let _crate_name = parts.next();
    let detail = parts.next().unwrap_or_default();
    match code {
      "H" => {
        t.hits += 1;
        t.hit_millis += millis;
        if detail.trim() == "after waiting" {
          t.hits_after_waiting += 1;
        }
      }
      "M" => {
        t.misses += 1;
        t.miss_millis += millis;
      }
      "P" => {
        t.passed_through += 1;
        *t.reasons.entry(detail.to_string()).or_default() += 1;
      }
      "F" => {
        t.misses += 1;
        t.failed += 1;
        t.miss_millis += millis;
      }
      _ => {}
    }
  }
  Ok(t)
}

pub fn clear(state_dir: &Path) -> io::Result<()> {
  match std::fs::remove_file(state_dir.join(FILE)) {
    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
    _ => Ok(()),
  }
}
