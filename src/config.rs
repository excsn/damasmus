use c5store::C5Store;
use serde::Deserialize;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

/// damasmus settings, read from `$DAMASMUS_CONFIG` or `~/.config/damasmus/config.yaml`.
/// Every key is optional.
///
/// ```yaml
/// roots: [~/excsn, ~/projects]
/// threads: 8
/// state_dir: ~/Library/Caches/damasmus
/// dedup:
///   min_age_secs: 600
/// prune:
///   older_than_days: 14
/// cache:
///   store_dir: ~/Library/Caches/damasmus/store
///   budget_gib: 50
/// ```
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Config {
  pub roots: Vec<String>,
  pub threads: Option<usize>,
  pub state_dir: Option<String>,
  pub dedup: DedupConfig,
  pub prune: PruneConfig,
  pub cache: CacheConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct DedupConfig {
  pub min_age_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PruneConfig {
  pub older_than_days: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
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
    Self { older_than_days: 14 }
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

  pub fn prune_older_than(&self) -> Duration {
    Duration::from_secs(self.prune.older_than_days * 24 * 3600)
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
    std::fs::write(&path, "roots: [\"/r1\", \"~/r2\"]\nprune:\n  older_than_days: 3\n").unwrap();
    let (store, _mgr) = c5store::create_c5store(vec![path], None).unwrap();
    let config: Config = store.get_into_struct("").unwrap();
    assert_eq!(config.roots(), vec![PathBuf::from("/r1"), home().join("r2")]);
    assert_eq!(config.prune.older_than_days, 3);
    assert_eq!(config.dedup.min_age_secs, 600);
    assert_eq!(config.cache.budget_gib, 50);
  }
}
