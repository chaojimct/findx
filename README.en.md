# FindX 2.0

[简体中文](README.md) | **English**

This repository is the sole main line for **FindX Next-Gen (v2)**: a high-speed Windows local file indexing and search engine written in [Rust](https://www.rust-lang.org/) (full MFT enumeration + incremental USN Journal updates), **compatible with Everything IPC**, providing a **CLI, resident Windows service, and native GPUI desktop interface**.

> Design goal: sustain millisecond-level response times for typical searches across millions to tens of millions of paths, with memory and disk footprints matching or outperforming Everything under comparable workloads.

| Resource | Link |
| --- | --- |
| **Releases (Windows installer / macOS dmg / Linux deb & AppImage)** | [GitHub Releases](https://github.com/chaojimct/findx/releases) |
| **Product / Overview Page (GitHub Pages)** | <https://chaojimct.github.io/findx/> |
| **v1 Source Archive (.NET, read-only reference)** | Branch [`findx-v1`](https://github.com/chaojimct/findx/tree/findx-v1) (final commit `44d1d38`) |

## Repository and Workspace Notes

- **Remote repository**: `https://github.com/chaojimct/findx` (the only official release source under this user/organization).
- **Daily development (team convention)**: locally, the repository is cloned into a **`findx2` directory**; the directory name is purely a convention and **maps 1-to-1 to the `chaojimct/findx` remote**, with commits and CI running against that workspace.

**First-time Pages setup**: if the [site](https://chaojimct.github.io/findx/) does not update automatically, go to repository **Settings → Pages** and set **Source** to **GitHub Actions** (this repo already includes [`.github/workflows/pages.yml`](.github/workflows/pages.yml)).

**CI**: pushes and PRs run [`.github/workflows/ci.yml`](.github/workflows/ci.yml), executing workspace tests and compiling the GUI on Windows, macOS, and Linux.

**Automated releases**: pushing a `v*` tag triggers [`.github/workflows/release.yml`](.github/workflows/release.yml), which builds the native Windows installer and publishes it to [Releases](https://github.com/chaojimct/findx/releases) (native macOS/Linux packaging TBD):

- **Windows**: `cargo build --release` (native GPUI GUI + CLI + service) + Inno Setup → `FindX-<ver>-setup.exe`
- **macOS / Linux**: no native GUI installer yet; the CLI and service can be built from source

## Windows Installer (Inno Setup, Same Lineage as v1)

- **Pipeline**: `cargo build --release -p findx2-gui-native -p findx2-service -p findx2-cli` → `powershell -File installer\stage-inno.ps1` syncs `target/release` to `installer/stage` → `ISCC` compiles [`installer/FindX.iss`](installer/FindX.iss) (in CI this is handled via `choco install innosetup` and `iscc /DMyAppVersion=...`). The output binary is named **`FindX-<version>-setup.exe`** in the repository root `dist/`.
- **Wizard options**: **Chinese / English**, **Start Menu / Desktop shortcuts**, **register `FindX2Search` service** (enabled by default), **add install directory to system PATH** (for running `findx2` / `fx` directly), and **launch FindX after installation**. The setup logic lives in the [`[Code]` section of `FindX.iss`](installer/FindX.iss) (running `findx2-service install`, `sc start`, writing `FindX.installed`, etc.), following the style of the legacy [`findx-v1:installer/FindX.iss`](https://github.com/chaojimct/findx/blob/findx-v1/installer/FindX.iss).
- **GUI convention**: when installing the service, the installer writes a **`FindX.installed`** marker next to `FindX`. On first launch without local settings, the GUI uses **ProgramData index + service mode** (see `findx_settings.rs`). If the service is **not** selected, the marker is omitted to support portable/standalone usage.
- **Manual local installer build** (with [Inno Setup 6](https://jrsoftware.org/isdl.php) installed and `ISCC` on `PATH`): `cargo build --release -p findx2-gui-native -p findx2-service -p findx2-cli` → `powershell -File installer\stage-inno.ps1 -StageDir <stage-dir>` → `iscc /DMyAppVersion=x.y.z /DPublishDir=<stage-abs-path> installer\FindX.iss`. `Languages\*.isl` files are bundled in `installer/Languages/` so builds do not depend on Inno Setup's `compiler:Languages` directory (matching CI). Match the version number with the release tag (output goes to `dist/` at the repo root).

## macOS / Linux Packaging

- No native GUI installer is available yet. The CLI and service can be built from source (`cargo build --release -p findx2-cli -p findx2-service`).
- **Index files** are stored in the user data directory: on macOS this is `~/Library/Application Support/FindX/index.bin` (do not place it inside the `.app` bundle).
- To search **Desktop / Documents / Downloads**, grant FindX access under **System Settings → Privacy & Security → Full Disk Access**.

## Feature Overview (v2)

- **Indexing & incremental updates**: direct `$MFT` read for initial build (populates full metadata synchronously and writes v7 segmented directories directly) + USN Journal resume, supporting multiple volumes, checkpoints, and WAL v2 (see [Indexing and Metadata Backfill](#indexing-and-metadata-backfill) below).
- **Multiple entry points**: `findx2` CLI for local search and index builds; `findx2-service` for Named Pipe IPC and Everything compatibility; **FindX** (native GPUI) tray and search UI, supporting either service mode or single-process elevated mode.
- **Query syntax**: top-level `|` OR, multi-term AND, `!` exclusion, various `func:` filters, and time/size/path modifiers (see [Query Syntax (Summary)](#query-syntax-summary) below).
- **Full-text & content search**: tantivy inverted index + jieba tokenization covering Office / PDF / source code / plain text, with optional OCR; a companion pinyin index allows Chinese filenames to match by pinyin.
- **AI interface (MCP)**: `findx mcp` exposes 10 tools; all write operations must go through `plan → user approval → apply`, support `undo`, and are fully audited.
- **WSL indexing**: runs a static agent inside each WSL distribution and mounts Linux files as virtual volumes under "This PC".
- **Notifications**: index build completion, service anomalies, and pending AI approvals are delivered uniformly via `findx2-notify` (tray balloon notifications with disk-backed retry on failure).

## Performance and Memory

**Measurement note (2026-12, verified on 2.7.16)**: the table below reflects benchmarks from versions 2.3–2.4 using the **v5 single-file format** and is kept for historical reference only. Starting with 2.4.7, the primary format is a **segmented directory**, and starting with 2.7.0 it is **v7** (`FORMAT_VERSION_CURRENT = V7`, 40 B `FileEntry` including `AllocationSize`, `ENTRY_SIZE = 40`; the on-disk directory retains the name `index.bin.v6/`, while the actual format version is recorded in `manifest.json`). For current v7 disk, memory, load, and search latency figures, rely on live runs of `findx2 first-run-bench` / `perf_suite` and release notes: on a 2.7.0 production index (1.85M entries), disk usage went from 185.5 MB → 202.8 MB (+17.3 MB) and memory increased by +18.9 MB. **Do not treat the table below as current-version numbers.**

| Metric (v5 single-file baseline, 2.3–2.4) | findx2 | Everything 1.5 |
| --- | --- | --- |
| Service resident RSS | 691.9 MB | ~700 MB |
| `index.bin` size (v5) | 550 MiB | n/a |
| Index load time | 6.4 s | n/a |
| Common single-word search latency (truncated at 500 hits) | 75 – 89 ms | ~80 ms |
| Full scan (4.29M hits, single char `n`) | 110 ms | n/a |

Since 2.5.14, metadata is no longer populated via background backfill: full rebuilds use **direct `$MFT` extent reads** (see [Indexing and Metadata Backfill](#indexing-and-metadata-backfill) below), reducing end-to-end time for 4.28M entries from **~282 s → ~15 s**. For direct initial v7 segmented directory writes and first-launch memory optimizations, see the global improvement plans under `docs/`.

Recent memory optimization steps (1.2 GB → 691 MB):

1. `FrnIdxMap`: replaced `FxHashMap<u64, u32>` with `sorted: Vec<(u64, u32)> + overlay`, saving ~200 MB.
2. Removed `names_lower_buf`: the search hot path performs on-the-fly ASCII lowercasing into a stack buffer (`name_lower_into`), saving ~175 MB.
3. Compacted `FileEntry` from 40 B → 32 B: changed `mtime`/`ctime` from `FILETIME` (`u64`) to Unix seconds (`u32`, valid through year 2106), while external IPC/`SearchHit` still returns `FILETIME` with zero compatibility breakage; bumped `index.bin` to v5 (with automatic migration from v4), saving ~125 MB RAM + 64 MiB on disk. (In v7, `FileEntry` returned to 40 B due to adding `allocated`; see [Index File Format](#index-file-format) below.)
4. Build-time name interning in `names_buf`: duplicate file/directory names share the same byte slice (high duplication in `node_modules`, `.git/objects`, `WinSxS`, etc.), and null-terminating directory names allows identical file and directory names to share storage. The deduplication hash table is freed immediately after building, yielding **zero runtime resident overhead** while shrinking `index.bin` without changing the v5 format. On a local 3.71M-entry dataset (`C:\Windows` + user directories), `names_buf` shrank from 84.6 MB → 45.2 MB, a 46.6% reduction (reproducible via `cargo run -p findx2-core --release --example dedup_stat -- <dir>`).

## Substring Query Pruning (Trigram Inverted Index) and mmap Loading

Inspired by `plocate`'s trigram inverted index, FindX adds a **pruning layer** for case-insensitive literal queries: each filename is split into 3-byte sequences (trigrams) to build a `trigram → matching entry bitmap` inverted index. A query intersects the bitmaps of all trigrams in the needle to form a candidate set, and only runs the existing `memmem` verification chain on those candidates. Because matching every trigram is a **necessary condition** (a name containing the needle must contain all its trigrams), the candidate set is guaranteed to be a superset of true matches with zero false negatives.

- **Sidecar `<index>.tri`**: mounted read-only via `mmap`, keeping postings in the OS page cache and deserializing on demand (near-zero private RSS), backed by a 64 MB bitmap LRU cache.
- **Incremental maintenance**: USN renames/additions are recorded in the `tri_pending` bitmap (merged into candidates at query time). Once pending entries exceed `max(entry_count / 32, 65536)`, the service rebuilds the sidecar in the background and hot-swaps it (shared read lock during build, zero search blocking).
- **Fallback conditions**: needle shorter than 3 bytes, case-sensitive queries, regex/glob paths, or candidate set exceeding 1/3 of the table (for high-frequency terms, a full SIMD scan is faster). Pinyin queries bypass this layer and use the dedicated pruning path below.
- **`startwith:` / `endwith:` also pruned**: since they are exact AND filters, a name starting with `X` must contain all trigrams of `X`, so the candidate set remains a superset of true hits.
- **mmap prefetch**: after mapping `index.bin` and sidecars, `PrefetchVirtualMemory` (Windows 8+, dynamically resolved via `GetProcAddress`) pulls the entire range into the page cache in one go, eliminating ~12k page-fault jitter spikes on the first query.

Benchmarks on 1.15M entries (80.7 MiB index, reproducible via `cargo run -p findx2-core --release --example tri_bench -- index.bin`):

| Query | Full scan | Trigram pruning | Speedup |
| --- | --- | --- | --- |
| `kernel32` (121 hits) | 5.05 ms | **0.35 ms** | **14.3x** |
| `.gitignore` (313 hits) | 5.51 ms | **0.60 ms** | **9.2x** |
| `template` (1902 hits) | 7.83 ms | **2.56 ms** | 3.1x |
| `config` (9627 hits) | 9.04 ms | **3.15 ms** | 2.9x |
| `startwith:kernel32` (40 hits) | 72.53 ms | **0.22 ms** | **323.8x** |
| `startwith:readme` (6167 hits) | 75.58 ms | **2.59 ms** | **29.2x** |
| `startwith:config` (1241 hits) | 76.44 ms | **3.80 ms** | **20.1x** |

Prefix queries previously hit a slow per-entry `retain` path (72–76 ms) and see the largest gains from pruning. Sidecar build cost is 0.59 s / 49.8 MiB (performed once in the background during indexing or service startup). Sparser queries benefit most, while high-frequency terms fall back to a full scan with no extra overhead.

Loading the legacy v5 single-file format uses an **mmap + bulk `memcpy`** fast path (after verifying `align_of::<FileEntry>` alignment on the entries segment, falling back to per-entry parsing if unaligned): 63 ms for 1.15M entries and ~0.7 s for 8.5M entries (even faster with a warm page cache). Since 2.5, with v6/v7 segmented directories as the primary format, segments are loaded via `read_exact` (`persist_tx::load_current`), while the trigram sidecar continues to use `mmap` + prefetch.

## Pinyin Query Pruning (trigram ∪ cjk_names)

Pinyin Auto mode (the GUI default) previously ran the `lita` pinyin regex across the entire table (dense DFA ~50 ns/entry + pinyin table lookup for Chinese characters), taking 10–80 ms at the million-entry scale. The pruning insight is that any name matched by `lita` **must satisfy at least one of two conditions**:

1. **Literal match**: the name contains the needle's case-insensitive ASCII byte sequence → detectable by the trigram inverted index;
2. **Pinyin match**: the name contains at least one pinyin-eligible character (UTF-8 byte ≥ `0xE2`, roughly code point ≥ `U+2000`) → detectable by the `cjk_names` bitmap.

Therefore, `candidates = ∩ᵢ (trigram(nᵢ) ∪ cjk_names)` (multi-needle AND) `∪ tri_pending` is always a superset of true matches; the `lita` regex verification chain still runs on the candidates, guaranteeing zero false negatives. On pure-English indexes, `cjk_names` is empty and pruning reduces to pure trigram pruning; as the share of Chinese filenames increases, pruning becomes more conservative (falling back to a full scan if candidates exceed 1/3 of the table).

- **`cjk_names` bitmap**: a runtime-only field rebuilt by a parallel scan over names after loading/building (~10 ms for 1.15M entries), kept in sync with `tri_pending` on USN updates via `note_name_change`.
- **Guards**: falls back to a full scan when case-sensitive, when any needle contains regex metacharacters (`.` `*`, etc., which alter literal semantics), or when all needles are shorter than 3 bytes.
- **Consistency regression test**: `pinyin_prune_consistency_with_trigram_sidecar` (fixture + 600 noise entries, verifying exact result parity with and without the sidecar).

Benchmarks on 1.15M entries (same `tri_bench`, with `--features pinyin`):

| Query | Pinyin Auto full scan | After pruning | Speedup |
| --- | --- | --- | --- |
| `config` (1000 hits) | 16.76 ms | **3.74 ms** | 4.5x |
| `weixin` (108 hits, pinyin matching Chinese names) | 11.09 ms | **0.45 ms** | **24.5x** |
| `jisuanqi` (0 hits, no matching Chinese targets) | 9.73 ms | **0.25 ms** | **38.9x** |
| `startwith:config` (1000 hits) | 82.20 ms | **4.10 ms** | **20.0x** |
| `startwith:jisuanqi` (0 hits) | 76.88 ms | **0.00 ms** | >10⁴x |

## Two-Phase Filtering for `path:` Queries

To save memory, v6/v7 segmented indexes **deliberately do not materialize** full directory paths (matching Everything; `dir_paths_buf` only existed when backfilling legacy v2–v4 formats). The old `path:` implementation reconstructed the lowercased full path along the `dir_idx` parent chain for **every candidate hit** before substring matching. Multiplying heap-allocating parent-chain walks by the hit count was catastrophic: **6.5 s** on a 4.14M-entry index.

The key observation for two-phase filtering: there are only ~550K directories versus ~4.14M entries—**all entries in the same directory share the exact same directory path**, so computing it once per directory is enough:

1. **Candidate superset**: build a temporary per-query `dir_idx → lowercased directory path` table (single forward pass leveraging the `parent_idx < i` topological order). If the needle occurs in `drive:dir\name`, it either lies wholly within a single component or straddles one or more separators—for each straddled separator, both sides (`s\alice` → `s`, `alice`) are added to a **variant table**. Any entry name (case-insensitive) or directory path matching any variant hits directly, and directory hits propagate down the parent chain (memoized, `O(num_dirs)`), yielding the candidate set.
2. **Exact verification**: reconstruct full paths and run `memmem` only on candidates, producing results **strictly identical** to a naive full-path scan.

Since 2.4.2, two-phase filtering was upgraded to **two-tier exact / suspect candidates**:

- **Two-tier split**: matches contained wholly within a single component can be decided conclusively (entry name `memmem`s the full needle, or an ancestor directory path contains the full needle so its entire subtree matches). Only separator-straddling variant matches require path reconstruction. Candidates are thus split into `exact` (accepted directly without building paths) and `check` (targeted verification) bitmaps—**when the needle contains no separator, `check` is always empty and phase 2 disappears entirely** (maximizing speed for common queries like `path:users`).
- **Trigram name pruning**: when all variants are ≥ 3 bytes, query the existing trigram inverted index first and take the bitmap union superset, so entry-side lowercasing + `memmem` runs only on entries in that bitmap; falls back to a full scan if the sidecar is missing or candidates exceed 1/3 of the table.
- **Small hit-set fast path**: when `hits ≤ 50,000` (interactive narrowing by typing a name first, then adding `path:`), verify hits directly without building the directory table or scanning the full index.
- **1-byte straddling fragments included in variant table**: in `path:a\d` (straddling `data\deep`), both sides are only 1 byte; rejecting them under the old minimum length caused false negatives (caught by equivalence regression tests). The minimum was relaxed—correctness comes first, and ultra-short straddling queries take the slow path.

Two regression test suites pin exact equivalence: `path_two_phase_filter_matches_naive_full_path_scan` (10 queries covering straddling separators like `c:\us` and `s\alice`, leading/trailing separators, directory entries themselves, etc.) and `path_two_phase_large_hits_exact_check_split_matches_naive` (60,000 entries exceeding the small-set threshold to force the full two-phase engine, tested both with and without the trigram sidecar × 6 needles).

Benchmarks on a 4.14M–4.25M-entry index (`ROUNDS=9 cargo run --release -p findx2-core --example perf_suite -- <index.bin>`):

| Query | Naive implementation | Two-phase (2.4.1) | Two-tier + trigram (2.4.2) |
| --- | --- | --- | --- |
| `path:users` (~12,000 hits) | **6553.7 ms** | **950.2 ms** (~6.9x) | **313.2 ms** (~21x) |

All other 10 benchmark queries (substring / ext / folder / startwith / endwith / pinyin / sorting) show zero regressions; the remaining ~300 ms cost comes from building the directory table, evaluating directories, one lightweight pass over the index (one array lookup per entry), and iterating hits.

## Indexing and Metadata Backfill

*(As of 2026-12 / v2.7.16; earlier notes in this section describing "fast first pass with size=0 + two-phase background `fetch_dir_meta_batched`" are obsolete.)*

**Full metadata is populated on the very first pass.** Both code paths in `findx2_windows::mft::scan_volume_inner` synchronously fill `size / mtime / ctime / allocated`:

- **Direct `$MFT` extent read (preferred, since 2.5.14)**: `mft_extents::scan_volume_extents` retrieves the `$MFT` extent list via `FSCTL_GET_RETRIEVAL_POINTERS` and parses records in parallel (`mft_read`), extracting `$DATA` size, `AllocatedSize`, timestamps, and `FILE_NAME` in a single pass; trailing gaps are filled via `OpenFileById`. Version 2.5.16 fixed USA/fixup corruption and abnormal huge sizes (falling back to ENUM when >1 PiB). End-to-end indexing of 4.28M entries on the same machine dropped from **~282 s → ~15 s**. Controllable via `FINDX2_MFT_SOURCE=auto|extents|enum`.
- **ENUM fallback** (when extents are unavailable or non-NTFS): SSDs use `NtQueryDirectoryFile` + `OpenFileById` fallback; HDDs use `mft_read::read_mft_metadata` (direct `$MFT` read) + `OpenFileById` fallback. FAT/exFAT volumes use directory traversal indexing (added in 2.7.13, without USN incremental updates).
- Whether metadata is complete is determined faithfully from scan results (`metadata_is_complete`), **no longer tied to `--full-stat`**.

**Direct v7 segmented directory output on initial build (since 2.7.17)**: `build_full_disk_index` no longer writes a v5 single-file `index.bin`; instead it attaches the trigram sidecar to the store and calls `v6_save_full` directly to publish the initial v7 generation (`manifest.json` / `published.json` as commit points, containing 40 B entries, frns, dirs, ranges, names, dirpaths, and trigram). Service startup loads directly via `v6_load`; v5 `index.bin` remains only as a read-only migration fallback for legacy indexes.

**Backfill (triggered only on legacy index upgrades or recovery)**: on service startup, `backfill.rs` only runs if `metadata_ready=false` or `allocated_ready=false` (legacy v5/v6 indexes missing `allocated`). Since 2.7.11, backfill also uses **`$MFT` volume scanning** (`findx2_windows::scan_volume`; ~2.5 minutes for 3.5M files on `C:`). Batches are capped at ≤2 MiB, finalized via `FullResync` persistence, and progress is tracked in `metadata_overlay` without blocking searches. Disable with `FINDX2_DISABLE_BACKFILL=1`.

> Historical note: user-mode `CreateFile("\\?\X:\$MFT")` reads previously hit `ERROR_ACCESS_DENIED(5)` on Windows 10/11 (no longer restricted once the service runs as `SYSTEM`). Direct reads now go through application-layer `$MFT` extent parsing (`mft_read.rs` / `mft_extents.rs`); the old two-phase `fetch_dir_meta_batched` only survives as a fallback inside `nt_dir_query.rs`.

## Reusable Crates (xdoc-model / xdoc-gpui / findx2-pinyin)

Core **general-purpose** preview and search capabilities have been extracted into three standalone reusable crates with no dependency on FindX's application logic or IPC:

| Crate | Version | Scope | Dependencies |
|---|---|---|---|
| [`findx2-pinyin`](crates/findx2-pinyin) | `0.1.0` | Canonical pinyin alphabet implementation (`ü→v` normalization, syllable segmentation) | `pinyin` |
| [`xdoc-model`](crates/xdoc-model) | `0.1.0` | Document parsing and layout model (`docx/doc/xlsx/xls/pptx/ppt/md/csv/odf/msg/rtf/pdf`) | Format-specific parsers |
| [`xdoc-gpui`](crates/xdoc-gpui) | `0.1.0` | GPUI document rendering component (theme colors and image decoding injected by host) | `gpui-kit =0.9.1` |

```toml
# crates.io
xdoc-gpui = "0.1"

# or git (pinned by tag)
xdoc-gpui = { git = "https://github.com/chaojimct/findx", tag = "xdoc-v0.1.0", package = "xdoc-gpui" }

# or local path in the same workspace
xdoc-gpui = { path = "../findx/crates/xdoc-gpui" }
```

- Usage & API: [`crates/xdoc-gpui/README.md`](crates/xdoc-gpui/README.md)
- **Publishing / upgrading `gpui-kit` / versioning policy / failure recovery**: [`docs/XDOC-RELEASE-RUNBOOK.md`](docs/XDOC-RELEASE-RUNBOOK.md)
- Library versions are independent of the app version (crates `0.1.x`, app `2.7.x`).

## Full-Text Search / AI Interface / WSL (New in 2.5–2.7)

**Full-text index** (`findx2-content`, tantivy schema v6) covers Office documents, PDFs (via `pdfium` rasterization), Markdown/CSV/code, and plain text, with optional OCR add-on support. Schema fields include `title`, `author`, `company`, `tags`, `partial_reasons`, `has_macros`, and `has_external_links`, paired with a pinyin companion index so Chinese filenames can be matched by pinyin. Indexing uses a **document-first two-stage pipeline**: documents become searchable immediately while source code is filled in the background, and checkpoints record the active stage for resumable builds.

```bash
findx2 content-index --index index.bin            # Incremental build
findx2 content-index --index index.bin --rebuild  # Full rebuild (refused while service is running; see below)
findx2 content-optimize --index index.bin
```

> A tantivy index directory supports only a **single writer**. Running CLI `--rebuild` concurrently against the same index while the service is running silently dropped **21%** of documents in testing (1,056,274 extracted vs. only 831,386 committed, with no log errors). Always trigger rebuilds via GUI **Settings → Full-Text Index → Rebuild**, which builds inside the service without interrupting queries. The escape hatch `FINDX_ALLOW_CONCURRENT_CONTENT_BUILD=1` is for debugging only.

**AI Interface (MCP)**: `findx mcp` speaks JSON-RPC 2.0 over stdio, allowing Claude Desktop, Cursor, or Codex to connect with just an executable path and arguments (reusing `findx2.exe` with no extra binary to ship):

| Tier | Tools |
| --- | --- |
| Read-only (all enabled by default) | `search_files` `get_index_status` `usage_top` `disk_report` `list_tags` |
| Planning | `organize_plan` |
| Write operations (approval required) | `organize_apply` `undo_operation` `tag_apply` `rename_apply` |

Write operations **never go through** `findx2-service` (which runs as `LocalSystem`; modifying user files as SYSTEM would change ownership to SYSTEM and pollute ACLs). Instead, `findx2-actions` executes them in the interactive user session. Safeguards include a 10-minute TTL on `plan_id`, `plan_stale` rejection on `items_hash` mismatch, disk-backed approval queue under `%LOCALAPPDATA%\FindX\approvals`, 300 s timeout treated as denial while retaining the entry for later approval, single-use approvals deleted immediately on read, and full audit logging to `audit/mcp.jsonl`. See [`docs/ARCHITECTURE-2026-12.md`](docs/ARCHITECTURE-2026-12.md) for architecture details.

**WSL Indexing**: rather than enumerating over 9P from Windows (measured at 1.8k entries/s—30 minutes for 3M entries, with unstable inodes), FindX runs a static musl agent (`findx2-wsl-agent`) inside each WSL distribution to scan native inodes (37 seconds at the same scale). Results are mounted under "This PC" as virtual volumes (`volume_letter = 0xC0 + n`, `root_prefix = \wsl.localhost\<distro>`) supporting search, preview, and open, with `inotify` for incremental updates. See [`docs/WSL-INDEXING.md`](docs/WSL-INDEXING.md).

**Notifications**: `findx2-notify` delivers notifications for index completion, service errors, available updates, and pending AI approvals. The primary transport is tray balloon notifications (`NIF_INFO`, requiring no shortcut AUMID), with failed deliveries persisted to `pending.jsonl` for retry on next launch. Identical `Info` notices are coalesced within a 30-second window; `ApprovalPending` notifications are **never coalesced**.

## Workspace Layout

```
crates/
  findx2-core        # Index structures, query parser, search engine, usage aggregation, persistence (v5/v6/v7 + WAL) — platform-agnostic
  findx2-policy      # Unified exclusion policy: dir prefix/glob/regex/.gitignore across file_index, content, and archive scopes
  findx2-windows     # MFT enumeration, USN incremental updates, OpenFileById & batched dir queries, NTFS identity/topology
  findx2-linux       # Linux platform backend (parallel getdents64 scanning)
  findx2-macos       # macOS platform backend
  findx2-ipc         # Shared service/client DTOs and JSON-lines protocol (Named Pipe / Unix socket)
  findx2-service     # findx2-service.exe: index loader, USN watcher, Named Pipe, Everything IPC, content/archive/OCR, startup auto-compaction
  findx2-cli         # findx2.exe / fx.exe: index/search/status/compact/watch/remote/content-index/policy/mcp
  findx2-content     # Full-text index (tantivy, schema v6): extraction, OCR, pinyin companion index, snippets, facts
  findx2-archive     # Archive entry parsing (zip/tar, etc.)
  findx2-actions     # Write-action layer: tags, organize plans, batch rename, Recycle Bin, approval queue (shared by GUI & AI)
  findx2-notify      # Notification subsystem: tray balloons (NIF_INFO), deduplication/coalescing, persistent retry
  findx2-mcp         # MCP server: 10 tools + plan/apply/undo + approval queue + audit log
  findx2-wsl-agent   # Static musl agent: scan / watch inside WSL distributions
  findx2-gui-native  # Native GPUI UI (search/files/usage/preview/settings/approvals), communicates solely over IPC
  xdoc-model         # Document parsing and layout model (docx/doc/xlsx/xls/pptx/ppt/md/csv/odf/msg/rtf/pdf)
  xdoc-gpui          # GPUI document rendering component (theme & image decoding injected by host, pins gpui-kit =0.9.1)
  findx2-pinyin      # Canonical pinyin alphabet implementation (ü→v normalization, syllable segmentation)
```

## Two Operating Modes

`findx2-service` handles indexing, USN monitoring, Named Pipe IPC, and Everything IPC; the native GUI is a pure client. They can be combined in two ways:

### Mode A: Service Mode (Recommended)

The GUI runs under a standard user account while the indexing service is managed by the Windows Service Control Manager (SCM).

```bash
# 1) One-time initial index build (first run requires Administrator privileges to read MFT/USN)
findx2 index --output index.bin

# 2) Register and start the Windows service (Administrator)
findx2-service install --index <absolute-path>\index.bin
sc start FindX2Search

# 3) Launch the GUI (standard user is sufficient)
cargo run --release -p findx2-gui-native    # development
# For packaged builds, see "Windows Installer" above
```

If the GUI cannot connect to the pipe on startup, it guides you through installing the service. **In this mode, the GUI itself never requires Administrator privileges.**

### Mode B: Standalone UAC Mode

Both the GUI and the indexing service run inside a single UAC-elevated process without depending on SCM. Well-suited for portable usage or environments without service-installation privileges.

Launch the GUI with "Run as administrator"; it automatically builds the index on first launch and shuts down the service when closed.

The chosen mode is saved in GUI settings as `runMode = "service" | "standalone"`, and you are prompted to pick one on first launch.

## CLI Quick Reference

```bash
# Build index (enumerates all local fixed/removable drives by default; requires Administrator on first run)
findx2 index --output index.bin
findx2 index --volumes C:,D: --full-stat   # Full metadata (slower initial pass)

# Local search (no service required)
findx2 search --index index.bin "keyword ext:txt"
findx2 search --index index.bin "readme" --columns name,path
findx2 search --index index.bin "test" --json

# Index status
findx2 status --index index.bin

# Incremental watch (resumes from checkpoint)
findx2 watch --index index.bin --volume C: --save-interval-secs 30

# Query the running service over Named Pipe
findx2 remote "keyword" --index index.bin
```

## Service Commands

```bash
# Run in foreground for debugging (Administrator)
findx2-service --index index.bin

# Install / uninstall Windows service (Administrator)
findx2-service install --index <absolute-path>\index.bin
findx2-service uninstall
```

The service listens on `\\.\pipe\findx2` (configurable via `--pipe`) and also registers Everything IPC compatibility windows (`EVERYTHING` / `EVERYTHING_TASKBAR_NOTIFICATION`).

## Query Syntax (Summary)

- Top-level `|` OR (respects `|` inside quotes); space-separated bare terms are ANDed; prefix `!` negates a token.
- `func:` arguments support `"double quotes"` for multi-word values.
- **`parent:` + `nosubfolders:`**: matches direct children of a parent directory only.
- **`size:empty`**: zero-byte files; **`dm:` / `dc:`**: supports calendar weeks/months (`thisweek`, `lastmonth`, `YYYY-MM`, etc.).
- `nopath:` / `nowfn:` / `wildcards:` / `depth:` / `child:` / `empty:` / `dupe:` / `sizedupe:` / `content:` (slow disk-read path).
- Unknown `xxx:...` modifiers **fail to parse** rather than being silently ignored.

## Optional Features

- **Pinyin search**: `cargo build -p findx2-cli --features pinyin`, then pass `--pinyin` at runtime.
- Pinyin fixture tests: `cargo test -p findx2-core --features pinyin --test pinyin_files_for_test`
- Pinyin latency benchmarks: `cargo bench -p findx2-core --features pinyin --bench pinyin_perf`

## Index File Format

The current format is **v7**, stored on disk as a **segmented directory** `index.bin.v6/` (the directory name retains the `v6` suffix; the actual format version lives in `manifest.json`):

| File | Contents |
| --- | --- |
| `manifest.json` | Version / generation / segment lengths / per-volume cursors; committed atomically via `tmp` + `rename` as the sole commit point |
| `entries.dat` | `N × 40 B` fixed-size `FileEntry` records (`mtime`/`ctime` as `u32` Unix seconds; includes physical `allocated` size starting in v7) |
| `frns.dat` / `dirs.dat` / `ranges.dat` | `N × 8 B` FRNs, `D × 24 B` directories, `D × 8 B` path ranges |
| `names.dat` | Variable-length string pool (interned at build time), append-only |
| `dirpaths.dat` | Normally empty — full directory paths are assembled on demand via the parent chain rather than materialized |

Commit protocol: read `manifest.json` → truncate each segment to its recorded manifest length (discarding any torn tail from a prior crash) → replay the current mutation batch (in-place `pwrite` / tail append; any offset mismatch triggers `NeedFull` rebuild) → `sync_all` → atomically rename the new manifest (generation +1). A crash before rename rolls back to the previous generation and replays USN idempotently from the old cursor; after rename it is durable. Paired with WAL v2 (`wal.rs`) and `checkpoint_fence` write barriers. `watch` persists the real `volume_serial`, `usn_journal_id`, and `last_usn` to resume from cursor, triggering a full volume rebuild if the USN Journal is recreated (ID changes).

Compatibility: **v2/v3/v4 are explicitly rejected** (field-level encoding had UB, historically manifesting as being "stuck indexing") with an error instructing you to rebuild the index. Both v5 single-file and v6 segmented directories can still be loaded (missing `allocated` defaults to 0, then the service runs a single MFT backfill pass and persists as v7).

Trigram pruning uses two sidecars: `<index>.tri` (inverted index, atomically swapped on build/rebuild) and `<index>.tri.pending` (incremental bitmap + snapshot entry count, persisted alongside `index.bin`; if the snapshot counts disagree on load, pruning is disabled and queries fall back to a full scan). Missing or corrupted sidecars degrade silently, and the service rebuilds them in the background on startup.

## Versioning (GUI / Installer)

- The Rust workspace version is defined in root **`Cargo.toml`** under `workspace.package.version` (inherited by workspace crates).
- The **Inno Setup** installer version is passed in CI via **`/DMyAppVersion=`** to [`installer/FindX.iss`](installer/FindX.iss) (matching the numeric portion of the git tag, e.g. `v2.5.9`); `#define MyAppVersion` inside the `.iss` file serves as the default for local builds without arguments.

See [`CHANGELOG.md`](CHANGELOG.md) at the repository root for release history.

## Start with System

Enabling **Start with System** in Settings automatically launches the FindX tray UI upon user sign-in. It writes to the current user's `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` registry key and **does not require Administrator privileges**. The entry is immediately read back for verification, and any failure is surfaced in the UI rather than silently swallowed. The registry is the source of truth; `auto_start_app` in the settings file is only a mirror.

Two commonly confused points:

- **This toggle controls only the tray UI** (`FindX.exe`). The `FindX2Search` indexing service is started by SCM via `AutoStart`, independent of this toggle; disabling it does not stop indexing.
- On non-Windows platforms, the toggle explicitly reports "not supported yet" rather than faking success.

The same settings page also has a separate **"Auto-start indexing service on GUI launch"** option, which controls how the GUI interacts with the in-session indexing process—not Windows logon auto-start.

## Index Loading Observability

Loading `index.bin` (`load_index_bin`) deserializes each segment and rebuilds the trigram state, which can take tens of seconds to several minutes on huge indexes. During this window, the service already listens on the Named Pipe while the engine slot is still empty, reporting `loading=true` in `Status`. Since 2.4.0, this is no longer a static "Loading..." state:

| Field | Meaning |
| --- | --- |
| `loading_stage` | Human-readable stage description including phase index, elapsed time, and entry count |
| `loading_elapsed_secs` | Seconds elapsed since loading began |
| `loading_phase_done` / `loading_phase_total` | Current phase / total phases |

The eight phases are: open index file → read header → parse entries → parse directories → parse FRNs → build lookup tables → build filters → build CJK bitmap. All fields use `#[serde(default)]`, so the GUI gracefully falls back to `Loading (Ns elapsed)` against older services, while older GUIs ignore the extra fields from newer services.

Status bar example: `Index: Loading · Parsing entries (phase 3/8, 42s elapsed, 310M entries total)`.

### Capacity Constraints and Reclamation for Very Large Indexes

Historically, a production `C:\ProgramData\FindX\index.bin` grew to **309M entries / 17.72 GB**, giving a memory lower bound of **~21.9 GB** under the layout at the time:

| Component | Estimate |
| --- | --- |
| `entries` (309M × 32 B) | 9.21 GB |
| `names_buf` | 4.63 GB |
| `MetaOverlay` (309M × 16 B, non-lazy) | 4.60 GB |
| `FrnIdxMap` | ≈3.45 GB |

When physical RAM was insufficient, index loading and subsequent metadata backfill thrashed the page file, stretching load times into minutes.

#### Why There Were 309M Entries: Monotonically Growing Tombstones

Previously, volume rebuilds merged data by tombstoning the entire old volume range and appending new entries (`merge_rebuilt_volume` → `old.delete_entry(i)` in `findx2-service/src/run.rs`), **marking entries deleted without physically removing them**. Every full volume rebuild left all old entries behind as tombstones, so the total entry count only ever grew.

Measurements on that real-world index:

| Metric | Measured value |
| --- | --- |
| Total entries | 309,031,075 |
| Tombstones | 305,160,707 (**98.75%**) |
| Live entries | **3,870,368** |
| Tombstone : live ratio | ~**80 : 1** |
| Disk footprint | 61.6 bytes/entry (17.72 GB) |
| Load time | **55–83 s** |

In other words, ~16.5 GB of that 17.7 GB index was dead data, with fewer than 4 million live entries. `fused_scan` still had to check `is_deleted()` across all 309M entries, slowing a `readme` substring search to **31–44 ms**.

**Resolved at three levels** (2026-09-21 measurement after deleting & rebuilding: **4,078,467 entries / 234 MB**, load time **0.35 s**, resident RAM **375 MB**, full build in just **25.3 s**):

1. **Physical compaction (`IndexStore::compact_tombstones`)**: physically removes tombstoned entries from the index and remaps all coupled indices in one pass. Uses a "compute keep-set, then rewrite everything" strategy instead of repeated `remove` calls—the latter would be `O(n²)` and error-prone to keep in sync.

   | Index / Structure | Handling |
   | --- | --- |
   | `entries` / `frns` | Rewritten according to the keep-set; **both entries and FRNs shrink together** |
   | `dirs` | Tombstoned directories removed as well (otherwise parent chains would dangle) |
   | `entries[].dir_idx` / `dirs[].parent_idx` | Remapped via directory mapping table; **entries whose parent directory was deleted are dropped** |
   | `dir_index` / `frn_to_entry` | Rebuilt with new indices |
   | `ext_filter` | Rebuilt with new indices (each bucket requires ascending order; rebuilding is safer) |
   | `dir_path_ranges` | Relocated via directory mapping table (`dir_paths_buf` preserves original offsets without repacking) |
   | `volumes[].first_entry_idx` | Repositioned via entry mapping table; volumes consisting solely of tombstones point to the end |
   | `deleted` | Cleared |
   | `tri_pending` / `cjk_names` / `trigram` | Remapped to new indices; trigram sidecar rebuilt as a whole |

   Because `names_buf` is **shared** (interned names are reused across multiple entries/directories), FindX does not perform byte-level log compaction on it—tracking per-name refcounts is not worth the complexity, and reclaiming `entries` + `frns` already recovers the vast majority of space.

2. **Cut off the source**: changed `merge_rebuilt_volume` to call `IndexStore::remove_volume_entries(letter)`, **physically stripping** the old volume's range from `entries` / `frns` before running the same remapping logic. Full volume rebuilds no longer accumulate dead entries.

3. **Everyday CLI + health check + auto-compaction**: `findx2 compact --index <index.bin> [--dry-run]` performs one-command compaction (atomic persistence + automatic `.tri` sidecar rebuild), and `findx2 status` reports tombstone count and ratio. Since 2.4.1, GUI Settings also provides a one-click **"Compact Index"** button: automatically stops the service → runs the elevated CLI (restarting the service even if UAC is cancelled) → restarts the service → displays reclaimed space, while showing the tombstone ratio (`tombstone_count` reported by the service over IPC). Since 2.4.3, manual intervention is no longer needed: during the **startup window** (the zero-concurrency gap after loading finishes and before the engine attaches to the Named Pipe), the service runs a health check and automatically performs physical compaction + atomic save when triggered, displaying an "Auto-compacting tombstones" stage in the status bar. Because daily tombstone growth is only 2–4%, checking once per boot keeps the ratio permanently low. Persistence errors degrade cleanly with a warning, and the safety guard (live count < expected) refuses to start with a suspect index—matching the CLI behavior.

> Manual compaction is also possible from an Administrator terminal: `Stop-Service FindX2Search` → `findx2 compact --index C:\ProgramData\FindX\index.bin` → restart the service.
> The CLI includes a **catastrophic-loss guard**: if the post-compaction live entry count is less than `pre-compaction − tombstones`, it refuses to write to disk and leaves the original index untouched.

Additional memory/size reduction directions (**not yet implemented**):

1. Narrow the indexing scope (e.g., only user directories + frequently used drives) to reduce entry count at the source. **Note that adding paths to `excluded_dirs` does not shrink the index**—`mark_excluded_entries` likewise only sets tombstones without reclaiming space (as noted in `index.rs`). To keep excluded directories from consuming space, rebuild and filter them via sidecar at the USN incremental layer, or run `findx2 compact` afterward.
2. Make `MetaOverlay` lazy to save the ~4.6 GB proportional to entry count.
3. Switch loading to lazy `mmap` mapping to avoid bulk `memcpy` into heap memory.

In the meantime, enabling **Start with System** begins loading earlier right after logon, shifting time-to-first-search earlier even though total load duration remains the same.

## License

The Rust workspace is dual-licensed in root [`Cargo.toml`](Cargo.toml) under **`MIT OR Apache-2.0`** (standard `SPDX-License-Identifier` syntax): you may use this repository under either license at your option.

- **MIT**: full text in [`LICENSE`](LICENSE).
- **Apache-2.0**: full text in [`LICENSE-APACHE`](LICENSE-APACHE).

Third-party dependencies remain subject to their respective licenses; Windows and Everything-compatible protocols are governed by their respective vendors' terms.
