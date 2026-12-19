use crate::root_fence::RootFence;
use crate::shell::{execute_command, write_spill, ExecOptions, ExecResult};
use anyhow::{bail, Result};
use futures::future::join_all;
use kly_distill::truncate_utf8_safe;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

pub const DEFAULT_BATCH_BUDGET_BYTES: usize = 8_800;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchJob {
    pub id: String,
    pub cmd: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub after: Vec<String>,
    #[serde(default)]
    pub after_any: Vec<String>,
    #[serde(default)]
    pub compact: bool,
}

#[derive(Debug, Clone)]
pub struct BatchRequest {
    pub cwd: PathBuf,
    pub cmds: Vec<String>,
    pub jobs: Vec<BatchJob>,
    pub max_output_bytes: usize,
    pub timeout_ms: u64,
    pub fence: RootFence,
}

#[derive(Debug, Clone)]
pub struct BatchItemResult {
    pub id: String,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub skipped: bool,
    pub output: String,
    pub raw_bytes: usize,
    pub used_builtin: bool,
    pub orphan_pipes_closed: bool,
    pub verb: String,
}

#[derive(Debug, Clone)]
pub struct BatchResponse {
    pub items: Vec<BatchItemResult>,
    pub formatted: String,
    pub total_duration_ms: u64,
    pub total_raw_bytes: usize,
    pub output_bytes: usize,
}

pub async fn execute_batch(req: BatchRequest) -> Result<BatchResponse> {
    let start = Instant::now();
    let budget = if req.max_output_bytes == 0 {
        DEFAULT_BATCH_BUDGET_BYTES
    } else {
        req.max_output_bytes
    };

    let items = if !req.jobs.is_empty() {
        run_dag_jobs(&req, budget).await?
    } else if !req.cmds.is_empty() {
        run_parallel_cmds(&req, budget).await?
    } else {
        bail!("run_batch requires either 'cmds' or 'jobs'");
    };

    let total_raw_bytes: usize = items.iter().map(|i| i.raw_bytes).sum();
    let total_duration_ms = start.elapsed().as_millis() as u64;

    let mut sections = Vec::new();
    for item in &items {
        let status = if item.skipped {
            "SKIPPED".to_string()
        } else {
            format!("exit={} ({}ms)", item.exit_code, item.duration_ms)
        };
        sections.push(format!("### [{}] {}\n{}", item.id, status, item.output));
    }

    let assembled = sections.join("\n\n");
    let formatted = if assembled.len() > budget {
        let spill = write_spill("batch", &assembled);
        let mut trimmed = truncate_utf8_safe(&assembled, budget.saturating_sub(140));
        if let Some(sp) = spill {
            trimmed.push_str(&format!("\n[batch full output: {}]", sp.display()));
        }
        truncate_utf8_safe(&trimmed, budget)
    } else {
        assembled
    };

    let output_bytes = formatted.len();
    Ok(BatchResponse {
        items,
        formatted,
        total_duration_ms,
        total_raw_bytes,
        output_bytes,
    })
}

async fn run_parallel_cmds(req: &BatchRequest, budget: usize) -> Result<Vec<BatchItemResult>> {
    let per_cmd_budget = (budget / req.cmds.len().max(1)).max(512);
    let futs = req.cmds.iter().enumerate().map(|(idx, cmd)| {
        let mut opts = ExecOptions::new(req.cwd.clone());
        opts.timeout_ms = req.timeout_ms;
        opts.max_output_bytes = per_cmd_budget;
        opts.fence = req.fence.clone();
        let id = format!("c{}", idx + 1);
        let cmd_owned = cmd.clone();
        async move {
            match execute_command(&cmd_owned, &opts).await {
                Ok(res) => exec_to_item(id, res),
                Err(err) => BatchItemResult {
                    id,
                    exit_code: 1,
                    duration_ms: 0,
                    skipped: false,
                    output: format!("error: {err}"),
                    raw_bytes: 0,
                    used_builtin: false,
                    orphan_pipes_closed: false,
                    verb: "error".into(),
                },
            }
        }
    });
    Ok(join_all(futs).await)
}

async fn run_dag_jobs(req: &BatchRequest, budget: usize) -> Result<Vec<BatchItemResult>> {
    let known_ids: HashSet<&str> = req.jobs.iter().map(|j| j.id.as_str()).collect();
    for job in &req.jobs {
        for dep in job.after.iter().chain(job.after_any.iter()) {
            if !known_ids.contains(dep.as_str()) {
                bail!("job '{}' depends on unknown job '{}'", job.id, dep);
            }
        }
    }

    // Pre-scan which job IDs are actually referenced as FILE_<id> so we avoid
    // unnecessary disk spill files for jobs whose outputs are never read by file.
    let file_referenced_ids: HashSet<String> = req
        .jobs
        .iter()
        .filter(|candidate| {
            let needle = format!("FILE_{}", candidate.id);
            req.jobs.iter().any(|other| other.cmd.contains(&needle))
        })
        .map(|j| j.id.clone())
        .collect();

    struct CompletedJob {
        item: BatchItemResult,
        truncated_out: String,
        spill_str: Option<String>,
    }

    let per_job_budget = (budget / req.jobs.len().max(1)).max(512);
    let mut completed: HashMap<String, CompletedJob> = HashMap::new();
    let mut pending: Vec<BatchJob> = req.jobs.clone();
    let order: Vec<String> = req.jobs.iter().map(|j| j.id.clone()).collect();

    while !pending.is_empty() {
        let mut ready = Vec::new();
        let mut still_pending = Vec::new();

        for job in pending {
            let deps_done = job
                .after
                .iter()
                .chain(job.after_any.iter())
                .all(|d| completed.contains_key(d));
            if deps_done {
                ready.push(job);
            } else {
                still_pending.push(job);
            }
        }

        if ready.is_empty() {
            bail!("cycle detected in run_batch job dependencies");
        }

        let futs = ready.into_iter().map(|job| {
            let deps_failed = job.after.iter().any(|d| {
                completed
                    .get(d)
                    .map(|c| c.item.skipped || c.item.exit_code != 0)
                    .unwrap_or(true)
            });

            let mut env = HashMap::new();
            let mut expanded_cmd = job.cmd.clone();
            let has_dollar = expanded_cmd.contains('$');
            for (dep_id, dep) in &completed {
                let out_var = format!("OUT_{dep_id}");
                if has_dollar {
                    let out_token = format!("${out_var}");
                    if expanded_cmd.contains(&out_token) {
                        expanded_cmd = expanded_cmd.replace(&out_token, &dep.truncated_out);
                    }
                }
                env.insert(out_var, dep.truncated_out.clone());
                if let Some(ref sp_s) = dep.spill_str {
                    let file_var = format!("FILE_{dep_id}");
                    if has_dollar {
                        let file_token = format!("${file_var}");
                        if expanded_cmd.contains(&file_token) {
                            expanded_cmd = expanded_cmd.replace(&file_token, sp_s);
                        }
                    }
                    env.insert(file_var, sp_s.clone());
                }
            }

            let job_cwd = job
                .cwd
                .as_ref()
                .map(|c| {
                    let p = PathBuf::from(c);
                    if p.is_absolute() {
                        p
                    } else {
                        req.cwd.join(p)
                    }
                })
                .unwrap_or_else(|| req.cwd.clone());

            let mut opts = ExecOptions::new(job_cwd);
            opts.timeout_ms = req.timeout_ms;
            opts.compact = job.compact;
            opts.max_output_bytes = per_job_budget;
            opts.env = env;
            opts.fence = req.fence.clone();
            let needs_spill = file_referenced_ids.contains(&job.id);

            async move {
                if deps_failed {
                    return (
                        job.id.clone(),
                        BatchItemResult {
                            id: job.id,
                            exit_code: 1,
                            duration_ms: 0,
                            skipped: true,
                            output: "[skipped: upstream dependency failed]".into(),
                            raw_bytes: 0,
                            used_builtin: false,
                            orphan_pipes_closed: false,
                            verb: "skipped".into(),
                        },
                        None,
                    );
                }
                match execute_command(&expanded_cmd, &opts).await {
                    Ok(res) => {
                        let sp = res.spill_path.clone().or_else(|| {
                            if needs_spill {
                                write_spill(&job.id, &res.output)
                            } else {
                                None
                            }
                        });
                        (job.id.clone(), exec_to_item(job.id, res), sp)
                    }
                    Err(err) => (
                        job.id.clone(),
                        BatchItemResult {
                            id: job.id,
                            exit_code: 1,
                            duration_ms: 0,
                            skipped: false,
                            output: format!("error: {err}"),
                            raw_bytes: 0,
                            used_builtin: false,
                            orphan_pipes_closed: false,
                            verb: "error".into(),
                        },
                        None,
                    ),
                }
            }
        });

        for (id, item, spill) in join_all(futs).await {
            let truncated_out = truncate_utf8_safe(&item.output, 2048);
            let spill_str = spill.map(|p| p.to_string_lossy().into_owned());
            completed.insert(
                id,
                CompletedJob {
                    item,
                    truncated_out,
                    spill_str,
                },
            );
        }

        pending = still_pending;
    }

    let mut ordered = Vec::with_capacity(order.len());
    for id in order {
        if let Some(c) = completed.remove(&id) {
            ordered.push(c.item);
        }
    }
    Ok(ordered)
}

fn exec_to_item(id: String, res: ExecResult) -> BatchItemResult {
    BatchItemResult {
        id,
        exit_code: res.exit_code,
        duration_ms: res.duration_ms,
        skipped: false,
        output: res.output,
        raw_bytes: res.raw_bytes,
        used_builtin: res.used_builtin,
        orphan_pipes_closed: res.orphan_pipes_closed,
        verb: res.verb,
    }
}
