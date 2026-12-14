use super::args::{Invocation, split};
use super::store::Roots;
use crate::measure::Digest;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Bumped whenever the key's inputs or the stored layout change, so old entries stop matching.
const FORMAT: &[u8] = b"damasmus-cache-5";

/// Environment variables rustc reads itself, outside what dep-info records.
const RUSTC_ENV: &[&str] = &[
  "RUSTC_BOOTSTRAP",
  "MACOSX_DEPLOYMENT_TARGET",
  "IPHONEOS_DEPLOYMENT_TARGET",
  "TVOS_DEPLOYMENT_TARGET",
  "WATCHOS_DEPLOYMENT_TARGET",
  "SDKROOT",
];

/// Where file digests come from: hashed here or answered by the server's memo.
pub trait Digests {
  fn digest(&self, path: &Path) -> io::Result<Digest>;

  /// Digests of every path, in order. The server answers these in one round trip.
  fn digest_many(&self, paths: &[PathBuf]) -> Vec<io::Result<Digest>> {
    paths.iter().map(|p| self.digest(p)).collect()
  }
}

/// Hashes every file it is asked about.
pub struct Direct;

impl Digests for Direct {
  fn digest(&self, path: &Path) -> io::Result<Digest> {
    let started = std::time::Instant::now();
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path).map_err(|e| named(path, e))?).map_err(|e| named(path, e))?;
    super::telemetry::hashed_here(started);
    Ok(*hasher.finalize().as_bytes())
  }
}

/// `e` with `path` in front of its message.
fn named(path: &Path, e: io::Error) -> io::Error {
  io::Error::new(e.kind(), format!("{}: {e}", path.display()))
}

/// What a dep-info file says a compile read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DepInfo {
  pub files: Vec<PathBuf>,
  /// `# env-dep:NAME=VALUE`, with `None` for a variable that was read but not set.
  pub env: BTreeMap<String, Option<String>>,
}

fn unescape(token: &str) -> String {
  token.replace("\\ ", " ").replace("\\#", "#")
}

/// Splits a dep-info rule's right-hand side on spaces not escaped with a backslash.
fn tokens(rest: &str) -> Vec<String> {
  let mut out = Vec::new();
  let mut current = String::new();
  let mut chars = rest.chars().peekable();
  while let Some(c) = chars.next() {
    match c {
      '\\' if chars.peek() == Some(&' ') => {
        current.push('\\');
        current.push(' ');
        chars.next();
      }
      ' ' | '\t' => {
        if !current.is_empty() {
          out.push(unescape(&current));
          current.clear();
        }
      }
      _ => current.push(c),
    }
  }
  if !current.is_empty() {
    out.push(unescape(&current));
  }
  out
}

/// Undoes the escaping rustc gives an `env-dep` name or value, which keeps each on one line:
/// `\n`, `\r` and `\\`.
fn unescape_env(text: &str) -> String {
  let mut out = String::with_capacity(text.len());
  let mut chars = text.chars();
  while let Some(c) = chars.next() {
    if c != '\\' {
      out.push(c);
      continue;
    }
    match chars.next() {
      Some('n') => out.push('\n'),
      Some('r') => out.push('\r'),
      Some('\\') => out.push('\\'),
      Some(other) => {
        out.push('\\');
        out.push(other);
      }
      None => out.push('\\'),
    }
  }
  out
}

pub fn parse_dep_info(text: &str) -> DepInfo {
  let mut info = DepInfo::default();
  let mut targets = Vec::new();
  for line in text.lines() {
    if let Some(env) = line.strip_prefix("# env-dep:") {
      match env.split_once('=') {
        Some((name, value)) => info.env.insert(unescape_env(name), Some(unescape_env(value))),
        None => info.env.insert(unescape_env(env), None),
      };
    } else if line.starts_with('#') || line.trim().is_empty() {
      continue;
    } else if let Some(colon) = find_rule_colon(line) {
      let deps = tokens(&line[colon + 1..]);
      if !deps.is_empty() {
        targets.push(unescape(line[..colon].trim()));
        info.files.extend(deps.into_iter().map(PathBuf::from));
      }
    }
  }
  info.files.retain(|f| !targets.iter().any(|t| Path::new(t) == f));
  info.files.sort();
  info.files.dedup();
  info
}

/// The colon ending a rule's target: the first one followed by a space or the line end.
fn find_rule_colon(line: &str) -> Option<usize> {
  let bytes = line.as_bytes();
  (0..bytes.len()).find(|&i| bytes[i] == b':' && (i + 1 == bytes.len() || bytes[i + 1] == b' '))
}

/// `rustc -vV`, cached in the state dir by the binary's path, size and mtime.
pub fn rustc_version(rustc: &Path, state_dir: &Path) -> io::Result<Vec<u8>> {
  let resolved = which(rustc).unwrap_or_else(|| rustc.to_path_buf());
  let meta = std::fs::metadata(&resolved).map_err(|e| named(&resolved, e))?;
  let id = blake3::hash(
    format!(
      "{}\0{}\0{:?}",
      resolved.display(),
      meta.len(),
      meta.modified().ok()
    )
    .as_bytes(),
  );
  let cached = state_dir.join("rustc").join(id.to_hex().as_str());
  if let Ok(version) = std::fs::read(&cached) {
    return Ok(version);
  }
  let out = Command::new(rustc).arg("-vV").stdin(Stdio::null()).output()?;
  if !out.status.success() {
    return Err(io::Error::other("rustc -vV failed"));
  }
  if let Some(dir) = cached.parent() {
    let _ = std::fs::create_dir_all(dir);
    let temp = cached.with_extension(format!("tmp{}", std::process::id()));
    if std::fs::write(&temp, &out.stdout).is_ok() {
      let _ = std::fs::rename(&temp, &cached);
    }
  }
  Ok(out.stdout)
}

fn which(program: &Path) -> Option<PathBuf> {
  if program.components().count() > 1 {
    return Some(program.to_path_buf());
  }
  std::env::var_os("PATH").and_then(|paths| {
    std::env::split_paths(&paths)
      .map(|dir| dir.join(program))
      .find(|candidate| candidate.is_file())
  })
}

/// A file as its path, size and mtime.
fn file_identity(path: &Path) -> String {
  let meta = std::fs::metadata(path).ok();
  format!(
    "{}\0{:?}\0{:?}",
    path.display(),
    meta.as_ref().map(|m| m.len()),
    meta.and_then(|m| m.modified().ok())
  )
}

/// The linker rustc will run, by `-C linker` or `cc`, as its resolved path, size and mtime.
/// On macOS a linker in `/usr/bin` is a shim that stays the same file while the tools it
/// runs change, so those tools are part of the identity.
fn linker_identity(raw: &[OsString]) -> Vec<u8> {
  let linker = split(raw)
    .into_iter()
    .filter(|a| matches!(a.flag.as_deref(), Some("-C") | Some("--codegen")))
    .find_map(|a| a.value.to_string_lossy().strip_prefix("linker=").map(PathBuf::from))
    .unwrap_or_else(|| PathBuf::from("cc"));
  let resolved = which(&linker).unwrap_or(linker);
  let mut identity = file_identity(&resolved);
  if cfg!(target_os = "macos") && resolved.starts_with("/usr/bin") {
    identity.push('\0');
    identity.push_str(&developer_tools_identity(&developer_dir()));
  }
  identity.into_bytes()
}

/// The developer directory the `/usr/bin` shims run their tools from: `DEVELOPER_DIR`, else
/// the one `xcode-select` chose, else Xcode, else the command line tools.
fn developer_dir() -> PathBuf {
  if let Some(dir) = std::env::var_os("DEVELOPER_DIR").filter(|dir| !dir.is_empty()) {
    return PathBuf::from(dir);
  }
  if let Ok(selected) = std::fs::read_link("/var/db/xcode_select_link") {
    return selected;
  }
  let xcode = PathBuf::from("/Applications/Xcode.app/Contents/Developer");
  if xcode.is_dir() { xcode } else { PathBuf::from("/Library/Developer/CommandLineTools") }
}

/// The C driver and the linker under a developer directory and the macOS SDK they link
/// against, each as a path, size and mtime. Xcode and the command line tools keep them in
/// different places, so every place is looked at and one that is absent says so.
fn developer_tools_identity(developer_dir: &Path) -> String {
  const TOOLS: [&str; 4] = [
    "usr/bin/clang",
    "usr/bin/ld",
    "Toolchains/XcodeDefault.xctoolchain/usr/bin/clang",
    "Toolchains/XcodeDefault.xctoolchain/usr/bin/ld",
  ];
  const SDKS: [&str; 2] = ["SDKs/MacOSX.sdk", "Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk"];
  let mut parts: Vec<String> = TOOLS.iter().map(|tool| file_identity(&developer_dir.join(tool))).collect();
  for sdk in SDKS {
    let sdk = developer_dir.join(sdk);
    let sdk = sdk.canonicalize().unwrap_or(sdk);
    parts.push(file_identity(&sdk.join("SDKSettings.json")));
  }
  parts.join("\0")
}

/// Inputs the user declares that rustc does not record: environment variables and paths.
#[derive(Debug, Clone, Default)]
pub struct Declared {
  pub env: Vec<String>,
  pub paths: Vec<String>,
}

impl Declared {
  /// `cache.keyEnv` and `cache.keyPaths` from the config, plus the comma-separated
  /// `DAMASMUS_KEY_ENV` and the `PATH`-style `DAMASMUS_KEY_PATHS`.
  pub fn from_config(cache: &crate::config::CacheConfig) -> Self {
    let mut env = cache.key_env.clone();
    if let Ok(list) = std::env::var("DAMASMUS_KEY_ENV") {
      env.extend(list.split(',').map(str::trim).filter(|n| !n.is_empty()).map(str::to_string));
    }
    let mut paths = cache.key_paths.clone();
    if let Some(list) = std::env::var_os("DAMASMUS_KEY_PATHS") {
      paths.extend(std::env::split_paths(&list).map(|p| p.to_string_lossy().into_owned()).filter(|p| !p.is_empty()));
    }
    env.sort();
    env.dedup();
    paths.sort();
    paths.dedup();
    Self { env, paths }
  }
}

/// A digest of a file, or of every file under a directory by relative path and content, or
/// of the fact that nothing is there.
fn path_digest(path: &Path, digests: &dyn Digests) -> io::Result<Digest> {
  let mut hasher = blake3::Hasher::new();
  let meta = match std::fs::metadata(path) {
    Ok(meta) => meta,
    Err(e) if e.kind() == io::ErrorKind::NotFound => {
      field(&mut hasher, b"missing");
      return Ok(*hasher.finalize().as_bytes());
    }
    Err(e) => return Err(e),
  };
  if meta.is_dir() {
    let mut files = Vec::new();
    let mut pending = vec![path.to_path_buf()];
    while let Some(dir) = pending.pop() {
      for entry in std::fs::read_dir(&dir).map_err(|e| named(&dir, e))? {
        let entry = entry.map_err(|e| named(&dir, e))?;
        if entry.file_type()?.is_dir() {
          pending.push(entry.path());
        } else {
          files.push(entry.path());
        }
      }
    }
    files.sort();
    for (file, digest) in files.iter().zip(digests.digest_many(&files)) {
      field(&mut hasher, file.strip_prefix(path).unwrap_or(file).as_os_str().as_bytes());
      field(&mut hasher, &digest?);
    }
  } else {
    field(&mut hasher, &digests.digest(path)?);
  }
  Ok(*hasher.finalize().as_bytes())
}

/// A key's hash under construction, with one readable line per input for explaining misses.
#[derive(Clone)]
pub struct Base {
  hasher: blake3::Hasher,
  pub inputs: Vec<String>,
}

fn short(digest: &[u8]) -> String {
  digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

fn text(bytes: &[u8]) -> String {
  String::from_utf8_lossy(bytes).replace('\n', "\\n")
}

/// Feeds a length-prefixed field into the key, so adjacent fields cannot run together.
fn field(hasher: &mut blake3::Hasher, bytes: &[u8]) {
  hasher.update(&(bytes.len() as u64).to_le_bytes());
  hasher.update(bytes);
}

/// The key's inputs that do not depend on which source files the compile reads: rustc's
/// version, the working directory unless rustc remaps it, every argument with the output directory and the
/// dependency search path removed, every `--extern` by the content of the file it names,
/// the environment rustc reads itself and the static libraries it bundles into the rlib.
pub fn base(
  version: &[u8],
  raw: &[OsString],
  inv: &Invocation,
  cwd: &Path,
  roots: &Roots,
  declared: &Declared,
  digests: &dyn Digests,
) -> io::Result<Base> {
  let norm = |bytes: &[u8]| roots.to_token(bytes);
  let mut hasher = blake3::Hasher::new();
  let mut inputs = Vec::new();
  field(&mut hasher, FORMAT);
  field(&mut hasher, version);
  inputs.push(format!("rustc {}", text(version.split(|&b| b == b'\n').next().unwrap_or_default())));
  match &roots.workspace {
    Some(_) => {
      field(&mut hasher, b"remapped workspace");
      inputs.push("workspace remapped".to_string());
    }
    None => {
      field(&mut hasher, cwd.as_os_str().as_bytes());
      inputs.push(format!("cwd {}", cwd.display()));
    }
  }

  let args = split(raw);
  let extern_paths: Vec<PathBuf> = args
    .iter()
    .filter(|a| a.flag.as_deref() == Some("--extern"))
    .filter_map(|a| a.value.to_string_lossy().split_once('=').map(|(_, path)| cwd.join(path)))
    .collect();
  let mut extern_digests = digests.digest_many(&extern_paths).into_iter();

  for arg in args {
    let value = arg.value.as_bytes();
    match arg.flag.as_deref() {
      Some("--out-dir") => continue,
      Some("-L") if value.starts_with(b"dependency=") => continue,
      Some("--extern") => {
        field(&mut hasher, b"--extern");
        match arg.value.to_string_lossy().split_once('=') {
          Some((name, _)) => {
            field(&mut hasher, name.as_bytes());
            let digest = extern_digests.next().ok_or_else(|| io::Error::other("extern digest missing"))??;
            field(&mut hasher, &digest);
            inputs.push(format!("extern {name} {}", short(&digest)));
          }
          None => {
            field(&mut hasher, value);
            inputs.push(format!("extern {}", text(value)));
          }
        }
      }
      Some(flag) => {
        field(&mut hasher, flag.as_bytes());
        field(&mut hasher, &norm(value));
        inputs.push(format!("arg {flag} {}", text(&norm(value))));
      }
      None => {
        field(&mut hasher, &norm(value));
        inputs.push(format!("arg {}", text(&norm(value))));
      }
    }
  }

  field(&mut hasher, b"rustc-env");
  for name in RUSTC_ENV {
    field(&mut hasher, name.as_bytes());
    match std::env::var_os(name) {
      Some(value) => {
        field(&mut hasher, value.as_bytes());
        inputs.push(format!("rustc-env {name}={}", text(value.as_bytes())));
      }
      None => field(&mut hasher, b"\0unset"),
    }
  }

  if inv.links() {
    let identity = linker_identity(raw);
    field(&mut hasher, b"linker");
    field(&mut hasher, &identity);
    inputs.push(format!("linker {}", text(&identity).replace('\0', " ")));
  }

  field(&mut hasher, b"static");
  for lib in &inv.static_libs {
    field(&mut hasher, lib.as_bytes());
    let found = inv
      .native_dirs
      .iter()
      .map(|dir| cwd.join(dir).join(format!("lib{lib}.a")))
      .find(|path| path.is_file());
    match found {
      Some(path) => {
        let digest = digests.digest(&path)?;
        field(&mut hasher, &digest);
        inputs.push(format!("static {lib} {}", short(&digest)));
      }
      None => return Err(io::Error::other(format!("static library {lib} not found"))),
    }
  }

  field(&mut hasher, b"declared");
  for name in &declared.env {
    field(&mut hasher, name.as_bytes());
    match std::env::var_os(name) {
      Some(value) => {
        field(&mut hasher, value.as_bytes());
        inputs.push(format!("declared-env {name}={}", text(value.as_bytes())));
      }
      None => {
        field(&mut hasher, b"\0unset");
        inputs.push(format!("declared-env {name} unset"));
      }
    }
  }
  for path in &declared.paths {
    let digest = path_digest(&cwd.join(path), digests)?;
    field(&mut hasher, &roots.to_token(path.as_bytes()));
    field(&mut hasher, &digest);
    inputs.push(format!("declared-path {} {}", text(&roots.to_token(path.as_bytes())), short(&digest)));
  }
  Ok(Base { hasher, inputs })
}

/// Names the manifest of the files the last compile with this [`base`] read.
pub fn manifest_key(base: &Base) -> Digest {
  let mut hasher = base.hasher.clone();
  field(&mut hasher, b"manifest");
  *hasher.finalize().as_bytes()
}

/// The full key: [`base`] plus every source file by path and content and the environment
/// the compile read. Paths and values under the build root are taken relative to it, so a
/// build script's `OUT_DIR` keys the same in every target dir while its contents still count.
/// File paths under a remapped workspace are taken relative to it too; variable values are not.
pub fn finish(
  base: &Base,
  cwd: &Path,
  roots: &Roots,
  dep_info: &DepInfo,
  digests: &dyn Digests,
) -> io::Result<(Digest, Vec<String>)> {
  let mut hasher = base.hasher.clone();
  let mut inputs = base.inputs.clone();
  field(&mut hasher, b"files");
  let paths: Vec<PathBuf> = dep_info.files.iter().map(|f| cwd.join(f)).collect();
  for (file, digest) in dep_info.files.iter().zip(digests.digest_many(&paths)) {
    let digest = digest?;
    let path = roots.to_token(file.as_os_str().as_bytes());
    field(&mut hasher, &path);
    field(&mut hasher, &digest);
    inputs.push(format!("file {} {}", text(&path), short(&digest)));
  }
  field(&mut hasher, b"env");
  for (name, value) in &dep_info.env {
    let value = roots.to_token_build(value.as_deref().unwrap_or("\0unset").as_bytes());
    field(&mut hasher, name.as_bytes());
    field(&mut hasher, &value);
    inputs.push(format!("env {name}={}", text(&value).replace('\0', "")));
  }
  Ok((*hasher.finalize().as_bytes(), inputs))
}

/// The dep-info a manifest describes, with each variable's value read from this process's
/// environment, as rustc would read it now.
pub fn from_manifest(files: Vec<PathBuf>, env_names: Vec<String>) -> DepInfo {
  DepInfo {
    files,
    env: env_names
      .into_iter()
      .map(|name| {
        let value = std::env::var(&name).ok();
        (name, value)
      })
      .collect(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_file_that_cannot_be_hashed_is_named_in_the_error() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("deps/libgone-0123456789abcdef.rlib");
    let error = Direct.digest(&missing).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(error.to_string().contains(&*missing.to_string_lossy()), "{error}");
  }

  #[test]
  fn dep_info_lists_sources_and_env_without_outputs() {
    let text = "/t/deps/libfoo-1.rmeta: src/lib.rs src/a\\ b.rs /reg/x/inc.txt\n\n\
                /t/deps/foo-1.d: src/lib.rs src/a\\ b.rs /reg/x/inc.txt\n\n\
                src/lib.rs:\nsrc/a\\ b.rs:\n/reg/x/inc.txt:\n\n\
                # env-dep:CARGO_PKG_NAME=foo\n# env-dep:OUT_DIR\n";
    let info = parse_dep_info(text);
    assert_eq!(
      info.files,
      vec![PathBuf::from("/reg/x/inc.txt"), PathBuf::from("src/a b.rs"), PathBuf::from("src/lib.rs")]
    );
    assert_eq!(info.env.get("CARGO_PKG_NAME"), Some(&Some("foo".to_string())));
    assert_eq!(info.env.get("OUT_DIR"), Some(&None));
  }

  #[test]
  fn an_env_dep_value_reads_back_as_the_variable_held_it() {
    let info = parse_dep_info("# env-dep:DESCRIPTION=line one\\nline two\\\\tail\\r\n# env-dep:PLAIN=a=b\n");
    assert_eq!(info.env.get("DESCRIPTION"), Some(&Some("line one\nline two\\tail\r".to_string())));
    assert_eq!(info.env.get("PLAIN"), Some(&Some("a=b".to_string())));
  }

  #[test]
  fn the_developer_tools_identity_follows_the_linker_and_the_sdk_under_a_developer_dir() {
    let dir = tempfile::tempdir().unwrap();
    let ld = dir.path().join("Toolchains/XcodeDefault.xctoolchain/usr/bin/ld");
    let sdks = dir.path().join("Platforms/MacOSX.platform/Developer/SDKs");
    std::fs::create_dir_all(ld.parent().unwrap()).unwrap();
    std::fs::write(&ld, "ld 1").unwrap();
    for version in ["15.2", "26.0"] {
      std::fs::create_dir_all(sdks.join(format!("MacOSX{version}.sdk"))).unwrap();
      std::fs::write(sdks.join(format!("MacOSX{version}.sdk/SDKSettings.json")), version).unwrap();
    }
    std::os::unix::fs::symlink("MacOSX15.2.sdk", sdks.join("MacOSX.sdk")).unwrap();

    let first = developer_tools_identity(dir.path());
    assert_eq!(first, developer_tools_identity(dir.path()));

    std::fs::write(&ld, "linker 2").unwrap();
    let relinked = developer_tools_identity(dir.path());
    assert_ne!(first, relinked, "a replaced linker");

    std::fs::remove_file(sdks.join("MacOSX.sdk")).unwrap();
    std::os::unix::fs::symlink("MacOSX26.0.sdk", sdks.join("MacOSX.sdk")).unwrap();
    assert_ne!(relinked, developer_tools_identity(dir.path()), "another SDK");
  }

  struct Fixed;
  impl Digests for Fixed {
    fn digest(&self, path: &Path) -> io::Result<Digest> {
      Ok(*blake3::hash(path.as_os_str().as_bytes()).as_bytes())
    }
  }

  fn key(args: &str, cwd: &str) -> Digest {
    let raw: Vec<OsString> = args.split_whitespace().map(OsString::from).collect();
    let inv = Invocation::parse(&raw);
    let roots = Roots { out_dir: inv.out_dir.clone().unwrap_or_default(), workspace: None };
    let base = base(b"rustc 1.0", &raw, &inv, Path::new(cwd), &roots, &Declared::default(), &Fixed).unwrap();
    finish(&base, Path::new(cwd), &roots, &DepInfo::default(), &Fixed).unwrap().0
  }

  #[test]
  fn the_key_ignores_the_output_and_dependency_dirs_only() {
    let base = "--crate-name a src/lib.rs --crate-type lib --emit=dep-info,link";
    let a = key(&format!("{base} --out-dir /p1/target -L dependency=/p1/target"), "/reg/a");
    let b = key(&format!("{base} --out-dir /p2/target -L dependency=/p2/target"), "/reg/a");
    assert_eq!(a, b);

    assert_ne!(a, key(&format!("{base} --out-dir /p1/target -C opt-level=3"), "/reg/a"));
    assert_ne!(a, key(&format!("{base} --out-dir /p1/target"), "/elsewhere"));
  }
}
