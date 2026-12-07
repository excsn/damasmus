//! Advisory whole-file locks. A lock belongs to the open file and goes when it is closed.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;

/// Takes the exclusive lock on `file` without waiting. False when another open file holds it.
pub fn try_exclusive(file: &File) -> bool {
  // SAFETY: flock on a descriptor that `file` keeps open for the call.
  unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

/// Takes the exclusive lock on `file`, waiting while another open file holds it.
pub fn exclusive(file: &File) -> io::Result<()> {
  loop {
    // SAFETY: flock on a descriptor that `file` keeps open for the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
      return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() != io::ErrorKind::Interrupted {
      return Err(error);
    }
  }
}

/// Opens `path` for locking, creating it empty when it is not there.
pub fn open(path: &Path) -> io::Result<File> {
  File::options().create(true).truncate(false).write(true).open(path)
}
