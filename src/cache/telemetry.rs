//! Where each wrapped rustc invocation spent its time, one line per invocation in
//! `telemetry.log`, plus the summary `damasmus cache telemetry` prints from it.
//!
//! A wrapper is one process per invocation, so the digest counters are process globals.

use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FILE: &str = "telemetry.log";

static SERVER_REQUESTS: AtomicU64 = AtomicU64::new(0);
static SERVER_PATHS: AtomicU64 = AtomicU64::new(0);
static SERVER_MICROS: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);
static TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static DIRECT_PATHS: AtomicU64 = AtomicU64::new(0);
static DIRECT_MICROS: AtomicU64 = AtomicU64::new(0);

fn micros(since: Instant) -> u64 {
  u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX)
}

/// One request answered by the server, `paths` long.
pub fn server_answered(paths: usize, started: Instant) {
  SERVER_REQUESTS.fetch_add(1, Ordering::Relaxed);
  SERVER_PATHS.fetch_add(paths as u64, Ordering::Relaxed);
  SERVER_MICROS.fetch_add(micros(started), Ordering::Relaxed);
}

/// One request the server did not answer, so its paths were hashed here.
pub fn server_failed(error: Option<&io::Error>, started: Instant) {
  SERVER_REQUESTS.fetch_add(1, Ordering::Relaxed);
  SERVER_MICROS.fetch_add(micros(started), Ordering::Relaxed);
  FALLBACKS.fetch_add(1, Ordering::Relaxed);
  if error.is_some_and(|e| matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)) {
    TIMEOUTS.fetch_add(1, Ordering::Relaxed);
  }
}

/// One file hashed in this process.
pub fn hashed_here(started: Instant) {
  DIRECT_PATHS.fetch_add(1, Ordering::Relaxed);
  DIRECT_MICROS.fetch_add(micros(started), Ordering::Relaxed);
}

/// How the invocation reached file digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
  Server,
  Local,
  /// Server mode, but no server could be reached.
  Unreachable,
}

impl Mode {
  fn name(self) -> &'static str {
    match self {
      Mode::Server => "server",
      Mode::Local => "local",
      Mode::Unreachable => "unreachable",
    }
  }

  fn parse(text: &str) -> Option<Self> {
    match text {
      "server" => Some(Mode::Server),
      "local" => Some(Mode::Local),
      "unreachable" => Some(Mode::Unreachable),
      _ => None,
    }
  }
}

/// The time one invocation spent in each phase.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Phases {
  /// Working out the key's base: the rustc version and every `--extern` digest.
  pub key: Duration,
  /// Looking the key up and restoring a hit, both tries.
  pub lookup: Duration,
  /// Waiting for another process compiling the same crate.
  pub lock: Duration,
  pub compile: Duration,
  /// Keying the finished compile by its dep-info and storing it.
  pub store: Duration,
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
  /// Seconds since the Unix epoch when the invocation ended.
  pub at: u64,
  /// `H`, `M`, `F` or `P`, as the stats log writes them.
  pub outcome: char,
  pub crate_name: String,
  pub mode: Mode,
  pub total: Duration,
  pub phases: Phases,
  pub server_requests: u64,
  pub server_paths: u64,
  pub server: Duration,
  pub fallbacks: u64,
  pub timeouts: u64,
  pub direct_paths: u64,
  pub direct: Duration,
}

impl Row {
  /// The row for this process: its phases and the digest counters it has gathered.
  pub fn now(outcome: char, crate_name: &str, mode: Mode, total: Duration, phases: Phases) -> Self {
    Row {
      at: SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
      outcome,
      crate_name: crate_name.to_string(),
      mode,
      total,
      phases,
      server_requests: SERVER_REQUESTS.load(Ordering::Relaxed),
      server_paths: SERVER_PATHS.load(Ordering::Relaxed),
      server: Duration::from_micros(SERVER_MICROS.load(Ordering::Relaxed)),
      fallbacks: FALLBACKS.load(Ordering::Relaxed),
      timeouts: TIMEOUTS.load(Ordering::Relaxed),
      direct_paths: DIRECT_PATHS.load(Ordering::Relaxed),
      direct: Duration::from_micros(DIRECT_MICROS.load(Ordering::Relaxed)),
    }
  }

  fn line(&self) -> String {
    let ms = |d: Duration| d.as_millis();
    format!(
      "t={} o={} c={} mode={} total={} key={} lookup={} lock={} compile={} store={} server_req={} server_paths={} server_ms={} fallbacks={} timeouts={} direct_paths={} direct_ms={}\n",
      self.at,
      self.outcome,
      self.crate_name,
      self.mode.name(),
      ms(self.total),
      ms(self.phases.key),
      ms(self.phases.lookup),
      ms(self.phases.lock),
      ms(self.phases.compile),
      ms(self.phases.store),
      self.server_requests,
      self.server_paths,
      ms(self.server),
      self.fallbacks,
      self.timeouts,
      self.direct_paths,
      ms(self.direct),
    )
  }

  fn parse(line: &str) -> Option<Self> {
    let mut fields = std::collections::HashMap::new();
    for pair in line.split_whitespace() {
      let (name, value) = pair.split_once('=')?;
      fields.insert(name, value);
    }
    let number = |name: &str| fields.get(name)?.parse::<u64>().ok();
    let millis = |name: &str| number(name).map(Duration::from_millis);
    Some(Row {
      at: number("t")?,
      outcome: fields.get("o")?.chars().next()?,
      crate_name: (*fields.get("c")?).to_string(),
      mode: Mode::parse(fields.get("mode")?)?,
      total: millis("total")?,
      phases: Phases {
        key: millis("key")?,
        lookup: millis("lookup")?,
        lock: millis("lock")?,
        compile: millis("compile")?,
        store: millis("store")?,
      },
      server_requests: number("server_req")?,
      server_paths: number("server_paths")?,
      server: millis("server_ms")?,
      fallbacks: number("fallbacks")?,
      timeouts: number("timeouts")?,
      direct_paths: number("direct_paths")?,
      direct: millis("direct_ms")?,
    })
  }
}

/// Appends `row` to the log. One short write on an `O_APPEND` file, so concurrent
/// invocations do not interleave.
pub fn record(state_dir: &Path, row: &Row) {
  let _ = std::fs::create_dir_all(state_dir);
  if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(state_dir.join(FILE)) {
    let _ = file.write_all(row.line().as_bytes());
  }
}

/// Every row in the log. A line that does not parse is skipped.
pub fn rows(state_dir: &Path) -> io::Result<Vec<Row>> {
  match std::fs::read_to_string(state_dir.join(FILE)) {
    Ok(text) => Ok(text.lines().filter_map(Row::parse).collect()),
    Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
    Err(e) => Err(e),
  }
}

pub fn clear(state_dir: &Path) -> io::Result<()> {
  match std::fs::remove_file(state_dir.join(FILE)) {
    Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
    _ => Ok(()),
  }
}

/// Which rows a summary covers.
#[derive(Debug, Default, Clone)]
pub struct Filter {
  /// Only rows at or after this many seconds since the epoch.
  pub since: Option<u64>,
  /// Only rows for this crate.
  pub crate_name: Option<String>,
}

impl Filter {
  fn keeps(&self, row: &Row) -> bool {
    self.since.is_none_or(|since| row.at >= since) && self.crate_name.as_deref().is_none_or(|name| row.crate_name == name)
  }
}

/// Total, median, 95th percentile and maximum of one measure across rows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Spread {
  pub total: Duration,
  pub p50: Duration,
  pub p95: Duration,
  pub max: Duration,
}

impl Spread {
  fn of(mut values: Vec<Duration>) -> Self {
    if values.is_empty() {
      return Spread::default();
    }
    values.sort();
    let at = |q: usize| values[((values.len() - 1) * q) / 100];
    Spread {
      total: values.iter().sum(),
      p50: at(50),
      p95: at(95),
      max: *values.last().expect("not empty"),
    }
  }
}

/// What the rows a filter keeps add up to.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Summary {
  pub invocations: u64,
  pub hits: u64,
  pub misses: u64,
  pub passed_through: u64,
  pub unreachable: u64,
  pub total: Spread,
  pub key: Spread,
  pub lookup: Spread,
  pub lock: Spread,
  pub compile: Spread,
  pub store: Spread,
  pub server_requests: u64,
  pub server_paths: u64,
  pub server: Spread,
  pub fallbacks: u64,
  pub timeouts: u64,
  pub direct_paths: u64,
  pub direct: Spread,
  /// The slowest rows by total time, slowest first.
  pub slowest: Vec<Row>,
}

pub fn summary(rows: &[Row], filter: &Filter, slowest: usize) -> Summary {
  let kept: Vec<&Row> = rows.iter().filter(|r| filter.keeps(r)).collect();
  let spread = |f: &dyn Fn(&Row) -> Duration| Spread::of(kept.iter().map(|r| f(r)).collect());
  let count = |f: &dyn Fn(&Row) -> u64| kept.iter().map(|r| f(r)).sum::<u64>();
  let mut by_total: Vec<Row> = kept.iter().map(|r| (*r).clone()).collect();
  by_total.sort_by(|a, b| b.total.cmp(&a.total));
  by_total.truncate(slowest);
  Summary {
    invocations: kept.len() as u64,
    hits: kept.iter().filter(|r| r.outcome == 'H').count() as u64,
    misses: kept.iter().filter(|r| matches!(r.outcome, 'M' | 'F')).count() as u64,
    passed_through: kept.iter().filter(|r| r.outcome == 'P').count() as u64,
    unreachable: kept.iter().filter(|r| r.mode == Mode::Unreachable).count() as u64,
    total: spread(&|r| r.total),
    key: spread(&|r| r.phases.key),
    lookup: spread(&|r| r.phases.lookup),
    lock: spread(&|r| r.phases.lock),
    compile: spread(&|r| r.phases.compile),
    store: spread(&|r| r.phases.store),
    server_requests: count(&|r| r.server_requests),
    server_paths: count(&|r| r.server_paths),
    server: spread(&|r| r.server),
    fallbacks: count(&|r| r.fallbacks),
    timeouts: count(&|r| r.timeouts),
    direct_paths: count(&|r| r.direct_paths),
    direct: spread(&|r| r.direct),
    slowest: by_total,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn row(at: u64, outcome: char, name: &str, total_ms: u64, compile_ms: u64) -> Row {
    Row {
      at,
      outcome,
      crate_name: name.to_string(),
      mode: Mode::Server,
      total: Duration::from_millis(total_ms),
      phases: Phases { compile: Duration::from_millis(compile_ms), ..Phases::default() },
      server_requests: 2,
      server_paths: 40,
      server: Duration::from_millis(3),
      fallbacks: 0,
      timeouts: 0,
      direct_paths: 0,
      direct: Duration::ZERO,
    }
  }

  #[test]
  fn a_recorded_row_reads_back_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let mut written = row(1_700_000_000, 'M', "serde", 1500, 1400);
    written.mode = Mode::Unreachable;
    written.phases.key = Duration::from_millis(12);
    written.fallbacks = 1;
    written.timeouts = 1;
    written.direct_paths = 7;
    written.direct = Duration::from_millis(30);
    record(dir.path(), &written);
    record(dir.path(), &row(1_700_000_001, 'H', "log", 4, 0));
    assert_eq!(rows(dir.path()).unwrap(), vec![written, row(1_700_000_001, 'H', "log", 4, 0)]);
  }

  #[test]
  fn a_line_that_does_not_parse_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(FILE), "garbage\n").unwrap();
    record(dir.path(), &row(1, 'H', "a", 1, 0));
    assert_eq!(rows(dir.path()).unwrap().len(), 1);
  }

  #[test]
  fn the_summary_keeps_what_the_filter_names_and_lists_the_slowest_first() {
    let rows = vec![row(10, 'M', "a", 100, 90), row(20, 'H', "b", 5, 0), row(30, 'M', "a", 900, 880), row(40, 'P', "c", 1, 0)];
    let all = summary(&rows, &Filter::default(), 2);
    assert_eq!((all.invocations, all.hits, all.misses, all.passed_through), (4, 1, 2, 1));
    assert_eq!(all.slowest.iter().map(|r| r.total.as_millis()).collect::<Vec<_>>(), [900, 100]);
    assert_eq!(all.compile.max, Duration::from_millis(880));
    assert_eq!(all.server_paths, 160);
    let recent_a = summary(&rows, &Filter { since: Some(20), crate_name: Some("a".to_string()) }, 5);
    assert_eq!(recent_a.invocations, 1);
    assert_eq!(recent_a.total.total, Duration::from_millis(900));
  }

  #[test]
  fn a_spread_reads_the_median_and_the_95th_percentile_from_the_sorted_values() {
    let spread = Spread::of((1..=100).map(Duration::from_millis).collect());
    assert_eq!((spread.p50, spread.p95, spread.max), (Duration::from_millis(50), Duration::from_millis(95), Duration::from_millis(100)));
    assert_eq!(Spread::of(Vec::new()), Spread::default());
  }
}
