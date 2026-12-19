use crate::builtins_code::{builtin_diff, builtin_fd, builtin_outline, builtin_rg, builtin_slice};
use crate::builtins_nav::{builtin_du, builtin_map, builtin_sym};
use crate::builtins_text::{builtin_compact, builtin_fetch, builtin_jq, builtin_sed};
use crate::root_fence::{PathAccess, RootFence};
use anyhow::{bail, Result};
use kly_distill::{compact_build_output, smart_digest_clean, strip_ansi};
use kly_sys::{run_external, RunRequest, DEFAULT_ORPHAN_DRAIN_MS, DEFAULT_TIMEOUT_MS};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ExecOptions {
    pub cwd: PathBuf,
    pub timeout_ms: u64,
    pub compact: bool,
    pub max_output_bytes: usize,
    pub env: HashMap<String, String>,
    pub fence: RootFence,
}

impl ExecOptions {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            compact: false,
            max_output_bytes: 16_384,
            env: HashMap::new(),
            fence: RootFence::from_env().unwrap_or_else(|_| RootFence::unconstrained()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub output: String,
    pub raw_bytes: usize,
    pub output_bytes: usize,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub orphan_pipes_closed: bool,
    pub used_builtin: bool,
    pub verb: String,
    pub spill_path: Option<PathBuf>,
}

fn bytes_to_string_zero_copy(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub fn spills_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join("Library/Caches/kly/spills")
    } else {
        std::env::temp_dir().join("kly-spills")
    }
}

pub fn write_spill(prefix: &str, content: &str) -> Option<PathBuf> {
    let dir = spills_dir();
    let _ = std::fs::create_dir_all(&dir);
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe_prefix: String = prefix
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(32)
        .collect();
    let path = dir.join(format!("{safe_prefix}-{ts}.txt"));
    std::fs::write(&path, content).ok()?;
    Some(path)
}

pub fn extract_verb(cmd: &str) -> String {
    let trimmed = cmd.trim();
    trimmed
        .split_whitespace()
        .next()
        .unwrap_or("unknown")
        .rsplit('/')
        .next()
        .unwrap_or("unknown")
        .chars()
        .take(32)
        .collect()
}

pub fn is_builtin_name(name: &str) -> bool {
    matches!(
        name,
        "rg" | "fd"
            | "outline"
            | "slice"
            | "diff"
            | "jq"
            | "sed"
            | "compact"
            | "fetch"
            | "map"
            | "sym"
            | "du"
    )
}

/// Execute a command string.
/// - Fast path: in-process built-in or pipeline of built-ins/externals with zero shell startup.
/// - Complex POSIX/zsh syntax: runs via `/bin/zsh -c` inside `kly-sys` (isolated pgid + 150ms orphan pipe close).
pub async fn execute_command(cmd: &str, opts: &ExecOptions) -> Result<ExecResult> {
    let start = Instant::now();
    let cwd = opts
        .fence
        .resolve_path(&opts.cwd, Path::new("."), PathAccess::Read)?;
    let verb = extract_verb(cmd);

    // Check if command is a clean pipeline without complex shell syntax
    if let Some(stages) = parse_simple_pipeline(cmd) {
        let has_builtin = stages
            .iter()
            .any(|s| s.first().map(|w| is_builtin_name(w)).unwrap_or(false));
        let all_simple_no_vars = !has_shell_expansion_or_redirect(cmd);

        if has_builtin && all_simple_no_vars {
            let (code, combined, timed_out, orphan_closed) =
                run_pipeline(&stages, &cwd, opts).await?;
            return Ok(shape_result(
                code,
                combined,
                start.elapsed().as_millis() as u64,
                timed_out,
                orphan_closed,
                true,
                verb,
                opts,
            ));
        }
    }

    // External execution via /bin/zsh -c under Darwin process-group isolation
    let mut req = RunRequest::new(
        "/bin/zsh",
        vec!["-c".into(), cmd.to_string()],
        cwd,
    );
    req.timeout_ms = opts.timeout_ms;
    req.orphan_drain_ms = DEFAULT_ORPHAN_DRAIN_MS;
    req.env = opts.env.clone();

    let out = run_external(req).await?;
    let mut combined = bytes_to_string_zero_copy(out.stdout);
    let err_str = String::from_utf8_lossy(&out.stderr);
    if !err_str.is_empty() {
        if !combined.is_empty() && !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str(&err_str);
    }

    Ok(shape_result(
        out.exit_code,
        combined,
        out.duration_ms,
        out.timed_out,
        out.orphan_pipes_closed,
        false,
        verb,
        opts,
    ))
}

#[allow(clippy::too_many_arguments)]
fn shape_result(
    exit_code: i32,
    raw: String,
    duration_ms: u64,
    timed_out: bool,
    orphan_pipes_closed: bool,
    used_builtin: bool,
    verb: String,
    opts: &ExecOptions,
) -> ExecResult {
    let processed = if opts.compact {
        compact_build_output(&raw)
    } else if raw.contains('\x1B') {
        strip_ansi(&raw).into_owned()
    } else {
        raw
    };
    let raw_bytes = processed.len();

    let (spill_path, mut output) = if raw_bytes > opts.max_output_bytes {
        let sp = write_spill(&verb, &processed);
        let digest = smart_digest_clean(
            &processed,
            opts.max_output_bytes,
            Some(&verb),
            sp.as_deref(),
        );
        (sp, digest.text)
    } else {
        (None, processed)
    };
    if timed_out {
        output.push_str(&format!("\n[kly: command timed out after {} ms; process group killed]", opts.timeout_ms));
    } else if orphan_pipes_closed {
        output.push_str("\n[kly: detached orphaned background child pipe after 150 ms]");
    }

    ExecResult {
        exit_code,
        output_bytes: output.len(),
        output,
        raw_bytes,
        duration_ms,
        timed_out,
        orphan_pipes_closed,
        used_builtin,
        verb,
        spill_path,
    }
}

#[derive(Clone, Copy)]
enum SyncBuiltin {
    Rg,
    Fd,
    Outline,
    Slice,
    Diff,
    Jq,
    Sed,
    Compact,
    Map,
    Sym,
    Du,
}

impl SyncBuiltin {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "rg" => Some(Self::Rg),
            "fd" => Some(Self::Fd),
            "outline" => Some(Self::Outline),
            "slice" => Some(Self::Slice),
            "diff" => Some(Self::Diff),
            "jq" => Some(Self::Jq),
            "sed" => Some(Self::Sed),
            "compact" => Some(Self::Compact),
            "map" => Some(Self::Map),
            "sym" => Some(Self::Sym),
            "du" => Some(Self::Du),
            _ => None,
        }
    }
}

async fn run_pipeline(
    stages: &[Vec<String>],
    cwd: &Path,
    opts: &ExecOptions,
) -> Result<(i32, String, bool, bool)> {
    let mut current_stdin = String::new();
    let mut last_exit = 0i32;
    let mut any_timeout = false;
    let mut any_orphan = false;

    for stage in stages {
        let Some(prog) = stage.first() else {
            continue;
        };
        let args = &stage[1..];
        if let Some(builtin) = SyncBuiltin::from_name(prog.as_str()) {
            let args_owned = args.to_vec();
            let cwd_owned = cwd.to_path_buf();
            let fence_owned = opts.fence.clone();
            let stdin_owned = std::mem::take(&mut current_stdin);
            current_stdin = tokio::task::spawn_blocking(move || match builtin {
                SyncBuiltin::Rg => builtin_rg(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Fd => builtin_fd(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Outline => builtin_outline(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Slice => builtin_slice(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Diff => builtin_diff(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Jq => builtin_jq(&args_owned, &stdin_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Sed => builtin_sed(&args_owned, &stdin_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Compact => {
                    builtin_compact(&args_owned, &stdin_owned, &cwd_owned, &fence_owned)
                }
                SyncBuiltin::Map => builtin_map(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Sym => builtin_sym(&args_owned, &cwd_owned, &fence_owned),
                SyncBuiltin::Du => builtin_du(&args_owned, &cwd_owned, &fence_owned),
            })
            .await
            .map_err(|e| anyhow::anyhow!("builtin task failed: {e}"))??;
            last_exit = 0;
            continue;
        }
        match prog.as_str() {
            "fetch" => {
                current_stdin = builtin_fetch(args).await?;
                last_exit = 0;
            }
            other => {
                let mut req = RunRequest::new(other, args.to_vec(), cwd.to_path_buf());
                req.timeout_ms = opts.timeout_ms;
                req.env = opts.env.clone();
                if !current_stdin.is_empty() {
                    req.stdin_data = Some(current_stdin.into_bytes());
                }
                let res = run_external(req).await?;
                last_exit = res.exit_code;
                any_timeout |= res.timed_out;
                any_orphan |= res.orphan_pipes_closed;
                let mut out_s = bytes_to_string_zero_copy(res.stdout);
                let err_s = String::from_utf8_lossy(&res.stderr);
                if !err_s.is_empty() {
                    if !out_s.is_empty() && !out_s.ends_with('\n') {
                        out_s.push('\n');
                    }
                    out_s.push_str(&err_s);
                }
                current_stdin = out_s;
            }
        }
    }

    Ok((last_exit, current_stdin, any_timeout, any_orphan))
}

/// Split a simple `a | b | c` command into tokenized stages, returning None if
/// shell control operators (`&&`, `||`, `;`, `(`, `)`, `<`, `>`) appear outside quotes.
fn parse_simple_pipeline(input: &str) -> Option<Vec<Vec<String>>> {
    let mut stages: Vec<Vec<String>> = Vec::new();
    let mut cur_stage: Vec<String> = Vec::new();
    let mut cur_word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' && i + 1 < chars.len() {
                i += 1;
                cur_word.push(chars[i]);
            } else {
                cur_word.push(c);
            }
            i += 1;
            continue;
        }

        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
            }
            '\\' if i + 1 < chars.len() => {
                i += 1;
                cur_word.push(chars[i]);
                in_word = true;
            }
            '|' => {
                if i + 1 < chars.len() && chars[i + 1] == '|' {
                    return None; // || operator
                }
                if in_word {
                    cur_stage.push(std::mem::take(&mut cur_word));
                    in_word = false;
                }
                if cur_stage.is_empty() {
                    return None;
                }
                stages.push(std::mem::take(&mut cur_stage));
            }
            '&' | ';' | '(' | ')' | '<' | '>' | '\n' => {
                return None;
            }
            ch if ch.is_whitespace() => {
                if in_word {
                    cur_stage.push(std::mem::take(&mut cur_word));
                    in_word = false;
                }
            }
            _ => {
                cur_word.push(c);
                in_word = true;
            }
        }
        i += 1;
    }

    if quote.is_some() {
        return None;
    }
    if in_word {
        cur_stage.push(cur_word);
    }
    if !cur_stage.is_empty() {
        stages.push(cur_stage);
    }
    if stages.is_empty() {
        None
    } else {
        Some(stages)
    }
}

/// Returns true if `cmd` contains unquoted shell redirection (`>`), command substitution (`` ` ``),
/// or shell variable expansion (`$`) outside single quotes.
/// Single-quoted regex anchors like `fd '(foo|bar)$'` return `false` so they stay in-process.
fn has_shell_expansion_or_redirect(cmd: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in cmd.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' if !in_double => in_single = true,
            '"' => in_double = !in_double,
            '$' | '`' => return true,
            '>' if !in_double => return true,
            _ => {}
        }
    }
    false
}

pub fn validate_non_empty(cmd: &str) -> Result<()> {
    if cmd.trim().is_empty() {
        bail!("empty command");
    }
    Ok(())
}
