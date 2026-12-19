use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricEvent {
    pub ts: u64,
    pub tool: String,
    pub verb: String,
    #[serde(default)]
    pub verbs: Vec<String>,
    pub duration_ms: u64,
    pub raw_bytes: usize,
    pub output_bytes: usize,
    pub batch_size: usize,
    pub builtin: bool,
    pub orphan_closed: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MetricsSummary {
    pub total_calls: usize,
    pub total_commands: usize,
    pub turns_saved: usize,
    pub builtin_calls: usize,
    pub orphan_stalls_prevented: usize,
    pub raw_bytes_total: usize,
    pub output_bytes_total: usize,
    pub bytes_trimmed: usize,
    pub total_duration_ms: u64,
    pub top_verbs: Vec<(String, usize)>,
}

pub fn metrics_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join("Library/Logs/kly/metrics.jsonl")
    } else {
        std::env::temp_dir().join("kly-metrics.jsonl")
    }
}

pub fn metrics_disabled() -> bool {
    static DISABLED: OnceLock<bool> = OnceLock::new();
    *DISABLED.get_or_init(|| {
        std::env::var("KLY_NO_METRICS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    })
}

fn metrics_sender() -> &'static Sender<MetricEvent> {
    static TX: OnceLock<Sender<MetricEvent>> = OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<MetricEvent>();
        let _ = std::thread::Builder::new()
            .name("kly-metrics".into())
            .spawn(move || {
                let path = metrics_path();
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let mut writer: Option<BufWriter<std::fs::File>> = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .ok()
                    .map(BufWriter::new);

                while let Ok(event) = rx.recv() {
                    if writer.is_none() {
                        writer = OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(&path)
                            .ok()
                            .map(BufWriter::new);
                    }
                    if let Some(ref mut w) = writer {
                        if serde_json::to_writer(&mut *w, &event).is_ok()
                            && w.write_all(b"\n").is_ok()
                        {
                            // Drain any burst of queued metrics before flushing once.
                            while let Ok(next) = rx.try_recv() {
                                let _ = serde_json::to_writer(&mut *w, &next);
                                let _ = w.write_all(b"\n");
                            }
                            let _ = w.flush();
                        }
                    }
                }
            });
        tx
    })
}

pub fn record_metric(event: MetricEvent) {
    if metrics_disabled() {
        return;
    }
    let _ = metrics_sender().send(event);
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn load_summary() -> MetricsSummary {
    let path = metrics_path();
    let Ok(content) = std::fs::read_to_string(&path) else {
        return MetricsSummary::default();
    };

    let mut summary = MetricsSummary::default();
    let mut verb_counts: HashMap<String, usize> = HashMap::new();

    for line in content.lines() {
        let Ok(ev) = serde_json::from_str::<MetricEvent>(line) else {
            continue;
        };
        summary.total_calls += 1;
        let cmds = ev.batch_size.max(1);
        summary.total_commands += cmds;
        if cmds > 1 {
            summary.turns_saved += cmds - 1;
        }
        if ev.builtin {
            summary.builtin_calls += 1;
        }
        if ev.orphan_closed {
            summary.orphan_stalls_prevented += 1;
        }
        summary.raw_bytes_total += ev.raw_bytes;
        summary.output_bytes_total += ev.output_bytes;
        summary.bytes_trimmed += ev.raw_bytes.saturating_sub(ev.output_bytes);
        summary.total_duration_ms += ev.duration_ms;
        if ev.verbs.is_empty() {
            *verb_counts.entry(ev.verb).or_insert(0) += 1;
        } else {
            for v in ev.verbs {
                *verb_counts.entry(v).or_insert(0) += 1;
            }
        }
    }

    let mut verbs: Vec<(String, usize)> = verb_counts.into_iter().collect();
    verbs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    verbs.truncate(10);
    summary.top_verbs = verbs;
    summary
}
