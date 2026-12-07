use damasmus::prune::{PruneOptions, prune};
use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

const CACHEDIR_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# This file is a cache directory tag created by cargo.\n";
const DAY: u64 = 24 * 3600;

fn write(path: &Path, bytes: &[u8]) {
  fs::create_dir_all(path.parent().unwrap()).unwrap();
  fs::write(path, bytes).unwrap();
}

fn age(path: &Path, seconds: u64) {
  let when = SystemTime::now() - Duration::from_secs(seconds);
  let file = fs::File::options().write(true).open(path).unwrap();
  file.set_times(fs::FileTimes::new().set_accessed(when).set_modified(when)).unwrap();
}

fn options(root: &Path) -> PruneOptions {
  PruneOptions {
    roots: vec![root.to_path_buf()],
    threads: 2,
    older_than: Duration::from_secs(14 * DAY),
    dry_run: false,
  }
}

#[tokio::test]
async fn a_registry_crates_incremental_directory_is_left_alone() {
  let dir = tempfile::tempdir().unwrap();
  let registry = dir.path().join("cargo_home/registry");
  write(&registry.join("CACHEDIR.TAG"), CACHEDIR_TAG.as_bytes());
  let source = registry.join("src/index.crates.io-1949cf8c6b5b557f/sha3-0.0.12/src/incremental/portable/cshake.rs");
  write(&source, b"pub fn cshake() {}\n");
  age(&source, 30 * DAY);

  let report = prune(&options(dir.path())).await.unwrap();
  assert_eq!(report.removed_units, 0, "{report:?}");
  assert!(source.exists());
}
