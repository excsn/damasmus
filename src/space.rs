//! How much disk a file costs on its own, apart from blocks it shares with clones.

use std::io;
use std::path::Path;

/// The bytes deleting `path` would free: its blocks no clone shares. `None` where the
/// platform cannot say, which is everywhere but macOS.
#[cfg(target_os = "macos")]
pub fn private_size(path: &Path) -> io::Result<Option<u64>> {
  use std::ffi::CString;
  use std::os::unix::ffi::OsStrExt;

  const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
  const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
  const FSOPT_ATTR_CMN_EXTENDED: u32 = 0x0000_0020;
  const FSOPT_NOFOLLOW: u32 = 0x0000_0001;

  #[repr(C)]
  struct Reply {
    length: u32,
    returned: [u32; 5],
    private_size: i64,
  }

  let c_path = CString::new(path.as_os_str().as_bytes())?;
  let mut request = libc::attrlist {
    bitmapcount: libc::ATTR_BIT_MAP_COUNT,
    reserved: 0,
    commonattr: ATTR_CMN_RETURNED_ATTRS,
    volattr: 0,
    dirattr: 0,
    fileattr: 0,
    forkattr: ATTR_CMNEXT_PRIVATESIZE,
  };
  let mut reply = Reply { length: 0, returned: [0; 5], private_size: 0 };
  // SAFETY: the path is NUL-terminated, the request is a valid attrlist and the reply buffer
  // is as large as the size passed.
  let rc = unsafe {
    libc::getattrlist(
      c_path.as_ptr(),
      (&mut request as *mut libc::attrlist).cast(),
      (&mut reply as *mut Reply).cast(),
      std::mem::size_of::<Reply>(),
      FSOPT_ATTR_CMN_EXTENDED | FSOPT_NOFOLLOW,
    )
  };
  if rc != 0 {
    return Err(io::Error::last_os_error());
  }
  if reply.returned[4] & ATTR_CMNEXT_PRIVATESIZE == 0 {
    return Ok(None);
  }
  Ok(Some(reply.private_size.max(0) as u64))
}

#[cfg(not(target_os = "macos"))]
pub fn private_size(_path: &Path) -> io::Result<Option<u64>> {
  Ok(None)
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
  use super::*;

  #[test]
  fn a_clone_costs_nothing_until_its_original_goes() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("a");
    let clone = dir.path().join("b");
    let copy = dir.path().join("c");
    std::fs::write(&original, vec![7u8; 1 << 20]).unwrap();
    crate::clone::clone_file(&original, &clone).unwrap();
    std::fs::write(&copy, std::fs::read(&original).unwrap()).unwrap();

    assert_eq!(private_size(&clone).unwrap(), Some(0));
    assert!(private_size(&copy).unwrap().unwrap() >= 1 << 20);
    std::fs::remove_file(&original).unwrap();
    assert!(private_size(&clone).unwrap().unwrap() >= 1 << 20);
  }
}
