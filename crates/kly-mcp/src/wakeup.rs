//! Local user-only Unix domain socket server and client for reactive `kly job wait <id>` wakeup.

use crate::jobs::{JobRegistry, JobSnapshot, JobStatus, MAX_WAIT_MS};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WakeupRequest {
    Wait { id: String, timeout_ms: u64 },
    Status { id: String },
    Cancel { id: String },
    List,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WakeupResponse {
    Job { job: JobSnapshot, waited_ms: u64 },
    List { jobs: Vec<JobSnapshot> },
    Error { error: String },
}

/// Directory storing per-PID `kly mcp` wakeup sockets (mode `0o700`).
pub fn socket_dir() -> PathBuf {
    if let Ok(override_dir) = std::env::var("KLY_SOCKET_DIR") {
        if !override_dir.trim().is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_owned());
    PathBuf::from(home).join("Library/Caches/kly/sockets")
}

pub fn socket_path_for_pid(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("mcp-{pid}.sock"))
}

/// RAII guard that removes this server's Unix socket file and aborts its accept loop on drop.
pub struct WakeupServerGuard {
    socket_path: PathBuf,
    accept_task: tokio::task::JoinHandle<()>,
}

impl WakeupServerGuard {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

impl Drop for WakeupServerGuard {
    fn drop(&mut self) {
        self.accept_task.abort();
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

/// Bind `mcp-<pid>.sock` inside `dir` (mode `0o700` dir, `0o600` socket) and serve job wait/status/cancel/list IPC.
pub fn start_wakeup_server_in(dir: PathBuf, jobs: Arc<JobRegistry>) -> Result<WakeupServerGuard> {
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed creating socket dir {}", dir.display()))?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    prune_stale_sockets(&dir);

    let sock_path = socket_path_for_pid(&dir, jobs.pid());
    if sock_path.exists() {
        let _ = std::fs::remove_file(&sock_path);
    }

    let listener = UnixListener::bind(&sock_path)
        .with_context(|| format!("failed binding wakeup socket {}", sock_path.display()))?;
    let _ = std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600));

    let accept_task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let jobs_c = Arc::clone(&jobs);
            tokio::spawn(async move {
                let _ = handle_client(stream, jobs_c).await;
            });
        }
    });

    Ok(WakeupServerGuard {
        socket_path: sock_path,
        accept_task,
    })
}

/// Bind the default user wakeup socket directory (`~/Library/Caches/kly/sockets`).
pub fn start_wakeup_server(jobs: Arc<JobRegistry>) -> Result<WakeupServerGuard> {
    start_wakeup_server_in(socket_dir(), jobs)
}

async fn handle_client(stream: UnixStream, jobs: Arc<JobRegistry>) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let Some(line) = lines.next_line().await? else {
        return Ok(());
    };
    let req: WakeupRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(err) => {
            let resp = WakeupResponse::Error {
                error: format!("invalid wakeup request: {err}"),
            };
            write_response(&mut writer, &resp).await?;
            return Ok(());
        }
    };

    let resp = match req {
        WakeupRequest::Wait { id, timeout_ms } => match jobs.wait(&id, timeout_ms).await {
            Ok(outcome) => WakeupResponse::Job {
                job: outcome.snapshot,
                waited_ms: outcome.waited_ms,
            },
            Err(err) => WakeupResponse::Error {
                error: err.to_string(),
            },
        },
        WakeupRequest::Status { id } => match jobs.get(&id, true) {
            Some(snap) => WakeupResponse::Job {
                job: snap,
                waited_ms: 0,
            },
            None => WakeupResponse::Error {
                error: format!("unknown job '{id}'"),
            },
        },
        WakeupRequest::Cancel { id } => match jobs.cancel(&id) {
            Ok(snap) => WakeupResponse::Job {
                job: snap,
                waited_ms: 0,
            },
            Err(err) => WakeupResponse::Error {
                error: err.to_string(),
            },
        },
        WakeupRequest::List => WakeupResponse::List { jobs: jobs.list() },
    };

    write_response(&mut writer, &resp).await
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    resp: &WakeupResponse,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(resp)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

/// Extract owning PID from job IDs shaped like `j<seq>-<pid>`.
fn parse_job_pid(id: &str) -> Option<u32> {
    let (_, tail) = id.rsplit_once('-')?;
    tail.parse::<u32>().ok()
}

fn is_pid_alive(pid: u32) -> bool {
    kly_sys::is_pid_alive(pid)
}

fn prune_stale_sockets(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(pid_str) = name
            .strip_prefix("mcp-")
            .and_then(|s| s.strip_suffix(".sock"))
        else {
            continue;
        };
        if let Ok(pid) = pid_str.parse::<u32>() {
            if !is_pid_alive(pid) {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn live_sockets(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(pid_str) = name
            .strip_prefix("mcp-")
            .and_then(|s| s.strip_suffix(".sock"))
        {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if is_pid_alive(pid) {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

async fn send_request(sock_path: &Path, req: &WakeupRequest) -> Result<WakeupResponse> {
    let mut stream = UnixStream::connect(sock_path)
        .await
        .with_context(|| format!("failed connecting to {}", sock_path.display()))?;
    let mut payload = serde_json::to_vec(req)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        bail!("wakeup socket closed before responding");
    }
    serde_json::from_str(line.trim()).context("invalid response from kly wakeup socket")
}

/// Resolve the socket owning `job_id` (O(1) via embedded PID, or fallback probe across live sockets).
async fn request_for_job_in(
    dir: &Path,
    job_id: &str,
    req: &WakeupRequest,
) -> Result<WakeupResponse> {
    if let Some(pid) = parse_job_pid(job_id) {
        let direct = socket_path_for_pid(dir, pid);
        if direct.exists() {
            return send_request(&direct, req).await;
        }
    }

    let sockets = live_sockets(dir);
    if sockets.is_empty() {
        bail!("no live kly MCP server found in {}", dir.display());
    }
    for sock in sockets {
        if let Ok(resp) = send_request(&sock, req).await {
            if !matches!(resp, WakeupResponse::Error { .. }) {
                return Ok(resp);
            }
        }
    }
    bail!("job '{job_id}' not found on any live kly MCP server")
}

/// Client helper: block until `job_id` finishes (or `timeout_ms` elapses) and return its snapshot.
pub async fn client_wait_job(
    dir: &Path,
    job_id: &str,
    timeout_ms: u64,
) -> Result<(JobSnapshot, u64)> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Wait {
            id: job_id.to_owned(),
            timeout_ms: timeout_ms.clamp(50, MAX_WAIT_MS),
        },
    )
    .await?
    {
        WakeupResponse::Job { job, waited_ms } => Ok((job, waited_ms)),
        WakeupResponse::Error { error } => bail!("{error}"),
        WakeupResponse::List { .. } => bail!("unexpected list response for wait"),
    }
}

/// Client helper: fetch current status of `job_id`.
pub async fn client_job_status(dir: &Path, job_id: &str) -> Result<JobSnapshot> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Status {
            id: job_id.to_owned(),
        },
    )
    .await?
    {
        WakeupResponse::Job { job, .. } => Ok(job),
        WakeupResponse::Error { error } => bail!("{error}"),
        WakeupResponse::List { .. } => bail!("unexpected list response for status"),
    }
}

/// Client helper: cancel `job_id` on its owning `kly mcp` server.
pub async fn client_cancel_job(dir: &Path, job_id: &str) -> Result<JobSnapshot> {
    match request_for_job_in(
        dir,
        job_id,
        &WakeupRequest::Cancel {
            id: job_id.to_owned(),
        },
    )
    .await?
    {
        WakeupResponse::Job { job, .. } => Ok(job),
        WakeupResponse::Error { error } => bail!("{error}"),
        WakeupResponse::List { .. } => bail!("unexpected list response for cancel"),
    }
}

/// Client helper: aggregate job lists across all live `kly mcp` instances.
pub async fn client_list_jobs(dir: &Path) -> Result<Vec<JobSnapshot>> {
    let mut all = Vec::new();
    for sock in live_sockets(dir) {
        if let Ok(WakeupResponse::List { jobs }) = send_request(&sock, &WakeupRequest::List).await {
            all.extend(jobs);
        }
    }
    all.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(all)
}

/// Helper mapping a terminal snapshot to a CLI exit code (`0` completed, `1` failed/cancelled, `124` still running).
pub fn cli_exit_code(status: JobStatus) -> i32 {
    match status {
        JobStatus::Completed => 0,
        JobStatus::Working => 124,
        JobStatus::Failed | JobStatus::Cancelled => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobKind, LaunchMode, LaunchOutcome};
    use std::time::Duration;

    #[tokio::test]
    async fn unix_socket_wakeup_wakes_immediately_on_job_completion() {
        let dir = std::env::temp_dir().join(format!(
            "kly-wakeup-test-{}-{}",
            std::process::id(),
            crate::metrics::now_unix_secs()
        ));
        let registry = Arc::new(JobRegistry::new());
        let _guard = start_wakeup_server_in(dir.clone(), Arc::clone(&registry))
            .expect("start wakeup server");

        let outcome = registry
            .launch(
                JobKind::Run,
                "delayed build".into(),
                LaunchMode::GraceWindow { grace_ms: 0 },
                async {
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    Ok("BUILD_GREEN".to_owned())
                },
            )
            .await;

        let id = match outcome {
            LaunchOutcome::Promoted(s) => s.id,
            other => panic!("expected Promoted, got {other:?}"),
        };

        let (snap, waited_ms) = client_wait_job(&dir, &id, 5_000)
            .await
            .expect("client_wait_job");
        assert_eq!(snap.status, JobStatus::Completed);
        assert_eq!(snap.output.as_deref(), Some("BUILD_GREEN"));
        assert!(
            waited_ms < 2_000,
            "should wake immediately after completion, waited {waited_ms}ms"
        );

        let listed = client_list_jobs(&dir).await.expect("list jobs");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);

        drop(_guard);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
