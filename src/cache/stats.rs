use std::collections::BTreeMap;
use std::io;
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

/// Appends one line to the stats log.
pub fn record(state_dir: &Path, event: Event, crate_name: &str, millis: u128, detail: &str) {
  super::log::append(&state_dir.join(FILE), &format!("{} {millis} {crate_name} {detail}\n", event.code()));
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

/// What the lines the stats log still holds add up to.
pub fn totals(state_dir: &Path) -> io::Result<Totals> {
  let text = super::log::read(&state_dir.join(FILE))?;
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
  super::log::clear(&state_dir.join(FILE))
}
