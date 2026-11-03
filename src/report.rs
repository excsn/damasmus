use crate::measure::{Category, Digest, FileAt, Measurement};
use crate::walk;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::path::PathBuf;

/// The numbers a measurement comes to. Byte counts are file lengths, each inode counted once.
#[derive(Debug, Default)]
pub struct Summary {
  pub target_dirs: usize,
  pub files: usize,
  pub bytes: u64,
  pub by_category: BTreeMap<Category, u64>,
  /// Bytes per target dir, largest first.
  pub by_target: Vec<(PathBuf, u64)>,
  pub hashed_files: usize,
  /// Sets of two or more shareable files with identical bytes.
  pub duplicate_groups: usize,
  /// Bytes freed if every duplicate group kept one copy. A file a dedup run already replaced
  /// with a clone counts as freed.
  pub reclaimable_bytes: u64,
  /// Reclaimable bytes per crate, largest first.
  pub by_crate: Vec<(String, u64)>,
  pub errors: usize,
}

impl Summary {
  pub fn new(m: &Measurement) -> Self {
    let mut s = Summary {
      target_dirs: m.targets.len(),
      errors: m.errors.len(),
      hashed_files: m.hashes.len(),
      ..Summary::default()
    };

    let mut seen = HashSet::new();
    for target in &m.targets {
      let mut target_bytes = 0;
      for file in &target.files {
        if seen.insert((file.dev, file.ino)) {
          s.files += 1;
          s.bytes += file.len;
          target_bytes += file.len;
          *s.by_category.entry(file.category).or_default() += file.len;
        }
      }
      s.by_target.push((target.path.clone(), target_bytes));
    }
    s.by_target.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut groups: HashMap<(u64, Digest), Vec<FileAt>> = HashMap::new();
    for (&at, &hash) in &m.hashes {
      groups.entry((m.targets[at.0].files[at.1].len, hash)).or_default().push(at);
    }

    let mut by_crate: HashMap<String, u64> = HashMap::new();
    for ((len, _), mut members) in groups {
      if members.len() < 2 {
        continue;
      }
      members.sort();
      let uncloned = members[1..].iter().filter(|at| !m.cloned.contains(at)).count() as u64;
      let saved = uncloned * len;
      s.duplicate_groups += 1;
      s.reclaimable_bytes += saved;

      let (t, f) = members[0];
      let target = &m.targets[t];
      let relative = target.files[f].path.strip_prefix(&target.path).unwrap_or(&target.files[f].path);
      let name = walk::crate_name(relative).unwrap_or_else(|| "(unnamed)".to_string());
      if saved > 0 {
        *by_crate.entry(name).or_default() += saved;
      }
    }
    s.by_crate = by_crate.into_iter().collect();
    s.by_crate.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    s
  }
}

pub fn human(bytes: u64) -> String {
  const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
  let mut value = bytes as f64;
  let mut unit = 0;
  while value >= 1024.0 && unit < UNITS.len() - 1 {
    value /= 1024.0;
    unit += 1;
  }
  if unit == 0 {
    format!("{bytes} B")
  } else {
    format!("{value:.1} {}", UNITS[unit])
  }
}

fn percent(part: u64, whole: u64) -> String {
  if whole == 0 {
    "0.0%".to_string()
  } else {
    format!("{:.1}%", part as f64 * 100.0 / whole as f64)
  }
}

/// The summary as Markdown, with the largest `TOP` target dirs and crates.
pub fn markdown(s: &Summary) -> String {
  const TOP: usize = 20;
  let mut out = String::new();

  let _ = writeln!(out, "# damasmus measure\n");
  let _ = writeln!(out, "- Target dirs: {}", s.target_dirs);
  let _ = writeln!(out, "- Files: {}", s.files);
  let _ = writeln!(out, "- Bytes: {} ({})", human(s.bytes), s.bytes);
  let _ = writeln!(out, "- Files hashed: {}", s.hashed_files);
  let _ = writeln!(out, "- Duplicate groups: {}", s.duplicate_groups);
  let _ = writeln!(
    out,
    "- Reclaimable by dedup: {} ({} of all bytes)",
    human(s.reclaimable_bytes),
    percent(s.reclaimable_bytes, s.bytes)
  );
  let _ = writeln!(out, "- Errors: {}\n", s.errors);

  let _ = writeln!(out, "## By category\n");
  let _ = writeln!(out, "| Category | Bytes | Share |\n|---|---|---|");
  for (category, bytes) in &s.by_category {
    let _ = writeln!(out, "| {} | {} | {} |", category.name(), human(*bytes), percent(*bytes, s.bytes));
  }

  let _ = writeln!(out, "\n## Largest target dirs\n");
  let _ = writeln!(out, "| Target dir | Bytes |\n|---|---|");
  for (path, bytes) in s.by_target.iter().take(TOP) {
    let _ = writeln!(out, "| {} | {} |", path.display(), human(*bytes));
  }

  let _ = writeln!(out, "\n## Reclaimable by crate\n");
  let _ = writeln!(out, "| Crate | Reclaimable |\n|---|---|");
  for (name, bytes) in s.by_crate.iter().take(TOP) {
    let _ = writeln!(out, "| {name} | {} |", human(*bytes));
  }
  out
}
