use super::key::{Digests, Direct};
use super::telemetry::Mode;
use super::protocol::{Request, Response, failed_marker_path, from_hex, socket_path, socket_path_usable};
use super::wrapper::Context;
use crate::measure::Digest;

use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How long one request may take before the wrapper gives up on the server and hashes the
/// rest itself.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a wrapper waits for a server it just started to come up.
const STARTUP_WAIT: Duration = Duration::from_millis(1500);
/// How long wrappers skip starting a server after one never answered.
pub const FAILED_BACKOFF: Duration = Duration::from_secs(30);

/// A connection to the damasmus server. A request that fails ends it: a reply that arrives
/// after its timeout would otherwise be read as the answer to the next request.
pub struct Client {
  stream: Mutex<Option<BufReader<UnixStream>>>,
}

impl Client {
  pub fn connect(state_dir: &Path) -> io::Result<Self> {
    let stream = UnixStream::connect(socket_path(state_dir))?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
    Ok(Self {
      stream: Mutex::new(Some(BufReader::new(stream))),
    })
  }

  /// Connects, starting a server when none answers. Gives up at once when no server can
  /// listen at this state dir: its socket path is too long or a server started there within
  /// the last [`FAILED_BACKOFF`] never answered.
  pub fn connect_or_start(state_dir: &Path) -> io::Result<Self> {
    if !socket_path_usable(&socket_path(state_dir)) {
      return Err(io::Error::new(io::ErrorKind::InvalidInput, "socket path too long"));
    }
    if let Ok(client) = Self::connect(state_dir) {
      return Ok(client);
    }
    let marker = failed_marker_path(state_dir);
    let recently_failed = std::fs::metadata(&marker)
      .and_then(|m| m.modified())
      .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < FAILED_BACKOFF));
    if recently_failed {
      return Err(io::Error::other("a server started here recently never answered"));
    }

    let mut child = crate::server::spawn_background(&std::env::current_exe()?)?;
    let deadline = Instant::now() + STARTUP_WAIT;
    loop {
      match Self::connect(state_dir) {
        Ok(client) => return Ok(client),
        Err(e) if Instant::now() >= deadline => {
          let _ = std::fs::create_dir_all(state_dir);
          let _ = std::fs::write(&marker, b"");
          return Err(e);
        }
        Err(_) => {
          // A spawned server that finds another holding the lock exits at once; reaping it
          // here keeps it from lingering as a zombie while that other server comes up.
          let _ = child.try_wait();
          std::thread::sleep(Duration::from_millis(15));
        }
      }
    }
  }

  pub fn request(&self, request: &Request) -> io::Result<Response> {
    let mut connection = self.stream.lock().map_err(|_| io::Error::other("client lock poisoned"))?;
    let Some(stream) = connection.as_mut() else {
      return Err(io::Error::new(io::ErrorKind::NotConnected, "an earlier request failed on this connection"));
    };
    let answer = exchange(stream, request);
    if answer.is_err() {
      *connection = None;
    }
    answer
  }
}

fn exchange(stream: &mut BufReader<UnixStream>, request: &Request) -> io::Result<Response> {
  let mut line = serde_json::to_vec(request).map_err(io::Error::other)?;
  line.push(b'\n');
  stream.get_mut().write_all(&line)?;
  let mut reply = String::new();
  if stream.read_line(&mut reply)? == 0 {
    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "server closed the connection"));
  }
  serde_json::from_str(&reply).map_err(io::Error::other)
}

/// Digests from the server, falling back to hashing here for any request it cannot answer.
pub struct ServerDigests {
  client: Client,
}

impl Digests for ServerDigests {
  fn digest(&self, path: &Path) -> io::Result<Digest> {
    self.digest_many(&[path.to_path_buf()]).pop().unwrap_or_else(|| Direct.digest(path))
  }

  fn digest_many(&self, paths: &[PathBuf]) -> Vec<io::Result<Digest>> {
    if paths.is_empty() {
      return Vec::new();
    }
    let started = std::time::Instant::now();
    let answer = self.client.request(&Request::Digest { paths: paths.to_vec() });
    match answer {
      Ok(Response::Digests { digests }) if digests.len() == paths.len() => {
        super::telemetry::server_answered(paths.len(), started);
        digests
          .into_iter()
          .zip(paths)
          .map(|(digest, path)| match digest.as_deref().and_then(from_hex) {
            Some(d) => Ok(d),
            None => Direct.digest(path),
          })
          .collect()
      }
      answer => {
        super::telemetry::server_failed(answer.as_ref().err(), started);
        paths.iter().map(|p| Direct.digest(p)).collect()
      }
    }
  }
}

/// Whether this invocation runs without the server: `DAMASMUS_MODE=local`.
pub fn local_mode() -> bool {
  std::env::var("DAMASMUS_MODE").is_ok_and(|m| m == "local")
}

/// File digests for one invocation: from the server in server mode, hashed here in local
/// mode or when no server can be reached.
pub fn digests(ctx: &Context) -> (Box<dyn Digests>, Mode) {
  if local_mode() {
    return (Box::new(Direct), Mode::Local);
  }
  match Client::connect_or_start(&ctx.state_dir) {
    Ok(client) => (Box::new(ServerDigests { client }), Mode::Server),
    Err(_) => (Box::new(Direct), Mode::Unreachable),
  }
}

/// Tells the server about a lookup's outcome. Best effort: a missing server changes nothing.
pub fn notify(ctx: &Context, _key: &Digest, hit: bool) {
  if local_mode() {
    return;
  }
  if let Ok(client) = Client::connect(&ctx.state_dir) {
    let _ = client.request(&Request::Outcome { hit });
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::cache::telemetry::{Phases, Row};

  /// The digest counters are process globals, so tests that move them run one at a time.
  static COUNTERS: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

  fn counters() -> Row {
    Row::now('H', "-", Mode::Server, Duration::ZERO, Phases::default())
  }

  #[test]
  fn a_request_the_server_never_answers_is_hashed_here_and_counted_as_a_timeout() {
    let _counters = COUNTERS.lock();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("s");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(socket_path(&state)).unwrap();
    std::thread::spawn(move || {
      let (stream, _) = listener.accept().unwrap();
      std::thread::sleep(REQUEST_TIMEOUT * 2);
      drop(stream);
    });
    let file = dir.path().join("input.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let digests = ServerDigests { client: Client::connect(&state).unwrap() };

    let before = counters();
    let got = digests.digest_many(std::slice::from_ref(&file));
    let after = counters();

    assert_eq!((after.fallbacks - before.fallbacks, after.timeouts - before.timeouts), (1, 1));
    assert_eq!(after.direct_paths - before.direct_paths, 1);
    assert_eq!(after.server_paths, before.server_paths, "nothing the server answered");
    assert_eq!(got[0].as_ref().unwrap(), &Direct.digest(&file).unwrap());
  }

  #[test]
  fn a_reply_that_arrives_after_its_timeout_answers_no_later_request() {
    use std::io::{BufRead, BufReader, Write};
    let _counters = COUNTERS.lock();
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("s");
    std::fs::create_dir_all(&state).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(socket_path(&state)).unwrap();
    std::thread::spawn(move || {
      let (stream, _) = listener.accept().unwrap();
      let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
      let mut stream = stream;
      let late = format!("{{\"reply\":\"digests\",\"digests\":[\"{}\"]}}\n", "00".repeat(32));
      if lines.next().is_some() {
        std::thread::sleep(REQUEST_TIMEOUT + Duration::from_millis(500));
        let _ = stream.write_all(late.as_bytes());
      }
      while lines.next().is_some_and(|line| line.is_ok()) {
        let _ = stream.write_all(late.as_bytes());
      }
    });
    let first = dir.path().join("first.rs");
    let second = dir.path().join("second.rs");
    std::fs::write(&first, "fn first() {}\n").unwrap();
    std::fs::write(&second, "fn second() {}\n").unwrap();
    let digests = ServerDigests { client: Client::connect(&state).unwrap() };

    let timed_out = digests.digest_many(std::slice::from_ref(&first));
    assert_eq!(timed_out[0].as_ref().unwrap(), &Direct.digest(&first).unwrap());
    let next = digests.digest_many(std::slice::from_ref(&second));
    assert_eq!(next[0].as_ref().unwrap(), &Direct.digest(&second).unwrap(), "the late reply to the first request was taken as the second's");
  }
}
