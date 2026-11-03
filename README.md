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
* **Caches rustc** as Cargo's `RUSTC_WRAPPER`. Library, proc-macro and build-script compiles go into one store that every project on the machine shares, so a dependency built once is reused everywhere.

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

## Limits

* A workspace's own crates key on the checkout's path, so a worktree at another path compiles them again. Dependencies from crates.io hit from any checkout.
* Binaries pass straight to rustc. Only build scripts built without debug info are cached.
* A library served from another target dir keeps that dir's path in the debug info of code generated into `OUT_DIR`.
