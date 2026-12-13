use c5store::C5Store;
use serde::Deserialize;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// damasmus settings, read from `$DAMASMUS_CONFIG` or `~/.config/damasmus/config.yaml`.
/// Every key is optional. A key the config does not have is an error.
///
/// ```yaml
/// roots: [~/excsn, ~/projects]
/// threads: 8
/// stateDir: ~/Library/Caches/damasmus
/// dedup:
///   minAgeSecs: 600
/// prune:
///   keepBuilds: 8
///   fallbackDays: 14
///   maxSizeGib: 0
///   everyMins: 60
/// cache:
///   storeDir: ~/Library/Caches/damasmus/store
///   budgetGib: 50
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
  pub roots: Vec<String>,
  pub threads: Option<usize>,
  pub state_dir: Option<String>,
  pub dedup: DedupConfig,
  pub prune: PruneConfig,
  pub cache: CacheConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct DedupConfig {
  pub min_age_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct PruneConfig {
  /// The last this many builds in a target dir keep what they compiled and what that needs.
  pub keep_builds: usize,
  /// How many days count as recent where a target dir has fewer recorded builds than
  /// `keepBuilds`.
  pub fallback_days: u64,
  /// A target dir above this size loses what its oldest builds compiled. 0 is no cap.
  pub max_size_gib: u64,
  /// The server prunes the target dirs builds ran in and those under `roots` once this many
  /// minutes have passed since it last did. 0 turns that off.
  pub every_mins: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct CacheConfig {
  pub store_dir: Option<String>,
  pub budget_gib: u64,
  /// Environment variables every key includes, for proc-macros and build tools that read
  /// variables rustc does not record, such as sqlx's `DATABASE_URL`.
  pub key_env: Vec<String>,
  /// Files or directories every key includes by content, relative to the working directory.
  pub key_paths: Vec<String>,
  /// GC compresses an entry no target dir shares once it has gone unused this long.
  pub compress_after_hours: u64,
}

impl Default for DedupConfig {
  fn default() -> Self {
    Self { min_age_secs: 600 }
  }
}

impl Default for PruneConfig {
  fn default() -> Self {
    Self {
      keep_builds: 8,
      fallback_days: 14,
      max_size_gib: 0,
      every_mins: 60,
    }
  }
}

impl Default for CacheConfig {
  fn default() -> Self {
    Self {
      store_dir: None,
      budget_gib: 50,
      key_env: Vec::new(),
      key_paths: Vec::new(),
      compress_after_hours: 24,
    }
  }
}

fn home() -> PathBuf {
  std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// Expands a leading `~/` to the home directory.
pub fn expand(path: &str) -> PathBuf {
  match path.strip_prefix("~/") {
    Some(rest) => home().join(rest),
    None if path == "~" => home(),
    None => PathBuf::from(path),
  }
}

pub fn config_path() -> PathBuf {
  std::env::var_os("DAMASMUS_CONFIG")
    .map(PathBuf::from)
    .unwrap_or_else(|| home().join(".config/damasmus/config.yaml"))
}

fn default_state_dir() -> PathBuf {
  if cfg!(target_os = "macos") {
    home().join("Library/Caches/damasmus")
  } else {
    std::env::var_os("XDG_CACHE_HOME")
      .map(PathBuf::from)
      .unwrap_or_else(|| home().join(".cache"))
      .join("damasmus")
  }
}

impl Config {
  /// Reads the config file. A missing file gives the defaults.
  pub fn load() -> io::Result<Self> {
    let path = config_path();
    if !path.is_file() {
      return Ok(Self::default());
    }
    let (store, _mgr) = c5store::create_c5store(vec![path.clone()], None)
      .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))?;
    store
      .get_into_struct::<Config>("")
      .map_err(|e| io::Error::other(format!("{}: {e}", path.display())))
  }

  pub fn roots(&self) -> Vec<PathBuf> {
    self.roots.iter().map(|r| expand(r)).collect()
  }

  pub fn threads(&self) -> usize {
    self
      .threads
      .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()))
  }

  pub fn state_dir(&self) -> PathBuf {
    std::env::var_os("DAMASMUS_STATE_DIR")
      .map(PathBuf::from)
      .or_else(|| self.state_dir.as_deref().map(expand))
      .unwrap_or_else(default_state_dir)
  }

  pub fn store_dir(&self) -> PathBuf {
    std::env::var_os("DAMASMUS_STORE")
      .map(PathBuf::from)
      .or_else(|| self.cache.store_dir.as_deref().map(expand))
      .unwrap_or_else(|| self.state_dir().join("store"))
  }

  pub fn min_age(&self) -> Duration {
    Duration::from_secs(self.dedup.min_age_secs)
  }

  pub fn prune_fallback(&self) -> Duration {
    Duration::from_secs(self.prune.fallback_days.saturating_mul(24 * 3600))
  }

  /// At least one build is always kept.
  pub fn prune_keep_builds(&self) -> usize {
    self.prune.keep_builds.max(1)
  }

  /// The size cap of a target dir in bytes. `None` when `prune.maxSizeGib` is 0.
  pub fn prune_max_size(&self) -> Option<u64> {
    (self.prune.max_size_gib > 0).then(|| self.prune.max_size_gib.saturating_mul(1 << 30))
  }

  /// How often the server prunes target dirs. `None` when `prune.everyMins` is 0.
  pub fn prune_every(&self) -> Option<Duration> {
    (self.prune.every_mins > 0).then(|| Duration::from_secs(self.prune.every_mins.saturating_mul(60)))
  }

  pub fn compress_after(&self) -> Duration {
    Duration::from_secs(self.cache.compress_after_hours.saturating_mul(3600))
  }

  pub fn budget_bytes(&self) -> u64 {
    self.cache.budget_gib.saturating_mul(1 << 30)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn expand_resolves_the_home_prefix_only() {
    let home = home();
    assert_eq!(expand("~/excsn"), home.join("excsn"));
    assert_eq!(expand("~"), home);
    assert_eq!(expand("/abs/path"), PathBuf::from("/abs/path"));
    assert_eq!(expand("rel/~/x"), PathBuf::from("rel/~/x"));
  }

  #[test]
  fn a_partial_config_file_keeps_the_other_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, "roots: [\"/r1\", \"~/r2\"]\nprune:\n  fallbackDays: 3\n").unwrap();
    let (store, _mgr) = c5store::create_c5store(vec![path], None).unwrap();
    let config: Config = store.get_into_struct("").unwrap();
    assert_eq!(config.roots(), vec![PathBuf::from("/r1"), home().join("r2")]);
    assert_eq!(config.prune.fallback_days, 3);
    assert_eq!(config.prune.keep_builds, 8);
    assert_eq!(config.prune_max_size(), None);
    assert_eq!(config.dedup.min_age_secs, 600);
    assert_eq!(config.cache.budget_gib, 50);
  }

  fn read(text: &str) -> Result<Config, String> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, text).unwrap();
    let (store, _mgr) = c5store::create_c5store(vec![path], None).unwrap();
    store.get_into_struct("").map_err(|e| e.to_string())
  }

  #[test]
  fn every_key_is_camel_case() {
    let config = read(
      "roots: [/r]\nthreads: 3\nstateDir: /s\ndedup:\n  minAgeSecs: 5\nprune:\n  keepBuilds: 4\n  fallbackDays: 3\n  maxSizeGib: 20\n  everyMins: 15\ncache:\n  storeDir: /c\n  budgetGib: 7\n  keyEnv: [DATABASE_URL]\n  keyPaths: [schema]\n  compressAfterHours: 2\n",
    )
    .unwrap();
    assert_eq!(config.threads, Some(3));
    assert_eq!(config.state_dir.as_deref(), Some("/s"));
    assert_eq!(config.dedup.min_age_secs, 5);
    assert_eq!(config.prune.keep_builds, 4);
    assert_eq!(config.prune.fallback_days, 3);
    assert_eq!(config.prune_max_size(), Some(20 << 30));
    assert_eq!(config.prune_every(), Some(Duration::from_secs(15 * 60)));
    assert_eq!(config.cache.store_dir.as_deref(), Some("/c"));
    assert_eq!(config.cache.budget_gib, 7);
    assert_eq!(config.cache.key_env, vec!["DATABASE_URL"]);
    assert_eq!(config.cache.key_paths, vec!["schema"]);
    assert_eq!(config.cache.compress_after_hours, 2);
  }

  #[test]
  fn the_prune_schedule_needs_no_roots_and_is_off_at_zero() {
    assert_eq!(read("threads: 2\n").unwrap().prune_every(), Some(Duration::from_secs(3600)));
    assert_eq!(read("roots: [/r]\nprune:\n  everyMins: 0\n").unwrap().prune_every(), None);
  }

  #[test]
  fn a_key_the_config_does_not_have_is_an_error() {
    for text in ["prune:\n  olderThanDays: 3\n", "state_dir: /s\n", "dedup:\n  min_age_secs: 5\n", "cache:\n  budgetGb: 7\n", "rots: [/r]\n"] {
      assert!(read(text).is_err(), "{text:?} was read without complaint");
    }
  }
}
