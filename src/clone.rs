use std::io;
use std::path::Path;

/// Creates `dst` as a copy-on-write clone of `src`, sharing its data blocks. `dst` must not
/// exist. Both paths must be on one volume that supports clones (APFS, Btrfs, XFS).
#[cfg(target_os = "macos")]
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
  use std::ffi::CString;
  use std::os::unix::ffi::OsStrExt;

  const CLONE_NOFOLLOW: u32 = 0x0001;
  let src = CString::new(src.as_os_str().as_bytes())?;
  let dst = CString::new(dst.as_os_str().as_bytes())?;
  // SAFETY: both arguments are NUL-terminated paths that outlive the call.
  let rc = unsafe { libc::clonefile(src.as_ptr(), dst.as_ptr(), CLONE_NOFOLLOW) };
  if rc == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(target_os = "linux")]
pub fn clone_file(src: &Path, dst: &Path) -> io::Result<()> {
  use std::fs::{File, OpenOptions};
  use std::os::fd::AsRawFd;
  use std::os::unix::fs::OpenOptionsExt;

  /// `_IOW(0x94, 9, int)` from linux/fs.h.
  const FICLONE: libc::c_ulong = 0x4004_9409;
  let source = File::open(src)?;
  let target = OpenOptions::new().write(true).create_new(true).mode(0o600).open(dst)?;
  // SAFETY: both descriptors are open for the duration of the call.
  let rc = unsafe { libc::ioctl(target.as_raw_fd(), FICLONE as _, source.as_raw_fd()) };
  if rc == 0 {
    Ok(())
  } else {
    let error = io::Error::last_os_error();
    drop(target);
    let _ = std::fs::remove_file(dst);
    Err(error)
  }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn clone_file(_src: &Path, _dst: &Path) -> io::Result<()> {
  Err(io::Error::new(io::ErrorKind::Unsupported, "file clones are supported on macOS and Linux only"))
}

/// Clones `src` to `dst`. Copies it when the volume cannot clone.
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
  match clone_file(src, dst) {
    Ok(()) => Ok(()),
    Err(e) if clone_unsupported(&e) => std::fs::copy(src, dst).map(|_| ()),
    Err(e) => Err(e),
  }
}

/// Whether an error from [`clone_file`] means the volume or the platform cannot clone, as
/// opposed to a missing file or a permission problem.
pub fn clone_unsupported(error: &io::Error) -> bool {
  error.kind() == io::ErrorKind::Unsupported
    || matches!(error.raw_os_error(), Some(code) if code == libc::ENOTSUP || code == libc::EXDEV || code == libc::EOPNOTSUPP || code == libc::EINVAL)
}

/// Clones every file under `src` into `dst`, creating directories as needed. `dst` must not exist.
pub fn clone_tree(src: &Path, dst: &Path) -> io::Result<()> {
  std::fs::create_dir(dst)?;
  for entry in std::fs::read_dir(src)? {
    let entry = entry?;
    let to = dst.join(entry.file_name());
    if entry.file_type()?.is_dir() {
      clone_tree(&entry.path(), &to)?;
    } else {
      clone_or_copy(&entry.path(), &to)?;
    }
  }
  Ok(())
}
