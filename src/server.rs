use crate::cache::protocol::{Request, Response, ServerStats, lock_path, socket_path, to_hex};
use crate::cache::store::Store;
use crate::pool::Service;

use fibre_cache::{Cache, CacheBuilder};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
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
}

/// `(path, length, mtime in ns, inode)`: a digest stays valid while all four match.
type Stamp = (PathBuf, u64, i64, u64);

struct Shared {
  memo: Cache<Stamp, [u8; 32]>,
  hashers: Service<PathBuf, Option<[u8; 32]>>,
  started: Instant,
  last_request: parking_lot::Mutex<Instant>,
  hits: AtomicU64,
  misses: AtomicU64,
  from_memo: AtomicU64,
  hashed: AtomicU64,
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
  let file = File::options().create(true).truncate(false).write(true).open(lock_path(state_dir))?;
  // SAFETY: flock on a descriptor this function owns.
  let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
  if rc == 0 { Ok(Some(file)) } else { Ok(None) }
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
    let digest = self.hashers.call(path).await??;
    self.hashed.fetch_add(1, Ordering::Relaxed);
    if stamp(&key.0).as_ref() == Some(&key) {
      self.memo.insert(key, digest, 1);
    }
    Some(digest)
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
    started: Instant::now(),
    last_request: parking_lot::Mutex::new(Instant::now()),
    hits: AtomicU64::new(0),
    misses: AtomicU64::new(0),
    from_memo: AtomicU64::new(0),
    hashed: AtomicU64::new(0),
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
        match tokio::task::spawn_blocking(move || store.gc(budget, compress_after)).await {
          Ok(Ok(report)) => {
            tracing::info!(
              compressed = report.compressed_files,
              saved = report.compressed_saved,
              entries = report.removed_entries,
              bytes = report.removed_bytes,
              "store gc"
            );
            true
          }
          _ => false,
        }
      })
    })
    .await;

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
