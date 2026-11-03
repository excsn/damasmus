# damasmus

Reclaims disk from Rust build output and caches rustc's work across target dirs. It finds every Cargo target dir under a set of roots, measures them, replaces duplicate artifacts with copy-on-write clones and prunes stale incremental state. As Cargo's `RUSTC_WRAPPER` it caches library, proc-macro and build-script compiles in a content-addressed store that every project and worktree on the machine shares. macOS (APFS) and Linux (Btrfs, XFS). Not published yet. The task guide is [README.USAGE.md](README.USAGE.md).

## Install

```sh
cargo install --path .
```

No features.

## What to reach for

| Problem | Piece |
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

* Incremental builds pass straight to rustc, so a workspace's own crates in dev builds are not cached.
* Binaries pass straight to rustc. Only build scripts built without debug info are cached.
* A library served from another target dir keeps that dir's path in the debug info of code generated into `OUT_DIR`.
