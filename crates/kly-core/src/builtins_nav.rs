use crate::builtins_code::builtin_outline;
use crate::cache::WorkspaceCache;
use crate::root_fence::{PathAccess, RootFence};
use anyhow::{bail, Context, Result};
use ignore::{WalkBuilder, WalkState};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// Built-in `map` — one-shot repo/directory radar (branch, key files, extension breakdown, compact tree).
/// Replaces 3-5 sequential exploration calls with a single <4 KB overview in milliseconds.
pub fn builtin_map(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut target = PathBuf::from(".");
    let mut max_depth: usize = 3;
    let mut include_hidden = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--depth" | "--max-depth" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    max_depth = v.clamp(1, 6);
                }
            }
            "-H" | "--hidden" => include_hidden = true,
            f if f.starts_with('-') => {}
            other => target = PathBuf::from(other),
        }
        i += 1;
    }

    let root = fence.resolve_path(cwd, &target, PathAccess::Read)?;
    if !root.is_dir() {
        bail!("map: '{}' is not a directory", root.display());
    }

    let mut builder = WalkBuilder::new(&root);
    builder.hidden(!include_hidden).git_ignore(true);

    struct FileInfo {
        rel: PathBuf,
        is_dir: bool,
        bytes: u64,
    }

    let collected: Mutex<Vec<FileInfo>> = Mutex::new(Vec::new());
    let root_ref = &root;
    let col_ref = &collected;

    builder.build_parallel().run(|| {
        Box::new(move |entry_res| {
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            let p = entry.path();
            if p == root_ref {
                return WalkState::Continue;
            }
            let Ok(rel) = p.strip_prefix(root_ref) else {
                return WalkState::Continue;
            };
            let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
            let bytes = if is_dir {
                0
            } else {
                entry.metadata().map(|m| m.len()).unwrap_or(0)
            };
            col_ref.lock().push(FileInfo {
                rel: rel.to_path_buf(),
                is_dir,
                bytes,
            });
            WalkState::Continue
        })
    });

    let items = collected.into_inner();
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    let mut ext_stats: HashMap<String, (usize, u64)> = HashMap::new();
    let mut key_files: Vec<String> = Vec::new();
    let mut tree_entries: Vec<(String, bool)> = Vec::new();
    let mut collapsed_counts: BTreeMap<String, usize> = BTreeMap::new();

    for item in &items {
        let depth = item.rel.components().count();
        let rel_str = item.rel.to_string_lossy().into_owned();
        if !item.is_dir {
            total_files += 1;
            total_bytes += item.bytes;
            let ext = item
                .rel
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "(no-ext)".to_string());
            let entry = ext_stats.entry(ext).or_insert((0, 0));
            entry.0 += 1;
            entry.1 += item.bytes;

            if is_key_file(&item.rel) {
                key_files.push(rel_str.clone());
            }
        }

        if depth <= max_depth {
            tree_entries.push((rel_str, item.is_dir));
        } else if !item.is_dir {
            // Roll up deeper files under their max_depth ancestor directory
            let ancestor: PathBuf = item.rel.components().take(max_depth).collect();
            *collapsed_counts
                .entry(ancestor.to_string_lossy().into_owned())
                .or_insert(0) += 1;
        }
    }

    key_files.sort();
    key_files.truncate(16);
    tree_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut exts_sorted: Vec<(String, usize, u64)> = ext_stats
        .into_iter()
        .map(|(k, (c, b))| (k, c, b))
        .collect();
    exts_sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    exts_sorted.truncate(8);

    let mut out = Vec::new();
    let branch = read_git_head_branch(&root);
    let header_branch = branch
        .map(|b| format!(" | git:{b}"))
        .unwrap_or_default();
    out.push(format!(
        "=== map: {} ({} files, {}{}) ===",
        root.display(),
        total_files,
        format_bytes(total_bytes),
        header_branch
    ));

    if !exts_sorted.is_empty() {
        let lang_line = exts_sorted
            .iter()
            .map(|(ext, count, bytes)| format!("{ext}:{count}({})", format_bytes(*bytes)))
            .collect::<Vec<_>>()
            .join("  ");
        out.push(format!("langs: {lang_line}"));
    }

    if !key_files.is_empty() {
        out.push(format!("key: {}", key_files.join(", ")));
    }

    out.push(format!("--- tree (depth <= {max_depth}) ---"));
    const MAX_TREE_LINES: usize = 120;
    for (idx, (path, is_dir)) in tree_entries.iter().enumerate() {
        if idx >= MAX_TREE_LINES {
            out.push(format!(
                "... (+{} more entries; use `fd` or `map -d 2`)",
                tree_entries.len() - MAX_TREE_LINES
            ));
            break;
        }
        let depth = path.matches('/').count();
        let indent = "  ".repeat(depth);
        let name = path.rsplit('/').next().unwrap_or(path);
        if *is_dir {
            if let Some(extra) = collapsed_counts.get(path) {
                out.push(format!("{indent}{name}/ (+{extra} nested files)"));
            } else {
                out.push(format!("{indent}{name}/"));
            }
        } else {
            out.push(format!("{indent}{name}"));
        }
    }

    Ok(out.join("\n"))
}

fn is_key_file(rel: &Path) -> bool {
    let name = rel.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let depth = rel.components().count();
    if depth <= 2
        && matches!(
            name,
            "Cargo.toml"
                | "package.json"
                | "pyproject.toml"
                | "go.mod"
                | "default.project.json"
                | "README.md"
                | "AGENTS.md"
                | "Makefile"
                | "plugin.json"
        )
    {
        return true;
    }
    depth <= 3
        && matches!(
            name,
            "main.rs" | "lib.rs" | "index.ts" | "main.ts" | "main.go" | "main.py"
        )
}

fn read_git_head_branch(start: &Path) -> Option<String> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let head = dir.join(".git/HEAD");
        if head.is_file() {
            let content = std::fs::read_to_string(head).ok()?;
            let trimmed = content.trim();
            if let Some(r) = trimmed.strip_prefix("ref: refs/heads/") {
                return Some(r.to_string());
            }
            return Some(trimmed.chars().take(8).collect());
        }
        cur = dir.parent();
    }
    None
}

/// Built-in `sym` — extract the full body of a named symbol (function, struct, enum, class, impl)
/// with line numbers, cutting read tokens by 70-90% compared to reading whole files.
pub fn builtin_sym(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    if positional.len() < 2 {
        bail!("sym: usage: sym <file> <symbol>");
    }

    // Forgiving argument order: accept `<file> <symbol>` or `<symbol> <file>`
    let p0 = fence.resolve_path(cwd, Path::new(positional[0]), PathAccess::Read);
    let (file_raw, resolved, symbol) = match p0 {
        Ok(ref path) if path.is_file() => (positional[0].as_str(), path.clone(), positional[1].as_str()),
        _ => {
            let p1 = fence.resolve_path(cwd, Path::new(positional[1]), PathAccess::Read)?;
            if p1.is_file() {
                (positional[1].as_str(), p1, positional[0].as_str())
            } else {
                bail!(
                    "sym: neither '{}' nor '{}' is a readable file",
                    positional[0],
                    positional[1]
                );
            }
        }
    };

    let bytes = WorkspaceCache::global()
        .read_bytes(&resolved)
        .with_context(|| format!("sym: failed to read '{}'", resolved.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let ext = resolved
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let matches: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(idx, line)| {
            if line_declares_symbol(line, symbol, &ext) {
                Some(idx)
            } else {
                None
            }
        })
        .collect();

    if matches.is_empty() {
        let hint = builtin_outline(&[file_raw.to_string()], cwd, fence).unwrap_or_default();
        return Ok(format!(
            "sym: symbol '{symbol}' not found in {file_raw}.\n{hint}"
        ));
    }

    const MAX_SYM_LINES: usize = 250;
    let mut out = Vec::new();
    for start_idx in matches {
        let end_idx = find_symbol_end(&lines, start_idx, &ext);
        let capped_end = end_idx.min(start_idx + MAX_SYM_LINES - 1);
        out.push(format!(
            "=== {file_raw}::{symbol} L{}-L{} ===",
            start_idx + 1,
            end_idx + 1
        ));
        for (i, line) in lines.iter().enumerate().take(capped_end + 1).skip(start_idx) {
            out.push(format!("L{}: {line}", i + 1));
        }
        if capped_end < end_idx {
            out.push(format!(
                "[sym: truncated at {MAX_SYM_LINES} lines; full range is L{}-L{}; use `slice {file_raw}:{}-{}`]",
                start_idx + 1,
                end_idx + 1,
                capped_end + 2,
                end_idx + 1
            ));
        }
    }

    Ok(out.join("\n"))
}

fn line_declares_symbol(line: &str, symbol: &str, ext: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty() || t.starts_with("//") || t.starts_with("--") || t.starts_with('#') {
        return false;
    }
    let has_decl_kw = match ext {
        "rs" => {
            t.contains("fn ")
                || t.contains("struct ")
                || t.contains("enum ")
                || t.contains("trait ")
                || t.starts_with("impl ")
                || t.starts_with("impl<")
                || t.contains("mod ")
                || t.contains("type ")
        }
        "ts" | "tsx" | "js" | "jsx" => {
            t.contains("function ")
                || t.contains("class ")
                || t.contains("interface ")
                || t.contains("type ")
                || t.contains("const ")
                || t.contains("export ")
        }
        "py" => t.starts_with("def ") || t.starts_with("async def ") || t.starts_with("class "),
        "luau" | "lua" => {
            t.starts_with("function ")
                || t.starts_with("local function ")
                || t.starts_with("export type ")
                || t.starts_with("type ")
        }
        "go" => t.starts_with("func ") || t.starts_with("type "),
        "swift" => {
            t.contains("func ")
                || t.contains("struct ")
                || t.contains("class ")
                || t.contains("enum ")
                || t.contains("protocol ")
                || t.contains("actor ")
        }
        _ => true,
    };
    if !has_decl_kw {
        return false;
    }
    contains_ident(t, symbol)
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = ident.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    let is_ident_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let left_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let right_ok =
                i + needle.len() == bytes.len() || !is_ident_char(bytes[i + needle.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn find_symbol_end(lines: &[&str], start_idx: usize, ext: &str) -> usize {
    match ext {
        "py" => {
            let base_indent = lines[start_idx].len() - lines[start_idx].trim_start().len();
            let mut last_non_empty = start_idx;
            for (idx, line) in lines.iter().enumerate().skip(start_idx + 1) {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let indent = line.len() - line.trim_start().len();
                if indent <= base_indent {
                    return last_non_empty;
                }
                last_non_empty = idx;
            }
            last_non_empty
        }
        "luau" | "lua" => {
            let mut depth = 0i32;
            for (idx, line) in lines.iter().enumerate().skip(start_idx) {
                let code = line.split("--").next().unwrap_or("");
                for tok in code.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
                    match tok {
                        "function" | "if" | "for" | "while" | "do" => depth += 1,
                        "end" => depth -= 1,
                        _ => {}
                    }
                }
                if idx > start_idx && depth <= 0 {
                    return idx;
                }
            }
            lines.len().saturating_sub(1)
        }
        _ => {
            let mut brace_depth = 0i32;
            let mut seen_open = false;
            for (idx, line) in lines.iter().enumerate().skip(start_idx) {
                let mut in_str = false;
                let mut quote = b'"';
                let mut escaped = false;
                let bytes = line.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    let b = bytes[i];
                    if in_str {
                        if escaped {
                            escaped = false;
                        } else if b == b'\\' {
                            escaped = true;
                        } else if b == quote {
                            in_str = false;
                        }
                        i += 1;
                        continue;
                    }
                    if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                        break;
                    }
                    if b == b'"' {
                        in_str = true;
                        quote = b;
                    } else if b == b'\'' {
                        // Distinguish char literals (`'a'`, `'\n'`) from Rust lifetimes (`'static`, `'a`)
                        let is_char_lit = (bytes.get(i + 2) == Some(&b'\'')
                            && bytes.get(i + 1) != Some(&b'\\'))
                            || (bytes.get(i + 1) == Some(&b'\\')
                                && bytes.get(i + 3) == Some(&b'\''));
                        if is_char_lit {
                            in_str = true;
                            quote = b;
                        }
                    } else if b == b'{' {
                        brace_depth += 1;
                        seen_open = true;
                    } else if b == b'}' {
                        brace_depth -= 1;
                    }
                    i += 1;
                }
                if seen_open && brace_depth <= 0 {
                    return idx;
                }
                // One-line declaration ending with `;` (e.g. `pub type Foo = ...;` or `struct Unit;`)
                if !seen_open && line.trim_end().ends_with(';') {
                    return idx;
                }
            }
            lines.len().saturating_sub(1)
        }
    }
}

/// Built-in `du` — fast parallel directory size summary sorted descending.
pub fn builtin_du(args: &[String], cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut target = PathBuf::from(".");
    let mut max_depth: usize = 1;
    let mut top_n: usize = 25;
    let mut include_all = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-d" | "--depth" | "--max-depth" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    max_depth = v.clamp(1, 6);
                }
            }
            "-n" | "--top" => {
                i += 1;
                if let Some(v) = args.get(i).and_then(|s| s.parse::<usize>().ok()) {
                    top_n = v.clamp(1, 200);
                }
            }
            "-a" | "--all" => include_all = true,
            f if f.starts_with('-') => {}
            other => target = PathBuf::from(other),
        }
        i += 1;
    }

    let root = fence.resolve_path(cwd, &target, PathAccess::Read)?;
    let mut builder = WalkBuilder::new(&root);
    builder.hidden(!include_all).git_ignore(!include_all);

    let buckets: Mutex<HashMap<String, (u64, usize)>> = Mutex::new(HashMap::new());
    let root_ref = &root;
    let buckets_ref = &buckets;

    builder.build_parallel().run(|| {
        Box::new(move |entry_res| {
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                return WalkState::Continue;
            }
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            let Ok(rel) = entry.path().strip_prefix(root_ref) else {
                return WalkState::Continue;
            };
            let bucket: String = if rel.components().count() <= max_depth {
                rel.to_string_lossy().into_owned()
            } else {
                let prefix: PathBuf = rel.components().take(max_depth).collect();
                format!("{}/", prefix.to_string_lossy())
            };
            let mut map = buckets_ref.lock();
            let e = map.entry(bucket).or_insert((0, 0));
            e.0 += size;
            e.1 += 1;
            WalkState::Continue
        })
    });

    let mut rows: Vec<(String, u64, usize)> = buckets
        .into_inner()
        .into_iter()
        .map(|(k, (b, c))| (k, b, c))
        .collect();
    let total_bytes: u64 = rows.iter().map(|r| r.1).sum();
    let total_files: usize = rows.iter().map(|r| r.2).sum();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut out = Vec::new();
    out.push(format!(
        "=== du: {} ({} across {} files) ===",
        root.display(),
        format_bytes(total_bytes),
        total_files
    ));
    for (name, bytes, files) in rows.iter().take(top_n) {
        out.push(format!("{:>9}  {:>5}f  {name}", format_bytes(*bytes), files));
    }
    if rows.len() > top_n {
        out.push(format!("... (+{} smaller entries)", rows.len() - top_n));
    }
    Ok(out.join("\n"))
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1}GB", b / GB)
    } else if b >= MB {
        format!("{:.1}MB", b / MB)
    } else if b >= KB {
        format!("{:.1}KB", b / KB)
    } else {
        format!("{bytes}B")
    }
}
