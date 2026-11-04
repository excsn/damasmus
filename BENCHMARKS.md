# Benchmarks: DamasMus

Build times with no wrapper, sccache and DamasMus, plus what dedup frees.

## Setup

| | |
|---|---|
| Machine | Apple M4 Pro, 14 cores, APFS |
| Power mode | High power, checked before and after |
| Toolchain | rustc 1.98.1 |
| sccache | 0.18.0, its own server port and an empty `SCCACHE_DIR` per sitting |
| DamasMus | local mode, an empty store per sitting |
| Projects | damasmus `cargo build`, fst_incremental `cargo test --no-run`, snapfire fsr `cargo build` (about 800 crates), all dev profile |

Two sittings. damasmus and fst_incremental ran in the first. In each project the order was:

1. No wrapper.
2. sccache with an empty cache.
3. sccache into a second target dir.
4. DamasMus with an empty store.
5. DamasMus into a second target dir.
6. No wrapper again.

snapfire fsr ran in the second, with two clones of the same commit at different paths, A and B:

1. No wrapper in A.
2. sccache with an empty cache in A.
3. sccache into a second target dir in A.
4. sccache in B.
5. DamasMus with an empty store in A.
6. DamasMus into a second target dir in A.
7. DamasMus in B.
8. No wrapper in B.

Every run used its own fresh target dir. No wrapper has no cache, so its "empty cache" figure is the first run and its other figures are the last.

Those two sittings were on 2026-11-03. The DamasMus column was measured again on 2026-11-04 with damasmus at 7584422, on the same commits of the three projects and in the same order with the no-wrapper and sccache runs left out. The no-wrapper and sccache columns are from 2026-11-03.

## Fresh Builds

The same rows as the README table.

| Build | No wrapper | sccache | DamasMus |
|---|---|---|---|
| damasmus, empty cache | 11.30 s | 12.96 s | 9.87 s |
| damasmus, second target dir | 10.69 s | 10.65 s | **5.61 s** |
| fst_incremental tests, empty cache | 8.92 s | 8.98 s | 7.39 s |
| fst_incremental tests, second target dir | 9.11 s | 7.38 s | **4.02 s** |
| snapfire fsr, empty cache | 58.25 s | 58.98 s | 49.79 s |
| snapfire fsr, second target dir | 60.11 s | 42.78 s | **19.71 s** |
| snapfire fsr, checkout at another path | 60.11 s | 42.91 s | **29.08 s** |

* The binaries still compile and link in every DamasMus run. Everything else in a second target dir comes from the store.
* In checkout B, 14 compiles missed: `snapfire_media`, `snapfire_compiler_wire`, `snapfire_tailwind`, `snapfire_lint`, `snapfire_sitemap` and `rquickjs_sys`, plus the fsr crates that depend on the first five. The snapfire crates are path dependencies from outside the fsr workspace, which Cargo gives a different `-C metadata` in each checkout. `rquickjs_sys` also missed in the second target dir in A. Neither `rquickjs_sys` miss was traced.

## Edits and Reverts

After the builds, each tool's last target dir took an edit, a second edit and a revert to the committed source: checkout B for snapfire fsr, the second target dir for damasmus. The no-wrapper column used the last no-wrapper target dir. In snapfire fsr the edited file is `ir/src/lib.rs` (the `snapfire_fsr_ir` crate), which most of the workspace depends on. In damasmus it is `src/lib.rs`, which only the damasmus binary depends on.

The README rows:

| Change | No wrapper | sccache | DamasMus |
|---|---|---|---|
| Edit `snapfire_fsr_ir` after a hit | 9.22 s | 13.39 s | 10.81 s |
| Edit it again | 11.09 s | 12.44 s | **8.59 s** |
| Revert the edit | 12.87 s | 11.39 s | **3.25 s** |

The same three steps on damasmus:

| Change | No wrapper | sccache | DamasMus |
|---|---|---|---|
| Edit the damasmus lib after a hit | 2.17 s | 2.15 s | 2.36 s |
| Edit it again | 1.38 s | 1.26 s | **1.24 s** |
| Revert the edit | 1.24 s | 1.12 s | **0.67 s** |

* The first edit after a hit is slower once. The store restores the incremental session each crate's compile wrote. rustc reuses its type checking but redoes code generation for the edited crate and every crate downstream of it.
* From the second edit on, DamasMus takes no longer than a build with no wrapper.
* Reverting an edit or switching back to a branch built before gets the crates from the store.

## Cache Counts

Totals over every run in the sitting for each tool. The snapfire fsr row covers three builds, the two edits and the revert.

| Project | sccache hits | sccache misses | DamasMus hits | DamasMus misses |
|---|---|---|---|---|
| damasmus | 136 | 176 | 191 | 196 |
| fst_incremental | 70 | 92 | 107 | 111 |
| snapfire fsr | 800 | 841 | 1371 | 732 |

* sccache could not cache 42 compiles per damasmus build: 33 for their crate type (proc-macros, build scripts and binaries), 2 incremental and 7 others (stdin probes, `-o` and a missing input). On snapfire fsr it could not cache 492: 342 for crate type, 114 incremental and 36 others. Its README lists linker-invoking crates and incremental compiles as known caveats.
* DamasMus passed through 23 over the five damasmus builds: 18 version, `--print` and stdin probes plus the damasmus binary in each build. On snapfire fsr it passed through 56 and averaged 7 ms a hit and 634 ms a miss.
* DamasMus's misses include failed compiles (4 on damasmus, 12 on snapfire fsr): probes run by build scripts such as proc-macro2's and thiserror's, which test compiler features by compiling under the crate's name.

## Store Size

| Project | sccache | DamasMus |
|---|---|---|
| damasmus | 158 MiB | 764 MiB |
| fst_incremental | 77 MiB | 243 MiB |
| snapfire fsr | 1.1 GiB | 9.9 GiB |

Sizes are from `du`. sccache compresses its entries. DamasMus stores copy-on-write clones of the build's own files and of each incremental session, which share blocks with the target dir they came from until either side changes, so `du` counts them in full while the extra disk is lower. One snapfire fsr target dir is 6.8 GiB. `damasmus cache gc` keeps the store under a budget.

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
