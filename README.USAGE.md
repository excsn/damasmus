# Usage Guide: DamasMus

How to measure, dedup and prune Cargo target dirs and how to use the rustc cache.

## Table of Contents

* [Core Concepts](#core-concepts)
* [Quick Start](#quick-start)
* [Configuring DamasMus](#configuring-damasmus)
* [Measuring Target Dirs](#measuring-target-dirs)
* [Deduplicating Artifacts](#deduplicating-artifacts)
  * [What a Swap Keeps](#what-a-swap-keeps)
  * [What a Swap Skips](#what-a-swap-skips)
* [Pruning Target Dirs](#pruning-target-dirs)
  * [Counting Builds](#counting-builds)
  * [Removing Incremental State](#removing-incremental-state)
  * [Removing Units Nothing Uses](#removing-units-nothing-uses)
  * [Removing Object Files](#removing-object-files)
  * [Capping a Target Dir's Size](#capping-a-target-dirs-size)
  * [Pruning Beside a Build](#pruning-beside-a-build)
  * [Pruning on a Schedule](#pruning-on-a-schedule)
* [Installing the Wrapper](#installing-the-wrapper)
  * [Running the Server at Login](#running-the-server-at-login)
  * [Checking and Undoing an Install](#checking-and-undoing-an-install)
* [Caching rustc](#caching-rustc)
  * [What Gets Cached](#what-gets-cached)
  * [Loading Restored Outputs](#loading-restored-outputs)
  * [Sharing Across Checkouts](#sharing-across-checkouts)
  * [Reading Cache Stats](#reading-cache-stats)
  * [Finding Where a Build's Time Went](#finding-where-a-builds-time-went)
  * [Explaining a Miss](#explaining-a-miss)
  * [Keeping the Store Small](#keeping-the-store-small)
* [Running the Server](#running-the-server)
* [Using the Cache in CI and Containers](#using-the-cache-in-ci-and-containers)
* [Error Handling](#error-handling)

## Core Concepts

* **Target dir**: a directory holding Cargo's `CACHEDIR.TAG` and a profile dir. A directory holding a profile dir with Cargo's `.fingerprint` counts too. That covers a target dir whose directory existed before Cargo ran, which Cargo does not tag. DamasMus finds them under the roots you give it and never follows symlinks or enters `.git`. Cargo home's `registry` and `git` carry the tag and are not target dirs. The directory Cargo makes for a `--target` triple is part of its target dir.
* **Profile dir**: `target/debug`, `target/release` or the same under a target triple, where Cargo keeps `deps/`, `build/`, `.fingerprint/` and `incremental/`.
* **Shareable file**: a file under `deps/` or `build/`, outside the shadow dir. The same crate built the same way gives the same bytes in every target dir.
* **Clone**: a copy-on-write copy (APFS `clonefile`, Linux `FICLONE`) that shares its data blocks with the original until one of them is written.
* **Swap**: replacing a duplicate file with a clone of the group's kept copy.
* **Memo**: the record of each hashed file's length, mtime, inode and digest in the state dir. A rescan hashes only what changed.
* **Journal**: an ironwal log of swaps in progress, so an interrupted run's temp files are removed on the next start.
* **Incremental unit**: one `incremental/<crate>-<hash>` directory.
* **Unit**: one compile Cargo plans, such as a crate's library or its build script. Its hash names its records in `.fingerprint/`, its files in `deps/` and its directory in `build/`.
* **Debug map**: the list of object files a macOS executable or dylib takes its debug info from.
* **Session**: one finalized `s-<time>-<random>-<svh>` directory inside an incremental unit, the state rustc reuses on the next compile of that crate. The store keeps the one each incremental compile wrote.
* **Store**: the content-addressed directory of compile results the cache serves from.
* **Key**: the BLAKE3 hash that names a compile in the store.
* **Manifest**: the files and environment variables a compile read, kept so a repeat lookup needs no rustc run.
* **Shadow dir**: `target/<profile>/.damasmus/deps`, a mirror of the libraries in `deps/` made of hard links that the rustc runs DamasMus starts read in its place once a hit has restored a proc-macro.
* **Remapped path**: a path rustc writes in a different form. DamasMus has the workspace written as `.` and the target dir as `target/<profile>`, so outputs match across checkouts.
* **Server mode**: the default. A long-running `damasmus server` keeps file digests in memory. Wrappers start it on their own.
* **Local mode**: `DAMASMUS_MODE=local`. Each wrapper works on the store by itself, alongside any server.
* **State dir**: memo, journal, stats log, telemetry log, the record of target dirs builds ran in, server socket and locks. `~/Library/Caches/damasmus` on macOS, `~/.cache/damasmus` on Linux.

## Quick Start

```sh
# Where the bytes are and how many are duplicates.
damasmus measure ~/excsn ~/projects

# Replace duplicates with clones, after looking at what would change.
damasmus dedup ~/excsn ~/projects --dry-run
damasmus dedup ~/excsn ~/projects

# Cache rustc for every build.
export RUSTC_WRAPPER=damasmus
cargo build
damasmus cache stats
```

## Configuring DamasMus

Settings live in `~/.config/damasmus/config.yaml` or the file named by `DAMASMUS_CONFIG`. Every key is optional and written in camelCase. A key DamasMus does not have stops the command with an error that names it. Directories on the command line replace `roots`. `measure`, `dedup` and `prune` with no directories work on `roots` and on every target dir a build has run in, so they need no config. With none of either they work on the current directory and say so.

```yaml
roots: [~/excsn, ~/projects]
threads: 8
stateDir: ~/Library/Caches/damasmus
dedup:
  minAgeSecs: 600
prune:
  keepBuilds: 8
  fallbackDays: 14
  maxSizeGib: 0
  everyMins: 60
cache:
  storeDir: ~/Library/Caches/damasmus/store
  budgetGib: 50
  compressAfterHours: 24
  keyEnv: [DATABASE_URL, SQLX_OFFLINE]
  keyPaths: [.sqlx]
```

Environment variables override the file: `DAMASMUS_STATE_DIR`, `DAMASMUS_STORE` and `DAMASMUS_MODE`. `DAMASMUS_KEY_ENV` (comma-separated) and `DAMASMUS_KEY_PATHS` (separated like `PATH`) add to `keyEnv` and `keyPaths`.

## Measuring Target Dirs

```sh
damasmus measure ~/excsn ~/projects
damasmus measure
```

The report gives totals, bytes by category (`deps`, `build`, `incremental`, `.fingerprint`, other), the 20 largest target dirs, duplicate groups and the bytes dedup would free per crate. It only reads. Each inode counts once, so Cargo's hard links do not inflate it. Only shareable files whose size another shareable file also has are hashed.

## Deduplicating Artifacts

```sh
damasmus dedup --dry-run --list
damasmus dedup
```

Each group of identical shareable files keeps its first path and every other file becomes a clone of it. A second run finds the clones in the memo and swaps nothing.

One run at a time writes: a second `dedup` on the same state dir stops with an error while the first holds its lock. `--dry-run` writes nothing, the journal included, so it runs beside a real run.

### What a Swap Keeps

The clone gets the replaced file's mtime, atime and mode before it is renamed into place. Cargo's freshness checks read output mtimes, so a target dir stays fresh: the next `cargo build` compiles nothing.

### What a Swap Skips

```sh
damasmus dedup --min-age-secs 1800
```

* Files written within `dedup.minAgeSecs` (600 by default), to stay clear of running builds.
* A file whose length, mtime or inode changed after it was hashed. Both files are checked again before the clone and before the rename.
* A hard-linked file with a link outside the scanned target dirs, since replacing only some links frees nothing. When every link is known, each one is replaced.
* Files on another volume than the kept copy.
* A file that already shares all its blocks, such as one a cache hit restored from the store. Dedup keeps one of these as the copy the others clone, so restored files are left as they are. When two such files are clones of different copies, they are not merged, since the store almost always holds one of those copies and merging frees nothing.

## Pruning Target Dirs

```sh
damasmus prune --dry-run
damasmus prune
damasmus prune ~/excsn/snapfire --keep-builds 3
damasmus prune --max-size-gib 20
```

A dry run on one target dir, 10 GiB after five hours of edits and rebuilds:

```text
Judged 0 target dirs by their last 8 builds and 1 with no recorded build by 14 days
Would remove 0 of 42 incremental dirs, 0 B
Would remove 0 units, 0 B
Would remove 7033 object files no debug map names, 293.0 MiB
Would remove 9435 leftover links in .damasmus, 1.6 GiB
Errors: 0
```

`prune` removes what the last `prune.keepBuilds` builds (8 by default) in a target dir did not use. With no directories it covers `roots` and every target dir a build has run in. `--keep-builds`, `--fallback-days` and `--max-size-gib` override the config for one run and `--dry-run` reports what would go. Cargo rebuilds a removed unit when a build asks for it again. A library unit then comes back from the store as a hit.

The sizes are the files' lengths. A line before the errors says how much disk that frees, which leaves out the blocks a removed file shares with the cache store or other clones:

```text
Would free at least 7.8 GiB of disk. What else it removes shares blocks with the cache store or other clones
```

A dry run cannot tell when two files it would remove are clones of each other, so it counts neither and its figure is a lower bound. A real run counts their blocks once, when the second of them goes.

Each unit removed is counted under the rule that removed it:

```text
Removed 3 units, 2.1 MiB
  1 replaced by a later compile, 1.0 MiB
  2 registry or git crates nothing depends on any more, 1.1 MiB
```

### Counting Builds

```sh
cat target/.damasmus/builds
```

The wrapper keeps a record in each target dir, `.damasmus/builds`, with one line per build that compiled a unit the target dir did not have yet. A change of version, features, flags or toolchain does that. A rebuild after an edit compiles the units the target dir already has, so it adds no line. One `cargo` run adds one line however many new units it compiles.

What a compile since the start of the `keepBuilds`-th newest recorded build compiled counts as recent, with everything those compiles depend on. A project left alone keeps its units however long it sits, since nothing new is recorded.

A target dir with fewer recorded builds than `keepBuilds` judges what was compiled before its first recorded build by days: what is older than `prune.fallbackDays` (14 by default) is not recent. That covers a target dir built before this version was installed, one found only under `roots` and builds that do not go through the wrapper.

### Removing Incremental State

An incremental unit whose newest file is older than the start of what counts as recent is removed. Cargo recreates it on the next build of that crate, which then runs once without incremental reuse.

### Removing Units Nothing Uses

A change of version, features or flags gives a unit a new hash and Cargo leaves the old unit's files where they are. A dependency dropped from a manifest leaves its units behind the same way. `prune` reads Cargo's own records in `.fingerprint/`, where each unit lists the dependencies it was compiled against.

A unit goes when one of these holds:

* A toolchain built it that no recent compile used. Another toolchain has compiled in the target dir since that one last did. Two toolchains that both build in one target dir keep their units while both are in use.
* It was compiled from a registry crate version that no `Cargo.lock` recorded for the target dir lists or built on such a unit. The newest build does not need it. The wrapper records the lock of each workspace that builds a package of its own there, in `.damasmus/locks`. Only units compiled since the first recorded build are judged this way, since a workspace that has not built since then has no lock recorded.
* No recent compile needed it and a later compile replaced it: the same package and target were compiled again in the same profile dir, under another hash.
* No recent compile needed it, it is a crate from Cargo home's registry or a git checkout there and no unit that stays depends on it.

It goes with its records, its files in `deps/` and `examples/` and its directory in `build/`.

```text
.fingerprint/leaf-aaaa…      compiled today, needs mid-bbbb…          kept
.fingerprint/mid-bbbb…       compiled a month ago                     kept: leaf needs it
.fingerprint/mid-eeee…       compiled before that, old features       removed: mid-bbbb replaced it
.fingerprint/extra-cccc…     from the registry, nothing depends on it removed
.fingerprint/tool-9999…      the project's own, nothing newer         kept
```

A unit of the project's own that nothing replaced stays however old it is, since removing it would only make Cargo build it again. A unit directory Cargo made and never filled is left alone, as are files in `deps/` that have no record in `.fingerprint/`.

### Removing Object Files

```sh
ls target/debug/deps | grep -c 'rcgu.o$'
```

macOS dev builds keep debug info in object files, so rustc leaves every one it writes in `deps/` and each rebuild of a crate adds a set under new names. A debugger finds the ones it needs through the debug map of the executable or dylib it is looking at. `prune` reads the debug map of every linked file in `deps/`, `examples/` and the build script dirs and removes the Mach-O object files none of them names. A library's object files are read from inside its rlib, so the loose ones all go. On Linux the object files are a different format and are left alone.

The same pass removes what the shadow dir holds for no use: links to files that are gone from `deps/` and temp links.

### Capping a Target Dir's Size

```yaml
prune:
  maxSizeGib: 20
```

A target dir still above `maxSizeGib` after the other rules loses what only its oldest builds used. `prune` moves the start of what counts as recent forward one recorded build at a time and removes every unit and incremental unit no compile from there on needs, until the target dir fits. It never goes past the newest build, so what that build needs stays even when the target dir is still over the cap. The report then ends with `Still over the size cap: 1 target dirs`. A dry run on a 21.7 GiB target dir with a 15 GiB cap:

```text
Would remove 66 of 130 incremental dirs, 6.4 GiB
  66 only older builds used, to stay under the size cap, 6.4 GiB
Would remove 75 units, 3.2 GiB
  75 only older builds used, to stay under the size cap, 3.2 GiB
```

Here a unit of the project's own goes too, such as a test binary the newest builds did not compile. Cargo builds it again when it is asked for. In a target dir with no recorded build each day after `fallbackDays` stands for a build. The size is the sum of file lengths, so clones from `dedup` count in full. `maxSizeGib: 0`, the default, is no cap.

### Pruning Beside a Build

`prune` takes Cargo's own locks on a target dir before it removes anything there, without waiting. A build that starts while a target dir is being pruned waits for the prune, as it would for another build. A target dir with a build running is skipped and counted:

```text
Skipped: 1 target dirs with a build running, 1 whose last build stopped halfway
```

After a build that stopped halfway, on a compile error for example, Cargo's records name a dependency by a fingerprint it no longer has. `prune` then keeps every unit of the dependency's name and every unit of its package, which it knows from any other record that names the same package. A target dir is only counted as stopped halfway when neither finds a unit. Its units are then left alone until a build completes. Its object files are still pruned.

### Pruning on a Schedule

```sh
ls ~/Library/Caches/damasmus/targets
damasmus server --status
```

The server prunes by itself and needs no config. Every build through the wrapper records the target dir it ran in, as one small file under `targets/` in the state dir. Once `prune.everyMins` (60 by default) have passed since the last prune, the server prunes every recorded target dir. A target dir that was deleted or moved drops out of the record at the next prune. A build at its new path records it again.

```yaml
roots: [~/builds-made-without-the-wrapper]
prune:
  everyMins: 15
```

Target dirs under `roots` are pruned as well, which covers ones the wrapper never built in. `everyMins: 0` turns scheduled pruning off. The time of the last prune is kept in the state dir, so a server that wrappers start on demand and that exits when idle still prunes when one is due. The server reads the config when it starts, so restart it after a change: `damasmus server --stop`.

`damasmus server --status` says what it has done:

```text
pid 90731 up 60 s
hits 0 misses 0
digests from memo 0 hashed 0 memo entries 0
prunes 1 freed 4 B last 0 min ago
```

The last line counts the prunes this server has run, what they freed and how long ago the last one finished.

## Installing the Wrapper

```sh
damasmus install
damasmus install --replace
```

`install` sets `build.rustc-wrapper` in `$CARGO_HOME/config.toml` (`~/.cargo/config.toml` by default) to the full path of the running binary and leaves the rest of the file as written. A config that is a symlink stays one: the file it points at is the one rewritten. When another wrapper is set it stops and names it. `--replace` replaces it and records it in the state dir for `uninstall`. `install` also stops a running server, so the service or the next build starts it again on the installed binary.

From a checkout, the script builds the release binary, copies it to `~/.local/bin/damasmus` and runs `damasmus install` with the same flags:

```sh
scripts/install.py --replace --server
scripts/install.py --debug --no-build
```

A `RUSTC_WRAPPER` set in the shell overrides the config file. `install` says so when it finds one.

### Running the Server at Login

```sh
damasmus install --server
```

`--server` stops any running server, then registers `damasmus server --idle-secs 0` with the user's supervisor so it starts at login and restarts when it exits:

| Platform | Service | Log |
|---|---|---|
| macOS | LaunchAgent `~/Library/LaunchAgents/com.damasmus.server.plist` | `~/Library/Logs/damasmus.log` |
| Linux | `systemd --user` unit `~/.config/systemd/user/damasmus.service` | `~/.local/state/damasmus/damasmus.log` |

`DAMASMUS_STATE_DIR`, `DAMASMUS_STORE`, `DAMASMUS_CONFIG` and `DAMASMUS_LOG_CONFIG` set when `install` runs are written into the service. When the supervisor refuses, `install` prints the command to start it by hand and still succeeds, since the wrapper starts a server on demand. A Linux user unit stops at logout unless `loginctl enable-linger` is on.

### Checking and Undoing an Install

```sh
damasmus install --status
damasmus uninstall
```

`--status` prints the config file, the wrapper it sets, the wrapper it replaced, the service and whether a server answers. `uninstall` removes the service, then restores the replaced wrapper or removes the key. A wrapper that is not damasmus is left alone. `scripts/install.py --uninstall` also removes `~/.local/bin/damasmus`.

## Caching rustc

```sh
damasmus install
```

Or for one shell, `export RUSTC_WRAPPER=damasmus`.

On a miss rustc runs and its output reaches Cargo as it is written, so pipelining is unchanged. The outputs then go into the store. On a hit the outputs are cloned into place with fresh mtimes and the stored output is replayed.

### What Gets Cached

Library (`lib`, `rlib`) and proc-macro crates, incremental or not, plus build scripts built without debug info. Binaries, `--print` probes and anything writing outside `--out-dir` pass straight to rustc.

A hit on an incremental compile also restores the incremental session the stored compile wrote, in place of that crate's `incremental/` dir. The next edit reuses its type checking but redoes code generation, so it is slower than usual once.

The key covers rustc's `-vV`, the arguments, every `--extern` file's content, every source file the compile reads with its content, the environment variables it reads and the linker for proc-macros and build scripts. On macOS the linker in `/usr/bin` is a shim, so the key takes the compiler driver, the linker and the SDK of the active developer directory instead. Paths under the target dir's profile directory are taken relative to it, so a build script's `OUT_DIR` keys the same in every target dir while the generated files' contents still count.

A proc-macro or build tool can read files and environment variables rustc never records, so a change to them would not change the key. `sqlx::query!` reads `DATABASE_URL` and the `.sqlx` directory, for example. Name them in `cache.keyEnv` and `cache.keyPaths` and every key includes their values and contents; a path that is a directory counts every file under it. A crate that changes with them then misses instead of being served from an older schema.

```sh
DAMASMUS_KEY_ENV=DATABASE_URL,SQLX_OFFLINE DAMASMUS_KEY_PATHS=.sqlx cargo build
```

### Loading Restored Outputs

A restored file is a new file, so none of its pages are cached and on macOS Gatekeeper scans a dylib the first time anything loads it. A hit reads each restored rlib once while restoring it. A restored proc-macro also gets a hard link to the store's copy in the shadow dir:

```text
target/debug/deps/libserde_derive-1f2e.dylib               private clone, the mtime Cargo checks
target/debug/.damasmus/deps/libserde_derive-1f2e.dylib     hard link to the store's copy
target/debug/.damasmus/deps/libserde-9a3b.rlib             hard link to deps/libserde-9a3b.rlib
```

Each rustc DamasMus starts, a miss or a binary passed through, gets its `-L dependency=` and `--extern` paths into `deps/` pointed at the shadow dir. The shadow dir is first brought in line with `deps/`, so a file rebuilt in `deps/` replaces the store link. It holds only what rustc loads from there: rlibs, their metadata and dylibs. The store's copy is scanned once, the first time any target dir loads it. A target dir that never restored a proc-macro has no shadow dir and rustc reads `deps/` as usual. Debug info of binaries built this way names the shadow dir, which lives as long as the target dir.

### Sharing Across Checkouts

On a miss DamasMus adds these to rustc's arguments, here for a workspace at `/Users/me/work/app`:

```text
--remap-path-prefix=/Users/me/work/app=.
--remap-path-prefix=/Users/me/work/app/target/debug=target/debug
-C link-arg=-Wl,-install_name,@rpath/libmac-1f2e.dylib
```

The last one is for proc-macros on macOS only. Paths under the workspace are keyed relative to it, so a checkout of the same workspace at another path gets its crates from the store. Nothing it gets names the other checkout. A proc-macro dylib comes out byte-identical in every target dir.

* Environment variable values keep their real paths, so a crate that reads `CARGO_MANIFEST_DIR` compiles again in each checkout.
* Compiles that run from inside Cargo home, where crates.io and git dependencies sit, keep their real paths and key on that directory. Those paths are the same in every checkout.
* Cargo gives a crate that a workspace takes by path from outside itself a different `-C metadata` in each checkout, so that crate and everything depending on it compile again.

### Reading Cache Stats

```sh
damasmus cache stats
damasmus cache stats --reset
damasmus cache stats --bytes
```

Hits, misses, failed compiles and pass-throughs by reason, from the stats log in the state dir. The log keeps the most recent runs: at 32 MiB it becomes `cache-stats.log.1` in place of the one before it and a new log starts. On macOS it also prints how much of the store no target dir shares, which is what deleting the store would free: a stored file is a clone of the build's own and costs nothing extra until one side is replaced. `--bytes` prints sizes in bytes.

### Finding Where a Build's Time Went

```sh
damasmus cache telemetry
damasmus cache telemetry --since-minutes 30 --slowest 20
damasmus cache telemetry --crate snapfire_fsr_lower
damasmus cache telemetry --reset
```

```text
Invocations: 1039 (803 hits, 7 misses, 229 passed through)
total     total     23667 ms  p50       3 ms  p95      30 ms  max    7252 ms
key       total      4071 ms  p50       0 ms  p95      19 ms  max     207 ms
lookup    total      3388 ms  p50       1 ms  p95      11 ms  max     151 ms
lock      total         4 ms  p50       0 ms  p95       0 ms  max       4 ms
compile   total     15742 ms  p50       0 ms  p95       0 ms  max    7185 ms
store     total        87 ms  p50       0 ms  p95       0 ms  max      67 ms
Server digests: 1354 requests for 13433 paths
server    total      5422 ms  p50       1 ms  p95      21 ms  max     207 ms
Not answered by the server: 0 (0 timed out)
Hashed here: 0 paths
hashing   total         0 ms  p50       0 ms  p95       0 ms  max       0 ms
Slowest:
      7252 ms M snapfire_fsr_cli key 34 lookup 1 lock 4 compile 7185 store 16 fallbacks 0 hashed here 0 in 0 ms
```

Every wrapped rustc run appends one line to `telemetry.log` in the state dir, which is kept to two files of 32 MiB the same way as the stats log. `telemetry` sums the lines both hold. Each run's time is split into computing the key, looking it up in the store, waiting on another wrapper building the same crate, running rustc and storing the result. The server lines count the digest requests the server answered. "Not answered by the server" counts requests that failed or timed out, whose files the wrapper then hashed itself. "Hashed here" is what that hashing cost. The slowest runs are listed with their outcome: `H` hit, `M` miss, `F` failed compile, `P` passed through. `--since-minutes` and `--crate` narrow what is summed, `--slowest` sets how many runs are listed (10 by default) and `--reset` empties the log after printing.

### Explaining a Miss

```sh
damasmus cache explain shared
```

```text
shared.shared: newest miss 0ace9793
  against 3dad4569, the only earlier miss
- arg -C debuginfo=2
- arg -C incremental=@@DAMASMUS_BUILD_ROOT@@/incremental
+ arg -C opt-level=3
```

Every miss records its key's inputs, one line each, in `explain/<package>.<crate>/` in the state dir, keeping the last 5 per crate. `explain` takes a crate or package name and compares the newest miss with the earlier one that differs least. Lines starting `-` are inputs only the earlier miss had and `+` only the newest. File and `--extern` lines carry a digest prefix, so a changed file shows its old and new digest. When nothing differs, the earlier entry was evicted or never stored.

### Keeping the Store Small

```sh
damasmus cache gc --budget-gib 20
damasmus cache gc --compress-after-hours 0
```

Each GC first compresses, with zstd, the stored files no target dir shares any more in entries unused for `cache.compressAfterHours` (24 by default; `--compress-after-hours` overrides it), then removes least recently used entries until the store fits. A hit on a compressed entry expands it back into the store and clones it into place, so the store copy shares blocks with the target dir again and the next hit is a plain clone. A file a target dir still shares stays a clone, since it costs nothing extra. Compression needs to know what is shared, so it runs on macOS only.

GC then clears what the entries it kept cannot use: manifests last used before the oldest of them, lock files no compile holds and what an interrupted write left behind. Its last line counts them.

Stored outputs and sessions are clones of the build's files, so a new entry costs little extra disk until one side changes. `du` counts clones in full and overstates what the store costs on disk; `damasmus cache stats` reports the part no target dir shares.

## Running the Server

```sh
damasmus server --status
damasmus server --stop
damasmus server --idle-secs 3600
```

Wrappers start the server when none answers and it exits after 30 idle minutes. `--idle-secs 0` keeps it running, which is how `install --server` runs it. Beside answering wrappers it runs store GC every 10 minutes and [prunes the target dirs builds ran in](#pruning-on-a-schedule). It holds file digests in memory, keyed by path, length, mtime and inode, so each dependency's rlib is hashed once rather than on every compile that uses it. A wrapper that cannot reach a server hashes the files itself, so a missing or failed server never fails a build. After a started server never answers, wrappers skip starting another for 30 s.

The server's log is configured by a fibre_logging file at `~/.config/damasmus/logging.yaml` or the path in `DAMASMUS_LOG_CONFIG`. Without one it logs info and above to stdout, which `install --server` sends to `~/Library/Logs/damasmus.log` on macOS and `~/.local/state/damasmus/damasmus.log` on Linux. Each store GC and each scheduled prune logs a line with what it removed.

## Using the Cache in CI and Containers

```sh
DAMASMUS_MODE=local DAMASMUS_STORE=/cache/damasmus RUSTC_WRAPPER=damasmus cargo build
```

On a build host with a persistent disk, point the store at a local path. In a container, mount the store directory:

```sh
docker run -v /excsn/cache/damasmus:/cache/damasmus -e DAMASMUS_MODE=local -e DAMASMUS_STORE=/cache/damasmus ...
```

```dockerfile
RUN --mount=type=cache,target=/cache/damasmus DAMASMUS_MODE=local DAMASMUS_STORE=/cache/damasmus cargo build
```

Concurrent builds share one store safely: entries go in by atomic rename and the first writer of a key wins. An entry found without one of its outputs is replaced by the next compile of that key. When two builds need the same crate at once, one compiles it and the other waits for its entry, so it compiles once. `damasmus cache stats` counts those as hits after waiting.

A build runner that stops a build after a stretch with no output can lose a long compile or the final link, since Cargo prints nothing while one crate is compiling. Set `DAMASMUS_HEARTBEAT_SECS` and the wrapper writes a line to stderr at that interval while rustc runs, for cached and uncached compiles alike. Cargo passes it through:

```sh
DAMASMUS_HEARTBEAT_SECS=30 DAMASMUS_MODE=local DAMASMUS_STORE=/cache/damasmus RUSTC_WRAPPER=damasmus cargo build --release
```

```text
damasmus: rustc is still running for retto_agent (30s)
```

Unset, zero or unparseable means no heartbeat. Without it, an uncached compile replaces the wrapper process. With it, rustc runs as a child of the wrapper.

## Error Handling

Every command exits 0 on success and 1 with `damasmus: <message>` on stderr when it cannot run. A config key DamasMus does not have and a `dedup` started while another one runs both end that way:

```text
damasmus: /Users/me/.config/damasmus/config.yaml: Configuration Error: unknown field `state_dir`, expected one of `roots`, `threads`, `stateDir`, `dedup`, `prune`, `cache`
damasmus: another dedup run holds /Users/me/Library/Caches/damasmus/dedup.lock
```

Per-file problems during measure, dedup and prune do not stop the run: they are counted under `Errors:` and the first 20 are printed with their paths.

In wrapper mode DamasMus exits with rustc's own exit code. A problem working out a key passes the compile through to rustc and records the reason in the stats log, so the cache never fails a build that rustc would pass.
