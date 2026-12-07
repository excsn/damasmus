use crate::measure::Digest;

use fst_incremental::{FstConfigOptions, IncrementalFstMap};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const FILE: &str = "memo.bin";
const MAGIC: &[u8; 8] = b"DMSMEMO1";
const RECORD: usize = 64;

/// What a scan learned about one file: the stat it was hashed at, its digest and whether a
/// dedup run already replaced it with a clone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoRecord {
  pub len: u64,
  pub mtime_ns: i64,
  pub ino: u64,
  pub digest: Digest,
  pub cloned: bool,
}

impl MemoRecord {
  fn encode(&self, out: &mut Vec<u8>) {
    out.extend_from_slice(&self.len.to_le_bytes());
    out.extend_from_slice(&self.mtime_ns.to_le_bytes());
    out.extend_from_slice(&self.ino.to_le_bytes());
    out.extend_from_slice(&self.digest);
    out.push(self.cloned as u8);
    out.extend_from_slice(&[0u8; RECORD - 57]);
  }

  fn decode(bytes: &[u8]) -> Self {
    let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    Self {
      len: u64_at(0),
      mtime_ns: u64_at(8) as i64,
      ino: u64_at(16),
      digest: bytes[24..56].try_into().unwrap(),
      cloned: bytes[56] != 0,
    }
  }
}

/// Path-keyed records from the last scan, so a rescan hashes only files that changed.
///
/// One file in the state dir: a header, the FST map from path to record index, then
/// fixed-size records in key order. It is replaced whole by a rename.
pub struct Memo {
  map: IncrementalFstMap,
  records: Vec<u8>,
}

fn invalid(what: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, format!("memo: {what}"))
}

fn to_io(e: fst_incremental::IncrementalFstError) -> io::Error {
  io::Error::other(e.to_string())
}

fn manual_rebuilds() -> FstConfigOptions {
  FstConfigOptions::new()
    .with_rebuild_adds_count(usize::MAX)
    .with_rebuild_dels_ratio(f32::MAX)
}

impl Memo {
  pub fn empty() -> Self {
    Self {
      map: IncrementalFstMap::new(Some(manual_rebuilds())).expect("an empty map builds"),
      records: Vec::new(),
    }
  }

  /// Reads the memo from `state_dir`. A missing file is an empty memo.
  pub fn load(state_dir: &Path) -> io::Result<Self> {
    let bytes = match std::fs::read(state_dir.join(FILE)) {
      Ok(bytes) => bytes,
      Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::empty()),
      Err(e) => return Err(e),
    };
    if bytes.len() < 24 || &bytes[..8] != MAGIC {
      return Err(invalid("bad header"));
    }
    let header = |at: usize| usize::try_from(u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())).ok();
    let fst_end = header(8).and_then(|fst_len| fst_len.checked_add(24));
    let records_len = header(16).and_then(|count| count.checked_mul(RECORD));
    let expected = fst_end.zip(records_len).and_then(|(fst_end, records_len)| fst_end.checked_add(records_len));
    let Some(fst_end) = fst_end.filter(|_| expected == Some(bytes.len())) else {
      return Err(invalid("length does not match the header"));
    };
    let map = IncrementalFstMap::from_data(Some(bytes[24..fst_end].to_vec()), Some(manual_rebuilds())).map_err(to_io)?;
    Ok(Self {
      map,
      records: bytes[fst_end..].to_vec(),
    })
  }

  pub fn get(&self, path: &Path) -> Option<MemoRecord> {
    let index = usize::try_from(self.map.get(path.as_os_str().as_bytes()).ok()??).ok()?;
    let at = index.checked_mul(RECORD)?;
    self.records.get(at..at.checked_add(RECORD)?).map(MemoRecord::decode)
  }

  /// Writes `entries` as the new memo, replacing the old one.
  pub fn save(state_dir: &Path, mut entries: Vec<(PathBuf, MemoRecord)>) -> io::Result<()> {
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    entries.dedup_by(|later, first| later.0 == first.0);

    let map = IncrementalFstMap::new(Some(manual_rebuilds())).map_err(to_io)?;
    map
      .bulk_insert(
        entries
          .iter()
          .enumerate()
          .map(|(i, (path, _))| (path.as_os_str().as_bytes().to_vec(), i as u64)),
      )
      .map_err(to_io)?;
    map.force_rebuild().map_err(to_io)?;
    let fst = map.persisted_fst_as_bytes();

    let mut out = Vec::with_capacity(24 + fst.len() + entries.len() * RECORD);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&(fst.len() as u64).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    out.extend_from_slice(&fst);
    for (_, record) in &entries {
      record.encode(&mut out);
    }

    std::fs::create_dir_all(state_dir)?;
    let temp = state_dir.join(format!("{FILE}.tmp"));
    let mut file = std::fs::File::create(&temp)?;
    file.write_all(&out)?;
    file.sync_all()?;
    std::fs::rename(&temp, state_dir.join(FILE))
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn record(seed: u8, cloned: bool) -> MemoRecord {
    MemoRecord {
      len: seed as u64 * 1000,
      mtime_ns: -(seed as i64),
      ino: seed as u64 + 7,
      digest: [seed; 32],
      cloned,
    }
  }

  #[test]
  fn save_then_load_returns_every_record() {
    let dir = tempfile::tempdir().unwrap();
    let entries = vec![
      (PathBuf::from("/t/b/deps/libb.rlib"), record(2, true)),
      (PathBuf::from("/t/a/deps/liba.rlib"), record(1, false)),
      (PathBuf::from("/t/a/deps/liba.rmeta"), record(3, false)),
    ];
    Memo::save(dir.path(), entries.clone()).unwrap();

    let memo = Memo::load(dir.path()).unwrap();
    for (path, expected) in entries {
      assert_eq!(memo.get(&path), Some(expected), "{}", path.display());
    }
    assert_eq!(memo.get(Path::new("/t/c")), None);
  }

  #[test]
  fn a_missing_memo_is_empty_and_a_damaged_one_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(Memo::load(dir.path()).unwrap().get(Path::new("/x")), None);

    std::fs::write(dir.path().join(FILE), b"DMSMEMO1short").unwrap();
    assert!(Memo::load(dir.path()).is_err());
  }

  #[test]
  fn a_header_whose_lengths_cannot_be_true_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    for (fst_len, count) in [(u64::MAX, 1u64), (0, u64::MAX), (u64::MAX - 23, 0), (8, u64::MAX / 64 + 1)] {
      let mut bytes = MAGIC.to_vec();
      bytes.extend_from_slice(&fst_len.to_le_bytes());
      bytes.extend_from_slice(&count.to_le_bytes());
      std::fs::write(dir.path().join(FILE), &bytes).unwrap();
      assert!(Memo::load(dir.path()).is_err(), "fst length {fst_len}, {count} records");
    }
  }
}
