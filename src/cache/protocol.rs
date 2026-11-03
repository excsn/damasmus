use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// One request per line, JSON, over the server's Unix socket.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
  Ping,
  /// Digests of these files, from the server's memo or hashed on its workers.
  Digest { paths: Vec<PathBuf> },
  /// A wrapper's lookup outcome, for the server's counters.
  Outcome { hit: bool },
  Stats,
  Stop,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "reply", rename_all = "snake_case")]
pub enum Response {
  Pong { pid: u32, version: String },
  /// Hex digests in request order. `None` for a file that could not be read.
  Digests { digests: Vec<Option<String>> },
  Stats(ServerStats),
  Ok,
  Error { message: String },
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ServerStats {
  pub pid: u32,
  pub uptime_secs: u64,
  pub hits: u64,
  pub misses: u64,
  pub digests_from_memo: u64,
  pub digests_hashed: u64,
  pub memo_entries: u64,
}

pub fn socket_path(state_dir: &Path) -> PathBuf {
  state_dir.join("server.sock")
}

pub fn lock_path(state_dir: &Path) -> PathBuf {
  state_dir.join("server.lock")
}

pub fn to_hex(digest: &[u8; 32]) -> String {
  digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn from_hex(text: &str) -> Option<[u8; 32]> {
  if text.len() != 64 {
    return None;
  }
  let mut out = [0u8; 32];
  for (i, byte) in out.iter_mut().enumerate() {
    *byte = u8::from_str_radix(text.get(i * 2..i * 2 + 2)?, 16).ok()?;
  }
  Some(out)
}
