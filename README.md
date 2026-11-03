# DamasMus

DamasMus cuts the disk space and compile time that Rust build output costs across many projects and worktrees. Not published yet. The task guide is [README.USAGE.md](README.USAGE.md).

## Install

```sh
cargo install --path .
```

Runs on macOS (APFS) and Linux (Btrfs, XFS).

## What it does

* **Measures** every Cargo target dir under the roots you give it: where the bytes go and how many are duplicates.
* **Dedups** identical artifacts across target dirs by replacing them with copy-on-write clones. Cargo still sees the target dirs as fresh.
* **Prunes** the incremental state of crates you haven't built in a while.
* **Caches rustc** as Cargo's `RUSTC_WRAPPER`. Library, proc-macro and build-script compiles, incremental ones included, go into one store that every project on the machine shares, so a dependency built once is reused everywhere.

## Commands

| To | Run |
|---|---|
| See where the disk under your target dirs goes | `damasmus measure` |
| Free the space duplicate artifacts take | `damasmus dedup` |
| Free incremental state of crates you no longer build | `damasmus prune` |
| Stop recompiling the same dependencies in every project | `RUSTC_WRAPPER=damasmus` |
| Use the cache in CI or a container without a server | `DAMASMUS_MODE=local` |
| See hits and misses | `damasmus cache stats` |
| Keep the store under a size | `damasmus cache gc` or the server's own GC |
| Check or stop the cache server | `damasmus server --status`, `damasmus server --stop` |

## Results

Apple M4 Pro, macOS, high power mode, rustc 1.98.1, sccache 0.18.0, both caches on local disk. Each cache started empty, built into one fresh target dir, then built again into a second fresh target dir in the same checkout. The no-wrapper column is two fresh builds.

| Build | No wrapper | sccache | DamasMus |
|---|---|---|---|
| damasmus `cargo build`, empty cache | 8.94 s | 10.48 s | 8.82 s |
| damasmus `cargo build`, second target dir | 8.56 s | 9.37 s | **5.58 s** |
| fst_incremental `cargo test --no-run`, empty cache | 7.46 s | 8.08 s | 8.00 s |
| fst_incremental `cargo test --no-run`, second target dir | 7.42 s | 7.47 s | **3.88 s** |

Editing the damasmus library in each second target dir, then putting it back:

| Change | No wrapper | sccache | DamasMus |
|---|---|---|---|
| First edit after the cache hit | 1.80 s | 1.85 s | 2.63 s |
| Second edit | 1.02 s | 0.98 s | 0.89 s |
| Revert to the committed source | 0.94 s | 0.90 s | **0.58 s** |

* The first edit after a hit is slower once, because the crate has no incremental state in that target dir yet. From the second edit on it matches a normal build.
* Reverting an edit or switching back to a branch built before gets the crate from the store.
* `damasmus dedup` on a working machine cloned 17,529 duplicate files across 29 target dirs and freed 5.8 GiB.
* The store is larger than sccache's on disk: 544 MiB against 154 MiB for the damasmus build. sccache compresses its entries. DamasMus stores clones of the build's own files, which share blocks with the target dir they came from until either side changes, so `du` overstates what they cost.

## Compared with sccache

* sccache does not cache incremental compiles or crates that invoke the linker, which includes every proc-macro. Its README lists both as known caveats. DamasMus caches both.
* In the damasmus second target dir above, sccache hit 131 compiles and missed 20 but built no faster than no wrapper. It still compiled the 33 proc-macro, build-script and binary crates it passes through on every build.
* sccache's server has frozen in the middle of Rust builds here and needed a restart before builds would finish.
* sccache can match paths across checkouts with `SCCACHE_BASEDIRS`. DamasMus has no equivalent yet.

## Limits

* A workspace's own crates key on the checkout's path, so a worktree at another path compiles them again. Dependencies from crates.io hit from any checkout.
* Binaries pass straight to rustc. Only build scripts built without debug info are cached.
* A library served from another target dir keeps that dir's path in the debug info of code generated into `OUT_DIR`.
