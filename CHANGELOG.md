# Changelog

## 0.3.3 (2026-12-19)

### Security
- Updated `serde_json` and `serde` to resolve `RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`, and yanked `serde` `1.0.229`.

## 0.3.2 (2026-12-17)

### Changed
- Set `MACOSX_DEPLOYMENT_TARGET = "13.0"` in `.cargo/config.toml` for chained fixups and kernel page-in linking on macOS.

### Fixed
- Write fetched web cache JSON entries atomically (`O_EXCL` `0600` randomized temp file created outside cleanup retry loop, `sync_all`, rename, parent-dir sync) in `kly-distill::web`.

## 0.3.1 (2026-12-12)

### Fixed
- Keep single-quoted regex anchors (e.g. `fd '(foo|bar)$'`) on the in-process built-in fast path instead of falling back to `/bin/zsh`.
- Added `split`, `join`, `startswith`, `endswith`, and `add` to the in-process `jq` engine.
- Renamed plugin MCP server key from `kly` to `toolbox` (`kly_toolbox`).

## 0.3.0 (2026-12-12)

### Breaking / Renamed
- Renamed workspace, crates (`kly-sys`, `kly-distill`, `kly-core`, `kly-mcp`, `kly-cli`), binary (`kly`), and Antigravity plugin from `machsh` to `kly`.

### Added
- Standalone agentic CLI toolbox subcommands (`kly map`, `kly sym`, `kly du`, `kly rg`, `kly fd`, `kly jq`, `kly sed`, `kly outline`, `kly slice`, `kly diff`, `kly compact`, `kly fetch`, `kly batch`) with `--budget <bytes>` / `--raw` and pipe-aware stdin.
- BusyBox-style `argv[0]` multi-call dispatch for `k`-prefixed symlinks (`kmap`, `ksym`, `kdu`, `krg`, `kfd`, `kjq`, `kslice`, `koutline`, `kfetch`, `kbatch`).
- Three speed-first navigation built-ins in `kly-core`: `map` (one-call repo radar), `sym` (exact symbol-body extractor with outline fallback), and `du` (fast parallel disk usage).

### Fixed
- Added `~` / `~/...` expansion in `RootFence::resolve_path` across all built-ins.
- Added forgiving `slice` (`file 10 40`, `file 10-40`, `file 10:40`, `--lines 10-40`) and `fd` path-first parsing to eliminate agent retry turns.
- Upgraded `jq` built-in to support NDJSON streaming, `[...]` array construction, `{...}` object construction, `select(...)`, `map(...)`, `//`, comparisons, negative/slice indices, and standard functions.

## 0.2.0 (2026-12-11)

### Added
- Dual-mode async execution (`wait_ms` grace window on `run` and `run_batch`, plus `session` `action="wait"`).
- MCP Tasks `2025-11-25` protocol support (`tasks/get`, `tasks/result`, `tasks/cancel`, `tasks/list`) with protocol version negotiation (`2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`).
- Per-PID local Unix domain socket wakeup server (`~/Library/Caches/machsh/sockets/mcp-<pid>.sock`, `0o700` dir, `0o600` socket) and `machsh job wait|status|list|cancel` CLI subcommands.

### Changed
- Updated `README.md` with MCP client setup snippets for Claude Desktop, Cursor, Windsurf, VS Code, and Zed, dual-mode async documentation, and an explicit platform scope and `--root` threat model note.
- Upgraded GitHub Actions workflows to Node 24 with concurrency guards.

## 0.1.0 (2026-12-07)

### Added
- Native Darwin process runner (`machsh-sys`) with `setpgid` isolation, 150 ms orphan-pipe close, `killpg` timeout cleanup, and `openpty` interactive sessions.
- In-process built-ins (`rg`, `fd`, `outline` for Rust/TS/Swift/Python/Go/Luau, `slice`, `diff`, `jq`, `sed`, `compact`, `fetch`) backed by a 128 MB `FSEvents` RAM cache and APFS-aware `--root` fence.
- Output distiller (`smart_digest`) with UTF-8/Hebrew/Markdown-safe truncation and two-step SSRF-hardened web `fetch` with `ETag` `304` disk cache.
- Zero-`anyOf` 3-tool MCP stdio server (`run`, `run_batch` parallel + DAG, `session` with `wait_for` regex and `port:<N>`).
- Unified `machsh` CLI (`mcp`, `exec`, `doctor`, `stats`, `ui` on `127.0.0.1` with CSRF guard, active `PreToolUse` `hook`, `install`, `uninstall`) and Antigravity plugin bundle.
