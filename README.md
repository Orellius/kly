# kly

Agent-first macOS (Apple Silicon) Rust CLI toolbox (`map`, `sym`, `du`, `rg`, `fd`, `jq`, `outline`, `slice`, `diff`, `fetch`, `batch`) and 3-tool MCP server (`run`, `run_batch`, `session`) with 150 ms orphan-pipe close, native Darwin PTYs, FSEvents-cached built-ins, and async `wait_ms` jobs (MCP Tasks `2025-11-25`).

Inspired by [QwinkleTee/fastsh](https://github.com/QwinkleTee/fastsh) for Windows, built from scratch for Darwin (`setpgid`, `killpg`, `openpty`, `FSEvents`, APFS) as a single 7.3 MB binary with zero Node/`npx` runtime.

---

## Install (1 Line)

**Homebrew (recommended):**

```sh
brew install orellius/tap/kly
```

**Installer script:**

```sh
curl -fsSL https://raw.githubusercontent.com/Orellius/kly/main/install.sh | sh
```

The installer downloads the latest SHA256-verified macOS tarball (or falls back to building from source with `cargo`), installs the binary to `~/Library/Application Support/kly/bin/kly`, symlinks `~/.local/bin/kly`, installs the optional Antigravity plugin bundle to `~/.gemini/config/plugins/kly/`, and runs `kly doctor`.

### Build From Source

```sh
git clone https://github.com/Orellius/kly.git
cd kly
./tools/all-gates.sh
```

### Connect to Your MCP Client

`kly mcp` speaks standard stdio JSON-RPC 2.0 and works with any MCP client.

**Claude Desktop / Cursor / Windsurf / VS Code (`mcpServers`):**

```json
{
  "mcpServers": {
    "kly": {
      "command": "/Users/<you>/.local/bin/kly",
      "args": ["mcp"]
    }
  }
}
```

**Zed (`settings.json`):**

```json
{
  "context_servers": {
    "kly": {
      "command": {
        "path": "/Users/<you>/.local/bin/kly",
        "args": ["mcp"]
      }
    }
  }
}
```

**Antigravity:** wired automatically by `install.sh` into `~/.gemini/config/plugins/kly/`.

**Standalone CLI Toolbox (no MCP required):**

```sh
kly map -d 2                               # 1-call repo radar (branch, langs, key files, tree)
kly sym src/lib.rs my_fn                   # extract exact symbol body with line numbers
kly du -d 1                                # fast parallel disk usage summary
kly rg --counts TODO                       # in-process ripgrep with token budget
kly fd -e rs                               # gitignore-aware file finder
kly jq -r '.[] | select(.ok) | .name' f.json
kly slice src/main.rs 10 40                # forgiving ranges: file:10-40, file 10 40, --lines 10-40
kly batch "map -d 1" "du -d 1" "git status -sb"
```

All CLI subcommands accept `--budget <bytes>` (default `16384`) or `--raw`, support piped `stdin` (`jq`, `sed`, `compact`), and support BusyBox-style `argv[0]` symlinks (`kmap`, `ksym`, `kdu`, `krg`, `kfd`, `kjq`, `kslice`, `koutline`, `kfetch`, `kbatch`).

### Uninstall

```sh
kly uninstall
```

---

## Measured Results (Apple M4 Max, 64 GB RAM)

### 1. Real Agent Session Telemetry (`kly stats`)

Recorded from real agent sessions on macOS right after install:

| Metric | Measured Result |
| :--- | ---: |
| Total MCP calls | `24` |
| Total commands executed | `128` (`5.3` commands per call) |
| LLM turns saved via `run_batch` | `104` |
| Average batch latency | `44 ms` |
| Warm cache 7-command batch (`36 KB -> 3 KB`) | `5 ms` |
| Heavy 7-command batch (`83.9 KB -> 7.9 KB`) | `72 ms` |
| Raw output trimmed (`smart_digest`) | `300.9 KB` (`74%`) |

### 2. Micro-Benchmarks (`kly doctor`)

| Check | Stock `/bin/zsh` | `kly` |
| :--- | ---: | ---: |
| Single inspection command | `4.40 ms` | `0.14 ms` (`31x` faster) |
| Orphaned background child holding `stdout` (`sleep 10 &`) | `10,000 ms` pipe-EOF stall | `157 ms` (150 ms orphan-pipe close) |
| MCP `tools/list` schema size | Variable | `3` tools, `3,314` bytes (~830 tokens), `0` `anyOf` / `oneOf` |

---

## Architecture

`kly` is organized as a 5-crate Rust workspace:

| Crate | Responsibility |
| :--- | :--- |
| `crates/kly-sys` | Darwin process-group isolation (`setpgid`), 150 ms orphan-pipe drain and detach, atomic `killpg` timeout cleanup, and native `openpty` interactive sessions |
| `crates/kly-core` | Fast POSIX pipeline runner, APFS-aware `--root` workspace fence (`/private` symlink canonicalization), 128 MB `FSEvents` LRU RAM cache keyed by `(st_dev, st_ino)`, built-ins, and parallel/DAG `run_batch` |
| `crates/kly-distill` | `smart_digest` structural mapper (`L1..LN`), UTF-8 and Markdown code-fence safe truncation, ANSI/OSC stripping, build log compaction, and two-step SSRF-safe `fetch` |
| `crates/kly-mcp` | Stdio JSON-RPC 2.0 MCP server (`run`, `run_batch`, `session`), `JobRegistry` for MCP Tasks `2025-11-25`, PTY `SessionManager`, per-PID Unix socket wakeup server, and privacy-safe `metrics.jsonl` |
| `crates/kly-cli` | Unified `kly` binary (`mcp`, `exec`, `job`, `doctor`, `stats`, `ui`, `hook`, `install`, `uninstall`) |

---

## MCP Interface (Strictly 3 Tools)

The server exposes exactly 3 tools with flat JSON schemas (`3,314` bytes total `tools/list` payload, verified by automated tests to contain zero `anyOf` or `oneOf` clauses):

| Tool | Purpose | Key Parameters |
| :--- | :--- | :--- |
| `run` | Single command or in-process built-in | `cmd`, `cwd?`, `timeout_ms?` (`30000`), `wait_ms?`, `compact?`, `max_output_bytes?` (`16384`) |
| `run_batch` | Parallel (`cmds`) or DAG (`jobs` with `after`, `after_any`, `$OUT_<id>`, `$FILE_<id>`) | `cwd?`, `cmds?`, `jobs?`, `timeout_ms?`, `wait_ms?`, `max_output_bytes?` (`8800`) |
| `session` | Stateful macOS PTY sessions (dev servers, watchers, REPLs) and promoted async jobs | `action` (`start\|read\|write\|wait\|kill\|list`), `id?`, `cmd?`, `cwd?`, `input?`, `wait_for?` (regex or `port:<N>`) |

### Dual-Mode Async & MCP Tasks (`2025-11-25`)

Fast commands return synchronously; slow builds or test suites can promote to background jobs without blocking the current turn:

- **Grace Window (`wait_ms`):** Pass `wait_ms: 5000` on `run` or `run_batch` to return inline if the command finishes within 5 seconds, or auto-promote to a tracked `job_id` if it runs longer. Pass `wait_ms: 0` to promote immediately.
- **MCP Tasks Protocol:** Negotiates MCP `2025-11-25` (plus `2025-06-18`, `2025-03-26`, `2024-11-05`) and implements `tasks/get`, `tasks/result`, `tasks/cancel`, and `tasks/list`.
- **Zero-Polling CLI Wakeup:** Each `kly mcp` server binds a local Unix domain socket at `~/Library/Caches/kly/sockets/mcp-<pid>.sock` (`0o700` dir, `0o600` socket). Run `kly job wait <id>` to block until the job exits instead of polling in a loop.

### In-Process Built-Ins (Zero Subprocess Spawn)

- **Search & Navigation:** `rg` (multi-pattern single walk via `aho-corasick`, `--counts`, `-l`, `-g`), `fd` (gitignore-aware), `diff` (unified Myers diff).
- **Code Structure & Slicing:** `outline` (structural symbol extractor for Rust, TypeScript/JavaScript, Swift, Python, Go, and Luau), `slice` (multi-file line range extraction like `slice src/lib.rs:10-40`).
- **Text & Build Logs:** `jq`, `sed`, `compact` (strips ANSI/OSC, progress spinners, and noisy Cargo/Bun/Xcode compile lines while keeping errors and summaries).
- **Two-Step Web Docs:** `fetch <url>` converts HTML to Markdown, caches locally for 1 hour (`ETag` / `304`), returns a line-numbered map under `8.8 KB`, and serves follow-up `--section`, `--lines A-B`, `--find`, or `--query` drills in `< 5 ms`.

---

## Scope, Security & Privacy

- **Platform Scope (macOS-first):** Built for macOS (`FSEvents`, APFS `/private` firmlinks, Darwin `openpty`). Linux support is straightforward (`notify` already supports `inotify`, and `setpgid`/`killpg`/`openpty` are POSIX); PRs are welcome.
- **Threat Model of `--root` (`KLY_ROOT`):** The APFS-aware `--root` fence canonicalizes symlinks and macOS `/tmp`, `/var`, `/etc` firmlinks step-by-step for **in-process built-ins only**. External shell commands execute with your normal user privileges; `kly` is a local command runner, not a VM or macOS Seatbelt sandbox.
- **SSRF Hardening:** Validates schemes (`http`/`https` only), resolves DNS before connecting, and blocks private, loopback, CGNAT, link-local, and cloud metadata (`169.254.169.254`) IPs across redirects (max 5 hops). Direct `fetch` to `localhost` is permitted for local dev server checks.
- **Zero Telemetry & Zero PII Logs:** No outbound requests except explicit `fetch` calls. Local metrics (`~/Library/Logs/kly/metrics.jsonl`) store only timestamps, command verbs, byte counts, and durations, never raw arguments or file contents. Disable with `KLY_NO_METRICS=1`.
- **Loopback-Only Dashboard (`kly ui`):** Binds strictly to `127.0.0.1` with `Host` header validation and a per-session `X-Kly-Token` CSRF header.
- **Active `PreToolUse` Guard (`kly hook`):** Blocks accidental fallback to shell wrappers for search/inspection verbs (`rg`, `grep`, `fd`, `find`, `jq`, `sed`, `awk`, `curl`). Bypass per command with `# allow-shell` or globally with `KLY_DISABLE_HOOK=1`. Fails open on errors.

---

## CLI Reference

```sh
kly doctor            # Run live schema, orphan-pipe, and speed checks
kly stats             # Print local turn savings and context reduction
kly ui                # Launch local 127.0.0.1 savings dashboard
kly exec "fd -e rs"   # Run a command directly through kly-core
kly mcp               # Start stdio MCP server
kly job list          # List active and recent async MCP jobs
kly job wait <id>     # Block over local Unix socket until job exits
kly job status <id>   # Print status and output of an async job
kly job cancel <id>   # Cancel a running job and kill its process group
kly install           # Install binary, CLI symlink, and Antigravity plugin
kly uninstall         # Remove binary, CLI symlink, and plugin
```

## License

[AGPL-3.0](LICENSE)
