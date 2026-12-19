use anyhow::Result;
use kly_core::{execute_command, ExecOptions, WorkspaceCache};
use kly_mcp::{load_summary, metrics_path, tool_definitions_json};
use kly_sys::{run_external, RunRequest};
use std::path::PathBuf;
use std::time::Instant;

pub async fn run_doctor() -> Result<()> {
    println!("=== kly doctor (v{}) ===", env!("CARGO_PKG_VERSION"));
    println!("Arch:        {} / {}", std::env::consts::ARCH, std::env::consts::OS);

    // 1. MCP Schema invariant
    let tools = tool_definitions_json();
    let count = tools.as_array().map(|a| a.len()).unwrap_or(0);
    let raw_schema = serde_json::to_string(&tools)?;
    let zero_anyof = !raw_schema.contains("anyOf") && !raw_schema.contains("oneOf");
    println!(
        "MCP Schema:  {} tools, zero anyOf/oneOf = {} [{}]",
        count,
        zero_anyof,
        if count == 3 && zero_anyof { "OK" } else { "FAIL" }
    );

    // 2. Orphan-pipe close live check
    let orphan_req = RunRequest {
        program: "/bin/sh".into(),
        args: vec!["-c".into(), "echo ok; (sleep 10) &".into()],
        cwd: std::env::temp_dir(),
        env: Default::default(),
        stdin_data: None,
        timeout_ms: 5_000,
        orphan_drain_ms: 150,
    };
    let orphan_out = run_external(orphan_req).await?;
    println!(
        "Pipe Guard:  orphan_closed={} in {} ms [{}]",
        orphan_out.orphan_pipes_closed,
        orphan_out.duration_ms,
        if orphan_out.orphan_pipes_closed && orphan_out.duration_ms < 500 {
            "OK"
        } else {
            "WARN"
        }
    );

    // 3. Micro-benchmark: /bin/zsh vs in-process built-in
    let t_zsh = Instant::now();
    let _ = run_external(RunRequest::new(
        "/bin/zsh",
        vec!["-c".into(), "echo ok".into()],
        std::env::temp_dir(),
    ))
    .await?;
    let zsh_us = t_zsh.elapsed().as_micros();

    let t_bi = Instant::now();
    let opts = ExecOptions::new(std::env::temp_dir());
    let _ = execute_command("jq -r .ok", &opts).await;
    let bi_us = t_bi.elapsed().as_micros();
    println!(
        "Microbench:  /bin/zsh -c = {:.2} ms | in-process builtin = {:.2} ms",
        zsh_us as f64 / 1000.0,
        bi_us as f64 / 1000.0
    );

    // 4. Cache & Plugin status
    let (cached_files, cached_bytes) = WorkspaceCache::global().stats();
    println!(
        "RAM Cache:   {} files ({:.1} KB)",
        cached_files,
        cached_bytes as f64 / 1024.0
    );

    let home = std::env::var("HOME").unwrap_or_default();
    let plugin_manifest = PathBuf::from(&home).join(".gemini/config/plugins/kly/plugin.json");
    let bin_path = PathBuf::from(&home).join("Library/Application Support/kly/bin/kly");
    println!(
        "Installed:   bin={} | plugin={}",
        if bin_path.exists() { "YES" } else { "NO" },
        if plugin_manifest.exists() { "YES" } else { "NO" }
    );
    println!("Metrics:     {}", metrics_path().display());
    Ok(())
}

pub fn print_stats() {
    let s = load_summary();
    let avg_ms = s.total_duration_ms.checked_div(s.total_calls as u64).unwrap_or(0);
    let trim_pct = (s.bytes_trimmed * 100)
        .checked_div(s.raw_bytes_total)
        .unwrap_or(0);

    println!("=== kly stats ===");
    println!("Total MCP calls:        {}", s.total_calls);
    println!("Total commands run:     {}", s.total_commands);
    println!("LLM turns saved:        {}", s.turns_saved);
    println!("In-process built-ins:   {}", s.builtin_calls);
    println!("Pipe stalls prevented:  {}", s.orphan_stalls_prevented);
    println!(
        "Context trimmed:        {:.1} KB ({}% reduction)",
        s.bytes_trimmed as f64 / 1024.0,
        trim_pct
    );
    println!("Average call latency:   {} ms", avg_ms);
    if !s.top_verbs.is_empty() {
        println!("\nTop verbs:");
        for (verb, count) in &s.top_verbs {
            println!("  {:16} {}", verb, count);
        }
    }
}
