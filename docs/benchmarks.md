# Benchmarks

These measurements compare Graft and Git worktrees for checkout speed, disk use, and dependency workflows.

## First builds from fresh checkouts

![First-build wall time, per-task build time, CPU time, and peak process memory for five concurrent Grafts and clean Git checkouts under nine workloads](assets/dependency-sharing.png)

Every timed task creates a checkout, edits the application, and builds and verifies its own result. Each of the three batches per method starts five tasks concurrently. The commands start with private application outputs in both methods. Before timing, Graft prepares the selected installed dependencies or warms the compiler cache once. The Git baseline uses fresh clones that share source objects. It starts with private installs and build caches, using local copies or feeds for the published dependency inputs so network variability stays outside the measurement.

The **First-build batch** column measures the full workflow until all five tasks finish. **Build per task** includes dependency compilation, restore, bundling, and linking. It includes the SQLite and {fmt} library builds and omits checkout and separate installs of published packages. The raw samples include individual task times. Peak RSS is a sampled sum across the processes in the batch and can count shared pages more than once.

| Workload | Work avoided by Graft | Batch time, Git → Graft |
| --- | --- | ---: |
| Go and x/text | Recompiling packages in a fresh Go build cache | 7.16 s → 0.72 s |
| C and SQLite | Building the static SQLite library in each checkout | 7.82 s → 0.41 s |
| C++ and {fmt} | Building the static formatting library in each checkout | 1.21 s → 0.52 s |
| JavaScript, React and Vite | Installing npm packages before Vite builds the application | 1.30 s → 1.15 s |
| C# and .NET | Populating a separate NuGet package store | 1.57 s → 1.57 s |
| PHP and PHP-Parser | Installing Composer packages | 0.53 s → 0.63 s |
| Java and Jackson | Copying published JARs into the checkout | 0.78 s → 0.99 s |
| Python and NumPy | Installing the published NumPy wheel | 0.74 s → 1.04 s |

SQLite and {fmt} spend less time reaching the first working application because each task links a library built once. JavaScript still bundles its dependencies into each app. The NumPy wheel and Jackson JARs already contain compiled code. In those fixtures, Graft spent longer verifying and attaching the prepared directory than Git spent installing or copying the published files. The Python and PHP fixtures run interpreted applications. [Raw first-build samples](measurements/macos-arm64/dependency-first-build.json)

Git itself creates checkouts. The build tool decides where caches live. For example, Go can reuse a user-level compiler cache across plain Git checkouts, and .NET can reuse a user's NuGet package store. The clean Git baseline gives each task its own caches to model isolated agent environments.

### Rust application builds

The Rust fixture builds the full `git-graft` CLI in every checkout and verifies a marker unique to each task. It uses private target directories and the same downloaded crate sources in all methods. Plain Git invokes Cargo directly. Both Graft methods use `git graft exec` and the project’s warmed sccache store.

| Configuration | Median time per Cargo build | Rust compiler cache hits per batch |
| --- | ---: | ---: |
| Clean Git checkout | 34.43 s | — |
| Default Graft command | 40.27 s | 0 |
| Graft with Cargo paths passed as flags | 32.93 s | 435 |

All five default Graft builds were slower than the five clean Git builds in each of the three rounds. The configured build reused 435 of 520 cacheable compiler requests in every batch and reduced median total CPU time from 270.43 s to 234.55 s against clean Git. The application still has to build and link. [Raw Rust first-build samples](measurements/macos-arm64/rust-application-first-build.json)

On sccache 0.18.0, the default managed build puts unique absolute `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` values in every graft’s compiler environment. That version hashes those values. The configured build passes the same directories through Cargo's `--target-dir` and `--config build.build-dir=...` options and removes the two variables from Cargo's environment. The wrapper can then reuse eligible crates while every graft keeps its own build outputs. Build scripts, procedural macros, and linking can still require work. [sccache 0.18.0 Rust cache keys](https://github.com/mozilla/sccache/blob/v0.18.0/src/compiler/rust.rs#L1486-L1525)

To reproduce the chart on macOS/APFS, put Git, Rust, sccache, Node with npm, Python with pip, C and C++ compilers, .NET, a JDK, PHP with Composer, and Go on `PATH`.

```sh
cargo build --release --locked --bin git-graft
npm run bench:sharing -- --baseline git-clean --agents 5 --rounds 3 --output target/e2e/dependency-first-build.json
npm run bench:sharing -- --rust-app --agents 5 --rounds 3 --output target/e2e/rust-application-first-build.json
uv run --no-project --with matplotlib==3.10.8 python scripts/charts/dependency-sharing.py \
  target/e2e/dependency-first-build.json docs/assets/dependency-sharing.png \
  --rust-app target/e2e/rust-application-first-build.json
```

## Concurrent dependency sharing

Each batch starts ten tasks against one prepared checkout. Git registers worktree metadata one at a time with `--no-checkout` to avoid metadata races. A separate `git restore` materializes the worktree files in parallel. Graft adds, installs, independent edits, builds, and tests run concurrently. The timings are medians from four batches per method on macOS/APFS. The order alternates across rounds. Downloads and initial dependency preparation happen before timing.

- **C and SQLite** went from 16.26 s to 1.12 s by reusing one compiled library across ten tasks. CPU time fell from 95.89 s to 4.84 s and peak process RSS from 2,588 MiB to 124 MiB. The worktree setup compiles the library separately in each checkout.
- **JavaScript** went from 2.70 s to 2.54 s. The individual batch times overlap, and the median CPU time and peak process RSS each fell by 9%.
- **Python** went from 1.66 s to 2.32 s. Peak process RSS fell by 75% and CPU time rose by 30%.
- **Rust** went from 16.47 s to 17.80 s, with overlapping batch times and 140 compiler-cache hits per batch in both methods.

| Workload | What both methods share | What Graft attaches |
| --- | --- | --- |
| JavaScript, React and Vite | A warm npm package cache | The prepared `node_modules/` tree |
| Python and NumPy | A local wheel | The prepared dependency-only `vendor/` directory |
| C and SQLite | The same verified SQLite source | A precompiled static SQLite library |
| Rust and Cargo | The same warm crate downloads and `sccache` store, with cache hits verified in both arms | — |

The worktree tasks run `npm ci`, install the local Python wheel, or compile SQLite in each checkout where applicable. The Graft tasks declare those directories through `dependencies` and check the attachment receipt. Rust uses the cache paths reported by Graft in both arms. The original .NET run skipped explicit NuGet cache setup and the empty-feed check. Its samples are marked in the raw results and omitted from the chart.

CPU time is the sum of user and system CPU time across the batch’s child processes. Peak RSS is the largest sampled sum of resident memory across those processes, including the Rust compiler cache server. It can count shared pages more than once. The samples and exact tool versions are available in the [raw results](measurements/macos-arm64/dependency-sharing.json).

Run from the repository root on macOS/APFS with Git, Rust, sccache, Node 24.5 or newer with npm, Python 3.11–3.14 with pip, a C toolchain, and a .NET 8 or newer SDK. The fixture setup downloads dependencies before the measured builds. The corrected .NET fixture gives both arms the NuGet store reported by Graft and uses an empty package source during timed builds.

```sh
cargo build --release --locked --bin git-graft && npm run bench:sharing
uv run --no-project --with matplotlib==3.10.8 python scripts/charts/dependency-sharing.py target/e2e/sharing-bench.json target/e2e/sharing-bench.png
```

### Attachment versus per-graft install

A second run used full grafts on both sides. Running the ordinary install or compilation in each graft took 13.30 s for SQLite and 3.05 s for JavaScript. Attaching a prepared directory brought those batches to 0.99 s and 2.22 s, respectively. SQLite used less CPU time and peak process RSS. JavaScript used 17% less CPU time, and its peak process RSS rose by 9%. [Raw results](measurements/macos-arm64/dependency-sharing-graft-control.json)

For NumPy, attachment increased wall time from 2.04 s to 2.21 s and reduced peak process RSS from 607 MiB to 183 MiB. The median task spent 1.87 s checking out and attaching NumPy, compared with 0.52 s to check out and 1.16 s to install from the local wheel. The corrected .NET fixture built successfully with the package feed empty. .NET and Rust had similar wall times across the two Graft configurations with their native stores held constant.

Use `npm run bench:sharing -- --baseline graft-install` to reproduce this comparison. The baseline uses `--no-deps` and runs the ordinary install from the same warm cache for workloads that need an install directory. The report records per-task checkout and install times alongside batch wall time, CPU, and peak process RSS.

## Checkout speed

Homebrew/brew at `bc63375ac3a4` has 3,484 tracked entries: 3,318 regular files and 166 symbolic links. Measured on macOS arm64, APFS, Git 2.56.0, with the release build.

| Median | Previous release | git-graft | `git worktree add` |
| --- | ---: | ---: | ---: |
| First checkout from a fresh clone | 544 ms | **428 ms** | 446 ms |
| A later checkout from the same clone | 397 ms | **294 ms** | 283 ms |
| First `git status` in the new checkout | 352–366 ms | **26–28 ms** | 99–100 ms |
| First checkout + first `git status` | 892 ms | **454 ms** | 550 ms |
| Later checkout + first `git status` | 768 ms | **321 ms** | 383 ms |

Ten rounds measured first checkouts and sixteen measured later ones. Each round gave every arm its own APFS clone of the same checkout and ran `git status` in it first, so the clone's index matched its files and the data was warm, as after `git clone`. Arms rotated and alternated order between rounds, and every result had to report a clean `git status`. Other processes kept the host's load average between 4 and 9, so a single run can vary by tens of milliseconds; the paired medians are the comparison to use. [Raw samples](measurements/macos-arm64/homebrew-directory-clones.json)

### Small and freshly committed repositories

Creating a standalone repository has a fixed cost that a linked worktree does not: reserving a recoverable graft, snapshotting the object store and running Git's checks takes Graft about 100 ms even when there is almost nothing to check out. Below a few thousand files, `git worktree add` is therefore faster in absolute terms, although both finish in a fraction of a second. These medians use synthetic repositories whose objects are all loose, as right after `git commit`, measured with a load average of 4–10:

| Repository | git-graft | `git worktree add` |
| --- | ---: | ---: |
| 50 files, first checkout | 98 ms | 21 ms |
| 2,000 files, first checkout | 274 ms | 231 ms |
| 3,000 files, later checkout | 294 ms | 253 ms |
| 30,000 files, later checkout | **2.13 s** | 2.74 s |

Each loose object is a separate file that Graft clones into its snapshot and `git worktree add` inflates, so both slow down with the number of loose objects; at 30,000 the snapshot's clones cost less than writing every file.

The disk saving holds at every size, and from a few thousand files upward Graft's directory clones overtake the cost of writing every file.

## Disk use per checkout

Each value is the increase in physical APFS data extents under a directory holding the primary checkout and its checkouts, measured after each new checkout with [`e2e/apfs-file-data.py`](../e2e/apfs-file-data.py).

| | 1st checkout | 2nd checkout | 3rd checkout |
| --- | ---: | ---: | ---: |
| `git worktree add` | 28.55 MiB | 28.55 MiB | 28.55 MiB |
| git-graft | **0.31 MiB** | **0.29 MiB** | **0.29 MiB** |

A graft's unique data is its private Git index, refs and configuration. Working files and Git packs share their blocks with the primary checkout until they are edited, and an edit allocates only the blocks the editor writes. The measurement excludes directory records and inode metadata, which both methods create.

## A hundred checkouts

[`e2e/scale-bench.ts`](../e2e/scale-bench.ts) creates 100 checkouts of the same 3,484-entry repository one after another, once with `git worktree add` and once with `git graft add`, and measures the physical APFS file data they add. Git runs with default settings for both.

| 100 checkouts | Disk added | Per checkout | Time for all 100 |
| --- | ---: | ---: | ---: |
| `git worktree add` | 2,854.7 MiB | 28.55 MiB | 38.2 s |
| git-graft | **27.8 MiB** | **0.28 MiB** | 43.5 s |

Grafts use 99.0% less disk. Creating the checkouts alone takes about as long either way; Graft's lead is in the first `git status` and in dependencies, below.

## Checkouts with dependencies

[`e2e/dependency-bench.ts`](../e2e/dependency-bench.ts) builds a web project whose dependencies are a typical React, Vite, TypeScript, Vitest and ESLint toolchain (238 packages, an 88 MB `node_modules`) and installs them once in the primary checkout. Each task then needs a checkout it can test in:

| Median of 3 checkouts | Disk added | Ready to test |
| --- | ---: | ---: |
| `git worktree add`, then `npm ci` | 85.38 MiB | 742 ms |
| `git graft add`, with the install shared once by `git graft deps share` | **0.16 MiB** | **237 ms** |

A graft's `node_modules` shares its data with the primary's install, so it costs 99.8% less disk and the checkout is ready 3.1 times sooner. Both arms install from the same warm npm cache, offline.

## Where the time goes

A graft is a standalone repository, so creating one does more than a linked worktree: it reserves a recoverable graft, snapshots the Git object store, and proves every reused file. Graft keeps this ahead of `git worktree add` with these techniques:

- **Directory clones.** A directory whose tracked contents are all reusable, and which holds nothing else in the primary, is cloned with one `clonefileat` call. On Homebrew this covers 3,442 of 3,484 entries and takes about 30 ms, against about 160 ms for per-file clones. Every cloned entry is then verified and anything unexpected is discarded.
- **Git's stat test instead of hashing.** A primary file whose stat data matches its non-racy index entry and whose size matches its blob holds the staged bytes, by the same test `git status` relies on. Its stat must also be unchanged across the clone. Other files are hashed.
- **Recorded stat data.** Graft writes each cloned file's stat into the new index, exactly as Git's checkout does, so the first `git status` reads no file contents.
- **Concurrent Git queries.** Independent read-only Git commands run in parallel instead of one after another.
- **Parallel builds.** Simultaneous adds hold the project's lock only to reserve their names and record the finished grafts, so they build at the same time.
- **Loose object headers.** Right after a commit, the newest objects are loose files, and Git looks up their types and sizes one inflated header at a time. Graft reads the headers of the checkout's loose blobs itself, with several workers, from the primary's cached copies whose stat proves they are the files it cloned, while the checkout writes HEAD and its index.

Set `GIT_GRAFT_TRACE=1` to print the duration of each phase of a command to standard error.

## Reproduce

Build the release binary, then run the real-repository benchmark against a local clone. It never writes to the source repository:

```sh
cargo build --locked --release
npm run bench:source:real -- --repo /path/to/clone --rounds 8
npm run bench:source:real -- --repo /path/to/clone --apfs-file-data   # physical data, separate run
```

Synthetic workflows that include dependency installs, merging and recovery:

```sh
npm run bench:agents
npm run bench:workflow -- --mode shared --add-package
node e2e/scale-bench.ts --repo /path/to/clone --workspaces 100   # disk for many checkouts
node e2e/dependency-bench.ts                                      # real npm dependencies
npm run bench        # three-round disk comparison used in CI
```

Measure wall time and physical data in separate runs, because the extent observer warms filesystem caches. Record the revision, Git version, filesystem and machine load with your results.
