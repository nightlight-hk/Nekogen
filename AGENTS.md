# AGENTS.md — Nekogen

Guidelines and invariants for AI agents working in `nightlight-hk/Nekogen`.

## Repository Status
- **Default branch:** `main` (public, **MIT License**).
- **Latest release:** `v0.2.1` (GitHub Actions builds all 5 platforms + `SHA256SUMS.txt`).
- **Supported targets:** Windows (`x86_64`, `ARM64`), Linux (`x86_64`, `ARM64`), macOS (`ARM64`).
- **Companion repos:**
  - `NekoChess` (`../NekoChess`, branch `master`, MIT) — primary UCI engine.
  - `NekoTrain` (`../NekoTrain`, branch `main`, MIT) — consumes `.data` shards produced by Nekogen.

## Core Data & Runtime Invariants
- **Binary format:** Strictly aligned **32-byte `bulletformat::ChessBoard`** records in `output/<run_id>.data`, paired with `output/<run_id>.meta.json` (record count, byte length, SHA-256 checksum, contributor, source lineage).
- **Bounded memory / streaming I/O:**
  - Never buffer an entire generation run or merge input in RAM. Stream `.data` writes to disk continuously and use external bucketed disk shuffling for `merge --shuffle`.
  - Check available disk space before merging or creating recovery copies; never overwrite existing JSON or ZIP exports.
- **Process lifecycle & safety:**
  - Keep persistent UCI worker pools with drained `stderr` pipes (prevents pipe-buffer deadlocks).
  - Support graceful shutdown via `Ctrl+C`, `q` + Enter, and `--stop-file`, leaving **zero orphan engine processes** behind (separate process groups on Linux/macOS).
  - Verify hashes/lineage strictly during interactive cleanup and never follow symlinks or extract ZIP entries during cleanup.
- **Cross-platform portability:**
  - Preserve **Linux musl** compatibility (including FIFO `O_PATH` handling from PR #2) and Windows/macOS path & terminal handling.
  - Keep `nekogen` zero-dependency at runtime.

## Release & Distribution Rules
- **Verify CI first:** Confirm GitHub Actions builds pass cleanly on all 5 platform targets before tagging/publishing a release.
- **Write real changelogs:** Always add concise, human-readable release notes/descriptions matching the actual diff between tags (never leave blank release notes).
- **Friend distribution zips:** Do **not** rebuild the 5 bundled friend distribution zip packages unless the user explicitly asks.

## Build & Verification Commands
```powershell
cargo fmt --check
cargo clippy --all-targets
cargo test
```

## Git & Shell Conventions
- Make **atomic commits** and bump `Cargo.toml` / `Cargo.lock` cleanly for releases.
- Shell is **Windows PowerShell 5.1**: use `;` (never `&&`/`||`), check `$LASTEXITCODE`, and pipe `gh.cmd --json` to `ConvertFrom-Json` when inspecting PRs/CI.
- Never mix `gh.cmd` and `git` in the same shell command.
