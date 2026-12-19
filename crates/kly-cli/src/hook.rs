use serde_json::{json, Value};
use std::io::Read;

/// Active Antigravity `PreToolUse` hook for `run_command`.
/// Denies accidental shell fallbacks for search/inspection/fetch that belong in `kly` MCP,
/// while allowing legitimate system/git/pad commands and `# allow-shell` overrides.
/// Always fails open (`{"decision":"allow"}`) on parse or I/O errors.
pub fn run_hook() {
    if std::env::var("KLY_DISABLE_HOOK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        println!("{}", json!({ "decision": "allow" }));
        return;
    }

    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        println!("{}", json!({ "decision": "allow" }));
        return;
    }

    let decision = evaluate_hook_payload(&input);
    println!("{decision}");
}

pub fn evaluate_hook_payload(raw_json: &str) -> Value {
    let Ok(payload) = serde_json::from_str::<Value>(raw_json) else {
        return json!({ "decision": "allow" });
    };

    let tool_name = payload
        .get("toolCall")
        .and_then(|t| t.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("");

    if tool_name != "run_command" && tool_name != "Bash" {
        return json!({ "decision": "allow" });
    }

    let cmd = payload
        .get("toolCall")
        .and_then(|t| t.get("args"))
        .and_then(|a| {
            a.get("CommandLine")
                .or_else(|| a.get("command"))
                .and_then(|s| s.as_str())
        })
        .unwrap_or("")
        .trim();

    if cmd.is_empty() || cmd.contains("# allow-shell") {
        return json!({ "decision": "allow" });
    }

    // Always allow explicit system/vcs/tooling commands that belong in raw shell or user-approved flows
    let first_word = cmd
        .split_whitespace()
        .next()
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("");

    let allowed_prefixes = [
        "kly", "pad", "git", "gh", "brew", "open", "osascript", "codesign", "xcode-select",
        "sudo", "chmod", "chown", "mkdir", "rm", "mv", "cp", "ln", "source", "export",
    ];
    if allowed_prefixes.contains(&first_word) {
        return json!({ "decision": "allow" });
    }

    // Deny unnecessary fallback to run_command for built-in kly inspection/search/fetch verbs
    let intercepted = [
        "rg", "grep", "egrep", "fgrep", "fd", "find", "jq", "sed", "awk", "wc", "curl", "wget",
    ];
    if intercepted.contains(&first_word) {
        return json!({
            "decision": "deny",
            "reason": format!(
                "Use kly MCP (`run` or `run_batch`) instead of `run_command` for `{first_word}` to get in-process speed, FSEvents RAM cache, and smart_digest output shaping. Append `# allow-shell` if raw zsh is explicitly required."
            )
        });
    }

    json!({ "decision": "allow" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_denies_rg_fallback_and_allows_escape_hatch() {
        let deny_payload = r#"{"toolCall":{"id":"1","name":"run_command","args":{"CommandLine":"rg foo src/"}}}"#;
        let res = evaluate_hook_payload(deny_payload);
        assert_eq!(res["decision"], "deny");

        let allow_override = r#"{"toolCall":{"id":"2","name":"run_command","args":{"CommandLine":"rg foo src/ # allow-shell"}}}"#;
        let res2 = evaluate_hook_payload(allow_override);
        assert_eq!(res2["decision"], "allow");

        let allow_git = r#"{"toolCall":{"id":"3","name":"run_command","args":{"CommandLine":"git status"}}}"#;
        let res3 = evaluate_hook_payload(allow_git);
        assert_eq!(res3["decision"], "allow");

        let fail_open = evaluate_hook_payload("not valid json");
        assert_eq!(fail_open["decision"], "allow");
    }
}
