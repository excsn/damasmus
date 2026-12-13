use super::args::Invocation;
use super::key::{self, Digests};
use super::stats::{self, Event};
use super::telemetry::{self, Mode, Phases, Row};
use super::store::{Roots, Store};
use crate::config::Config;

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The first arguments that mean a damasmus command rather than a compiler.
const COMMANDS: &[&str] = &["measure", "dedup", "prune", "cache", "server", "install", "uninstall", "help"];

/// Whether `damasmus` was started by Cargo as `RUSTC_WRAPPER`. Cargo passes the compiler as
/// the first argument: `rustc` from `PATH` or the path in `RUSTC`, whatever its name.
pub fn invoked_as_wrapper(args: &[OsString]) -> bool {
  args.get(1).is_some_and(|first| {
    let text = first.to_string_lossy();
    if text.starts_with('-') || COMMANDS.contains(&text.as_ref()) {
      return false;
    }
    let name = Path::new(first).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.starts_with("rustc") || name.starts_with("clippy-driver") || Path::new(first).is_file()
  })
}

/// Runs `program args` uncached for the crate `crate_name`. With a heartbeat set it runs as
/// a child, so this process is still there to report it. Without one it replaces this
/// process.
fn pass_through(program: &OsString, args: &[OsString], crate_name: &str) -> i32 {
  let Some(interval) = heartbeat_interval() else {
    return exec(program, args);
  };
  let mut child = match Command::new(program).args(args).spawn() {
    Ok(child) => child,
    Err(error) => {
      let _ = writeln!(io::stderr(), "damasmus: could not run {}: {error}", program.to_string_lossy());
      return 1;
    }
  };
  let _heartbeat = Heartbeat::start(crate_name, interval);
  match child.wait() {
    Ok(status) => exit_code(status),
    Err(error) => {
      let _ = writeln!(io::stderr(), "damasmus: could not wait for {}: {error}", program.to_string_lossy());
      1
    }
  }
}

/// The exit code to leave with for a child's status. A child killed by a signal leaves with
/// 128 plus the signal, as a shell reports it.
fn exit_code(status: std::process::ExitStatus) -> i32 {
  use std::os::unix::process::ExitStatusExt;
  status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

/// How often to report a rustc that is still running, from `DAMASMUS_HEARTBEAT_SECS`. Unset,
/// empty, zero or unparseable means never.
fn heartbeat_interval() -> Option<Duration> {
  let secs: u64 = std::env::var(HEARTBEAT_SECS).ok()?.trim().parse().ok()?;
  (secs > 0).then(|| Duration::from_secs(secs))
}

const HEARTBEAT_SECS: &str = "DAMASMUS_HEARTBEAT_SECS";

/// Writes a line to stderr each interval until dropped. A supervisor that stops a build after
/// a stretch with no output sees a long compile or link as running. Cargo passes a line from
/// rustc's stderr that is not JSON through as it is.
struct Heartbeat {
  stop: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
  thread: Option<thread::JoinHandle<()>>,
}

impl Heartbeat {
  fn start(crate_name: &str, interval: Duration) -> Self {
    let stop = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let signal = stop.clone();
    let crate_name = crate_name.to_string();
    let started = Instant::now();
    let thread = thread::spawn(move || {
      let (lock, condvar) = &*signal;
      let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
      loop {
        let (guard, timeout) = condvar.wait_timeout(stopped, interval).unwrap_or_else(|e| e.into_inner());
        stopped = guard;
        if *stopped {
          return;
        }
        if timeout.timed_out() {
          let _ = writeln!(
            io::stderr(),
            "damasmus: rustc is still running for {crate_name} ({}s)",
            started.elapsed().as_secs()
          );
        }
      }
    });
    Self { stop, thread: Some(thread) }
  }
}

impl Drop for Heartbeat {
  fn drop(&mut self) {
    let (lock, condvar) = &*self.stop;
    *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
    condvar.notify_all();
    if let Some(thread) = self.thread.take() {
      let _ = thread.join();
    }
  }
}

/// Replaces this process with `program args`, keeping stdio and the exit status. Only
/// returns when the exec fails.
fn exec(program: &OsString, args: &[OsString]) -> i32 {
  let error = Command::new(program).args(args).exec();
  let _ = writeln!(io::stderr(), "damasmus: could not run {}: {error}", program.to_string_lossy());
  1
}

/// The context one wrapper invocation works in.
pub struct Context {
  pub state_dir: PathBuf,
  pub store: Store,
  pub declared: key::Declared,
}

impl Context {
  pub fn from_env() -> io::Result<Self> {
    let has_env = std::env::var_os("DAMASMUS_STATE_DIR").is_some() && std::env::var_os("DAMASMUS_STORE").is_some();
    let config = if has_env { Config::default() } else { Config::load()? };
    Ok(Self {
      state_dir: config.state_dir(),
      store: Store::new(config.store_dir()),
      declared: key::Declared::from_config(&config.cache),
    })
  }
}

/// Records in the target dir what prune judges its builds by. A compile is of a unit the
/// target dir does not have yet when its dep-info is not in the out-dir: rustc writes it on
/// every compile Cargo runs and a unit's hash is in its name. The lock is recorded for a
/// package of the workspace's own, which Cargo marks with `CARGO_PRIMARY_PACKAGE`. Failures
/// are ignored, since the build must not depend on them.
fn record_build(target: &Path, out_dir: &Path, inv: &Invocation) {
  if inv.crate_name.is_some() && inv.emit.iter().any(|e| e == "dep-info") && !out_dir.join(format!("{}.d", inv.stem())).exists() {
    // SAFETY: getppid has no preconditions.
    let cargo_pid = unsafe { libc::getppid() } as u32;
    let _ = crate::builds::record_new_unit(target, cargo_pid, std::time::SystemTime::now());
  }
  if std::env::var_os("CARGO_PRIMARY_PACKAGE").is_some()
    && let Some(manifest_dir) = std::env::var_os("CARGO_MANIFEST_DIR")
  {
    let _ = crate::builds::record_lock(target, Path::new(&manifest_dir));
  }
}

/// Runs one wrapped rustc invocation and returns the exit code to leave with.
pub fn run(args: Vec<OsString>) -> i32 {
  let rustc = &args[1];
  let rustc_args = &args[2..];
  if Path::new(rustc).file_name().is_some_and(|n| n.to_string_lossy().starts_with("clippy-driver")) {
    return pass_through(rustc, rustc_args, "-");
  }

  let inv = Invocation::parse(rustc_args);
  let ctx = match Context::from_env() {
    Ok(ctx) => ctx,
    Err(_) => return pass_through(rustc, rustc_args, inv.crate_name.as_deref().unwrap_or("-")),
  };
  if let Some(out_dir) = inv.out_dir.as_deref() {
    let triple = super::args::split(rustc_args)
      .into_iter()
      .find(|arg| arg.flag.as_deref() == Some("--target"))
      .map(|arg| arg.value.to_string_lossy().into_owned());
    if let Some(target) = crate::targets::target_dir(out_dir, triple.as_deref()) {
      crate::targets::record(&ctx.state_dir, &target);
      record_build(&target, out_dir, &inv);
    }
  }
  let crate_name = inv.crate_name.clone().unwrap_or_else(|| "-".to_string());
  if let Some(reason) = inv.uncacheable() {
    stats::record(&ctx.state_dir, Event::PassThrough, &crate_name, 0, reason);
    let mode = if super::client::local_mode() { Mode::Local } else { Mode::Server };
    telemetry::record(&ctx.state_dir, &Row::now('P', &crate_name, mode, Duration::ZERO, Phases::default()));
    return pass_through(rustc, &super::shadow::route(rustc_args), &crate_name);
  }

  let started = Instant::now();
  let mut phases = Phases::default();
  let (digests, mode): (Box<dyn Digests>, Mode) = super::client::digests(&ctx);
  let finish = |outcome: char, phases: Phases| telemetry::record(&ctx.state_dir, &Row::now(outcome, &crate_name, mode, started.elapsed(), phases));
  let out_dir = inv.out_dir.clone().expect("cacheable invocations have an out-dir");
  let names = inv.output_names();
  let cwd = match std::env::current_dir() {
    Ok(cwd) => cwd,
    Err(e) => {
      stats::record(&ctx.state_dir, Event::PassThrough, &crate_name, 0, &format!("cwd: {e}"));
      return pass_through(rustc, rustc_args, &crate_name);
    }
  };
  let roots = Roots {
    out_dir: out_dir.clone(),
    workspace: remapped_workspace(&cwd),
  };
  let compile_args = compile_args(rustc_args, &inv, &roots);

  let keying = Instant::now();
  let prepared = prepare(&ctx, Path::new(rustc), rustc_args, &inv, &cwd, &roots, digests.as_ref());
  phases.key = keying.elapsed();
  let (base, manifest) = match prepared {
    Ok(prepared) => prepared,
    Err(e) => {
      stats::record(&ctx.state_dir, Event::PassThrough, &crate_name, 0, &format!("key: {e}"));
      finish('P', phases);
      return pass_through(rustc, rustc_args, &crate_name);
    }
  };

  let lookup = || -> Option<crate::measure::Digest> {
    let (files, env) = ctx.store.manifest(&manifest, &roots)?;
    let (key, _) = key::finish(&base, &cwd, &roots, &key::from_manifest(files, env), digests.as_ref()).ok()?;
    serve(&ctx, &key, &roots, &names, inv.incremental.as_deref()).then_some(key)
  };
  let looking = Instant::now();
  let found = lookup();
  phases.lookup = looking.elapsed();
  if let Some(key) = found {
    stats::record(&ctx.state_dir, Event::Hit, &crate_name, started.elapsed().as_millis(), "direct");
    finish('H', phases);
    super::client::notify(&ctx, &key, true);
    return 0;
  }
  // Held until this process exits, so a concurrent compile of the same crate waits for this
  // one's entry instead of compiling it too.
  let waiting = Instant::now();
  let _in_flight = ctx.store.lock(&manifest).ok();
  phases.lock = waiting.elapsed();
  let looking = Instant::now();
  let found = lookup();
  phases.lookup += looking.elapsed();
  if let Some(key) = found {
    stats::record(&ctx.state_dir, Event::Hit, &crate_name, started.elapsed().as_millis(), "after waiting");
    finish('H', phases);
    super::client::notify(&ctx, &key, true);
    return 0;
  }

  let snapshot = inv
    .incremental
    .as_deref()
    .map(|root| super::incremental::Snapshot::take(root, &crate_name));
  let compile_started = std::time::SystemTime::now();
  let compiling = Instant::now();
  let compiled = compile(rustc, &super::shadow::route(&compile_args), &crate_name);
  phases.compile = compiling.elapsed();
  let (code, stdout, stderr) = match compiled {
    Ok(result) => result,
    Err(e) => {
      let _ = writeln!(io::stderr(), "damasmus: could not run {}: {e}", rustc.to_string_lossy());
      return 1;
    }
  };
  let millis = started.elapsed().as_millis();
  if code != 0 {
    stats::record(&ctx.state_dir, Event::Failed, &crate_name, millis, "");
    finish('F', phases);
    return code;
  }

  let session = snapshot.and_then(|s| s.new_session());
  let compiled = Compiled {
    stdout: &stdout,
    stderr: &stderr,
    started: compile_started,
    session: session.as_ref(),
  };
  let storing = Instant::now();
  let stored = store_compile(&ctx, &inv, &base, &cwd, &manifest, &roots, &names, &compiled, digests.as_ref());
  phases.store = storing.elapsed();
  let detail = match stored {
    Ok(Some(key)) => {
      super::client::notify(&ctx, &key, false);
      String::new()
    }
    Ok(None) => "not stored: an input changed during the compile".to_string(),
    Err(e) => format!("not stored: {e}"),
  };
  stats::record(&ctx.state_dir, Event::Miss, &crate_name, millis, &detail);
  finish('M', phases);
  0
}

/// What one rustc run left behind.
struct Compiled<'a> {
  stdout: &'a [u8],
  stderr: &'a [u8],
  started: std::time::SystemTime,
  /// The incremental session the compile finalized, when it was incremental.
  session: Option<&'a super::incremental::Session>,
}

/// Keys a finished compile by the dep-info it wrote and stores it with its manifest. `None`
/// when an input was modified after the compile started, since the stored outputs might then
/// not match the contents the key hashes.
#[allow(clippy::too_many_arguments)]
fn store_compile(
  ctx: &Context,
  inv: &Invocation,
  base: &key::Base,
  cwd: &Path,
  manifest: &crate::measure::Digest,
  roots: &Roots,
  names: &[String],
  compiled: &Compiled,
  digests: &dyn Digests,
) -> io::Result<Option<crate::measure::Digest>> {
  let dep_info = key::parse_dep_info(&std::fs::read_to_string(roots.out_dir.join(format!("{}.d", inv.stem())))?);
  let (key, inputs) = key::finish(base, cwd, roots, &dep_info, digests)?;
  // Checked after hashing: a file unmodified since the compile started was hashed with the
  // contents the compile read.
  for file in &dep_info.files {
    let modified = std::fs::metadata(cwd.join(file))?.modified()?;
    if modified > compiled.started {
      return Ok(None);
    }
  }
  let package = std::env::var("CARGO_PKG_NAME").ok();
  let _ = super::explain::record(&ctx.state_dir, package.as_deref(), inv.crate_name.as_deref().unwrap_or("-"), &key, &inputs);
  ctx.store.put(&key, roots, names, compiled.stdout, compiled.stderr, compiled.session)?;
  let env: Vec<String> = dep_info.env.keys().cloned().collect();
  ctx.store.put_manifest(manifest, roots, &dep_info.files, &env)?;
  Ok(Some(key))
}

/// Restores an entry's outputs and its incremental session, then replays its output. False
/// when there is no entry or its outputs could not be restored, in which case the caller
/// compiles. A session that cannot be restored only costs the next edit its reuse.
fn serve(ctx: &Context, key: &crate::measure::Digest, roots: &Roots, names: &[String], incremental: Option<&Path>) -> bool {
  let Some(entry) = ctx.store.get(key, names) else { return false };
  let replayed = entry
    .restore(roots, names)
    .and_then(|()| Ok((entry.stdout(roots)?, entry.stderr(roots)?)));
  match replayed {
    Ok((stdout, stderr)) => {
      if let Some(root) = incremental {
        let _ = entry.restore_incremental(root);
      }
      let dylib = format!(".{}", std::env::consts::DLL_EXTENSION);
      for name in names.iter().filter(|n| n.ends_with(&dylib)) {
        if let Some(stored) = entry.plain(name) {
          let _ = super::shadow::link_restored(&roots.out_dir, name, &stored);
        }
      }
      let _ = io::stdout().write_all(&stdout);
      let _ = io::stderr().write_all(&stderr);
      true
    }
    Err(_) => false,
  }
}

/// The key's source-independent base and the manifest key.
fn prepare(
  ctx: &Context,
  rustc: &Path,
  args: &[OsString],
  inv: &Invocation,
  cwd: &Path,
  roots: &Roots,
  digests: &dyn Digests,
) -> io::Result<(key::Base, crate::measure::Digest)> {
  let version = key::rustc_version(rustc, &ctx.state_dir)?;
  let base = key::base(&version, args, inv, cwd, roots, &ctx.declared, digests)?;
  let manifest = key::manifest_key(&base);
  Ok((base, manifest))
}

/// The working directory when rustc should remap it: any directory outside Cargo home, whose
/// registry and git checkouts sit at the same path in every project.
fn remapped_workspace(cwd: &Path) -> Option<PathBuf> {
  let cargo_home = crate::install::cargo_home();
  let cargo_home = cargo_home.canonicalize().unwrap_or(cargo_home);
  (!cwd.starts_with(&cargo_home)).then(|| cwd.to_path_buf())
}

/// The arguments rustc runs with on a miss. A remapped workspace becomes `.` and the build
/// root `target/<profile>` in every path rustc writes, so outputs match across checkouts and
/// target dirs. The more specific build root goes last, since rustc applies the last match.
/// On macOS a proc-macro dylib gets an install name that does not depend on its path.
fn compile_args(args: &[OsString], inv: &Invocation, roots: &Roots) -> Vec<OsString> {
  let mut out = args.to_vec();
  if let Some(workspace) = &roots.workspace {
    let mut remap = OsString::from("--remap-path-prefix=");
    remap.push(workspace);
    remap.push("=.");
    out.push(remap);
  }
  if let Some(root) = super::store::build_root(&roots.out_dir) {
    let mut remap = OsString::from("--remap-path-prefix=");
    remap.push(root);
    remap.push("=target/");
    remap.push(root.file_name().unwrap_or_default());
    out.push(remap);
  }
  if cfg!(target_os = "macos") && inv.crate_types.iter().any(|t| t == "proc-macro") {
    out.push(OsString::from("-C"));
    out.push(OsString::from(format!(
      "link-arg=-Wl,-install_name,@rpath/lib{}.{}",
      inv.stem(),
      std::env::consts::DLL_EXTENSION
    )));
  }
  out
}

/// Pipes one child stream through to ours as it arrives and keeps a copy.
fn tee<R: Read + Send + 'static, W: Write>(mut from: R, mut to: impl FnMut() -> W + Send + 'static) -> thread::JoinHandle<Vec<u8>> {
  thread::spawn(move || {
    let mut kept = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
      match from.read(&mut buf) {
        Ok(0) | Err(_) => break,
        Ok(n) => {
          let mut out = to();
          let _ = out.write_all(&buf[..n]);
          let _ = out.flush();
          kept.extend_from_slice(&buf[..n]);
        }
      }
    }
    kept
  })
}

/// Runs rustc, forwarding its output as it arrives so Cargo sees each artifact notice when
/// rustc writes it. Returns the exit code with both streams.
fn compile(rustc: &OsString, args: &[OsString], crate_name: &str) -> io::Result<(i32, Vec<u8>, Vec<u8>)> {
  let mut child = Command::new(rustc)
    .args(args)
    .stdin(Stdio::inherit())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
  let out = tee(child.stdout.take().expect("piped"), io::stdout);
  let err = tee(child.stderr.take().expect("piped"), io::stderr);
  let heartbeat = heartbeat_interval().map(|interval| Heartbeat::start(crate_name, interval));
  let status = child.wait()?;
  drop(heartbeat);
  let stdout = out.join().unwrap_or_default();
  let stderr = err.join().unwrap_or_default();
  Ok((status.code().unwrap_or(1), stdout, stderr))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Hashes a file's contents, after saving a new version of one file. It does not hash
  /// through [`key::Direct`], whose counters other tests read.
  struct EditsBeforeHashing {
    source: PathBuf,
  }

  impl Digests for EditsBeforeHashing {
    fn digest(&self, path: &Path) -> io::Result<crate::measure::Digest> {
      if path == self.source {
        thread::sleep(Duration::from_millis(20));
        std::fs::write(path, "pub fn edited() {}\n")?;
      }
      Ok(*blake3::hash(&std::fs::read(path)?).as_bytes())
    }
  }

  #[test]
  fn a_compile_whose_source_is_saved_again_before_it_is_keyed_is_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let out_dir = root.join("target/debug/deps");
    let source = root.join("src/lib.rs");
    std::fs::create_dir_all(&out_dir).unwrap();
    std::fs::create_dir_all(source.parent().unwrap()).unwrap();
    std::fs::write(&source, "pub fn original() {}\n").unwrap();
    std::fs::write(out_dir.join("libx-1.rmeta"), "compiled from the original").unwrap();
    std::fs::write(
      out_dir.join("x-1.d"),
      format!("{0}/libx-1.rmeta: {1}\n\n{1}:\n", out_dir.display(), source.display()),
    )
    .unwrap();

    let raw: Vec<OsString> = [
      "--crate-name",
      "x",
      &source.to_string_lossy(),
      "--crate-type",
      "lib",
      "--emit=dep-info,metadata",
      "-C",
      "extra-filename=-1",
      "--out-dir",
      &out_dir.to_string_lossy(),
    ]
    .iter()
    .map(OsString::from)
    .collect();
    let inv = Invocation::parse(&raw);
    let roots = Roots { out_dir, workspace: None };
    let ctx = Context {
      state_dir: root.join("state"),
      store: Store::new(root.join("store")),
      declared: key::Declared::default(),
    };
    let digests = EditsBeforeHashing { source };
    let base = key::base(b"rustc 1.0", &raw, &inv, &root, &roots, &ctx.declared, &digests).unwrap();
    let manifest = key::manifest_key(&base);
    let names = inv.output_names();
    let compiled = Compiled {
      stdout: b"",
      stderr: b"",
      started: std::time::SystemTime::now(),
      session: None,
    };

    let stored = store_compile(&ctx, &inv, &base, &root, &manifest, &roots, &names, &compiled, &digests).unwrap();
    assert_eq!(stored, None, "the stored outputs would be the original's under the edited file's key");
  }
}
