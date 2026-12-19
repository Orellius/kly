use regex::Regex;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct DigestResult {
    pub text: String,
    pub raw_bytes: usize,
    pub output_bytes: usize,
    pub total_lines: usize,
    pub was_digested: bool,
}

fn ansi_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\x1B(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1B]*(?:\x07|\x1B\\))")
            .expect("valid static ANSI regex")
    })
}

/// Remove ANSI CSI and OSC escape sequences without allocating when none exist.
pub fn strip_ansi(input: &str) -> Cow<'_, str> {
    if !input.contains('\x1B') {
        return Cow::Borrowed(input);
    }
    ansi_regex().replace_all(input, "")
}

/// Allocation-free ASCII case-insensitive prefix check.
#[inline]
fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    haystack
        .as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Allocation-free ASCII case-insensitive substring search.
#[inline]
pub fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    let h = haystack.as_bytes();
    if n.len() > h.len() {
        return false;
    }
    let first_lower = n[0].to_ascii_lowercase();
    let first_upper = n[0].to_ascii_uppercase();
    let limit = h.len() - n.len();
    let mut i = 0;
    while i <= limit {
        let b = h[i];
        if (b == first_lower || b == first_upper) && h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return true;
        }
        i += 1;
    }
    false
}

/// Count logical lines matching `str::lines().count()` using SIMD `memchr`.
#[inline]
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

/// Truncate UTF-8 safely without splitting multi-byte characters (e.g. Hebrew/emoji)
/// and close any unclosed Markdown triple-backtick code fence.
pub fn truncate_utf8_safe(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }

    let suffix = "\n...[truncated]";
    let fence_close = "\n```";
    let reserve = suffix.len() + fence_close.len();
    let budget = max_bytes.saturating_sub(reserve);

    let mut cut = budget.min(text.len());
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }

    // Prefer cutting on a newline boundary if within last 20% of budget
    if let Some(nl) = text[..cut].rfind('\n') {
        if nl > cut.saturating_mul(4) / 5 {
            cut = nl;
        }
    }

    let mut out = String::with_capacity(cut + reserve);
    out.push_str(&text[..cut]);
    let fence_count = out
        .lines()
        .filter(|l| l.trim_start().starts_with("```"))
        .count();
    if fence_count % 2 == 1 {
        out.push_str(fence_close);
    }
    if out.len() + suffix.len() <= max_bytes {
        out.push_str(suffix);
    }
    out
}

/// Compact noisy build/test output (Cargo, Bun, Xcode, progress spinners)
/// while preserving errors, warnings, and summaries.
pub fn compact_build_output(input: &str) -> String {
    let clean = strip_ansi(input);
    let mut out = String::with_capacity(clean.len().min(16_384));
    let mut prev_line: Option<&str> = None;
    let mut repeat_count: usize = 0;

    let flush_repeat = |out: &mut String, prev: Option<&str>, count: usize| {
        if let Some(p) = prev {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(p);
            if count > 1 {
                let _ = write!(out, " (x{count})");
            }
        }
    };

    for raw_line in clean.lines() {
        // Keep only the final segment after carriage returns (spinner overwrites)
        let line = raw_line.rsplit('\r').next().unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Drop noisy download/compile progress lines unless they mention error/warning
        if (trimmed.starts_with("Compiling ")
            || trimmed.starts_with("Downloading ")
            || trimmed.starts_with("Downloaded ")
            || trimmed.starts_with("Updating ")
            || trimmed.starts_with("Fresh ")
            || trimmed.starts_with("Checking "))
            && !(contains_ignore_ascii_case(trimmed, "error")
                || contains_ignore_ascii_case(trimmed, "warn")
                || contains_ignore_ascii_case(trimmed, "fail")
                || contains_ignore_ascii_case(trimmed, "panic")
                || contains_ignore_ascii_case(trimmed, "test result"))
        {
            continue;
        }

        if prev_line == Some(line) {
            repeat_count += 1;
        } else {
            flush_repeat(&mut out, prev_line, repeat_count);
            prev_line = Some(line);
            repeat_count = 1;
        }
    }
    flush_repeat(&mut out, prev_line, repeat_count);
    out
}

fn is_structural_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.is_empty() {
        return false;
    }
    if t.starts_with('#') && t.bytes().take_while(|&b| b == b'#').count() <= 4 {
        return true;
    }
    starts_with_ignore_ascii_case(t, "error")
        || starts_with_ignore_ascii_case(t, "warning:")
        || contains_ignore_ascii_case(t, "panicked at")
        || starts_with_ignore_ascii_case(t, "test result:")
        || starts_with_ignore_ascii_case(t, "failures:")
        || t.starts_with("pub fn ")
        || t.starts_with("fn ")
        || t.starts_with("pub struct ")
        || t.starts_with("pub enum ")
        || t.starts_with("export function ")
        || t.starts_with("export class ")
        || t.starts_with("function ")
        || t.starts_with("local function ")
        || t.starts_with("class ")
        || t.starts_with("def ")
}

/// Distill large outputs into a line-numbered structural map (`L1..LN`)
/// that strictly fits within `max_bytes`.
pub fn smart_digest(
    input: &str,
    max_bytes: usize,
    label: Option<&str>,
    spill_path: Option<&Path>,
) -> DigestResult {
    let clean = strip_ansi(input);
    smart_digest_clean(&clean, max_bytes, label, spill_path)
}

/// Distill already ANSI-cleaned text into a line-numbered structural map (`L1..LN`)
/// plus rare key=value anomalies, strictly bounded within `max_bytes`.
pub fn smart_digest_clean(
    clean: &str,
    max_bytes: usize,
    label: Option<&str>,
    spill_path: Option<&Path>,
) -> DigestResult {
    let raw_bytes = clean.len();
    if raw_bytes <= max_bytes {
        let total_lines = count_lines_fast(clean);
        return DigestResult {
            output_bytes: raw_bytes,
            text: clean.to_string(),
            raw_bytes,
            total_lines,
            was_digested: false,
        };
    }

    let mut head: Vec<(usize, &str)> = Vec::with_capacity(15);
    let mut anchors: Vec<(usize, &str)> = Vec::with_capacity(80);
    let mut tail: VecDeque<(usize, &str)> = VecDeque::with_capacity(15);
    let mut total_lines = 0usize;

    for (idx, line) in clean.lines().enumerate() {
        let line_no = idx + 1;
        total_lines = line_no;
        if idx < 15 {
            head.push((line_no, line));
        } else {
            if tail.len() == 15 {
                tail.pop_front();
            }
            tail.push_back((line_no, line));
            if anchors.len() < 80 && is_structural_line(line) {
                anchors.push((line_no, line));
            }
        }
    }

    // Exclude any anchor that ended up in the last 15 tail lines.
    let tail_start = total_lines.saturating_sub(15);
    anchors.retain(|(line_no, _)| *line_no <= tail_start);

    let anchor_lines: HashSet<usize> = anchors.iter().map(|(ln, _)| *ln).collect();
    let anomalies = detect_kv_anomalies(clean, total_lines, 15, tail_start, &anchor_lines, 24);

    // Pre-render TAIL so middle sections (MAP + ANOMALIES) never starve TAIL under tight budgets.
    let mut tail_block = String::new();
    if total_lines > 15 {
        tail_block.push_str("\n--- TAIL ---");
        for (line_no, line) in &tail {
            let _ = write!(tail_block, "\nL{line_no}: ");
            push_truncated_line(&mut tail_block, line, 180);
        }
    }

    let mut assembled = String::with_capacity(max_bytes.min(16_384));
    let _ = write!(
        assembled,
        "[smart_digest: {} lines, {} B -> budget {} B]",
        total_lines, raw_bytes, max_bytes
    );
    if let Some(lbl) = label {
        let _ = write!(assembled, " ({lbl})");
    }
    if let Some(sp) = spill_path {
        let _ = write!(assembled, "\n[full output: {}]", sp.display());
    }

    // 1. Head preview (up to 15 lines)
    assembled.push_str("\n--- HEAD ---");
    for (line_no, line) in &head {
        let _ = write!(assembled, "\nL{line_no}: ");
        push_truncated_line(&mut assembled, line, 180);
    }

    // Budget remaining for middle sections after reserving TAIL + truncation safety margin.
    let middle_limit = max_bytes.saturating_sub(tail_block.len() + 32);

    // 2. Rare categorical values & numeric extremes (prioritized before bulk MAP lines)
    if !anomalies.is_empty() && assembled.len() < middle_limit {
        let header = "\n--- ANOMALIES (rare values / numeric extremes) ---";
        let anomaly_cap = if anchors.is_empty() {
            middle_limit
        } else {
            assembled.len() + middle_limit.saturating_sub(assembled.len()) / 2
        };
        if assembled.len() + header.len() <= anomaly_cap {
            assembled.push_str(header);
            for (line_no, line) in &anomalies {
                let mut row = String::new();
                let _ = write!(row, "\nL{line_no}: ");
                push_truncated_line(&mut row, line.trim(), 180);
                if assembled.len() + row.len() > anomaly_cap {
                    break;
                }
                assembled.push_str(&row);
            }
        }
    }

    // 3. Structural anchors from the middle
    if !anchors.is_empty() && assembled.len() < middle_limit {
        let header = "\n--- MAP (headings / symbols / errors) ---";
        if assembled.len() + header.len() <= middle_limit {
            assembled.push_str(header);
            for (line_no, line) in &anchors {
                let mut row = String::new();
                let _ = write!(row, "\nL{line_no}: ");
                push_truncated_line(&mut row, line.trim(), 160);
                if assembled.len() + row.len() > middle_limit {
                    break;
                }
                assembled.push_str(&row);
            }
        }
    }

    // 4. Tail preview (last 15 lines)
    assembled.push_str(&tail_block);

    let final_text = truncate_utf8_safe(&assembled, max_bytes);
    let output_bytes = final_text.len();

    DigestResult {
        text: final_text,
        raw_bytes,
        output_bytes,
        total_lines,
        was_digested: true,
    }
}

fn is_valid_kv_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
}

fn iter_kv_pairs(line: &str) -> impl Iterator<Item = (&str, &str)> {
    const MAX_TOKENS_PER_LINE: usize = 64;
    line.split_whitespace()
        .take(MAX_TOKENS_PER_LINE)
        .filter_map(|tok| {
            let (k, raw_v) = tok.split_once('=')?;
            if raw_v.is_empty() || !is_valid_kv_key(k) {
                return None;
            }
            let v = raw_v.trim_end_matches([',', ';']).trim_matches('"');
            if v.is_empty() {
                return None;
            }
            Some((k, v))
        })
}

enum Cardinality<'a> {
    Categorical(HashMap<&'a str, usize>),
    High,
}

struct KeyStats<'a> {
    cardinality: Cardinality<'a>,
    total: usize,
    numeric_count: usize,
    min: Option<(f64, usize, usize)>,
    max: Option<(f64, usize, usize)>,
}

impl<'a> KeyStats<'a> {
    fn new() -> Self {
        Self {
            cardinality: Cardinality::Categorical(HashMap::new()),
            total: 0,
            numeric_count: 0,
            min: None,
            max: None,
        }
    }

    fn record(&mut self, val: &'a str, line_no: usize, category_max: usize) {
        self.total += 1;
        if let Cardinality::Categorical(ref mut vals) = self.cardinality {
            if let Some(cnt) = vals.get_mut(val) {
                *cnt += 1;
            } else if vals.len() >= category_max {
                self.cardinality = Cardinality::High;
            } else {
                vals.insert(val, 1);
            }
        }
        if let Ok(num) = val.parse::<f64>() {
            if num.is_finite() {
                self.numeric_count += 1;
                match self.min {
                    None => self.min = Some((num, line_no, 1)),
                    Some((cur, _, _)) if num < cur => self.min = Some((num, line_no, 1)),
                    Some((cur, ln, cnt)) if (num - cur).abs() == 0.0 => {
                        self.min = Some((cur, ln, cnt + 1));
                    }
                    _ => {}
                }
                match self.max {
                    None => self.max = Some((num, line_no, 1)),
                    Some((cur, _, _)) if num > cur => self.max = Some((num, line_no, 1)),
                    Some((cur, ln, cnt)) if (num - cur).abs() == 0.0 => {
                        self.max = Some((cur, ln, cnt + 1));
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Frequency-based needle detector for structured `key=value` logs (adapted from `noyapp`).
/// Keeps lines carrying rare categorical values (per-key `count <= max(2, 1%)`) or rare
/// numeric min/max extremes, prioritized by rarity so early bursts cannot starve later needles.
fn detect_kv_anomalies<'a>(
    clean: &'a str,
    total_lines: usize,
    head_end: usize,
    tail_start: usize,
    skip_lines: &HashSet<usize>,
    max_hits: usize,
) -> Vec<(usize, &'a str)> {
    const CATEGORY_MAX: usize = 12;
    const MIN_KV_LINES: usize = 16;
    const MAX_SCAN_LINES: usize = 20_000;
    const MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;
    const MAX_KEYS: usize = 128;
    const MAX_EXEMPLARS_PER_VALUE: usize = 2;

    if max_hits == 0
        || !(MIN_KV_LINES..=MAX_SCAN_LINES).contains(&total_lines)
        || tail_start <= head_end
        || clean.len() > MAX_SCAN_BYTES
    {
        return Vec::new();
    }

    let mut kv_line_count = 0usize;
    let mut stats_by_key: HashMap<&'a str, KeyStats<'a>> = HashMap::new();

    for (idx, line) in clean.lines().enumerate() {
        let line_no = idx + 1;
        let mut saw_kv = false;
        for (k, v) in iter_kv_pairs(line) {
            saw_kv = true;
            if let Some(stats) = stats_by_key.get_mut(k) {
                stats.record(v, line_no, CATEGORY_MAX);
            } else if stats_by_key.len() < MAX_KEYS {
                let mut stats = KeyStats::new();
                stats.record(v, line_no, CATEGORY_MAX);
                stats_by_key.insert(k, stats);
            }
        }
        if saw_kv {
            kv_line_count += 1;
        }
    }

    if kv_line_count < MIN_KV_LINES {
        return Vec::new();
    }

    let mut extreme_lines: HashSet<usize> = HashSet::new();
    for stats in stats_by_key.values() {
        if matches!(stats.cardinality, Cardinality::High)
            && stats.total >= MIN_KV_LINES
            && stats.numeric_count.saturating_mul(5) >= stats.total.saturating_mul(4)
        {
            let rare_floor = (stats.total / 100).max(2);
            if let (Some((lo, lo_ln, lo_cnt)), Some((hi, hi_ln, hi_cnt))) = (stats.min, stats.max) {
                if hi > lo {
                    if hi_cnt <= rare_floor {
                        extreme_lines.insert(hi_ln);
                    }
                    if lo_cnt <= rare_floor {
                        extreme_lines.insert(lo_ln);
                    }
                }
            }
        }
    }

    // Score middle lines by rarity (0 = extreme, else smallest per-key count) and cap duplicates per (k, v).
    let mut candidates: Vec<(usize, usize, &'a str)> = Vec::new();
    let mut seen_pair_exemplars: HashMap<(&'a str, &'a str), usize> = HashMap::new();
    for (idx, line) in clean.lines().enumerate() {
        let line_no = idx + 1;
        if line_no <= head_end || line_no > tail_start || skip_lines.contains(&line_no) {
            continue;
        }
        if extreme_lines.contains(&line_no) {
            candidates.push((0, line_no, line));
            continue;
        }
        let mut best_rank: Option<(usize, &'a str, &'a str)> = None;
        for (k, v) in iter_kv_pairs(line) {
            let Some(stats) = stats_by_key.get(k) else {
                continue;
            };
            if stats.total < MIN_KV_LINES {
                continue;
            }
            if let Cardinality::Categorical(ref vals) = stats.cardinality {
                if vals.len() >= 2 {
                    let rare_floor = (stats.total / 100).max(2);
                    if let Some(&cnt) = vals.get(v) {
                        if cnt <= rare_floor && best_rank.is_none_or(|(r, _, _)| cnt < r) {
                            best_rank = Some((cnt, k, v));
                        }
                    }
                }
            }
        }
        if let Some((rank, k, v)) = best_rank {
            let seen = seen_pair_exemplars.entry((k, v)).or_insert(0);
            if *seen < MAX_EXEMPLARS_PER_VALUE {
                *seen += 1;
                candidates.push((rank, line_no, line));
            }
        }
    }

    candidates.sort_unstable_by_key(|&(rank, line_no, _)| (rank, line_no));
    candidates.truncate(max_hits);
    candidates.sort_unstable_by_key(|&(_, line_no, _)| line_no);
    candidates
        .into_iter()
        .map(|(_, line_no, line)| (line_no, line))
        .collect()
}

fn push_truncated_line(out: &mut String, line: &str, max_chars: usize) {
    if line.len() <= max_chars {
        out.push_str(line);
        return;
    }
    match line.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => {
            out.push_str(&line[..byte_idx]);
            out.push_str("...");
        }
        None => out.push_str(line),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_cleans_csi_and_osc() {
        let s = "\x1b[31merror\x1b[0m: \x1b]0;title\x07boom";
        assert_eq!(strip_ansi(s), "error: boom");
        assert!(matches!(strip_ansi("plain ascii text"), Cow::Borrowed(_)));
    }

    #[test]
    fn ascii_case_insensitive_search_matches() {
        assert!(contains_ignore_ascii_case("Thread 'main' PANICKED AT src/lib.rs", "panicked at"));
        assert!(!contains_ignore_ascii_case("all green", "error"));
    }

    #[test]
    fn truncate_utf8_hebrew_and_code_fence() {
        let hebrew = "```rust\n// שלום עולם בדיקת קטימה בטוחה בעברית\nlet x = 1;\n".repeat(20);
        let out = truncate_utf8_safe(&hebrew, 120);
        assert!(out.len() <= 120, "len {} > 120", out.len());
        let fences = out.lines().filter(|l| l.trim_start().starts_with("```")).count();
        assert_eq!(fences % 2, 0, "unclosed code fence in:\n{out}");
    }

    #[test]
    fn smart_digest_keeps_buried_headings_and_errors_under_budget() {
        let mut big = String::new();
        for i in 1..=2500 {
            if i == 1200 {
                big.push_str("## Chapter 6: Secret Architecture\n");
            } else if i == 1800 {
                big.push_str("error[E0382]: borrow of moved value\n");
            } else {
                big.push_str(&format!("filler line number {i} with padding text here\n"));
            }
        }
        assert!(big.len() > 100_000);
        let res = smart_digest(&big, 8_800, Some("test-doc"), None);
        assert!(res.was_digested);
        assert!(res.output_bytes <= 8_800);
        assert!(res.text.contains("L1200: ## Chapter 6: Secret Architecture"));
        assert!(res.text.contains("L1800: error[E0382]: borrow of moved value"));
    }

    #[test]
    fn smart_digest_keeps_rare_kv_values_and_numeric_extremes() {
        let mut big = String::new();
        for i in 1..=600 {
            if i == 250 {
                big.push_str("ts=2026-12-14T10:02:11Z level=INFO req=r250 status=503 latency_ms=42 route=/checkout\n");
            } else if i == 340 {
                big.push_str("ts=2026-12-14T10:03:01Z level=INFO req=r340 status=200 latency_ms=9842 route=/checkout\n");
            } else {
                let lat = 15 + (i % 40);
                big.push_str(&format!(
                    "ts=2026-12-14T10:00:00Z level=INFO req=r{i} status=200 latency_ms={lat} route=/checkout\n"
                ));
            }
        }
        assert!(big.len() > 20_000);
        let res = smart_digest(&big, 8_800, Some("access-log"), None);
        assert!(res.was_digested);
        assert!(res.output_bytes <= 8_800);
        assert!(
            res.text.contains("L250:") && res.text.contains("status=503"),
            "missing rare status=503 needle:\n{}",
            res.text
        );
        assert!(
            res.text.contains("L340:") && res.text.contains("latency_ms=9842"),
            "missing numeric extreme latency_ms=9842 needle:\n{}",
            res.text
        );
    }

    #[test]
    fn smart_digest_omits_anomalies_on_non_kv_prose() {
        let mut big = String::new();
        for i in 1..=600 {
            big.push_str(&format!(
                "plain prose sentence number {i} without structured key value tokens at all\n"
            ));
        }
        let res = smart_digest(&big, 8_800, Some("prose"), None);
        assert!(res.was_digested);
        assert!(
            !res.text.contains("--- ANOMALIES"),
            "unexpected ANOMALIES section on plain prose:\n{}",
            res.text
        );
    }

    #[test]
    fn smart_digest_handles_quoted_comma_values_and_does_not_starve_later_needles() {
        let mut big = String::new();
        for i in 1..=3000 {
            if (50..=79).contains(&i) {
                // Early 30-line burst (<= 1% of 3000) that previously starved max_hits=24.
                let _ = writeln!(
                    big,
                    "level=\"WARN\", req=\"r{i}\", status=\"200\", latency_ms=\"25\","
                );
            } else if i == 2500 {
                big.push_str(
                    "level=\"INFO\", req=\"r2500\", status=\"503\", latency_ms=\"42\",\n",
                );
            } else if i == 2700 {
                big.push_str(
                    "level=\"INFO\", req=\"r2700\", status=\"200\", latency_ms=\"99999\",\n",
                );
            } else {
                let lat = 15 + (i % 40);
                let _ = writeln!(
                    big,
                    "level=\"INFO\", req=\"r{i}\", status=\"200\", latency_ms=\"{lat}\","
                );
            }
        }
        let res = smart_digest(&big, 8_800, Some("quoted-log"), None);
        assert!(res.was_digested);
        assert!(res.output_bytes <= 8_800);
        assert!(
            res.text.contains("L2500:") && res.text.contains("status=\"503\""),
            "later rare quoted status=503 starved:\n{}",
            res.text
        );
        assert!(
            res.text.contains("L2700:") && res.text.contains("latency_ms=\"99999\""),
            "later quoted numeric extreme starved:\n{}",
            res.text
        );
        assert!(
            res.text.contains("--- TAIL ---") && res.text.contains("L3000:"),
            "TAIL section was starved:\n{}",
            res.text
        );
    }
}
