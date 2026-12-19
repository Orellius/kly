use crate::cache::WorkspaceCache;
use crate::root_fence::{PathAccess, RootFence};
use aho_corasick::AhoCorasickBuilder;
use anyhow::{bail, Context, Result};
use ignore::{WalkBuilder, WalkState};
use parking_lot::Mutex;
use regex::RegexBuilder;
use similar::TextDiff;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Built-in `rg` (in-process search with multi-pattern single-walk and RAM cache).
pub fn builtin_rg(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut patterns: Vec<String> = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut ignore_case = false;
    let mut files_only = false;
    let mut counts_only = false;
    let mut fixed_strings = false;
    let mut include_hidden = false;
    let mut no_ignore = false;
    let mut glob_filters: Vec<String> = Vec::new();
    let mut max_matches: usize = 500;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        match a.as_str() {
            "-i" | "--ignore-case" => ignore_case = true,
            "-l" | "--files-with-matches" => files_only = true,
            "-c" | "--count" | "--counts" => counts_only = true,
            "-F" | "--fixed-strings" => fixed_strings = true,
            "-." | "--hidden" => include_hidden = true,
            "--no-ignore" => no_ignore = true,
            "-n" | "--line-number" | "-H" | "-N" | "-I" => {}
            "-e" | "--regexp" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    patterns.push(p.clone());
                }
            }
            "-g" | "--glob" => {
                i += 1;
                if let Some(g) = args.get(i) {
                    glob_filters.push(g.clone());
                }
            }
            "-m" | "--max-count" => {
                i += 1;
                if let Some(m) = args.get(i).and_then(|s| s.parse().ok()) {
                    max_matches = m;
                }
            }
            flag if flag.starts_with('-') => {}
            other => {
                if patterns.is_empty() {
                    patterns.push(other.to_string());
                } else {
                    paths.push(PathBuf::from(other));
                }
            }
        }
        i += 1;
    }

    if patterns.is_empty() {
        bail!("rg: missing search pattern");
    }
    if paths.is_empty() {
        paths.push(PathBuf::from("."));
    }

    let resolved_roots: Vec<PathBuf> = paths
        .iter()
        .map(|p| fence.resolve_path(cwd, p, PathAccess::Read))
        .collect::<Result<_>>()?;

    let glob_patterns: Vec<glob::Pattern> = glob_filters
        .iter()
        .filter_map(|g| glob::Pattern::new(g).ok())
        .collect();

    let ac = if fixed_strings || patterns.len() > 1 {
        Some(
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(ignore_case)
                .build(&patterns)
                .context("failed building multi-pattern matcher")?,
        )
    } else {
        None
    };

    let regex = if ac.is_none() {
        Some(
            RegexBuilder::new(&patterns[0])
                .case_insensitive(ignore_case)
                .build()
                .with_context(|| format!("invalid regex '{}'", patterns[0]))?,
        )
    } else {
        None
    };

    let cache = WorkspaceCache::global();
    let out: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let total_emitted = AtomicUsize::new(0);
    let capped = AtomicBool::new(false);

    for root in &resolved_roots {
        if capped.load(Ordering::Relaxed) {
            break;
        }
        if root.is_dir() {
            cache.watch_root(root);
        }
        let mut builder = WalkBuilder::new(root);
        builder.hidden(!include_hidden).git_ignore(!no_ignore);

        let ac_ref = &ac;
        let regex_ref = &regex;
        let glob_ref = &glob_patterns;
        let out_ref = &out;
        let emitted_ref = &total_emitted;
        let capped_ref = &capped;

        builder.build_parallel().run(|| {
            Box::new(move |entry_res| {
                if capped_ref.load(Ordering::Relaxed) {
                    return WalkState::Quit;
                }
                let Ok(entry) = entry_res else {
                    return WalkState::Continue;
                };
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    return WalkState::Continue;
                }
                let path = entry.path();
                if !glob_ref.is_empty() {
                    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let rel_s = path.to_string_lossy();
                    if !glob_ref.iter().any(|g| g.matches(name) || g.matches(&rel_s)) {
                        return WalkState::Continue;
                    }
                }

                let Ok(bytes) = cache.read_bytes(path) else {
                    return WalkState::Continue;
                };
                // Skip binary files
                let probe = bytes.len().min(4096);
                if memchr::memchr(0, &bytes[..probe]).is_some() {
                    return WalkState::Continue;
                }
                // Whole-buffer SIMD pre-check skips non-matching files before line iteration
                if let Some(ref a) = ac_ref {
                    if !a.is_match(bytes.as_slice()) {
                        return WalkState::Continue;
                    }
                }
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    return WalkState::Continue;
                };
                if let Some(ref r) = regex_ref {
                    if !r.is_match(text) {
                        return WalkState::Continue;
                    }
                }

                let display_path = path
                    .strip_prefix(cwd)
                    .unwrap_or(path)
                    .to_string_lossy();

                let mut local_hits = Vec::new();
                let mut file_hits = 0usize;
                let mut hit_cap = false;
                for (line_idx, line) in text.lines().enumerate() {
                    let matched = if let Some(ref a) = ac_ref {
                        a.is_match(line)
                    } else if let Some(ref r) = regex_ref {
                        r.is_match(line)
                    } else {
                        false
                    };

                    if matched {
                        file_hits += 1;
                        if files_only {
                            local_hits.push(display_path.as_ref().to_owned());
                            break;
                        }
                        if !counts_only {
                            let prev = emitted_ref.fetch_add(1, Ordering::Relaxed);
                            if prev >= max_matches {
                                capped_ref.store(true, Ordering::Relaxed);
                                hit_cap = true;
                                break;
                            }
                            local_hits.push(format!("{display_path}:{}:{}", line_idx + 1, line));
                            if prev + 1 >= max_matches {
                                capped_ref.store(true, Ordering::Relaxed);
                                hit_cap = true;
                                break;
                            }
                        }
                    }
                }
                if counts_only && file_hits > 0 {
                    local_hits.push(format!("{display_path}:{file_hits}"));
                }
                if !local_hits.is_empty() {
                    out_ref.lock().extend(local_hits);
                }
                if hit_cap {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            })
        });
    }

    let mut collected = out.into_inner();
    if capped.load(Ordering::Relaxed) {
        collected.push(format!("[rg: reached cap of {max_matches} matches]"));
    }
    Ok(collected.join("\n"))
}

/// Built-in `fd` (fast gitignore-aware file finder).
pub fn builtin_fd(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut pattern: Option<String> = None;
    let mut search_path = PathBuf::from(".");
    let mut type_filter: Option<char> = None;
    let mut ext_filter: Option<String> = None;
    let mut include_hidden = false;
    let mut no_ignore = false;
    let mut max_depth: Option<usize> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-H" | "--hidden" => include_hidden = true,
            "-I" | "--no-ignore" => no_ignore = true,
            "-t" | "--type" => {
                i += 1;
                type_filter = args.get(i).and_then(|s| s.chars().next());
            }
            "-e" | "--extension" => {
                i += 1;
                ext_filter = args.get(i).map(|s| s.trim_start_matches('.').to_string());
            }
            "-d" | "--max-depth" => {
                i += 1;
                max_depth = args.get(i).and_then(|s| s.parse().ok());
            }
            f if f.starts_with('-') => {}
            other => {
                if pattern.is_none() {
                    if other == "."
                        || other.starts_with('/')
                        || other.starts_with('~')
                        || other.starts_with("./")
                        || other.starts_with("../")
                    {
                        search_path = PathBuf::from(other);
                    } else {
                        pattern = Some(other.to_string());
                    }
                } else {
                    search_path = PathBuf::from(other);
                }
            }
        }
        i += 1;
    }

    let root = fence.resolve_path(cwd, &search_path, PathAccess::Read)?;
    let re = match pattern {
        Some(ref p) => Some(
            RegexBuilder::new(p)
                .case_insensitive(true)
                .build()
                .with_context(|| format!("invalid fd regex '{p}'"))?,
        ),
        None => None,
    };

    let mut builder = WalkBuilder::new(&root);
    builder
        .hidden(!include_hidden)
        .git_ignore(!no_ignore)
        .max_depth(max_depth);

    const FD_CAP: usize = 2000;
    let out: Mutex<Vec<String>> = Mutex::new(Vec::new());
    let count = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);

    let root_ref = &root;
    let re_ref = &re;
    let ext_ref = &ext_filter;
    let out_ref = &out;
    let count_ref = &count;
    let trunc_ref = &truncated;

    builder.build_parallel().run(|| {
        Box::new(move |entry_res| {
            if trunc_ref.load(Ordering::Relaxed) {
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let p = entry.path();
            if p == root_ref {
                return WalkState::Continue;
            }
            let ft = entry.file_type();
            match type_filter {
                Some('f') if !ft.map(|t| t.is_file()).unwrap_or(false) => {
                    return WalkState::Continue;
                }
                Some('d') if !ft.map(|t| t.is_dir()).unwrap_or(false) => {
                    return WalkState::Continue;
                }
                _ => {}
            }
            if let Some(ref ext) = ext_ref {
                if p.extension().and_then(|e| e.to_str()) != Some(ext.as_str()) {
                    return WalkState::Continue;
                }
            }
            let rel = p.strip_prefix(root_ref).unwrap_or(p).to_string_lossy();
            if let Some(ref r) = re_ref {
                if !r.is_match(&rel) {
                    return WalkState::Continue;
                }
            }
            let prev = count_ref.fetch_add(1, Ordering::Relaxed);
            if prev >= FD_CAP {
                trunc_ref.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            out_ref.lock().push(rel.into_owned());
            if prev + 1 >= FD_CAP {
                trunc_ref.store(true, Ordering::Relaxed);
                WalkState::Quit
            } else {
                WalkState::Continue
            }
        })
    });

    let mut collected = out.into_inner();
    collected.sort();
    if truncated.load(Ordering::Relaxed) {
        collected.push("[fd: truncated at 2000 entries]".into());
    }
    Ok(collected.join("\n"))
}

/// Built-in `outline` — structural symbol extractor for Rust, TS/JS, Swift, Python, Go, and Luau.
pub fn builtin_outline(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    if args.is_empty() {
        bail!("outline: usage: outline <file> [file2 ...]");
    }
    let cache = WorkspaceCache::global();
    let mut out = Vec::new();

    for raw in args {
        let resolved = fence.resolve_path(cwd, Path::new(raw), PathAccess::Read)?;
        let bytes = cache
            .read_bytes(&resolved)
            .with_context(|| format!("outline: failed to read '{}'", resolved.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        out.push(format!("=== {} ({} lines) ===", raw, text.lines().count()));
        for (idx, line) in text.lines().enumerate() {
            if is_symbol_line(line, &ext) {
                out.push(format!("L{}: {}", idx + 1, line.trim_end()));
            }
        }
    }

    Ok(out.join("\n"))
}

fn is_symbol_line(line: &str, ext: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty() || t.starts_with("//") || t.starts_with("--") || t.starts_with('#') {
        return false;
    }
    match ext {
        "rs" => {
            t.starts_with("pub fn ")
                || t.starts_with("pub async fn ")
                || t.starts_with("fn ")
                || t.starts_with("async fn ")
                || t.starts_with("pub struct ")
                || t.starts_with("struct ")
                || t.starts_with("pub enum ")
                || t.starts_with("enum ")
                || t.starts_with("pub trait ")
                || t.starts_with("trait ")
                || t.starts_with("impl ")
                || t.starts_with("impl<")
                || t.starts_with("pub mod ")
                || t.starts_with("mod ")
        }
        "ts" | "tsx" | "js" | "jsx" => {
            t.starts_with("export ")
                || t.starts_with("function ")
                || t.starts_with("async function ")
                || t.starts_with("class ")
                || t.starts_with("interface ")
                || t.starts_with("type ")
        }
        "luau" | "lua" => {
            t.starts_with("function ")
                || t.starts_with("local function ")
                || t.starts_with("export type ")
                || t.starts_with("type ")
        }
        "swift" => {
            t.starts_with("func ")
                || t.starts_with("public func ")
                || t.starts_with("private func ")
                || t.starts_with("struct ")
                || t.starts_with("class ")
                || t.starts_with("enum ")
                || t.starts_with("protocol ")
                || t.starts_with("actor ")
                || t.starts_with("extension ")
        }
        "py" => t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class "),
        "go" => t.starts_with("func ") || t.starts_with("type "),
        _ => {
            t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("function ")
                || t.starts_with("class ")
                || t.starts_with("def ")
        }
    }
}

/// Built-in `slice` — extract line ranges from one or more files.
/// Accepts `file:10-40`, `file 10-40`, `file 10:40`, `file 10 40`, or `file --lines 10-40`.
pub fn builtin_slice(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    if args.is_empty() {
        bail!("slice: usage: slice <file[:start-end]> | slice <file> <start> <end>");
    }
    let specs = parse_slice_specs(args)?;
    let cache = WorkspaceCache::global();
    let mut out = Vec::new();

    for (file_part, range_opt) in specs {
        let resolved = fence.resolve_path(cwd, Path::new(&file_part), PathAccess::Read)?;
        let bytes = cache
            .read_bytes(&resolved)
            .with_context(|| format!("slice: failed to read '{}'", resolved.display()))?;
        let text = String::from_utf8_lossy(&bytes);
        let total_lines = count_lines_fast(&text);

        let (start, end) = match range_opt {
            Some((s, e_opt)) => {
                let s = s.max(1);
                let e = e_opt.unwrap_or(total_lines).min(total_lines);
                (s, e)
            }
            None => (1, total_lines),
        };

        out.push(format!("=== {file_part} L{start}-L{end} (of {total_lines}) ==="));
        if start <= end && total_lines > 0 {
            for (idx, line) in text
                .lines()
                .skip(start - 1)
                .take(end - start + 1)
                .enumerate()
            {
                out.push(format!("L{}: {line}", start + idx));
            }
        }
    }
    Ok(out.join("\n"))
}

type LineRange = (usize, Option<usize>);
type SliceSpec = (String, Option<LineRange>);

fn parse_line_range(s: &str) -> Option<LineRange> {
    if s.is_empty() {
        return None;
    }
    if let Some((a, b)) = s.split_once('-').or_else(|| s.split_once(':')) {
        if a.is_empty() || !a.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let start = a.parse::<usize>().ok()?;
        let end = if b.is_empty() {
            None
        } else if b.chars().all(|c| c.is_ascii_digit()) {
            Some(b.parse::<usize>().ok()?)
        } else {
            return None;
        };
        return Some((start, end));
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        let n = s.parse::<usize>().ok()?;
        return Some((n, Some(n)));
    }
    None
}

fn parse_slice_specs(args: &[String]) -> Result<Vec<SliceSpec>> {
    let mut specs: Vec<SliceSpec> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--lines" || arg == "-L" {
            let Some(range_str) = args.get(i + 1) else {
                bail!("slice: {arg} requires a line range (e.g. 10-40)");
            };
            let range = parse_line_range(range_str)
                .with_context(|| format!("slice: invalid line range '{range_str}'"))?;
            if let Some(last) = specs.last_mut() {
                last.1 = Some(range);
            } else {
                bail!("slice: {arg} must follow a file path");
            }
            i += 2;
            continue;
        }
        if let Some(range_str) = arg.strip_prefix("--lines=") {
            let range = parse_line_range(range_str)
                .with_context(|| format!("slice: invalid line range '{range_str}'"))?;
            if let Some(last) = specs.last_mut() {
                last.1 = Some(range);
            } else {
                bail!("slice: --lines must follow a file path");
            }
            i += 1;
            continue;
        }
        // Check `file:start-end` or `file:line`
        if let Some((f, r)) = arg.rsplit_once(':') {
            if !f.is_empty() && !r.is_empty() && r.chars().all(|c| c.is_ascii_digit() || c == '-') {
                if let Some(range) = parse_line_range(r) {
                    specs.push((f.to_string(), Some(range)));
                    i += 1;
                    continue;
                }
            }
        }
        // Treat as file path, then look ahead for standalone numeric/range tokens
        let file = arg.to_string();
        i += 1;
        if let Some(next) = args.get(i) {
            if next.chars().all(|c| c.is_ascii_digit()) && !next.is_empty() {
                let start = next.parse::<usize>().unwrap_or(1);
                if let Some(next2) = args.get(i + 1) {
                    if next2.chars().all(|c| c.is_ascii_digit()) && !next2.is_empty() {
                        let end = next2.parse::<usize>().unwrap_or(start);
                        specs.push((file, Some((start, Some(end)))));
                        i += 2;
                        continue;
                    }
                }
                specs.push((file, Some((start, Some(start)))));
                i += 1;
                continue;
            } else if (next.contains('-') || next.contains(':'))
                && next
                    .chars()
                    .all(|c| c.is_ascii_digit() || c == '-' || c == ':')
            {
                if let Some(range) = parse_line_range(next) {
                    specs.push((file, Some(range)));
                    i += 1;
                    continue;
                }
            }
        }
        specs.push((file, None));
    }
    Ok(specs)
}

fn count_lines_fast(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let bytes = s.as_bytes();
    let newlines = memchr::memchr_iter(b'\n', bytes).count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// Built-in `diff` — unified Myers diff between two files.
pub fn builtin_diff(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if files.len() < 2 {
        bail!("diff: usage: diff [-u] <file1> <file2>");
    }
    let p1 = fence.resolve_path(cwd, Path::new(files[0]), PathAccess::Read)?;
    let p2 = fence.resolve_path(cwd, Path::new(files[1]), PathAccess::Read)?;
    let cache = WorkspaceCache::global();
    let b1 = cache.read_bytes(&p1)?;
    let b2 = cache.read_bytes(&p2)?;
    let t1 = String::from_utf8_lossy(&b1);
    let t2 = String::from_utf8_lossy(&b2);

    let diff = TextDiff::from_lines(t1.as_ref(), t2.as_ref());
    let unified = diff
        .unified_diff()
        .header(files[0], files[1])
        .to_string();
    Ok(unified)
}
