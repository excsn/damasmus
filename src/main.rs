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
    /// Directories to search. Defaults to `roots` from the config.
    roots: Vec<PathBuf>,
  },
  /// Replace exact duplicates in deps/ and build/ with copy-on-write clones of one copy.
  Dedup {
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
  /// The cache server: holds file digests in memory and runs store GC. Wrappers start it
  /// on their own; this runs it in the foreground.
  Server {
    /// Stop the running server.
    #[arg(long)]
    stop: bool,
    /// Print the running server's counters.
    #[arg(long)]
    status: bool,
    /// Exit after this many seconds without a request.
    #[arg(long, default_value_t = 1800)]
    idle_secs: u64,
  },
  /// Remove incremental compilation state of crates not rebuilt recently.
  Prune {
    roots: Vec<PathBuf>,
    #[arg(long)]
    dry_run: bool,
    /// Remove units whose newest file is older than this many days. Overrides the config.
    #[arg(long)]
    older_than_days: Option<u64>,
  },
}

#[derive(Subcommand)]
enum CacheCommand {
  /// Hits, misses and pass-throughs recorded so far.
  Stats {
    /// Empty the stats log after printing it.
    #[arg(long)]
    reset: bool,
  },
  /// Remove least recently used entries until the store fits its budget.
  Gc {
    /// Budget in GiB. Overrides the config.
    #[arg(long)]
    budget_gib: Option<u64>,
  },
}

fn roots(given: Vec<PathBuf>, config: &Config) -> Result<Vec<PathBuf>, String> {
  let roots = if given.is_empty() { config.roots() } else { given };
  if roots.is_empty() {
    return Err(format!(
      "no roots given and none in {}",
      damasmus::config::config_path().display()
    ));
  }
  Ok(roots)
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
      let roots = roots(given, &config)?;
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
        roots: roots(given, &config)?,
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
          }
          Response::Ok => println!("stopping"),
          other => println!("{other:?}"),
        }
        return Ok(());
      }
      let log_config = std::env::var_os("DAMASMUS_LOG_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| damasmus::config::expand("~/.config/damasmus/logging.yaml"));
      let _logging = if log_config.is_file() {
        Some(fibre_logging::init::init_from_file(&log_config).map_err(|e| e.to_string())?)
      } else {
        None
      };
      damasmus::server::serve(damasmus::server::ServerOptions {
        state_dir,
        store_dir: config.store_dir(),
        budget_bytes: config.budget_bytes(),
        threads,
        idle: Duration::from_secs(idle_secs),
        gc_every: Duration::from_secs(600),
      })
      .await
      .map_err(|e| e.to_string())?;
    }
    Command::Cache { command } => {
      let store = damasmus::cache::store::Store::new(config.store_dir());
      match command {
        CacheCommand::Stats { reset } => {
          let t = damasmus::cache::stats::totals(&config.state_dir()).map_err(|e| e.to_string())?;
          let entries = store.entries().map_err(|e| e.to_string())?;
          let bytes: u64 = entries.iter().map(|e| e.1).sum();
          println!("Store: {}", store.root().display());
          println!("Entries: {} ({})", entries.len(), human(bytes));
          println!("Hits: {}", t.hits);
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
        CacheCommand::Gc { budget_gib } => {
          let budget = budget_gib.map_or_else(|| config.budget_bytes(), |g| g.saturating_mul(1 << 30));
          let (removed, bytes) = store.gc(budget).map_err(|e| e.to_string())?;
          println!("Removed {removed} entries, {}", human(bytes));
        }
      }
    }
    Command::Prune {
      roots: given,
      dry_run,
      older_than_days,
    } => {
      let older_than = older_than_days.map_or_else(|| config.prune_older_than(), |d| Duration::from_secs(d * 24 * 3600));
      let options = damasmus::prune::PruneOptions {
        roots: roots(given, &config)?,
        threads,
        older_than,
        dry_run,
      };
      let r = damasmus::prune::prune(&options).await.map_err(|e| e.to_string())?;
      let verb = if dry_run { "Would remove" } else { "Removed" };
      println!(
        "{verb} {} incremental units not rebuilt in {} days, {}",
        r.removed_units,
        older_than.as_secs() / 86_400,
        human(r.removed_bytes)
      );
      println!("Kept {} units", r.kept_units);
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
