use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const MAX_CAPTURE_BYTES: usize = 4 * 1024 * 1024;
pub const DEFAULT_ORPHAN_DRAIN_MS: u64 = 150;
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub stdin_data: Option<Vec<u8>>,
    pub timeout_ms: u64,
    pub orphan_drain_ms: u64,
}

impl RunRequest {
    pub fn new(program: impl Into<String>, args: Vec<String>, cwd: PathBuf) -> Self {
        Self {
            program: program.into(),
            args,
            cwd,
            env: HashMap::new(),
            stdin_data: None,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            orphan_drain_ms: DEFAULT_ORPHAN_DRAIN_MS,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RunOutput {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub orphan_pipes_closed: bool,
}

fn spawn_pipe_reader<R: AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    buf: Arc<Mutex<Vec<u8>>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        loop {
            match reader.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    let mut guard = buf.lock();
                    if guard.len() < MAX_CAPTURE_BYTES {
                        let remain = MAX_CAPTURE_BYTES - guard.len();
                        let take = n.min(remain);
                        guard.extend_from_slice(&chunk[..take]);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

#[cfg(unix)]
pub fn kill_process_group(pgid: i32, signal: i32) {
    if pgid > 0 {
        unsafe {
            libc::killpg(pgid, signal);
        }
    }
}

#[cfg(unix)]
pub fn is_process_group_alive(pgid: i32) -> bool {
    if pgid <= 0 {
        return false;
    }
    unsafe { libc::killpg(pgid, 0) == 0 }
}

/// Check whether a Unix process ID currently exists without delivering a signal.
#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    // SAFETY: kill with signal 0 performs existence check only.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(unix)]
struct ProcessGroupGuard {
    pgid: i32,
    armed: bool,
}

#[cfg(unix)]
impl ProcessGroupGuard {
    fn new(pgid: i32) -> Self {
        Self {
            pgid,
            armed: pgid > 0,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if self.armed && self.pgid > 0 {
            // Non-blocking best-effort group termination on task abort/cancel.
            kill_process_group(self.pgid, libc::SIGTERM);
            kill_process_group(self.pgid, libc::SIGKILL);
        }
    }
}

/// Execute an external binary in an isolated Unix process group.
/// - Enforces `setpgid(0, 0)` in `pre_exec` so all descendants share `pgid == child_pid`.
/// - On normal leader exit, gives pipes `orphan_drain_ms` (default 150 ms) to reach EOF;
///   if background grandchildren hold pipes open, aborts pipe readers immediately to avoid hangs.
/// - On timeout, kills the entire process group atomically (`SIGTERM` -> grace -> `SIGKILL`).
pub async fn run_external(req: RunRequest) -> Result<RunOutput> {
    let start = Instant::now();
    let mut cmd = Command::new(&req.program);
    cmd.args(&req.args)
        .current_dir(&req.cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    if req.stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    if !req.env.is_empty() {
        cmd.envs(&req.env);
    }

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn '{}'", req.program))?;

    let child_pid = child.id().unwrap_or(0) as i32;
    #[cfg(unix)]
    let mut pg_guard = ProcessGroupGuard::new(child_pid);

    if let Some(data) = req.stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            tokio::spawn(async move {
                let _ = stdin.write_all(&data).await;
                let _ = stdin.shutdown().await;
            });
        }
    }

    let stdout_buf = Arc::new(Mutex::new(Vec::new()));
    let stderr_buf = Arc::new(Mutex::new(Vec::new()));

    let stdout_task = child
        .stdout
        .take()
        .map(|s| spawn_pipe_reader(s, Arc::clone(&stdout_buf)));
    let stderr_task = child
        .stderr
        .take()
        .map(|s| spawn_pipe_reader(s, Arc::clone(&stderr_buf)));

    let timeout_dur = Duration::from_millis(req.timeout_ms.max(1));
    let mut timed_out = false;
    let mut orphan_pipes_closed = false;

    let exit_code = match tokio::time::timeout(timeout_dur, child.wait()).await {
        Ok(Ok(status)) => status.code().unwrap_or(1),
        Ok(Err(err)) => return Err(err).context("failed waiting for child process"),
        Err(_) => {
            timed_out = true;
            #[cfg(unix)]
            {
                kill_process_group(child_pid, libc::SIGTERM);
                let _ = tokio::time::timeout(Duration::from_millis(150), child.wait()).await;
                kill_process_group(child_pid, libc::SIGKILL);
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            124
        }
    };
    #[cfg(unix)]
    pg_guard.disarm();

    let drain_dur = Duration::from_millis(req.orphan_drain_ms.max(1));
    let drain_one = |handle: Option<tokio::task::JoinHandle<()>>| async move {
        if let Some(mut h) = handle {
            if tokio::time::timeout(drain_dur, &mut h).await.is_err() {
                h.abort();
                return true;
            }
        }
        false
    };

    let (out_orphaned, err_orphaned) = tokio::join!(drain_one(stdout_task), drain_one(stderr_task));
    if out_orphaned || err_orphaned {
        orphan_pipes_closed = true;
    }

    let stdout = std::mem::take(&mut *stdout_buf.lock());
    let stderr = std::mem::take(&mut *stderr_buf.lock());

    Ok(RunOutput {
        exit_code,
        stdout,
        stderr,
        duration_ms: start.elapsed().as_millis() as u64,
        timed_out,
        orphan_pipes_closed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn orphan_grandchild_pipe_closes_within_drain_window() {
        // Leader prints immediately, spawns background sleep holding stdout open, then exits.
        let req = RunRequest {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "echo leader_done; (sleep 15) &".into()],
            cwd: std::env::temp_dir(),
            env: HashMap::new(),
            stdin_data: None,
            timeout_ms: 5_000,
            orphan_drain_ms: 150,
        };
        let out = run_external(req).await.expect("run_external failed");
        assert_eq!(out.exit_code, 0);
        assert!(!out.timed_out);
        assert!(out.orphan_pipes_closed, "expected orphan_pipes_closed=true");
        assert!(
            out.duration_ms < 1_000,
            "expected fast return (<1000ms), got {}ms",
            out.duration_ms
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("leader_done"), "stdout was: {text}");
    }

    #[tokio::test]
    async fn timeout_kills_entire_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("child.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let req = RunRequest {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            cwd: tmp.path().to_path_buf(),
            env: HashMap::new(),
            stdin_data: None,
            timeout_ms: 250,
            orphan_drain_ms: 100,
        };
        let out = run_external(req).await.expect("run_external failed");
        assert!(out.timed_out);
        assert_eq!(out.exit_code, 124);

        if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = pid_str.trim().parse::<i32>() {
                tokio::time::sleep(Duration::from_millis(50)).await;
                let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
                assert!(
                    !alive,
                    "grandchild pid {grandchild_pid} should be dead after killpg"
                );
            }
        }
    }

    #[tokio::test]
    async fn pty_session_interactive_wait_and_kill() {
        let sess = crate::PtySession::spawn(
            "test-pty".into(),
            "echo READY_NOW; read line; echo GOT:$line".into(),
            &std::env::temp_dir(),
        )
        .expect("spawn pty");

        let res = sess.wait_for("READY_NOW", 3_000).await.expect("wait_for");
        assert!(res.matched, "did not match READY_NOW: {}", res.output);

        sess.write_input("hello_kly\n").expect("write_input");
        let res2 = sess
            .wait_for("GOT:hello_kly", 3_000)
            .await
            .expect("wait_for 2");
        assert!(res2.matched, "did not match GOT: {}", res2.output);
        sess.kill();
    }

    #[tokio::test]
    async fn aborting_run_external_kills_entire_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("abort_child.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let req = RunRequest {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            cwd: tmp.path().to_path_buf(),
            env: HashMap::new(),
            stdin_data: None,
            timeout_ms: 10_000,
            orphan_drain_ms: 100,
        };
        let handle = tokio::spawn(run_external(req));

        // Wait until grandchild PID file appears.
        let mut grandchild_pid = None;
        for _ in 0..40 {
            if let Ok(s) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = s.trim().parse::<i32>() {
                    grandchild_pid = Some(pid);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let pid = grandchild_pid.expect("grandchild pid should be recorded");
        handle.abort();
        let _ = handle.await;

        tokio::time::sleep(Duration::from_millis(80)).await;
        let alive = unsafe { libc::kill(pid, 0) == 0 };
        assert!(!alive, "grandchild pid {pid} should be killed on abort");
    }
}
