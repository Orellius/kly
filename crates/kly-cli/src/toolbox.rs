use anyhow::{bail, Result};
use kly_core::builtins_code::{
    builtin_diff, builtin_fd, builtin_outline, builtin_rg, builtin_slice,
};
use kly_core::builtins_nav::{builtin_du, builtin_map, builtin_sym};
use kly_core::builtins_text::{builtin_compact, builtin_fetch, builtin_jq, builtin_sed};
use kly_core::{execute_batch, BatchRequest, RootFence, DEFAULT_BATCH_BUDGET_BYTES};
use kly_distill::smart_digest_clean;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;

pub const DEFAULT_CLI_BUDGET_BYTES: usize = 16_384;

pub struct ToolboxConfig {
    pub cwd: PathBuf,
    pub fence: RootFence,
    pub budget: usize, // 0 = unlimited raw output
}

impl ToolboxConfig {
    pub fn from_opts(cwd: Option<PathBuf>, root: Option<PathBuf>, budget: usize) -> Result<Self> {
        let dir = cwd.unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
        });
        let fence = match root {
            Some(r) => RootFence::from_root(&r)?,
            None => RootFence::from_env()?,
        };
        Ok(Self {
            cwd: dir,
            fence,
            budget,
        })
    }
}

/// Map BusyBox-style `argv[0]` aliases (`krg`, `kfd`, `kmap`, `ksym`, `kdu`, `kjq`, ...) to built-in names.
pub fn multicall_tool_name(argv0: &str) -> Option<&'static str> {
    let base = std::path::Path::new(argv0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(argv0);
    match base {
        "krg" => Some("rg"),
        "kfd" => Some("fd"),
        "kjq" => Some("jq"),
        "ksed" => Some("sed"),
        "koutline" => Some("outline"),
        "kslice" => Some("slice"),
        "kdiff" => Some("diff"),
        "kcompact" => Some("compact"),
        "kfetch" => Some("fetch"),
        "kmap" => Some("map"),
        "ksym" => Some("sym"),
        "kdu" => Some("du"),
        "kbatch" => Some("batch"),
        _ => None,
    }
}

fn read_piped_stdin() -> String {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return String::new();
    }
    let mut buf = String::new();
    let _ = stdin.read_to_string(&mut buf);
    buf
}

fn apply_budget(raw: String, tool: &str, budget: usize) -> String {
    if budget == 0 || raw.len() <= budget {
        return raw;
    }
    smart_digest_clean(&raw, budget, Some(tool), None).text
}

pub async fn run_tool(tool: &str, args: Vec<String>, cfg: ToolboxConfig) -> Result<String> {
    if tool == "batch" {
        if args.is_empty() {
            bail!("batch: usage: kly batch <cmd1> <cmd2> ...");
        }
        let budget = if cfg.budget == DEFAULT_CLI_BUDGET_BYTES {
            DEFAULT_BATCH_BUDGET_BYTES
        } else if cfg.budget == 0 {
            1024 * 1024
        } else {
            cfg.budget
        };
        let res = execute_batch(BatchRequest {
            cwd: cfg.cwd,
            cmds: args,
            jobs: Vec::new(),
            max_output_bytes: budget,
            timeout_ms: 30_000,
            fence: cfg.fence,
        })
        .await?;
        return Ok(res.formatted);
    }

    if tool == "fetch" {
        let raw = builtin_fetch(&args).await?;
        return Ok(apply_budget(raw, tool, cfg.budget));
    }

    let stdin = if matches!(tool, "jq" | "sed" | "compact") {
        read_piped_stdin()
    } else {
        String::new()
    };

    let raw = match tool {
        "rg" => builtin_rg(&args, &cfg.cwd, &cfg.fence)?,
        "fd" => builtin_fd(&args, &cfg.cwd, &cfg.fence)?,
        "outline" => builtin_outline(&args, &cfg.cwd, &cfg.fence)?,
        "slice" => builtin_slice(&args, &cfg.cwd, &cfg.fence)?,
        "diff" => builtin_diff(&args, &cfg.cwd, &cfg.fence)?,
        "jq" => builtin_jq(&args, &stdin, &cfg.cwd, &cfg.fence)?,
        "sed" => builtin_sed(&args, &stdin, &cfg.cwd, &cfg.fence)?,
        "compact" => builtin_compact(&args, &stdin, &cfg.cwd, &cfg.fence)?,
        "map" => builtin_map(&args, &cfg.cwd, &cfg.fence)?,
        "sym" => builtin_sym(&args, &cfg.cwd, &cfg.fence)?,
        "du" => builtin_du(&args, &cfg.cwd, &cfg.fence)?,
        other => bail!("kly: unknown toolbox command '{other}'"),
    };

    Ok(apply_budget(raw, tool, cfg.budget))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicall_recognizes_k_prefixed_aliases() {
        assert_eq!(multicall_tool_name("/Users/demo/.local/bin/kmap"), Some("map"));
        assert_eq!(multicall_tool_name("ksym"), Some("sym"));
        assert_eq!(multicall_tool_name("krg"), Some("rg"));
        assert_eq!(multicall_tool_name("kly"), None);
    }

    #[tokio::test]
    async fn standalone_toolbox_runs_map_sym_jq_and_batch() {
        let tmp = std::env::temp_dir().join(format!("kly-cli-tb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(tmp.join("a.rs"), "pub fn ping() -> u32 {\n    42\n}\n").unwrap();
        std::fs::write(tmp.join("d.json"), r#"[{"v":1},{"v":2}]"#).unwrap();

        let cfg = || ToolboxConfig {
            cwd: tmp.clone(),
            fence: RootFence::unconstrained(),
            budget: DEFAULT_CLI_BUDGET_BYTES,
        };

        let map_out = run_tool("map", vec![], cfg()).await.unwrap();
        assert!(map_out.contains("a.rs"));

        let sym_out = run_tool("sym", vec!["a.rs".into(), "ping".into()], cfg())
            .await
            .unwrap();
        assert!(sym_out.contains("L2:     42"));

        let jq_out = run_tool(
            "jq",
            vec!["-c".into(), "[.[] | .v]".into(), "d.json".into()],
            cfg(),
        )
        .await
        .unwrap();
        assert_eq!(jq_out.trim(), "[1,2]");

        let batch_out = run_tool(
            "batch",
            vec!["fd -t f".into(), "sym a.rs ping".into()],
            cfg(),
        )
        .await
        .unwrap();
        assert!(batch_out.contains("L2:     42") && batch_out.contains("a.rs"));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
