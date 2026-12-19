# kly

Native macOS (Apple Silicon) command runner, in-process code search/outline/slice built-ins, FSEvents RAM cache, SSRF-safe web distiller, and 3-tool MCP server in Rust.

## Workspace Layout

- `crates/kly-sys`: Darwin `setpgid` process isolation, 150 ms orphan-pipe close, `killpg` timeout cleanup, and `openpty` sessions.
- `crates/kly-distill`: ANSI/OSC stripping, UTF-8/Markdown-safe truncation, `smart_digest`, and two-step SSRF-safe `fetch`.
- `crates/kly-core`: POSIX pipeline runner, APFS-aware `--root` fence, 128 MB `FSEvents` LRU cache, built-ins (`rg`, `fd`, `outline`, `slice`, `diff`, `jq`, `sed`, `compact`, `fetch`), and parallel/DAG `run_batch`.
- `crates/kly-mcp`: JSON-RPC 2.0 stdio MCP server exposing strictly 3 zero-`anyOf` tools (`run`, `run_batch`, `session`), PTY `SessionManager`, and privacy-safe `metrics.jsonl`.
- `crates/kly-cli`: Unified `kly` binary (`mcp`, `exec`, `doctor`, `stats`, `ui`, `hook`, `install`, `uninstall`).
- `plugin/`: Antigravity plugin bundle (`plugin.json`, `mcp_config.json`, `hooks.json`, `rules/AGENTS.md`, `skills/kly/SKILL.md`, `assets/logo.svg`).

## Verification

```bash
./tools/all-gates.sh
```
