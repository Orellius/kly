use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use regex::Regex;
use std::io::{Read, Write};
use std::os::fd::{FromRawFd, RawFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::Notify;

const RING_CAPACITY: usize = 512 * 1024;

struct PtyBuffer {
    data: Vec<u8>,
    base_offset: usize,
}

impl PtyBuffer {
    fn new() -> Self {
        Self {
            data: Vec::new(),
            base_offset: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
        if self.data.len() > RING_CAPACITY {
            let trim = self.data.len() - RING_CAPACITY;
            self.data.drain(..trim);
            self.base_offset += trim;
        }
    }

    fn read_from(&self, offset: usize) -> (Vec<u8>, usize) {
        let end = self.base_offset + self.data.len();
        if offset >= end {
            return (Vec::new(), end);
        }
        let rel = offset.saturating_sub(self.base_offset);
        (self.data[rel..].to_vec(), end)
    }

    fn full_text_lossy(&self) -> String {
        String::from_utf8_lossy(&self.data).into_owned()
    }
}

#[derive(Debug, Clone)]
pub struct WaitForResult {
    pub matched: bool,
    pub output: String,
    pub next_offset: usize,
    pub alive: bool,
}

pub struct PtySession {
    pub id: String,
    pub cmd: String,
    pid: i32,
    master_writer: Arc<Mutex<std::fs::File>>,
    buffer: Arc<Mutex<PtyBuffer>>,
    notify: Arc<Notify>,
    alive: Arc<AtomicBool>,
    read_cursor: Mutex<usize>,
}

impl PtySession {
    pub fn spawn(id: String, cmd: String, cwd: &Path) -> Result<Self> {
        let mut master_fd: RawFd = -1;
        let mut slave_fd: RawFd = -1;
        let mut ws = libc::winsize {
            ws_row: 30,
            ws_col: 120,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };

        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            bail!("openpty failed: {}", std::io::Error::last_os_error());
        }

        unsafe {
            libc::fcntl(master_fd, libc::F_SETFD, libc::FD_CLOEXEC);
            libc::fcntl(slave_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            bail!("fork failed: {}", std::io::Error::last_os_error());
        }

        if pid == 0 {
            // Child process
            unsafe {
                libc::close(master_fd);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as libc::c_ulong, 0);
                libc::dup2(slave_fd, 0);
                libc::dup2(slave_fd, 1);
                libc::dup2(slave_fd, 2);
                if slave_fd > 2 {
                    libc::close(slave_fd);
                }
            }
            let _ = std::env::set_current_dir(cwd);
            let c_sh = std::ffi::CString::new("/bin/zsh").unwrap();
            let c_flag = std::ffi::CString::new("-c").unwrap();
            let c_cmd = std::ffi::CString::new(cmd.as_str())
                .unwrap_or_else(|_| std::ffi::CString::new("exit 1").unwrap());
            let argv = [
                c_sh.as_ptr(),
                c_flag.as_ptr(),
                c_cmd.as_ptr(),
                std::ptr::null(),
            ];
            unsafe {
                libc::execv(c_sh.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        // Parent process
        unsafe {
            libc::close(slave_fd);
        }

        let reader_fd = unsafe { libc::dup(master_fd) };
        if reader_fd < 0 {
            unsafe { libc::close(master_fd) };
            bail!("dup master_fd failed");
        }
        unsafe {
            libc::fcntl(reader_fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }

        let master_writer = unsafe { std::fs::File::from_raw_fd(master_fd) };
        let mut master_reader = unsafe { std::fs::File::from_raw_fd(reader_fd) };

        let buffer = Arc::new(Mutex::new(PtyBuffer::new()));
        let notify = Arc::new(Notify::new());
        let alive = Arc::new(AtomicBool::new(true));

        let buf_clone = Arc::clone(&buffer);
        let notify_clone = Arc::clone(&notify);
        let alive_clone = Arc::clone(&alive);

        std::thread::spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match master_reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf_clone.lock().push(&chunk[..n]);
                        notify_clone.notify_waiters();
                    }
                    Err(_) => break,
                }
            }
            // Reap child process
            let mut status: libc::c_int = 0;
            unsafe {
                libc::waitpid(pid, &mut status, 0);
            }
            alive_clone.store(false, Ordering::SeqCst);
            notify_clone.notify_waiters();
        });

        Ok(Self {
            id,
            cmd,
            pid,
            master_writer: Arc::new(Mutex::new(master_writer)),
            buffer,
            notify,
            alive,
            read_cursor: Mutex::new(0),
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn write_input(&self, input: &str) -> Result<()> {
        let mut w = self.master_writer.lock();
        w.write_all(input.as_bytes())
            .context("failed writing to PTY")?;
        w.flush().context("failed flushing PTY")?;
        Ok(())
    }

    pub fn read_new(&self) -> (String, usize) {
        let mut cursor = self.read_cursor.lock();
        let (bytes, next) = self.buffer.lock().read_from(*cursor);
        *cursor = next;
        (String::from_utf8_lossy(&bytes).into_owned(), next)
    }

    pub async fn wait_for(&self, spec: &str, timeout_ms: u64) -> Result<WaitForResult> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));

        if let Some(port_str) = spec.strip_prefix("port:") {
            let port: u16 = port_str
                .trim()
                .parse()
                .with_context(|| format!("invalid port in wait_for: '{spec}'"))?;
            loop {
                if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                    let (output, next_offset) = self.read_new();
                    return Ok(WaitForResult {
                        matched: true,
                        output,
                        next_offset,
                        alive: self.is_alive(),
                    });
                }
                if !self.is_alive() || Instant::now() >= deadline {
                    let (output, next_offset) = self.read_new();
                    return Ok(WaitForResult {
                        matched: false,
                        output,
                        next_offset,
                        alive: self.is_alive(),
                    });
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        let re = Regex::new(spec).with_context(|| format!("invalid wait_for regex: '{spec}'"))?;
        loop {
            {
                let text = self.buffer.lock().full_text_lossy();
                if re.is_match(&text) {
                    let (output, next_offset) = self.read_new();
                    return Ok(WaitForResult {
                        matched: true,
                        output,
                        next_offset,
                        alive: self.is_alive(),
                    });
                }
            }
            if !self.is_alive() {
                let (output, next_offset) = self.read_new();
                return Ok(WaitForResult {
                    matched: false,
                    output,
                    next_offset,
                    alive: false,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                let (output, next_offset) = self.read_new();
                return Ok(WaitForResult {
                    matched: false,
                    output,
                    next_offset,
                    alive: self.is_alive(),
                });
            }
            let remain = deadline - now;
            let _ = tokio::time::timeout(remain, self.notify.notified()).await;
        }
    }

    /// Wait until any new PTY output arrives, the session exits, or `timeout_ms` elapses.
    pub async fn wait_any(&self, timeout_ms: u64) -> WaitForResult {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));
        loop {
            let (output, next_offset) = self.read_new();
            if !output.is_empty() {
                return WaitForResult {
                    matched: true,
                    output,
                    next_offset,
                    alive: self.is_alive(),
                };
            }
            if !self.is_alive() {
                return WaitForResult {
                    matched: true,
                    output: String::new(),
                    next_offset,
                    alive: false,
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return WaitForResult {
                    matched: false,
                    output: String::new(),
                    next_offset,
                    alive: self.is_alive(),
                };
            }
            let remain = deadline - now;
            let _ = tokio::time::timeout(remain, self.notify.notified()).await;
        }
    }

    pub fn kill(&self) {
        if self.pid > 0 {
            unsafe {
                libc::killpg(self.pid, libc::SIGTERM);
            }
            std::thread::sleep(Duration::from_millis(50));
            unsafe {
                libc::killpg(self.pid, libc::SIGKILL);
            }
        }
        self.alive.store(false, Ordering::SeqCst);
    }
}

impl Drop for PtySession {
    fn drop(&mut self) {
        if self.is_alive() {
            self.kill();
        }
    }
}
