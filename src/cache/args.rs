use std::ffi::{OsStr, OsString};
use std::path::PathBuf;

/// The rustc flags that take a value as the next argument when not written `--flag=value`.
const TAKES_VALUE: &[&str] = &[
  "--crate-name",
  "--crate-type",
  "--emit",
  "--out-dir",
  "-o",
  "--edition",
  "--error-format",
  "--json",
  "--cfg",
  "--check-cfg",
  "-C",
  "--codegen",
  "-L",
  "-l",
  "--extern",
  "--cap-lints",
  "--target",
  "--sysroot",
  "--print",
  "-W",
  "-A",
  "-D",
  "-F",
  "--warn",
  "--allow",
  "--deny",
  "--forbid",
  "--force-warn",
  "--explain",
  "--remap-path-prefix",
  "--diagnostic-width",
  "-Z",
  "--env-set",
  "--crate-attr",
];

/// One argument after its flag is split from its value: `--emit=link` and `--emit link` both
/// give `flag: "--emit", value: "link"`. `-Copt-level=0` gives `-C` with `opt-level=0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
  pub flag: Option<String>,
  pub value: OsString,
  /// How many raw arguments this one used, 1 or 2.
  pub width: usize,
}

pub fn split(raw: &[OsString]) -> Vec<Arg> {
  let mut out = Vec::new();
  let mut i = 0;
  while i < raw.len() {
    let text = raw[i].to_string_lossy();
    let flag = TAKES_VALUE.iter().find(|f| {
      text == **f
        || (text.starts_with(**f) && f.len() == 2 && text.len() > 2)
        || text.strip_prefix(**f).is_some_and(|rest| rest.starts_with('='))
    });
    match flag {
      Some(f) if text == *f && i + 1 < raw.len() => {
        out.push(Arg {
          flag: Some(f.to_string()),
          value: raw[i + 1].clone(),
          width: 2,
        });
        i += 2;
      }
      Some(f) => {
        let rest = &text[f.len()..];
        let value = rest.strip_prefix('=').unwrap_or(rest);
        out.push(Arg {
          flag: Some(f.to_string()),
          value: OsString::from(value),
          width: 1,
        });
        i += 1;
      }
      None => {
        out.push(Arg {
          flag: None,
          value: raw[i].clone(),
          width: 1,
        });
        i += 1;
      }
    }
  }
  out
}

/// What the cache needs to know about one rustc invocation.
#[derive(Debug, Default)]
pub struct Invocation {
  pub crate_name: Option<String>,
  pub crate_types: Vec<String>,
  pub emit: Vec<String>,
  pub out_dir: Option<PathBuf>,
  pub extra_filename: String,
  /// `-C incremental=<dir>`.
  pub incremental: Option<PathBuf>,
  pub inputs: Vec<PathBuf>,
  pub prints: bool,
  pub output_file: bool,
  /// Whether some emit kind names its own output path (`--emit=link=path`).
  pub emit_paths: bool,
  /// Native libraries rustc bundles into an rlib: `-l static=name`.
  pub static_libs: Vec<String>,
  /// Directories from `-L native=` and `-L all=` and bare `-L`.
  pub native_dirs: Vec<PathBuf>,
  /// `-g` or a `-C debuginfo` other than 0 or `none`.
  pub debuginfo: bool,
}

impl Invocation {
  pub fn parse(raw: &[OsString]) -> Self {
    let mut inv = Invocation::default();
    for arg in split(raw) {
      let value = arg.value.to_string_lossy().into_owned();
      match arg.flag.as_deref() {
        Some("--crate-name") => inv.crate_name = Some(value),
        Some("--crate-type") => inv.crate_types.extend(value.split(',').map(str::to_string)),
        Some("--emit") => {
          for kind in value.split(',') {
            if kind.contains('=') {
              inv.emit_paths = true;
            }
            inv.emit.push(kind.split('=').next().unwrap_or(kind).to_string());
          }
        }
        Some("--out-dir") => inv.out_dir = Some(PathBuf::from(arg.value)),
        Some("-o") => inv.output_file = true,
        Some("--print") => inv.prints = true,
        Some("-C") | Some("--codegen") => {
          if let Some(extra) = value.strip_prefix("extra-filename=") {
            inv.extra_filename = extra.to_string();
          } else if let Some(dir) = value.strip_prefix("incremental=") {
            inv.incremental = Some(PathBuf::from(dir));
          } else if let Some(level) = value.strip_prefix("debuginfo=") {
            inv.debuginfo = !matches!(level, "0" | "none");
          }
        }
        Some("-l") => {
          if let Some((kind, name)) = value.split_once('=') {
            if kind.starts_with("static") && !kind.contains("-bundle") {
              inv.static_libs.push(name.split(':').next().unwrap_or(name).to_string());
            }
          }
        }
        Some("-L") => match value.split_once('=') {
          Some(("native", dir)) | Some(("all", dir)) => inv.native_dirs.push(PathBuf::from(dir)),
          Some(_) => {}
          None => inv.native_dirs.push(PathBuf::from(&value)),
        },
        None if value == "-g" => inv.debuginfo = true,
        None if !value.starts_with('-') || value == "-" => inv.inputs.push(PathBuf::from(arg.value)),
        _ => {}
      }
    }
    inv
  }

  /// Why this invocation cannot be served from the cache. `None` when it can.
  pub fn uncacheable(&self) -> Option<&'static str> {
    if self.crate_name.is_none() {
      return Some("no crate name");
    }
    if self.prints {
      return Some("--print");
    }
    if self.inputs.len() != 1 || self.inputs[0] == OsStr::new("-") {
      return Some("not one source file");
    }
    if self.out_dir.is_none() || self.output_file || self.emit_paths {
      return Some("output path not in --out-dir");
    }
    if self.build_script() {
      if self.debuginfo {
        return Some("build script with debug info");
      }
    } else if self.crate_types.is_empty()
      || !self.crate_types.iter().all(|t| matches!(t.as_str(), "lib" | "rlib" | "proc-macro"))
    {
      return Some("crate type is not lib, rlib or proc-macro");
    }
    if self.links() && self.crate_types.len() > 1 {
      return Some("proc-macro with another crate type");
    }
    if !self.emit.iter().any(|e| e == "dep-info") {
      return Some("no dep-info emitted");
    }
    if !self.emit.iter().all(|e| matches!(e.as_str(), "dep-info" | "metadata" | "link")) {
      return Some("emits something other than dep-info, metadata or link");
    }
    None
  }

  /// A Cargo build script: a `bin` named `build_script_*`.
  pub fn build_script(&self) -> bool {
    self.crate_types == ["bin"] && self.crate_name.as_deref().is_some_and(|n| n.starts_with("build_script_"))
  }

  /// Whether rustc runs the system linker for this crate: proc-macros and build scripts.
  pub fn links(&self) -> bool {
    self.build_script() || self.crate_types.iter().any(|t| t == "proc-macro")
  }

  /// `crate_name` followed by `-C extra-filename`, the stem of every output.
  pub fn stem(&self) -> String {
    format!("{}{}", self.crate_name.as_deref().unwrap_or_default(), self.extra_filename)
  }

  /// The file names rustc writes into `--out-dir` for this invocation.
  pub fn output_names(&self) -> Vec<String> {
    let stem = self.stem();
    let mut names = Vec::new();
    if self.emit.iter().any(|e| e == "link") {
      if self.build_script() {
        names.push(format!("{stem}{}", std::env::consts::EXE_SUFFIX));
      } else if self.links() {
        names.push(format!("lib{stem}.{}", std::env::consts::DLL_EXTENSION));
      } else {
        names.push(format!("lib{stem}.rlib"));
      }
    }
    if self.emit.iter().any(|e| e == "metadata") {
      names.push(format!("lib{stem}.rmeta"));
    }
    names.push(format!("{stem}.d"));
    names
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn args(s: &str) -> Vec<OsString> {
    s.split_whitespace().map(OsString::from).collect()
  }

  #[test]
  fn a_cargo_library_invocation_parses_and_is_cacheable() {
    let inv = Invocation::parse(&args(
      "--crate-name memchr --edition=2021 /reg/memchr-2.8.3/src/lib.rs --error-format=json \
       --json=diagnostic-rendered-ansi,artifacts,future-incompat --crate-type lib \
       --emit=dep-info,metadata,link -C embed-bitcode=no -C debuginfo=2 --cfg feature=\"std\" \
       -C metadata=d1a3 -C extra-filename=-6ac2b9ff --out-dir /t/debug/deps -L dependency=/t/debug/deps \
       --cap-lints allow",
    ));
    assert_eq!(inv.crate_name.as_deref(), Some("memchr"));
    assert_eq!(inv.inputs, vec![PathBuf::from("/reg/memchr-2.8.3/src/lib.rs")]);
    assert_eq!(inv.out_dir, Some(PathBuf::from("/t/debug/deps")));
    assert_eq!(inv.extra_filename, "-6ac2b9ff");
    assert_eq!(inv.uncacheable(), None);
    assert_eq!(
      inv.output_names(),
      vec!["libmemchr-6ac2b9ff.rlib", "libmemchr-6ac2b9ff.rmeta", "memchr-6ac2b9ff.d"]
    );
  }

  #[test]
  fn binaries_and_probes_pass_through_and_incremental_builds_are_cached() {
    let bin = Invocation::parse(&args("--crate-name p1 src/main.rs --crate-type bin --emit=dep-info,link --out-dir /t"));
    assert_eq!(bin.uncacheable(), Some("crate type is not lib, rlib or proc-macro"));

    let mac = Invocation::parse(&args(
      "--crate-name m src/lib.rs --crate-type proc-macro --emit=dep-info,link -C extra-filename=-1 --out-dir /t",
    ));
    assert_eq!(mac.uncacheable(), None);
    assert_eq!(
      mac.output_names(),
      vec![format!("libm-1.{}", std::env::consts::DLL_EXTENSION), "m-1.d".to_string()]
    );

    let inc = Invocation::parse(&args(
      "--crate-name s src/lib.rs --crate-type lib --emit=dep-info,link --out-dir /t -C incremental=/t/inc",
    ));
    assert_eq!(inc.uncacheable(), None);
    assert_eq!(inc.incremental, Some(PathBuf::from("/t/inc")));

    let script = Invocation::parse(&args(
      "--crate-name build_script_build build.rs --crate-type bin --emit=dep-info,link -C debuginfo=0 -C extra-filename=-9 --out-dir /t/build/x-9",
    ));
    assert_eq!(script.uncacheable(), None);
    assert_eq!(script.output_names(), vec!["build_script_build-9", "build_script_build-9.d"]);
    let debug_script = Invocation::parse(&args(
      "--crate-name build_script_build build.rs --crate-type bin --emit=dep-info,link -C debuginfo=2 --out-dir /t",
    ));
    assert_eq!(debug_script.uncacheable(), Some("build script with debug info"));

    let probe = Invocation::parse(&args("- --crate-name ___ --print=file-names --crate-type bin"));
    assert_eq!(probe.uncacheable(), Some("--print"));

    assert_eq!(Invocation::parse(&args("-vV")).uncacheable(), Some("no crate name"));
  }

  #[test]
  fn split_handles_joined_and_separate_values() {
    let split = split(&args("-Copt-level=0 -C debuginfo=2 --emit=link --out-dir /x -L dependency=/d src/lib.rs"));
    let flags: Vec<_> = split.iter().map(|a| (a.flag.clone(), a.value.clone(), a.width)).collect();
    assert_eq!(
      flags,
      vec![
        (Some("-C".into()), OsString::from("opt-level=0"), 1),
        (Some("-C".into()), OsString::from("debuginfo=2"), 2),
        (Some("--emit".into()), OsString::from("link"), 1),
        (Some("--out-dir".into()), OsString::from("/x"), 2),
        (Some("-L".into()), OsString::from("dependency=/d"), 2),
        (None, OsString::from("src/lib.rs"), 1),
      ]
    );
  }

  #[test]
  fn static_libraries_are_bundled_unless_marked_otherwise() {
    let inv = Invocation::parse(&args("-l static=foo -l static:-bundle=bar -l dylib=baz -L native=/n -L /plain"));
    assert_eq!(inv.static_libs, vec!["foo"]);
    assert_eq!(inv.native_dirs, vec![PathBuf::from("/n"), PathBuf::from("/plain")]);
  }
}
