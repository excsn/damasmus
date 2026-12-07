//! The debug map of a Mach-O executable or dylib: the object files a debugger reads its debug
//! info from. macOS dev builds keep debug info in object files, so the linker records each
//! one as an `N_OSO` symbol holding its path.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;

/// `MH_MAGIC_64` as the first four bytes of a little-endian file.
const MAGIC_64: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];
const LC_SYMTAB: u32 = 0x2;
const N_OSO: u8 = 0x66;
const HEADER_LEN: u64 = 32;
const NLIST_LEN: u64 = 16;

fn invalid(what: &str) -> io::Error {
  io::Error::new(io::ErrorKind::InvalidData, format!("Mach-O: {what}"))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
  Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

/// Whether `path` is a 64-bit little-endian Mach-O file: an object, an executable or a dylib.
pub fn is_macho(path: &Path) -> bool {
  let mut magic = [0u8; 4];
  File::open(path).and_then(|mut file| file.read_exact(&mut magic)).is_ok() && magic == MAGIC_64
}

/// The file names of the loose object files the debug map of `path` names. An object inside
/// an archive, written `libx.rlib(x.o)`, is not one. `None` when `path` is not a 64-bit
/// little-endian Mach-O file.
pub fn object_names(path: &Path) -> io::Result<Option<BTreeSet<OsString>>> {
  let mut file = File::open(path)?;
  let len = file.metadata()?.len();
  let mut header = [0u8; HEADER_LEN as usize];
  if len < HEADER_LEN || file.read_exact(&mut header).is_err() || header[..4] != MAGIC_64 {
    return Ok(None);
  }
  let commands_len = u64::from(u32_at(&header, 20).unwrap_or(0));
  if HEADER_LEN + commands_len > len {
    return Err(invalid("load commands run past the end of the file"));
  }
  let mut commands = vec![0u8; commands_len as usize];
  file.read_exact(&mut commands)?;

  let mut names = BTreeSet::new();
  let mut at = 0usize;
  for _ in 0..u32_at(&header, 16).unwrap_or(0) {
    let (Some(command), Some(size)) = (u32_at(&commands, at), u32_at(&commands, at + 4)) else {
      return Err(invalid("a load command runs past the load commands"));
    };
    if size < 8 {
      return Err(invalid("a load command shorter than its own header"));
    }
    if command == LC_SYMTAB {
      let field = |offset: usize| u32_at(&commands, at + offset).map(u64::from).ok_or_else(|| invalid("a short symbol table command"));
      let (symbols_at, count, strings_at, strings_len) = (field(8)?, field(12)?, field(16)?, field(20)?);
      if symbols_at + count * NLIST_LEN > len || strings_at + strings_len > len {
        return Err(invalid("the symbol table runs past the end of the file"));
      }
      read_objects(&mut file, symbols_at, count, strings_at, strings_len, &mut names)?;
    }
    at += size as usize;
  }
  Ok(Some(names))
}

fn read_objects(file: &mut File, symbols_at: u64, count: u64, strings_at: u64, strings_len: u64, names: &mut BTreeSet<OsString>) -> io::Result<()> {
  file.seek(SeekFrom::Start(symbols_at))?;
  let mut offsets = BTreeSet::new();
  let mut symbols = BufReader::with_capacity(1 << 20, file.by_ref()).take(count * NLIST_LEN);
  let mut symbol = [0u8; NLIST_LEN as usize];
  while symbols.read_exact(&mut symbol).is_ok() {
    let offset = u64::from(u32::from_le_bytes([symbol[0], symbol[1], symbol[2], symbol[3]]));
    if symbol[4] == N_OSO && offset < strings_len {
      offsets.insert(offset);
    }
  }

  let mut strings = BufReader::new(file);
  for offset in offsets {
    strings.seek(SeekFrom::Start(strings_at + offset))?;
    let mut path = Vec::new();
    strings.by_ref().take(strings_len - offset).read_until(0, &mut path)?;
    if path.last() == Some(&0) {
      path.pop();
    }
    if path.last() == Some(&b')') {
      continue;
    }
    if let Some(name) = Path::new(&OsString::from_vec(path)).file_name() {
      names.insert(name.to_os_string());
    }
  }
  Ok(())
}

/// A 64-bit Mach-O file whose symbol table holds one `N_OSO` symbol per path.
#[cfg(test)]
pub(crate) fn fixture(object_paths: &[&str]) -> Vec<u8> {
  let mut strings = vec![0u8];
  let mut symbols = Vec::new();
  for path in object_paths {
    symbols.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    symbols.extend_from_slice(&[N_OSO, 0, 0, 0]);
    symbols.extend_from_slice(&0u64.to_le_bytes());
    strings.extend_from_slice(path.as_bytes());
    strings.push(0);
  }
  let symbols_at = HEADER_LEN as u32 + 24;
  let mut out = Vec::new();
  out.extend_from_slice(&MAGIC_64);
  out.extend_from_slice(&[0u8; 12]);
  out.extend_from_slice(&1u32.to_le_bytes());
  out.extend_from_slice(&24u32.to_le_bytes());
  out.extend_from_slice(&[0u8; 8]);
  for field in [LC_SYMTAB, 24, symbols_at, object_paths.len() as u32, symbols_at + symbols.len() as u32, strings.len() as u32] {
    out.extend_from_slice(&field.to_le_bytes());
  }
  out.extend_from_slice(&symbols);
  out.extend_from_slice(&strings);
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  fn names(found: &BTreeSet<OsString>) -> Vec<String> {
    found.iter().map(|n| n.to_string_lossy().into_owned()).collect()
  }

  #[test]
  fn loose_objects_are_named_and_archive_members_are_not() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("app-0123456789abcdef");
    std::fs::write(
      &exe,
      fixture(&[
        "/t/debug/deps/app-0123456789abcdef.1abc.0xyz123.rcgu.o",
        "/t/debug/deps/libdep-1111111111111111.rlib(dep-1111111111111111.dep.2def-cgu.0.rcgu.o)",
        "/t/debug/deps/app-0123456789abcdef.2def.0xyz123.rcgu.o",
      ]),
    )
    .unwrap();
    let found = object_names(&exe).unwrap().unwrap();
    assert_eq!(names(&found), ["app-0123456789abcdef.1abc.0xyz123.rcgu.o", "app-0123456789abcdef.2def.0xyz123.rcgu.o"]);
    assert!(is_macho(&exe));
  }

  #[test]
  fn a_file_that_is_not_mach_o_has_no_debug_map() {
    let dir = tempfile::tempdir().unwrap();
    let elf = dir.path().join("app");
    std::fs::write(&elf, b"\x7fELF and the rest of an executable for another platform").unwrap();
    assert_eq!(object_names(&elf).unwrap(), None);
    assert!(!is_macho(&elf));
    std::fs::write(&elf, b"").unwrap();
    assert_eq!(object_names(&elf).unwrap(), None);
  }

  #[test]
  fn a_symbol_table_that_runs_past_the_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let cut = dir.path().join("cut");
    let whole = fixture(&["/t/a.rcgu.o", "/t/b.rcgu.o"]);
    std::fs::write(&cut, &whole[..whole.len() - 10]).unwrap();
    assert!(object_names(&cut).is_err());
  }

  #[cfg(target_os = "macos")]
  #[test]
  fn the_running_test_binary_has_a_debug_map_that_reads() {
    let exe = std::env::current_exe().unwrap();
    assert!(object_names(&exe).unwrap().is_some());
  }
}
