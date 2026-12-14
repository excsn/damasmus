# DamasMus - High Performance Rust Deduplicating Build Cache and Manager

*One Cache and Cleanup Tool for Every Rust Project on Your Machine*

`damasmus` makes Rust builds faster and keeps the disk they use under control. It is a rustc cache that every project on the machine shares. Library, proc-macro, build-script and incremental compiles all go into one store, so a dependency built once is reused in every project and every checkout. It also measures, deduplicates and prunes Cargo target dirs, so they stop growing with every rebuild.

**A second target dir of snapfire's FSR workspace, about 800 crates, builds in 19.7 s with DamasMus, against 60.1 s with no wrapper and 42.8 s with sccache.** Proc-macros and incremental crates come from the store as well, which sccache does not cache at all. A checkout of the same workspace at another path hits too.

**Dedup freed 5.8 GiB across 29 target dirs on a working machine** without Cargo rebuilding anything afterwards.

**Prune finds 7.8 GiB of disk to free across 29 target dirs on a working machine** after one day of recorded builds. It keeps everything the last 8 builds in each target dir need.

## Performance Highlights

Apple M4 Pro, high power mode, rustc 1.98.1, sccache 0.18.0. Setup, cache counts, store size and dedup numbers are in [BENCHMARKS.md](BENCHMARKS.md).

| Build | No wrapper | sccache | DamasMus |
|---|---|---|---|
| damasmus, empty cache | 11.30 s | 12.96 s | 9.87 s |
| damasmus, second target dir | 10.69 s | 10.65 s | **5.61 s** |
| fst_incremental tests, empty cache | 8.92 s | 8.98 s | 7.39 s |
| fst_incremental tests, second target dir | 9.11 s | 7.38 s | **4.02 s** |
| snapfire fsr, empty cache | 58.25 s | 58.98 s | 49.79 s |
| snapfire fsr, second target dir | 60.11 s | 42.78 s | **19.71 s** |
| snapfire fsr, checkout at another path | 60.11 s | 42.91 s | **29.08 s** |
| Edit `snapfire_fsr_ir` after a hit | 9.22 s | 13.39 s | 10.81 s |
| Edit it again | 11.09 s | 12.44 s | **8.59 s** |
| Revert the edit | 12.87 s | 11.39 s | **3.25 s** |

## Install

```sh
cargo install damasmus
damasmus install --server
```

`damasmus install` makes it Cargo's `rustc-wrapper` in `~/.cargo/config.toml`. `--server` runs the cache server under launchd or `systemd --user`. Without it the first build starts a server on its own. `--replace` swaps out a wrapper that is already set, such as sccache. `damasmus uninstall` puts it back.

From a checkout, `scripts/install.py --server` builds it, installs it to `~/.local/bin` and runs the same install.

Runs on macOS (APFS) and Linux (Btrfs, XFS).

Settings are optional. They live in `~/.config/damasmus/config.yaml` and [Configuring DamasMus](README.USAGE.md#configuring-damasmus) lists them.

## What it does

* **Caches rustc** as Cargo's `RUSTC_WRAPPER`. Library, proc-macro and build-script compiles, incremental ones included, go into one store that every project on the machine shares, so a dependency built once is reused everywhere.
* **Keeps the store small.** The server runs GC every 10 minutes. Stored files that no target dir shares any more are compressed with zstd once they go unused for a day. Then the least recently used entries go until the store fits its budget, 50 GiB by default. A hit on a compressed entry expands it again. Compression runs on macOS only.
* **Measures** Cargo target dirs: where the bytes go and how many are duplicates.
* **Dedups** identical artifacts across target dirs by replacing them with copy-on-write clones. Cargo still sees the target dirs as fresh.
* **Prunes** what no recent build used, so a target dir stops growing with every rebuild. It removes:
  * incremental state of crates your recent builds didn't touch
  * units a later compile replaced after a change of version, features or flags
  * units built by a toolchain no recent build used
  * registry crate versions no `Cargo.lock` lists any more
  * the object files each macOS rebuild leaves in `deps/`

  It counts builds rather than days, so a project left alone keeps its units however long it sits. It can also cap a target dir's size. The server prunes every target dir a build ran in once an hour.
* **Finds your target dirs on its own.** Every build through the wrapper records the target dir it ran in. `measure`, `dedup` and `prune` with no arguments work on all of them, so they need no config.

## Reliability

* A missing or failed server never fails a build. The wrapper hashes the files itself and carries on.
* Concurrent builds share one store safely. When two builds need the same crate at once, it compiles once and the other build waits for the result.
* `prune` takes Cargo's own locks on a target dir. A build that starts during a prune waits for it. A target dir with a build running is skipped.
* `DAMASMUS_HEARTBEAT_SECS` prints a line at that interval while rustc runs. A CI runner that stops builds after a stretch with no output then leaves a long compile or link alone.

## Commands

Each command has its own chapter in [README.USAGE.md](README.USAGE.md).

| To | Run |
|---|---|
| See where the disk under your target dirs goes | `damasmus measure` |
| Free the space duplicate artifacts take | `damasmus dedup` |
| Free what builds leave behind in a target dir | `damasmus prune` |
| See what either would remove before it does | `damasmus dedup --dry-run`, `damasmus prune --dry-run` |
| Cap a target dir's size | `damasmus prune --max-size-gib 20` |
| Have pruning done every hour | a running server does it for every target dir you build in |
| Stop recompiling the same dependencies in every project | `damasmus install` |
| Keep the cache server running from login | `damasmus install --server` |
| Check what install set up | `damasmus install --status` |
| Go back to the wrapper you had before | `damasmus uninstall` |
| Use the cache in CI or a container without a server | `DAMASMUS_MODE=local` |
| Keep a CI runner from stopping a long compile | `DAMASMUS_HEARTBEAT_SECS=30` |
| See hits and misses | `damasmus cache stats` |
| See why a crate missed | `damasmus cache explain <crate>` |
| See where a build's time went | `damasmus cache telemetry` |
| Keep the store under a size | `damasmus cache gc`. The server also runs it every 10 minutes |
| Check or stop the cache server | `damasmus server --status`, `damasmus server --stop` |

## Compared with sccache

* sccache does not cache proc-macros or incremental compiles. DamasMus caches both.
* sccache's server has frozen mid-build here and needed a restart.
* DamasMus remaps the workspace and the target dir in rustc's output on its own, so a checkout at another path hits. sccache needs `SCCACHE_BASEDIRS` set to match paths across checkouts.

## Limits

* The first edit after a hit is slower once. The store restores each crate's incremental session, so rustc reuses its type checking, but it redoes code generation for the edited crate and every crate downstream of it.
* Crates a workspace takes by path from outside itself compile again in a checkout at another path, with every crate that depends on them. Cargo derives their `-C metadata` from where they sit.
* Debug info and panic messages write the workspace path as `.` and the target dir as `target/<profile>`. A debugger finds the sources when started from the workspace root.
* Binaries pass straight to rustc. Only build scripts built without debug info are cached.
* A proc-macro can read files and environment variables rustc never records, such as `DATABASE_URL` and `.sqlx` for `sqlx::query!`. The cache key misses a change to them until they are named in `cache.keyEnv` and `cache.keyPaths`.
