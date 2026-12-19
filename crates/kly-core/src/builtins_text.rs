use crate::cache::WorkspaceCache;
use crate::root_fence::{PathAccess, RootFence};
use anyhow::{bail, Context, Result};
use kly_distill::{compact_build_output, fetch_url, FetchOptions};
use regex::Regex;
use serde_json::Value;
use std::path::Path;

/// Built-in `jq` — in-process JSON/NDJSON query engine supporting pipes, `[...]`, `{...}`,
/// `select(...)`, `map(...)`, `//`, comparisons, negative indices, slices, and common functions.
pub fn builtin_jq(args: &[String], stdin: &str, cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut raw_output = false;
    let mut compact = false;
    let mut slurp = false;
    let mut positional: Vec<&String> = Vec::new();
    for a in args {
        match a.as_str() {
            "-r" | "--raw-output" => raw_output = true,
            "-c" | "--compact-output" => compact = true,
            "-s" | "--slurp" => slurp = true,
            f if f.starts_with('-') => {}
            _ => positional.push(a),
        }
    }

    let filter = positional.first().map(|s| s.as_str()).unwrap_or(".");
    let raw_input: String = if let Some(file_arg) = positional.get(1) {
        let p = fence.resolve_path(cwd, Path::new(file_arg.as_str()), PathAccess::Read)?;
        let bytes = WorkspaceCache::global().read_bytes(&p)?;
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        stdin.to_string()
    };

    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }

    let parsed: Vec<Value> = serde_json::Deserializer::from_str(trimmed)
        .into_iter::<Value>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .context("jq: invalid JSON input")?;

    let roots = if slurp {
        vec![Value::Array(parsed)]
    } else {
        parsed
    };

    let mut out_values = Vec::with_capacity(roots.len());
    for root in roots {
        eval_jq_expr(root, filter.trim(), &mut out_values)?;
    }

    let mut lines = Vec::with_capacity(out_values.len());
    for v in out_values {
        if raw_output {
            if let Value::String(s) = v {
                lines.push(s);
                continue;
            }
        }
        let s = if compact {
            serde_json::to_string(&v)?
        } else {
            serde_json::to_string_pretty(&v)?
        };
        lines.push(s);
    }
    Ok(lines.join("\n"))
}

fn split_top_level(s: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            _ if c == sep && depth_paren == 0 && depth_bracket == 0 && depth_brace == 0 => {
                // Do not split `||` when looking for `|`
                if sep == '|' && (bytes.get(i + 1) == Some(&b'|') || (i > 0 && bytes[i - 1] == b'|')) {
                    i += 1;
                    continue;
                }
                parts.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(s[start..].trim());
    parts
}

fn find_top_level_op<'a>(s: &'a str, op: &str) -> Option<(&'a str, &'a str)> {
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut depth_brace = 0usize;
    let mut in_str = false;
    let mut escaped = false;
    let bytes = s.as_bytes();
    let op_bytes = op.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if in_str {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' => depth_paren += 1,
            ')' => depth_paren = depth_paren.saturating_sub(1),
            '[' => depth_bracket += 1,
            ']' => depth_bracket = depth_bracket.saturating_sub(1),
            '{' => depth_brace += 1,
            '}' => depth_brace = depth_brace.saturating_sub(1),
            _ if depth_paren == 0
                && depth_bracket == 0
                && depth_brace == 0
                && bytes[i..].starts_with(op_bytes) =>
            {
                // Avoid matching `=` inside `==`/`!=`/`<=`/`>=`
                if (op == "<" || op == ">") && bytes.get(i + 1) == Some(&b'=') {
                    i += 1;
                    continue;
                }
                return Some((s[..i].trim(), s[i + op.len()..].trim()));
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_truthy(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Bool(false))
}

fn eval_jq_expr(val: Value, expr: &str, out: &mut Vec<Value>) -> Result<()> {
    let expr = expr.trim();
    if expr.is_empty() || expr == "." {
        out.push(val);
        return Ok(());
    }

    // 1. Top-level pipe `a | b`
    let stages = split_top_level(expr, '|');
    if stages.len() > 1 {
        let mut cur = vec![val];
        for st in stages {
            if st.is_empty() {
                continue;
            }
            let mut next = Vec::with_capacity(cur.len());
            for item in cur {
                eval_jq_expr(item, st, &mut next)?;
            }
            cur = next;
        }
        out.extend(cur);
        return Ok(());
    }

    // 2. Top-level comma `a, b`
    let comma_parts = split_top_level(expr, ',');
    if comma_parts.len() > 1 {
        for part in comma_parts {
            if !part.is_empty() {
                eval_jq_expr(val.clone(), part, out)?;
            }
        }
        return Ok(());
    }

    // 3. Alternative operator `a // b`
    if let Some((lhs, rhs)) = find_top_level_op(expr, "//") {
        let mut lvals = Vec::new();
        eval_jq_expr(val.clone(), lhs, &mut lvals)?;
        let non_falsy: Vec<Value> = lvals.into_iter().filter(is_truthy).collect();
        if !non_falsy.is_empty() {
            out.extend(non_falsy);
        } else {
            eval_jq_expr(val, rhs, out)?;
        }
        return Ok(());
    }

    // 4. Boolean `and` / `or` and comparisons
    for op in [" or ", " and ", "==", "!=", "<=", ">=", "<", ">"] {
        if let Some((lhs, rhs)) = find_top_level_op(expr, op) {
            let mut lv = Vec::new();
            let mut rv = Vec::new();
            eval_jq_expr(val.clone(), lhs, &mut lv)?;
            eval_jq_expr(val, rhs, &mut rv)?;
            let l = lv.into_iter().next().unwrap_or(Value::Null);
            let r = rv.into_iter().next().unwrap_or(Value::Null);
            let res = match op {
                " or " => is_truthy(&l) || is_truthy(&r),
                " and " => is_truthy(&l) && is_truthy(&r),
                "==" => l == r,
                "!=" => l != r,
                "<" => cmp_json(&l, &r).is_some_and(|o| o.is_lt()),
                "<=" => cmp_json(&l, &r).is_some_and(|o| o.is_le()),
                ">" => cmp_json(&l, &r).is_some_and(|o| o.is_gt()),
                ">=" => cmp_json(&l, &r).is_some_and(|o| o.is_ge()),
                _ => false,
            };
            out.push(Value::Bool(res));
            return Ok(());
        }
    }

    // 5. Parenthesized expression
    if expr.starts_with('(') && expr.ends_with(')') {
        return eval_jq_expr(val, &expr[1..expr.len() - 1], out);
    }

    // 6. Array construction `[ expr ]`
    if expr.starts_with('[') && expr.ends_with(']') {
        let inner = expr[1..expr.len() - 1].trim();
        let mut items = Vec::new();
        if !inner.is_empty() {
            eval_jq_expr(val, inner, &mut items)?;
        }
        out.push(Value::Array(items));
        return Ok(());
    }

    // 7. Object construction `{ k: expr, shorthand }`
    if expr.starts_with('{') && expr.ends_with('}') {
        let inner = expr[1..expr.len() - 1].trim();
        let mut map = serde_json::Map::new();
        if !inner.is_empty() {
            for field in split_top_level(inner, ',') {
                if field.is_empty() {
                    continue;
                }
                if let Some((k_raw, v_expr)) = find_top_level_op(field, ":") {
                    let key = k_raw.trim().trim_matches('"').to_string();
                    let mut v_out = Vec::new();
                    eval_jq_expr(val.clone(), v_expr, &mut v_out)?;
                    map.insert(key, v_out.into_iter().next().unwrap_or(Value::Null));
                } else {
                    let key = field.trim().trim_matches('"').to_string();
                    let v = match &val {
                        Value::Object(m) => m.get(&key).cloned().unwrap_or(Value::Null),
                        _ => Value::Null,
                    };
                    map.insert(key, v);
                }
            }
        }
        out.push(Value::Object(map));
        return Ok(());
    }

    // 8. Literals
    if expr == "null" {
        out.push(Value::Null);
        return Ok(());
    }
    if expr == "true" {
        out.push(Value::Bool(true));
        return Ok(());
    }
    if expr == "false" {
        out.push(Value::Bool(false));
        return Ok(());
    }
    if expr.starts_with('"') && expr.ends_with('"') && expr.len() >= 2 {
        let parsed: Value = serde_json::from_str(expr)
            .with_context(|| format!("jq: invalid string literal {expr}"))?;
        out.push(parsed);
        return Ok(());
    }
    if let Ok(n) = expr.parse::<i64>() {
        out.push(Value::from(n));
        return Ok(());
    }
    if let Ok(f) = expr.parse::<f64>() {
        if let Some(num) = serde_json::Number::from_f64(f) {
            out.push(Value::Number(num));
            return Ok(());
        }
    }

    // 9. Parameterized built-in functions
    if let Some(inner) = expr.strip_prefix("select(").and_then(|s| s.strip_suffix(')')) {
        let mut pred = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut pred)?;
        if pred.iter().any(is_truthy) {
            out.push(val);
        }
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("map(").and_then(|s| s.strip_suffix(')')) {
        let mut mapped = Vec::new();
        match val {
            Value::Array(arr) => {
                for item in arr {
                    eval_jq_expr(item, inner, &mut mapped)?;
                }
            }
            Value::Object(map) => {
                for (_, item) in map {
                    eval_jq_expr(item, inner, &mut mapped)?;
                }
            }
            _ => {}
        }
        out.push(Value::Array(mapped));
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("has(").and_then(|s| s.strip_suffix(')')) {
        let mut key_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut key_vals)?;
        let res = match (&val, key_vals.first()) {
            (Value::Object(m), Some(Value::String(k))) => m.contains_key(k),
            (Value::Array(a), Some(Value::Number(n))) => {
                n.as_u64().is_some_and(|idx| (idx as usize) < a.len())
            }
            _ => false,
        };
        out.push(Value::Bool(res));
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("contains(").and_then(|s| s.strip_suffix(')')) {
        let mut needle_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut needle_vals)?;
        let res = match (&val, needle_vals.first()) {
            (Value::String(hay), Some(Value::String(needle))) => hay.contains(needle.as_str()),
            (Value::Array(hay), Some(Value::Array(needles))) => {
                needles.iter().all(|n| hay.contains(n))
            }
            (Value::Array(hay), Some(needle)) => hay.contains(needle),
            _ => false,
        };
        out.push(Value::Bool(res));
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("split(").and_then(|s| s.strip_suffix(')')) {
        let mut sep_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut sep_vals)?;
        if let (Value::String(s), Some(Value::String(sep))) = (&val, sep_vals.first()) {
            let parts: Vec<Value> = s.split(sep.as_str()).map(|p| Value::String(p.into())).collect();
            out.push(Value::Array(parts));
        } else {
            out.push(Value::Null);
        }
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("join(").and_then(|s| s.strip_suffix(')')) {
        let mut sep_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut sep_vals)?;
        if let (Value::Array(arr), Some(Value::String(sep))) = (&val, sep_vals.first()) {
            let joined = arr
                .iter()
                .filter_map(|item| match item {
                    Value::Null => None,
                    Value::String(s) => Some(s.clone()),
                    other => Some(other.to_string()),
                })
                .collect::<Vec<_>>()
                .join(sep.as_str());
            out.push(Value::String(joined));
        } else {
            out.push(Value::Null);
        }
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("startswith(").and_then(|s| s.strip_suffix(')')) {
        let mut pref_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut pref_vals)?;
        let res = matches!((&val, pref_vals.first()), (Value::String(s), Some(Value::String(p))) if s.starts_with(p.as_str()));
        out.push(Value::Bool(res));
        return Ok(());
    }
    if let Some(inner) = expr.strip_prefix("endswith(").and_then(|s| s.strip_suffix(')')) {
        let mut suf_vals = Vec::new();
        eval_jq_expr(val.clone(), inner, &mut suf_vals)?;
        let res = matches!((&val, suf_vals.first()), (Value::String(s), Some(Value::String(p))) if s.ends_with(p.as_str()));
        out.push(Value::Bool(res));
        return Ok(());
    }

    // 10. Zero-arg built-in functions
    match expr {
        "keys" | "keys_unsorted" => {
            match val {
                Value::Object(map) => {
                    let mut ks: Vec<Value> =
                        map.into_iter().map(|(k, _)| Value::String(k)).collect();
                    if expr == "keys" {
                        ks.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
                    }
                    out.push(Value::Array(ks));
                }
                Value::Array(arr) => {
                    let ks: Vec<Value> = (0..arr.len()).map(Value::from).collect();
                    out.push(Value::Array(ks));
                }
                _ => out.push(Value::Null),
            }
            return Ok(());
        }
        "values" => {
            if !val.is_null() {
                out.push(val);
            }
            return Ok(());
        }
        "add" => {
            if let Value::Array(arr) = val {
                if arr.is_empty() {
                    out.push(Value::Null);
                } else if arr.iter().all(|v| v.is_number()) {
                    let sum_i: Option<i64> = arr.iter().try_fold(0i64, |acc, v| acc.checked_add(v.as_i64()?));
                    if let Some(si) = sum_i {
                        out.push(Value::from(si));
                    } else {
                        let sum_f: f64 = arr.iter().filter_map(|v| v.as_f64()).sum();
                        out.push(
                            serde_json::Number::from_f64(sum_f)
                                .map(Value::Number)
                                .unwrap_or(Value::Null),
                        );
                    }
                } else if arr.iter().all(|v| v.is_string()) {
                    let s: String = arr.iter().filter_map(|v| v.as_str()).collect();
                    out.push(Value::String(s));
                } else if arr.iter().all(|v| v.is_array()) {
                    let mut merged = Vec::new();
                    for item in arr {
                        if let Value::Array(sub) = item {
                            merged.extend(sub);
                        }
                    }
                    out.push(Value::Array(merged));
                } else {
                    out.push(Value::Null);
                }
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "empty" => return Ok(()),
        "not" => {
            out.push(Value::Bool(!is_truthy(&val)));
            return Ok(());
        }
        "length" => {
            let n = match &val {
                Value::Array(a) => a.len(),
                Value::Object(m) => m.len(),
                Value::String(s) => s.chars().count(),
                Value::Null => 0,
                _ => 1,
            };
            out.push(Value::from(n));
            return Ok(());
        }
        "type" => {
            let t = match &val {
                Value::Null => "null",
                Value::Bool(_) => "boolean",
                Value::Number(_) => "number",
                Value::String(_) => "string",
                Value::Array(_) => "array",
                Value::Object(_) => "object",
            };
            out.push(Value::String(t.into()));
            return Ok(());
        }
        "first" => {
            if let Value::Array(mut a) = val {
                out.push(if a.is_empty() { Value::Null } else { a.remove(0) });
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "last" => {
            if let Value::Array(mut a) = val {
                out.push(a.pop().unwrap_or(Value::Null));
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "reverse" => {
            if let Value::Array(mut a) = val {
                a.reverse();
                out.push(Value::Array(a));
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "sort" => {
            if let Value::Array(mut a) = val {
                a.sort_by(|x, y| cmp_json(x, y).unwrap_or(std::cmp::Ordering::Equal));
                out.push(Value::Array(a));
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "unique" => {
            if let Value::Array(a) = val {
                let mut seen = Vec::new();
                for item in a {
                    if !seen.contains(&item) {
                        seen.push(item);
                    }
                }
                out.push(Value::Array(seen));
            } else {
                out.push(val);
            }
            return Ok(());
        }
        "tostring" => {
            let s = match val {
                Value::String(s) => s,
                other => serde_json::to_string(&other)?,
            };
            out.push(Value::String(s));
            return Ok(());
        }
        "tonumber" => {
            match val {
                Value::Number(n) => out.push(Value::Number(n)),
                Value::String(s) => {
                    if let Ok(i) = s.trim().parse::<i64>() {
                        out.push(Value::from(i));
                    } else if let Ok(f) = s.trim().parse::<f64>() {
                        out.push(
                            serde_json::Number::from_f64(f)
                                .map(Value::Number)
                                .unwrap_or(Value::Null),
                        );
                    } else {
                        bail!("jq: cannot convert '{s}' to number");
                    }
                }
                _ => out.push(Value::Null),
            }
            return Ok(());
        }
        _ => {}
    }

    // 11. Path traversal starting with `.`
    if !expr.starts_with('.') {
        bail!("jq: unsupported filter expression '{expr}'");
    }

    let mut cur = vec![val];
    let mut rest = &expr[1..];
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('?') {
            rest = after.strip_prefix('.').unwrap_or(after);
            continue;
        }
        if let Some(after) = rest.strip_prefix("[]") {
            let mut next = Vec::new();
            for item in cur {
                match item {
                    Value::Array(arr) => next.extend(arr),
                    Value::Object(map) => next.extend(map.into_values()),
                    _ => {}
                }
            }
            cur = next;
            let after = after.strip_prefix('?').unwrap_or(after);
            rest = after.strip_prefix('.').unwrap_or(after);
        } else if rest.starts_with('[') {
            let end = rest.find(']').context("jq: unclosed '['")?;
            let idx_str = rest[1..end].trim();
            if idx_str.starts_with('"') && idx_str.ends_with('"') && idx_str.len() >= 2 {
                let key = &idx_str[1..idx_str.len() - 1];
                cur = cur
                    .into_iter()
                    .map(|item| match item {
                        Value::Object(mut map) => map.remove(key).unwrap_or(Value::Null),
                        _ => Value::Null,
                    })
                    .collect();
            } else if let Some((a, b)) = idx_str.split_once(':') {
                let start_opt = a.trim().parse::<isize>().ok();
                let end_opt = b.trim().parse::<isize>().ok();
                cur = cur
                    .into_iter()
                    .map(|item| match item {
                        Value::Array(arr) => {
                            let len = arr.len() as isize;
                            let s = start_opt
                                .map(|n| if n < 0 { (len + n).max(0) } else { n.min(len) })
                                .unwrap_or(0) as usize;
                            let e = end_opt
                                .map(|n| if n < 0 { (len + n).max(0) } else { n.min(len) })
                                .unwrap_or(len) as usize;
                            if s <= e {
                                Value::Array(arr[s..e].to_vec())
                            } else {
                                Value::Array(Vec::new())
                            }
                        }
                        _ => Value::Null,
                    })
                    .collect();
            } else {
                let idx: isize = idx_str
                    .parse()
                    .with_context(|| format!("jq: invalid array index '{idx_str}'"))?;
                cur = cur
                    .into_iter()
                    .map(|item| match item {
                        Value::Array(mut arr) => {
                            let resolved = if idx < 0 {
                                arr.len() as isize + idx
                            } else {
                                idx
                            };
                            if resolved >= 0 && (resolved as usize) < arr.len() {
                                arr.swap_remove(resolved as usize)
                            } else {
                                Value::Null
                            }
                        }
                        _ => Value::Null,
                    })
                    .collect();
            }
            let after = &rest[end + 1..];
            let after = after.strip_prefix('?').unwrap_or(after);
            rest = after.strip_prefix('.').unwrap_or(after);
        } else {
            let end = rest.find(['.', '[', '?']).unwrap_or(rest.len());
            let key = rest[..end].trim_matches('"');
            cur = cur
                .into_iter()
                .map(|item| match item {
                    Value::Object(mut map) => map.remove(key).unwrap_or(Value::Null),
                    _ => Value::Null,
                })
                .collect();
            let after = &rest[end..];
            let after = after.strip_prefix('?').unwrap_or(after);
            rest = after.strip_prefix('.').unwrap_or(after);
        }
    }
    out.extend(cur);
    Ok(())
}

fn cmp_json(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64()?.partial_cmp(&y.as_f64()?),
        (Value::String(x), Value::String(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Null, Value::Null) => Some(std::cmp::Ordering::Equal),
        _ => None,
    }
}

/// Built-in `sed` — supports `s/pat/rep/[g]` and `-n 'A,Bp'`.
pub fn builtin_sed(args: &[String], stdin: &str, cwd: &Path, fence: &RootFence) -> Result<String> {
    let mut quiet = false;
    let mut script: Option<String> = None;
    let mut files: Vec<&String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-n" => quiet = true,
            "-e" => {
                i += 1;
                script = args.get(i).cloned();
            }
            f if f.starts_with('-') => {}
            _ => {
                if script.is_none() {
                    script = Some(args[i].clone());
                } else {
                    files.push(&args[i]);
                }
            }
        }
        i += 1;
    }

    let script = script.context("sed: missing expression")?;
    let input = read_input_or_files(stdin, &files, cwd, fence)?;

    if quiet && script.ends_with('p') {
        let range = &script[..script.len() - 1];
        let (start, end) = if let Some((a, b)) = range.split_once(',') {
            (a.parse::<usize>().unwrap_or(1), b.parse::<usize>().unwrap_or(usize::MAX))
        } else {
            let n = range.parse::<usize>().unwrap_or(1);
            (n, n)
        };
        let out: Vec<&str> = input
            .lines()
            .enumerate()
            .filter_map(|(idx, l)| {
                let ln = idx + 1;
                (ln >= start && ln <= end).then_some(l)
            })
            .collect();
        return Ok(out.join("\n"));
    }

    if let Some(rest) = script.strip_prefix('s') {
        let delim = rest.chars().next().context("sed: invalid s command")?;
        let parts: Vec<&str> = rest[delim.len_utf8()..].split(delim).collect();
        if parts.len() < 2 {
            bail!("sed: malformed substitution '{script}'");
        }
        let pat = parts[0];
        let rep = parts[1];
        let global = parts.get(2).map(|f| f.contains('g')).unwrap_or(false);
        let re = Regex::new(pat).with_context(|| format!("sed: invalid regex '{pat}'"))?;
        let out: Vec<String> = input
            .lines()
            .map(|l| {
                if global {
                    re.replace_all(l, rep).into_owned()
                } else {
                    re.replace(l, rep).into_owned()
                }
            })
            .collect();
        return Ok(out.join("\n"));
    }

    bail!("sed: unsupported script '{script}'")
}

/// Built-in `compact` — trims noisy Cargo/Bun/Xcode build output and ANSI escapes.
pub fn builtin_compact(args: &[String], stdin: &str, cwd: &Path, fence: &RootFence) -> Result<String> {
    let files: Vec<&String> = args.iter().filter(|a| !a.starts_with('-')).collect();
    let input = read_input_or_files(stdin, &files, cwd, fence)?;
    Ok(compact_build_output(&input))
}

/// Built-in `fetch` — two-step SSRF-safe web distiller with local disk cache.
pub async fn builtin_fetch(args: &[String]) -> Result<String> {
    let mut url: Option<String> = None;
    let mut query: Option<String> = None;
    let mut section: Option<String> = None;
    let mut find: Option<String> = None;
    let mut lines: Option<(usize, usize)> = None;
    let mut fresh = false;
    let mut max_bytes = 8_800usize;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--fresh" => fresh = true,
            "--query" => {
                i += 1;
                query = args.get(i).cloned();
            }
            "--section" => {
                i += 1;
                section = args.get(i).cloned();
            }
            "--find" => {
                i += 1;
                find = args.get(i).cloned();
            }
            "--lines" => {
                i += 1;
                if let Some(spec) = args.get(i) {
                    if let Some((a, b)) = spec.split_once('-') {
                        let s = a.parse::<usize>().unwrap_or(1);
                        let e = b.parse::<usize>().unwrap_or(s + 80);
                        lines = Some((s, e));
                    }
                }
            }
            "--max-bytes" => {
                i += 1;
                if let Some(n) = args.get(i).and_then(|s| s.parse().ok()) {
                    max_bytes = n;
                }
            }
            f if f.starts_with('-') => {}
            other => {
                if url.is_none() {
                    url = Some(other.to_string());
                }
            }
        }
        i += 1;
    }

    let url = url.context("fetch: usage: fetch <url> [--query Q | --section S | --find F | --lines A-B | --fresh]")?;
    let mut opts = FetchOptions::new(url);
    opts.query = query;
    opts.section = section;
    opts.find = find;
    opts.lines = lines;
    opts.fresh = fresh;
    opts.max_bytes = max_bytes;

    let resp = fetch_url(opts).await?;
    Ok(resp.text)
}

fn read_input_or_files(
    stdin: &str,
    files: &[&String],
    cwd: &Path,
    fence: &RootFence,
) -> Result<String> {
    if files.is_empty() {
        return Ok(stdin.to_string());
    }
    let cache = WorkspaceCache::global();
    let mut combined = String::new();
    for f in files {
        let p = fence.resolve_path(cwd, Path::new(f.as_str()), PathAccess::Read)?;
        let bytes = cache.read_bytes(&p)?;
        combined.push_str(&String::from_utf8_lossy(&bytes));
    }
    Ok(combined)
}
