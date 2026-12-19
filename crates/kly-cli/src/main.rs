mod doctor;
mod hook;
mod toolbox;
mod ui;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use kly_core::{execute_command, ExecOptions, RootFence};
use kly_mcp::{
    cli_exit_code, client_cancel_job, client_job_status, client_list_jobs, client_wait_job,
    run_stdio_server, socket_dir, JobStatus,
};
use std::path::{Path, PathBuf};
use toolbox::{multicall_tool_name, run_tool, ToolboxConfig, DEFAULT_CLI_BUDGET_BYTES};

#[derive(Parser)]
#[command(
    name = "kly",
    version,
    about = "Agent-first macOS CLI toolbox (rg, fd, jq, map, sym, du, slice, outline, fetch, batch) and 3-tool MCP server"
)]
struct Cli {
    /// Working directory for toolbox commands
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// Optional workspace root fence directory
    #[arg(long, global = true)]
    root: Option<PathBuf>,

    /// Inline UTF-8 byte budget for toolbox commands (0 = unlimited raw output)
    #[arg(long, global = true, default_value_t = DEFAULT_CLI_BUDGET_BYTES)]
    budget: usize,

    /// Disable output budget truncation (shorthand for --budget 0)
    #[arg(long, global = true)]
    raw: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the stdio MCP server (3 tools: run, run_batch, session)
    Mcp {
        /// Optional workspace root fence directory
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// Execute a single command or pipeline through kly-core
    Exec {
        /// Command string to execute
        cmd: String,
        #[arg(long)]
        cwd: Option<PathBuf>,
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        compact: bool,
        #[arg(long, default_value_t = 16384)]
        max_bytes: usize,
    },
    /// One-shot repo/directory radar (branch, langs, key files, compact tree)
    Map {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Extract a named symbol's full body with line numbers
    Sym {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Fast parallel directory size summary
    Du {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// In-process ripgrep search
    Rg {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// In-process gitignore-aware file finder
    Fd {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Structural symbol outline for source files
    Outline {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Extract line ranges from files (forgiving: file:10-40, file 10 40, --lines 10-40)
    Slice {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Unified diff between two files
    Diff {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// In-process JSON/NDJSON query engine
    Jq {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// In-process sed (s/pat/rep/[g] and -n A,Bp)
    Sed {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Strip build noise and collapse repeated lines
    Compact {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// SSRF-safe web doc distiller into a line-numbered map
    Fetch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run multiple commands in parallel under a shared token budget
    Batch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmds: Vec<String>,
    },
    /// Inspect, wait on, or cancel async background jobs owned by live kly MCP servers
    Job {
        #[command(subcommand)]
        action: JobAction,
    },
    /// Run diagnostics and micro-benchmarks on this Mac
    Doctor,
    /// Print local savings and usage summary
    Stats,
    /// Launch local-only 127.0.0.1 savings dashboard
    Ui {
        #[arg(long, default_value_t = 7742)]
        port: u16,
        #[arg(long)]
        no_open: bool,
    },
    /// Antigravity PreToolUse hook entrypoint (reads JSON on stdin)
    Hook,
    /// Install kly binary and Antigravity plugin bundle
    Install {
        /// Source directory containing plugin/ bundle (defaults to repo root)
        #[arg(long)]
        plugin_src: Option<PathBuf>,
    },
    /// Remove installed kly binary, symlink, and plugin bundle
    Uninstall,
}

#[derive(Subcommand)]
enum JobAction {
    /// Block until an async MCP job completes (reactive wakeup over local Unix socket)
    Wait {
        /// Job identifier (e.g. j1-12345)
        id: String,
        /// Maximum time to wait in milliseconds (default 300000, max 600000)
        #[arg(long, default_value_t = 300_000)]
        timeout_ms: u64,
    },
    /// Print current status (and output if terminal) of an async MCP job
    Status {
        /// Job identifier
        id: String,
    },
    /// List active and recent async jobs across live kly MCP servers
    List,
    /// Cancel a running async MCP job and terminate its process group
    Cancel {
        /// Job identifier
        id: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    // BusyBox-style multi-call dispatch when invoked via a k-prefixed symlink (e.g. `krg`, `kmap`, `ksym`)
    let raw_args: Vec<String> = std::env::args().collect();
    if let Some(argv0) = raw_args.first() {
        if let Some(tool) = multicall_tool_name(argv0) {
            let cfg = ToolboxConfig::from_opts(None, None, DEFAULT_CLI_BUDGET_BYTES)?;
            let out = run_tool(tool, raw_args[1..].to_vec(), cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
            return Ok(());
        }
    }

    let cli = Cli::parse();
    let effective_budget = if cli.raw { 0 } else { cli.budget };
    match cli.command {
        Commands::Mcp { root } => {
            let fence = match root.or(cli.root) {
                Some(r) => RootFence::from_root(&r)?,
                None => RootFence::from_env()?,
            };
            run_stdio_server(fence).await?;
        }
        Commands::Exec {
            cmd,
            cwd,
            root,
            compact,
            max_bytes,
        } => {
            let dir = cwd
                .or(cli.cwd)
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
            let mut opts = ExecOptions::new(dir);
            if let Some(r) = root.or(cli.root) {
                opts.fence = RootFence::from_root(&r)?;
            }
            opts.compact = compact;
            opts.max_output_bytes = if cli.raw { usize::MAX } else { max_bytes };
            let res = execute_command(&cmd, &opts).await?;
            println!("{}", res.output);
            std::process::exit(res.exit_code);
        }
        Commands::Map { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("map", args, cfg).await?);
        }
        Commands::Sym { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("sym", args, cfg).await?);
        }
        Commands::Du { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("du", args, cfg).await?);
        }
        Commands::Rg { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("rg", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Fd { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("fd", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Outline { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("outline", args, cfg).await?);
        }
        Commands::Slice { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("slice", args, cfg).await?);
        }
        Commands::Diff { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("diff", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Jq { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("jq", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Sed { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("sed", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Compact { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            let out = run_tool("compact", args, cfg).await?;
            if !out.is_empty() {
                println!("{out}");
            }
        }
        Commands::Fetch { args } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("fetch", args, cfg).await?);
        }
        Commands::Batch { cmds } => {
            let cfg = ToolboxConfig::from_opts(cli.cwd, cli.root, effective_budget)?;
            println!("{}", run_tool("batch", cmds, cfg).await?);
        }
        Commands::Job { action } => {
            run_job_action(action).await?;
        }
        Commands::Doctor => {
            doctor::run_doctor().await?;
        }
        Commands::Stats => {
            doctor::print_stats();
        }
        Commands::Ui { port, no_open } => {
            ui::run_ui_server(port, !no_open).await?;
        }
        Commands::Hook => {
            hook::run_hook();
        }
        Commands::Install { plugin_src } => {
            install_kly(plugin_src)?;
        }
        Commands::Uninstall => {
            uninstall_kly()?;
        }
    }
    Ok(())
}

async fn run_job_action(action: JobAction) -> Result<()> {
    let dir = socket_dir();
    match action {
        JobAction::Wait { id, timeout_ms } => {
            let (snap, waited_ms) = client_wait_job(&dir, &id, timeout_ms).await?;
            match snap.status {
                JobStatus::Working => {
                    println!(
                        "[status=running | job_id={} | waited={}ms | elapsed={}ms]\nNo news. The wait ended after {} seconds.",
                        snap.id,
                        waited_ms,
                        snap.elapsed_ms,
                        waited_ms / 1000
                    );
                }
                JobStatus::Completed => {
                    println!(
                        "[status=completed | job_id={} | waited={}ms | duration={}ms]\n{}",
                        snap.id,
                        waited_ms,
                        snap.elapsed_ms,
                        snap.output.as_deref().unwrap_or("")
                    );
                }
                JobStatus::Failed | JobStatus::Cancelled => {
                    println!(
                        "[status=failed | job_id={} | waited={}ms | duration={}ms]\n{}",
                        snap.id,
                        waited_ms,
                        snap.elapsed_ms,
                        snap.output.as_deref().unwrap_or(&snap.status_message)
                    );
                }
            }
            std::process::exit(cli_exit_code(snap.status));
        }
        JobAction::Status { id } => {
            let snap = client_job_status(&dir, &id).await?;
            println!(
                "[status={} | job_id={} | kind={} | elapsed={}ms]",
                snap.status.as_tool_str(),
                snap.id,
                snap.kind.as_str(),
                snap.elapsed_ms
            );
            if let Some(out) = snap.output {
                println!("{out}");
            } else {
                println!("{}", snap.status_message);
            }
        }
        JobAction::List => {
            let jobs = client_list_jobs(&dir).await?;
            if jobs.is_empty() {
                println!("[no active or recent background jobs]");
            } else {
                for j in jobs {
                    println!(
                        "{}: status={} kind={} elapsed={}ms cmd={}",
                        j.id,
                        j.status.as_tool_str(),
                        j.kind.as_str(),
                        j.elapsed_ms,
                        j.summary
                    );
                }
            }
        }
        JobAction::Cancel { id } => {
            let snap = client_cancel_job(&dir, &id).await?;
            println!(
                "[status=failed | job_id={}]\n{}",
                snap.id, snap.status_message
            );
        }
    }
    Ok(())
}

fn install_kly(plugin_src: Option<PathBuf>) -> Result<()> {
    let home = std::env::var("HOME").context("HOME env var missing")?;
    let bin_dir = PathBuf::from(&home).join("Library/Application Support/kly/bin");
    let local_bin = PathBuf::from(&home).join(".local/bin");
    std::fs::create_dir_all(&bin_dir)?;
    std::fs::create_dir_all(&local_bin)?;

    let current_exe = std::env::current_exe().context("failed to locate current binary")?;
    let target_bin = bin_dir.join("kly");
    let tmp_bin = bin_dir.join("kly.tmp");
    std::fs::copy(&current_exe, &tmp_bin)
        .with_context(|| format!("failed copying binary to {}", tmp_bin.display()))?;
    std::fs::rename(&tmp_bin, &target_bin)?;

    let symlink_path = local_bin.join("kly");
    if symlink_path.exists() || symlink_path.is_symlink() {
        let _ = std::fs::remove_file(&symlink_path);
    }
    std::os::unix::fs::symlink(&target_bin, &symlink_path)?;

    println!("Installed binary:  {}", target_bin.display());
    println!("Linked CLI:        {}", symlink_path.display());

    let src = plugin_src.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("plugin")
    });
    if src.exists() {
        let dest = PathBuf::from(&home).join(".gemini/config/plugins/kly");
        copy_dir_recursive(&src, &dest, &target_bin)?;
        println!("Installed plugin:  {}", dest.display());
    } else {
        println!(
            "Plugin source not found at {} (skipped plugin copy)",
            src.display()
        );
    }
    Ok(())
}

fn uninstall_kly() -> Result<()> {
    let home = std::env::var("HOME").context("HOME env var missing")?;
    let bin_path = PathBuf::from(&home).join("Library/Application Support/kly/bin/kly");
    let symlink_path = PathBuf::from(&home).join(".local/bin/kly");
    let plugin_dir = PathBuf::from(&home).join(".gemini/config/plugins/kly");

    for p in [&bin_path, &symlink_path] {
        if p.exists() || p.is_symlink() {
            let _ = std::fs::remove_file(p);
            println!("Removed: {}", p.display());
        }
    }
    if plugin_dir.exists() {
        let _ = std::fs::remove_dir_all(&plugin_dir);
        println!("Removed: {}", plugin_dir.display());
    }
    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path, target_bin: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    let bin_str = target_bin.to_string_lossy();
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target, target_bin)?;
        } else if entry
            .path()
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e == "json")
            .unwrap_or(false)
        {
            let content = std::fs::read_to_string(entry.path())?;
            let rendered = content.replace("__KLY_BIN__", &bin_str);
            std::fs::write(target, rendered)?;
        } else {
            std::fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}
