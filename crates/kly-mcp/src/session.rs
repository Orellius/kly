use anyhow::{bail, Context, Result};
use kly_core::{PathAccess, RootFence};
use kly_distill::{strip_ansi, truncate_utf8_safe};
use kly_sys::PtySession;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub struct SessionManager {
    sessions: Mutex<HashMap<String, Arc<PtySession>>>,
    next_id: AtomicUsize,
    fence: RootFence,
}

impl SessionManager {
    pub fn new(fence: RootFence) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            fence,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle(
        &self,
        action: &str,
        id: Option<String>,
        cmd: Option<String>,
        cwd: Option<String>,
        input: Option<String>,
        wait_for: Option<String>,
        timeout_ms: u64,
    ) -> Result<String> {
        match action {
            "start" => {
                let cmd_str = cmd.context("session start requires 'cmd'")?;
                let base_cwd = cwd.map(PathBuf::from).unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
                });
                let resolved_cwd =
                    self.fence
                        .resolve_path(&base_cwd, Path::new("."), PathAccess::Read)?;
                let sid = id
                    .unwrap_or_else(|| format!("s{}", self.next_id.fetch_add(1, Ordering::SeqCst)));
                let sess = Arc::new(PtySession::spawn(sid.clone(), cmd_str, &resolved_cwd)?);
                self.sessions.lock().insert(sid.clone(), Arc::clone(&sess));

                if let Some(wf) = wait_for {
                    let res = sess.wait_for(&wf, timeout_ms).await?;
                    let clean = truncate_utf8_safe(&strip_ansi(&res.output), 8_000);
                    Ok(format!(
                        "[session {sid} started | pid={} | alive={} | wait_for_matched={}]\n{}",
                        sess.pid(),
                        res.alive,
                        res.matched,
                        clean
                    ))
                } else {
                    Ok(format!(
                        "[session {sid} started | pid={} | alive={}]",
                        sess.pid(),
                        sess.is_alive()
                    ))
                }
            }
            "read" => {
                let sid = id.context("session read requires 'id'")?;
                let sess = self
                    .sessions
                    .lock()
                    .get(&sid)
                    .cloned()
                    .with_context(|| format!("unknown session '{sid}'"))?;
                if let Some(wf) = wait_for {
                    let res = sess.wait_for(&wf, timeout_ms).await?;
                    let clean = truncate_utf8_safe(&strip_ansi(&res.output), 8_000);
                    Ok(format!(
                        "[session {sid} | alive={} | wait_for_matched={}]\n{}",
                        res.alive, res.matched, clean
                    ))
                } else {
                    let (out, _) = sess.read_new();
                    let clean = truncate_utf8_safe(&strip_ansi(&out), 8_000);
                    Ok(format!(
                        "[session {sid} | alive={}]\n{}",
                        sess.is_alive(),
                        clean
                    ))
                }
            }
            "wait" => {
                let sid = id.context("session wait requires 'id'")?;
                let sess = self
                    .sessions
                    .lock()
                    .get(&sid)
                    .cloned()
                    .with_context(|| format!("unknown session '{sid}'"))?;
                let res = if let Some(wf) = wait_for {
                    sess.wait_for(&wf, timeout_ms).await?
                } else {
                    sess.wait_any(timeout_ms).await
                };
                let clean = truncate_utf8_safe(&strip_ansi(&res.output), 8_000);
                Ok(format!(
                    "[session {sid} | alive={} | matched={}]\n{}",
                    res.alive, res.matched, clean
                ))
            }
            "write" => {
                let sid = id.context("session write requires 'id'")?;
                let data = input.context("session write requires 'input'")?;
                let sess = self
                    .sessions
                    .lock()
                    .get(&sid)
                    .cloned()
                    .with_context(|| format!("unknown session '{sid}'"))?;
                sess.write_input(&data)?;
                if let Some(wf) = wait_for {
                    let res = sess.wait_for(&wf, timeout_ms).await?;
                    let clean = truncate_utf8_safe(&strip_ansi(&res.output), 8_000);
                    Ok(format!(
                        "[session {sid} wrote {}B | alive={} | wait_for_matched={}]\n{}",
                        data.len(),
                        res.alive,
                        res.matched,
                        clean
                    ))
                } else {
                    Ok(format!(
                        "[session {sid} wrote {}B | alive={}]",
                        data.len(),
                        sess.is_alive()
                    ))
                }
            }
            "kill" => {
                let sid = id.context("session kill requires 'id'")?;
                if let Some(sess) = self.sessions.lock().remove(&sid) {
                    sess.kill();
                    Ok(format!("[session {sid} killed]"))
                } else {
                    bail!("unknown session '{sid}'")
                }
            }
            "list" => {
                let lines = self.list_lines();
                if lines.is_empty() {
                    return Ok("[no active sessions]".into());
                }
                Ok(lines.join("\n"))
            }
            other => {
                bail!("unknown session action '{other}' (expected start|read|write|wait|kill|list)")
            }
        }
    }

    pub fn list_lines(&self) -> Vec<String> {
        let guard = self.sessions.lock();
        let mut lines = Vec::with_capacity(guard.len());
        for (k, v) in guard.iter() {
            lines.push(format!(
                "{k}: pid={} alive={} cmd={}",
                v.pid(),
                v.is_alive(),
                v.cmd
            ));
        }
        lines.sort();
        lines
    }

    pub fn kill_all(&self) {
        let mut guard = self.sessions.lock();
        for (_, sess) in guard.drain() {
            sess.kill();
        }
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.kill_all();
    }
}
