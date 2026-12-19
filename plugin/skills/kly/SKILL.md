---
name: kly
description: Use the native macOS kly agentic CLI toolbox and 3-tool MCP server (run, run_batch, session) for one-call repo radar (map), exact symbol extraction (sym), disk usage (du), parallel command batching, DAG pipelines, in-process rg/fd/outline/slice/jq/fetch built-ins, 150ms orphan-pipe close, async background jobs, MCP Tasks (2025-11-25), and PTY dev servers.
---

# kly Usage Guide

`kly` runs from a single Rust binary as both a **standalone agentic CLI toolbox** (`kly map`, `kly sym`, `kly du`, `kly rg`, `kly fd`, `kly jq`, `kly outline`, `kly slice`, `kly diff`, `kly fetch`, `kly batch`) and a strict **3-tool MCP server** with zero `anyOf`/`oneOf` schema bloat:

| Tool | Purpose | Key Args |
| :--- | :--- | :--- |
| `run` | Single command or in-process built-in (`map`, `sym`, `du`, `rg`, `fd`, `outline`, `slice`, `diff`, `jq`, `sed`, `compact`, `fetch`) | `cmd`, `cwd?`, `timeout_ms?`, `wait_ms?`, `compact?`, `max_output_bytes?` |
| `run_batch` | Parallel (`cmds`) or DAG (`jobs`) batch within `8,800 B` inline | `cwd?`, `cmds?`, `jobs?`, `timeout_ms?`, `wait_ms?`, `max_output_bytes?` |
| `session` | Stateful macOS PTY sessions + promoted async `run`/`run_batch` jobs | `action` (`start\|read\|write\|wait\|kill\|list`), `id?`, `cmd?`, `cwd?`, `input?`, `wait_for?`, `timeout_ms?` |

## High-Value Patterns

1. **One-call repo radar (`map`):** Run `map` (or `kly map`) first to get git branch, language counts, key manifests, and a compact directory tree under `4 KB` in `< 10 ms`.
2. **Exact symbol read (`sym`):** Run `sym <file> <symbol>` to extract only the target function/struct/class body with line numbers instead of reading an entire file.
3. **One-call parallel inspection (`run_batch` / `kly batch`):** Pass `cmds: ["map -d 2", "rg --counts TODO", "git status -sb"]` with a top-level `cwd`.
4. **DAG pipeline (`jobs`):** Chain dependent steps with `after: ["step1"]` and reference `$OUT_step1` or `$FILE_step1`.
5. **Two-step web docs (`fetch`):** Call `fetch <url>` first for the line-numbered structural map (`< 8.8 KB`), then drill down in `< 5 ms` from cache with `fetch <url> --section "Auth"` or `fetch <url> --lines 120-180`.
6. **Non-blocking builds and tests (`wait_ms`):** Pass `wait_ms: 5000` (or `wait_ms: 0` for immediate background start) on slow `run` / `run_batch` calls (`cargo test`, `swift test`, `xcodebuild`, `bun test`). Commands that finish within `wait_ms` return directly; slower ones promote to a tracked `job_id` so you can keep working and later collect via `session(action: "wait"|"read"|"kill", id: "<job_id>")`.
7. **Reactive wakeup in Antigravity:** For multi-minute background jobs when no other local work remains, run `kly job wait <job_id>` via `run_command` with `WaitMsBeforeAsync: 500` and `NotificationTimeoutSeconds: 300` so Antigravity wakes up automatically the moment the job exits.
8. **Standalone CLI & multi-call:** Any terminal, script, or non-MCP agent can invoke `kly <tool>` (or `kmap`/`ksym`/`krg`/`kfd`/`kjq` symlinks) with `--budget <bytes>` or `--raw`.
