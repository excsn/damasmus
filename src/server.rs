use crate::cache::protocol::{Request, Response, ServerStats, lock_path, socket_path, to_hex};
use crate::cache::store::Store;
use crate::pool::Service;

use fibre_cache::{Cache, CacheBuilder};
use std::fs::File;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

#[derive(Debug, Clone)]
pub struct ServerOptions {
  pub state_dir: PathBuf,
  pub store_dir: PathBuf,
  pub budget_bytes: u64,
  /// How long an unshared entry goes unused before GC compresses it.
  pub compress_after: Duration,
  pub threads: usize,
  /// The server exits after this long without a request.
  pub idle: Duration,
  pub gc_every: Duration,
  /// When the server prunes target dirs by itself. `None` never.
  pub prune: Option<PruneSchedule>,
}

/// What the server prunes by itself and how often: the target dirs builds have recorded in
/// the state dir, plus the ones under `roots`.
#[derive(Debug, Clone)]
pub struct PruneSchedule {
  pub roots: Vec<PathBuf>,
  /// [`crate::prune::PruneOptions::keep_builds`] for these prunes.
  pub keep_builds: usize,
  /// [`crate::prune::PruneOptions::fallback`] for these prunes.
  pub fallback: Duration,
  /// [`crate::prune::PruneOptions::max_size`] for these prunes.
  pub max_size: Option<u64>,
  /// A prune runs once this long has passed since the last one. The last one may have been
  /// run by an earlier server on the same state dir.
  pub every: Duration,
  /// How often the server looks whether a prune is due.
  pub check_every: Duration,
}

/// The file in the state dir whose modification time is when the last scheduled prune finished.
const LAST_PRUNE: &str = "prune.last";

/// How long ago the last scheduled prune on this state dir finished. `None` when there was
/// none or its time is ahead of the clock.
fn since_last_prune(state_dir: &Path) -> Option<Duration> {
  let finished = std::fs::metadata(state_dir.join(LAST_PRUNE)).and_then(|m| m.modified()).ok()?;
  SystemTime::now().duration_since(finished).ok()
}

/// Prunes the recorded target dirs and the schedule's roots if a prune is due. `None` when
/// none was due or there is nothing to prune yet.
async fn scheduled_prune(state_dir: PathBuf, schedule: PruneSchedule, threads: usize) -> Option<io::Result<crate::prune::PruneReport>> {
  if since_last_prune(&state_dir).is_some_and(|since| since < schedule.every) {
    return None;
  }
  let mut roots = schedule.roots;
  roots.extend(crate::targets::known(&state_dir));
  if roots.is_empty() {
    return None;
  }
  let options = crate::prune::PruneOptions {
    roots,
    threads,
    keep_builds: schedule.keep_builds,
    fallback: schedule.fallback,
    max_size: schedule.max_size,
    dry_run: false,
  };
  // A prune reads and removes files for seconds, so it runs off the threads that answer wrappers.
  let runtime = tokio::runtime::Handle::current();
  let report = tokio::task::spawn_blocking(move || runtime.block_on(crate::prune::prune(&options)))
    .await
    .unwrap_or_else(|e| Err(io::Error::other(e)));
  if report.is_ok() {
    let _ = File::create(state_dir.join(LAST_PRUNE));
  }
  Some(report)
}

/// `(path, length, mtime in ns, inode)`: a digest stays valid while all four match.
type Stamp = (PathBuf, u64, i64, u64);

/// A hash one request started that others asking for the same file wait on.
type InFlight = Arc<tokio::sync::OnceCell<Option<[u8; 32]>>>;

struct Shared {
  memo: Cache<Stamp, [u8; 32]>,
  hashers: Service<PathBuf, Option<[u8; 32]>>,
  hashing: parking_lot::Mutex<std::collections::HashMap<Stamp, InFlight>>,
  started: Instant,
  last_request: parking_lot::Mutex<Instant>,
  hits: AtomicU64,
  misses: AtomicU64,
  from_memo: AtomicU64,
  hashed: AtomicU64,
  prunes: AtomicU64,
  pruned_bytes: AtomicU64,
  state_dir: PathBuf,
  stop: Notify,
}

fn stamp(path: &Path) -> Option<Stamp> {
  let meta = std::fs::metadata(path).ok()?;
  Some((
    path.to_path_buf(),
    meta.len(),
    meta.mtime() * 1_000_000_000 + meta.mtime_nsec(),
    meta.ino(),
  ))
}

fn hash(path: PathBuf) -> Option<[u8; 32]> {
  let mut hasher = blake3::Hasher::new();
  hasher.update_reader(File::open(&path).ok()?).ok()?;
  Some(*hasher.finalize().as_bytes())
}

/// Takes the server lock without waiting. `None` when another server holds it.
fn take_lock(state_dir: &Path) -> io::Result<Option<File>> {
  std::fs::create_dir_all(state_dir)?;
  let file = crate::flock::open(&lock_path(state_dir))?;
  Ok(crate::flock::try_exclusive(&file).then_some(file))
}

impl Shared {
  async fn digests(self: &Arc<Self>, paths: Vec<PathBuf>) -> Vec<Option<String>> {
    let mut tasks = tokio::task::JoinSet::new();
    for (i, path) in paths.into_iter().enumerate() {
      let shared = Arc::clone(self);
      tasks.spawn(async move { (i, shared.digest(path).await) });
    }
    let mut out = Vec::new();
    while let Some(done) = tasks.join_next().await {
      if let Ok((i, digest)) = done {
        if out.len() <= i {
          out.resize(i + 1, None);
        }
        out[i] = digest.map(|d| to_hex(&d));
      }
    }
    out
  }

  async fn digest(&self, path: PathBuf) -> Option<[u8; 32]> {
    let key = stamp(&path)?;
    if let Some(digest) = self.memo.get(&key, |d| *d) {
      self.from_memo.fetch_add(1, Ordering::Relaxed);
      return Some(digest);
    }
    let flight = Arc::clone(self.hashing.lock().entry(key.clone()).or_default());
    let digest = *flight
      .get_or_init(|| async {
        let digest = self.hashers.call(path).await.flatten()?;
        self.hashed.fetch_add(1, Ordering::Relaxed);
        if stamp(&key.0).as_ref() == Some(&key) {
          self.memo.insert(key.clone(), digest, 1);
        }
        Some(digest)
      })
      .await;
    let mut hashing = self.hashing.lock();
    if hashing.get(&key).is_some_and(|current| Arc::ptr_eq(current, &flight)) {
      hashing.remove(&key);
    }
    digest
  }

  async fn answer(self: &Arc<Self>, request: Request) -> Response {
    match request {
      Request::Ping => Response::Pong {
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION").to_string(),
      },
      Request::Digest { paths } => Response::Digests {
        digests: self.digests(paths).await,
      },
      Request::Outcome { hit } => {
        if hit {
          self.hits.fetch_add(1, Ordering::Relaxed);
        } else {
          self.misses.fetch_add(1, Ordering::Relaxed);
        }
        Response::Ok
      }
      Request::Stats => Response::Stats(ServerStats {
        pid: std::process::id(),
        uptime_secs: self.started.elapsed().as_secs(),
        hits: self.hits.load(Ordering::Relaxed),
        misses: self.misses.load(Ordering::Relaxed),
        digests_from_memo: self.from_memo.load(Ordering::Relaxed),
        digests_hashed: self.hashed.load(Ordering::Relaxed),
        memo_entries: self.memo.metrics().current_cost,
        prunes: self.prunes.load(Ordering::Relaxed),
        pruned_bytes: self.pruned_bytes.load(Ordering::Relaxed),
        last_prune_secs_ago: since_last_prune(&self.state_dir).map(|since| since.as_secs()),
      }),
      Request::Stop => {
        self.stop.notify_one();
        Response::Ok
      }
    }
  }
}

async fn connection(shared: Arc<Shared>, stream: UnixStream) {
  let (read, mut write) = stream.into_split();
  let mut lines = BufReader::new(read).lines();
  while let Ok(Some(line)) = lines.next_line().await {
    *shared.last_request.lock() = Instant::now();
    let response = match serde_json::from_str::<Request>(&line) {
      Ok(request) => shared.answer(request).await,
      Err(e) => Response::Error { message: e.to_string() },
    };
    let mut out = serde_json::to_vec(&response).unwrap_or_default();
    out.push(b'\n');
    if write.write_all(&out).await.is_err() {
      break;
    }
  }
}

/// Runs the server until it is stopped or sits idle for `idle`, never when `idle` is zero. Returns at once when
/// another server already serves this state dir.
pub async fn serve(options: ServerOptions) -> io::Result<()> {
  let Some(_lock) = take_lock(&options.state_dir)? else {
    tracing::info!("another damasmus server holds {}", lock_path(&options.state_dir).display());
    return Ok(());
  };
  let socket = socket_path(&options.state_dir);
  let _ = std::fs::remove_file(&socket);
  let listener = UnixListener::bind(&socket)?;

  let memo = CacheBuilder::default()
    .capacity(2_000_000)
    .build()
    .map_err(|e| io::Error::other(format!("{e:?}")))?;
  let shared = Arc::new(Shared {
    memo,
    hashers: Service::new(options.threads, options.threads * 4, hash),
    hashing: parking_lot::Mutex::new(std::collections::HashMap::new()),
    started: Instant::now(),
    last_request: parking_lot::Mutex::new(Instant::now()),
    hits: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    from_memo: AtomicU64::new(0),
    hashed: AtomicU64::new(0),
    prunes: AtomicU64::new(0),
    pruned_bytes: AtomicU64::new(0),
    state_dir: options.state_dir.clone(),
    stop: Notify::new(),
  });

  let scheduler = turnkeeper::TurnKeeper::builder()
    .max_workers(1)
    .build()
    .map_err(|e| io::Error::other(format!("{e:?}")))?;
  let store = Store::new(options.store_dir.clone());
  let budget = options.budget_bytes;
  let compress_after = options.compress_after;
  let gc = turnkeeper::job::TKJobRequest::from_interval("store gc", options.gc_every, 0);
  let _ = scheduler
    .add_job_async(gc, move || {
      let store = store.clone();
      Box::pin(async move {
        let started = Instant::now();
        match tokio::task::spawn_blocking(move || store.gc(budget, compress_after)).await {
          Ok(Ok(report)) => {
            tracing::info!(
              ms = started.elapsed().as_millis() as u64,
              compressed = report.compressed_files,
              saved = report.compressed_saved,
              entries = report.removed_entries,
              bytes = report.removed_bytes,
              manifests = report.removed_manifests,
              locks = report.removed_locks,
              temps = report.removed_temps,
              "store gc"
            );
            true
          }
          Ok(Err(e)) => {
            tracing::warn!(error = %e, "store gc");
            false
          }
          Err(e) => {
            tracing::warn!(error = %e, "store gc");
            false
          }
        }
      })
    })
    .await;

  if let Some(schedule) = options.prune.clone() {
    let state_dir = options.state_dir.clone();
    let threads = options.threads;
    let counters = Arc::clone(&shared);
    let check = turnkeeper::job::TKJobRequest::from_interval("target dir prune", schedule.check_every, 0);
    let _ = scheduler
      .add_job_async(check, move || {
        let (state_dir, schedule, counters) = (state_dir.clone(), schedule.clone(), Arc::clone(&counters));
        Box::pin(async move {
          let started = Instant::now();
          match scheduled_prune(state_dir, schedule, threads).await {
            None => true,
            Some(Ok(report)) => {
              let ms = started.elapsed().as_millis() as u64;
              let freed = report.removed_bytes + report.removed_artifact_bytes + report.removed_object_bytes + report.removed_shadow_bytes;
              counters.prunes.fetch_add(1, Ordering::Relaxed);
              counters.pruned_bytes.fetch_add(report.disk_freed, Ordering::Relaxed);
              tracing::info!(
                ms,
                incremental = report.removed_units,
                units = report.removed_artifact_units,
                toolchain = report.rule(crate::prune::Rule::Toolchain).0,
                unlisted = report.rule(crate::prune::Rule::Unlisted).0,
                replaced = report.rule(crate::prune::Rule::Replaced).0,
                orphaned = report.rule(crate::prune::Rule::Orphaned).0,
                size_cap = report.rule(crate::prune::Rule::SizeCap).0,
                over_cap = report.over_cap_targets,
                objects = report.removed_objects,
                shadow_links = report.removed_shadow_links,
                bytes = freed,
                disk = report.disk_freed,
                busy = report.busy_targets,
                unsettled = report.unsettled_targets,
                errors = report.errors.len(),
                "target dir prune"
              );
              true
            }
            Some(Err(e)) => {
              tracing::warn!(error = %e, "target dir prune");
              false
            }
          }
        })
      })
      .await;
  }

  tracing::info!(socket = %socket.display(), "damasmus server listening");
  loop {
    let idle_left = options.idle.saturating_sub(shared.last_request.lock().elapsed());
    let idle_wait = async {
      if options.idle.is_zero() {
        std::future::pending::<()>().await;
      }
      tokio::time::sleep(idle_left.max(Duration::from_millis(10))).await;
    };
    tokio::select! {
      accepted = listener.accept() => {
        if let Ok((stream, _)) = accepted {
          tokio::spawn(connection(Arc::clone(&shared), stream));
        }
      }
      _ = shared.stop.notified() => break,
      _ = idle_wait => {
        if shared.last_request.lock().elapsed() >= options.idle {
          tracing::info!("idle, exiting");
          break;
        }
      }
    }
  }

  let _ = std::fs::remove_file(&socket);
  let _ = scheduler.shutdown_force(Some(Duration::from_secs(1))).await;
  Ok(())
}

/// Starts a detached `damasmus server` in its own session, with stdio closed. Refuses any
/// binary not named `damasmus`, so a test harness never starts copies of itself.
pub fn spawn_background(exe: &Path) -> io::Result<std::process::Child> {
  use std::os::unix::process::CommandExt;
  use std::process::{Command, Stdio};
  if exe.file_name().is_none_or(|name| name != "damasmus") {
    return Err(io::Error::new(
      io::ErrorKind::Unsupported,
      format!("{} is not damasmus", exe.display()),
    ));
  }
  let mut command = Command::new(exe);
  command
    .arg("server")
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
  // SAFETY: setsid is async-signal-safe and touches no memory of this process.
  unsafe {
    command.pre_exec(|| {
      libc::setsid();
      Ok(())
    });
  }
  command.spawn()
}
