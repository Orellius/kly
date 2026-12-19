//! Async background job registry shared by `run`/`run_batch` auto-promote, `session`, MCP Tasks (`2025-11-25`), and the local wakeup socket.

use anyhow::{bail, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// Upper bound for a single `wait` hold (matches Anthropic's 600s `max_wait_seconds` guidance).
pub const MAX_WAIT_MS: u64 = 600_000;
/// Default retention TTL for finished tasks (30 minutes).
pub const DEFAULT_TASK_TTL_MS: u64 = 30 * 60 * 1_000;
/// Suggested client poll interval for MCP Tasks (`2025-11-25`).
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_500;
/// Maximum number of retained job entries before oldest terminal entries are pruned.
const MAX_RETAINED_JOBS: usize = 256;

/// Lifecycle state of an async job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobStatus {
    Working,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    /// Status string used by MCP Tasks (`2025-11-25`).
    pub fn as_mcp_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Status string used in inline tool results (`running` | `completed` | `failed` | `cancelled`).
    pub fn as_tool_str(self) -> &'static str {
        match self {
            Self::Working => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Working)
    }
}

/// Kind of background tool execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    Run,
    RunBatch,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::RunBatch => "run_batch",
        }
    }
}

/// How a tool execution should be scheduled relative to the current turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// Wait up to `grace_ms`; if still running, promote to background job.
    /// `grace_ms == 0` promotes immediately without waiting.
    GraceWindow { grace_ms: u64 },
    /// Explicitly requested as an MCP `2025-11-25` task via `params.task`.
    McpTask { ttl_ms: u64 },
}

/// Result of launching a tool through [`JobRegistry::launch`].
#[derive(Debug)]
pub enum LaunchOutcome {
    /// Finished within the grace window; return directly with zero extra turns.
    Immediate(Result<String>),
    /// Promoted to a tracked background job.
    Promoted(JobSnapshot),
}

/// Point-in-time snapshot of a tracked job (safe to serialize over MCP or Unix socket).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: String,
    pub kind: JobKind,
    pub summary: String,
    pub status: JobStatus,
    pub status_message: String,
    pub elapsed_ms: u64,
    pub created_at: String,
    pub last_updated_at: String,
    pub ttl_ms: u64,
    pub is_error: bool,
    pub output: Option<String>,
}

impl JobSnapshot {
    /// Serialize into the MCP `2025-11-25` `Task` object shape.
    pub fn to_mcp_task_json(&self) -> Value {
        json!({
            "taskId": self.id,
            "status": self.status.as_mcp_str(),
            "statusMessage": self.status_message,
            "createdAt": self.created_at,
            "lastUpdatedAt": self.last_updated_at,
            "ttl": self.ttl_ms,
            "pollInterval": DEFAULT_POLL_INTERVAL_MS,
        })
    }

    /// Clean, untrusted-output-free first running result for inline MCP responses.
    pub fn format_running_handle(&self) -> String {
        format!(
            "[status=running | job_id={} | kind={} | elapsed={}ms]\nBackground job {} is still running. Keep working on other tasks, or collect it via session(action=\"wait\"|\"read\"|\"kill\", id=\"{}\") or reactive wakeup: kly job wait {}",
            self.id,
            self.kind.as_str(),
            self.elapsed_ms,
            self.id,
            self.id,
            self.id,
        )
    }
}

/// Result returned by [`JobRegistry::wait`].
#[derive(Debug, Clone)]
pub struct JobWaitOutcome {
    pub snapshot: JobSnapshot,
    pub waited_ms: u64,
}

/// Callback invoked when an MCP task reaches a terminal state (for `notifications/tasks/status`).
pub type StatusNotifier = Arc<dyn Fn(&JobSnapshot) + Send + Sync>;

enum JobState {
    Working {
        handle: Option<JoinHandle<()>>,
        last_updated_at: String,
    },
    Completed {
        text: String,
        duration_ms: u64,
        delivered: bool,
        finished_at: Instant,
        last_updated_at: String,
    },
    Failed {
        message: String,
        duration_ms: u64,
        delivered: bool,
        finished_at: Instant,
        last_updated_at: String,
    },
    Cancelled {
        message: String,
        duration_ms: u64,
        delivered: bool,
        finished_at: Instant,
        last_updated_at: String,
    },
}

struct JobEntry {
    id: String,
    kind: JobKind,
    summary: String,
    created_instant: Instant,
    created_at: String,
    ttl_ms: u64,
    emit_mcp_status: bool,
    state: Mutex<JobState>,
    done: Notify,
}

impl JobEntry {
    fn snapshot(&self, include_output: bool) -> JobSnapshot {
        let guard = self.state.lock();
        let elapsed_ms = self.created_instant.elapsed().as_millis() as u64;
        match &*guard {
            JobState::Working {
                last_updated_at, ..
            } => JobSnapshot {
                id: self.id.clone(),
                kind: self.kind,
                summary: self.summary.clone(),
                status: JobStatus::Working,
                status_message: format!("Job {} is still running.", self.id),
                elapsed_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: false,
                output: None,
            },
            JobState::Completed {
                text,
                duration_ms,
                last_updated_at,
                ..
            } => JobSnapshot {
                id: self.id.clone(),
                kind: self.kind,
                summary: self.summary.clone(),
                status: JobStatus::Completed,
                status_message: format!("Job {} completed in {}ms.", self.id, duration_ms),
                elapsed_ms: *duration_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: false,
                output: include_output.then(|| text.clone()),
            },
            JobState::Failed {
                message,
                duration_ms,
                last_updated_at,
                ..
            } => JobSnapshot {
                id: self.id.clone(),
                kind: self.kind,
                summary: self.summary.clone(),
                status: JobStatus::Failed,
                status_message: format!("Job {} failed after {}ms.", self.id, duration_ms),
                elapsed_ms: *duration_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: true,
                output: include_output.then(|| message.clone()),
            },
            JobState::Cancelled {
                message,
                duration_ms,
                last_updated_at,
                ..
            } => JobSnapshot {
                id: self.id.clone(),
                kind: self.kind,
                summary: self.summary.clone(),
                status: JobStatus::Cancelled,
                status_message: message.clone(),
                elapsed_ms: *duration_ms,
                created_at: self.created_at.clone(),
                last_updated_at: last_updated_at.clone(),
                ttl_ms: self.ttl_ms,
                is_error: true,
                output: include_output.then(|| message.clone()),
            },
        }
    }

    fn take_outcome_if_terminal(&self) -> Option<Result<String>> {
        let guard = self.state.lock();
        match &*guard {
            JobState::Working { .. } => None,
            JobState::Completed { text, .. } => Some(Ok(text.clone())),
            JobState::Failed { message, .. } | JobState::Cancelled { message, .. } => {
                Some(Err(anyhow::anyhow!("{message}")))
            }
        }
    }

    fn is_terminal(&self) -> bool {
        !matches!(*self.state.lock(), JobState::Working { .. })
    }

    fn is_expired(&self, now: Instant) -> bool {
        let guard = self.state.lock();
        match &*guard {
            JobState::Working { .. } => false,
            JobState::Completed { finished_at, .. }
            | JobState::Failed { finished_at, .. }
            | JobState::Cancelled { finished_at, .. } => {
                now.saturating_duration_since(*finished_at) >= Duration::from_millis(self.ttl_ms)
            }
        }
    }
}

/// Thread-safe registry managing promoted async tool calls and MCP `2025-11-25` tasks.
pub struct JobRegistry {
    jobs: Mutex<HashMap<String, Arc<JobEntry>>>,
    next_seq: AtomicUsize,
    pid: u32,
    notifier: Mutex<Option<StatusNotifier>>,
}

impl JobRegistry {
    pub fn new() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            next_seq: AtomicUsize::new(1),
            pid: std::process::id(),
            notifier: Mutex::new(None),
        }
    }

    /// Attach a callback fired whenever an MCP task reaches a terminal state.
    pub fn set_status_notifier(&self, notifier: StatusNotifier) {
        *self.notifier.lock() = Some(notifier);
    }

    /// Detach the status callback so channel senders are dropped cleanly on server shutdown.
    pub fn clear_status_notifier(&self) {
        *self.notifier.lock() = None;
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn allocate_id(&self) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        format!("j{seq}-{}", self.pid)
    }

    fn prune_locked(&self, map: &mut HashMap<String, Arc<JobEntry>>) {
        let now = Instant::now();
        map.retain(|_, entry| !entry.is_expired(now));
        if map.len() <= MAX_RETAINED_JOBS {
            return;
        }
        // Evict oldest terminal entries first so active jobs are never dropped.
        let mut terminal: Vec<(String, Instant)> = map
            .iter()
            .filter_map(|(k, v)| {
                let guard = v.state.lock();
                match &*guard {
                    JobState::Working { .. } => None,
                    JobState::Completed { finished_at, .. }
                    | JobState::Failed { finished_at, .. }
                    | JobState::Cancelled { finished_at, .. } => Some((k.clone(), *finished_at)),
                }
            })
            .collect();
        terminal.sort_by_key(|(_, ts)| *ts);
        let overflow = map.len().saturating_sub(MAX_RETAINED_JOBS);
        for (id, _) in terminal.into_iter().take(overflow) {
            map.remove(&id);
        }
    }

    /// Launch a tool execution with either a grace window (`wait_ms`) or immediate MCP task mode.
    pub async fn launch<F>(
        self: &Arc<Self>,
        kind: JobKind,
        summary: String,
        mode: LaunchMode,
        fut: F,
    ) -> LaunchOutcome
    where
        F: Future<Output = Result<String>> + Send + 'static,
    {
        let id = self.allocate_id();
        let now_iso = now_iso8601_utc();
        let (ttl_ms, emit_mcp_status, grace_ms) = match mode {
            LaunchMode::GraceWindow { grace_ms } => (DEFAULT_TASK_TTL_MS, false, grace_ms),
            LaunchMode::McpTask { ttl_ms } => (ttl_ms.max(1_000), true, 0),
        };

        let entry = Arc::new(JobEntry {
            id: id.clone(),
            kind,
            summary: compact_summary(&summary),
            created_instant: Instant::now(),
            created_at: now_iso.clone(),
            ttl_ms,
            emit_mcp_status,
            state: Mutex::new(JobState::Working {
                handle: None,
                last_updated_at: now_iso,
            }),
            done: Notify::new(),
        });

        let entry_bg = Arc::clone(&entry);
        let registry_bg = Arc::clone(self);
        let handle = tokio::spawn(async move {
            let result = fut.await;
            let duration_ms = entry_bg.created_instant.elapsed().as_millis() as u64;
            let finished_at = Instant::now();
            let updated_iso = now_iso8601_utc();

            let transitioned = {
                let mut guard = entry_bg.state.lock();
                if matches!(*guard, JobState::Working { .. }) {
                    *guard = match result {
                        Ok(text) => JobState::Completed {
                            text,
                            duration_ms,
                            delivered: false,
                            finished_at,
                            last_updated_at: updated_iso,
                        },
                        Err(err) => JobState::Failed {
                            message: err.to_string(),
                            duration_ms,
                            delivered: false,
                            finished_at,
                            last_updated_at: updated_iso,
                        },
                    };
                    true
                } else {
                    false
                }
            };

            if transitioned {
                entry_bg.done.notify_waiters();
                if entry_bg.emit_mcp_status {
                    let cb = registry_bg.notifier.lock().clone();
                    if let Some(notify_fn) = cb {
                        let snap = entry_bg.snapshot(false);
                        notify_fn(&snap);
                    }
                }
            }
        });

        {
            let mut guard = entry.state.lock();
            if let JobState::Working { handle: slot, .. } = &mut *guard {
                *slot = Some(handle);
            }
        }

        // Fast path: wait up to `grace_ms` before registering/promoting.
        if grace_ms > 0 {
            let notified = entry.done.notified();
            if entry.is_terminal() {
                if let Some(res) = entry.take_outcome_if_terminal() {
                    return LaunchOutcome::Immediate(res);
                }
            }
            if tokio::time::timeout(Duration::from_millis(grace_ms), notified)
                .await
                .is_ok()
            {
                if let Some(res) = entry.take_outcome_if_terminal() {
                    return LaunchOutcome::Immediate(res);
                }
            }
        }

        {
            let mut map = self.jobs.lock();
            self.prune_locked(&mut map);
            map.insert(id, Arc::clone(&entry));
        }

        // Check one final time in case it completed during map insertion in GraceWindow mode.
        if matches!(mode, LaunchMode::GraceWindow { grace_ms } if grace_ms > 0)
            && entry.is_terminal()
        {
            if let Some(res) = entry.take_outcome_if_terminal() {
                self.jobs.lock().remove(&entry.id);
                return LaunchOutcome::Immediate(res);
            }
        }

        LaunchOutcome::Promoted(entry.snapshot(false))
    }

    pub fn contains(&self, id: &str) -> bool {
        self.jobs.lock().contains_key(id)
    }

    pub fn get(&self, id: &str, include_output: bool) -> Option<JobSnapshot> {
        let entry = self.jobs.lock().get(id).cloned()?;
        Some(entry.snapshot(include_output))
    }

    pub fn list(&self) -> Vec<JobSnapshot> {
        let entries: Vec<Arc<JobEntry>> = {
            let mut map = self.jobs.lock();
            self.prune_locked(&mut map);
            map.values().cloned().collect()
        };
        let mut snaps: Vec<JobSnapshot> = entries.into_iter().map(|e| e.snapshot(false)).collect();
        snaps.sort_by(|a, b| a.id.cmp(&b.id));
        snaps
    }

    /// Delta-only read for `session(action="read", id=...)`.
    pub fn read_delta(&self, id: &str) -> Result<String> {
        let entry = self
            .jobs
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown job '{id}'"))?;

        let mut guard = entry.state.lock();
        match &mut *guard {
            JobState::Working { .. } => {
                let elapsed = entry.created_instant.elapsed().as_millis() as u64;
                Ok(format!(
                    "[status=running | job_id={} | kind={} | elapsed={}ms]\nJob {} is still running.",
                    entry.id,
                    entry.kind.as_str(),
                    elapsed,
                    entry.id
                ))
            }
            JobState::Completed {
                text,
                duration_ms,
                delivered,
                ..
            } => {
                if *delivered {
                    Ok(format!(
                        "[status=completed | job_id={} | duration={}ms]\nJob {} already finished (output previously delivered).",
                        entry.id, duration_ms, entry.id
                    ))
                } else {
                    *delivered = true;
                    Ok(format!(
                        "[status=completed | job_id={} | duration={}ms]\n{}",
                        entry.id, duration_ms, text
                    ))
                }
            }
            JobState::Failed {
                message,
                duration_ms,
                delivered,
                ..
            } => {
                if *delivered {
                    Ok(format!(
                        "[status=failed | job_id={} | duration={}ms]\nJob {} already failed (error previously delivered).",
                        entry.id, duration_ms, entry.id
                    ))
                } else {
                    *delivered = true;
                    Ok(format!(
                        "[status=failed | job_id={} | duration={}ms]\nerror: {}",
                        entry.id, duration_ms, message
                    ))
                }
            }
            JobState::Cancelled {
                message,
                duration_ms,
                delivered,
                ..
            } => {
                *delivered = true;
                Ok(format!(
                    "[status=failed | job_id={} | duration={}ms]\n{}",
                    entry.id, duration_ms, message
                ))
            }
        }
    }

    /// Hold up to `timeout_ms` (capped at [`MAX_WAIT_MS`]) until the job reaches a terminal state.
    pub async fn wait(&self, id: &str, timeout_ms: u64) -> Result<JobWaitOutcome> {
        let entry = self
            .jobs
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown job '{id}'"))?;

        let capped_ms = timeout_ms.clamp(50, MAX_WAIT_MS);
        let started = Instant::now();

        if !entry.is_terminal() {
            let notified = entry.done.notified();
            if !entry.is_terminal() {
                let _ = tokio::time::timeout(Duration::from_millis(capped_ms), notified).await;
            }
        }

        let waited_ms = started.elapsed().as_millis() as u64;
        // Mark delivered when returning terminal output from a wait so subsequent reads stay delta-only.
        let snap = {
            let mut guard = entry.state.lock();
            match &mut *guard {
                JobState::Completed { delivered, .. }
                | JobState::Failed { delivered, .. }
                | JobState::Cancelled { delivered, .. } => {
                    *delivered = true;
                }
                JobState::Working { .. } => {}
            }
            drop(guard);
            entry.snapshot(true)
        };

        Ok(JobWaitOutcome {
            snapshot: snap,
            waited_ms,
        })
    }

    /// Format a [`JobWaitOutcome`] for `session(action="wait")`.
    pub fn format_wait_outcome(outcome: &JobWaitOutcome) -> String {
        let snap = &outcome.snapshot;
        match snap.status {
            JobStatus::Working => {
                let secs = outcome.waited_ms / 1000;
                format!(
                    "[status=running | job_id={} | waited={}ms | elapsed={}ms]\nNo news. The wait ended after {secs} seconds.",
                    snap.id, outcome.waited_ms, snap.elapsed_ms
                )
            }
            JobStatus::Completed => {
                let body = snap.output.as_deref().unwrap_or("");
                format!(
                    "[status=completed | job_id={} | waited={}ms | duration={}ms]\n{body}",
                    snap.id, outcome.waited_ms, snap.elapsed_ms
                )
            }
            JobStatus::Failed => {
                let body = snap.output.as_deref().unwrap_or("unknown error");
                format!(
                    "[status=failed | job_id={} | waited={}ms | duration={}ms]\nerror: {body}",
                    snap.id, outcome.waited_ms, snap.elapsed_ms
                )
            }
            JobStatus::Cancelled => {
                let body = snap.output.as_deref().unwrap_or(&snap.status_message);
                format!(
                    "[status=failed | job_id={} | waited={}ms | duration={}ms]\n{body}",
                    snap.id, outcome.waited_ms, snap.elapsed_ms
                )
            }
        }
    }

    /// Cancel a running job, aborting its Tokio task (triggering `ProcessGroupGuard` `killpg`).
    pub fn cancel(&self, id: &str) -> Result<JobSnapshot> {
        let entry = self
            .jobs
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown job '{id}'"))?;

        let (transitioned, handle_to_abort) = {
            let mut guard = entry.state.lock();
            match &mut *guard {
                JobState::Working { handle, .. } => {
                    let h = handle.take();
                    let duration_ms = entry.created_instant.elapsed().as_millis() as u64;
                    let msg = format!(
                        "Job {} was stopped before it finished. Its outcome is unknown.",
                        entry.id
                    );
                    *guard = JobState::Cancelled {
                        message: msg,
                        duration_ms,
                        delivered: false,
                        finished_at: Instant::now(),
                        last_updated_at: now_iso8601_utc(),
                    };
                    (true, h)
                }
                _ => (false, None),
            }
        };

        if let Some(h) = handle_to_abort {
            h.abort();
        }

        if transitioned {
            entry.done.notify_waiters();
            if entry.emit_mcp_status {
                let cb = self.notifier.lock().clone();
                if let Some(notify_fn) = cb {
                    let snap = entry.snapshot(false);
                    notify_fn(&snap);
                }
            }
        }

        if !transitioned {
            let snap = entry.snapshot(false);
            bail!(
                "job '{}' is already terminal ({})",
                id,
                snap.status.as_mcp_str()
            );
        }

        Ok(entry.snapshot(true))
    }

    /// Best-effort cancellation of all running jobs during server shutdown.
    pub fn cancel_all(&self) {
        let entries: Vec<Arc<JobEntry>> = self.jobs.lock().values().cloned().collect();
        for entry in entries {
            let handle = {
                let mut guard = entry.state.lock();
                if let JobState::Working { handle, .. } = &mut *guard {
                    let h = handle.take();
                    let duration_ms = entry.created_instant.elapsed().as_millis() as u64;
                    *guard = JobState::Cancelled {
                        message: format!(
                            "Job {} was stopped before it finished. Its outcome is unknown.",
                            entry.id
                        ),
                        duration_ms,
                        delivered: false,
                        finished_at: Instant::now(),
                        last_updated_at: now_iso8601_utc(),
                    };
                    h
                } else {
                    None
                }
            };
            if let Some(h) = handle {
                h.abort();
            }
            entry.done.notify_waiters();
        }
    }
}

impl Default for JobRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

fn compact_summary(raw: &str) -> String {
    let single: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    const LIMIT: usize = 80;
    if single.chars().count() <= LIMIT {
        single
    } else {
        let truncated: String = single.chars().take(LIMIT - 3).collect();
        format!("{truncated}...")
    }
}

/// Format current wall clock as RFC 3339 / ISO 8601 UTC (`YYYY-MM-DDTHH:MM:SSZ`) without extra crates.
pub fn now_iso8601_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_unix_secs_iso8601(secs)
}

fn format_unix_secs_iso8601(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let rem = unix_secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    // Howard Hinnant's civil_from_days algorithm (exact proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso8601_formats_known_epochs() {
        assert_eq!(format_unix_secs_iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_unix_secs_iso8601(1_700_000_000),
            "2023-11-14T22:13:20Z"
        );
    }

    #[tokio::test]
    async fn fast_call_finishes_inline_without_promoting() {
        let reg = Arc::new(JobRegistry::new());
        let outcome = reg
            .launch(
                JobKind::Run,
                "echo hi".into(),
                LaunchMode::GraceWindow { grace_ms: 500 },
                async { Ok("hi".to_owned()) },
            )
            .await;

        match outcome {
            LaunchOutcome::Immediate(Ok(text)) => assert_eq!(text, "hi"),
            other => panic!("expected Immediate(Ok), got {other:?}"),
        }
        assert!(
            reg.list().is_empty(),
            "fast job must not linger in registry"
        );
    }

    #[tokio::test]
    async fn slow_call_promotes_waits_and_delivers_once() {
        let reg = Arc::new(JobRegistry::new());
        let outcome = reg
            .launch(
                JobKind::Run,
                "sleep slow".into(),
                LaunchMode::GraceWindow { grace_ms: 40 },
                async {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    Ok("FINAL_PAYLOAD".to_owned())
                },
            )
            .await;

        let snap = match outcome {
            LaunchOutcome::Promoted(s) => s,
            other => panic!("expected Promoted, got {other:?}"),
        };
        assert_eq!(snap.status, JobStatus::Working);
        assert!(
            snap.output.is_none(),
            "first running result must never contain untrusted stdout"
        );

        let waited = reg.wait(&snap.id, 2_000).await.expect("wait ok");
        assert_eq!(waited.snapshot.status, JobStatus::Completed);
        assert_eq!(waited.snapshot.output.as_deref(), Some("FINAL_PAYLOAD"));

        // Delta-only read after wait must not re-dump the payload.
        let second = reg.read_delta(&snap.id).expect("read_delta");
        assert!(second.contains("previously delivered"), "got: {second}");
        assert!(!second.contains("FINAL_PAYLOAD"));
    }

    #[tokio::test]
    async fn cancel_stops_running_job_and_reports_unknown_outcome() {
        let reg = Arc::new(JobRegistry::new());
        let outcome = reg
            .launch(
                JobKind::Run,
                "sleep forever".into(),
                LaunchMode::GraceWindow { grace_ms: 0 },
                async {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    Ok("never".to_owned())
                },
            )
            .await;

        let snap = match outcome {
            LaunchOutcome::Promoted(s) => s,
            other => panic!("expected Promoted, got {other:?}"),
        };

        let cancelled = reg.cancel(&snap.id).expect("cancel");
        assert_eq!(cancelled.status, JobStatus::Cancelled);
        assert!(
            cancelled
                .status_message
                .contains("stopped before it finished"),
            "unexpected message: {}",
            cancelled.status_message
        );
    }
}
