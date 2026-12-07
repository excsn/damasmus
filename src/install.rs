use std::io;
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table, value};

/// The file in the state dir holding the `rustc-wrapper` that `install --replace` replaced.
const PREVIOUS: &str = "previous-rustc-wrapper";

/// `$CARGO_HOME`, or `~/.cargo`.
pub fn cargo_home() -> PathBuf {
  std::env::var_os("CARGO_HOME")
    .map(PathBuf::from)
    .unwrap_or_else(|| crate::config::expand("~/.cargo"))
}

/// Cargo's user config: `config.toml`, or the extensionless `config` when only that exists.
pub fn cargo_config_path(cargo_home: &Path) -> PathBuf {
  let toml = cargo_home.join("config.toml");
  let legacy = cargo_home.join("config");
  if !toml.exists() && legacy.is_file() { legacy } else { toml }
}

/// What [`set_wrapper`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Set {
  /// The wrapper now points at damasmus. `previous` is the other wrapper it replaced.
  Changed { previous: Option<String> },
  /// The wrapper already pointed at this damasmus.
  Unchanged,
}

/// What [`unset_wrapper`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Unset {
  Restored(String),
  Removed,
  /// The wrapper is not damasmus, so it was left alone.
  NotOurs(Option<String>),
}

/// Whether a `rustc-wrapper` value names a damasmus binary.
pub fn is_damasmus(wrapper: &str) -> bool {
  Path::new(wrapper).file_name().is_some_and(|n| n == "damasmus")
}

fn read(config: &Path) -> io::Result<DocumentMut> {
  let text = match std::fs::read_to_string(config) {
    Ok(text) => text,
    Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
    Err(e) => return Err(e),
  };
  text
    .parse()
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", config.display())))
}

/// Replaces the config file with `doc` by a rename. A config that is a symlink stays one: the
/// file it names is the one replaced, with the mode it had.
fn write(config: &Path, doc: &DocumentMut) -> io::Result<()> {
  let target = std::fs::canonicalize(config).unwrap_or_else(|_| config.to_path_buf());
  if let Some(dir) = target.parent() {
    std::fs::create_dir_all(dir)?;
  }
  let temp = target.with_extension("damasmus-tmp");
  std::fs::write(&temp, doc.to_string())?;
  if let Ok(existing) = std::fs::metadata(&target) {
    std::fs::set_permissions(&temp, existing.permissions())?;
  }
  std::fs::rename(&temp, &target)
}

fn wrapper_of(doc: &DocumentMut) -> Option<String> {
  doc.get("build")?.get("rustc-wrapper")?.as_str().map(str::to_string)
}

/// The `build.rustc-wrapper` in a Cargo config file. `None` when the file or the key is absent.
pub fn current_wrapper(config: &Path) -> io::Result<Option<String>> {
  Ok(wrapper_of(&read(config)?))
}

/// The wrapper `install --replace` replaced, if it is recorded in `state_dir`.
pub fn previous_wrapper(state_dir: &Path) -> Option<String> {
  std::fs::read_to_string(state_dir.join(PREVIOUS))
    .ok()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

/// Points `build.rustc-wrapper` in `config` at `exe`, keeping the rest of the file as written.
/// Another wrapper is replaced only with `replace`, and is then recorded in `state_dir` for
/// [`unset_wrapper`].
pub fn set_wrapper(config: &Path, exe: &str, state_dir: &Path, replace: bool) -> io::Result<Set> {
  let mut doc = read(config)?;
  let current = wrapper_of(&doc);
  if current.as_deref() == Some(exe) {
    return Ok(Set::Unchanged);
  }
  let previous = current.filter(|c| !is_damasmus(c));
  if let Some(other) = &previous {
    if !replace {
      return Err(io::Error::other(format!(
        "{} already sets rustc-wrapper = \"{other}\". Pass --replace to replace it; uninstall puts it back",
        config.display()
      )));
    }
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(state_dir.join(PREVIOUS), other)?;
  }

  let build = doc.entry("build").or_insert_with(|| Item::Table(Table::new()));
  let Some(table) = build.as_table_like_mut() else {
    return Err(io::Error::other(format!("{}: build is not a table", config.display())));
  };
  table.insert("rustc-wrapper", value(exe));
  write(config, &doc)?;
  Ok(Set::Changed { previous })
}

/// Undoes [`set_wrapper`]: puts back the wrapper it replaced, or removes the key. A wrapper
/// that is not damasmus is left as it is.
pub fn unset_wrapper(config: &Path, state_dir: &Path) -> io::Result<Unset> {
  let mut doc = read(config)?;
  let current = wrapper_of(&doc);
  if !current.as_deref().is_some_and(is_damasmus) {
    return Ok(Unset::NotOurs(current));
  }
  let previous = previous_wrapper(state_dir);
  let Some(table) = doc.get_mut("build").and_then(Item::as_table_like_mut) else {
    return Ok(Unset::NotOurs(None));
  };
  let outcome = match &previous {
    Some(other) => {
      table.insert("rustc-wrapper", value(other.as_str()));
      Unset::Restored(other.clone())
    }
    None => {
      table.remove("rustc-wrapper");
      Unset::Removed
    }
  };
  if table.is_empty() {
    doc.remove("build");
  }
  write(config, &doc)?;
  let _ = std::fs::remove_file(state_dir.join(PREVIOUS));
  Ok(outcome)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_damasmus_wrapper_is_recognised_by_its_file_name() {
    assert!(is_damasmus("/Users/me/.cargo/bin/damasmus"));
    assert!(is_damasmus("damasmus"));
    assert!(!is_damasmus("/opt/homebrew/bin/sccache"));
    assert!(!is_damasmus("/opt/damasmus/bin/other"));
  }

  #[test]
  fn the_legacy_config_file_is_used_only_when_config_toml_is_absent() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(cargo_config_path(dir.path()), dir.path().join("config.toml"));
    std::fs::write(dir.path().join("config"), "").unwrap();
    assert_eq!(cargo_config_path(dir.path()), dir.path().join("config"));
    std::fs::write(dir.path().join("config.toml"), "").unwrap();
    assert_eq!(cargo_config_path(dir.path()), dir.path().join("config.toml"));
  }
}
