pub mod batch;
pub mod builtins_code;
pub mod builtins_nav;
pub mod builtins_text;
pub mod cache;
pub mod root_fence;
pub mod shell;

pub use batch::{execute_batch, BatchItemResult, BatchJob, BatchRequest, BatchResponse, DEFAULT_BATCH_BUDGET_BYTES};
pub use cache::WorkspaceCache;
pub use root_fence::{PathAccess, RootFence};
pub use shell::{execute_command, ExecOptions, ExecResult};

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn builtins_outline_slice_rg_jq_and_dag_batch() {
        let tmp = std::env::temp_dir().join(format!("kly-core-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(
            tmp.join("sample.luau"),
            "-- Roblox script\nexport type State = { hp: number }\nlocal function heal(s: State)\n    s.hp += 10\nend\nfunction Module.init()\n    return true\nend\n",
        )
        .unwrap();
        std::fs::write(
            tmp.join("data.json"),
            r#"{"project":"kly","targets":["arm64","macos"]}"#,
        )
        .unwrap();

        let opts = ExecOptions::new(tmp.clone());

        // 1. outline supports Luau
        let out = execute_command("outline sample.luau", &opts).await.unwrap();
        assert!(out.used_builtin);
        assert!(out.output.contains("L2: export type State"));
        assert!(out.output.contains("L3: local function heal"));
        assert!(out.output.contains("L6: function Module.init"));

        // 2. slice extracts exact lines
        let sl = execute_command("slice sample.luau:3-5", &opts).await.unwrap();
        assert!(sl.used_builtin);
        assert!(sl.output.contains("L4:     s.hp += 10"));

        // 3. jq extracts nested array item
        let jq = execute_command("jq -r .targets[0] data.json", &opts).await.unwrap();
        assert!(jq.used_builtin);
        assert_eq!(jq.output.trim(), "arm64");

        // 4. DAG run_batch passes $OUT_step1 into step2
        let batch = execute_batch(BatchRequest {
            cwd: tmp.clone(),
            cmds: vec![],
            jobs: vec![
                BatchJob {
                    id: "step1".into(),
                    cmd: "jq -r .project data.json".into(),
                    cwd: None,
                    after: vec![],
                    after_any: vec![],
                    compact: false,
                },
                BatchJob {
                    id: "step2".into(),
                    cmd: "echo PROJECT=$OUT_step1".into(),
                    cwd: None,
                    after: vec!["step1".into()],
                    after_any: vec![],
                    compact: false,
                },
            ],
            max_output_bytes: 8_800,
            timeout_ms: 10_000,
            fence: RootFence::unconstrained(),
        })
        .await
        .unwrap();

        assert_eq!(batch.items.len(), 2);
        assert!(batch.formatted.contains("PROJECT=kly"), "got:\n{}", batch.formatted);
        assert!(batch.output_bytes <= 8_800);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn zero_retry_builtins_tilde_forgiving_slice_and_rich_jq() {
        let tmp = std::env::temp_dir().join(format!("kly-zero-retry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(tmp.join("lines.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        std::fs::write(
            tmp.join("items.json"),
            r#"[{"name":"a","score":10},{"name":"b","score":3},{"name":"c","score":20}]"#,
        )
        .unwrap();
        std::fs::write(
            tmp.join("stream.jsonl"),
            "{\"k\":\"x\"}\n{\"k\":\"y\"}\n",
        )
        .unwrap();

        let opts = ExecOptions::new(tmp.clone());

        // 1. Tilde expansion resolves HOME
        let home = std::env::var("HOME").unwrap();
        let fence = RootFence::unconstrained();
        let resolved_home = fence.resolve_path(&tmp, std::path::Path::new("~"), PathAccess::Read).unwrap();
        assert_eq!(resolved_home, std::fs::canonicalize(&home).unwrap());

        // 2. Forgiving slice forms: `slice file 2 4`, `slice file 2-4`, `slice file --lines 2:4`
        let s1 = execute_command("slice lines.txt 2 4", &opts).await.unwrap();
        assert_eq!(s1.exit_code, 0, "slice 2 4 failed: {}", s1.output);
        assert!(s1.output.contains("L2: two") && s1.output.contains("L4: four") && !s1.output.contains("L5:"));

        let s2 = execute_command("slice lines.txt 2-3", &opts).await.unwrap();
        assert_eq!(s2.exit_code, 0, "slice 2-3 failed: {}", s2.output);
        assert!(s2.output.contains("L2: two") && s2.output.contains("L3: three"));

        let s3 = execute_command("slice lines.txt --lines 4:5", &opts).await.unwrap();
        assert_eq!(s3.exit_code, 0, "slice --lines 4:5 failed: {}", s3.output);
        assert!(s3.output.contains("L4: four") && s3.output.contains("L5: five"));

        // 3. Rich jq: array construction, select, map, object construction, NDJSON
        let jq1 = execute_command("jq -c '[.[] | select(.score > 5) | .name]' items.json", &opts).await.unwrap();
        assert_eq!(jq1.exit_code, 0, "jq select failed: {}", jq1.output);
        assert_eq!(jq1.output.trim(), r#"["a","c"]"#);

        let jq2 = execute_command("jq -c 'map(.name)' items.json", &opts).await.unwrap();
        assert_eq!(jq2.exit_code, 0, "jq map failed: {}", jq2.output);
        assert_eq!(jq2.output.trim(), r#"["a","b","c"]"#);

        let jq3 = execute_command("jq -c '.[] | {n: .name, s: .score}' items.json", &opts).await.unwrap();
        assert_eq!(jq3.exit_code, 0, "jq object failed: {}", jq3.output);
        assert!(jq3.output.contains(r#""n":"a""#) && jq3.output.contains(r#""s":20"#));

        let jq4 = execute_command("jq -r '.k' stream.jsonl", &opts).await.unwrap();
        assert_eq!(jq4.exit_code, 0, "jq ndjson failed: {}", jq4.output);
        assert_eq!(jq4.output.trim(), "x\ny");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn nav_builtins_map_sym_and_du() {
        let tmp = std::env::temp_dir().join(format!("kly-nav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("src")).unwrap();

        std::fs::write(tmp.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(
            tmp.join("src/lib.rs"),
            "pub fn alpha(x: i32) -> i32 {\n    if x > 0 {\n        x + 1\n    } else {\n        0\n    }\n}\n\npub fn beta() -> &'static str {\n    \"ok\"\n}\n",
        )
        .unwrap();

        let opts = ExecOptions::new(tmp.clone());

        // 1. map summarizes key files, langs, and tree
        let m = execute_command("map", &opts).await.unwrap();
        assert!(m.used_builtin);
        assert!(m.output.contains("key: Cargo.toml, src/lib.rs"), "got:\n{}", m.output);
        assert!(m.output.contains("rs:1"), "got:\n{}", m.output);

        // 2. sym extracts exact function body (and supports swapped arg order)
        let s = execute_command("sym src/lib.rs alpha", &opts).await.unwrap();
        assert!(s.used_builtin);
        assert!(s.output.contains("L1: pub fn alpha"));
        assert!(s.output.contains("L7: }"));
        assert!(!s.output.contains("beta"));

        let s_rev = execute_command("sym beta src/lib.rs", &opts).await.unwrap();
        assert!(s_rev.output.contains("L9: pub fn beta"));

        // 2b. sym handles Rust lifetimes (`'static`) without confusing them for char literals
        std::fs::write(
            tmp.join("src/life.rs"),
            "pub fn pick(s: &str) -> Option<&'static str> {\n    match s {\n        \"a\" => Some(\"ok\"),\n        _ => None,\n    }\n}\n",
        )
        .unwrap();
        let s_life = execute_command("sym src/life.rs pick", &opts).await.unwrap();
        assert!(s_life.output.contains("L6: }"), "lifetime sym truncated early:\n{}", s_life.output);

        // 3. sym missing symbol falls back with outline hint
        let miss = execute_command("sym src/lib.rs nonexistent", &opts).await.unwrap();
        assert!(miss.output.contains("not found") && miss.output.contains("L1: pub fn alpha"));

        // 4. du summarizes sizes
        let d = execute_command("du", &opts).await.unwrap();
        assert!(d.used_builtin);
        assert!(d.output.contains("across 3 files"), "got:\n{}", d.output);

        // 5. Single-quoted regex with `$` anchor stays on in-process built-in fast path
        let fd_anchor = execute_command("fd '(lib|life)\\.rs$'", &opts).await.unwrap();
        assert!(fd_anchor.used_builtin, "fd with single-quoted $ fell back to zsh!");
        assert!(fd_anchor.output.contains("src/lib.rs") && fd_anchor.output.contains("src/life.rs"));

        // 6. jq string functions: split, join, startswith, endswith, add
        std::fs::write(
            tmp.join("paths.json"),
            r#"{"p":"/a/b/c","parts":["x","y","z"],"nums":[1,2,3]}"#,
        )
        .unwrap();
        let jq_split = execute_command("jq -r '.p | split(\"/\") | last' paths.json", &opts).await.unwrap();
        assert_eq!(jq_split.exit_code, 0, "jq split failed: {}", jq_split.output);
        assert_eq!(jq_split.output.trim(), "c");

        let jq_join = execute_command("jq -r '.parts | join(\"-\")' paths.json", &opts).await.unwrap();
        assert_eq!(jq_join.exit_code, 0, "jq join failed: {}", jq_join.output);
        assert_eq!(jq_join.output.trim(), "x-y-z");

        let jq_sw = execute_command("jq -c '.p | startswith(\"/a\")' paths.json", &opts).await.unwrap();
        assert_eq!(jq_sw.output.trim(), "true");

        let jq_ew = execute_command("jq -c '.p | endswith(\"/c\")' paths.json", &opts).await.unwrap();
        assert_eq!(jq_ew.output.trim(), "true");

        let jq_add = execute_command("jq -c '.nums | add' paths.json", &opts).await.unwrap();
        assert_eq!(jq_add.output.trim(), "6");

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
