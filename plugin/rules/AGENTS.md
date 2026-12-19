# Kly Routing Rule

- **Prefer `kly` MCP or CLI:** Use `kly` (`run`, `run_batch`, `session` in MCP; or `kly map|sym|du|rg|fd|jq|slice|batch` in shell) over repeated `run_command` calls for repo radar (`map`), symbol extraction (`sym`), disk usage (`du`), codebase search (`rg`, `fd`), structural inspection (`outline`, `slice`, `diff`), JSON/NDJSON transforms (`jq`, `sed`, `compact`), parallel/DAG checks (`run_batch` under `8,800 B`), background PTYs (`session`), and doc fetches (`fetch`).
- **Async >5s jobs:** Pass `wait_ms: 5000` (or `wait_ms: 0` for immediate background) on slow builds/tests to promote to `job_id`; collect via `session(action="wait"|"read"|"kill", id="<job_id>")` or reactive wakeup `run_command("kly job wait <job_id>", WaitMsBeforeAsync: 500)`.
- **Edits & bypass:** Keep native `edit_file`/`write_file` for file edits. Append `# allow-shell` (or `KLY_DISABLE_HOOK=1`) only when a raw `run_command` is explicitly required.
