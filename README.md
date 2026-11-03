# DamasMus - High Performance, Rust Native, Deduplicating Build Cache

`damasmus` is a rustc cache and Cargo target dir deduplicator written in Rust. It caches library, proc-macro, build-script and incremental compiles in one store that every project on the machine shares. It also replaces duplicate build artifacts with copy-on-write clones.

**A second target dir of snapfire's FSR workspace, about 800 crates, builds in 28.8 s with DamasMus, against 47.7 s with no wrapper and 44.5 s with sccache.** Proc-macros and incremental crates come from the store as well, which sccache does not cache at all.

**Dedup freed 5.8 GiB across 29 target dirs on a working machine** without Cargo rebuilding anything afterwards.

## Performance Highlights

Apple M4 Pro, high power mode, rustc 1.98.1, sccache 0.18.0. Setup, cache counts, store size and dedup numbers are in [BENCHMARKS.md](BENCHMARKS.md).

| Build | No wrapper | sccache | DamasMus |
|---|---|---|---|
| damasmus, empty cache | 8.94 s | 10.48 s | 8.82 s |
| damasmus, second target dir | 8.56 s | 9.37 s | **5.58 s** |
| fst_incremental tests, empty cache | 7.46 s | 8.08 s | 8.00 s |
| fst_incremental tests, second target dir | 7.42 s | 7.47 s | **3.88 s** |
| snapfire fsr, empty cache | 49.13 s | 52.59 s | 50.09 s |
| snapfire fsr, second target dir | 47.72 s | 44.53 s | **28.82 s** |
| Edit `snapfire_fsr_ir` after a hit | 8.01 s | 13.06 s | 17.89 s |
| Edit it again | 12.31 s | 12.41 s | 11.30 s |
| Revert the edit | 11.59 s | 11.13 s | **5.99 s** |

## Install

```sh
cargo install damasmus
damasmus install --server
```

`damasmus install` makes it Cargo's `rustc-wrapper` in `~/.cargo/config.toml`. `--server` runs the cache server under launchd or `systemd --user`. Without it the first build starts a server on its own. `--replace` swaps out a wrapper that is already set, such as sccache. `damasmus uninstall` puts it back.

From a checkout, `scripts/install.py --server` builds it, installs it to `~/.local/bin` and runs the same install.

Runs on macOS (APFS) and Linux (Btrfs, XFS).

## What it does

* **Measures** every Cargo target dir under the roots you give it: where the bytes go and how many are duplicates.
* **Dedups** identical artifacts across target dirs by replacing them with copy-on-write clones. Cargo still sees the target dirs as fresh.
* **Prunes** the incremental state of crates you haven't built in a while.
* **Caches rustc** as Cargo's `RUSTC_WRAPPER`. Library, proc-macro and build-script compiles, incremental ones included, go into one store that every project on the machine shares, so a dependency built once is reused everywhere.

## Commands

Each command has its own chapter in [README.USAGE.md](README.USAGE.md).

| To | Run |
|---|---|
| See where the disk under your target dirs goes | `damasmus measure` |
| Free the space duplicate artifacts take | `damasmus dedup` |
| Free incremental state of crates you no longer build | `damasmus prune` |
| Stop recompiling the same dependencies in every project | `damasmus install` |
| Keep the cache server running from login | `damasmus install --server` |
| Go back to the wrapper you had before | `damasmus uninstall` |
| Use the cache in CI or a container without a server | `DAMASMUS_MODE=local` |
| See hits and misses | `damasmus cache stats` |
| Keep the store under a size | `damasmus cache gc` or the server's own GC |
| Check or stop the cache server | `damasmus server --status`, `damasmus server --stop` |

## Compared with sccache

* sccache does not cache proc-macros or incremental compiles. DamasMus caches both.
* sccache's server has frozen mid-build here and needed a restart.
* sccache can match paths across checkouts with `SCCACHE_BASEDIRS`. DamasMus cannot.

## Limits

* The first edit after a hit compiles the edited crate and everything downstream of it without incremental reuse, once, since those crates came from the store with no incremental state.
* A workspace's own crates key on the checkout's path, so a worktree at another path compiles them again. Dependencies from crates.io hit from any checkout.
* Binaries pass straight to rustc. Only build scripts built without debug info are cached.
* A library served from another target dir keeps that dir's path in the debug info of code generated into `OUT_DIR`.
