use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
  #[command(subcommand)]
  command: Command,
}

#[derive(Subcommand)]
enum Command {
  /// Report where the bytes in every Cargo target dir under ROOTS go and how many are exact
  /// duplicates. Reads only.
  Measure {
    #[arg(required = true)]
    roots: Vec<PathBuf>,
    /// Worker threads for listing and hashing. Defaults to the number of CPUs.
    #[arg(long)]
    threads: Option<usize>,
  },
}

#[tokio::main]
async fn main() -> ExitCode {
  match Cli::parse().command {
    Command::Measure { roots, threads } => {
      let threads = threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get()));
      let started = std::time::Instant::now();
      match damasmus::measure::measure(&roots, threads).await {
        Ok(m) => {
          let summary = damasmus::report::Summary::new(&m);
          print!("{}", damasmus::report::markdown(&summary));
          println!("\nMeasured in {:.1} s with {threads} threads.", started.elapsed().as_secs_f64());
          for error in m.errors.iter().take(20) {
            eprintln!("{}: {}", error.path.display(), error.error);
          }
          ExitCode::SUCCESS
        }
        Err(e) => {
          eprintln!("damasmus: {e}");
          ExitCode::FAILURE
        }
      }
    }
  }
}
