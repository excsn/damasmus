use clap::{Parser, Subcommand};
use damasmus::config::Config;
use damasmus::report::human;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
  /// Worker threads. Overrides the config; defaults to the number of CPUs.
  #[arg(long, global = true)]
  threads: Option<usize>,
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Report where the bytes in every Cargo target dir under ROOTS go and how many are exact
  /// duplicates. Reads only.
  Measure {
    /// Directories to search. Defaults to `roots` from the config and the target dirs builds
    /// have run in, or the current directory when there are none of either.
    roots: Vec<PathBuf>,
  },
  /// Replace exact duplicates in deps/ and build/ with copy-on-write clones of one copy.
  Dedup {
    /// Directories to search. Defaults to `roots` from the config and the target dirs builds
    /// have run in, or the current directory when there are none of either.
    roots: Vec<PathBuf>,
    /// Report what would be replaced and change nothing.
    #[arg(long)]
    dry_run: bool,
    /// Leave files written within this many seconds alone. Overrides the config.
    #[arg(long)]
    min_age_secs: Option<u64>,
    /// Print every replaced path with the copy it now shares blocks with.
    #[arg(long)]
    list: bool,
  },
  /// The rustc cache. Cargo uses it with `RUSTC_WRAPPER=damasmus`.
  Cache {
    #[command(subcommand)]
    command: CacheCommand,
  },
  /// The cache server: holds file digests in memory, runs store GC and prunes the target
  /// dirs builds ran in. Wrappers start it on their own; this runs it in the foreground.
  Server {
    /// Stop the running server.
    #[arg(long)]
    stop: bool,
    /// Print the running server's counters.
    #[arg(long)]
    status: bool,
    /// Exit after this many seconds without a request. 0 keeps it running.
    #[arg(long, default_value_t = 1800)]
    idle_secs: u64,
  },
  /// Make this binary Cargo's rustc-wrapper in the user's Cargo config.
  Install {
    /// Also run the cache server under the user's supervisor (launchd or systemd --user),
    /// started at login and restarted when it exits.
    #[arg(long)]
    server: bool,
    /// Replace a rustc-wrapper that is already set. Uninstall puts it back.
    #[arg(long)]
    replace: bool,
    /// Print the wrapper setting, the service and whether a server answers, and change nothing.
    #[arg(long)]
    status: bool,
  },
  /// Undo install: restore the previous rustc-wrapper and remove the supervised server.
  Uninstall,
  /// Remove what no recent build used: incremental state of crates not rebuilt lately, units
  /// recent builds do not need and object files no debug map names.
  Prune {
    /// Directories to search. Defaults to `roots` from the config and the target dirs builds
    /// have run in, or the current directory when there are none of either.
    roots: Vec<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    /// Keep what the last this many builds in each target dir compiled. Overrides the config.
    #[arg(long)]
    keep_builds: Option<usize>,
    /// How many days count as recent where a target dir has fewer recorded builds. Overrides the config.
    #[arg(long)]
    fallback_days: Option<u64>,
    /// Cap each target dir at this many GiB, 0 for no cap. Overrides the config.
    #[arg(long)]
    max_size_gib: Option<u64>,
  },
}

#[derive(Subcommand)]
enum CacheCommand {
  /// Hits, misses and pass-throughs recorded so far.
  Stats {
    /// Empty the stats log after printing it.
    #[arg(long)]
    reset: bool,
    /// Print sizes in bytes.
    #[arg(long)]
    bytes: bool,
  },
  /// Where wrapped invocations spent their time: each phase, the digest traffic and the requests the server did not answer.
  Telemetry {
    /// Only invocations that ended in the last this many minutes.
    #[arg(long)]
    since_minutes: Option<u64>,
    /// Only invocations of this crate.
    #[arg(long = "crate")]
    crate_name: Option<String>,
    /// How many of the slowest invocations to list.
    #[arg(long, default_value_t = 10)]
    slowest: usize,
    /// Empty the telemetry log after printing it.
    #[arg(long)]
    reset: bool,
  },
  /// Which key inputs changed between a crate's newest miss and the closest earlier one.
  Explain {
    /// The crate or package name.
    name: String,
  },
  /// Remove least recently used entries until the store fits its budget.
  Gc {
    /// Budget in GiB. Overrides the config.
    #[arg(long)]
    budget_gib: Option<u64>,
    /// Compress entries no target dir shares once unused this many hours. Overrides the config.
    #[arg(long)]
    compress_after_hours: Option<u64>,
  },
}

/// The server's logging when no fibre_logging file is configured: info and above to stdout,
/// which `install --server` sends to the supervisor's log.
const CONSOLE_LOGGING: &str = "version: 1\nappenders:\n  console:\n    kind: console\n    encoder:\n      kind: pattern\n      pattern: \"[%d] %p %t - %m%n\"\nloggers:\n  root:\n    level: info\n    appenders: [console]\n";

/// The directories a command that needs none named works on: the ones given, else `roots`
/// from the config with every target dir a build has recorded, else the current directory.
/// It says so on stderr when it falls back to the current directory.
fn roots_or_recorded(given: Vec<PathBuf>, config: &Config) -> Result<Vec<PathBuf>, String> {
  if !given.is_empty() {
    return Ok(given);
  }
  let mut roots = config.roots();
  roots.extend(damasmus::targets::listed(&config.state_dir()));
  if roots.is_empty() {
    let nothing_known = format!(
      "no directories given, no roots in {} and no build recorded since this version was installed",
      damasmus::config::config_path().display()
    );
    let here = std::env::current_dir().map_err(|e| format!("{nothing_known}. The current directory cannot be read: {e}"))?;
    eprintln!("damasmus: {nothing_known}");
    eprintln!("damasmus: working on the current directory, {}", here.display());
    roots.push(here);
  }
  Ok(roots)
}

fn print_install_status(cargo_config: &std::path::Path, state_dir: &std::path::Path) {
  println!("cargo config:  {}", cargo_config.display());
  match damasmus::install::current_wrapper(cargo_config) {
    Ok(Some(wrapper)) => println!("rustc-wrapper: {wrapper}"),
    Ok(None) => println!("rustc-wrapper: not set"),
    Err(e) => println!("rustc-wrapper: unreadable: {e}"),
  }
  if let Some(previous) = damasmus::install::previous_wrapper(state_dir) {
    println!("replaced:      {previous} (uninstall puts it back)");
  }
  if let Some(env) = std::env::var_os("RUSTC_WRAPPER").filter(|v| !v.is_empty()) {
    println!("RUSTC_WRAPPER: {} (set in this shell, overrides the config)", env.to_string_lossy());
  }
  for line in damasmus::service::status_lines() {
    println!("{line}");
  }
  use damasmus::cache::client::Client;
  use damasmus::cache::protocol::{Request, Response};
  match Client::connect(state_dir).and_then(|c| c.request(&Request::Stats)) {
    Ok(Response::Stats(s)) => println!("server:        answering, pid {} up {} s", s.pid, s.uptime_secs),
    _ => println!("server:        not running"),
  }
}

/// Asks a running server to stop and waits up to 2 s for its socket to go.
/// Stops the server answering on `state_dir`'s socket. False when none answered.
fn stop_server(state_dir: &std::path::Path) -> bool {
  use damasmus::cache::client::Client;
  use damasmus::cache::protocol::Request;
  let Ok(client) = Client::connect(state_dir) else { return false };
  let _ = client.request(&Request::Stop);
  let socket = damasmus::cache::protocol::socket_path(state_dir);
  let deadline = Instant::now() + Duration::from_secs(2);
  while socket.exists() && Instant::now() < deadline {
    std::thread::sleep(Duration::from_millis(20));
  }
  true
}

fn print_errors(errors: &[damasmus::measure::ScanError]) {
  for error in errors.iter().take(20) {
    eprintln!("{}: {}", error.path.display(), error.error);
  }
  if errors.len() > 20 {
    eprintln!("... and {} more", errors.len() - 20);
  }
}

async fn run(cli: Cli) -> Result<(), String> {
  let mut config = Config::load().map_err(|e| e.to_string())?;
  if cli.threads.is_some() {
    config.threads = cli.threads;
  }
  let threads = config.threads();
  let started = Instant::now();

  match cli.command {
    Command::Measure { roots: given } => {
      let roots = roots_or_recorded(given, &config)?;
      let memo = damasmus::memo::Memo::load(&config.state_dir()).ok();
      let m = damasmus::measure::measure_with_memo(&roots, threads, memo.as_ref())
        .await
        .map_err(|e| e.to_string())?;
      print!("{}", damasmus::report::markdown(&damasmus::report::Summary::new(&m)));
      println!("\nMeasured in {:.1} s with {threads} threads.", started.elapsed().as_secs_f64());
      print_errors(&m.errors);
    }
    Command::Dedup {
      roots: given,
      dry_run,
      min_age_secs,
      list,
    } => {
      let options = damasmus::dedup::DedupOptions {
        roots: roots_or_recorded(given, &config)?,
        state_dir: config.state_dir(),
        threads,
        min_age: min_age_secs.map_or_else(|| config.min_age(), Duration::from_secs),
        dry_run,
      };
      let r = damasmus::dedup::dedup(&options).await.map_err(|e| e.to_string())?;
      let verb = if dry_run { "Would replace" } else { "Replaced" };
      println!("Duplicate groups: {}", r.duplicate_groups);
      println!("{verb} {} files with clones, {}", r.swapped_files, human(r.swapped_bytes));
      println!("Already clones: {}", r.already_cloned);
      println!(
        "Skipped: {} written within {} s, {} with links outside the roots, {} changed during the run, {} on another volume",
        r.skipped_recent,
        options.min_age.as_secs(),
        r.skipped_links,
        r.skipped_changed,
        r.skipped_other_volume
      );
      if r.recovered_temps > 0 {
        println!("Removed {} temp files left by an interrupted run", r.recovered_temps);
      }
      println!("Errors: {}", r.errors.len());
      println!("Took {:.1} s with {threads} threads.", started.elapsed().as_secs_f64());
      if list {
        let mut swaps = r.swaps.clone();
        swaps.sort();
        for (path, keep) in swaps {
          println!("{} <- {}", path.display(), keep.display());
        }
      }
      print_errors(&r.errors);
    }
    Command::Server { stop, status, idle_secs } => {
      use damasmus::cache::client::Client;
      use damasmus::cache::protocol::{Request, Response};
      let state_dir = config.state_dir();
      if stop || status {
        let client = Client::connect(&state_dir).map_err(|e| format!("no server running: {e}"))?;
        let request = if stop { Request::Stop } else { Request::Stats };
        match client.request(&request).map_err(|e| e.to_string())? {
          Response::Stats(s) => {
            println!("pid {} up {} s", s.pid, s.uptime_secs);
            println!("hits {} misses {}", s.hits, s.misses);
            println!("digests from memo {} hashed {} memo entries {}", s.digests_from_memo, s.digests_hashed, s.memo_entries);
            match s.last_prune_secs_ago {
              Some(ago) => println!("prunes {} freed {} last {} min ago", s.prunes, human(s.pruned_bytes), ago / 60),
              None => println!("prunes {} freed {}", s.prunes, human(s.pruned_bytes)),
            }
          }
          Response::Ok => println!("stopping"),
          other => println!("{other:?}"),
        }
        return Ok(());
      }
      let log_config = std::env::var_os("DAMASMUS_LOG_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| damasmus::config::expand("~/.config/damasmus/logging.yaml"));
      let log_config = if log_config.is_file() {
        log_config
      } else {
        let console = state_dir.join("logging.yaml");
        std::fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
        std::fs::write(&console, CONSOLE_LOGGING).map_err(|e| format!("{}: {e}", console.display()))?;
        console
      };
      let _logging = fibre_logging::init::init_from_file(&log_config).map_err(|e| e.to_string())?;
      damasmus::server::serve(damasmus::server::ServerOptions {
        state_dir,
        store_dir: config.store_dir(),
        budget_bytes: config.budget_bytes(),
        compress_after: config.compress_after(),
        threads,
        idle: Duration::from_secs(idle_secs),
        gc_every: Duration::from_secs(600),
        prune: config.prune_every().map(|every| damasmus::server::PruneSchedule {
          roots: config.roots(),
          keep_builds: config.prune_keep_builds(),
          fallback: config.prune_fallback(),
          max_size: config.prune_max_size(),
          every,
          check_every: Duration::from_secs(60),
        }),
      })
      .await
      .map_err(|e| e.to_string())?;
    }
    Command::Cache { command } => {
      let store = damasmus::cache::store::Store::new(config.store_dir());
      match command {
        CacheCommand::Stats { reset, bytes: in_bytes } => {
          let t = damasmus::cache::stats::totals(&config.state_dir()).map_err(|e| e.to_string())?;
          let entries = store.entries().map_err(|e| e.to_string())?;
          let bytes: u64 = entries.iter().map(|e| e.1).sum();
          println!("Store: {}", store.root().display());
          let size = |b: u64| if in_bytes { format!("{b} bytes") } else { human(b) };
          println!("Entries: {} ({})", entries.len(), size(bytes));
          if let Some(unshared) = store.unshared_bytes().map_err(|e| e.to_string())? {
            println!("Not shared with target dirs: {}", size(unshared));
          }
          println!("Hits: {}", t.hits);
          if t.hits_after_waiting > 0 {
            println!("Hits after waiting: {}", t.hits_after_waiting);
          }
          println!("Misses: {}", t.misses);
          println!("Failed compiles: {}", t.failed);
          println!("Passed through: {}", t.passed_through);
          if t.hits > 0 {
            println!("Average hit: {} ms", t.hit_millis / t.hits as u128);
          }
          if t.misses > 0 {
            println!("Average miss: {} ms", t.miss_millis / t.misses as u128);
          }
          for (reason, count) in &t.reasons {
            println!("  {count} {reason}");
          }
          if reset {
            damasmus::cache::stats::clear(&config.state_dir()).map_err(|e| e.to_string())?;
          }
        }
        CacheCommand::Telemetry { since_minutes, crate_name, slowest, reset } => {
          use damasmus::cache::telemetry;
          let rows = telemetry::rows(&config.state_dir()).map_err(|e| e.to_string())?;
          let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
          let filter = telemetry::Filter { since: since_minutes.map(|m| now.saturating_sub(m * 60)), crate_name };
          print_telemetry(&telemetry::summary(&rows, &filter, slowest));
          if reset {
            telemetry::clear(&config.state_dir()).map_err(|e| e.to_string())?;
          }
        }
        CacheCommand::Explain { name } => {
          let explained = damasmus::cache::explain::explain(&config.state_dir(), &name).map_err(|e| e.to_string())?;
          if explained.is_empty() {
            return Err(format!("no miss of {name} recorded"));
          }
          for e in explained {
            println!("{}: newest miss {}", e.crate_label, e.newest);
            match e.against {
              None => println!("  it has missed once, so there is nothing to compare"),
              Some((key, earlier)) => {
                if earlier == 1 {
                  println!("  against {key}, the only earlier miss");
                } else {
                  println!("  against {key}, the closest of {earlier} earlier misses");
                }
                if e.removed.is_empty() && e.added.is_empty() {
                  println!("  same inputs: the earlier entry was evicted or never stored");
                }
                for line in &e.removed {
                  println!("- {line}");
                }
                for line in &e.added {
                  println!("+ {line}");
                }
              }
            }
          }
        }
        CacheCommand::Gc { budget_gib, compress_after_hours } => {
          let budget = budget_gib.map_or_else(|| config.budget_bytes(), |g| g.saturating_mul(1 << 30));
          let compress_after = compress_after_hours.map_or_else(|| config.compress_after(), |h| Duration::from_secs(h * 3600));
          let report = store.gc(budget, compress_after).map_err(|e| e.to_string())?;
          println!("Compressed {} files, saving {}", report.compressed_files, human(report.compressed_saved));
          println!("Removed {} entries, {}", report.removed_entries, human(report.removed_bytes));
          println!(
            "Removed {} manifests, {} lock files and {} interrupted writes",
            report.removed_manifests, report.removed_locks, report.removed_temps
          );
        }
      }
    }
    Command::Install { server, replace, status } => {
      let state_dir = config.state_dir();
      let cargo_config = damasmus::install::cargo_config_path(&damasmus::install::cargo_home());
      if status {
        print_install_status(&cargo_config, &state_dir);
        return Ok(());
      }
      let exe = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .map_err(|e| format!("cannot find this binary: {e}"))?;
      let exe_text = exe.to_string_lossy().into_owned();
      match damasmus::install::set_wrapper(&cargo_config, &exe_text, &state_dir, replace).map_err(|e| e.to_string())? {
        damasmus::install::Set::Changed { previous: Some(previous) } => {
          println!("rustc-wrapper = \"{exe_text}\" in {} (was {previous})", cargo_config.display())
        }
        damasmus::install::Set::Changed { previous: None } => {
          println!("rustc-wrapper = \"{exe_text}\" in {}", cargo_config.display())
        }
        damasmus::install::Set::Unchanged => {
          println!("rustc-wrapper already points at {exe_text} in {}", cargo_config.display())
        }
      }
      if let Some(env) = std::env::var_os("RUSTC_WRAPPER").filter(|v| !v.is_empty()) {
        println!("note: RUSTC_WRAPPER={} is set in this shell and overrides the config", env.to_string_lossy());
      }
      let stopped = stop_server(&state_dir);
      if server {
        match damasmus::service::register(&exe) {
          Ok(what) => println!("server: {what}"),
          Err(e) => {
            println!("server: not registered: {e}");
            println!("  start it yourself: {}", damasmus::service::start_hint());
            println!("  builds still work: the wrapper starts a server on demand");
          }
        }
      } else if stopped {
        println!("server: stopped the running server; it starts again on this binary");
      }
    }
    Command::Uninstall => {
      let state_dir = config.state_dir();
      match damasmus::service::unregister() {
        Ok(true) => println!("server: service removed"),
        Ok(false) => {}
        Err(e) => println!("server: {e}"),
      }
      let cargo_config = damasmus::install::cargo_config_path(&damasmus::install::cargo_home());
      match damasmus::install::unset_wrapper(&cargo_config, &state_dir).map_err(|e| e.to_string())? {
        damasmus::install::Unset::Restored(previous) => {
          println!("rustc-wrapper = \"{previous}\" in {} again", cargo_config.display())
        }
        damasmus::install::Unset::Removed => println!("rustc-wrapper removed from {}", cargo_config.display()),
        damasmus::install::Unset::NotOurs(Some(other)) => {
          println!("rustc-wrapper is {other}, not damasmus; left as it is")
        }
        damasmus::install::Unset::NotOurs(None) => println!("no rustc-wrapper in {}", cargo_config.display()),
      }
    }
    Command::Prune {
      roots: given,
      dry_run,
      keep_builds,
      fallback_days,
      max_size_gib,
    } => {
      let fallback = fallback_days.map_or_else(|| config.prune_fallback(), |d| Duration::from_secs(d.saturating_mul(24 * 3600)));
      let max_size = match max_size_gib {
        Some(0) => None,
        Some(gib) => Some(gib.saturating_mul(1 << 30)),
        None => config.prune_max_size(),
      };
      let options = damasmus::prune::PruneOptions {
        roots: roots_or_recorded(given, &config)?,
        threads,
        keep_builds: keep_builds.unwrap_or_else(|| config.prune_keep_builds()).max(1),
        fallback,
        max_size,
        dry_run,
      };
      let r = damasmus::prune::prune(&options).await.map_err(|e| e.to_string())?;
      let verb = if dry_run { "Would remove" } else { "Removed" };
      println!(
        "Judged {} target dirs by their last {} builds and {} with no recorded build by {} days",
        r.by_builds_targets,
        options.keep_builds,
        r.by_days_targets,
        fallback.as_secs() / 86_400
      );
      println!("{verb} {} of {} incremental dirs, {}", r.removed_units, r.removed_units + r.kept_units, human(r.removed_bytes));
      let capped = (r.capped_incremental_units, r.capped_incremental_bytes);
      for (units, bytes, what) in [
        (r.removed_units - capped.0, r.removed_bytes - capped.1, "not rebuilt recently"),
        (capped.0, capped.1, "only older builds used, to stay under the size cap"),
      ] {
        if units > 0 {
          println!("  {units} {what}, {}", human(bytes));
        }
      }
      println!("{verb} {} units, {}", r.removed_artifact_units, human(r.removed_artifact_bytes));
      for (rule, what) in [
        (damasmus::prune::Rule::Toolchain, "built by a toolchain no recent build used"),
        (damasmus::prune::Rule::Unlisted, "from crate versions no recorded Cargo.lock lists"),
        (damasmus::prune::Rule::Replaced, "replaced by a later compile"),
        (damasmus::prune::Rule::Orphaned, "registry or git crates nothing depends on any more"),
        (damasmus::prune::Rule::SizeCap, "only older builds used, to stay under the size cap"),
      ] {
        let (units, bytes) = r.rule(rule);
        if units > 0 {
          println!("  {units} {what}, {}", human(bytes));
        }
      }
      println!("{verb} {} object files no debug map names, {}", r.removed_objects, human(r.removed_object_bytes));
      if r.removed_shadow_links > 0 {
        println!("{verb} {} leftover links in .damasmus, {}", r.removed_shadow_links, human(r.removed_shadow_bytes));
      }
      let frees = if dry_run { "Would free at least" } else { "Freed" };
      println!("{frees} {} of disk. What else it removes shares blocks with the cache store or other clones", human(r.disk_freed));
      if r.over_cap_targets > 0 {
        println!("Still over the size cap: {} target dirs", r.over_cap_targets);
      }
      if r.busy_targets > 0 || r.unsettled_targets > 0 {
        println!(
          "Skipped: {} target dirs with a build running, {} whose last build stopped halfway",
          r.busy_targets, r.unsettled_targets
        );
      }
      println!("Errors: {}", r.errors.len());
      print_errors(&r.errors);
    }
  }
  Ok(())
}

fn main() -> ExitCode {
  let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
  if damasmus::cache::wrapper::invoked_as_wrapper(&args) {
    std::process::exit(damasmus::cache::wrapper::run(args));
  }
  let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build();
  let result = match runtime {
    Ok(runtime) => runtime.block_on(run(Cli::parse())),
    Err(e) => Err(e.to_string()),
  };
  match result {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => {
      eprintln!("damasmus: {e}");
      ExitCode::FAILURE
    }
  }
}

fn print_telemetry(s: &damasmus::cache::telemetry::Summary) {
  use damasmus::cache::telemetry::Spread;
  let ms = |d: std::time::Duration| d.as_millis();
  let line = |name: &str, spread: &Spread| {
    println!("{name:<9} total {:>9} ms  p50 {:>7} ms  p95 {:>7} ms  max {:>7} ms", ms(spread.total), ms(spread.p50), ms(spread.p95), ms(spread.max));
  };
  println!("Invocations: {} ({} hits, {} misses, {} passed through)", s.invocations, s.hits, s.misses, s.passed_through);
  if s.unreachable > 0 {
    println!("Server unreachable: {}", s.unreachable);
  }
  line("total", &s.total);
  line("key", &s.key);
  line("lookup", &s.lookup);
  line("lock", &s.lock);
  line("compile", &s.compile);
  line("store", &s.store);
  println!("Server digests: {} requests for {} paths", s.server_requests, s.server_paths);
  line("server", &s.server);
  println!("Not answered by the server: {} ({} timed out)", s.fallbacks, s.timeouts);
  println!("Hashed here: {} paths", s.direct_paths);
  line("hashing", &s.direct);
  if !s.slowest.is_empty() {
    println!("Slowest:");
    for r in &s.slowest {
      println!(
        "  {:>8} ms {} {} key {} lookup {} lock {} compile {} store {} fallbacks {} hashed here {} in {} ms",
        ms(r.total),
        r.outcome,
        r.crate_name,
        ms(r.phases.key),
        ms(r.phases.lookup),
        ms(r.phases.lock),
        ms(r.phases.compile),
        ms(r.phases.store),
        r.fallbacks,
        r.direct_paths,
        ms(r.direct)
      );
    }
  }
}
