use ironwal::{SyncMode, Wal, WalOptions};
use std::collections::BTreeSet;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

const STREAM: &str = "swaps";
const INTENT: u8 = b'I';
const DONE: u8 = b'D';

/// Records each clone swap's temp file before the rename that consumes it, so a run that
/// dies between the two leaves a record of what to clean up.
#[derive(Clone)]
pub struct Journal {
  wal: Wal,
}

fn to_io(e: ironwal::Error) -> io::Error {
  io::Error::other(e.to_string())
}

fn record(kind: u8, path: &Path) -> Vec<u8> {
  let mut out = Vec::with_capacity(path.as_os_str().len() + 1);
  out.push(kind);
  out.extend_from_slice(path.as_os_str().as_bytes());
  out
}

impl Journal {
  pub fn open(state_dir: &Path) -> io::Result<Self> {
    let options = WalOptions {
      root_path: state_dir.join("journal"),
      sync_mode: SyncMode::Strict,
      ..WalOptions::default()
    };
    std::fs::create_dir_all(&options.root_path)?;
    Ok(Self {
      wal: Wal::new(options).map_err(to_io)?,
    })
  }

  /// Notes that `temp` is about to be created and renamed over a target.
  pub fn intent(&self, temp: &Path) -> io::Result<()> {
    self.wal.append(STREAM, &record(INTENT, temp)).map(|_| ()).map_err(to_io)
  }

  /// Notes that `temp` is gone, renamed into place or removed.
  pub fn done(&self, temp: &Path) -> io::Result<()> {
    self.wal.append(STREAM, &record(DONE, temp)).map(|_| ()).map_err(to_io)
  }

  /// Removes the temp file of every swap that has an intent and no done record, then empties
  /// the journal. Returns how many temp files were removed.
  pub fn recover(&self) -> io::Result<usize> {
    let mut pending = BTreeSet::new();
    if let Ok(entries) = self.wal.iter(STREAM, 0) {
      for entry in entries {
        let entry = entry.map_err(to_io)?;
        let Some((&kind, path)) = entry.split_first() else { continue };
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
        match kind {
          INTENT => {
            pending.insert(path);
          }
          DONE => {
            pending.remove(&path);
          }
          _ => {}
        }
      }
    }

    let mut removed = 0;
    for temp in pending {
      match std::fs::remove_file(&temp) {
        Ok(()) => removed += 1,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
      }
    }
    self.wal.delete_stream(STREAM).map_err(to_io)?;
    Ok(removed)
  }
}
