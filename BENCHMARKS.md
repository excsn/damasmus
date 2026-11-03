# Benchmarks: DamasMus

Build times with no wrapper, sccache and DamasMus, plus what dedup frees.

## Setup

| | |
|---|---|
| Machine | Apple M4 Pro, 14 cores, APFS |
| Power mode | High power, checked before and after |
| Toolchain | rustc 1.98.1 |
| sccache | 0.18.0, its own server port and an empty `SCCACHE_DIR` per project |
| DamasMus | local mode, an empty store per project |
| Projects | damasmus `cargo build`, fst_incremental `cargo test --no-run`, snapfire fsr `cargo build` (about 800 crates), all dev profile |

Every run in a table was taken in the same sitting. Each cache starts empty, builds into one fresh target dir, then builds into a second fresh target dir in the same checkout. The no-wrapper runs bracket the cached ones, one before and one after.

## Fresh Builds

| Run | damasmus | fst_incremental | snapfire fsr |
|---|---|---|---|
| No wrapper | 8.94 s | 7.46 s | 49.13 s |
| sccache, empty cache | 10.48 s | 8.08 s | 52.59 s |
| sccache, second target dir | 9.37 s | 7.47 s | 44.53 s |
| DamasMus, empty store | 8.82 s | 8.00 s | 50.09 s |
| DamasMus, second target dir | **5.58 s** | **3.88 s** | **28.82 s** |
| No wrapper | 8.56 s | 7.42 s | 47.72 s |

The snapfire fsr runs were a separate sitting from the other two projects.

The binaries still compile and link in every DamasMus run. Everything else in the second target dir comes from the store.

## Edits and Reverts

An edit in each tool's second target dir, a second edit, then a revert to the committed source. In damasmus the edited crate is `damasmus/src/lib.rs`, which only the damasmus binary depends on. In snapfire fsr it is `ir/src/lib.rs`, which most of the workspace depends on.

| Change | No wrapper | sccache | DamasMus |
|---|---|---|---|
| damasmus, first edit | 1.80 s | 1.85 s | 2.63 s |
| damasmus, second edit | 1.02 s | 0.98 s | 0.89 s |
| damasmus, revert | 0.94 s | 0.90 s | **0.58 s** |
| snapfire fsr, first edit | 8.01 s | 13.06 s | 17.89 s |
| snapfire fsr, second edit | 12.31 s | 12.41 s | 11.30 s |
| snapfire fsr, revert | 11.59 s | 11.13 s | **5.99 s** |

* The first edit after a hit is slower once. The edited crate and every workspace crate downstream of it came from the store, so their `incremental/` dirs in that target dir are empty and rustc compiles them in full. In snapfire fsr that is about 10 s.
* From the second edit on, incremental reuse is back and DamasMus matches a build with no wrapper.
* Reverting an edit or switching back to a branch built before gets the crate from the store.

## Cache Counts

Totals over the empty-cache build and the second-target-dir build of each project. The snapfire fsr row also counts its two edits and the revert.

| Project | sccache hits | sccache misses | DamasMus hits | DamasMus misses |
|---|---|---|---|---|
| damasmus | 131 | 171 | 185 | 189 |
| fst_incremental | 70 | 92 | 107 | 111 |
| snapfire fsr | 400 | 694 | 692 | 718 |

* sccache could not cache 42 compiles per damasmus build: 33 for their crate type (proc-macros, build scripts and binaries), 2 incremental and 7 others (stdin probes, `-o` and a missing input). Its README lists linker-invoking crates and incremental compiles as known caveats.
* DamasMus passed through 10 per build: 9 version, `--print` and stdin probes plus the damasmus binary.
* On snapfire fsr, sccache could not cache 337 compiles over its builds, edits and revert: 229 for crate type, 84 incremental and 24 others. DamasMus passed through 37, averaged 9 ms a hit and 668 ms a miss.
* DamasMus's misses include 4 failed compiles: probes run by the proc-macro2 and thiserror build scripts, which test compiler features by compiling under those crate names.

## Store Size

| Project | sccache | DamasMus |
|---|---|---|
| damasmus | 154 MiB | 544 MiB |
| fst_incremental | 77 MiB | 231 MiB |
| snapfire fsr | 835 MiB | 4.2 GiB |

A snapfire fsr target dir is 6.8 GiB after one build.

Sizes are from `du`. sccache compresses its entries. DamasMus stores copy-on-write clones of the build's own files, which share blocks with the target dir they came from until either side changes, so `du` counts them in full while the extra disk is lower. `damasmus cache gc` keeps the store under a budget.

## Dedup

`damasmus dedup` over a working machine's `~/excsn` and `~/projects`:

| | |
|---|---|
| Target dirs | 29 |
| Scanned | 69.2 GiB |
| Duplicates found | 7.4 GiB |
| Files cloned | 17,529 |
| Freed | 5.8 GiB |

A second run planned no swaps. A `cargo build` in a deduped target dir compiled nothing.

## Running It Yourself

Pass the target dir with `--target-dir`, never with `CARGO_TARGET_DIR`. rustc inherits `CARGO_TARGET_DIR` from Cargo. With it set, sccache got no hits at all in a second target dir.

```sh
export SCCACHE_SERVER_PORT=4237
SCCACHE_DIR=/tmp/sc sccache --start-server

RUSTC_WRAPPER= cargo build --target-dir /tmp/t/none1
RUSTC_WRAPPER=sccache cargo build --target-dir /tmp/t/sc1
RUSTC_WRAPPER=sccache cargo build --target-dir /tmp/t/sc2
RUSTC_WRAPPER=damasmus DAMASMUS_MODE=local DAMASMUS_STORE=/tmp/store cargo build --target-dir /tmp/t/dm1
RUSTC_WRAPPER=damasmus DAMASMUS_MODE=local DAMASMUS_STORE=/tmp/store cargo build --target-dir /tmp/t/dm2
RUSTC_WRAPPER= cargo build --target-dir /tmp/t/none2

sccache --show-stats
damasmus cache stats
```
