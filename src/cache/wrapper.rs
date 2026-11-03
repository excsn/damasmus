use super::args::Invocation;
use super::key::{self, Digests};
use super::stats::{self, Event};
use super::store::Store;
use crate::config::Config;

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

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
}

impl Context {
  pub fn from_env() -> io::Result<Self> {
    let has_env = std::env::var_os("DAMASMUS_STATE_DIR").is_some() && std::env::var_os("DAMASMUS_STORE").is_some();
    let config = if has_env { Config::default() } else { Config::load()? };
    Ok(Self {
      state_dir: config.state_dir(),
      store: Store::new(config.store_dir()),
    })
  }
}

/// Runs one wrapped rustc invocation and returns the exit code to leave with.
pub fn run(args: Vec<OsString>) -> i32 {
  let rustc = &args[1];
  let rustc_args = &args[2..];
  if Path::new(rustc).file_name().is_some_and(|n| n.to_string_lossy().starts_with("clippy-driver")) {
    return exec(rustc, rustc_args);
  }

  let ctx = match Context::from_env() {
    Ok(ctx) => ctx,
    Err(_) => return exec(rustc, rustc_args),
  };
  let inv = Invocation::parse(rustc_args);
  let crate_name = inv.crate_name.clone().unwrap_or_else(|| "-".to_string());
  if let Some(reason) = inv.uncacheable() {
    stats::record(&ctx.state_dir, Event::PassThrough, &crate_name, 0, reason);
    return exec(rustc, rustc_args);
  }

  let started = Instant::now();
  let digests: Box<dyn Digests> = super::client::digests(&ctx);
  let out_dir = inv.out_dir.clone().expect("cacheable invocations have an out-dir");
  let names = inv.output_names();

  let prepared = prepare(&ctx, Path::new(rustc), rustc_args, &inv, digests.as_ref());
  let (base, cwd, manifest) = match prepared {
    Ok(prepared) => prepared,
    Err(e) => {
      stats::record(&ctx.state_dir, Event::PassThrough, &crate_name, 0, &format!("key: {e}"));
      return exec(rustc, rustc_args);
    }
  };

  if let Some(dep_info) = ctx
    .store
    .manifest(&manifest, &out_dir)
    .map(|(files, env)| key::from_manifest(files, env))
  {
    if let Ok(key) = key::finish(&base, &cwd, &out_dir, &dep_info, digests.as_ref()) {
      if serve(&ctx, &key, &out_dir, &names, inv.incremental.as_deref()) {
        stats::record(&ctx.state_dir, Event::Hit, &crate_name, started.elapsed().as_millis(), "direct");
        super::client::notify(&ctx, &key, true);
        return 0;
      }
    }
  }

  let snapshot = inv
    .incremental
    .as_deref()
    .map(|root| super::incremental::Snapshot::take(root, &crate_name));
  let compile_started = std::time::SystemTime::now();
  let (code, stdout, stderr) = match compile(rustc, rustc_args) {
    Ok(result) => result,
    Err(e) => {
      let _ = writeln!(io::stderr(), "damasmus: could not run {}: {e}", rustc.to_string_lossy());
      return 1;
    }
  };
  let millis = started.elapsed().as_millis();
  if code != 0 {
    stats::record(&ctx.state_dir, Event::Failed, &crate_name, millis, "");
    return code;
  }

  let session = snapshot.and_then(|s| s.new_session());
  let compiled = Compiled {
    stdout: &stdout,
    stderr: &stderr,
    started: compile_started,
    session: session.as_ref(),
  };
  let detail = match store_compile(&ctx, &inv, &base, &cwd, &manifest, &out_dir, &names, &compiled, digests.as_ref()) {
    Ok(Some(key)) => {
      super::client::notify(&ctx, &key, false);
      String::new()
    }
    Ok(None) => "not stored: an input changed during the compile".to_string(),
    Err(e) => format!("not stored: {e}"),
  };
  stats::record(&ctx.state_dir, Event::Miss, &crate_name, millis, &detail);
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
  base: &blake3::Hasher,
  cwd: &Path,
  manifest: &crate::measure::Digest,
  out_dir: &Path,
  names: &[String],
  compiled: &Compiled,
  digests: &dyn Digests,
) -> io::Result<Option<crate::measure::Digest>> {
  let dep_info = key::parse_dep_info(&std::fs::read_to_string(out_dir.join(format!("{}.d", inv.stem())))?);
  for file in &dep_info.files {
    let modified = std::fs::metadata(cwd.join(file))?.modified()?;
    if modified > compiled.started {
      return Ok(None);
    }
  }
  let key = key::finish(base, cwd, out_dir, &dep_info, digests)?;
  ctx.store.put(&key, out_dir, names, compiled.stdout, compiled.stderr, compiled.session)?;
  let env: Vec<String> = dep_info.env.keys().cloned().collect();
  ctx.store.put_manifest(manifest, out_dir, &dep_info.files, &env)?;
  Ok(Some(key))
}

/// Restores an entry's outputs and its incremental session, then replays its output. False
/// when there is no entry or its outputs could not be restored, in which case the caller
/// compiles. A session that cannot be restored only costs the next edit its reuse.
fn serve(ctx: &Context, key: &crate::measure::Digest, out_dir: &Path, names: &[String], incremental: Option<&Path>) -> bool {
  let Some(entry) = ctx.store.get(key, names) else { return false };
  let replayed = entry
    .restore(out_dir, names)
    .and_then(|()| Ok((entry.stdout(out_dir)?, entry.stderr(out_dir)?)));
  match replayed {
    Ok((stdout, stderr)) => {
      if let Some(root) = incremental {
        let _ = entry.restore_incremental(root);
      }
      let _ = io::stdout().write_all(&stdout);
      let _ = io::stderr().write_all(&stderr);
      true
    }
    Err(_) => false,
  }
}

/// The key's source-independent base, the working directory and the manifest key.
fn prepare(
  ctx: &Context,
  rustc: &Path,
  args: &[OsString],
  inv: &Invocation,
  digests: &dyn Digests,
) -> io::Result<(blake3::Hasher, PathBuf, crate::measure::Digest)> {
  let version = key::rustc_version(rustc, &ctx.state_dir)?;
  let cwd = std::env::current_dir()?;
  let base = key::base(&version, args, inv, &cwd, digests)?;
  let manifest = key::manifest_key(&base);
  Ok((base, cwd, manifest))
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
fn compile(rustc: &OsString, args: &[OsString]) -> io::Result<(i32, Vec<u8>, Vec<u8>)> {
  let mut child = Command::new(rustc)
    .args(args)
    .stdin(Stdio::inherit())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()?;
  let out = tee(child.stdout.take().expect("piped"), io::stdout);
  let err = tee(child.stderr.take().expect("piped"), io::stderr);
  let status = child.wait()?;
  let stdout = out.join().unwrap_or_default();
  let stderr = err.join().unwrap_or_default();
  Ok((status.code().unwrap_or(1), stdout, stderr))
}
