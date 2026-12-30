# Nekogen

**Nekogen** is an open-source, cross-platform, zero-dependency CLI tool for generating high-quality chess NNUE training data in [`bulletformat`](https://github.com/jw1912/bullet) (32-byte `.data` records) using any combination of UCI chess engines — including **NekoChess**, **Stockfish**, **Patricia**, **Reckless**, and **LCZero**.

Built in Rust under the **MIT license**. Prebuilt binaries target **Windows (x86_64, ARM64)**, **Linux (x86_64, ARM64)**, and **macOS (ARM64)**.

---

## Features

- **Custom thread count:** `--threads N` (or `0` to auto-use logical CPUs minus 1).
- **Flexible run length:** `--duration infinite` (default), `45s`, `30m`, `2h`, `1h30m`, `--max-games`, or `--max-positions`.
  - `--max-games N` limits game starts across all workers. They finish games already in progress when the last slot is taken. Discarded openings and engine failures consume slots. Zero means unlimited. Other stop conditions can still interrupt a game.
  - `--max-positions N` caps the number of saved positions across all workers. If the last completed game exceeds the remaining allowance, Nekogen saves its first eligible positions up to the limit and keeps its full result and PGN. Zero means unlimited.
- **Stop gracefully anytime:**
  - Press **`Ctrl+C` once** to stop the engines and save completed games and their metadata. An unfinished game is discarded.
  - Type **`q` + Enter** (or `stop` / `quit`) in the terminal.
  - Type **`s` + Enter** anytime to print live stats.
  - Create a stop file (`--stop-file STOP`) for unattended scripts.
- **Custom engine combinations:** Self-play or multi-engine sparring with weighted matchups, automatic color-swap pairs, per-engine search limits (`nodes`, `depth`, `movetime_ms`, or `tc`), custom UCI options, and configurable label modes (`mover`, `white`, `black`, or `{ primary = "NekoChess" }`).
- **Multiple chess variants:** `standard`, `frc` (Chess960), `dfrc` (Double Chess960), and `book` (EPD/FEN/PGN opening books).
- **Clean training outputs:**
  - `output/<run_id>.data` — strictly aligned 32-byte `bulletformat::ChessBoard` records.
  - `output/<run_id>.meta.json` — run metadata, OS/arch, throughput, W/D/L, filter counts, per-matchup stats, and **SHA-256 checksum**.
  - `output/<run_id>.pgn` — optional game archive (`--pgn`).
  - `logs/nekogen_<run_id>.log` — timestamped training log.
- **Built-in dataset tools:** `inspect`, `merge [--shuffle]`, `init`, and `perft`.
- **Persistent UCI worker pool:** Engines stay loaded across games (zero respawn overhead), stderr pipes are drained to prevent deadlocks, crashed engines are recovered automatically, and zero orphan processes are left behind on exit.

---

## Quickstart

### 1. Zero-config self-play (1 command)

```bash
# Windows (PowerShell)
.\nekogen.exe run --engine .\nekochess.exe --eval-file .\nekochess.neko --threads 4 --duration 1h --variant dfrc --nodes 5000 --contributor alice

# Linux / macOS
./nekogen run --engine ./nekochess --eval-file ./nekochess.neko --threads 4 --duration 1h --variant dfrc --nodes 5000 --contributor alice
```

Press `Ctrl+C` or type `q` + Enter at any time to stop cleanly. Share the generated `.data` and `.meta.json` files from `output/` (and optionally `logs/`).

#### Merge, metadata and ZIP on quit

After a manual stop in a terminal, Nekogen saves the current run and its metadata. Concurrent runs with the same name get distinct filenames.

Use **↑ / ↓** to move, **Space** to check or uncheck a file, and **A** to toggle all eligible inputs. **Enter** accepts the displayed selection. **Esc** skips the current question. The file list starts empty, and the other menus default to **No** or **Skip**. You can still type a shortcut and press Enter.

1. **Merge this run with earlier datasets?** Nekogen looks in the configured data directory (default `output/`) and its `exports/` subdirectory. It checks each `.data` and `.meta.json` pair against the filename, record count, byte length and SHA-256 checksum. Large files take time to verify. The menu appears only when at least one eligible dataset exists. Totals include the current run. Enter with nothing checked skips merging. A merge writes `exports/<run_id>_merged.data`.
2. **Write merged JSON?** After a successful merge, choose Yes to write `<run_id>_merged.meta.json` beside the data.
3. **Compress now?** Choose **1** for one ZIP containing the data and JSON, **2** for a data-only ZIP, or **Skip compression**. If you declined merged JSON, choose Yes or No for a data-only ZIP. If you skipped merging, the original run already has JSON, so the three choices apply to that run.
4. **Select original datasets to delete** lists verified inputs from this merge. Each original data row includes its `.meta.json`. Each **ZIP** row includes an older archive and its adjacent `.zip.sha256.json`. All rows start unchecked. **Space** toggles a row, **A** toggles the original rows and **Esc** keeps everything. The estimate counts the selected files. Hard links, clones and sparse files can affect actual space freed.
5. After successful compression, **MERGED DATA** is the last row. If the ZIP also contains the merged `.meta.json`, **MERGED JSON** appears directly above it. Press **Space** on either or both to select the corresponding uncompressed files. **A** leaves both choices unchanged. The new ZIP and its `.zip.sha256.json` checksum always stay. A data-only ZIP leaves the merged JSON on disk. If there are no original rows, the menu says **Select files to delete**.
6. Review the full paths. When you select an older ZIP or either merged file, the question is **Delete selected files?** Otherwise it is **Delete original data and JSON pairs?** Only a fresh Yes permanently removes those files. No is the default. Both cleanup steps discard queued answers. If you declined merged JSON, deleting originals can remove the last copy of their metadata.

If you select either merged file, Nekogen checks the data, bundled JSON and new ZIP against the hashes from this merge before deleting anything. It removes selected merged files after the originals, with the data last. Selecting only merged files requires no extra full-size recovery copy. The next merge picker needs both plain data and matching JSON. Extract any missing files from the ZIP to reuse the merge.

A merged archive is named `exports/<run_id>_merged.zip`. A single-run archive is named `exports/<run_id>.zip`. Extract the ZIP before training or running `inspect`. Nekogen uses standard DEFLATE and switches to ZIP64 for large files. Your extractor must support ZIP64 for those files. Older `.data.gz` archives remain usable with a gzip extractor.

**ZIP checksums and cleanup**

Nekogen saves the checksum beside the ZIP. For example, `output/exports/run.zip` gets `output/exports/run.zip.sha256.json`. The record contains the SHA-256 of the finished ZIP, the source data checksum and, if bundled, the JSON checksum. The ZIP contains only the files you chose. Nekogen never reads or writes ZIP checksums in your user profile.

If the checksum file already exists or cannot be saved, Nekogen warns you and keeps the completed ZIP. It never overwrites a checksum file.

On a later merge, Nekogen looks for each direct input's ZIP beside the data or in its `exports/` folder. It streams the compressed bytes to verify the checksum before offering deletion and again after confirmation. **Cleanup never opens ZIP entries or extracts files.** Large archives can take time to hash. The ZIP created by the current merge is kept.

Nekogen skips moved, replaced or changed ZIPs, symlinks and archives without a matching checksum record. On macOS and Linux the record must belong to you and have owner-only permissions. Keep the folder under your control. Someone who can replace both files can forge a matching pair, so a checksum alone cannot establish who created the ZIP or whether it is safe to open.

**Avoiding duplicate data on quit**

- The picker skips identical files, datasets that include the current run and exports known to repeat a source. It ignores ZIPs, nested directories and incomplete pairs. Keep the plain data and choose **Write merged JSON** to reuse an export later.
- Selecting a dataset marks other files that share a source with `[–]`. For example, selecting an export containing A and B blocks both original files and any other export containing B. Uncheck it to choose a different combination. An export is always used as a whole.
- **A** keeps your choices and adds compatible files, largest first, using display order for ties. Press **A** again to clear when nothing more fits. Typing `y` and pressing Enter also adds compatible files. The merge writes the current run first, then selected files from the data directory and then `exports/`, sorted by name in each directory. Cleanup lists prior datasets only when they were direct inputs.
- This check compares dataset hashes. Identical positions in different datasets remain. Keep incompatible runs in separate output directories.

The merged JSON includes source filenames, sizes, hashes and contributors, the final SHA-256, position count, shuffle status and merge time. Names are trimmed, deduplicated in first-seen order and joined with ` & `. For example, ` Alice `, `Bob` and `Alice` become `Alice & Bob`. Names are case-sensitive. Game and win/draw/loss counts are summed only when every source has matching metadata with consistent totals. Otherwise the game counts are `null`. For each merged input, `source_hashes` lists its direct inputs and `source_history` records how earlier datasets were combined. These hashes survive cleanup of earlier files. For older JSON, Nekogen can follow direct hashes through intermediate pairs that still exist. Missing history cannot be reconstructed. Plain exports are checked against each direct source hash in the same scan. For shuffled exports, Nekogen verifies the whole file and relies on the source list in its JSON.

If you choose JSON, Nekogen streams the merged file once to verify its checksum before saving the metadata. It also rechecks data while copying into a ZIP. If the selected file or bundled JSON changes, the archive is abandoned. Existing JSON and ZIP exports are never overwritten.

Before merging, Nekogen checks free space for the full uncompressed result. If the check fails, the command exits with an error and keeps the saved run and earlier files. External shuffles also check space for temporary buckets, adding both requirements when the directories share a volume. This check reserves no space. Leave extra room for filesystem overhead, other writers and any optional ZIP.

Cleanup skips unmatched files, symlinks and any runs excluded from the merge. Logs and PGNs stay in place. After confirmation, Nekogen rechecks the sources and merged data before removing originals. When deleting originals, it takes a temporary copy-on-write snapshot of the merged result when supported, including on APFS. On other filesystems it checks for one additional merged file’s worth of space and streams a temporary recovery copy. If this fails, the originals stay in place. If another process changes the merged file during deletion, Nekogen reports the recovery file’s location.

**Ctrl+C during shutdown**

Press Ctrl+C a second time while generation is still stopping to force quit. This can leave a run incomplete. Once the run is saved and the optional export starts, the first Ctrl+C cancels the scan, question, merge or compression and removes unfinished output. A second Ctrl+C during cancellation forces exit and can leave temporary files. During deletion, cancellation stops between original pairs or individual merged files. Completed deletions are permanent. If cleanup is interrupted by a forced exit, check for hidden `.nekogen-cleanup-*` recovery directories beside the inputs, ZIPs and result. Typing `q` never counts as a Ctrl+C press.

On Linux and macOS, each engine runs in a separate process group. If you use a launcher, keep its engine in that group so Nekogen can stop both when the engine ignores the normal UCI shutdown commands.

Use `nekogen run --config nekogen.toml --no-prompt` to skip the questions and the scan. Empty runs, automatic limits, stop files and redirected input or output skip them automatically.

### 2. Multi-engine sparring via TOML config

Generate a starter config:

```bash
nekogen init --preset nekochess --output nekogen.toml
# or multi-engine sparring (NekoChess vs Patricia / Stockfish, primary-only labels):
nekogen init --preset multi --output sparring.toml
```

Edit engine paths and options in `sparring.toml`, then run:

```bash
nekogen run --config sparring.toml
```

You can also override config fields from the CLI:

```bash
nekogen run --config sparring.toml --threads 8 --duration 3h30m --contributor bob --pgn
```

See [examples/nekochess_selfplay.toml](examples/nekochess_selfplay.toml) and [examples/nekochess_sparring.toml](examples/nekochess_sparring.toml) for full annotated examples.

### 3. Inspect & merge contributor data

```bash
# Verify 32-byte alignment, SHA-256, W/D/L, score stats, and average piece count
nekogen inspect output/nekochess_selfplay_20261225_120000.data

# Concatenate inputs in the order provided
nekogen merge merged.data output/*.data

# Pick a subset in the terminal, optionally combined with --shuffle
nekogen merge merged.data --select output/*.data

# Shuffle all positions, with a 16 MiB record buffer budget by default
nekogen merge merged_shuffled.data output/*.data --shuffle
# Optionally choose another budget and a fast disk for temporary files
# nekogen merge merged_shuffled.data output/*.data --shuffle --mem-mb 64 --temp-dir /fast/tmp

# Verify built-in Standard + Chess960/DFRC move generator and bulletformat layout
nekogen perft
```

The overlap checks apply only to merge on quit. By default, `merge` includes every input you pass, including repeats. Add `--select` to choose files first. The picker preserves argument order. Esc or Enter with nothing checked leaves the destination untouched. Use a terminal for both input and output with `--select`. This flag cannot be combined with `--no-prompt`.

Before offering export and cleanup, an interactive merge checks each selected prior merge against its JSON as it reads the data. For plain inputs it verifies every direct source hash, even when the new output is shuffled. For previously shuffled inputs it checks the whole file and the structure of the recorded history. If a check fails, Nekogen names the problem file and stops before replacing the destination or deleting inputs. Restore the matching pair or leave that input unchecked. Raw inputs without JSON still work. Unattended merges copy the requested records without inheriting metadata.

In an interactive terminal, `nekogen merge` offers the same JSON, ZIP and cleanup choices after saving a regular output file. For `merged.data`, these produce `merged.meta.json` and `merged.zip` in the same directory. Only source metadata matching the actual bytes contributes to the summary. Repeated inputs count each time. The cleanup picker lists each eligible pair once and can include files from other directories. A ZIP created for a custom output name such as `sample.bin` can be removed when you merge that file again. Only nonempty `.data` inputs with matching JSON are eligible for deletion as data pairs. After successful compression, the cleanup picker offers **MERGED DATA** and, if bundled, **MERGED JSON** even when there are no eligible input pairs. These choices are available with or without `--select`. Use `--no-prompt` for an unattended merge. Redirected input or output, devices, pipes and symlink destinations skip the menu.

**Plain merge** and the merge on quit copy up to 32,768 positions (1 MiB) at a time. A `.data` file contains consecutive 32-byte positions without game boundaries. Keep merged files outside the input glob.

For regular files, `merge` writes a temporary result alongside the destination and replaces it only after success. It rejects output aliases of any input and checks for input size changes. Use completed files, especially when merging from a directory with active generators. Press Ctrl+C once to cancel and clean up, or again while cleanup is in progress to force exit. A cancelled standalone merge returns status 130. Bytes already sent to a pipe cannot be recalled.

New data, metadata and merged files follow your Unix umask. For example, a umask of `027` creates files with mode `0640`. For an existing output, Nekogen requires write permission, takes an exclusive lock and checks for changes before publication. On Unix it preserves the owner, group and ordinary permission bits or fails safely. Use a fresh output name for files with custom ACLs, extended attributes or special permission bits.

On Linux and macOS, replacing an existing destination requires a filesystem that supports atomic file exchange. If the filesystem lacks this feature, use a new output name. Keep other writers away from the destination while merging, especially on systems without atomic exchange.

**Full shuffle** uses Fisher–Yates in memory when the inputs fit. Otherwise Nekogen streams positions into randomly selected temporary files called buckets. It then shuffles each bucket and appends it to the result, splitting any oversized buckets again.

Think of sorting by random numbers between 0 and 1. Choosing a bucket assigns each position to an interval. Fisher–Yates randomizes the order inside that interval. Even the last position read can come out first, so the first pass must finish before shuffled output starts.

Allow roughly one extra dataset's worth of free disk space for temporary files, plus room for the result and any further splits. Smaller budgets can increase disk I/O. `--mem-mb` controls record buffers, with some additional memory for the program. To reproduce a shuffle, keep the same input order, nonzero `--seed` and `--mem-mb`. Use `--mem-mb 512` to match the earlier default.

---

## Label Modes for Multi-Engine Sparring

When sparring NekoChess against stronger or differently styled engines, use `label_mode = { primary = "NekoChess" }` so training labels stay calibrated to NekoChess's evaluation scale while learning from games against diverse opponents:

```toml
[[matchups]]
white = "NekoChess"
black = "Patricia"
weight = 0.25
swap_colors = true
label_mode = { primary = "NekoChess" }
```

Available modes: `"mover"`, `"white"`, `"black"`, `{ primary = "EngineName" }`.

---

## Building From Source

Build with the current stable Rust toolchain.

```bash
git clone https://github.com/nightlight-hk/Nekogen.git
cd Nekogen
cargo test --release
cargo build --release
```

On macOS or Linux, run `python3 tests/terminal.py target/release/nekogen` to test the quit menu, graceful and forced shutdown, and named pipes with a mock engine. Run `python3 tests/archives.py target/release/nekogen` for the interactive export and cleanup tests and `python3 tests/space.py target/release/nekogen` for the disk space checks.

Binary output: `target/release/nekogen` (`target\release\nekogen.exe` on Windows).

### Cross-platform targets
- `x86_64-pc-windows-msvc` (Windows x86_64)
- `aarch64-pc-windows-msvc` (Windows ARM64)
- `x86_64-unknown-linux-musl` (Linux x86_64 static binary)
- `aarch64-unknown-linux-musl` (Linux ARM64 static binary)
- `aarch64-apple-darwin` (macOS Apple Silicon)

---

## License

[MIT](LICENSE) © 2026 nightlight-hk
